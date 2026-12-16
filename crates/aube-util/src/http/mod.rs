//! HTTP client helpers reused across aube crates.
//!
//! The npm registry path is dominated by cold TCP+TLS handshakes,
//! per-origin DNS lookups, and per-request priority noise. Each helper
//! here addresses one of those costs without owning a `reqwest::Client`
//! itself — call sites keep their builders and pass them in.
//!
//! Killswitch convention follows aube-util: every optimization that
//! defaults ON ships an `AUBE_DISABLE_*` env var. Each killswitch is
//! named in the doc comment of the function reading it so cargo doc
//! enumerates them.

pub mod prewarm;
pub mod priority;
pub mod race;
pub mod resolve;
pub mod ticket_cache;

/// The roots every rustls client trusts, loaded once per process.
///
/// reqwest's rustls backend otherwise builds a fresh platform verifier
/// per client, and on these targets that verifier is a webpki verifier
/// over `rustls_native_certs::load_native_certs()` — which reads the CA
/// bundle *and* every file in the CA directory (~230 files on Ubuntu)
/// each time. aube builds several clients per command (registry metadata,
/// registry tarballs, OSV, advisory probes), so `aube add` read the
/// system store eight times. Loading it here once and handing the same
/// roots to each builder keeps verification identical: same loader, same
/// `SSL_CERT_FILE` / `SSL_CERT_DIR` handling, and unparsable system certs
/// are skipped exactly as the platform verifier skips them.
///
/// When the system store yields no roots (minimal containers without
/// `ca-certificates`, or `SSL_CERT_FILE` naming a missing file), warns
/// once and falls back to Mozilla's bundled roots instead.
///
/// Only rustls on Unix (except Android and Apple) loads roots this way;
/// the Windows and Apple verifiers call the OS directly.
#[cfg(all(
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]
fn trusted_roots() -> &'static [reqwest::Certificate] {
    static ROOTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        let loaded = rustls_native_certs::load_native_certs();
        for error in &loaded.errors {
            tracing::debug!("error loading a system CA certificate: {error}");
        }
        let system = parsable_roots(loaded.certs);
        if !system.is_empty() {
            tracing::debug!("loaded {} CA root certificates from the system", system.len());
            return system;
        }
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_BUNDLED_ROOTS_FALLBACK,
            "no CA certificates could be loaded from the system, so aube is trusting its bundled Mozilla roots. Install ca-certificates, or check SSL_CERT_FILE and SSL_CERT_DIR"
        );
        parsable_roots(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned())
    })
}

/// Keep the certificates rustls accepts as trust anchors. reqwest fails a
/// client build on the first root it cannot parse, while the platform
/// verifier this replaces skipped such system certs, so filter them here.
#[cfg(all(
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]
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

/// Trust the system's root certificates, loaded once per process, or
/// Mozilla's bundled roots when the system store yields none.
///
/// Roots that do load from the OS are never supplemented, so a CA removed
/// from the OS store (or an enterprise trust policy) stays untrusted, and
/// `SSL_CERT_FILE` / `SSL_CERT_DIR` keep replacing the system store. When the
/// store is empty, aube warns once and uses the bundle instead of failing
/// every request. Roots added to the builder afterwards (`.npmrc` `ca` /
/// `cafile`, `NODE_EXTRA_CA_CERTS`) are trusted alongside these.
///
/// A no-op on Windows and Apple targets, and compiled to a no-op when the
/// `rustls` feature is not enabled — this crate leaves the TLS backend to the
/// final binary (the aube binary selects rustls via aube-registry's defaults).
pub fn with_webpki_root_fallback(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(all(
        feature = "rustls",
        unix,
        not(target_os = "android"),
        not(target_vendor = "apple")
    ))]
    {
        builder.tls_certs_only(trusted_roots().iter().cloned())
    }

    #[cfg(not(all(
        feature = "rustls",
        unix,
        not(target_os = "android"),
        not(target_vendor = "apple")
    )))]
    {
        builder
    }
}

#[cfg(all(
    test,
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]
mod tests {
    use super::parsable_roots;
    use rustls::pki_types::CertificateDer;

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
}
