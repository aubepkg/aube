//! Package trees: unpacked copies of registry packages, kept under
//! `<cacheDir>/package-trees/` so a per-project install on macOS can clone a
//! whole package directory in one call.
//!
//! Cloning a package file by file costs one `clonefile` per file plus one
//! `stat` to check it against the store. APFS clones a directory for far
//! less, but only when that directory already exists somewhere. The global
//! virtual store provides that when it is on; these trees provide it when it
//! is off, which is what projects using Next.js, Expo, or React Native get.
//!
//! A tree holds a package exactly as its tarball unpacks: it is saved before
//! patches, dependency links, and install scripts touch the project's copy.
//! It appears through a rename, so a tree that exists is complete. Installs
//! hold the store's shared lease while they read trees, and `aube store
//! prune` takes the exclusive one before deleting them.

use crate::materialize::materialize_tmp_name;
use crate::sweep::try_remove_entry;
use crate::{Error, LinkStats, LinkStrategy, Linker, mkdirp};
use aube_lockfile::LockedPackage;
use aube_store::PackageIndex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tracing::{debug, warn};

/// Where [`Linker::materialize_at`] gets a package's files.
#[derive(Clone, Copy)]
pub(crate) enum PackageFiles<'a> {
    /// Link each file out of the content store.
    Index(&'a PackageIndex),
    /// Clone this package tree.
    Tree(&'a Path),
}

impl PackageFiles<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Index(index) => index.len(),
            // Counting would mean walking the tree; only debug output reads it.
            Self::Tree(_) => 0,
        }
    }
}

impl<'a> From<&'a PackageIndex> for PackageFiles<'a> {
    fn from(index: &'a PackageIndex) -> Self {
        Self::Index(index)
    }
}

/// Whether package trees are on for a linker using `strategy`.
///
/// CI is left out: its caches are usually restored from an archive, where a
/// second copy of every package costs real space and time.
pub(crate) fn enabled_by_default(strategy: LinkStrategy) -> bool {
    cfg!(target_os = "macos")
        && matches!(strategy, LinkStrategy::Reflink | LinkStrategy::ReflinkAuto)
        && !aube_util::env::is_ci()
}

impl Linker {
    /// Turn package trees off when `aube_dir`, the project's virtual store,
    /// is on another volume than they are. No tree could be cloned there, and
    /// the fetch phase must not skip its check of the store because of one:
    /// only fetch can download what the store is missing.
    pub fn with_package_tree_destination(mut self, aube_dir: &Path) -> Self {
        // Neither directory has to exist yet.
        let existing = |path: &Path| {
            path.ancestors()
                .find(|dir| dir.exists())
                .map(Path::to_path_buf)
        };
        if self.package_trees
            && let Some(trees) = existing(&self.store.package_trees_dir())
            && let Some(destination) = existing(aube_dir)
            && aube_util::fs::cross_volume(&trees, &destination)
        {
            self.package_trees = false;
        }
        self
    }

    /// The package tree this linker would clone for `pkg`, when there is one.
    /// The caller can then skip loading the package's index.
    ///
    /// Takes the store's shared lease, so the tree can't be pruned while this
    /// install is running.
    pub fn existing_package_tree(&self, pkg: &LockedPackage) -> Option<PathBuf> {
        self.package_tree_path(pkg)
            .filter(|tree| !self.force && is_usable(tree))
    }

    fn package_tree_path(&self, pkg: &LockedPackage) -> Option<PathBuf> {
        if !self.package_trees || self.use_global_virtual_store || pkg.local_source.is_some() {
            return None;
        }
        let tree = self.store.package_tree_path(
            pkg.registry_name(),
            &pkg.version,
            pkg.integrity.as_deref()?,
        );
        self.store.prepare_for_write().ok()?;
        Some(tree)
    }

