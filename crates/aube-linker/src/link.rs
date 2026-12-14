use tracing::trace;

use crate::materialize::VirtualStoreLookup;
use crate::patches::{
    applied_patches_sidecar_name, current_patch_hashes, read_applied_patches,
    wipe_changed_patched_entries, write_applied_patches,
};
use crate::pool::with_link_pool;
use crate::sweep::{
    EntryState, classify_entry_state, classify_local_entry_state, create_dir_link_idempotent,
    dir_link_matches, is_physical_importer, mkdirp, reconcile_dir_link, remove_hidden_hoist_tree,
    remove_shared_hidden_hoist, sweep_stale_hidden_hoist_entries, sweep_stale_tmp_dirs,
    sweep_stale_top_level_entries, try_remove_entry,
};
use crate::{Error, HoistedPlacements, LinkStats, Linker, NodeLinker, hoisted, sys};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use aube_store::PackageIndex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

impl Linker {
    fn checked_modules_dir(&self, project_dir: &Path) -> Result<PathBuf, Error> {
        let project_dir = aube_util::path::normalize_lexical(project_dir);
        let modules_dir =
            aube_util::path::normalize_lexical(&project_dir.join(&self.modules_dir_name));
        let lexical_is_safe = modules_dir != project_dir && modules_dir.starts_with(&project_dir);
        let canonical_is_safe = project_dir.canonicalize().map_or(true, |project| {
            modules_dir
                .ancestors()
                .find_map(|ancestor| {
                    ancestor.canonicalize().ok().map(|canonical_ancestor| {
                        if ancestor == modules_dir {
                            canonical_ancestor != project
                                && canonical_ancestor.starts_with(&project)
                        } else {
                            canonical_ancestor == project
                                || canonical_ancestor.starts_with(&project)
                        }
                    })
                })
                .unwrap_or(false)
        });
        if !lexical_is_safe || !canonical_is_safe {
            return Err(Error::UnsafeModulesDir(modules_dir));
        }
        Ok(modules_dir)
    }

