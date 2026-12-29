use super::lockfile_dir::{
    rebase_local_sources_between, rebase_member_lockfile, records_paths_like_pnpm,
};
use crate::commands::workspace_importer_path;
use jdx_err::{Context, err};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub(crate) struct WorkspaceInstallPlan {
    pub workspace_packages: Vec<PathBuf>,
    pub has_workspace: bool,
    pub is_workspace_project: bool,
    pub link_all_workspace_importers: bool,
    pub manifests: Vec<(String, aube_manifest::PackageJson)>,
    pub ws_package_versions: HashMap<String, String>,
    pub ws_dirs: BTreeMap<String, PathBuf>,
    pub lifecycle_manifests: Vec<(String, aube_manifest::PackageJson)>,
}

impl WorkspaceInstallPlan {
    /// The plan for a project considered on its own: the root importer,
    /// no members. `rebuild` falls back to this when the workspace
    /// layout can't be read, so a single unreadable member manifest
    /// can't take down a repair command.
    pub(crate) fn root_only(cwd: &Path, root_manifest: &aube_manifest::PackageJson) -> Self {
        let mut ws_dirs = BTreeMap::new();
        let mut ws_package_versions = HashMap::new();
        if let Some(ref name) = root_manifest.name {
            let version = root_manifest.version.as_deref().unwrap_or("0.0.0");
            ws_package_versions.insert(name.clone(), version.to_string());
            ws_dirs.insert(name.clone(), cwd.to_path_buf());
        }
        let manifests = vec![(".".to_string(), root_manifest.clone())];
        Self {
            workspace_packages: Vec::new(),
            has_workspace: false,
            is_workspace_project: false,
            link_all_workspace_importers: false,
            lifecycle_manifests: manifests.clone(),
            manifests,
            ws_package_versions,
            ws_dirs,
        }
    }
}

pub(crate) fn discover_workspace_plan(
    cwd: &Path,
    root_manifest: &aube_manifest::PackageJson,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    workspace_filter: &aube_workspace::selector::EffectiveFilter,
) -> jdx_err::Result<WorkspaceInstallPlan> {
    // `--ignore-workspace` installs just this project, even at a workspace
    // root, so its members and workspace-ness are not discovered.
    let ignore_workspace = crate::dirs::ignore_workspace();
    let workspace_packages = if ignore_workspace {
        Vec::new()
    } else {
        aube_workspace::find_workspace_packages(cwd)
            .map_err(jdx_err::Report::diagnostic)
            .wrap_err("failed to discover workspace packages")?
    };
    let recursive_install = aube_settings::resolved::recursive_install(settings_ctx);
    let has_workspace = !workspace_packages.is_empty();
    // Distinct from `has_workspace`: `is_workspace_project` stays
    // true when every workspace sub-package was just removed from
    // disk but the workspace yaml / `workspaces` field is still in
    // place. The lockfile drift check needs this stronger signal so
    // it still prunes orphan importer entries on the all-packages-
    // gone boundary, where `manifests` collapses to `[(".", root)]`
    // and looks indistinguishable from a non-workspace install.
    let is_workspace_project = !ignore_workspace && aube_workspace::is_workspace_project_root(cwd);
    let link_all_workspace_importers =
        has_workspace && (recursive_install || !workspace_filter.is_empty());

    let mut manifests = vec![(".".to_string(), root_manifest.clone())];
    let mut ws_package_versions = HashMap::new();
    let mut ws_dirs = BTreeMap::new();

    // Include the root package itself as a workspace target so
    // sub-packages can use `workspace:*` to depend on it. The
    // directory entry is needed for the linker to create symlinks
    // into child packages' node_modules.
    if let Some(ref name) = root_manifest.name {
        let version = root_manifest.version.as_deref().unwrap_or("0.0.0");
        ws_package_versions.insert(name.clone(), version.to_string());
        ws_dirs.insert(name.clone(), cwd.to_path_buf());
    }

    if has_workspace {
        let project_name = root_manifest.name.as_deref().unwrap_or("(unnamed)");
        tracing::debug!(
            "Workspace: {} packages for {project_name}",
            workspace_packages.len()
        );
        for pkg_dir in &workspace_packages {
            let pkg_manifest = aube_manifest::PackageJson::from_path(&pkg_dir.join("package.json"))
                .map_err(jdx_err::Report::diagnostic)
                .wrap_err_with(|| format!("failed to read {}/package.json", pkg_dir.display()))?;

            // Importer key uses forward slash. pnpm lockfile convention
            // is always `/`. `pathdiff` lets workspace globs reach into
            // parent trees while still writing relative importer keys.
            let rel_path = pathdiff::diff_paths(pkg_dir, cwd)
                .unwrap_or_else(|| pkg_dir.clone())
                .to_string_lossy()
                .replace('\\', "/");

            if let Some(ref name) = pkg_manifest.name {
                // pnpm accepts workspace members without versions. Use
                // "0.0.0" so workspace protocol and bare `*` links can
                // still resolve locally while specific ranges fail when
                // they should.
                let version = pkg_manifest.version.as_deref().unwrap_or("0.0.0");
                ws_package_versions.insert(name.clone(), version.to_string());
                ws_dirs.insert(name.clone(), pkg_dir.clone());
                tracing::debug!("  {name}@{version} ({rel_path})");
            }

            // `pnpm-workspace.yaml: packages: ["."]` expands to the
            // root itself; skip the empty relative path because `"."`
            // is already seeded above.
            if !rel_path.is_empty() {
                manifests.push((rel_path, pkg_manifest));
            }
        }
    }

    let lifecycle_manifests = if has_workspace && link_all_workspace_importers {
        order_lifecycle_manifests(
            manifests
                .iter()
                .filter(|(importer, _)| aube_linker::is_physical_importer(importer))
                .cloned()
                .collect(),
        )
    } else {
        vec![(".".to_string(), root_manifest.clone())]
    };

    Ok(WorkspaceInstallPlan {
        workspace_packages,
        has_workspace,
        is_workspace_project,
        link_all_workspace_importers,
        manifests,
        ws_package_versions,
        ws_dirs,
        lifecycle_manifests,
    })
}

pub(super) fn filter_graph_to_workspace_selection(
    workspace_root: &std::path::Path,
    workspace_packages: &[std::path::PathBuf],
    graph: &aube_lockfile::LockfileGraph,
    filters: &aube_workspace::selector::EffectiveFilter,
) -> jdx_err::Result<aube_lockfile::LockfileGraph> {
    let selected = aube_workspace::selector::select_workspace_packages(
        workspace_root,
        workspace_packages,
        filters,
    )
    .map_err(|e| err!("invalid --filter selector: {e}"))?;
    if selected.is_empty() {
        return Err(err!(
            "{}: filter {filters:?} did not match any workspace package",
            aube_util::cmd("install")
        ));
    }
    let mut keep_importers = std::collections::BTreeSet::new();
    if graph.importers.contains_key(".") {
        keep_importers.insert(".".to_string());
    }
    for pkg in selected {
        keep_importers.insert(workspace_importer_path(workspace_root, &pkg.dir)?);
    }
    let importers: std::collections::BTreeMap<String, Vec<aube_lockfile::DirectDep>> = graph
        .importers
        .iter()
        .filter(|(importer, _)| keep_importers.contains(*importer))
        .map(|(importer, deps)| (importer.clone(), deps.clone()))
        .collect();
    let filtered = aube_lockfile::LockfileGraph {
        importers,
        ..graph.clone()
    };
    Ok(filtered.filter_deps(|_| true))
}

