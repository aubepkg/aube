//! Committed per-package file fingerprints (`filesFingerprint:` in
//! `aube-lock.yaml`).
//!
//! `integrity` covers the tarball, which is gone once it has been
//! extracted. The files fingerprint covers the extracted tree, so an
//! installed `node_modules` can be checked against the committed lockfile.
//! `aube-store` computes it.

/// What the lockfile records about a package's extracted files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageFiles {
    /// `blake3-<hex>` over the extracted file tree.
    pub fingerprint: String,
    /// Whether the package declares `preinstall` / `install` /
    /// `postinstall`, or builds implicitly through `binding.gyp`.
    pub has_install_script: bool,
    /// Sorted paths of the files with an executable bit that no `bin`
    /// declaration accounts for. Windows has no such bit on disk, so the
    /// check there reads it from here.
    pub executable_files: Vec<String>,
}