    /// Link all packages into node_modules for the given project.
    pub fn link_all(
        &self,
        project_dir: &Path,
        graph: &LockfileGraph,
        package_indices: &BTreeMap<String, PackageIndex>,
    ) -> Result<LinkStats, Error> {
        // npm locks also carry physical importers for live file links in
        // single-package projects. Their dependencies must reach the source.
        if graph
            .importers
            .keys()
            .any(|path| path != "." && is_physical_importer(path))
        {
            return self.link_workspace(project_dir, graph, package_indices, &BTreeMap::new());
        }
        let project_dir = aube_util::path::normalize_lexical(project_dir);
        let modules_dir = self.checked_modules_dir(&project_dir)?;
        if matches!(self.node_linker, NodeLinker::Hoisted) {
            let mut stats = LinkStats::default();
            let mut placements = HoistedPlacements::default();
            hoisted::link_hoisted_importer(
                self,
                hoisted::HoistedImporterDirs {
                    root: &project_dir,
                    importer: &project_dir,
                },
                graph.root_deps(),
                graph,
                package_indices,
                &mut stats,
                &mut placements,
            )?;
            // Hoisted mode doesn't use the isolated `.aube/` virtual
            // store, so a hidden hoist tree under `.aube/node_modules/`
            // has no consumer. If a previous isolated install left one
            // behind, sweep it — hoisted's top-level cleanup preserves
            // dotfiles, so it wouldn't be removed otherwise, and a
            // stale tree would keep satisfying phantom deps for any
            // leftover `.aube/<dep_path>/` directories until their
            // eventual cleanup. Honors `virtualStoreDir`.
            let _ = crate::remove_dir_all_with_retry(
                &self.aube_dir_for(&project_dir).join("node_modules"),
            );
            stats.hoisted_placements = Some(placements);
            return Ok(stats);
        }

        let nm = modules_dir;
        let aube_dir = self.aube_dir_for(&project_dir);

        mkdirp(&aube_dir)?;

        // Reclaim space from prior aborted installs. A crash or
        // Ctrl+C between materialize_at and the atomic rename
        // leaves `.tmp-<pid>-*` dirs in the virtual store. Sweep
        // them now so the current install starts clean.
        sweep_stale_tmp_dirs(&aube_dir);

        // Clean up stale top-level entries not in the current graph.
        // With shamefully_hoist, every package name in the graph is
        // also a legitimate top-level entry, so fold those into the
        // preserve set before sweeping. Scoped packages live under
        // `node_modules/@scope/<pkg>`, but `read_dir` on `node_modules`
        // yields the bare `@scope` directory — so we build a second
        // set of scope prefixes and preserve any entry that matches.
        let mut root_dep_names: std::collections::HashSet<&str> =
            graph.root_deps().iter().map(|d| d.name.as_str()).collect();
        if self.shamefully_hoist {
            for pkg in graph.packages.values() {
                root_dep_names.insert(pkg.name.as_str());
            }
        } else if !self.public_hoist_patterns.is_empty() {
            for pkg in graph.packages.values() {
                if pkg.local_source.is_none() && self.public_hoist_matches(&pkg.name) {
                    root_dep_names.insert(pkg.name.as_str());
                }
            }
        }
        // Preserve the virtual-store leaf name when `aube_dir` sits
        // directly under `nm`. With the default `.aube` the dotfile
        // check inside the sweep covers it, but a user who sets
        // `virtualStoreDir=node_modules/vstore` would otherwise see
        // the sweep delete the freshly-`mkdirp`d virtual store on
        // every install because `vstore` isn't a dotfile and isn't
        // in `root_dep_names`.
        let aube_dir_leaf: Option<std::ffi::OsString> = if aube_dir.parent() == Some(nm.as_path()) {
            aube_dir.file_name().map(|s| s.to_owned())
        } else {
            None
        };
        let mut stats = LinkStats::default();

        // Reconcile previously-applied patches against the current
        // `self.patches` set. Without graph hashes (CI / no-global-store
        // mode) the `.aube/<dep_path>` directory name doesn't change
        // when a patch is added or removed, so the simple "exists?
        // skip!" check would otherwise leave stale patched bytes in
        // place after `aube patch-remove` or fail to apply a brand new
        // patch after `aube patch-commit`. We track the per-`(name,
        // version)` patch fingerprint in a sidecar file under
        // `node_modules/` and wipe the matching `.aube/<dep_path>`
        // entries whenever the fingerprint changes.
        let prev_applied = read_applied_patches(&nm);
        let curr_applied = current_patch_hashes(&self.patches);
        wipe_changed_patched_entries(
            &aube_dir,
            graph,
            &prev_applied,
            &curr_applied,
            self.virtual_store_dir_max_length,
        );

        let project_local_dep_paths = self.project_local_dep_paths_for_graph(graph);
        let nested_link_targets = build_nested_link_targets(&project_dir, graph);

        // Step 1: Populate .aube virtual store
        //
        // `file:` / `link:` / `portal:` / `exec:` sources resolve
        // against a path inside the project, so they never go into the
        // shared global virtual store — we materialize them straight
        // into per-project `.aube/` below. `link:` entries don't need
        // any `.aube/` entry at all; their top-level symlink points
        // directly at the target.
        //
        // Git and remote-tarball sources can be shared when their
        // dependency closure contains no project-relative source. Their
        // registry dependents then link to the same shared-store paths.
        for (dep_path, pkg) in &graph.packages {
            let Some(ref local) = pkg.local_source else {
                continue;
            };
            if matches!(local, LocalSource::Link(_)) {
                continue;
            }
            if self.use_global_virtual_store
                && local.is_globally_shareable()
                && !project_local_dep_paths.contains(dep_path)
            {
                // A git / remote-tarball dep shared globally must be
                // materialized into its content-addressed GVS path so a
                // registry dependent's sibling symlink resolves. The
                // package index *defines* that path — the content
                // fingerprint is folded into the graph hash — so a
                // missing index is not a skippable cache hit the way a
                // per-project `file:` dep can be; silently continuing
                // would leave the GVS entry absent and dangle every
                // dependent (`require()` throwing `Cannot find module`).
                // Fail loudly, exactly like the registry pass below.
                //
                // There is deliberately no `store.load_index` fallback
                // here (unlike the registry pass): git/tarball indices
                // are never persisted by `(name, version, integrity)`,
                // because a prepared tree and its `--ignore-scripts` raw
                // checkout share that coordinate and the content
                // fingerprint is precisely what keeps them on separate
                // GVS paths. The fetch driver guarantees the index is
                // present by always re-importing source deps.
                let index = package_indices
                    .get(dep_path)
                    .ok_or_else(|| Error::MissingPackageIndex(dep_path.to_string()))?;
                self.ensure_shared_local_in_global_store(
                    &aube_dir,
                    dep_path,
                    pkg,
                    index,
                    &mut stats,
                    nested_link_targets.as_ref(),
                )?;
                continue;
            }
            let Some(index) = package_indices.get(dep_path) else {
                continue;
            };
            let aube_entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
            // `file:` directories and portals are mutable while their
            // dep_path is intentionally stable (it identifies the source
            // path, not one generation of its contents). A full install has
            // just re-imported the current tree, so replace the existing
            // materialization instead of treating the path-keyed entry as a
            // cache hit. The install-state warm path prevents this work when
            // the source fingerprint is unchanged.
            if self.force
                || matches!(local, LocalSource::Directory(_) | LocalSource::Portal(_))
                || aube_entry
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
            {
                try_remove_entry(&aube_entry);
                if aube_entry.exists() {
                    return Err(Error::Io(
                        aube_entry,
                        std::io::Error::other(
                            "failed to remove stale local dependency materialization",
                        ),
                    ));
                }
            }
            if !aube_entry.exists() {
                self.materialize_at(
                    &aube_dir.join(self.aube_dir_entry_name(dep_path)),
                    &aube_dir,
                    dep_path,
                    pkg,
                    index,
                    &mut stats,
                    false,
                    nested_link_targets.as_ref(),
                )?;
            } else {
                reconcile_local_entry_links(&aube_entry, pkg, nested_link_targets.as_ref())?;
                stats.packages_cached += 1;
            }
        }

        if self.use_global_virtual_store {
            use rayon::prelude::*;
            use rustc_hash::FxHashSet;

            // Serial pre-pass over every registry package. It already
            // walks the whole graph to pre-create parent directories, so
            // fold the two filename encodes each package needs into the
            // same pass and carry them into the par_iter:
            //   - `aube_dir_entry_name(dep_path)` for the local
            //     `.aube/<entry>` symlink, and
            //   - `virtual_store_subdir(dep_path)` for the shared-store
            //     target.
            // Both are pure functions of `dep_path` + builder state
            // (`hashes`/`virtual_store_dir_max_length` are fixed before
            // linking), so computing them once here and threading them
            // through removes the par_iter's recompute of the entry name
            // and the subdir, plus the subdir's third encode downstream
            // in `ensure_in_virtual_store`. Each `dep_path_to_filename`
            // is a `String` alloc + escape/uppercase scans, and a second
            // alloc + BLAKE3 short-hash on long/scoped/peer-context
            // names — a per-package CPU/alloc trim on every install.
            //
            // Pre-creating the parents (`aube_dir` itself plus one entry
            // per unique `@scope/`) once also keeps the par_iter off the
            // 1.4k `create_dir_all` stat syscalls. The parent set is tiny
            // (1-5 entries on a typical graph), so the serial pre-pass is
            // dwarfed by the per-package wins inside the par_iter.
            let mut step1_parents: FxHashSet<PathBuf> = FxHashSet::default();
            let mut step1_prep: Vec<(&String, &LockedPackage, String, String)> =
                Vec::with_capacity(graph.packages.len());
            for (dep_path, pkg) in &graph.packages {
                if pkg.local_source.is_some() {
                    continue;
                }
                let entry_name = self.aube_dir_entry_name(dep_path);
                let subdir = self.virtual_store_subdir(dep_path);
                let entry = aube_dir.join(&entry_name);
                if let Some(parent) = entry.parent() {
                    step1_parents.insert(parent.to_path_buf());
                }
                step1_prep.push((dep_path, pkg, entry_name, subdir));
            }
            for parent in &step1_parents {
                mkdirp(parent)?;
            }

            let link_parallelism = self.link_parallelism();
            let step1_timer = std::time::Instant::now();
            // Each GVS entry also reports the dependency links it now holds,
            // so the install state can record them without reading every
            // link back from disk. Windows reads its junction targets from
            // disk and skips this.
            //
            // The local links themselves are created after the parallel
            // pass, not inside it: they all land in `aube_dir`, and on
            // Linux concurrent creates in one directory, interleaved with
            // the lookups that classify its entries, contend on the
            // directory lock badly enough to run slower than creating
            // them one after another.
            type Step1Result<'g> = Result<
                (
                    LinkStats,
                    Option<(&'g String, Vec<(String, PathBuf)>)>,
                    Option<(&'g String, PendingLocalLink)>,
                ),
                Error,
            >;
            let step1_results: Vec<Step1Result<'_>> = with_link_pool(link_parallelism, || {
                step1_prep
                    .par_iter()
                    .map(|&(key, pkg, ref entry_name, ref subdir)| {
                        let dep_path = key.as_str();
                        let mut local_stats = LinkStats::default();
                        let local_aube_entry = aube_dir.join(entry_name);
                        let global_entry = self.virtual_store.join(subdir);
                        let project_local = project_local_dep_paths.contains(dep_path);

                        // Single readlink classifies the entry into one of
                        // three states and drives the whole per-package
                        // decision tree below. Avoids the double-check
                        // (`read_link` then `exists`) the previous version
                        // did and eliminates the unconditional
                        // `remove_dir`/`remove_file` pair on cold installs,
                        // which strace showed as ~1.4k ENOENT syscalls per
                        // install on the medium fixture.
                        let state = if project_local {
                            classify_local_entry_state(&local_aube_entry)
                        } else {
                            classify_entry_state(&local_aube_entry, &global_entry)
                        };
                        let state = self.forced_entry_state(state);

                        if matches!(state, EntryState::Fresh) {
                            local_stats.packages_cached += 1;
                            if project_local {
                                reconcile_local_entry_links(
                                    &local_aube_entry,
                                    pkg,
                                    nested_link_targets.as_ref(),
                                )?;
                                return Ok((local_stats, None, None));
                            }
                            let reconciled = self.reconcile_virtual_store_entry(
                                dep_path,
                                pkg,
                                nested_link_targets.as_ref(),
                            )?;
                            let targets = if cfg!(windows) {
                                None
                            } else {
                                recordable_dep_link_targets(reconciled)
                                    .map(|targets| (key, targets))
                            };
                            return Ok((local_stats, targets, None));
                        }

                        // Symlink is stale or missing. A shared entry that
                        // is already materialized only needs the local
                        // link, so check for it before touching the store:
                        // a fresh `node_modules` over a warm global virtual
                        // store then reads no package index at all.
                        let lookup = if project_local {
                            VirtualStoreLookup::Miss
                        } else {
                            self.virtual_store_hit(
                                dep_path,
                                subdir,
                                pkg,
                                &mut local_stats,
                                nested_link_targets.as_ref(),
                            )?
                        };
                        let lookup_hit = lookup.is_hit();
                        let reconciled_targets = match lookup {
                            VirtualStoreLookup::Hit { reconciled_targets } => reconciled_targets,
                            VirtualStoreLookup::Miss => None,
                        };
                        if !lookup_hit {
                            // Need the package index to (re)materialize.
                            // The install driver omits `package_indices`
                            // entries for packages on the fast path; load
                            // from the store on demand if this one slipped
                            // through. This keeps the fast-path safe
                            // against graph-hash changes that invalidate
                            // the symlink target (patches, engine bumps,
                            // `allowBuilds` flips).
                            let owned_index;
                            let index = match package_indices.get(dep_path) {
                                Some(idx) => idx,
                                None => {
                                    owned_index = self
                                        .store
                                        .load_index(
                                            pkg.registry_name(),
                                            &pkg.version,
                                            pkg.integrity.as_deref(),
                                        )
                                        .ok_or_else(|| {
                                            Error::MissingPackageIndex(dep_path.to_string())
                                        })?;
                                    &owned_index
                                }
                            };
                            if project_local {
                                if !matches!(state, EntryState::Missing) {
                                    try_remove_entry(&local_aube_entry);
                                }
                                self.materialize_at(
                                    &aube_dir.join(self.aube_dir_entry_name(dep_path)),
                                    &aube_dir,
                                    dep_path,
                                    pkg,
                                    index,
                                    &mut local_stats,
                                    false,
                                    nested_link_targets.as_ref(),
                                )?;
                                return Ok((local_stats, None, None));
                            }

                            self.materialize_into_virtual_store(
                                dep_path,
                                subdir,
                                pkg,
                                index,
                                &mut local_stats,
                                nested_link_targets.as_ref(),
                            )?;
                        }

                        // Only pay the removal syscalls when we actually
                        // have something to remove; the link itself is
                        // created after this pass.
                        let pending = PendingLocalLink {
                            target: global_entry,
                            link: local_aube_entry,
                            stale: matches!(state, EntryState::Stale),
                        };
                        let targets = if cfg!(windows) {
                            None
                        } else {
                            let targets = match reconciled_targets {
                                Some(targets) => targets,
                                None => self.virtual_store_dep_link_targets(
                                    dep_path,
                                    pkg,
                                    nested_link_targets.as_ref(),
                                )?,
                            };
                            recordable_dep_link_targets(targets).map(|targets| (key, targets))
                        };
                        Ok((local_stats, targets, Some((key, pending))))
                    })
                    .collect()
            });

            let mut dep_link_targets = BTreeMap::new();
            let mut pending_links = Vec::new();
            let mut linked_entries = rustc_hash::FxHashSet::default();
            for result in step1_results {
                let (local_stats, targets, pending) = result?;
                stats.packages_linked += local_stats.packages_linked;
                stats.packages_cached += local_stats.packages_cached;
                stats.files_linked += local_stats.files_linked;
                if let Some((dep_path, targets)) = targets {
                    dep_link_targets.insert(dep_path.clone(), targets);
                }
                if let Some((dep_path, pending)) = pending {
                    linked_entries.insert(dep_path.clone());
                    pending_links.push(pending);
                }
            }
            create_pending_local_links(&pending_links, link_parallelism)?;
            // Each link created above points at a shared entry whose
            // package directory step 1 just confirmed or placed. (A fresh
            // link is left out: only the link itself was checked.)
            *self
                .linked_aube_entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((aube_dir.to_path_buf(), linked_entries));
            // Windows junctions store normalized absolute targets that
            // don't compare equal to the computed ones; read them from disk.
            if cfg!(not(windows)) {
                *self
                    .gvs_dep_link_targets
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(dep_link_targets);
            }
            tracing::debug!("link:step1 (gvs populate) {:.1?}", step1_timer.elapsed());
        } else {
            use rayon::prelude::*;

            // `wipe_changed_patched_entries` above already removed any
            // `.aube/<dep_path>` whose patch fingerprint changed since
            // the last install, so the existence check below will fall
            // through to `materialize_at` for those packages and
            // pick up the current patch state. In per-project mode the
            // dep paths are already isolated, so we can materialize
            // them independently on the same rayon pool the gvs path
            // uses instead of rebuilding the whole tree serially.
            let link_parallelism = self.link_parallelism();
            let step1_results: Vec<Result<LinkStats, Error>> =
                with_link_pool(link_parallelism, || {
                    graph
                        .packages
                        .par_iter()
                        .filter_map(|(dep_path, pkg)| {
                            if pkg.local_source.is_some() {
                                return None;
                            }
                            Some((dep_path, pkg))
                        })
                        .map(|(dep_path, pkg)| {
                            let mut local_stats = LinkStats::default();
                            let aube_entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
                            if !self.force && aube_entry.exists() {
                                // Already in place from a previous run —
                                // count as cached. `install.rs`
                                // deliberately omits this dep_path from
                                // `package_indices` on the fast path, so
                                // do the existence check first.
                                local_stats.packages_cached += 1;
                                return Ok(local_stats);
                            }
                            // Entry missing — load the index. Fast path in
                            // `install.rs` skips `load_index` when
                            // `aube_entry` already exists; lazy-load here
                            // for the case where a patch / allowBuilds
                            // change invalidated the entry since.
                            let owned_index;
                            let index = match package_indices.get(dep_path) {
                                Some(idx) => idx,
                                None => {
                                    owned_index = self
                                        .store
                                        .load_index(
                                            pkg.registry_name(),
                                            &pkg.version,
                                            pkg.integrity.as_deref(),
                                        )
                                        .ok_or_else(|| {
                                            Error::MissingPackageIndex(dep_path.to_string())
                                        })?;
                                    &owned_index
                                }
                            };
                            self.materialize_replacing(
                                &aube_dir,
                                dep_path,
                                pkg,
                                index,
                                &mut local_stats,
                                nested_link_targets.as_ref(),
                            )?;
                            Ok(local_stats)
                        })
                        .collect()
                });

            for result in step1_results {
                let local_stats = result?;
                stats.packages_linked += local_stats.packages_linked;
                stats.packages_cached += local_stats.packages_cached;
                stats.files_linked += local_stats.files_linked;
            }
        }

        // Nothing under `node_modules` has changed yet beyond the
        // virtual store's own new entries, so this is the last point a
        // publish gate can stop the link without leaving a trace.
        self.pass_publish_gate()?;
        // The sweep waits for the gate so a stopped link keeps every
        // top-level entry.
        sweep_stale_top_level_entries(&nm, &root_dep_names, aube_dir_leaf.as_deref());

        // `virtualStoreOnly=true` skips Steps 2 + 3 — the
        // user-visible top-level `node_modules/<name>` symlinks and
        // the hoisting passes that target the same directory — but
        // Step 4 (the hidden `.aube/node_modules/` hoist) still runs
        // because that tree lives *inside* the virtual store and
        // packages walking up for undeclared deps need it. Anything
        // that walks the user-visible root tree (bin linking,
        // lifecycle scripts, the state sidecar) is the install
        // driver's responsibility to skip in this mode.
        if self.virtual_store_only {
            self.link_hidden_hoist(&aube_dir, &nm, graph)?;
            if let Err(e) = write_applied_patches(&nm, &curr_applied) {
                let sidecar = applied_patches_sidecar_name();
                tracing::error!(
                    code = aube_codes::errors::ERR_AUBE_PATCHES_TRACKING_WRITE,
                    "failed to write {sidecar}: {e}. next install may miss stale patched entries"
                );
            }
            return Ok(stats);
        }

        // Step 2: Create top-level entries as symlinks into .aube.
        // The .aube/<dep_path>/node_modules/ directory already contains the
        // package and sibling symlinks to its direct deps (set up by
        // materialize_at / ensure_in_virtual_store), so a single symlink at
        // node_modules/<name> gives Node everything it needs to resolve
        // transitive deps via its normal directory walk.
        use rayon::prelude::*;

        let root_deps: Vec<_> = graph.root_deps().to_vec();
        let link_parallelism = self.link_parallelism();
        let step2_timer = std::time::Instant::now();
        let results: Vec<Result<bool, Error>> = with_link_pool(link_parallelism, || {
            root_deps
                .par_iter()
                .map(|dep| {
                    crate::validate_package_link_name(&dep.name)?;
                    let target_dir = nm.join(&dep.name);

                    // `link:` direct deps point at the on-disk target with
                    // a plain symlink, bypassing `.aube/` entirely.
                    if let Some(pkg) = graph.packages.get(&dep.dep_path)
                        && let Some(LocalSource::Link(rel)) = pkg.local_source.as_ref()
                    {
                        let abs_target = project_dir.join(rel);
                        let link_parent = target_dir.parent().unwrap_or(&nm);
                        let rel_target =
                            pathdiff::diff_paths(&abs_target, link_parent).unwrap_or(abs_target);
                        if reconcile_dir_link(&target_dir, &rel_target)? {
                            return Ok(false);
                        }
                        if let Some(parent) = target_dir.parent() {
                            mkdirp(parent)?;
                        }
                        sys::create_dir_link(&rel_target, &target_dir)
                            .map_err(|e| Error::Io(target_dir.clone(), e))?;
                        return Ok(true);
                    }

                    // Verify the source actually exists in .aube before symlinking
                    let source_dir = aube_dir
                        .join(self.aube_dir_entry_name(&dep.dep_path))
                        .join("node_modules")
                        .join(&dep.name);
                    if !source_dir.exists() {
                        return Ok(false);
                    }

                    // Symlink target is relative to node_modules/<name>'s parent.
                    // For non-scoped packages the parent is node_modules/, but for
                    // scoped packages (e.g. @scope/name) it is node_modules/@scope/,
                    // so we must compute the relative path dynamically.
                    let link_parent = target_dir.parent().unwrap_or(&nm);
                    let rel_target = pathdiff::diff_paths(&source_dir, link_parent)
                        .unwrap_or_else(|| source_dir.clone());
                    // Target-aware reconcile: a version upgrade keeps the
                    // old `node_modules/<name>` symlink but it now points
                    // at a stale `.aube/<old-dep-path>`; we need to
                    // rewrite it to the new `.aube/<new-dep-path>`.
                    if reconcile_dir_link(&target_dir, &rel_target)? {
                        return Ok(false);
                    }
                    if let Some(parent) = target_dir.parent() {
                        mkdirp(parent)?;
                    }

                    sys::create_dir_link(&rel_target, &target_dir)
                        .map_err(|e| Error::Io(target_dir.clone(), e))?;

                    trace!("top-level: {}", dep.name);
                    Ok(true)
                })
                .collect()
        });

        for result in results {
            if result? {
                stats.top_level_linked += 1;
            }
        }
        tracing::debug!(
            "link:step2 (top-level symlinks) {:.1?}",
            step2_timer.elapsed()
        );

        // Step 3: public-hoist-pattern matches get surfaced to the
        // root first, then shamefully_hoist (if enabled) sweeps up
        // everything else. Both use first-write-wins so direct deps
        // keep their symlinks and the pattern-matched names take
        // precedence over the bulk hoist.
        if !self.public_hoist_patterns.is_empty() {
            self.hoist_remaining_into(
                &nm,
                &aube_dir,
                graph,
                &mut stats,
                "public-hoist",
                &|name| self.public_hoist_matches(name),
            )?;
        }
        if self.shamefully_hoist {
            self.hoist_remaining_into(&nm, &aube_dir, graph, &mut stats, "hoist", &|_| true)?;
        }

        // Step 4: populate (or sweep) the hidden modules tree under
        // `.aube/node_modules/`. This runs regardless of the root
        // hoist passes above — it targets a different consumer
        // (packages inside the virtual store walking up for
        // undeclared deps) and wouldn't interact with the
        // root-level symlinks even on name clashes.
        let step4_timer = std::time::Instant::now();
        self.link_hidden_hoist(&aube_dir, &nm, graph)?;
        tracing::debug!("link:step4 (hidden hoist) {:.1?}", step4_timer.elapsed());

        if let Err(e) = write_applied_patches(&nm, &curr_applied) {
            let sidecar = applied_patches_sidecar_name();
            tracing::error!(
                code = aube_codes::errors::ERR_AUBE_PATCHES_TRACKING_WRITE,
                "failed to write {sidecar}: {e}. next install may miss stale patched entries"
            );
        }
        Ok(stats)
    }