/// The set of importer keys whose per-project lockfiles a filtered
/// install should (re)write, or `None` for an unfiltered install (write
/// every importer).
///
/// pnpm parity: `pnpm --filter <pkg> install` under
/// `sharedWorkspaceLockfile=false` only writes the selected project(s)'
/// lockfiles — it does not create or rewrite the workspace root's
/// lockfile (nor unrelated members') as a side effect of a scoped
/// command. The link pass still keeps the root importer for its own
/// dependencies (see [`filter_graph_to_workspace_selection`]), but the
/// lockfile write must stay scoped to exactly what the selector matched,
/// so the root's lockfile is only written when the root itself is
/// selected (`select_workspace_packages` adds it only on a matching
/// filter). Keys use the same `.`/relative form as the importer keys in
/// `manifests` (see [`crate::commands::workspace_importer_path`]).
pub(super) fn per_project_write_selection(
    workspace_root: &Path,
    workspace_packages: &[PathBuf],
    workspace_filter: &aube_workspace::selector::EffectiveFilter,
) -> jdx_err::Result<Option<std::collections::BTreeSet<String>>> {
    if workspace_filter.is_empty() {
        return Ok(None);
    }
    let selected = aube_workspace::selector::select_workspace_packages(
        workspace_root,
        workspace_packages,
        workspace_filter,
    )
    .map_err(|e| err!("invalid --filter selector: {e}"))?;
    let mut keys = std::collections::BTreeSet::new();
    for pkg in &selected {
        keys.insert(workspace_importer_path(workspace_root, &pkg.dir)?);
    }
    Ok(Some(keys))
}

pub(super) fn importer_project_dir(
    workspace_root: &std::path::Path,
    importer_path: &str,
) -> std::path::PathBuf {
    if importer_path == "." {
        workspace_root.to_path_buf()
    } else {
        // Lexically collapse `..` from the join so a parent-relative
        // importer key (`../sibling`, written by `find_workspace_packages`
        // when `pnpm-workspace.yaml#packages` uses `../**`) lands at
        // the actual sibling directory rather than `<root>/../sibling`.
        // Downstream consumers — `pathdiff` for symlink targets and
        // `strip_prefix` for ancestor checks — give wrong results
        // against an unnormalized path with embedded `..` segments.
        aube_util::path::normalize_lexical(&workspace_root.join(importer_path))
    }
}

/// The lockfile graph an install starts from.
pub(super) struct LoadedLockfile {
    pub graph: aube_lockfile::LockfileGraph,
    pub kind: aube_lockfile::LockfileKind,
    /// Why the per-project lockfiles can't be trusted as one graph, when
    /// `sharedWorkspaceLockfile=false`. Always `None` for a single file.
    pub conflict: Option<String>,
}

/// Read every project's lockfile under `sharedWorkspaceLockfile=false`
/// into one graph keyed by importer path, so frozen checks, version
/// reuse and linking see the same shape a shared lockfile would give.
///
/// Each member ships its own lockfile (written by
/// [`write_per_project_lockfiles`]) whose sole importer is `.`; it is
/// re-keyed to the member's path and its package closure merged in. A
/// member's lockfile wins over an entry `root` carries for it, which can
/// only be left over from a shared layout. `root` is absent for a
/// config-only workspace root, which gets an empty `.` importer. Returns
/// `NotFound` when no project has a lockfile.
pub(super) fn merge_project_lockfiles(
    workspace_root: &std::path::Path,
    root: Result<(aube_lockfile::LockfileGraph, aube_lockfile::LockfileKind), aube_lockfile::Error>,
    manifests: &[(String, aube_manifest::PackageJson)],
    options: aube_lockfile::ParseOptions,
) -> Result<LoadedLockfile, aube_lockfile::Error> {
    let mut merged = match root {
        Ok((graph, kind)) => Some(LoadedLockfile {
            graph,
            kind,
            conflict: None,
        }),
        Err(aube_lockfile::Error::NotFound(_)) => None,
        Err(e) => return Err(e),
    };
    // A root lockfile left over from a shared layout also holds records
    // for members. Start from what the root project itself locks, so those
    // leftovers can neither shadow nor contradict a member's own lockfile.
    let mut leftover = None;
    if let Some(loaded) = &mut merged {
        let own = loaded
            .graph
            .subset_to_importer(".", |_| true)
            .map(|subset| subset.packages)
            .unwrap_or_default();
        leftover = Some((loaded.kind, loaded.graph.clone()));
        loaded.graph.packages = own;
    }
    let root_selected = crate::commands::selected_lockfile_kind(workspace_root)?;
    let mut recorded = Recorded::default();
    if let Some(loaded) = &merged {
        recorded.add(loaded.kind, &loaded.graph);
    }
    let mut conflicted = None;
    let mut without_lockfile = Vec::new();
    for (importer_path, manifest) in manifests {
        if importer_path == "." {
            continue;
        }
        let member_dir = importer_project_dir(workspace_root, importer_path);
        let selected = crate::commands::selected_lockfile_kind(&member_dir)?.or(root_selected);
        let (mut member, kind) = match aube_lockfile::parse_lockfile_with_project_root(
            &member_dir,
            &member_dir,
            manifest,
            options,
            selected,
        ) {
            Ok(parsed) => parsed,
            Err(aube_lockfile::Error::NotFound(_)) => {
                without_lockfile.push(importer_path);
                continue;
            }
            Err(e) => {
                if !aube_lockfile::active_lockfile_has_conflict_markers_selecting(
                    &member_dir,
                    selected,
                ) {
                    return Err(e);
                }
                tracing::debug!("skipping conflicted lockfile of {importer_path}: {e}");
                conflicted = Some(format!("{importer_path}: lockfile has merge conflicts"));
                continue;
            }
        };
        rebase_member_lockfile(&mut member, workspace_root, &member_dir);
        let deps = member.importers.remove(".").unwrap_or_default();
        let skipped = member.skipped_optional_dependencies.remove(".");
        let extra = member.workspace_extra_fields.remove(".");
        let loaded = merged.get_or_insert_with(|| {
            let mut graph = member.clone();
            graph.importers.clear();
            graph.packages.clear();
            retain_root_runtimes(&mut graph, manifests, manifest);
            LoadedLockfile {
                graph,
                kind,
                conflict: None,
            }
        });
        let graph = &mut loaded.graph;
        // The merged graph has one header and one record per package, so a
        // lockfile that disagrees with another would be hidden from the
        // drift checks, or be linked with the other's dependencies.
        // The merged graph has one header and one record per package, so a
        // lockfile that disagrees with another would be hidden from the
        // drift checks, or be linked with the other's dependencies.
        if let Some(what) = recorded.add(kind, &member) {
            loaded.conflict = Some(format!(
                "{importer_path}: lockfile disagrees with the others on {what}"
            ));
        }
        graph.importers.insert(importer_path.clone(), deps);
        if let Some(skipped) = skipped {
            graph
                .skipped_optional_dependencies
                .insert(importer_path.clone(), skipped);
        }
        if let Some(extra) = extra {
            graph
                .workspace_extra_fields
                .insert(importer_path.clone(), extra);
        }
        for (dep_path, pkg) in member.packages {
            graph.packages.entry(dep_path).or_insert(pkg);
        }
        for (name, catalog) in member.catalogs {
            graph.catalogs.entry(name).or_default().extend(catalog);
        }
        graph
            .patched_dependencies
            .extend(member.patched_dependencies);
        graph.times.extend(member.times);
    }
    let Some(mut loaded) = merged else {
        return Err(aube_lockfile::Error::NotFound(workspace_root.to_path_buf()));
    };
    // Members without a lockfile of their own still resolve against the
    // records the root kept for them.
    if let Some((kind, root)) = leftover {
        // What the root locks for them is their record, so it has to agree
        // with the other projects' like any lockfile.
        for importer_path in without_lockfile {
            if let Some(subset) = root.subset_to_importer(importer_path, |_| true)
                && let Some(what) = recorded.add(kind, &subset)
            {
                loaded.conflict = Some(format!(
                    "{importer_path}: lockfile disagrees with the others on {what}"
                ));
            }
        }
        for (dep_path, pkg) in root.packages {
            loaded.graph.packages.entry(dep_path).or_insert(pkg);
        }
    }
    loaded.conflict = loaded.conflict.or(conflicted);
    if !workspace_root.join("package.json").exists() {
        loaded.graph.importers.entry(".".to_string()).or_default();
    }
    Ok(loaded)
}

