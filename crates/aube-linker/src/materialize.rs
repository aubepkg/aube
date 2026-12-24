use tracing::{debug, trace, warn};

use crate::patches::apply_multi_file_patch;
use crate::pool::with_link_pool;
use crate::sweep::{
    EntryState, classify_entry_state, create_dir_link_idempotent, mkdirp, reconcile_dir_link,
    try_remove_entry,
};
use crate::tree::{PackageFiles, clone_dir};
use crate::{Error, LinkStats, LinkStrategy, Linker, sys};
use aube_lockfile::LockedPackage;
use aube_store::{PackageIndex, StoredFile};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

enum MaterializePlacement {
    Placed,
    LostRace,
}

pub(crate) fn materialize_tmp_name() -> String {
    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    format!(".tmp-{}-{id}", std::process::id())
}

/// Create every directory in `dirs` (each under `base_dir`) with one `mkdir`
/// per directory, parents first. `create_dir_all` starts at the deepest path
/// and walks up on `ENOENT`, so a fresh staging tree paid about three failed
/// `mkdir` calls per package before creating anything.
fn create_dirs_under(base_dir: &Path, dirs: &[PathBuf]) -> Result<(), Error> {
    std::fs::create_dir_all(base_dir).map_err(|e| Error::Io(base_dir.to_path_buf(), e))?;
    let mut made: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::with_capacity(dirs.len() * 2);
    for dir in dirs {
        let Ok(rel) = dir.strip_prefix(base_dir) else {
            std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.clone(), e))?;
            continue;
        };
        let mut current = base_dir.to_path_buf();
        for component in rel.components() {
            current.push(component);
            if made.contains(&current) {
                continue;
            }
            match std::fs::create_dir(&current) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && current.is_dir() => {}
                Err(e) => return Err(Error::Io(current, e)),
            }
            made.insert(current.clone());
        }
    }
    Ok(())
}

fn place_materialized_entry(src: &Path, dst: &Path) -> io::Result<MaterializePlacement> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut backoff_ms = 20u64;
    let mut attempt = 0;
    loop {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(MaterializePlacement::Placed),
            Err(_) if dst.exists() => return Ok(MaterializePlacement::LostRace),
            Err(err) if is_transient_rename_error(&err) && attempt < MAX_ATTEMPTS - 1 => {
                thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = backoff_ms.saturating_mul(2);
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Swap a freshly staged entry over an existing one (`install --force`).
/// The old entry is renamed aside first, so the shared path is never
/// half-written; if the final rename fails the old entry is put back.
fn replace_materialized_entry(
    src: &Path,
    dst: &Path,
    aside: &Path,
) -> io::Result<MaterializePlacement> {
    match std::fs::rename(dst, aside) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return place_materialized_entry(src, dst);
        }
        Err(e) => return Err(e),
    }
    match place_materialized_entry(src, dst) {
        Ok(MaterializePlacement::Placed) => {
            let _ = std::fs::remove_dir_all(aside);
            Ok(MaterializePlacement::Placed)
        }
        other => {
            if dst.exists() {
                // Another installer published its entry first; ours is stale.
                let _ = std::fs::remove_dir_all(aside);
                return other;
            }
            match std::fs::rename(aside, dst) {
                Ok(()) => other,
                Err(rollback) => Err(io::Error::other(format!(
                    "could not place the new entry and could not restore the previous one \
                     (kept at {}): {rollback}",
                    aside.display()
                ))),
            }
        }
    }
}

fn is_transient_rename_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    )
}

/// Test-only switch that forces the reflink attempt in
/// [`Linker::link_file_fresh`] to be treated as failed, so the
/// clonefile-failure fallback path can be exercised deterministically on
/// any filesystem (CI runs on reflink-capable APFS/btrfs where a real
/// `clonefile` would otherwise succeed). Compiled out of release builds.
#[cfg(test)]
pub(crate) static FORCE_REFLINK_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Relative target of the link at `<subdir>/node_modules/<dep_name>`
/// to a sibling entry `<sibling_subdir>/node_modules/<dep_name>` in the
/// same virtual store. Both entry names are single path components
/// (`dep_path_to_filename` escapes `/`), so this is the `pathdiff`
/// result spelled out: up out of `node_modules` (and the `@scope`
/// directory for a scoped name) and the entry, then down into the
/// sibling. Callers keep `pathdiff` for a sibling that shares the
/// entry's own name, where the two paths overlap further.
#[cfg(not(windows))]
fn sibling_link_target(sibling_subdir: &str, dep_name: &str) -> PathBuf {
    let mut target = PathBuf::from(if dep_name.contains('/') {
        "../../.."
    } else {
        "../.."
    });
    target.push(sibling_subdir);
    target.push("node_modules");
    target.push(dep_name);
    target
}

/// `@scope` directories under `pkg_nm_parent` that `pkg`'s scoped dependency
/// links go in.
fn dep_scope_dirs(pkg_nm_parent: &Path, pkg: &LockedPackage) -> Vec<PathBuf> {
    pkg.dependencies
        .keys()
        .filter(|name| name.starts_with('@'))
        .filter_map(|name| name.split_once('/'))
        .map(|(scope, _)| pkg_nm_parent.join(scope))
        .collect()
}

/// What [`Linker::virtual_store_hit`] found in the shared store.
pub(crate) enum VirtualStoreLookup {
    /// No reusable entry: the package has to be materialized.
    Miss,
    /// The entry is there. `reconciled_targets` holds the dependency
    /// links it repaired, when it had to, so callers that record them
    /// don't derive the same list a second time.
    Hit {
        reconciled_targets: Option<Vec<(String, PathBuf)>>,
    },
}

impl VirtualStoreLookup {
    pub(crate) fn is_hit(&self) -> bool {
        matches!(self, Self::Hit { .. })
    }
}

impl Linker {
    /// Detect the best linking strategy for the filesystem at the given path.
    ///
    /// One-arg form. Probes within one dir. Fine when store and
    /// project node_modules share the same mount. Use the two-arg
    /// form for installs where the store lives on a different
    /// filesystem than the project (USB drives, bind mounts, Docker
    /// volumes, cross-drive Windows installs). Otherwise the probe
    /// reports hardlink based on project-FS self-test, then every
    /// real link call crosses an FS boundary and hits EXDEV. Runtime
    /// falls back to `fs::copy` per file silently, thousands of
    /// wasted syscalls, user thinks they got hardlinks.
    ///
    /// Returns the same-filesystem strategy `auto` resolves to when the
    /// probe succeeds, `Copy` otherwise. The same-FS strategy is
    /// OS-specific: on macOS `auto` resolves to `ReflinkAuto` (APFS
    /// clonefile benchmarks ~1.91x faster than hardlink), on Linux and
    /// other targets it resolves to `Hardlink` (btrfs/xfs hardlink
    /// benchmarks ~2.4-2.6x faster than FICLONE reflink).
    ///
    /// The macOS `auto` resolution is conservative on non-APFS volumes:
    /// `clonefile` is APFS-only, so on an HFS+ volume (external drives,
    /// Fusion/older disks) the same-FS hardlink probe succeeds and
    /// resolves `ReflinkAuto`, but the real `clonefile` then fails.
    /// `link_file_fresh` handles this by falling the reflink back to a
    /// hardlink (which HFS+ supports) before copy, so a non-APFS same-FS
    /// target still gets zero-cost links rather than a per-file copy.
    /// This probe never yields the plain `Reflink` strategy — that is
    /// reachable only through explicit `packageImportMethod = clone` /
    /// `clone-or-copy`, which keep a plain copy fallback.
    pub fn detect_strategy(path: &Path) -> LinkStrategy {
        Self::detect_strategy_cross(path, path)
    }