    /// Hoisted-mode workspace linker. Plans every physical importer as
    /// one tree rooted at the workspace's `node_modules/`, allowing the
    /// default unlimited mode to share compatible placements across
    /// importers while stricter hoisting limits retain local trees.
    fn link_workspace_hoisted(
        &self,
        root_dir: &Path,
        graph: &LockfileGraph,
        package_indices: &BTreeMap<String, PackageIndex>,
        workspace_dirs: &BTreeMap<String, PathBuf>,
    ) -> Result<LinkStats, Error> {
        let mut stats = LinkStats::default();
        let mut placements = HoistedPlacements::default();
        let mut importers = Vec::with_capacity(graph.importers.len());
        for (importer_path, deps) in &graph.importers {
            if !is_physical_importer(importer_path) {
                continue;
            }
            let importer_dir = if importer_path == "." {
                root_dir.to_path_buf()
            } else {
                // Collapse `..` segments lexically — a parent-relative
                // importer key (`../sibling`, possible when
                // `pnpm-workspace.yaml#packages` uses `../**`) needs
                // to land at the actual sibling dir before
                // `pathdiff`/`strip_prefix` see it. A member a symlink
                // relocates is planned where it really is, so Node can
                // reach what lands in its `node_modules`.
                crate::relocated_importer_dir(root_dir, importer_path).unwrap_or_else(|| {
                    aube_util::path::normalize_lexical(&root_dir.join(importer_path))
                })
            };
            // Workspace deps resolve through `workspace_dirs` rather
            // than going through the placement tree, so the hoisted
            // planner shouldn't try to copy their contents. Filter
            // them out of the seed set — we'll symlink them in a
            // post-pass below.
            //
            // Same gating as the isolated mode below: the resolver
            // omits a `LockedPackage` for workspace-resolved siblings,
            // so a name match plus a missing package entry is the
            // signal that the resolver picked the sibling. When the
            // resolved package IS in `graph.packages`, the resolver
            // pinned a registry version and the dep should follow the
            // normal hoisted-placement path (otherwise the post-pass
            // would silently substitute the local copy).
            let planner_deps: Vec<aube_lockfile::DirectDep> = deps
                .iter()
                .filter(|d| {
                    !workspace_dirs.contains_key(&d.name)
                        || graph.packages.contains_key(&d.dep_path)
                })
                .cloned()
                .collect();
            importers.push(hoisted::HoistedWorkspaceImporter {
                modules_dir: self.checked_modules_dir(&importer_dir)?,
                dependencies: planner_deps,
            });
        }
        hoisted::link_hoisted_workspace(
            self,
            root_dir,
            &importers,
            graph,
            package_indices,
            &mut stats,
            &mut placements,
        )?;

        // A placed package can depend on a workspace package too (the
        // workspace peer of a `file:` package). It may have been hoisted
        // to a directory the sibling's importer link does not cover, so
        // link the sibling inside the package's own `node_modules`.
        for (owner, _, name, ws_dir) in workspace_sibling_edges(graph, workspace_dirs) {
            crate::validate_package_link_name(name)?;
            for pkg_dir in placements.all_package_dirs(owner) {
                let link_path = pkg_dir.join("node_modules").join(name);
                // `link_path` always has a parent: it sits below `pkg_dir`.
                let link_parent = link_path.parent().unwrap_or(pkg_dir);
                mkdirp(link_parent)?;
                try_remove_entry(&link_path);
                let target = pathdiff::diff_paths(ws_dir, link_parent).unwrap_or(ws_dir.clone());
                sys::create_dir_link(&target, &link_path)
                    .map_err(|e| Error::Io(link_path.clone(), e))?;
            }
        }

        // Drop workspace deps in as symlinks, same as isolated mode.
        for (importer_path, deps) in &graph.importers {
            if !is_physical_importer(importer_path) {
                continue;
            }
            let importer_dir = if importer_path == "." {
                root_dir.to_path_buf()
            } else {
                crate::relocated_importer_dir(root_dir, importer_path).unwrap_or_else(|| {
                    aube_util::path::normalize_lexical(&root_dir.join(importer_path))
                })
            };
            let nm = self.checked_modules_dir(&importer_dir)?;
            if !self.hoist_workspace_packages {
                continue;
            }
            for dep in deps {
                crate::validate_package_link_name(&dep.name)?;
                let Some(ws_dir) = workspace_dirs.get(&dep.name) else {
                    continue;
                };
                // See planner_deps gating above: skip deps the
                // resolver actually pinned to a registry version.
                if graph.packages.contains_key(&dep.dep_path) {
                    continue;
                }
                let link_path = nm.join(&dep.name);
                if let Some(parent) = link_path.parent() {
                    mkdirp(parent)?;
                }
                try_remove_entry(&link_path);
                let link_parent = link_path.parent().unwrap_or(&nm);
                let target = pathdiff::diff_paths(ws_dir, link_parent).unwrap_or(ws_dir.clone());
                sys::create_dir_link(&target, &link_path)
                    .map_err(|e| Error::Io(link_path.clone(), e))?;
                stats.top_level_linked += 1;
            }
        }
        // Same rationale as the non-workspace hoisted path: sweep any
        // `.aube/node_modules/` left behind by a prior isolated
        // install so hoisted's dotfile-preserving cleanup doesn't
        // leak a stale hidden tree. Honors `virtualStoreDir`.
        let _ = crate::remove_dir_all_with_retry(&self.aube_dir_for(root_dir).join("node_modules"));
        stats.hoisted_placements = Some(placements);
        Ok(stats)
    }