pub(super) fn order_lifecycle_manifests(
    manifests: Vec<(String, aube_manifest::PackageJson)>,
) -> Vec<(String, aube_manifest::PackageJson)> {
    if manifests.len() < 2 {
        return manifests;
    }

    let importer_index: std::collections::HashMap<&str, usize> = manifests
        .iter()
        .enumerate()
        .map(|(idx, (importer, _))| (importer.as_str(), idx))
        .collect();
    let workspace_name_to_importer: std::collections::HashMap<&str, &str> = manifests
        .iter()
        .filter_map(|(importer, manifest)| {
            manifest
                .name
                .as_deref()
                .map(|name| (name, importer.as_str()))
        })
        .collect();

    let mut edges = vec![Vec::<usize>::new(); manifests.len()];
    let mut indegree = vec![0usize; manifests.len()];
    for (dependent_idx, (dependent_importer, manifest)) in manifests.iter().enumerate() {
        for dep_name in manifest
            .dependencies
            .keys()
            .chain(manifest.dev_dependencies.keys())
            .chain(manifest.optional_dependencies.keys())
        {
            let Some(dependency_importer) = workspace_name_to_importer.get(dep_name.as_str())
            else {
                continue;
            };
            if *dependency_importer == dependent_importer {
                continue;
            }
            let Some(&dependency_idx) = importer_index.get(dependency_importer) else {
                continue;
            };
            if !edges[dependency_idx].contains(&dependent_idx) {
                edges[dependency_idx].push(dependent_idx);
                indegree[dependent_idx] += 1;
            }
        }
    }

    let mut ready: std::collections::VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(idx, degree)| (*degree == 0).then_some(idx))
        .collect();
    let mut ordered = Vec::with_capacity(manifests.len());
    let mut emitted = vec![false; manifests.len()];
    while let Some(idx) = ready.pop_front() {
        if emitted[idx] {
            continue;
        }
        emitted[idx] = true;
        ordered.push(idx);
        for &dependent_idx in &edges[idx] {
            indegree[dependent_idx] -= 1;
            if indegree[dependent_idx] == 0 {
                ready.push_back(dependent_idx);
            }
        }
    }
    for (idx, is_emitted) in emitted.iter().enumerate() {
        if !is_emitted {
            ordered.push(idx);
        }
    }

    let mut manifests = manifests
        .into_iter()
        .map(Some)
        .collect::<Vec<Option<(String, aube_manifest::PackageJson)>>>();
    ordered
        .into_iter()
        .filter_map(|idx| manifests[idx].take())
        .collect()
}

/// A graph's runtime pins stand for the root's. One started from a member's
/// lockfile keeps only those: aube records the root's pin in every project's
/// lockfile, but a pin of the member's own isn't the root manifest's to
/// satisfy.
fn retain_root_runtimes(
    graph: &mut aube_lockfile::LockfileGraph,
    manifests: &[(String, aube_manifest::PackageJson)],
    member: &aube_manifest::PackageJson,
) {
    fn range<'a>(manifest: &'a aube_manifest::PackageJson, name: &str) -> Option<&'a str> {
        let engines = manifest.dev_engines.as_ref()?;
        let entry = engines.runtime.iter().find(|r| r.name == name)?;
        Some(entry.version.as_deref().unwrap_or_default())
    }
    let root = manifests.iter().find(|(path, _)| path == ".");
    graph.runtimes.retain(|name, pin| {
        let Some(wanted) = root.and_then(|(_, root)| range(root, name)) else {
            return false;
        };
        wanted == pin.specifier || range(member, name) != Some(pin.specifier.as_str())
    });
}

/// What the per-project lockfiles read so far record, kept apart by kind:
/// the merged graph takes the kind of whichever came first, and lockfiles
/// of another kind still have to agree among themselves.
#[derive(Default)]
struct Recorded(Vec<(aube_lockfile::LockfileKind, aube_lockfile::LockfileGraph)>);

impl Recorded {
    /// Add one project's lockfile, returning how it disagrees with the
    /// earlier ones it can be compared with.
    fn add(
        &mut self,
        kind: aube_lockfile::LockfileKind,
        graph: &aube_lockfile::LockfileGraph,
    ) -> Option<String> {
        use aube_lockfile::LockfileKind::{Aube, Pnpm};
        // aube-lock.yaml and pnpm-lock.yaml are one format, so their
        // records compare whole; their headers only do between files of one
        // kind. Unrelated formats only have dependency edges in common.
        let what = self.0.iter().find_map(|(other, seen)| {
            if *other == kind || matches!((*other, kind), (Aube | Pnpm, Aube | Pnpm)) {
                disagreement(seen, graph, *other == kind)
            } else {
                edge_disagreement(seen, graph)
            }
            .or_else(|| integrity_disagreement(seen, graph))
        });
        match self.0.iter_mut().find(|(other, _)| *other == kind) {
            Some((_, seen)) => {
                for (dep_path, pkg) in &graph.packages {
                    let record = seen
                        .packages
                        .entry(dep_path.clone())
                        .or_insert_with(|| pkg.clone());
                    add_hashes(&mut record.integrity, pkg.integrity.as_deref());
                }
                for (name, catalog) in &graph.catalogs {
                    let entries = catalog.iter().map(|(k, v)| (k.clone(), v.clone()));
                    seen.catalogs
                        .entry(name.clone())
                        .or_default()
                        .extend(entries);
                }
                seen.patched_dependencies
                    .extend(graph.patched_dependencies.clone());
            }
            None => self.0.push((kind, graph.clone())),
        }
        what
    }
}