    /// Two-arg probe. src is the store shard (or any dir on the
    /// store FS), dst is the project modules dir (or any dir on the
    /// destination FS). Probe creates a real cross-mount src file
    /// and tries to hardlink into dst, which catches EXDEV up front.
    /// A successful hardlink proves src and dst share a mount, so it
    /// doubles as the same-FS probe for reflink too (APFS clonefile /
    /// btrfs FICLONE require the same FS). Returns the OS-specific
    /// same-FS strategy when the probe succeeds (`ReflinkAuto` on macOS,
    /// `Hardlink` elsewhere), `Copy` otherwise.
    pub fn detect_strategy_cross(src_dir: &Path, dst_dir: &Path) -> LinkStrategy {
        // Same-FS strategy `auto` resolves to once the probe succeeds.
        // macOS/APFS clonefile is measurably faster than hardlink there;
        // Linux btrfs/xfs hardlink is measurably faster than FICLONE.
        // `ReflinkAuto` (not the plain `Reflink` explicit selections use)
        // carries the non-APFS hardlink-before-copy fallback.
        #[cfg(target_os = "macos")]
        const SAME_FS_STRATEGY: LinkStrategy = LinkStrategy::ReflinkAuto;
        #[cfg(not(target_os = "macos"))]
        const SAME_FS_STRATEGY: LinkStrategy = LinkStrategy::Hardlink;

        // Memoize per (src_dir, dst_dir) for the process lifetime.
        // The probe writes a real test file and tries hardlink,
        // ~2 syscalls + 2 unlinks. Multiple Linker instances within
        // one install (prewarm + final + per-workspace) all repeat
        // the probe; cache the answer.
        type ProbeKey = (std::path::PathBuf, std::path::PathBuf);
        static CACHE: std::sync::OnceLock<
            std::sync::RwLock<std::collections::HashMap<ProbeKey, LinkStrategy>>,
        > = std::sync::OnceLock::new();
        let key = (src_dir.to_path_buf(), dst_dir.to_path_buf());
        let cache = CACHE.get_or_init(Default::default);
        if let Some(hit) = cache.read().expect("probe cache poisoned").get(&key) {
            return *hit;
        }

        let test_src = src_dir.join(".aube-link-test-src");
        let test_dst = dst_dir.join(".aube-link-test-dst");

        let strategy = if std::fs::write(&test_src, b"test").is_ok() {
            let result = if std::fs::hard_link(&test_src, &test_dst).is_ok() {
                SAME_FS_STRATEGY
            } else {
                LinkStrategy::Copy
            };
            let _ = std::fs::remove_file(&test_src);
            let _ = std::fs::remove_file(&test_dst);
            result
        } else {
            LinkStrategy::Copy
        };

        // First-write-wins via `entry().or_insert`. Two concurrent
        // linker probes (prewarm + final) sharing the same
        // (src_dir, dst_dir) can race on the test files: one observes
        // hardlink-ok, the other sees the first writer's leftover and
        // falls back to Copy. `.insert()` would let the wrong Copy
        // result clobber the correct Hardlink for the rest of the
        // process; `or_insert` keeps whichever value landed first. (The
        // value at stake is the same-FS strategy above, not literally
        // Hardlink — ReflinkAuto on macOS.)
        *cache
            .write()
            .expect("probe cache poisoned")
            .entry(key)
            .or_insert(strategy)
    }

    /// Materialize a package in the global virtual store if not already present.
    ///
    /// Materialize `dep_path` into the shared global virtual store.
    ///
    /// Uses atomic rename to avoid TOCTOU races: materializes into a
    /// PID-stamped temp directory, then renames into place. If another
    /// process wins the race, its result is kept and the temp dir is
    /// cleaned up.
    ///
    /// Exposed so the install driver can pipeline GVS population into
    /// the fetch phase: as each tarball finishes importing into the
    /// CAS, the driver calls this to reflink the package into its
    /// `~/.cache/aube/virtual-store/<subdir>` entry. Link step 1 then
    /// hits the `pkg_nm_dir.exists()` fast path and only creates the
    /// per-project `.aube/<dep_path>` symlink.
    pub fn ensure_in_virtual_store(
        &self,
        dep_path: &str,
        pkg: &LockedPackage,
        index: &PackageIndex,
        stats: &mut LinkStats,
        // `link:` transitives the resolver pinned (e.g. via root
        // `pnpm.overrides`) need their on-disk target so the parent's
        // sibling symlink doesn't dangle into a non-existent
        // `.aube/<name>@link+...`. `None` means "no nested links in
        // this graph" and the materialize hot path stays unchanged.
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        // Global-store paths always run through the vstore_key map —
        // when hashes are installed this folds dep-graph + engine
        // state into the leaf name, so concurrent builds of the same
        // package against different toolchains don't collide.
        let subdir = self.virtual_store_subdir(dep_path);
        self.ensure_in_virtual_store_with_subdir(
            dep_path,
            &subdir,
            pkg,
            index,
            stats,
            nested_link_targets,
        )
    }

    /// `ensure_in_virtual_store` with the virtual-store subdir already
    /// computed by the caller. The link step's per-package par_iter
    /// derives `virtual_store_subdir(dep_path)` once to build the
    /// shared-store entry path, so passing it in here avoids recomputing
    /// the same `dep_path_to_filename` encode (a `String` alloc plus the
    /// escape/uppercase scans, and a second alloc + BLAKE3 short-hash on
    /// long/scoped/peer-context names). `subdir` MUST equal
    /// `self.virtual_store_subdir(dep_path)`; the public wrapper above
    /// guarantees that for callers that don't already have it.
    pub(crate) fn ensure_in_virtual_store_with_subdir(
        &self,
        dep_path: &str,
        subdir: &str,
        pkg: &LockedPackage,
        index: &PackageIndex,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        if self
            .virtual_store_hit(dep_path, subdir, pkg, stats, nested_link_targets)?
            .is_hit()
        {
            return Ok(());
        }
        self.materialize_into_virtual_store(
            dep_path,
            subdir,
            pkg,
            index,
            stats,
            nested_link_targets,
        )
    }