    /// Link all packages for a workspace (multiple importers).
    ///
    /// Creates the shared `.aube/` virtual store at root, then for each workspace
    /// package creates `node_modules/` with its direct deps linked from the root `.aube/`.
    /// Workspace packages that depend on each other get symlinks to the package directory.
    pub fn link_workspace(
        &self,
        root_dir: &Path,
        graph: &LockfileGraph,
        package_indices: &BTreeMap<String, PackageIndex>,
        workspace_dirs: &BTreeMap<String, PathBuf>,
    ) -> Result<LinkStats, Error> {
        // A member a symlink relocates links from its real, absolute
        // location, which a relative root or workspace dir can't be
        // diffed against.
        let root_dir = aube_util::path::normalize_lexical(
            &std::path::absolute(root_dir).map_err(|e| Error::Io(root_dir.to_path_buf(), e))?,
        );
        let workspace_dirs = &workspace_dirs
            .iter()
            .map(|(name, dir)| {
                let dir = if dir.is_relative() {
                    std::path::absolute(dir).map_err(|e| Error::Io(dir.clone(), e))?
                } else {
                    dir.clone()
                };
                Ok((name.clone(), dir))
            })
            .collect::<Result<BTreeMap<_, _>, Error>>()?;
        self.checked_modules_dir(&root_dir)?;
        for importer_path in graph.importers.keys() {
            if !is_physical_importer(importer_path) || importer_path == "." {
                continue;
            }
            let importer_dir = aube_util::path::normalize_lexical(&root_dir.join(importer_path));
            self.checked_modules_dir(&importer_dir)?;
        }

        if matches!(self.node_linker, NodeLinker::Hoisted) {
            return self.link_workspace_hoisted(&root_dir, graph, package_indices, workspace_dirs);
        }

        let root_nm = self.checked_modules_dir(&root_dir)?;
        let aube_dir = self.aube_dir_for(&root_dir);

        mkdirp(&aube_dir)?;
        mkdirp(&root_nm)?;

        // Reclaim `.tmp-<pid>-*` dirs left by aborted installs, as
        // `link_all` does for a single project.
        sweep_stale_tmp_dirs(&aube_dir);

        let mut stats = LinkStats::default();

        // Patch reconciliation. Mirrors `link_all`'s logic: wipe
        // `.aube/<dep_path>` for any package whose patch fingerprint
        // changed between the previous and current install. Only
        // applies to per-project (non-gvs) mode because the gvs path
        // already folds patches into the hashed `.aube/<dep_path>`
        // name via `with_graph_hashes`.
        let prev_applied = read_applied_patches(&root_nm);
        let curr_applied = current_patch_hashes(&self.patches);
        wipe_changed_patched_entries(
            &aube_dir,
            graph,
            &prev_applied,
            &curr_applied,
            self.virtual_store_dir_max_length,
        );

        let project_local_dep_paths = self.project_local_dep_paths_for_graph(graph);
        let nested_link_targets =
            build_workspace_nested_link_targets(&root_dir, graph, workspace_dirs);
        let mut workspace_peer_links: BTreeMap<&str, Vec<(&str, &PathBuf)>> = BTreeMap::new();
        for (owner, _, name, ws_dir) in workspace_sibling_edges(graph, workspace_dirs) {
            workspace_peer_links
                .entry(owner)
                .or_default()
                .push((name, ws_dir));
        }

        // Step 1a: Materialize local (`file:` dir/tarball, `portal:`,
        // `exec:`) packages straight into the shared per-project
        // `.aube/`. They never participate in the global virtual store
        // since their source resolves against a path inside the
        // project. `link:` deps get no `.aube/` entry at all — step 2
        // symlinks directly to the target.
        //
        // Git and remote-tarball sources use the shared store unless
        // their dependency closure reaches a project-relative source.
        for (dep_path, pkg) in &graph.packages {
            let Some(ref local) = pkg.local_source else {
                continue;
            };
            if matches!(local, LocalSource::Link(_)) {
                continue;
            }
            if self.use_global_virtual_store
                && local.is_globally_shareable()
                && !project_local_dep_paths.contains(dep_path)
            {
                // See the matching block in `link_isolated`: a globally
                // shared git/tarball dep's index defines its
                // content-addressed GVS path, so a missing index must
                // fail loudly rather than dangle every dependent. No
                // `load_index` fallback — those indices aren't persisted
                // by coordinate (prepared vs raw checkout would collide).
                let index = package_indices
                    .get(dep_path)
                    .ok_or_else(|| Error::MissingPackageIndex(dep_path.to_string()))?;
                self.ensure_shared_local_in_global_store(
                    &aube_dir,
                    dep_path,
                    pkg,
                    index,
                    &mut stats,
                    nested_link_targets.as_ref(),
                )?;
                continue;
            }
            let Some(index) = package_indices.get(dep_path) else {
                continue;
            };
            let aube_entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
            if self.force
                || matches!(local, LocalSource::Directory(_) | LocalSource::Portal(_))
                || aube_entry
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
            {
                try_remove_entry(&aube_entry);
                if aube_entry.exists() {
                    return Err(Error::Io(
                        aube_entry,
                        std::io::Error::other(
                            "failed to remove stale local dependency materialization",
                        ),
                    ));
                }
            }
            if aube_entry.exists() {
                // A cached `file:` tarball entry keeps the workspace peer
                // link it was written with, which dangles once the workspace
                // package moves. Repoint just those links.
                for (name, ws_dir) in workspace_peer_links
                    .get(dep_path.as_str())
                    .into_iter()
                    .flatten()
                {
                    let link_path = aube_entry.join("node_modules").join(name);
                    if !reconcile_dir_link(&link_path, ws_dir)? {
                        if let Some(parent) = link_path.parent() {
                            mkdirp(parent)?;
                        }
                        sys::create_dir_link(ws_dir, &link_path)
                            .map_err(|e| Error::Io(link_path.clone(), e))?;
                    }
                }
                reconcile_local_entry_links(&aube_entry, pkg, nested_link_targets.as_ref())?;
                stats.packages_cached += 1;
                continue;
            }
            self.materialize_at(
                &aube_dir.join(self.aube_dir_entry_name(dep_path)),
                &aube_dir,
                dep_path,
                pkg,
                index,
                &mut stats,
                false,
                nested_link_targets.as_ref(),
            )?;
        }

        // Step 1b: Populate shared .aube virtual store at root for
        // registry packages. Mirrors `link_all`'s parallel +
        // Fresh/Missing/Stale state machine so warm re-runs are a
        // `readlink` per package instead of a recreate per package.
        if self.use_global_virtual_store {
            use rayon::prelude::*;
            use rustc_hash::FxHashSet;

            // Same precompute-once hoist as `link_all`'s step 1: the
            // serial parent-creation pre-pass already walks every
            // registry package, so derive each package's entry name and
            // virtual-store subdir here and thread them into the
            // par_iter, removing the par_iter's recompute of both and the
            // subdir's third encode in `ensure_in_virtual_store`. See the
            // matching block in `link_all` for the full rationale.
            let mut step1_parents: FxHashSet<PathBuf> = FxHashSet::default();
            let mut step1_prep: Vec<(&String, &LockedPackage, String, String)> =
                Vec::with_capacity(graph.packages.len());
            for (dep_path, pkg) in &graph.packages {
                if pkg.local_source.is_some() {
                    continue;
                }
                let entry_name = self.aube_dir_entry_name(dep_path);
                let subdir = self.virtual_store_subdir(dep_path);
                let entry = aube_dir.join(&entry_name);
                if let Some(parent) = entry.parent() {
                    step1_parents.insert(parent.to_path_buf());
                }
                step1_prep.push((dep_path, pkg, entry_name, subdir));
            }
            for parent in &step1_parents {
                mkdirp(parent)?;
            }

            let link_parallelism = self.link_parallelism();
            let step1_timer = std::time::Instant::now();
            let step1_results: Vec<Result<LinkStats, Error>> =
                with_link_pool(link_parallelism, || {
                    step1_prep
                        .par_iter()
                        .map(|&(dep_path, pkg, ref entry_name, ref subdir)| {
                            let dep_path = dep_path.as_str();
                            let mut local_stats = LinkStats::default();
                            let local_aube_entry = aube_dir.join(entry_name);
                            let global_entry = self.virtual_store.join(subdir);
                            let project_local = project_local_dep_paths.contains(dep_path);

                            let state = if project_local {
                                classify_local_entry_state(&local_aube_entry)
                            } else {
                                classify_entry_state(&local_aube_entry, &global_entry)
                            };
                            let state = self.forced_entry_state(state);

                            if matches!(state, EntryState::Fresh) {
                                if project_local {
                                    reconcile_local_entry_links(
                                        &local_aube_entry,
                                        pkg,
                                        nested_link_targets.as_ref(),
                                    )?;
                                } else {
                                    self.reconcile_virtual_store_entry(
                                        dep_path,
                                        pkg,
                                        nested_link_targets.as_ref(),
                                    )?;
                                }
                                local_stats.packages_cached += 1;
                                return Ok(local_stats);
                            }

                            // See the `link_all` counterpart: a shared entry
                            // that is already materialized needs no index.
                            let hit = !project_local
                                && self
                                    .virtual_store_hit(
                                        dep_path,
                                        subdir,
                                        pkg,
                                        &mut local_stats,
                                        nested_link_targets.as_ref(),
                                    )?
                                    .is_hit();
                            if !hit {
                                let owned_index;
                                let index = match package_indices.get(dep_path) {
                                    Some(idx) => idx,
                                    None => {
                                        owned_index = self
                                            .store
                                            .load_index(
                                                pkg.registry_name(),
                                                &pkg.version,
                                                pkg.integrity.as_deref(),
                                            )
                                            .ok_or_else(|| {
                                                Error::MissingPackageIndex(dep_path.to_string())
                                            })?;
                                        &owned_index
                                    }
                                };
                                if project_local {
                                    if !matches!(state, EntryState::Missing) {
                                        try_remove_entry(&local_aube_entry);
                                    }
                                    self.materialize_at(
                                        &aube_dir.join(self.aube_dir_entry_name(dep_path)),
                                        &aube_dir,
                                        dep_path,
                                        pkg,
                                        index,
                                        &mut local_stats,
                                        false,
                                        nested_link_targets.as_ref(),
                                    )?;
                                    return Ok(local_stats);
                                }

                                self.materialize_into_virtual_store(
                                    dep_path,
                                    subdir,
                                    pkg,
                                    index,
                                    &mut local_stats,
                                    nested_link_targets.as_ref(),
                                )?;
                            }

                            // A real directory is possible here too; see
                            // the `link_all` counterpart.
                            if matches!(state, EntryState::Stale) {
                                try_remove_entry(&local_aube_entry);
                            }
                            // Parent dirs were pre-created above the
                            // par_iter; no per-package `mkdirp` here.
                            sys::create_dir_link(&global_entry, &local_aube_entry)
                                .map_err(|e| Error::Io(local_aube_entry.clone(), e))?;
                            Ok(local_stats)
                        })
                        .collect()
                });

            for result in step1_results {
                let local_stats = result?;
                stats.packages_linked += local_stats.packages_linked;
                stats.packages_cached += local_stats.packages_cached;
                stats.files_linked += local_stats.files_linked;
            }
            tracing::debug!(
                "link_workspace:step1 (gvs populate) {:.1?}",
                step1_timer.elapsed()
            );
        } else {
            use rayon::prelude::*;

            let link_parallelism = self.link_parallelism();
            let step1_results: Vec<Result<LinkStats, Error>> =
                with_link_pool(link_parallelism, || {
                    graph
                        .packages
                        .par_iter()
                        .filter_map(|(dep_path, pkg)| {
                            if pkg.local_source.is_some() {
                                return None;
                            }
                            Some((dep_path, pkg))
                        })
                        .map(|(dep_path, pkg)| {
                            let mut local_stats = LinkStats::default();
                            let aube_entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
                            if !self.force && aube_entry.exists() {
                                local_stats.packages_cached += 1;
                                return Ok(local_stats);
                            }
                            let owned_index;
                            let index = match package_indices.get(dep_path) {
                                Some(idx) => idx,
                                None => {
                                    owned_index = self
                                        .store
                                        .load_index(
                                            pkg.registry_name(),
                                            &pkg.version,
                                            pkg.integrity.as_deref(),
                                        )
                                        .ok_or_else(|| {
                                            Error::MissingPackageIndex(dep_path.to_string())
                                        })?;
                                    &owned_index
                                }
                            };
                            self.materialize_replacing(
                                &aube_dir,
                                dep_path,
                                pkg,
                                index,
                                &mut local_stats,
                                nested_link_targets.as_ref(),
                            )?;
                            Ok(local_stats)
                        })
                        .collect()
                });

            for result in step1_results {
                let local_stats = result?;
                stats.packages_linked += local_stats.packages_linked;
                stats.packages_cached += local_stats.packages_cached;
                stats.files_linked += local_stats.files_linked;
            }
        }

        // As in `link_all`: the last point a publish gate can stop the
        // link before any `node_modules` entry changes.
        self.pass_publish_gate()?;

        // `virtualStoreOnly=true` skips per-importer node_modules
        // population and the root-level hoisting passes, but the
        // hidden `.aube/node_modules/` hoist (Step 4 below) still
        // runs because it lives *inside* the virtual store. Bin
        // linking and lifecycle scripts for the top-level importers
        // are the install driver's responsibility to skip in this
        // mode.
        if self.virtual_store_only {
            // Sweep root_nm of any user-visible entries a prior
            // (non-virtualStoreOnly) install left behind. With the
            // default `virtualStoreDir`, `.aube/` lives directly
            // under `root_nm` and must be preserved. Custom
            // `virtualStoreDir` overrides put `.aube/` outside the
            // sweep zone already.
            let aube_dir_leaf: Option<std::ffi::OsString> =
                if aube_dir.parent() == Some(root_nm.as_path()) {
                    aube_dir.file_name().map(|s| s.to_owned())
                } else {
                    None
                };
            if let Ok(entries) = std::fs::read_dir(&root_nm) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with('.') {
                        continue;
                    }
                    if aube_dir_leaf.as_deref() == Some(name.as_os_str()) {
                        continue;
                    }
                    try_remove_entry(&entry.path());
                }
            }
            // Physical importers (workspace members, npm file links)
            // keep their own visible `node_modules/<name>` links.
            for importer_path in graph.importers.keys() {
                if importer_path == "." || !is_physical_importer(importer_path) {
                    continue;
                }
                let importer_dir = crate::relocated_importer_dir(&root_dir, importer_path)
                    .unwrap_or_else(|| {
                        aube_util::path::normalize_lexical(&root_dir.join(importer_path))
                    });
                let Ok(entries) = std::fs::read_dir(importer_dir.join(&self.modules_dir_name))
                else {
                    continue;
                };
                for entry in entries.flatten() {
                    if entry.path() != aube_dir
                        && !entry.file_name().to_string_lossy().starts_with('.')
                    {
                        try_remove_entry(&entry.path());
                    }
                }
            }
            self.link_hidden_hoist(&aube_dir, &root_nm, graph)?;
            if let Err(e) = write_applied_patches(&root_nm, &curr_applied) {
                let sidecar = applied_patches_sidecar_name();
                tracing::error!(
                    code = aube_codes::errors::ERR_AUBE_PATCHES_TRACKING_WRITE,
                    "failed to write {sidecar}: {e}. next install may miss stale patched entries"
                );
            }
            return Ok(stats);
        }

        // Step 2a: Per-importer setup — ensure each importer's
        // `node_modules/` exists and sweep entries no longer in that
        // importer's direct deps. Cheap serial work (workspace
        // importers count is small; the expensive symlink syscalls
        // run in parallel below). For the root importer we also
        // expand the preserve set with `shamefullyHoist` /
        // `publicHoistPattern` matches so the hoist passes that run
        // after Step 2 don't redo work they'd have preserved.
        let aube_dir_leaf_root: Option<std::ffi::OsString> =
            if aube_dir.parent() == Some(root_nm.as_path()) {
                aube_dir.file_name().map(|s| s.to_owned())
            } else {
                None
            };

        for (importer_path, deps) in &graph.importers {
            if !is_physical_importer(importer_path) {
                continue;
            }
            let nm = if importer_path == "." {
                root_nm.clone()
            } else {
                // Same lexical-normalization rationale as the hoisted
                // path above: a `../sibling` importer key has to land
                // at the actual sibling's `node_modules` rather than
                // `<root>/../sibling/node_modules`, otherwise
                // `pathdiff` produces a symlink target with the wrong
                // depth (one extra `..` per uncollapsed segment).
                aube_util::path::normalize_lexical(
                    &root_dir.join(importer_path).join(&self.modules_dir_name),
                )
            };
            if importer_path != "." {
                mkdirp(&nm)?;
            }

            let mut preserve: std::collections::HashSet<&str> =
                deps.iter().map(|d| d.name.as_str()).collect();
            if importer_path == "." {
                if self.shamefully_hoist {
                    for pkg in graph.packages.values() {
                        preserve.insert(pkg.name.as_str());
                    }
                } else if !self.public_hoist_patterns.is_empty() {
                    for pkg in graph.packages.values() {
                        if pkg.local_source.is_none() && self.public_hoist_matches(&pkg.name) {
                            preserve.insert(pkg.name.as_str());
                        }
                    }
                }
            }
            let aube_leaf_here = if importer_path == "." {
                aube_dir_leaf_root.as_deref()
            } else {
                None
            };
            sweep_stale_top_level_entries(&nm, &preserve, aube_leaf_here);
        }

        // Step 2b: Create top-level symlinks in parallel.
        // Flatten (importer, dep) pairs so every symlink syscall
        // runs through the rayon pool — 3k+ serial
        // `create_dir_link` calls was the second-biggest slice of
        // the workspace install phase before this change.
        use rayon::prelude::*;

        #[derive(Clone)]
        struct Step2Task<'a> {
            importer_path: &'a str,
            nm: PathBuf,
            /// `nm` where the importer really is, when a symlink puts it
            /// somewhere other than its workspace path.
            real_nm: Option<PathBuf>,
            dep: &'a aube_lockfile::DirectDep,
        }
        let tasks: Vec<Step2Task<'_>> = graph
            .importers
            .iter()
            .filter(|(importer_path, _)| is_physical_importer(importer_path))
            .flat_map(|(importer_path, deps)| {
                let nm = if importer_path == "." {
                    root_nm.clone()
                } else {
                    // Same lexical-normalization rationale as
                    // `link_workspace_hoisted` above: parent-relative
                    // importer keys must collapse before `pathdiff`
                    // computes the top-level symlink target.
                    aube_util::path::normalize_lexical(
                        &root_dir.join(importer_path).join(&self.modules_dir_name),
                    )
                };
                let real_nm = crate::relocated_importer_dir(&root_dir, importer_path)
                    .map(|dir| dir.join(&self.modules_dir_name));
                deps.iter().map(move |dep| Step2Task {
                    importer_path: importer_path.as_str(),
                    nm: nm.clone(),
                    real_nm: real_nm.clone(),
                    dep,
                })
            })
            .collect();

        let link_parallelism = self.link_parallelism();
        let step2_timer = std::time::Instant::now();
        let step2_results: Vec<Result<bool, Error>> = with_link_pool(link_parallelism, || {
            tasks
                .par_iter()
                .map(|task| {
                    let Step2Task {
                        importer_path,
                        nm,
                        real_nm,
                        dep,
                    } = task;
                    // `dedupeDirectDeps`: non-root importer dep
                    // already covered by the root symlink +
                    // parent-directory walk. A link the member kept
                    // from an earlier, different version would shadow
                    // the root's, so clear it. A member a symlink puts
                    // elsewhere may never reach the root's link.
                    if self.dedupe_direct_deps
                        && real_nm.is_none()
                        && crate::dedupe_skips_member_link(&graph.importers, importer_path, dep)
                    {
                        crate::validate_package_link_name(&dep.name)?;
                        let link_path = nm.join(&dep.name);
                        try_remove_entry(&link_path);
                        // Nothing recreates it, and install state tracks
                        // only the root's link, so a survivor would go
                        // unnoticed.
                        if link_path.symlink_metadata().is_ok() {
                            return Err(Error::Io(
                                link_path,
                                std::io::Error::other(
                                    "failed to remove a dependency link that dedupeDirectDeps replaces with the root's",
                                ),
                            ));
                        }
                        return Ok(false);
                    }

                    crate::validate_package_link_name(&dep.name)?;
                    // Node resolves from where the importer really is, so
                    // its links are made there, relative to that location.
                    let nm = real_nm.as_ref().unwrap_or(nm);
                    let link_path = nm.join(&dep.name);

                    // Workspace dep (`workspace:` protocol or bare
                    // semver that satisfies the sibling's version):
                    // link straight into the sibling package dir.
                    //
                    // Gate on the resolver's decision, not just the
                    // name match. The resolver omits a `LockedPackage`
                    // entry for workspace-resolved siblings (the
                    // `workspace_packages` branch in resolve.rs only
                    // pushes a `DirectDep`, never inserts into
                    // `resolved`), so a `dep_path` with no package
                    // entry means "resolver picked the sibling". When
                    // the package IS in `graph.packages`, the resolver
                    // pinned a registry version — even if a sibling
                    // shares the name, the user's spec didn't
                    // satisfy it (e.g. `is-positive: "2.0.0"` with a
                    // workspace sibling at `3.0.0`). Falling through
                    // to the registry branch in that case prevents the
                    // linker from silently substituting an
                    // incompatible local copy for the resolved
                    // version recorded in the lockfile.
                    if workspace_dirs.contains_key(&dep.name)
                        && !graph.packages.contains_key(&dep.dep_path)
                    {
                        let ws_dir = &workspace_dirs[&dep.name];
                        if !self.hoist_workspace_packages {
                            return Ok(false);
                        }
                        let link_parent = link_path.parent().unwrap_or(nm);
                        let rel_target =
                            pathdiff::diff_paths(ws_dir, link_parent).unwrap_or(ws_dir.clone());
                        if reconcile_dir_link(&link_path, &rel_target)? {
                            return Ok(false);
                        }
                        if let Some(parent) = link_path.parent() {
                            mkdirp(parent)?;
                        }
                        create_dir_link_idempotent(&rel_target, &link_path)?;
                        return Ok(true);
                    }

                    // `link:` dep — absolute path relative to `root_dir`.
                    if let Some(locked) = graph.packages.get(&dep.dep_path)
                        && let Some(LocalSource::Link(rel)) = locked.local_source.as_ref()
                    {
                        let abs_target = root_dir.join(rel);
                        let link_parent = link_path.parent().unwrap_or(nm);
                        let rel_target =
                            pathdiff::diff_paths(&abs_target, link_parent).unwrap_or(abs_target);
                        if reconcile_dir_link(&link_path, &rel_target)? {
                            return Ok(false);
                        }
                        if let Some(parent) = link_path.parent() {
                            mkdirp(parent)?;
                        }
                        create_dir_link_idempotent(&rel_target, &link_path)?;
                        return Ok(true);
                    }

                    // Regular registry dep — symlink to the root
                    // `.aube/<dep_path>/node_modules/<name>`.
                    let source_dir = aube_dir
                        .join(self.aube_dir_entry_name(&dep.dep_path))
                        .join("node_modules")
                        .join(&dep.name);
                    if !source_dir.exists() {
                        return Ok(false);
                    }
                    let link_parent = link_path.parent().unwrap_or(nm);
                    let rel_target = pathdiff::diff_paths(&source_dir, link_parent)
                        .unwrap_or_else(|| source_dir.clone());
                    if reconcile_dir_link(&link_path, &rel_target)? {
                        return Ok(false);
                    }
                    if let Some(parent) = link_path.parent() {
                        mkdirp(parent)?;
                    }
                    create_dir_link_idempotent(&rel_target, &link_path)?;
                    trace!("workspace top-level: {} -> {}", dep.name, importer_path);
                    Ok(true)
                })
                .collect()
        });
        for result in step2_results {
            if result? {
                stats.top_level_linked += 1;
            }
        }
        tracing::debug!(
            "link_workspace:step2 (top-level symlinks) {:.1?}",
            step2_timer.elapsed()
        );

        // Hoisting passes run against the *root* importer only —
        // pnpm never hoists into nested workspace packages. Run the
        // selective public-hoist-pattern first so matched names take
        // precedence, then `shamefully_hoist` sweeps up everything
        // else.
        if !self.public_hoist_patterns.is_empty() {
            self.hoist_remaining_into(
                &root_nm,
                &aube_dir,
                graph,
                &mut stats,
                "workspace public-hoist",
                &|name| self.public_hoist_matches(name),
            )?;
        }
        if self.shamefully_hoist {
            self.hoist_remaining_into(
                &root_nm,
                &aube_dir,
                graph,
                &mut stats,
                "workspace hoist",
                &|_| true,
            )?;
        }

        // Hidden hoist is shared across importers, so a single sweep
        // here is sufficient for the whole workspace.
        self.link_hidden_hoist(&aube_dir, &root_nm, graph)?;

        if let Err(e) = write_applied_patches(&root_nm, &curr_applied) {
            let sidecar = applied_patches_sidecar_name();
            tracing::error!(
                code = aube_codes::errors::ERR_AUBE_PATCHES_TRACKING_WRITE,
                "failed to write {sidecar}: {e}. next install may miss stale patched entries"
            );
        }
        Ok(stats)
    }

    /// Populate (or sweep) the project's hidden modules directory at
    /// `aube_dir/node_modules/<name>`. When `self.hoist` is enabled,
    /// walks every non-local package in the graph and creates a symlink
    /// for names that match `hoist_patterns` into each corresponding
    /// virtual-store package entry. When disabled, wipes the directory
    /// so previously-hoisted symlinks don't keep resolving through
    /// Node's parent walk.
    ///
    /// Unlike `hoist_remaining_into`, this writes into a private
    /// sibling of `.aube/<dep_path>/` rather than the visible root
    /// `node_modules/`. Packages inside the virtual store (e.g.
    /// `.aube/react@18/node_modules/react/`) walk up through
    /// `.aube/node_modules/` during require resolution, which is the
    /// only consumer of these links — nothing inside the user's own
    /// `node_modules/<name>` view is affected.
    ///
    /// The global virtual store gets no hidden hoist. A package resolved
    /// through its real path there walks up into a directory every
    /// project on the machine shares, so any link in it would expose one
    /// project's packages to another's. Older releases wrote one, so
    /// global-virtual-store installs remove it.
    fn link_hidden_hoist(
        &self,
        aube_dir: &Path,
        root_nm: &Path,
        graph: &LockfileGraph,
    ) -> Result<(), Error> {
        if self.use_global_virtual_store {
            // Either store can be configured inside a directory being
            // removed, which must not take the installed packages with it.
            let stores = [aube_dir, self.virtual_store.as_path()];
            remove_old_shared_hoist(&self.virtual_store.join("node_modules"), &stores);
            // `virtualStoreDir` can name the global store or a directory
            // above it. A hoist there is on the walk-up path of every
            // project's packages, so it is the shared hoist again.
            if contains_dir(aube_dir, &self.virtual_store) {
                remove_old_shared_hoist(&aube_dir.join("node_modules"), &stores);
                return Ok(());
            }
        }
        // `virtual_store_only` never creates the root links, so the
        // parent walk would find nothing there for the root deps.
        let reserve_root_deps =
            !self.virtual_store_only && root_links_reachable_from(aube_dir, root_nm);
        let hidden = aube_dir.join("node_modules");
        // FxHashSet over the borrowed name (lives for the lockfile graph
        // lifetime) drops the SipHash overhead and the per-insert
        // `String` clone the `HashSet<String>` version forced.
        let mut claimed: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();
        let packages: Vec<_> = if self.hoist {
            // Like pnpm's `hoistGraph`, never shadow the root importer's
            // direct deps when a store package's parent walk reaches the
            // root `node_modules/` after this tree. When it can't (a
            // `virtualStoreDir` outside the project), the direct deps
            // (depth 0) stay eligible instead.
            if reserve_root_deps {
                claimed.extend(graph.root_deps().iter().map(|d| d.name.as_str()));
            }
            let depths = hidden_hoist_depths(graph);
            let mut candidates: Vec<_> = graph
                .packages
                .iter()
                .filter(|(_, pkg)| pkg.local_source.is_none() && self.hoist_matches(&pkg.name))
                .map(|(dep_path, pkg)| {
                    let depth = depths.get(dep_path.as_str()).copied().unwrap_or(u32::MAX);
                    (depth, dep_path, pkg)
                })
                .collect();
            // Shallowest version wins a name, ties broken by dep path
            // (BTree order is already sorted, so a stable sort on depth
            // keeps it), like pnpm's depth-then-node-id ordering.
            candidates.sort_by_key(|(depth, _, _)| *depth);
            candidates
                .into_iter()
                .filter_map(|(_, dep_path, pkg)| {
                    claimed.insert(pkg.name.as_str()).then_some((dep_path, pkg))
                })
                .collect()
        } else {
            Vec::new()
        };

        if !self.hoist {
            // Previous install may have populated this tree with
            // hoist=true. Drop entries so Node doesn't keep resolving
            // phantom deps through the stale symlinks.
            remove_hidden_hoist_tree(&hidden);
            return Ok(());
        }
        // Names removed from this graph are dropped while correctly
        // targeted links are kept. A tree that isn't there yet holds no
        // links to check, so every entry below is known to be missing.
        let hidden_was_absent = std::fs::symlink_metadata(&hidden).is_err();
        let hoisted: rustc_hash::FxHashSet<&str> =
            packages.iter().map(|(_, pkg)| pkg.name.as_str()).collect();
        sweep_stale_hidden_hoist_entries(&hidden, &hoisted);
        if packages.is_empty() {
            return Ok(());
        }
        // Create the tree's directories once, before the parallel pass, so
        // no entry needs its own parent `mkdirp` and no two threads race to
        // create the same `@scope/`.
        mkdirp(&hidden)?;
        let mut scopes: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();
        for (_, pkg) in &packages {
            if let Some((scope, _)) = pkg.name.split_once('/')
                && scopes.insert(scope)
            {
                mkdirp(&hidden.join(scope))?;
            }
        }
        // Names differing only by case (`JSONStream` / `jsonstream`) share
        // one path on a case-insensitive filesystem. Those are linked
        // serially afterwards, in graph order, so the later one replaces
        // the earlier exactly as a fully serial pass would; every other
        // entry is its own name, so the links go out on the linker pool.
        // Serially this was ~80 ms of a 120 ms link phase on a 1.2k-package
        // install.
        let mut folded: rustc_hash::FxHashMap<String, usize> = rustc_hash::FxHashMap::default();
        for (_, pkg) in &packages {
            *folded.entry(pkg.name.to_lowercase()).or_default() += 1;
        }
        let (case_colliding, independent): (Vec<_>, Vec<_>) = packages
            .iter()
            .partition(|(_, pkg)| folded[&pkg.name.to_lowercase()] > 1);
        // On case-insensitive filesystems, two case-colliding names can
        // address the same hidden link. If a later package's source is
        // missing, it must not remove a link just placed for an earlier
        // package whose source is still present.
        let mut valid_collision_sources: rustc_hash::FxHashMap<
            String,
            rustc_hash::FxHashSet<PathBuf>,
        > = rustc_hash::FxHashMap::default();
        for &&(dep_path, pkg) in &case_colliding {
            let source_dir = aube_dir
                .join(self.aube_dir_entry_name(dep_path))
                .join("node_modules")
                .join(&pkg.name);
            if let Ok(canonical_source) = source_dir.canonicalize() {
                valid_collision_sources
                    .entry(pkg.name.to_lowercase())
                    .or_default()
                    .insert(canonical_source);
            }
        }
        use rayon::prelude::*;
        // Where `pkg` is hoisted to and the link text that points at its
        // source, or `None` when its source isn't materialized.
        // Only trust step 1's record for the `.aube` dir it just
        // populated; taking it keeps a later link from reusing it.
        let linked_aube_entries = self
            .linked_aube_entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .filter(|(dir, _)| dir == aube_dir)
            .map(|(_, entries)| entries)
            .unwrap_or_default();
        let plan_one =
            |(dep_path, pkg): &&(&String, &LockedPackage)| -> (PathBuf, Option<PathBuf>) {
                let source_dir = aube_dir
                    .join(self.aube_dir_entry_name(dep_path))
                    .join("node_modules")
                    .join(&pkg.name);
                let target_dir = hidden.join(&pkg.name);
                let source_linked = linked_aube_entries.contains(dep_path.as_str());
                if !source_linked && !source_dir.exists() {
                    return (target_dir, None);
                }
                let link_parent = target_dir.parent().unwrap_or(&hidden);
                let rel_target = pathdiff::diff_paths(&source_dir, link_parent)
                    .unwrap_or_else(|| source_dir.clone());
                (target_dir, Some(rel_target))
            };
        // Make `target_dir` a link to `rel_target`. `known_missing` skips
        // the first reconcile for a link this pass already found absent.
        let ensure_link =
            |target_dir: &Path, rel_target: &Path, known_missing: bool| -> Result<(), Error> {
                if !known_missing && reconcile_dir_link(target_dir, rel_target)? {
                    return Ok(());
                }
                match sys::create_dir_link(rel_target, target_dir) {
                    Ok(()) => Ok(()),
                    // A case-colliding peer may hold the name already.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        if !reconcile_dir_link(target_dir, rel_target)? {
                            sys::create_dir_link(rel_target, target_dir)
                                .map_err(|e| Error::Io(target_dir.to_path_buf(), e))?;
                        }
                        Ok(())
                    }
                    Err(e) => Err(Error::Io(target_dir.to_path_buf(), e)),
                }
            };
        let publish_one =
            |target_dir: &Path, rel_target: Option<&Path>, name: &str, known_missing| {
                if let Some(rel_target) = rel_target {
                    ensure_link(target_dir, rel_target, known_missing)?;
                    trace!("hidden-hoist: {}", target_dir.display());
                } else {
                    let points_to_live_collision =
                        target_dir.canonicalize().ok().is_some_and(|target| {
                            valid_collision_sources
                                .get(&name.to_lowercase())
                                .is_some_and(|targets| targets.contains(&target))
                        });
                    if !points_to_live_collision {
                        try_remove_entry(target_dir);
                    }
                }
                Ok::<(), Error>(())
            };
        let link_one = |entry: &&(&String, &LockedPackage)| -> Result<(), Error> {
            let (target_dir, rel_target) = plan_one(entry);
            publish_one(&target_dir, rel_target.as_deref(), &entry.1.name, false)
        };
        // Intentionally not counted in `stats.top_level_linked`. That
        // counter reflects the user-visible root `node_modules/<name>`
        // entries; hidden-hoist symlinks live under `.aube/node_modules/`
        // and are only reached via Node's parent-directory walk from
        // inside the virtual store, not from the user's own code.
        if cfg!(windows) {
            with_link_pool(self.link_parallelism(), || {
                independent.par_iter().try_for_each(link_one)
            })?;
        } else {
            // The project's own hidden hoist directory belongs to this
            // install alone. Check every entry in parallel, then publish
            // changes one at a time: links share a parent
            // directory, where concurrent creates interleaved with those
            // lookups contend on its lock (see `create_pending_local_links`).
            let pending: Vec<_> = with_link_pool(self.link_parallelism(), || {
                independent
                    .par_iter()
                    .filter_map(|entry| {
                        let (target_dir, rel_target) = plan_one(entry);
                        if hidden_was_absent {
                            return rel_target
                                .map(|target| (target_dir, Some(target), &entry.1.name, true));
                        }
                        let known_missing = match rel_target.as_ref() {
                            Some(target) => match std::fs::read_link(&target_dir) {
                                Ok(existing) if existing == *target => return None,
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                                _ => false,
                            },
                            None => false,
                        };
                        Some((target_dir, rel_target, &entry.1.name, known_missing))
                    })
                    .collect()
            });
            for (target_dir, rel_target, name, known_missing) in &pending {
                publish_one(target_dir, rel_target.as_deref(), name, *known_missing)?;
            }
        }
        case_colliding.iter().try_for_each(link_one)
    }

    /// Shared `shamefully_hoist` implementation. For every non-local
    /// package in the graph, create a symlink at `nm/<pkg.name>`
    /// pointing at the matching `.aube/<dep_path>/node_modules/<pkg.name>`
    /// entry.
    ///
    /// Two separate "first-write-wins" protections apply:
    ///
    /// - **Direct deps always win over hoisted transitives.** Names
    ///   that appear in `graph.root_deps()` were placed (or
    ///   deliberately skipped) by Step 2 and must never be overwritten
    ///   by a hoist pass — that would silently swap `node_modules/foo`
    ///   from the version the user pinned to whatever transitive
    ///   happened to sort first.
    /// - **Within the hoist pass, BTree iteration order is the
    ///   tiebreaker across versions.** The `claimed` set records
    ///   names we already hoisted this call so a later iteration with
    ///   the same name (different `dep_path`) doesn't clobber the
    ///   first winner.
    ///
    /// For everything else the caller gets a *target-aware* reconcile:
    /// an existing symlink at `nm/<name>` that points at the version
    /// this iteration wants is kept; one pointing at a stale
    /// `.aube/<old-dep-path>/` (leftover from a prior install whose
    /// hoisted version has since changed) is replaced. The old
    /// plain-`exists?` check here kept stale entries because the
    /// surrounding linker used to wipe `nm` unconditionally — now that
    /// we sweep surgically, hoist has to cope with partial priors.
    ///
    /// `trace_label` distinguishes the `link_all` vs `link_workspace`
    /// callers in `-v` output.
    fn hoist_remaining_into(
        &self,
        nm: &Path,
        aube_dir: &Path,
        graph: &LockfileGraph,
        stats: &mut LinkStats,
        trace_label: &str,
        select: &dyn Fn(&str) -> bool,
    ) -> Result<(), Error> {
        // Root direct-dep names. Populated from the importer map
        // rather than an opaque "touched by Step 2" signal so a direct
        // dep that *failed* to place (missing `source_dir.exists()`,
        // workspace toggle, etc.) still reserves its slot — pnpm
        // doesn't hoist over a direct dep even when the direct dep
        // couldn't be installed.
        let direct_dep_names: std::collections::HashSet<&str> =
            graph.root_deps().iter().map(|d| d.name.as_str()).collect();

        // FxHashSet over the borrowed name (lives for the lockfile graph
        // lifetime) drops the SipHash overhead and the per-insert
        // `String` clone the `HashSet<String>` version forced.
        let mut claimed: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();

        for (dep_path, pkg) in &graph.packages {
            if pkg.local_source.is_some() {
                continue;
            }
            if !select(&pkg.name) {
                continue;
            }
            // Direct deps always win over hoisting.
            if direct_dep_names.contains(pkg.name.as_str()) {
                continue;
            }
            // First-writer-wins within the hoist pass: if an earlier
            // iteration already hoisted this name, later iterations
            // with the same name don't overwrite it.
            if !claimed.insert(pkg.name.as_str()) {
                continue;
            }
            let source_dir = aube_dir
                .join(self.aube_dir_entry_name(dep_path))
                .join("node_modules")
                .join(&pkg.name);
            if !source_dir.exists() {
                // Don't remove `name` from `claimed` — another
                // iteration for the same name would also find its
                // `source_dir` missing (the `.aube` populate phase
                // runs before hoist for every package), and leaving
                // the name claimed preserves the existing symlink
                // (whatever it points at) instead of repeatedly
                // probing for a materialization that isn't coming.
                continue;
            }
            let target_dir = nm.join(&pkg.name);
            let link_parent = target_dir.parent().unwrap_or(nm);
            let rel_target = pathdiff::diff_paths(&source_dir, link_parent)
                .unwrap_or_else(|| source_dir.clone());
            if reconcile_dir_link(&target_dir, &rel_target)? {
                continue;
            }
            if let Some(parent) = target_dir.parent() {
                mkdirp(parent)?;
            }
            sys::create_dir_link(&rel_target, &target_dir)
                .map_err(|e| Error::Io(target_dir.clone(), e))?;
            trace!("{trace_label}: {}", pkg.name);
            stats.top_level_linked += 1;
        }
        Ok(())
    }

    /// Whether linking `graph` into `project_dir` would remove, replace
    /// or repoint a virtual-store entry that is already there before
    /// [`with_publish_gate`](Self::with_publish_gate) is asked. The
    /// existing entry is what the installed links reach, so a caller
    /// that must leave no trace of a refused link has to wait for its
    /// verdict first when this is true. It reads the same links and
    /// markers the link itself reads and answers true when unsure.
    /// Call it after the graph hashes and patches are set, since both
    /// change which entries count as stale. Pass the `workspace_dirs`
    /// given to [`link_workspace`](Self::link_workspace), or `None` for
    /// [`link_all`](Self::link_all): an entry that stays can still have
    /// its `link:` and workspace links repointed before the gate.
    pub fn changes_installed_entries_before_gate(
        &self,
        project_dir: &Path,
        graph: &LockfileGraph,
        workspace_dirs: Option<&BTreeMap<String, PathBuf>>,
    ) -> bool {
        use rayon::prelude::*;
        if self.force || matches!(self.node_linker, NodeLinker::Hoisted) {
            return true;
        }
        let Ok(modules_dir) = self.checked_modules_dir(project_dir) else {
            return true;
        };
        // A changed patch wipes its entries ahead of the gate.
        if read_applied_patches(&modules_dir) != current_patch_hashes(&self.patches) {
            return true;
        }
        let aube_dir = self.aube_dir_for(&aube_util::path::normalize_lexical(project_dir));
        let project_local = self.project_local_dep_paths_for_graph(graph);
        // The same targets `link_all` and `link_workspace` reconcile an
        // entry's nested links against, built from the same paths.
        let (nested_link_targets, peer_links) = match workspace_dirs {
            None => (
                build_nested_link_targets(&aube_util::path::normalize_lexical(project_dir), graph),
                BTreeMap::new(),
            ),
            Some(workspace_dirs) => {
                let absolute = |dir: &Path| std::path::absolute(dir).ok();
                let Some(root_dir) = absolute(project_dir) else {
                    return true;
                };
                let Some(workspace_dirs) = workspace_dirs
                    .iter()
                    .map(|(name, dir)| Some((name.clone(), absolute(dir)?)))
                    .collect::<Option<BTreeMap<_, _>>>()
                else {
                    return true;
                };
                let targets = build_workspace_nested_link_targets(
                    &aube_util::path::normalize_lexical(&root_dir),
                    graph,
                    &workspace_dirs,
                );
                let mut peer_links: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
                for (owner, _, name, ws_dir) in workspace_sibling_edges(graph, &workspace_dirs) {
                    peer_links
                        .entry(owner.to_string())
                        .or_default()
                        .push((name.to_string(), ws_dir.clone()));
                }
                (targets, peer_links)
            }
        };
        let nested_links_change = |entry: &Path, dep_path: &str, pkg: &LockedPackage| {
            if nested_link_targets.is_none() && peer_links.is_empty() {
                return false;
            }
            // A missing entry is new, which the rollback removes, and a
            // linked one points into a shared store these passes leave alone.
            if !entry
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
            {
                return false;
            }
            let nm = entry.join("node_modules");
            let peer_changes = peer_links
                .get(dep_path)
                .into_iter()
                .flatten()
                .any(|(name, ws_dir)| !dir_link_matches(&nm.join(name), ws_dir));
            peer_changes
                || nested_link_targets.as_ref().is_some_and(|targets| {
                    pkg.dependencies.iter().any(|(dep_name, dep_version)| {
                        dep_name != &pkg.name
                            && targets
                                .get(&aube_lockfile::dep_edge_key(dep_name, dep_version))
                                .is_some_and(|target| !dir_link_matches(&nm.join(dep_name), target))
                    })
                })
        };
        graph.packages.par_iter().any(|(dep_path, pkg)| {
            let entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
            if nested_links_change(&entry, dep_path, pkg) {
                return true;
            }
            let shared = self.use_global_virtual_store
                && !project_local.contains(dep_path)
                && pkg
                    .local_source
                    .as_ref()
                    .is_none_or(LocalSource::is_globally_shareable);
            match &pkg.local_source {
                Some(LocalSource::Link(_)) => false,
                // Rebuilt on every link: their dep_path names a source
                // path, not one generation of its contents.
                Some(LocalSource::Directory(_) | LocalSource::Portal(_)) => {
                    entry.symlink_metadata().is_ok()
                }
                // A shared entry pointing anywhere but its current
                // shared-store path is repointed, e.g. after the engine
                // or build policy moved a build-allowed package's hash.
                _ if shared => {
                    let expected = self.virtual_store.join(self.virtual_store_subdir(dep_path));
                    matches!(classify_entry_state(&entry, &expected), EntryState::Stale)
                }
                Some(_) => entry
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.file_type().is_symlink()),
                None if self.use_global_virtual_store => {
                    matches!(classify_local_entry_state(&entry), EntryState::Stale)
                }
                // A dangling link is replaced in place.
                None => entry.symlink_metadata().is_ok() && !entry.exists(),
            }
        })
    }

    fn project_local_dep_paths_for_graph(
        &self,
        graph: &LockfileGraph,
    ) -> std::borrow::Cow<'_, BTreeSet<String>> {
        if !self.use_global_virtual_store {
            return std::borrow::Cow::Owned(BTreeSet::new());
        }
        let mut selected = match &self.precomputed_project_local_dep_paths {
            Some(selected) => std::borrow::Cow::Borrowed(selected.as_ref()),
            None => std::borrow::Cow::Owned(project_local_dependency_closure(graph)),
        };
        if !self.project_local_dep_paths.is_empty() {
            selected
                .to_mut()
                .extend(self.project_local_dep_paths.iter().cloned());
        }
        selected
    }
}