/// The first package two lockfiles of different formats resolve a shared
/// dependency of differently. Formats disagree on which map holds an
/// optional edge, on peer suffixes, and on which peer edges they list, so
/// only the version of an edge both record says anything.
fn edge_disagreement(
    seen: &aube_lockfile::LockfileGraph,
    graph: &aube_lockfile::LockfileGraph,
) -> Option<String> {
    // Readers spell an edge either as the version or as the whole package
    // key, so compare the key each resolves to.
    fn edges<'a>(
        graph: &'a aube_lockfile::LockfileGraph,
        pkg: &'a aube_lockfile::LockedPackage,
    ) -> impl Iterator<Item = (&'a String, String)> {
        pkg.dependencies
            .iter()
            .chain(&pkg.optional_dependencies)
            .map(|(name, value)| {
                let key = aube_lockfile::resolve_dep_edge(name, value, |key| {
                    graph.packages.contains_key(key)
                })
                .unwrap_or_else(|| format!("{name}@{value}"));
                let peerless = key.split('(').next().unwrap_or(&key).to_string();
                (name, peerless)
            })
    }
    graph.packages.iter().find_map(|(dep_path, pkg)| {
        let other: BTreeMap<_, _> = edges(seen, seen.packages.get(dep_path)?).collect();
        edges(graph, pkg)
            .any(|(name, key)| other.get(name).is_some_and(|other| *other != key))
            .then(|| format!("the dependencies of {dep_path}"))
    })
}

fn algorithm(hash: &str) -> Option<&str> {
    hash.split_once('-').map(|(algorithm, _)| algorithm)
}

/// Keep the hashes of every algorithm recorded so far, so later lockfiles
/// are compared against each one.
fn add_hashes(integrity: &mut Option<String>, more: Option<&str>) {
    for hash in more.into_iter().flat_map(str::split_whitespace) {
        let all = integrity.get_or_insert_default();
        if !all
            .split_whitespace()
            .any(|seen| algorithm(seen) == algorithm(hash))
        {
            if !all.is_empty() {
                all.push(' ');
            }
            all.push_str(hash);
        }
    }
}

/// The first package two lockfiles pin to different artifacts. Only hashes
/// of one algorithm can be compared, and a record without any says nothing.
fn integrity_disagreement(
    seen: &aube_lockfile::LockfileGraph,
    graph: &aube_lockfile::LockfileGraph,
) -> Option<String> {
    graph.packages.iter().find_map(|(dep_path, pkg)| {
        let a = seen.packages.get(dep_path)?.integrity.as_deref()?;
        let b = pkg.integrity.as_deref()?;
        let differs = a.split_whitespace().any(|hash| {
            let mut same = b
                .split_whitespace()
                .filter(|other| algorithm(other) == algorithm(hash))
                .peekable();
            same.peek().is_some() && !same.any(|other| other == hash)
        });
        differs.then(|| format!("the integrity of {dep_path}"))
    })
}

/// What two per-project lockfiles record differently, if anything that
/// merging them would lose.
fn disagreement(
    merged: &aube_lockfile::LockfileGraph,
    member: &aube_lockfile::LockfileGraph,
    compare_headers: bool,
) -> Option<String> {
    let (a, b) = (&merged.settings, &member.settings);
    if compare_headers
        && (a.auto_install_peers != b.auto_install_peers
            || a.exclude_links_from_lockfile != b.exclude_links_from_lockfile
            || a.extra != b.extra)
    {
        return Some("settings".to_string());
    }
    if compare_headers
        && (merged.overrides != member.overrides
            || merged.package_extensions_checksum != member.package_extensions_checksum
            || merged.pnpmfile_checksum != member.pnpmfile_checksum
            || merged.ignored_optional_dependencies != member.ignored_optional_dependencies)
    {
        return Some("overrides or resolution settings".to_string());
    }
    // A lockfile only lists the catalog entries and patches it uses, so
    // only an entry both record can differ.
    for (name, catalog) in &member.catalogs {
        for (dep, entry) in catalog {
            if let Some(other) = merged.catalogs.get(name).and_then(|c| c.get(dep))
                && other.specifier != entry.specifier
            {
                return Some(format!("catalog {name} entry {dep}"));
            }
        }
    }
    for (dep, hash) in &member.patched_dependencies {
        if merged
            .patched_dependencies
            .get(dep)
            .is_some_and(|other| other != hash)
        {
            return Some(format!("the patch for {dep}"));
        }
    }
    member.packages.iter().find_map(|(dep_path, pkg)| {
        let other = merged.packages.get(dep_path)?;
        (other.dependencies != pkg.dependencies
            || other.optional_dependencies != pkg.optional_dependencies)
            .then(|| format!("the dependencies of {dep_path}"))
    })
}