    /// Whether `subdir` already holds a materialized copy of `dep_path`
    /// this linker may reuse, repairing its dependency links if so.
    ///
    /// A shared entry only appears through the atomic rename in
    /// [`Self::materialize_into_virtual_store`], so one that exists is
    /// complete, and reusing it needs no `PackageIndex`. Link step 1
    /// checks this before it looks an index up, which lets a fresh
    /// `node_modules` over a warm global virtual store skip every store
    /// index read.
    pub(crate) fn virtual_store_hit(
        &self,
        dep_path: &str,
        subdir: &str,
        pkg: &LockedPackage,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<VirtualStoreLookup, Error> {
        // Under `--force` an existing entry is only trusted when this very
        // install just placed it.
        let fresh = self.fresh_virtual_store_entries.contains(dep_path);
        if self.force && !fresh {
            return Ok(VirtualStoreLookup::Miss);
        }
        let pkg_nm_dir = self
            .virtual_store
            .join(subdir)
            .join("node_modules")
            .join(&pkg.name);
        if !pkg_nm_dir.exists() {
            return Ok(VirtualStoreLookup::Miss);
        }
        let reconciled_targets = if fresh {
            None
        } else {
            Some(self.reconcile_virtual_store_entry(dep_path, pkg, nested_link_targets)?)
        };
        trace!("virtual store hit: {dep_path}");
        stats.packages_cached += 1;
        Ok(VirtualStoreLookup::Hit { reconciled_targets })
    }

    /// The miss half of [`Self::ensure_in_virtual_store_with_subdir`]:
    /// materialize `dep_path` from `index` and rename it into place.
    pub(crate) fn materialize_into_virtual_store(
        &self,
        dep_path: &str,
        subdir: &str,
        pkg: &LockedPackage,
        index: &PackageIndex,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        let _diag =
            aube_util::diag::Span::new(aube_util::diag::Category::Linker, "ensure_in_vstore")
                .with_meta_fn(|| {
                    format!(
                        r#"{{"name":{},"files":{}}}"#,
                        aube_util::diag::jstr(&pkg.name),
                        index.len()
                    )
                });

        // Materialize into a temp directory, then atomically rename into place
        // to avoid TOCTOU races between concurrent `aube install` processes.
        let tmp_name = materialize_tmp_name();
        let tmp_entry = self.virtual_store.join(&tmp_name);

        let result = self.materialize_at(
            &tmp_entry,
            &self.virtual_store,
            dep_path,
            pkg,
            index,
            stats,
            true,
            nested_link_targets,
        );

        if result.is_err() {
            let _ = std::fs::remove_dir_all(&tmp_entry);
            return result;
        }

        // Atomically move the dep_path entry from the temp dir to the final location.
        let final_entry = self.virtual_store.join(subdir);

        // Ensure the parent of the final entry exists (e.g. for scoped packages).
        if let Some(parent) = final_entry.parent()
            && let Err(e) = mkdirp(parent)
        {
            let _ = std::fs::remove_dir_all(&tmp_entry);
            return Err(e);
        }

        let placement = if self.force && final_entry.exists() {
            replace_materialized_entry(
                &tmp_entry,
                &final_entry,
                &self.virtual_store.join(materialize_tmp_name()),
            )
        } else {
            place_materialized_entry(&tmp_entry, &final_entry)
        };
        match placement {
            Ok(MaterializePlacement::Placed) => {
                trace!("atomically placed {subdir} in virtual store");
            }
            Ok(MaterializePlacement::LostRace) => {
                // Another process won the race — that's fine, use theirs.
                trace!("lost rename race for {dep_path}, using existing");
                // Undo the stats from our materialization since we're discarding it
                stats.packages_linked = stats.packages_linked.saturating_sub(1);
                stats.files_linked = stats.files_linked.saturating_sub(index.len());
                stats.packages_cached += 1;
                // Our staging entry was not moved, so discard its tree.
                let _ = std::fs::remove_dir_all(&tmp_entry);
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_entry);
                return Err(Error::Io(final_entry, e));
            }
        }

        Ok(())
    }