/// Packages with project-relative sources and all their dependents must stay
/// in the project. Their source paths do not identify content across projects,
/// and a shared dependent cannot link back into one project's virtual store.
pub fn project_local_dependency_closure(graph: &LockfileGraph) -> BTreeSet<String> {
    project_local_dependency_closure_with_seeds(graph, std::iter::empty())
}

/// Include additional project-local packages and their dependents, for
/// compatibility transforms that cannot operate on shared store entries.
pub fn project_local_dependency_closure_with_seeds(
    graph: &LockfileGraph,
    additional_seeds: impl IntoIterator<Item = String>,
) -> BTreeSet<String> {
    let mut selected: BTreeSet<String> = additional_seeds.into_iter().collect();
    selected.extend(
        graph
            .packages
            .iter()
            .filter(|(_, pkg)| {
                pkg.local_source
                    .as_ref()
                    .is_some_and(|s| !s.is_globally_shareable())
            })
            .map(|(key, _)| key.clone()),
    );
    if selected.is_empty() {
        return selected;
    }

    let mut parents = rustc_hash::FxHashMap::default();
    for (key, pkg) in &graph.packages {
        for (name, tail) in &pkg.dependencies {
            let child =
                aube_lockfile::resolve_dep_edge(name, tail, |k| graph.packages.contains_key(k))
                    .unwrap_or_else(|| aube_lockfile::dep_edge_key(name, tail));
            parents.entry(child).or_insert_with(Vec::new).push(key);
        }
    }
    let mut pending: VecDeque<_> = selected.iter().cloned().collect();
    while let Some(child) = pending.pop_front() {
        if let Some(dependents) = parents.get(&child) {
            for parent in dependents {
                if !selected.contains(*parent) {
                    selected.insert((*parent).clone());
                    pending.push_back((*parent).clone());
                }
            }
        }
    }
    selected
}