/// Write one lockfile per workspace importer when
/// `sharedWorkspaceLockfile=false` is set, the workspace root
/// included. Each lockfile contains only that importer's own deps
/// (remapped to `.`) plus the transitive closure reachable from them.
///
/// pnpm under `sharedWorkspaceLockfile=false` writes a separate
/// lockfile for every project, the workspace root included when the
/// root is itself a project — i.e. it ships a `package.json`. So the
/// root's lockfile (importer `.`) is written here too, at the workspace
/// root, even when the root declares no dependencies (its lockfile then
/// just records an empty `.` importer). A config-only root that carries
/// only a `pnpm-workspace.yaml` and no `package.json` is not a project,
/// so its synthetic `.` importer is skipped.
///
/// Each project's existing lockfile format is preserved: a package that
/// already ships a `pnpm-lock.yaml` (or any other supported lockfile)
/// keeps getting that file rewritten in place instead of gaining a
/// surprise `aube-lock.yaml` next to it. This mirrors the single-project
/// write path ([`aube_lockfile::write_lockfile_as`]) and
/// pnpm's own `sharedWorkspaceLockfile=false` behavior, where each
/// member keeps its own `pnpm-lock.yaml`. `fallback_kind` is only used
/// for projects (root or member) that have no lockfile yet (the
/// workspace default, derived from the root's lockfile format or
/// aube's own when none exists).
///
/// `file:` and `link:` paths are written relative to the project that owns
/// the lockfile, as pnpm does. A dependency on a sibling project is recorded
/// as a `link:` too.
///
/// Importers without a corresponding manifest entry are skipped — the
/// resolver should never produce one, but defensive skipping keeps a
/// stale graph entry from triggering a write into a directory that
/// doesn't exist on disk.
///
/// `write_selection` scopes the write to a subset of importer keys for
/// filtered installs (`aube install --filter <pkg>`); `None` writes every
/// importer. See [`per_project_write_selection`] for how the selection is
/// derived and why a filtered command must not touch the root lockfile.
pub(super) fn write_per_project_lockfiles(
    workspace_root: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    workspace_manifests: &[(String, aube_manifest::PackageJson)],
    fallback_kind: aube_lockfile::LockfileKind,
    write_selection: Option<&std::collections::BTreeSet<String>>,
) -> jdx_err::Result<()> {
    let root_selected = crate::commands::selected_lockfile_kind(workspace_root)
        .map_err(jdx_err::Report::diagnostic)?;
    for (importer_path, pkg_manifest) in workspace_manifests {
        // Filtered install: only (re)write the selected importers'
        // lockfiles. Without this an `aube install --filter <member>`
        // would rewrite the root and every unrelated member lockfile as
        // a side effect, diverging from pnpm (which touches only the
        // selected project's lockfile).
        if let Some(selection) = write_selection
            && !selection.contains(importer_path)
        {
            tracing::debug!(
                "sharedWorkspaceLockfile=false: skipping {importer_path} (not in --filter selection)"
            );
            continue;
        }
        // The workspace root (`.`) gets its own lockfile only when it is
        // itself a project — i.e. it ships a package.json. pnpm under
        // sharedWorkspaceLockfile=false writes the root project's lockfile
        // (even when it declares no dependencies), but writes nothing for a
        // config-only root that carries just a pnpm-workspace.yaml and no
        // package.json. Mirror that: skip the synthetic `.` importer when
        // the root isn't a project.
        if importer_path == "." && !workspace_root.join("package.json").exists() {
            tracing::debug!(
                "sharedWorkspaceLockfile=false: skipping root importer (workspace root has no package.json)"
            );
            continue;
        }
        let Some(mut subset) = graph.subset_to_importer(importer_path, |_| true) else {
            tracing::debug!(
                "sharedWorkspaceLockfile=false: skipping {importer_path} (no graph importer entry)"
            );
            continue;
        };
        // The root importer (`.`) writes its lockfile at the workspace
        // root itself; members nest under their relative path. Reuse
        // `importer_project_dir` so a parent-relative importer key
        // (`../sibling`, produced when `pnpm-workspace.yaml#packages`
        // uses `../**`) is lexically normalized rather than left as
        // `<root>/../sibling`.
        let pkg_dir = importer_project_dir(workspace_root, importer_path);
        // The graph's local paths are relative to the workspace root; a
        // project's own lockfile records them relative to the project.
        if importer_path != "." {
            rebase_local_sources_between(&mut subset, workspace_root, &pkg_dir);
        }
        // Honor the member's own on-disk lockfile format; only members
        // without one fall back to the workspace default. Without this,
        // a `pnpm-lock.yaml`-based member gets a redundant `aube-lock.yaml`
        // written alongside its (preserved) pnpm lockfile.
        let selected = crate::commands::selected_lockfile_kind(&pkg_dir)
            .map_err(jdx_err::Report::diagnostic)?
            .or(root_selected);
        let write_kind = match selected {
            Some(kind) => {
                aube_lockfile::detect_existing_lockfile_kind_selecting(&pkg_dir, Some(kind))
                    .unwrap_or(kind)
            }
            None => aube_lockfile::detect_existing_lockfile_kind(&pkg_dir).unwrap_or(fallback_kind),
        };
        if records_paths_like_pnpm(write_kind) {
            add_sibling_links(&mut subset, workspace_root, &pkg_dir, workspace_manifests);
        }
        let written = aube_lockfile::write_lockfile_as(&pkg_dir, &subset, pkg_manifest, write_kind)
            .map_err(jdx_err::Report::diagnostic)
            .wrap_err_with(|| format!("failed to write per-project lockfile at {importer_path}"))?;
        tracing::debug!(
            "sharedWorkspaceLockfile=false: wrote {} for importer {importer_path}",
            written
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| written.display().to_string())
        );
    }
    Ok(())
}

/// A fresh resolve wires a dependency on a workspace project to its
/// `name@version` with no package entry. The writer only knows the projects
/// that are importers of the graph it is given, and a project's own lockfile
/// has one, so describe the siblings it depends on as `link:` packages,
/// relative to `project_dir`.
fn add_sibling_links(
    graph: &mut aube_lockfile::LockfileGraph,
    workspace_root: &Path,
    project_dir: &Path,
    workspace_manifests: &[(String, aube_manifest::PackageJson)],
) {
    let mut links = Vec::new();
    for (importer_path, manifest) in workspace_manifests {
        let Some(name) = &manifest.name else {
            continue;
        };
        let version = manifest.version.as_deref().unwrap_or("0.0.0");
        let dep_path = format!("{name}@{version}");
        let used = !graph.packages.contains_key(&dep_path)
            && (graph
                .importers
                .values()
                .flatten()
                .any(|dep| dep.dep_path == dep_path)
                || graph.packages.values().any(|pkg| {
                    [&pkg.dependencies, &pkg.optional_dependencies]
                        .iter()
                        .any(|deps| deps.get(name).is_some_and(|v| v == version))
                }));
        if !used {
            continue;
        }
        let target = importer_project_dir(workspace_root, importer_path);
        let Some(mut path) = pathdiff::diff_paths(&target, project_dir) else {
            continue;
        };
        if path.as_os_str().is_empty() {
            path = PathBuf::from(".");
        }
        links.push(aube_lockfile::LockedPackage {
            name: name.clone(),
            version: version.to_string(),
            dep_path,
            local_source: Some(aube_lockfile::LocalSource::Link(path)),
            ..Default::default()
        });
    }
    for link in links {
        graph.packages.insert(link.dep_path.clone(), link);
    }
}

pub(super) fn filter_graph_to_importers<const N: usize>(
    graph: &aube_lockfile::LockfileGraph,
    keep_importers: [&str; N],
) -> aube_lockfile::LockfileGraph {
    let keep_importers: std::collections::BTreeSet<&str> = keep_importers.into_iter().collect();
    let importers: std::collections::BTreeMap<String, Vec<aube_lockfile::DirectDep>> = graph
        .importers
        .iter()
        .filter(|(importer, _)| keep_importers.contains(importer.as_str()))
        .map(|(importer, deps)| (importer.clone(), deps.clone()))
        .collect();
    let filtered = aube_lockfile::LockfileGraph {
        importers,
        ..graph.clone()
    };
    filtered.filter_deps(|_| true)
}

#[cfg(test)]
mod lifecycle_manifest_order_tests {
    use super::order_lifecycle_manifests;

    #[test]
    fn lifecycle_manifests_follow_workspace_dependency_order() {
        let ordered = order_lifecycle_manifests(vec![
            (".".to_string(), named_manifest("root")),
            (
                "packages/app".to_string(),
                manifest_with_dep("app", "@scope/lib"),
            ),
            ("packages/lib".to_string(), named_manifest("@scope/lib")),
        ]);
        let importers = ordered
            .iter()
            .map(|(importer, _)| importer.as_str())
            .collect::<Vec<_>>();

        assert_eq!(importers, [".", "packages/lib", "packages/app"]);
    }

    fn named_manifest(name: &str) -> aube_manifest::PackageJson {
        aube_manifest::PackageJson {
            name: Some(name.to_string()),
            ..Default::default()
        }
    }

    fn manifest_with_dep(name: &str, dep: &str) -> aube_manifest::PackageJson {
        let mut manifest = named_manifest(name);
        manifest
            .dependencies
            .insert(dep.to_string(), "workspace:*".to_string());
        manifest
    }
}