    /// Validate and repair the dependency links inside an existing global
    /// virtual-store package entry, returning the targets they now hold. The package directory itself can be a
    /// valid cache hit while one of its sibling links still targets an old
    /// graph identity.
    pub(crate) fn reconcile_virtual_store_entry(
        &self,
        dep_path: &str,
        pkg: &LockedPackage,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<Vec<(String, PathBuf)>, Error> {
        let pkg_nm_parent = self
            .virtual_store
            .join(self.virtual_store_subdir(dep_path))
            .join("node_modules");
        let targets = self.virtual_store_dep_link_targets(dep_path, pkg, nested_link_targets)?;
        for (dep_name, target) in &targets {
            let symlink_path = pkg_nm_parent.join(dep_name);
            if reconcile_dir_link(&symlink_path, target)? {
                continue;
            }
            if let Some(parent) = symlink_path.parent() {
                mkdirp(parent)?;
            }
            create_dir_link_idempotent(target, &symlink_path)?;
        }
        Ok(targets)
    }

    /// The dependency links a global virtual-store entry holds, as
    /// `(dep_name, target)` in the form they're written: relative sibling
    /// paths (absolute on Windows, where junctions store one) and the
    /// absolute on-disk path for `link:` transitives. Pure computation,
    /// shared by [`Self::reconcile_virtual_store_entry`] and the link
    /// phase's record of what it left on disk.
    pub(crate) fn virtual_store_dep_link_targets(
        &self,
        #[cfg_attr(windows, allow(unused_variables))] dep_path: &str,
        pkg: &LockedPackage,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<Vec<(String, PathBuf)>, Error> {
        #[cfg(not(windows))]
        let own_subdir = self.virtual_store_subdir(dep_path);
        #[cfg(not(windows))]
        let pkg_nm_parent = self.virtual_store.join(&own_subdir).join("node_modules");
        let mut targets = Vec::with_capacity(pkg.dependencies.len());
        for (dep_name, dep_version) in &pkg.dependencies {
            if dep_name == &pkg.name {
                continue;
            }
            validate_package_link_name(dep_name)?;
            let dep_dep_path = aube_lockfile::dep_edge_key(dep_name, dep_version);
            let target = if let Some(abs_target) =
                nested_link_targets.and_then(|targets| targets.get(&dep_dep_path))
            {
                abs_target.clone()
            } else {
                let sibling_subdir = self.virtual_store_subdir(&dep_dep_path);
                #[cfg(not(windows))]
                {
                    let diff = || {
                        let sibling_abs = self
                            .virtual_store
                            .join(&sibling_subdir)
                            .join("node_modules")
                            .join(dep_name);
                        let symlink_path = pkg_nm_parent.join(dep_name);
                        let link_parent = symlink_path.parent().unwrap_or(&pkg_nm_parent);
                        pathdiff::diff_paths(&sibling_abs, link_parent)
                            .unwrap_or_else(|| sibling_abs.clone())
                    };
                    if sibling_subdir == own_subdir {
                        diff()
                    } else {
                        let target = sibling_link_target(&sibling_subdir, dep_name);
                        debug_assert_eq!(target, diff());
                        target
                    }
                }
                #[cfg(windows)]
                {
                    self.virtual_store
                        .join(sibling_subdir)
                        .join("node_modules")
                        .join(dep_name)
                }
            };
            targets.push((dep_name.clone(), target));
        }
        Ok(targets)
    }

    /// Materialize a per-project `.aube` entry. Under `--force` an existing
    /// entry is set aside first and only deleted once the replacement is
    /// complete; if materializing fails, the partial entry is dropped and
    /// the original is restored.
    pub(crate) fn materialize_replacing<'a>(
        &self,
        aube_dir: &Path,
        dep_path: &str,
        pkg: &LockedPackage,
        files: impl Into<PackageFiles<'a>>,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        let entry = &aube_dir.join(self.aube_dir_entry_name(dep_path));
        let aside = if self.force && entry.symlink_metadata().is_ok() {
            let aside = aube_dir.join(materialize_tmp_name());
            std::fs::rename(entry, &aside).map_err(|e| Error::Io(entry.to_path_buf(), e))?;
            Some(aside)
        } else {
            None
        };
        let result = self.materialize_at(
            entry,
            aube_dir,
            dep_path,
            pkg,
            files,
            stats,
            false,
            nested_link_targets,
        );
        if let Some(aside) = aside {
            if result.is_ok() {
                let _ = std::fs::remove_dir_all(&aside);
            } else {
                try_remove_entry(entry);
                if let Err(e) = std::fs::rename(&aside, entry) {
                    tracing::warn!(
                        "could not restore {} after a failed --force relink (kept at {}): {e}",
                        entry.display(),
                        aside.display()
                    );
                }
            }
        }
        result
    }

    /// Materialize a globally-reproducible local source (a `git`
    /// dependency or a remote `.tgz`) into the shared virtual store and
    /// point the per-project `.aube/<dep_path>` entry at it — the exact
    /// arrangement Step 1 produces for a registry package.
    ///
    /// Used when both the source and its dependency closure are globally
    /// shareable, so shared dependents can link to the same global paths.
    /// Project-relative sources and their dependents instead materialize
    /// per-project with `apply_hashes = false`.
    pub(crate) fn ensure_shared_local_in_global_store(
        &self,
        aube_dir: &Path,
        dep_path: &str,
        pkg: &LockedPackage,
        index: &PackageIndex,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        let local_aube_entry = aube_dir.join(self.aube_dir_entry_name(dep_path));
        let global_entry = self.virtual_store.join(self.virtual_store_subdir(dep_path));
        let state = self.forced_entry_state(classify_entry_state(&local_aube_entry, &global_entry));
        if matches!(state, EntryState::Fresh) {
            self.reconcile_virtual_store_entry(dep_path, pkg, nested_link_targets)?;
            stats.packages_cached += 1;
            return Ok(());
        }
        self.ensure_in_virtual_store(dep_path, pkg, index, stats, nested_link_targets)?;
        if matches!(state, EntryState::Stale) {
            // A prior install — or an older aube that always
            // materialized git/remote sources per-project — may have
            // left a real directory or a stale symlink here. Clear
            // either shape before pointing the entry at the shared
            // store (`try_remove_entry` handles dir, symlink, and
            // dangling-link cases).
            try_remove_entry(&local_aube_entry);
        }
        if let Some(parent) = local_aube_entry.parent() {
            mkdirp(parent)?;
        }
        sys::create_dir_link(&global_entry, &local_aube_entry)
            .map_err(|e| Error::Io(local_aube_entry.clone(), e))?;
        Ok(())
    }

    /// Materialize a single package directly into the per-project
    /// virtual store at `aube_dir/<dep_path>/node_modules/<name>/`.
    ///
    /// Idempotent: if the entry already exists, counts as cached and
    /// returns. Otherwise materializes into a unique temp directory
    /// and atomically renames that entry into place so duplicate
    /// in-process fetch events for the same dep-path cannot race while
    /// writing `node_modules/.aube/<dep_path>/`. Used by the
    /// install-time materializer to pipeline the link work into the
    /// fetch phase under non-GVS mode, so the dedicated link phase only
    /// has to create top-level `node_modules/<name>` symlinks.
    pub fn ensure_in_aube_dir(
        &self,
        aube_dir: &Path,
        dep_path: &str,
        pkg: &LockedPackage,
        index: &PackageIndex,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        let subdir = self.aube_dir_entry_name(dep_path);
        let final_entry = aube_dir.join(&subdir);
        if final_entry.exists() {
            stats.packages_cached += 1;
            return Ok(());
        }

        let tmp_name = materialize_tmp_name();
        let tmp_entry = aube_dir.join(&tmp_name);
        let result = self.materialize_at(
            &tmp_entry,
            aube_dir,
            dep_path,
            pkg,
            index,
            stats,
            false,
            nested_link_targets,
        );

        if result.is_err() {
            let _ = std::fs::remove_dir_all(&tmp_entry);
            return result;
        }

        if let Some(parent) = final_entry.parent()
            && let Err(e) = mkdirp(parent)
        {
            let _ = std::fs::remove_dir_all(&tmp_entry);
            return Err(e);
        }

        match place_materialized_entry(&tmp_entry, &final_entry) {
            Ok(MaterializePlacement::Placed) => {}
            Ok(MaterializePlacement::LostRace) => {
                stats.packages_linked = stats.packages_linked.saturating_sub(1);
                stats.files_linked = stats.files_linked.saturating_sub(index.len());
                stats.packages_cached += 1;
                let _ = std::fs::remove_dir_all(&tmp_entry);
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_entry);
                return Err(Error::Io(final_entry, e));
            }
        }

        Ok(())
    }

    /// Materialize a package's files and dependency links at an explicit entry path.
    ///
    /// `entry_dir` contains the package's `node_modules` directory.
    /// `final_base_dir` is the store root containing the final entries. These differ for `.tmp-*` staging dirs; Windows
    /// junctions need the final root because they persist absolute
    /// targets at creation time.
    ///
    /// `apply_hashes` controls whether dependency-link target names are run
    /// through `vstore_key` (the content-addressed name) or used as
    /// raw `dep_path` strings. Global-store callers pass `true` so
    /// the shared `~/.cache/aube/virtual-store/` can hold isolated
    /// copies for each `(deps_hash, engine)` combination;
    /// per-project `.aube/` callers pass `false` because node's
    /// runtime module walk resolves by dep_path only.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_at<'a>(
        &self,
        entry_dir: &Path,
        final_base_dir: &Path,
        dep_path: &str,
        pkg: &LockedPackage,
        files: impl Into<PackageFiles<'a>>,
        stats: &mut LinkStats,
        apply_hashes: bool,
        // dep_path → absolute on-disk target for any `link:` packages
        // referenced as transitive deps. When the parent itself is a
        // `file:` Directory or `link:` Link (workspace-style locals),
        // its `package.json` may declare `link:./libs/foo` deps that
        // point inside the parent's source tree. We sidestep the
        // virtual store for those — there is no `.aube/<dep>@link+...`
        // entry — and symlink straight to the on-disk path the
        // resolver pinned. `None` means "no nested link transitives in
        // this graph", which is the common case.
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        #[cfg(not(windows))]
        let _ = final_base_dir;

