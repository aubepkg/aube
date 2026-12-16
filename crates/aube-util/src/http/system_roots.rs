//! The roots every rustls client trusts, loaded once and reused until the
//! system trust store changes.
//!
//! reqwest's rustls backend otherwise builds a fresh platform verifier per
//! client, and on these targets that verifier is a webpki verifier over
//! `rustls_native_certs::load_native_certs()` — which reads the CA bundle
//! *and* every file in the CA directory (~230 files on Ubuntu) each time.
//! aube builds several clients per command (registry metadata, registry
//! tarballs, OSV, advisory probes), so `aube add` read the system store
//! eight times. Loading it here and handing the same roots to each builder
//! keeps verification identical: same loader, same `SSL_CERT_FILE` /
//! `SSL_CERT_DIR` handling, and unparsable system certs are skipped exactly
//! as the platform verifier skips them.
//!
//! Embedders (aube-node, aube-ffi) live longer than one command, so the
//! cached roots are keyed on a stat fingerprint of the store's locations: a
//! client built after a CA is added, removed or rotated sees the new store,
//! as it did when every client read the store itself.
//!
//! Only rustls on Unix (except Android and Apple) loads roots this way; the
//! Windows and Apple verifiers call the OS directly.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The system roots, or Mozilla's bundled roots when the system store
/// yields none (minimal containers without `ca-certificates`, or
/// `SSL_CERT_FILE` naming a missing file) — with a warning each time the
/// store is read and found empty.
///
/// Reloads only when [`store_fingerprint`] changes, so one command pays for
/// a single read however many clients it builds.
pub(super) fn trusted_roots() -> Arc<[reqwest::Certificate]> {
    static CACHE: RootsCache = Mutex::new(None);
    let (file, dirs) = store_locations();
    cached(&CACHE, store_fingerprint(file.as_deref(), &dirs), load)
}

type RootsCache = Mutex<Option<(Fingerprint, Arc<[reqwest::Certificate]>)>>;

fn load() -> Arc<[reqwest::Certificate]> {
    let loaded = rustls_native_certs::load_native_certs();
    for error in &loaded.errors {
        tracing::debug!("error loading a system CA certificate: {error}");
    }
    let system = parsable_roots(loaded.certs);
    if !system.is_empty() {
        tracing::debug!(
            "loaded {} CA root certificates from the system",
            system.len()
        );
        return system.into();
    }
    tracing::warn!(
        code = aube_codes::warnings::WARN_AUBE_BUNDLED_ROOTS_FALLBACK,
        "no CA certificates could be loaded from the system, so aube is trusting its bundled Mozilla roots. Install ca-certificates, or check SSL_CERT_FILE and SSL_CERT_DIR"
    );
    parsable_roots(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned()).into()
}

/// Return the cached value while `key` matches the one it was loaded under,
/// otherwise load and cache a new one. The lock is held while loading so
/// clients built concurrently share one read.
fn cached<K: PartialEq, V: Clone>(
    slot: &Mutex<Option<(K, V)>>,
    key: K,
    load: impl FnOnce() -> V,
) -> V {
    // A panic while loading leaves the previous entry (or none) in place,
    // so the slot is still consistent.
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((cached_key, value)) = slot.as_ref()
        && *cached_key == key
    {
        return value.clone();
    }
    let value = load();
    *slot = Some((key, value.clone()));
    value
}

