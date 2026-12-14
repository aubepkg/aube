use aube_lockfile::dep_path_filename::dep_path_to_filename;

pub(super) fn invalidate_changed_aube_entries(
    aube_dir: &std::path::Path,
    dep_paths: &[String],
    virtual_store_dir_max_length: usize,
) -> usize {
    let mut removed = 0usize;
    for dep_path in dep_paths {
        let path = aube_dir.join(dep_path_to_filename(dep_path, virtual_store_dir_max_length));
        let result = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
        match result {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_DELTA_INVALIDATE_FAILED,
                "delta: failed to invalidate {}: {e}",
                path.display()
            ),
        }
    }
    removed
}

/// Remove `node_modules/.aube/<encoded_dep_path>` entries that aren't
/// referenced by the current lockfile graph AND whose last-modified
/// time is older than `max_age`. The `.aube/` directory accumulates
/// orphaned entries as dependencies are upgraded or removed; this
/// pass enforces `modulesCacheMaxAge` (default 7 days) so stale
/// packages don't live forever.
///
/// Runs best-effort: I/O errors are logged and swallowed so a partial
/// sweep never fails an install that otherwise succeeded. Returns the
/// number of entries successfully removed so the caller can decide
/// whether to emit a tracing line.
pub(super) fn sweep_orphaned_aube_entries(
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    max_age: std::time::Duration,
) -> usize {
    let entries = match std::fs::read_dir(aube_dir) {
        Ok(e) => e,
        // No `.aube` directory = nothing to sweep (e.g. fresh CI
        // install). Not an error.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::debug!(
                "modulesCacheMaxAge: cannot read {}: {e}; skipping sweep",
                aube_dir.display()
            );
            return 0;
        }
    };

    let in_use: std::collections::HashSet<String> = graph
        .packages
        .keys()
        .map(|dep_path| dep_path_to_filename(dep_path, virtual_store_dir_max_length))
        .collect();

    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Dotfiles (`.patches`, future sidecars) are always preserved.
        if name_str.starts_with('.') {
            continue;
        }
        // `.aube/node_modules/` is the hidden hoist tree populated
        // by `link_hidden_hoist`, not a `dep_path_to_filename`
        // output, so it never appears in `in_use`. Removing it
        // would break Node's parent-walk resolution for packages
        // inside the virtual store. The hoist is fully managed by
        // the linker (it sweeps stale entries on every run when
        // `hoist=false`), so the modulesCacheMaxAge sweep has no
        // business touching it.
        if name_str == "node_modules" {
            continue;
        }
        if in_use.contains(name_str.as_ref()) {
            continue;
        }
        let metadata = match entry.path().symlink_metadata() {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(
                    "modulesCacheMaxAge: cannot stat {}: {e}",
                    entry.path().display()
                );
                continue;
            }
        };
        let modified = match metadata.modified() {
            Ok(t) => t,
            Err(_) => continue, // platform doesn't expose mtime; keep.
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if age < max_age {
            continue;
        }
        let path = entry.path();
        let file_type = metadata.file_type();
        let result = if file_type.is_symlink() {
            std::fs::remove_file(&path)
        } else {
            std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path))
        };
        match result {
            Ok(()) => removed += 1,
            Err(e) => tracing::debug!(
                "modulesCacheMaxAge: failed to remove {}: {e}",
                path.display()
            ),
        }
    }
    removed
}