/// Build a `dep_path → absolute on-disk target` map for every
/// `LocalSource::Link` in the graph. Returned `None` when the graph
/// has no link entries (vast majority of installs), so the materialize
/// hot path can short-circuit without a per-dep lookup.
pub fn build_nested_link_targets(
    project_dir: &Path,
    graph: &LockfileGraph,
) -> Option<BTreeMap<String, PathBuf>> {
    build_workspace_nested_link_targets(project_dir, graph, &BTreeMap::new())
}

/// [`build_nested_link_targets`] plus every workspace package that a
/// per-project local package (for example a `file:` directory) depends on
/// without a `packages:` entry of its own. The resolver records only a
/// `DirectDep` for workspace siblings, so such an edge has no other way to
/// find its directory.
pub fn build_workspace_nested_link_targets(
    project_dir: &Path,
    graph: &LockfileGraph,
    workspace_dirs: &BTreeMap<String, PathBuf>,
) -> Option<BTreeMap<String, PathBuf>> {
    let mut map: BTreeMap<String, PathBuf> = graph
        .packages
        .iter()
        .filter_map(|(dp, pkg)| match pkg.local_source.as_ref() {
            Some(LocalSource::Link(rel)) => Some((dp.clone(), project_dir.join(rel))),
            _ => None,
        })
        .collect();
    for (_, key, _, dir) in workspace_sibling_edges(graph, workspace_dirs) {
        map.insert(key, dir.clone());
    }
    if map.is_empty() { None } else { Some(map) }
}