#[cfg(test)]
mod per_project_lockfile_tests {
    use super::write_per_project_lockfiles;
    use aube_lockfile::{DirectDep, LockfileGraph, LockfileKind};
    use std::collections::BTreeMap;

    fn graph_with_importers(importers: &[&str]) -> LockfileGraph {
        let importers: BTreeMap<String, Vec<DirectDep>> = importers
            .iter()
            .map(|importer| ((*importer).to_string(), Vec::new()))
            .collect();
        LockfileGraph {
            importers,
            ..Default::default()
        }
    }

    fn manifest(name: &str) -> aube_manifest::PackageJson {
        aube_manifest::PackageJson {
            name: Some(name.to_string()),
            version: Some("1.0.0".to_string()),
            ..Default::default()
        }
    }

    /// `sharedWorkspaceLockfile=false` must preserve each member's own
    /// lockfile format: a member that already ships `pnpm-lock.yaml` keeps
    /// getting that file rewritten — no surprise `aube-lock.yaml` lands
    /// beside it — while a member with no lockfile yet gets the workspace
    /// default. Regression for per-project installs writing `aube-lock.yaml`
    /// onto pnpm-based members.
    #[test]
    fn preserves_existing_member_lockfile_format() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = root.path().join("packages/lib");
        let app_dir = root.path().join("packages/app");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();

        // `lib` already uses pnpm; `app` has no lockfile yet.
        std::fs::write(lib_dir.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();

        let graph = graph_with_importers(&["packages/lib", "packages/app"]);
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/lib".to_string(), manifest("@test/lib")),
            ("packages/app".to_string(), manifest("@test/app")),
        ];

        // Fallback kind is the workspace default (aube's own) — what an
        // install with no root lockfile would pass.
        write_per_project_lockfiles(root.path(), &graph, &manifests, LockfileKind::Aube, None)
            .unwrap();

        // `lib`: pnpm lockfile is rewritten in place, no aube-lock.yaml.
        assert!(
            lib_dir.join("pnpm-lock.yaml").exists(),
            "existing pnpm-lock.yaml must be preserved"
        );
        assert!(
            !lib_dir.join("aube-lock.yaml").exists(),
            "no aube-lock.yaml must be created next to an existing pnpm-lock.yaml"
        );

        // `app`: no prior lockfile, so the workspace default (Aube) is used.
        assert!(
            app_dir.join("aube-lock.yaml").exists(),
            "a member without a lockfile falls back to the workspace default"
        );
        assert!(!app_dir.join("pnpm-lock.yaml").exists());
    }

    /// The fallback kind is honored for members with no lockfile: when the
    /// workspace default is pnpm (e.g. the root carries `pnpm-lock.yaml`),
    /// fresh members get `pnpm-lock.yaml`, not `aube-lock.yaml`.
    #[test]
    fn fallback_kind_used_when_member_has_no_lockfile() {
        let root = tempfile::tempdir().unwrap();
        let pkg_dir = root.path().join("packages/fresh");
        std::fs::create_dir_all(&pkg_dir).unwrap();

        let graph = graph_with_importers(&["packages/fresh"]);
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/fresh".to_string(), manifest("@test/fresh")),
        ];

        write_per_project_lockfiles(root.path(), &graph, &manifests, LockfileKind::Pnpm, None)
            .unwrap();

        assert!(
            pkg_dir.join("pnpm-lock.yaml").exists(),
            "fallback kind (pnpm) must be used for a member with no lockfile"
        );
        assert!(!pkg_dir.join("aube-lock.yaml").exists());
    }

    /// A filtered install (`aube install --filter <pkg>`) passes a
    /// `write_selection` so only the selected importers' lockfiles are
    /// (re)written. The workspace root and unrelated members must be left
    /// untouched, matching pnpm's scoped-command behavior. Regression for
    /// the per-project write iterating every importer regardless of filter.
    #[test]
    fn write_selection_scopes_filtered_install_to_selected_importers() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = root.path().join("packages/lib");
        let app_dir = root.path().join("packages/app");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();

        // Root is a project too, so without scoping it would also get a
        // lockfile — the selection must keep it out.
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "name": "root", "version": "1.0.0" }"#,
        )
        .unwrap();

        let graph = graph_with_importers(&[".", "packages/lib", "packages/app"]);
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/lib".to_string(), manifest("@test/lib")),
            ("packages/app".to_string(), manifest("@test/app")),
        ];

        let selection: std::collections::BTreeSet<String> =
            std::iter::once("packages/lib".to_string()).collect();
        write_per_project_lockfiles(
            root.path(),
            &graph,
            &manifests,
            LockfileKind::Aube,
            Some(&selection),
        )
        .unwrap();

        assert!(
            lib_dir.join("aube-lock.yaml").exists(),
            "the selected member's lockfile must be written"
        );
        assert!(
            !app_dir.join("aube-lock.yaml").exists(),
            "an unselected member's lockfile must not be written"
        );
        assert!(
            !root.path().join("aube-lock.yaml").exists(),
            "the workspace root's lockfile must not be written by a filtered install"
        );
    }

    /// Under `sharedWorkspaceLockfile=false`, pnpm writes the root
    /// project's OWN lockfile (importer `.`) at the workspace root when the
    /// root is itself a project (it ships a package.json), alongside each
    /// member's. Regression for the root lockfile disappearing once aube
    /// switched to per-project lockfiles: a root project must keep getting
    /// its own lockfile, with its format preserved (no surprise
    /// `aube-lock.yaml` beside an existing `pnpm-lock.yaml`).
    #[test]
    fn writes_root_importer_lockfile_when_root_is_a_project() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = root.path().join("packages/lib");
        std::fs::create_dir_all(&lib_dir).unwrap();

        // Root is a project: it ships a package.json and already uses pnpm,
        // so its lockfile format must be preserved.
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "name": "root", "version": "1.0.0" }"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();

        let graph = graph_with_importers(&[".", "packages/lib"]);
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/lib".to_string(), manifest("@test/lib")),
        ];

        write_per_project_lockfiles(root.path(), &graph, &manifests, LockfileKind::Aube, None)
            .unwrap();

        // Root: its own pnpm-lock.yaml is (re)written at the workspace
        // root, format preserved — no aube-lock.yaml beside it.
        let root_lock = root.path().join("pnpm-lock.yaml");
        assert!(
            root_lock.exists(),
            "root pnpm-lock.yaml must be written under sharedWorkspaceLockfile=false"
        );
        assert!(
            !root.path().join("aube-lock.yaml").exists(),
            "no aube-lock.yaml beside the root's preserved pnpm-lock.yaml"
        );
        let root_contents = std::fs::read_to_string(&root_lock).unwrap();
        assert!(
            root_contents.contains("importers:"),
            "root lockfile must hold its own importer, got:\n{root_contents}"
        );

        // Member still gets its own lockfile (fallback kind, no prior lockfile).
        assert!(lib_dir.join("aube-lock.yaml").exists());
    }

    /// A config-only workspace root (a `pnpm-workspace.yaml` but no
    /// `package.json`) is not a project, so pnpm writes no root lockfile —
    /// only the members get one. aube must match: skip the synthetic `.`
    /// importer when the root has no package.json, even though the graph
    /// and manifests still carry a `.` entry for it.
    #[test]
    fn skips_root_importer_when_root_is_not_a_project() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = root.path().join("packages/lib");
        std::fs::create_dir_all(&lib_dir).unwrap();
        // Deliberately no package.json at the workspace root.

        let graph = graph_with_importers(&[".", "packages/lib"]);
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/lib".to_string(), manifest("@test/lib")),
        ];

        write_per_project_lockfiles(root.path(), &graph, &manifests, LockfileKind::Aube, None)
            .unwrap();

        // No root lockfile of any kind — the root isn't a project.
        assert!(
            !root.path().join("aube-lock.yaml").exists(),
            "config-only root (no package.json) must not get a lockfile"
        );
        assert!(!root.path().join("pnpm-lock.yaml").exists());
        // Members still get theirs.
        assert!(lib_dir.join("aube-lock.yaml").exists());
    }
}