        validate_package_link_name(&pkg.name)?;
        for dep_name in pkg.dependencies.keys() {
            validate_package_link_name(dep_name)?;
        }
        let files = files.into();
        let pkg_nm_parent = entry_dir.join("node_modules");
        let pkg_nm_dir = pkg_nm_parent.join(&pkg.name);
        match files {
            PackageFiles::Index(index) => {
                self.link_package_files(entry_dir, &pkg_nm_dir, pkg, index)?;
            }
            PackageFiles::Tree(tree) => {
                // The clone creates the package directory itself.
                let mut parents = dep_scope_dirs(&pkg_nm_parent, pkg);
                if let Some(parent) = pkg_nm_dir.parent() {
                    parents.push(parent.to_path_buf());
                }
                parents.sort_unstable();
                parents.dedup();
                create_dirs_under(entry_dir, &parents)?;
                clone_dir(tree, &pkg_nm_dir).map_err(|e| Error::Io(tree.to_path_buf(), e))?;
            }
        }
        stats.files_linked += files.len();

        // Apply any user-supplied patch for this `(name, version)`.
        // Patches are applied *after* the files have been linked into
        // the virtual store but *before* transitive symlinks, so the
        // patched bytes live alongside the unpatched ones at a
        // distinct subdir (the graph hash callback is responsible for
        // making sure that's true).
        if let Some((patch_key, patch_text)) = pkg.lookup_patch(&self.patches) {
            apply_multi_file_patch(&pkg_nm_dir, patch_text)
                .map_err(|msg| Error::Patch(patch_key, msg))?;
        }

        // Create symlinks for transitive dependencies. Parents for
        // scoped packages were added to the `parents` batch above, so
        // we no longer need a per-symlink mkdirp. We also skip the
        // `symlink_metadata().is_ok()` existence check: callers
        // guarantee the target directory is freshly created (either a
        // `.tmp-<pid>-...` staging dir for the global virtual store or
        // a per-project `.aube/<dep_path>` that the caller just
        // ensured is empty), so nothing can be in the way.
        for (dep_name, dep_version) in &pkg.dependencies {
            let dep_dep_path = aube_lockfile::dep_edge_key(dep_name, dep_version);
            // Skip any dep whose name matches the package being
            // materialized, regardless of version. The symlink would
            // land at `pkg_nm_parent.join(dep_name)` which is exactly
            // `pkg_nm_dir` — the directory we just populated with the
            // package's own files — and `create_dir_link` would fail
            // EEXIST. The skip used to require version-equality too,
            // but published packages occasionally declare a *different*
            // version of themselves as a dep (e.g. `react_ujs@3.3.0`
            // pins `react_ujs@^2.7.1`, an artifact of how its build
            // script generates its package.json). Treat that as a
            // self-reference: `require('<self>')` from inside the
            // package resolves to its own files, matching what npm /
            // pnpm / yarn end up with after their hoisting passes.
            if dep_name == &pkg.name {
                continue;
            }
            let symlink_path = pkg_nm_parent.join(dep_name);
            // `link:` transitive: the resolver pinned an absolute
            // on-disk target. Skip the virtual-store sibling lookup
            // (there is no `.aube/<dep>@link+...` entry for these) and
            // symlink straight at the source directory.
            //
            // Store the absolute target verbatim. A relative path
            // would have to thread two pitfalls at once: the GVS
            // tmp→final rename (link's own depth changes by one) AND
            // macOS `/tmp`→`/private/tmp` symlink expansion (the dir
            // the OS resolves the link from is one level deeper than
            // `self.virtual_store` lexically suggests). Either alone
            // is fixable; together every `pathdiff` variant lands one
            // component off and the link dangles. Sibling symlinks
            // get away with relative paths because both endpoints
            // live inside `entry_dir` and move together; nested-link
            // targets are *external* (under `project_dir`) so the
            // tricks that work for siblings don't apply. Windows
            // already uses absolute targets for the same reason (see
            // the `#[cfg(windows)]` block below).
            if let Some(map) = nested_link_targets
                && let Some(abs_target) = map.get(&dep_dep_path)
            {
                sys::create_dir_link(abs_target, &symlink_path)
                    .map_err(|e| Error::Io(symlink_path.clone(), e))?;
                continue;
            }
            // Match the parent's convention: global-store materialization
            // walks sibling subdirs under their hashed names, while the
            // per-project `.aube/` layout uses raw dep_paths.
            let sibling_subdir = if apply_hashes {
                self.virtual_store_subdir(&dep_dep_path)
            } else {
                self.aube_dir_entry_name(&dep_dep_path)
            };
            // Compute the relative path from the symlink's parent to
            // the sibling dep directory. The symlink's parent is
            // `pkg_nm_parent/` for a bare name but
            // `pkg_nm_parent/@scope/` for a scoped one, so we can't
            // hard-code `../..` — doing so would undercount by one
            // level for every scoped transitive dep and produce a
            // dangling link. `pathdiff::diff_paths` walks the
            // difference for us, yielding `../..` for `foo` and
            // `../../..` for `@vue/shared`, both relative to whatever
            // parent `symlink_path` ends up with.
            // `pkg_nm_parent` is `<entry_dir>/node_modules/`, so
            // two parents deep brings us to the store root where all
            // sibling subdirs live side-by-side.
            #[cfg(not(windows))]
            let target = {
                let virtual_root = pkg_nm_parent
                    .parent()
                    .and_then(Path::parent)
                    .unwrap_or(&pkg_nm_parent);
                let sibling_abs = virtual_root
                    .join(&sibling_subdir)
                    .join("node_modules")
                    .join(dep_name);
                let link_parent = symlink_path.parent().unwrap_or(&pkg_nm_parent);
                pathdiff::diff_paths(&sibling_abs, link_parent)
                    .unwrap_or_else(|| sibling_abs.clone())
            };

            // Staged materialization writes into `.tmp-<pid>-<id>/`,
            // then atomic-renames the entry into its final store location.
            // POSIX symlinks store the relative offset verbatim.
            // Offset stays invariant under the entry rename, so the
            // link resolves correctly after the move. Windows junctions
            // resolve the target against `link.parent()` at create time
            // and persist an absolute path, which binds the junction to
            // the temporary entry. Point Windows at the final root up front
            // so the stored absolute path survives the rename.
            #[cfg(windows)]
            let target = final_base_dir
                .join(&sibling_subdir)
                .join("node_modules")
                .join(dep_name);

            sys::create_dir_link(&target, &symlink_path)
                .map_err(|e| Error::Io(symlink_path.clone(), e))?;
        }