/// Retarget the `link:` and workspace dependency links of a current
/// project-local entry. The entry itself stays valid when such an edge moves
/// (a workspace member renamed its directory), but its link would still
/// point at the old location.
fn reconcile_local_entry_links(
    entry: &Path,
    pkg: &LockedPackage,
    nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
) -> Result<(), Error> {
    let Some(targets) = nested_link_targets else {
        return Ok(());
    };
    let nm = entry.join("node_modules");
    for (dep_name, dep_version) in &pkg.dependencies {
        if dep_name == &pkg.name {
            continue;
        }
        let Some(target) = targets.get(&aube_lockfile::dep_edge_key(dep_name, dep_version)) else {
            continue;
        };
        crate::validate_package_link_name(dep_name)?;
        let link = nm.join(dep_name);
        if !reconcile_dir_link(&link, target)? {
            create_dir_link_idempotent(target, &link)?;
        }
    }
    Ok(())
}

/// Whether a package materialized under `aube_dir` finds the root links
/// in `root_nm` through Node's parent-directory walk. The walk checks
/// `<ancestor>/node_modules` for each ancestor of the package's real
/// path, so `root_nm` must be named `node_modules` and its parent must
/// contain `aube_dir`.
fn root_links_reachable_from(aube_dir: &Path, root_nm: &Path) -> bool {
    let Some(project_dir) = root_nm.parent() else {
        return false;
    };
    if root_nm.file_name() != Some(std::ffi::OsStr::new("node_modules")) {
        return false;
    }
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canonical(aube_dir).starts_with(canonical(project_dir))
}

