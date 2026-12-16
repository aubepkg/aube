//! Committed per-package file fingerprints (`filesFingerprint:` in
//! `aube-lock.yaml`).
//!
//! `integrity` covers the tarball, which is gone once it has been
//! extracted. The files fingerprint covers the extracted tree, so an
//! installed `node_modules` can be checked against the committed lockfile.
//! `aube-store` computes it. Values read from an `aube-lock.yaml` are
//! remembered here by `integrity`, so a tarball fetched later in the
//! process can be rejected when its files disagree.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// What the lockfile records about a package's extracted files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageFiles {
    /// `blake3-<hex>` over the extracted file tree.
    pub fingerprint: String,
    /// Whether the package declares `preinstall` / `install` /
    /// `postinstall`, or builds implicitly through `binding.gyp`.
    pub has_install_script: bool,
}

static EXPECTED: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn expectations() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    EXPECTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Note a fingerprint committed in a lockfile.
pub fn expect(integrity: &str, fingerprint: &str) {
    expectations().insert(integrity.to_string(), fingerprint.to_string());
}

/// The fingerprint committed for `integrity`, if a lockfile named one.
pub fn expected(integrity: &str) -> Option<String> {
    expectations().get(integrity).cloned()
}