        stats.packages_linked += 1;
        trace!("materialized {dep_path} ({} files)", files.len());
        Ok(())
    }

    /// Link every file in `index` from the content store into the fresh
    /// package directory `pkg_nm_dir`, creating the directories the package
    /// and its scoped dependency links need.
    fn link_package_files(
        &self,
        entry_dir: &Path,
        pkg_nm_dir: &Path,
        pkg: &LockedPackage,
        index: &PackageIndex,
    ) -> Result<(), Error> {
        // Pre-compute the set of unique parent directories across
        // every file in the index AND every scoped transitive-dep
        // symlink we're about to create, then mkdir them in a single
        // pass. Previously each file looped through `mkdirp(parent)`
        // which always did an `exists()` check (= statx syscall) even
        // though the same parents were shared by dozens of siblings —
        // `materialize_at` for a typical 32-file npm package
        // resulted in ~25 redundant statx calls. Collecting the unique
        // parents first, sorting by length (so ancestors precede
        // descendants), and calling `create_dir_all` once each cuts
        // out the redundant stats entirely. `BTreeSet` sorts
        // lexicographically, which is good enough because every
        // ancestor of a directory is a prefix of it.
        // Collect into Vec + sort + dedup instead of BTreeSet. For a
        // package with thousands of files (typescript, next), the
        // BTreeSet's per-insert log-N PathBuf comparison (~50-byte
        // memcmps) was a measurable cost on top of the redundant
        // create_dir_all that the set was deduplicating in the first
        // place.
        let mut parents: Vec<PathBuf> = Vec::with_capacity(index.len() / 4 + 4);
        parents.push(pkg_nm_dir.to_path_buf());
        // Validate every key once here. The file-linking loop below
        // walks the same immutable index, so skipping the check
        // there is safe.
        for rel_path in index.keys() {
            validate_index_key(rel_path)?;
            let target = pkg_nm_dir.join(rel_path);
            if let Some(parent) = target.parent() {
                parents.push(parent.to_path_buf());
            }
        }
        // Scoped transitive deps need `pkg_nm_parent/@scope/` to exist
        // before the symlink call; include those parents in the batch.
        parents.extend(dep_scope_dirs(&entry_dir.join("node_modules"), pkg));
        parents.sort_unstable();
        parents.dedup();
        create_dirs_under(entry_dir, &parents)?;

        // Linux can resolve every destination relative to one open package
        // directory instead of walking the long GVS staging path per file.
        // Failure to open is harmless: `link_file_fresh` retains the portable
        // full-path operation and its existing copy fallback.
        #[cfg(target_os = "linux")]
        let pkg_nm_dir_fd = std::fs::File::open(pkg_nm_dir).ok();
        #[cfg(not(target_os = "linux"))]
        let pkg_nm_dir_fd: Option<std::fs::File> = None;

        // `materialize_at` always writes into a fresh location
        // (either a `.tmp-<pid>-...` staging dir for the global virtual
        // store or a per-project `.aube/<dep_path>` just created by
        // the caller), so we can skip the `remove_file(dst)` that
        // `link_file` does defensively. Pass `fresh = true` to suppress
        // the unlink syscall on every file. For a 1.4k-package install
        // that's ~45k wasted `unlink` calls on the hot path.
        let link_one = |(rel_path, stored): (&String, &StoredFile)| -> Result<LinkStrategy, Error> {
            // Key already validated in the parent-collection loop
            // above. The index is immutable between the two loops.
            let target = pkg_nm_dir.join(rel_path);

            let realized =
                match self.link_file_fresh(stored, rel_path, &target, pkg_nm_dir_fd.as_ref()) {
                    Ok(realized) => realized,
                    Err(e) => {
                        if let Error::MissingStoreFile { .. } = &e {
                            invalidate_stale_index_for_package(&self.store, pkg);
                        }
                        return Err(e);
                    }
                };

            if stored.executable {
                // `create_cas_file` writes every CAS entry as 0o644
                // unconditionally; the only place a CAS entry's
                // shared inode gets the +x bit is the very first
                // `make_executable` call against a hardlinked or
                // reflinked target — that `chmod` upgrades the
                // shared inode for every later linker that points
                // at it. Skipping the call (an earlier optimization)
                // produced 0o644 binaries on cold installs and
                // broke every CLI shipped via npm.
                #[cfg(unix)]
                xx::file::make_executable(&target).map_err(|e| Error::Xx(e.to_string()))?;
            }
            Ok(realized)
        };
        // A package is materialized as one task, so a large one that
        // finishes downloading last links its files alone after every
        // other package is done: date-fns (4.8k files) held a cold install
        // open for ~110 ms after its import. Spread large packages across
        // the linker pool; below the threshold the handoff isn't worth it.
        const PARALLEL_LINK_MIN_FILES: usize = 256;
        if index.len() >= PARALLEL_LINK_MIN_FILES {
            use rayon::prelude::*;
            with_link_pool(self.link_parallelism(), || {
                if cfg!(target_os = "linux") && matches!(self.strategy, LinkStrategy::Hardlink) {
                    // linkat takes the destination directory's write lock.
                    // Give each directory one worker so siblings do not spin
                    // on that lock, while independent directories still link
                    // concurrently.
                    let mut directories: rustc_hash::FxHashMap<_, Vec<_>> = Default::default();
                    for entry in index {
                        directories
                            .entry(Path::new(entry.0).parent())
                            .or_default()
                            .push(entry);
                    }
                    directories.into_par_iter().try_for_each(|(_, files)| {
                        let mut files = files.into_iter();
                        while let Some(entry) = files.next() {
                            if matches!(link_one(entry)?, LinkStrategy::Copy) {
                                // An explicitly requested hardlink can still
                                // fall back to copy (for example, on EXDEV).
                                // Copies benefit from per-file parallelism.
                                return files
                                    .as_slice()
                                    .par_iter()
                                    .try_for_each(|entry| link_one(*entry).map(|_| ()));
                            }
                        }
                        Ok(())
                    })
                } else {
                    index
                        .par_iter()
                        .try_for_each(|entry| link_one(entry).map(|_| ()))
                }
            })?;
        } else {
            index
                .iter()
                .try_for_each(|entry| link_one(entry).map(|_| ()))?;
        }
        Ok(())
    }

    /// Hardlink-or-copy a file into a freshly-created destination.
    /// Assumes `dst` does not exist — callers (`materialize_at`)
    /// always write into a `.tmp-<pid>-...` staging dir or a
    /// just-wiped per-project `.aube/<dep_path>`, so the defensive
    /// `remove_file(dst)` an idempotent variant would need is skipped.
    /// Eliminates one syscall per linked file (~45k on the medium
    /// benchmark fixture).
    /// Returns the realized strategy, including any fallback.
    pub(crate) fn link_file_fresh(
        &self,
        stored: &StoredFile,
        rel_path: &str,
        dst: &Path,
        dst_dir: Option<&std::fs::File>,
    ) -> Result<LinkStrategy, Error> {
        let map_io = |e: std::io::Error| classify_link_error(stored, rel_path, dst, e);
        let missing_source = || Error::MissingStoreFile {
            store_path: stored.store_path.clone(),
            rel_path: rel_path.to_string(),
        };
        // Track the realized strategy (may differ from `self.strategy` when
        // a reflink or hardlink falls back to copy) for diagnostic
        // attribution. Diag emits a `linker.link_<strategy>` event with
        // the per-file duration so the analyzer can break down link cost
        // by realized path: reflink (zero-copy CoW), hardlink (zero-cost
        // metadata link), or copy (full byte transfer).
        let diag_t0 = aube_util::diag::enabled().then(std::time::Instant::now);
        let realized: &'static str;
        match self.strategy {
            // Both reflink strategies use clonefile directly, including for
            // small files. On macOS std::fs::copy also attempts a clone,
            // but opens and inspects the source first. They differ in fallback:
            //   * `Reflink` (explicit `clone` / `clone-or-copy`) — the
            //     documented contract is reflink with a plain copy
            //     fallback, so a clonefile failure degrades straight to
            //     copy.
            //   * `ReflinkAuto` (`auto` on a same-FS macOS target) — the
            //     probe already proved the target shares a mount, so on a
            //     non-APFS same-FS volume (HFS+, where `clonefile` is
            //     unsupported but hardlinks are not) it tries a zero-cost
            //     hardlink before copy, except for small macOS files whose
            //     independent-copy fallback is preserved.
            LinkStrategy::Reflink | LinkStrategy::ReflinkAuto => {
                let reflink_result = {
                    #[cfg(test)]
                    {
                        if FORCE_REFLINK_FAILURE.load(std::sync::atomic::Ordering::Relaxed) {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::Unsupported,
                                "forced reflink failure (test)",
                            ))
                        } else {
                            reflink_copy::reflink(&stored.store_path, dst)
                        }
                    }
                    #[cfg(not(test))]
                    {
                        reflink_copy::reflink(&stored.store_path, dst)
                    }
                };
                if let Err(e) = reflink_result {
                    // Source-missing short-circuit avoids the misleading
                    // "fell back to copy" trace and the redundant copy
                    // attempt that would just ENOENT for the same reason.
                    if !stored.store_path.exists() {
                        return Err(missing_source());
                    }
                    // `auto` (ReflinkAuto) is the resolved strategy only
                    // when the same-FS probe succeeded, so the target is
                    // known same-filesystem. `reflink_copy::reflink` uses
                    // `clonefile`, which is APFS-only: on an HFS+ volume it
                    // fails even though the volume is same-FS and supports
                    // hardlinks. There, try a hardlink before degrading to
                    // a full per-file copy — a hardlink is zero-cost and
                    // preserves the dedupe the probe promised, where copy
                    // silently regresses to a byte transfer per file.
                    // Explicit `clone` / `clone-or-copy` (Reflink) keep
                    // their documented copy fallback and skip this step.
                    //
                    // Surface the hardlink attempt's OWN error in the copy
                    // trace: if the auto hardlink itself fails (a cross-mount
                    // edge the probe missed, a transient permission error), it
                    // — not the original reflink error — is the proximate
                    // cause of the copy, so reporting only `e` would point at
                    // the wrong failure.
                    // Small macOS files previously used an independent copy.
                    // Preserve that isolation when clonefile is unavailable:
                    // edits to installed files must not modify the shared CAS.
                    let allow_hardlink_fallback =
                        matches!(self.strategy, LinkStrategy::ReflinkAuto)
                            && !(cfg!(target_os = "macos")
                                && matches!(stored.size, Some(size) if size <= 16 * 1024));
                    let hardlinked = if allow_hardlink_fallback {
                        match std::fs::hard_link(&stored.store_path, dst) {
                            Ok(()) => {
                                trace!("reflink failed, fell back to hardlink: {e}");
                                true
                            }
                            Err(he) => {
                                trace!(
                                    "reflink failed ({e}); hardlink fallback also failed ({he}); falling back to copy"
                                );
                                false
                            }
                        }
                    } else {
                        false
                    };
                    if hardlinked {
                        realized = "reflink_fallback_hardlink";
                    } else {
                        if !allow_hardlink_fallback {
                            trace!("reflink failed, falling back to copy: {e}");
                        }
                        std::fs::copy(&stored.store_path, dst).map_err(map_io)?;
                        realized = "reflink_fallback_copy";
                    }
                } else {
                    realized = "reflink";
                }
            }
            LinkStrategy::Hardlink => {
                #[cfg(target_os = "linux")]
                let hardlink_result = if let Some(dst_dir) = dst_dir {
                    use std::ffi::CString;
                    use std::os::fd::AsRawFd;
                    use std::os::unix::ffi::OsStrExt;

                    let source = CString::new(stored.store_path.as_os_str().as_bytes());
                    let relative = CString::new(rel_path.as_bytes());
                    match (source, relative) {
                        (Ok(source), Ok(relative)) => {
                            // SAFETY: both C strings live through the call and
                            // `dst_dir` owns a valid package-directory fd.
                            let result = unsafe {
                                libc::linkat(
                                    libc::AT_FDCWD,
                                    source.as_ptr(),
                                    dst_dir.as_raw_fd(),
                                    relative.as_ptr(),
                                    0,
                                )
                            };
                            if result == 0 {
                                Ok(())
                            } else {
                                Err(std::io::Error::last_os_error())
                            }
                        }
                        _ => Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "hardlink path contains nul",
                        )),
                    }
                } else {
                    std::fs::hard_link(&stored.store_path, dst)
                };
                #[cfg(not(target_os = "linux"))]
                let hardlink_result = {
                    let _ = dst_dir;
                    std::fs::hard_link(&stored.store_path, dst)
                };

                if let Err(e) = hardlink_result {
                    if !stored.store_path.exists() {
                        return Err(missing_source());
                    }
                    // Fall back to copy on cross-filesystem errors (EXDEV)
                    trace!("hardlink failed, falling back to copy: {e}");
                    std::fs::copy(&stored.store_path, dst).map_err(map_io)?;
                    realized = "hardlink_fallback_copy";
                } else {
                    realized = "hardlink";
                }
            }
            LinkStrategy::Copy => {
                std::fs::copy(&stored.store_path, dst).map_err(map_io)?;
                realized = "copy";
            }
        }

        if let Some(t0) = diag_t0 {
            // `realized` is one of six static strings; matching is
            // O(1) and the static `&str` keeps the JSONL category compact.
            let name = match realized {
                "reflink" => "link_reflink",
                "reflink_fallback_hardlink" => "link_reflink_fallback_hardlink",
                "reflink_fallback_copy" => "link_reflink_fallback",
                "hardlink" => "link_hardlink",
                "hardlink_fallback_copy" => "link_hardlink_fallback",
                "copy" => "link_copy",
                _ => "link_unknown",
            };
            aube_util::diag::event(aube_util::diag::Category::Linker, name, t0.elapsed(), None);
        }
        Ok(match realized {
            "hardlink" | "reflink_fallback_hardlink" => LinkStrategy::Hardlink,
            "reflink" => LinkStrategy::Reflink,
            _ => LinkStrategy::Copy,
        })
    }
}