    /// Materialize a registry package into the project's own virtual store,
    /// from its package tree when possible and from the content store
    /// otherwise. The latter also saves a tree for the next install.
    ///
    /// Only the link phase calls this. Packages downloaded by this install
    /// were already placed by [`Linker::ensure_in_aube_dir`], so a cold
    /// install doesn't pay for saving trees.
    pub(crate) fn materialize_per_project(
        &self,
        aube_dir: &Path,
        dep_path: &str,
        pkg: &LockedPackage,
        index: Option<&PackageIndex>,
        stats: &mut LinkStats,
        nested_link_targets: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<(), Error> {
        let existing = self.existing_package_tree(pkg);
        // Present but not used: unreadable, or passed over by `--force`.
        let rejected = self
            .package_tree_path(pkg)
            .filter(|tree| existing.is_none() && tree.exists());
        if let Some(tree) = &existing {
            match self.materialize_replacing(
                aube_dir,
                dep_path,
                pkg,
                PackageFiles::Tree(tree),
                stats,
                nested_link_targets,
            ) {
                Ok(()) => return Ok(()),
                // If the project itself is at fault, linking from the store
                // fails the same way and reports it.
                Err(e) => {
                    debug!("package tree unusable, linking {dep_path} from the store: {e}");
                    try_remove_entry(&aube_dir.join(self.aube_dir_entry_name(dep_path)));
                }
            }
        }

        let owned_index;
        let index = match index {
            Some(index) => index,
            None => {
                let (name, version) = (pkg.registry_name(), pkg.version.as_str());
                let integrity = pkg.integrity.as_deref();
                // The fetch phase may have skipped its check of the store
                // because it saw a tree, so that check has to happen here.
                // The tree can be gone by now: a concurrent `--force`
                // install replaces them.
                let loaded = if self.package_tree_path(pkg).is_some() {
                    self.store.load_index_verified(name, version, integrity)
                } else {
                    self.store.load_index(name, version, integrity)
                };
                owned_index = loaded.ok_or_else(|| {
                    if let Some(tree) = &existing {
                        // Neither copy is usable. Without the tree, the next
                        // install downloads the package again.
                        self.retire(tree);
                    }
                    Error::MissingPackageIndex(dep_path.to_string())
                })?;
                &owned_index
            }
        };
        self.materialize_replacing(aube_dir, dep_path, pkg, index, stats, nested_link_targets)?;

        // Dropped even if no new tree takes its place, so that a package
        // repaired here doesn't come back damaged in the next install.
        if let Some(tree) = &rejected {
            self.retire(tree);
        }
        // A patched copy is not what the tarball holds.
        if existing.is_none()
            && pkg.lookup_patch(&self.patches).is_none()
            && let Some(tree) = self.package_tree_path(pkg)
        {
            let pkg_dir = aube_dir
                .join(self.aube_dir_entry_name(dep_path))
                .join("node_modules")
                .join(&pkg.name);
            if let Err(e) = save_tree(&pkg_dir, &tree) {
                debug!("could not save package tree for {dep_path}: {e}");
            }
        }
        Ok(())
    }

    /// Move a tree out of the way without deleting it: another install may be
    /// cloning it, and deleting files under that clone would leave it
    /// incomplete. `aube store prune` removes it later.
    fn retire(&self, tree: &Path) {
        let Some(shard) = tree.parent() else {
            return;
        };
        match std::fs::rename(tree, shard.join(materialize_tmp_name())) {
            Ok(()) => {}
            // Another install got to it first.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                if !self.warned_tree_not_replaced.swap(true, Ordering::Relaxed) {
                    warn!(
                        code = aube_codes::warnings::WARN_AUBE_PACKAGE_TREE_NOT_REPLACED,
                        "could not replace the cached package tree {}: {e}. Later installs may \
                         still use it; check the permissions of {}",
                        tree.display(),
                        self.store.package_trees_dir().display()
                    );
                }
            }
        }
    }
}

/// Whether an install can rely on `tree`. The manifest is opened rather than
/// checked for existence: the engines check reads it before linking, and must
/// not trip over a damaged tree. Not every package has one.
fn is_usable(tree: &Path) -> bool {
    match std::fs::File::open(tree.join("package.json")) {
        Ok(manifest) => manifest.metadata().is_ok_and(|m| m.is_file()),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound && std::fs::read_dir(tree).is_ok(),
    }
}

/// Save a just-materialized package directory as `tree`.
fn save_tree(pkg_dir: &Path, tree: &Path) -> Result<(), Error> {
    let Some(shard) = tree.parent() else {
        return Ok(());
    };
    mkdirp(shard)?;
    let tmp = shard.join(materialize_tmp_name());
    let saved = clone_dir(pkg_dir, &tmp).and_then(|()| std::fs::rename(&tmp, tree));
    if let Err(e) = saved {
        let _ = std::fs::remove_dir_all(&tmp);
        // Another install, or another peer variant of the same package in
        // this one, may have saved it first.
        if !tree.is_dir() {
            return Err(Error::Io(tree.to_path_buf(), e));
        }
    }
    Ok(())
}

/// Clone the directory `src` to `dst`, which must not exist yet.
#[cfg(target_os = "macos")]
pub(crate) fn clone_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both C strings are nul-terminated and outlive the call.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Other platforms never enable package trees; tests there copy instead, so
/// everything around the clone itself is still covered.
#[cfg(not(target_os = "macos"))]
pub(crate) fn clone_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let target = dst.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                clone_dir(&entry.path(), &target)?;
            } else {
                std::fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }
    #[cfg(not(test))]
    {
        let _ = (src, dst);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