/// Remove a hidden hoist that packages of several projects can reach,
/// warning if it survives. Keeps it, with a warning, when one of `stores`
/// is inside.
fn remove_old_shared_hoist(hidden: &Path, stores: &[&Path]) {
    if stores.iter().any(|store| contains_dir(hidden, store)) {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_GVS_HIDDEN_HOIST_NOT_REMOVED,
            "not removing {}: a virtual store is configured inside it. packages in the global \
             virtual store may resolve other projects' dependencies; move `virtualStoreDir` or \
             `globalVirtualStoreDir` out of this directory",
            hidden.display()
        );
        return;
    }
    if let Err(e) = remove_shared_hidden_hoist(hidden) {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_GVS_HIDDEN_HOIST_NOT_REMOVED,
            "failed to remove {}: {e}. packages in the global virtual store can still \
             resolve other projects' dependencies until it is deleted",
            hidden.display()
        );
    }
}

/// Whether `dir` is `ancestor` or sits below it once symlinks are
/// resolved.
fn contains_dir(ancestor: &Path, dir: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    real(dir).starts_with(real(ancestor))
}

/// Shortest distance of each dep path from any importer: an importer's
/// direct deps are depth 0, their deps depth 1, and so on. Packages no
/// importer reaches are absent.
fn hidden_hoist_depths(graph: &LockfileGraph) -> rustc_hash::FxHashMap<&str, u32> {
    let mut depths: rustc_hash::FxHashMap<&str, u32> = rustc_hash::FxHashMap::default();
    let mut queue = std::collections::VecDeque::new();
    for dep in graph.importers.values().flatten() {
        if let Some((dep_path, _)) = graph.packages.get_key_value(&dep.dep_path)
            && !depths.contains_key(dep_path.as_str())
        {
            depths.insert(dep_path, 0);
            queue.push_back(dep_path);
        }
    }
    while let Some(parent) = queue.pop_front() {
        let depth = depths[parent.as_str()] + 1;
        for (name, tail) in &graph.packages[parent].dependencies {
            let Some(child) =
                aube_lockfile::resolve_dep_edge(name, tail, |k| graph.packages.contains_key(k))
            else {
                continue;
            };
            if let Some((child, _)) = graph.packages.get_key_value(&child)
                && !depths.contains_key(child.as_str())
            {
                depths.insert(child, depth);
                queue.push_back(child);
            }
        }
    }
    depths
}

/// Dependency edges of per-project local packages whose target is a
/// workspace package with no `packages:` entry:
/// `(owner dep_path, target dep_path, name, workspace dir)`. Registry, git
/// and tarball packages are excluded: they can live in the global virtual
/// store, where a project-specific workspace directory must not be baked
/// into an entry other projects share.
fn workspace_sibling_edges<'a>(
    graph: &'a LockfileGraph,
    workspace_dirs: &'a BTreeMap<String, PathBuf>,
) -> impl Iterator<Item = (&'a str, String, &'a str, &'a PathBuf)> {
    graph
        .packages
        .iter()
        .filter(|(_, pkg)| {
            !workspace_dirs.is_empty()
                && pkg
                    .local_source
                    .as_ref()
                    .is_some_and(|local| !local.is_globally_shareable())
        })
        .flat_map(move |(owner, pkg)| {
            pkg.dependencies.iter().filter_map(move |(name, tail)| {
                let dir = workspace_dirs.get(name)?;
                let key = format!("{name}@{tail}");
                (!graph.packages.contains_key(&key)).then_some((
                    owner.as_str(),
                    key,
                    name.as_str(),
                    dir,
                ))
            })
        })
}

/// The dependency links of a global virtual-store entry that are safe to
/// record without reading them back. Sibling links are relative paths fixed
/// by the entry's hashed name, so whichever install placed the entry wrote
/// the same ones. A `link:` transitive's absolute target is specific to the
/// project that wrote it, and an entry placed by another install (a lost
/// rename race) may hold that project's path, so such entries are read from
/// disk instead.
fn recordable_dep_link_targets(targets: Vec<(String, PathBuf)>) -> Option<Vec<(String, PathBuf)>> {
    targets
        .iter()
        .all(|(_, target)| target.is_relative())
        .then_some(targets)
}

/// A `node_modules/.aube/<entry>` link that link step 1 decided to
/// (re)create, pointing at its global virtual-store entry.
struct PendingLocalLink {
    target: PathBuf,
    link: PathBuf,
    /// Something other than the expected link is in the way and has to
    /// be removed first.
    stale: bool,
}

/// Create step 1's local links. Their parents were created before the
/// parallel pass, so this only removes what is in the way and links.
///
/// On Unix the links are created one after another: they all share a
/// parent directory, and concurrent creates there serialize on its lock
/// and were measured slower than a plain loop on tmpfs, ext4 and
/// overlayfs. Windows junctions cost far more per link, so they keep
/// the link pool.
fn create_pending_local_links(pending: &[PendingLocalLink], threads: usize) -> Result<(), Error> {
    let create = |entry: &PendingLocalLink| -> Result<(), Error> {
        // Besides a stale link (an NTFS junction on Windows), the entry
        // can be a real directory: a copy of the project that followed
        // its links (Windows Explorer, `cp -rL`) leaves one, and creating
        // the link over it fails with EEXIST. `try_remove_entry` clears
        // every shape without following links, as `materialize.rs`
        // already does.
        if entry.stale {
            try_remove_entry(&entry.link);
        }
        sys::create_dir_link(&entry.target, &entry.link)
            .map_err(|e| Error::Io(entry.link.clone(), e))
    };
    if cfg!(windows) {
        use rayon::prelude::*;
        with_link_pool(threads, || pending.par_iter().try_for_each(create))
    } else {
        let _ = threads;
        pending.iter().try_for_each(create)
    }
}

#[cfg(test)]
mod recordable_dep_link_targets_tests {
    use super::recordable_dep_link_targets;
    use std::path::PathBuf;

    #[test]
    fn keeps_relative_sibling_links() {
        let targets = vec![(
            "bar".to_string(),
            PathBuf::from("../../bar@2.0.0/node_modules/bar"),
        )];
        assert_eq!(recordable_dep_link_targets(targets.clone()), Some(targets));
    }

    #[test]
    fn leaves_project_specific_link_targets_to_disk() {
        let absolute = std::env::temp_dir().join("project/libs/local");
        let targets = vec![
            (
                "bar".to_string(),
                PathBuf::from("../../bar@2.0.0/node_modules/bar"),
            ),
            ("local".to_string(), absolute),
        ];
        assert_eq!(recordable_dep_link_targets(targets), None);
    }
}