/// Whether `aube_dir` physically lives inside this project's
/// `modules_dir`, where the project lock keeps other installs from
/// adding entries while the add runs. The lexical check alone misses a
/// `node_modules` or `.aube` that is a symlink or junction into a
/// directory another project also writes to, so every existing step
/// from `modules_dir` down to `aube_dir` must be a real directory. A
/// `..` is refused before anything is collapsed: `escape/../.aube`
/// reads as inside the project, but if `escape` is a symlink the
/// filesystem resolves it next to the symlink's target instead.
pub(super) fn deferred_rollback_stays_in_project(
    aube_dir: &std::path::Path,
    modules_dir: &std::path::Path,
) -> bool {
    let has_parent_dir = |path: &std::path::Path| {
        path.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    };
    if has_parent_dir(aube_dir) || has_parent_dir(modules_dir) {
        return false;
    }
    let aube_dir = aube_util::path::normalize_lexical(aube_dir);
    let modules_dir = aube_util::path::normalize_lexical(modules_dir);
    let Ok(rest) = aube_dir.strip_prefix(&modules_dir) else {
        return false;
    };
    let mut step = modules_dir.clone();
    let mut steps = vec![step.clone()];
    for component in rest.components() {
        step.push(component);
        steps.push(step.clone());
    }
    steps
        .iter()
        .all(|step| match std::fs::symlink_metadata(step) {
            Ok(meta) => !meta.file_type().is_symlink(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
}

/// Puts the virtual store's entry names back as they were when `aube
/// add`'s OSV verdict was deferred to linking, unless that verdict
/// cleared by the time the install ends.
///
/// The store is filled before the verdict lands, and a `node_modules`
/// link left dangling by an earlier install starts resolving as soon as
/// its entry exists. Dropping the guard after a refusal, or after any
/// error that came before the verdict, removes every entry the attempt
/// added so those links dangle again. Symlinks and junctions are
/// removed without following them, so a global virtual store entry
/// they point into is never touched.
pub(super) struct DeferredOsvRollback {
    aube_dir: std::path::PathBuf,
    before: std::collections::HashSet<std::ffi::OsString>,
    cleared: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DeferredOsvRollback {
    /// `None` when the entries can't be listed, so the caller waits for
    /// the verdict before linking instead of deferring it.
    pub(super) fn snapshot(
        aube_dir: &std::path::Path,
        cleared: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<Self> {
        let before = match std::fs::read_dir(aube_dir) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<_>>()
                .ok()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => {
                tracing::debug!(
                    "not deferring the OSV verdict: failed to list {}: {e}",
                    aube_dir.display()
                );
                return None;
            }
        };
        Some(Self {
            aube_dir: aube_dir.to_path_buf(),
            before,
            cleared,
        })
    }
}

impl Drop for DeferredOsvRollback {
    fn drop(&mut self) {
        if self.cleared.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.aube_dir) else {
            return;
        };
        for entry in entries.flatten() {
            if self.before.contains(&entry.file_name()) {
                continue;
            }
            let path = entry.path();
            let removed = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    std::fs::remove_dir_all(&path)
                }
                // A Windows junction reports as a symlink but only
                // `remove_dir` removes it, as in `fs_helpers::remove_existing`.
                Ok(meta) => std::fs::remove_file(&path).or_else(|e| {
                    if meta.file_type().is_symlink() {
                        std::fs::remove_dir(&path)
                    } else {
                        Err(e)
                    }
                }),
                Err(e) => Err(e),
            };
            if let Err(e) = removed
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_OSV_REFUSAL_CLEANUP_FAILED,
                    "failed to remove {} after the OSV check refused the install: {e}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeferredOsvRollback, deferred_rollback_stays_in_project};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Unix only: creating a directory symlink on Windows needs a
    // privilege CI runners don't always grant.
    #[cfg(unix)]
    #[test]
    fn a_refusal_removes_only_the_entries_added_since_the_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = tmp.path().join("node_modules");
        let aube_dir = modules.join(".aube");
        let shared = tmp.path().join("shared-entry");
        std::fs::create_dir_all(aube_dir.join("kept@1/node_modules/kept")).unwrap();
        std::fs::create_dir_all(shared.join("node_modules/linked")).unwrap();
        // An earlier install left this link dangling: its entry is gone.
        let dangling = modules.join("added");
        std::os::unix::fs::symlink(".aube/added@1/node_modules/added", &dangling).unwrap();
        assert!(!dangling.exists());

        let cleared = Arc::new(AtomicBool::new(false));
        let rollback = DeferredOsvRollback::snapshot(&aube_dir, cleared).unwrap();
        // Filling the store before the verdict makes the old link resolve.
        std::fs::create_dir_all(aube_dir.join("added@1/node_modules/added")).unwrap();
        std::os::unix::fs::symlink(&shared, aube_dir.join("linked@1")).unwrap();
        assert!(dangling.is_dir());
        drop(rollback);

        assert!(aube_dir.join("kept@1/node_modules/kept").is_dir());
        assert!(!aube_dir.join("added@1").exists());
        assert!(!dangling.exists());
        assert!(std::fs::symlink_metadata(&dangling).is_ok());
        assert!(std::fs::symlink_metadata(aube_dir.join("linked@1")).is_err());
        assert!(shared.join("node_modules/linked").is_dir());
    }

    #[test]
    fn a_cleared_verdict_keeps_every_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let aube_dir = tmp.path().join(".aube");
        let cleared = Arc::new(AtomicBool::new(false));
        let rollback = DeferredOsvRollback::snapshot(&aube_dir, cleared.clone()).unwrap();
        std::fs::create_dir_all(aube_dir.join("added@1")).unwrap();
        cleared.store(true, Ordering::Release);
        drop(rollback);
        assert!(aube_dir.join("added@1").is_dir());
    }

    #[test]
    fn a_store_outside_the_modules_dir_gets_no_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = tmp.path().join("node_modules");
        assert!(deferred_rollback_stays_in_project(
            &modules.join(".aube"),
            &modules
        ));
        assert!(!deferred_rollback_stays_in_project(
            &modules.join("../shared/.aube"),
            &modules
        ));
        assert!(!deferred_rollback_stays_in_project(
            &tmp.path().join("store/.aube"),
            &modules
        ));
    }

    // Unix only: creating a directory symlink on Windows needs a
    // privilege CI runners don't always grant.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_modules_dir_or_store_gets_no_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(shared.join(".aube")).unwrap();

        let linked_modules = tmp.path().join("a/node_modules");
        std::fs::create_dir_all(tmp.path().join("a")).unwrap();
        std::os::unix::fs::symlink(&shared, &linked_modules).unwrap();
        assert!(!deferred_rollback_stays_in_project(
            &linked_modules.join(".aube"),
            &linked_modules
        ));

        let modules = tmp.path().join("b/node_modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::os::unix::fs::symlink(shared.join(".aube"), modules.join(".aube")).unwrap();
        assert!(!deferred_rollback_stays_in_project(
            &modules.join(".aube"),
            &modules
        ));

        // `escape/../.aube` reads as `node_modules/.aube`, but the
        // filesystem follows `escape` first and lands in `shared`.
        let modules = tmp.path().join("c/node_modules");
        std::fs::create_dir_all(&modules).unwrap();
        let child = shared.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::os::unix::fs::symlink(&child, modules.join("escape")).unwrap();
        assert!(!deferred_rollback_stays_in_project(
            &modules.join("escape/../.aube"),
            &modules
        ));
    }
}