#[cfg(test)]
mod member_graph_merge_tests {
    use super::{merge_project_lockfiles, write_per_project_lockfiles};
    use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph, LockfileKind};
    use std::collections::BTreeMap;

    fn manifest(name: &str) -> aube_manifest::PackageJson {
        aube_manifest::PackageJson {
            name: Some(name.to_string()),
            version: Some("1.0.0".to_string()),
            ..Default::default()
        }
    }

    /// Under `sharedWorkspaceLockfile=false` the warm/fresh path loads only
    /// the root importer, so member importers (and the packages reachable
    /// from them) must be folded back in from each member's own per-project
    /// lockfile before linking — otherwise members never get relinked.
    /// Round-trips through [`write_per_project_lockfiles`] so the test
    /// exercises the real on-disk member lockfile, not a hand-rolled graph.
    #[test]
    fn merges_member_importers_and_packages_from_per_project_lockfiles() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("packages/app")).unwrap();

        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), Vec::new());
        importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "is-odd".to_string(),
                dep_path: "is-odd@3.0.1".to_string(),
                dep_type: DepType::Production,
                specifier: Some("3.0.1".to_string()),
            }],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            "is-odd@3.0.1".to_string(),
            LockedPackage {
                name: "is-odd".to_string(),
                version: "3.0.1".to_string(),
                dep_path: "is-odd@3.0.1".to_string(),
                ..Default::default()
            },
        );
        let full = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/app".to_string(), manifest("@test/app")),
        ];
        write_per_project_lockfiles(root.path(), &full, &manifests, LockfileKind::Aube, None)
            .unwrap();

        // Only the root's own lockfile is loaded up front.
        let root_only = merge_project_lockfiles(
            root.path(),
            Ok((
                LockfileGraph {
                    importers: BTreeMap::from([(".".to_string(), Vec::new())]),
                    ..Default::default()
                },
                LockfileKind::Aube,
            )),
            &manifests,
            Default::default(),
        )
        .unwrap()
        .graph;

        let app_deps = root_only
            .importers
            .get("packages/app")
            .expect("member importer must be reconstructed from its per-project lockfile");
        assert_eq!(app_deps.len(), 1);
        assert_eq!(app_deps[0].name, "is-odd");
        assert!(
            root_only.packages.contains_key("is-odd@3.0.1"),
            "member package closure must be merged in"
        );
    }

    /// Members that lock different things for one package, or were written
    /// under different catalogs, can't share a graph.
    #[test]
    fn disagreeing_member_lockfiles_are_flagged() {
        let conflict = |edit: fn(&mut LockfileGraph)| {
            let root = tempfile::tempdir().unwrap();
            let manifests = vec![
                (".".to_string(), manifest("root")),
                ("a".to_string(), manifest("a")),
                ("b".to_string(), manifest("b")),
            ];
            let dep = DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            };
            let package = |name: &str, version: &str| LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: format!("{name}@{version}"),
                ..Default::default()
            };
            let mut foo = package("foo", "1.0.0");
            foo.dependencies
                .insert("bar".to_string(), "1.0.0".to_string());
            let mut graph = LockfileGraph {
                importers: BTreeMap::from([("a".to_string(), vec![dep.clone()])]),
                packages: BTreeMap::from([
                    ("foo@1.0.0".to_string(), foo),
                    ("bar@1.0.0".to_string(), package("bar", "1.0.0")),
                    ("bar@2.0.0".to_string(), package("bar", "2.0.0")),
                ]),
                ..Default::default()
            };
            graph
                .catalogs
                .entry("default".to_string())
                .or_default()
                .insert(
                    "foo".to_string(),
                    aube_lockfile::CatalogEntry {
                        specifier: "^1".to_string(),
                        version: "1.0.0".to_string(),
                    },
                );
            write_per_project_lockfiles(
                root.path(),
                &graph,
                &manifests[..2],
                LockfileKind::Aube,
                None,
            )
            .unwrap();
            graph.importers = BTreeMap::from([("b".to_string(), vec![dep])]);
            edit(&mut graph);
            write_per_project_lockfiles(
                root.path(),
                &graph,
                &manifests[2..],
                LockfileKind::Aube,
                None,
            )
            .unwrap();
            merge_project_lockfiles(
                root.path(),
                Err(aube_lockfile::Error::NotFound(root.path().to_path_buf())),
                &manifests,
                Default::default(),
            )
            .unwrap()
            .conflict
        };
        assert_eq!(conflict(|_| {}), None);
        let children = conflict(|graph| {
            graph
                .packages
                .get_mut("foo@1.0.0")
                .unwrap()
                .dependencies
                .insert("bar".to_string(), "2.0.0".to_string());
        });
        assert!(children.unwrap().contains("dependencies of foo@1.0.0"));
        let catalog = conflict(|graph| {
            let entry = graph.catalogs.get_mut("default").unwrap();
            entry.get_mut("foo").unwrap().specifier = "^2".to_string();
        });
        assert!(catalog.unwrap().contains("catalog default entry foo"));
    }

    #[test]
    fn disagreement_is_found_among_lockfiles_of_a_later_kind() {
        let graph = |version: &str| {
            let mut graph = LockfileGraph::default();
            graph
                .overrides
                .insert("foo".to_string(), version.to_string());
            graph
        };
        let mut recorded = super::Recorded::default();
        assert_eq!(recorded.add(LockfileKind::Npm, &graph("1")), None);
        assert_eq!(recorded.add(LockfileKind::Pnpm, &graph("1")), None);
        // Headers aren't compared across aube and pnpm lockfiles.
        assert_eq!(recorded.add(LockfileKind::Aube, &graph("2")), None);
        assert!(recorded.add(LockfileKind::Pnpm, &graph("2")).is_some());
    }

    #[test]
    fn unrelated_formats_disagree_only_on_shared_edges() {
        let graph = |deps: &[(&str, &str)], optional: &[(&str, &str)]| {
            let map = |edges: &[(&str, &str)]| {
                edges
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            };
            let mut graph = LockfileGraph::default();
            graph.packages.insert(
                "foo@1.0.0".to_string(),
                LockedPackage {
                    dependencies: map(deps),
                    optional_dependencies: map(optional),
                    ..Default::default()
                },
            );
            // The children themselves, which an edge resolves to.
            for key in ["bar@1.0.0", "bar@2.0.0"] {
                graph
                    .packages
                    .insert(key.to_string(), LockedPackage::default());
            }
            graph
        };
        let mut recorded = super::Recorded::default();
        let npm = graph(&[], &[("bar", "1.0.0")]);
        assert_eq!(recorded.add(LockfileKind::Npm, &npm), None);
        let pnpm = graph(&[("bar", "1.0.0"), ("peer", "2.0.0")], &[]);
        assert_eq!(recorded.add(LockfileKind::Pnpm, &pnpm), None);
        // npm, yarn and bun may spell an edge as the whole package key.
        let berry = graph(&[("bar", "bar@1.0.0")], &[]);
        assert_eq!(recorded.add(LockfileKind::YarnBerry, &berry), None);
        let other = graph(&[("bar", "2.0.0")], &[]);
        assert!(recorded.add(LockfileKind::Bun, &other).is_some());
    }

    #[test]
    fn lockfiles_pinning_different_artifacts_disagree() {
        let graph = |integrity: Option<&str>| {
            let mut graph = LockfileGraph::default();
            graph.packages.insert(
                "foo@1.0.0".to_string(),
                LockedPackage {
                    integrity: integrity.map(str::to_string),
                    ..Default::default()
                },
            );
            graph
        };
        let mut recorded = super::Recorded::default();
        assert_eq!(recorded.add(LockfileKind::Pnpm, &graph(None)), None);
        assert_eq!(
            recorded.add(LockfileKind::Pnpm, &graph(Some("sha512-a"))),
            None
        );
        // Another algorithm can't be compared.
        assert_eq!(
            recorded.add(LockfileKind::Npm, &graph(Some("sha1-b"))),
            None
        );
        for kind in [LockfileKind::Pnpm, LockfileKind::Npm] {
            let what = recorded.add(kind, &graph(Some("sha512-c")));
            assert!(what.unwrap().contains("integrity of foo@1.0.0"));
        }
    }

    #[test]
    fn every_recorded_hash_algorithm_is_compared() {
        let graph = |integrity: &str| {
            let mut graph = LockfileGraph::default();
            graph.packages.insert(
                "foo@1.0.0".to_string(),
                LockedPackage {
                    integrity: Some(integrity.to_string()),
                    ..Default::default()
                },
            );
            graph
        };
        let mut recorded = super::Recorded::default();
        assert_eq!(recorded.add(LockfileKind::Pnpm, &graph("sha1-a")), None);
        assert_eq!(recorded.add(LockfileKind::Pnpm, &graph("sha512-b")), None);
        assert!(
            recorded
                .add(LockfileKind::Pnpm, &graph("sha512-c"))
                .is_some()
        );
    }

    /// A member's runtime pin isn't the root manifest's to satisfy, while
    /// the root's pin, as aube records it in a member's lockfile, stays.
    #[test]
    fn member_runtime_pins_do_not_become_root_pins() {
        let pinning = |name: &str, range: Option<&str>| {
            let mut manifest = manifest(name);
            if let Some(range) = range {
                manifest.dev_engines = serde_json::from_value(serde_json::json!({
                    "runtime": { "name": "node", "version": range }
                }))
                .unwrap();
            }
            manifest
        };
        let kept = |root_range: Option<&str>, member_range: Option<&str>, locked: &str| {
            let mut graph = LockfileGraph::default();
            graph.runtimes.insert(
                "node".to_string(),
                aube_lockfile::RuntimePin {
                    specifier: locked.to_string(),
                    version: format!("{locked}.0.0"),
                    ..Default::default()
                },
            );
            let manifests = vec![(".".to_string(), pinning("root", root_range))];
            super::retain_root_runtimes(&mut graph, &manifests, &pinning("a", member_range));
            !graph.runtimes.is_empty()
        };
        assert!(!kept(None, Some("22"), "22"));
        assert!(!kept(Some("24"), Some("22"), "22"));
        assert!(kept(Some("24"), None, "24"));
        // A stale root pin stays, so the drift check reports it.
        assert!(kept(Some("24"), None, "22"));
    }

    /// A member without a lockfile is locked by what a shared-era root
    /// lockfile records for it, which another member must not overwrite.
    #[test]
    fn root_records_for_members_without_a_lockfile_are_compared() {
        let graph = |importer: &str, bar: &str| {
            let dep = DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            };
            let mut foo = LockedPackage {
                name: "foo".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                ..Default::default()
            };
            foo.dependencies.insert("bar".to_string(), bar.to_string());
            LockfileGraph {
                importers: BTreeMap::from([
                    (".".to_string(), Vec::new()),
                    (importer.to_string(), vec![dep]),
                ]),
                packages: BTreeMap::from([
                    ("foo@1.0.0".to_string(), foo),
                    (
                        format!("bar@{bar}"),
                        LockedPackage {
                            name: "bar".to_string(),
                            version: bar.to_string(),
                            dep_path: format!("bar@{bar}"),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            }
        };
        let root = tempfile::tempdir().unwrap();
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("a".to_string(), manifest("a")),
            ("b".to_string(), manifest("b")),
        ];
        write_per_project_lockfiles(
            root.path(),
            &graph("b", "2.0.0"),
            &manifests[2..],
            LockfileKind::Aube,
            None,
        )
        .unwrap();
        let load = || {
            let shared = Ok((graph("a", "1.0.0"), LockfileKind::Aube));
            merge_project_lockfiles(root.path(), shared, &manifests, Default::default())
                .unwrap()
                .conflict
        };
        assert!(load().unwrap().contains("dependencies of foo@1.0.0"));
        // With a lockfile of its own, `a`'s root records are only leftovers.
        write_per_project_lockfiles(
            root.path(),
            &graph("a", "2.0.0"),
            &manifests[1..2],
            LockfileKind::Aube,
            None,
        )
        .unwrap();
        assert_eq!(load(), None);
    }

    /// A config-only root has no lockfile of its own, so the members'
    /// are the only record of what is locked.
    #[test]
    fn config_only_root_loads_member_lockfiles() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("packages/app")).unwrap();
        let manifests = vec![
            (".".to_string(), manifest("root")),
            ("packages/app".to_string(), manifest("@test/app")),
        ];
        let not_found = || Err(aube_lockfile::Error::NotFound(root.path().to_path_buf()));
        assert!(matches!(
            merge_project_lockfiles(root.path(), not_found(), &manifests, Default::default()),
            Err(aube_lockfile::Error::NotFound(_))
        ));

        let graph = LockfileGraph {
            importers: BTreeMap::from([("packages/app".to_string(), Vec::new())]),
            ..Default::default()
        };
        write_per_project_lockfiles(root.path(), &graph, &manifests, LockfileKind::Aube, None)
            .unwrap();
        let loaded =
            merge_project_lockfiles(root.path(), not_found(), &manifests, Default::default())
                .unwrap();
        assert!(loaded.conflict.is_none());
        assert!(loaded.graph.importers.contains_key("."));
        assert!(loaded.graph.importers.contains_key("packages/app"));
    }
}