/// Translate a copy failure into the most informative linker error.
/// ENOENT can mean either side of the operation is missing — stat the
/// source CAS shard to attribute it. A missing shard means the cached
/// package index is out of sync with the on-disk store, which the
/// caller can recover from by invalidating the cached index and
/// re-importing the tarball.
fn classify_link_error(
    stored: &StoredFile,
    rel_path: &str,
    dst: &Path,
    err: std::io::Error,
) -> Error {
    if err.kind() == std::io::ErrorKind::NotFound && !stored.store_path.exists() {
        return Error::MissingStoreFile {
            store_path: stored.store_path.clone(),
            rel_path: rel_path.to_string(),
        };
    }
    Error::Io(dst.to_path_buf(), err)
}

/// Best-effort drop the cached package index when materialize discovers
/// its referenced CAS shard is gone. Callers always surface the original
/// `MissingStoreFile` error first; this side effect just makes sure the
/// next install miss `load_index` instead of looping on the same dead
/// reference. If the cache write fails (e.g. permission error), warn
/// loudly so the user knows the auto-recovery didn't take and they need
/// to wipe the index dir by hand (run `aube store path` to find it).
pub(crate) fn invalidate_stale_index_for_package(store: &aube_store::Store, pkg: &LockedPackage) {
    match store.invalidate_cached_index(pkg.registry_name(), &pkg.version, pkg.integrity.as_deref())
    {
        Ok(true) => debug!("invalidated stale index for {}", pkg.spec_key()),
        Ok(false) => {}
        Err(e) => warn!(
            "failed to invalidate stale index for {}: {e}; manual recovery: rm -rf \"$(aube store path)/index\"",
            pkg.spec_key()
        ),
    }
}