/// The bundle file and directories `load_native_certs` reads: the
/// `SSL_CERT_FILE` / `SSL_CERT_DIR` overrides when either is set, else the
/// locations openssl-probe finds.
fn store_locations() -> (Option<PathBuf>, Vec<PathBuf>) {
    let file = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from);
    let dirs: Vec<PathBuf> = std::env::var_os("SSL_CERT_DIR")
        .map(|dirs| {
            std::env::split_paths(&dirs)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    if file.is_some() || !dirs.is_empty() {
        return (file, dirs);
    }
    let probed = openssl_probe::probe();
    (probed.cert_file, probed.cert_dir)
}

/// Each location with its identity and change times, `None` when missing.
type Fingerprint = Vec<(PathBuf, Option<[i64; 7]>)>;

/// Changes when the bundle file is rewritten or replaced, or a directory
/// gains, loses or renames an entry (how `update-ca-certificates` and
/// `openssl rehash` update the store). Editing a certificate inside a
/// directory in place, without touching the directory, goes unnoticed.
fn store_fingerprint(file: Option<&Path>, dirs: &[PathBuf]) -> Fingerprint {
    file.into_iter()
        .chain(dirs.iter().map(PathBuf::as_path))
        .map(|path| {
            let stamp = std::fs::metadata(path).ok().map(|m| {
                [
                    m.dev() as i64,
                    m.ino() as i64,
                    m.size() as i64,
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                ]
            });
            (path.to_path_buf(), stamp)
        })
        .collect()
}

/// Keep the certificates rustls accepts as trust anchors. reqwest fails a
/// client build on the first root it cannot parse, while the platform
/// verifier this replaces skipped such system certs, so filter them here.
fn parsable_roots(
    certs: impl IntoIterator<Item = rustls::pki_types::CertificateDer<'static>>,
) -> Vec<reqwest::Certificate> {
    let mut store = rustls::RootCertStore::empty();
    certs
        .into_iter()
        .filter(|cert| store.add(cert.clone()).is_ok())
        // With the rustls backend `from_der` only copies the bytes; it
        // cannot fail.
        .filter_map(|cert| reqwest::Certificate::from_der(cert.as_ref()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::CertificateDer;
    use std::cell::Cell;

    #[test]
    fn parsable_roots_skips_certificates_rustls_rejects() {
        let valid = webpki_root_certs::TLS_SERVER_ROOT_CERTS[0].clone();
        let garbage = CertificateDer::from(b"not a certificate".to_vec());
        let roots = parsable_roots([garbage, valid]);
        assert_eq!(roots.len(), 1);
        // A builder given only the surviving root must still build: one
        // unparsable system cert may not fail every client.
        let built = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_certs_only(roots)
            .build();
        assert!(built.is_ok());
    }

    #[test]
    fn cached_roots_reload_only_when_the_store_fingerprint_changes() {
        let slot = Mutex::new(None);
        let loads = Cell::new(0);
        let load = |value: &'static str| {
            let loads = &loads;
            move || {
                loads.set(loads.get() + 1);
                value
            }
        };
        assert_eq!(cached(&slot, 1, load("first")), "first");
        assert_eq!(cached(&slot, 1, load("unused")), "first");
        assert_eq!(loads.get(), 1);
        assert_eq!(cached(&slot, 2, load("rotated")), "rotated");
        assert_eq!(cached(&slot, 2, load("unused")), "rotated");
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn store_fingerprint_tracks_bundle_and_directory_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle.pem");
        let dir = tmp.path().join("certs");
        std::fs::write(&bundle, "one").unwrap();
        std::fs::create_dir(&dir).unwrap();
        let dirs = [dir.clone()];
        let fingerprint = || store_fingerprint(Some(&bundle), &dirs);

        let initial = fingerprint();
        assert_eq!(fingerprint(), initial, "an unchanged store keeps its roots");

        std::fs::write(&bundle, "rotated").unwrap();
        let rewritten = fingerprint();
        assert_ne!(rewritten, initial, "rewriting the bundle reloads");

        std::fs::write(dir.join("extra.pem"), "ca").unwrap();
        let added = fingerprint();
        assert_ne!(added, rewritten, "adding a CA to the directory reloads");

        std::fs::remove_file(dir.join("extra.pem")).unwrap();
        assert_ne!(fingerprint(), added, "removing a CA reloads");

        std::fs::remove_file(&bundle).unwrap();
        assert_eq!(fingerprint()[0], (bundle.clone(), None));
    }
}