/// Defence in depth for the tarball path-traversal class. The
/// primary guard lives in `aube_store::import_tarball`, which
/// refuses malformed entries before they enter the `PackageIndex`.
/// This helper is the last check before `base.join(key)` is
/// written through the linker, so an index loaded from a cache
/// file that predates the store-side validation (or a bug that
/// lets a traversing key slip past it) still cannot produce a
/// file outside the package root.
pub(crate) fn validate_index_key(key: &str) -> Result<(), Error> {
    if key.is_empty()
        || key.starts_with('/')
        || key.starts_with('\\')
        || key.contains('\0')
        || key.contains('\\')
    {
        return Err(Error::UnsafeIndexKey(key.to_string()));
    }
    // Reject any `..` component or Windows drive prefix like `C:`
    // that would make `Path::join` escape the base.
    for component in std::path::Path::new(key).components() {
        match component {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(Error::UnsafeIndexKey(key.to_string()));
            }
            std::path::Component::Normal(os) => {
                #[cfg(windows)]
                {
                    if let Some(s) = os.to_str()
                        && s.contains(':')
                    {
                        return Err(Error::UnsafeIndexKey(key.to_string()));
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = os;
                }
            }
            std::path::Component::CurDir => {}
        }
    }
    Ok(())
}

/// Validate a package/dependency alias before it becomes a path below
/// `node_modules`. npm names allow either `name` or `@scope/name`; every
/// other slash shape is a filesystem path, not a package slot.
pub(crate) fn validate_package_link_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') || name.starts_with('/') {
        return Err(Error::UnsafePackageName(name.to_string()));
    }
    let parts: Vec<&str> = name.split('/').collect();
    let ok = match parts.as_slice() {
        [bare] => is_safe_package_component(bare),
        [scope, bare] => {
            scope.starts_with('@')
                && scope.len() > 1
                && is_safe_package_component(scope)
                && is_safe_package_component(bare)
        }
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(Error::UnsafePackageName(name.to_string()))
    }
}

fn is_safe_package_component(component: &str) -> bool {
    if component.is_empty() || matches!(component, "." | "..") {
        return false;
    }
    if component.len() >= 2 && component.as_bytes()[1] == b':' {
        return false;
    }
    !std::path::Path::new(component).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    })
}

#[cfg(test)]
mod package_name_tests {
    use super::*;

    #[test]
    fn validate_package_link_name_accepts_npm_slots() {
        validate_package_link_name("react").unwrap();
        validate_package_link_name("@scope/pkg").unwrap();
    }

    #[test]
    fn validate_package_link_name_rejects_path_shapes() {
        for name in [
            "",
            ".",
            "..",
            "../evil",
            "@scope/../evil",
            "@scope/pkg/extra",
            "/abs",
            "C:evil",
            "pkg\\evil",
            "pkg\0evil",
        ] {
            assert!(
                matches!(
                    validate_package_link_name(name),
                    Err(Error::UnsafePackageName(_))
                ),
                "{name:?} should be rejected"
            );
        }
    }
}

#[cfg(test)]
mod create_dirs_under_tests {
    use super::*;

    #[test]
    fn creates_nested_dirs_under_a_missing_base() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join(".tmp-1-0");
        let dirs = vec![
            base.join("pkg@1.0.0/node_modules/@scope/pkg"),
            base.join("pkg@1.0.0/node_modules/@scope/pkg/lib/deep"),
            base.join("pkg@1.0.0/node_modules/@other"),
        ];
        create_dirs_under(&base, &dirs).unwrap();
        for dir in &dirs {
            assert!(dir.is_dir(), "{} missing", dir.display());
        }
    }

    #[test]
    fn accepts_dirs_that_already_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("pkg/node_modules/pkg/lib");
        std::fs::create_dir_all(&existing).unwrap();
        let dirs = vec![
            existing.clone(),
            tmp.path().join("pkg/node_modules/pkg/bin"),
        ];
        create_dirs_under(tmp.path(), &dirs).unwrap();
        assert!(dirs.iter().all(|dir| dir.is_dir()));
    }

    #[test]
    fn rejects_a_file_in_the_way() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("pkg")).unwrap();
        std::fs::write(tmp.path().join("pkg/lib"), "").unwrap();
        let err = create_dirs_under(tmp.path(), &[tmp.path().join("pkg/lib/x")]).unwrap_err();
        assert!(matches!(err, Error::Io(ref path, _) if path.ends_with("pkg/lib")));
    }
}
