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

#[cfg(all(
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]
mod system_roots;

/// A `reqwest::ClientBuilder` that trusts the system's root certificates,
/// read once and reused until the trust store changes, or Mozilla's bundled
/// roots when the store yields none.
///
/// reqwest's rustls backend otherwise reads and parses the whole system
/// store for every client it builds; aube builds several per command.
/// Verification is unchanged: roots that load from the OS are never
/// supplemented, so a CA removed from the OS store (or an enterprise trust
/// policy) stays untrusted, and `SSL_CERT_FILE` / `SSL_CERT_DIR` keep
/// replacing the system store. When the store is empty, aube warns and uses
/// the bundle instead of failing every request — unless this process
/// already loaded a usable store, in which case it trusts no system roots
/// until the store is repaired. Roots added to the builder afterwards
/// (`.npmrc` `ca` / `cafile`, `NODE_EXTRA_CA_CERTS`) are trusted alongside
/// these.
///
/// Plain `reqwest::Client::builder()` on Windows and Apple targets, and
/// when the `rustls` feature is not enabled — this crate leaves the TLS
/// backend to the final binary (the aube binary selects rustls via
/// aube-registry's defaults).
pub fn client_builder() -> reqwest::ClientBuilder {
    #[cfg(all(
        feature = "rustls",
        unix,
        not(target_os = "android"),
        not(target_vendor = "apple")
    ))]
    {
        reqwest::Client::builder()
            .tls_certs_only(system_roots::trusted_roots().certs.iter().cloned())
    }

    #[cfg(not(all(
        feature = "rustls",
        unix,
        not(target_os = "android"),
        not(target_vendor = "apple")
    )))]
    {
        reqwest::Client::builder()
    }
}

/// Trust Mozilla's bundled root certificates only when the system store
/// yields no roots at all; otherwise return `builder` unchanged, keeping
/// whatever trust the caller configured on it.
///
/// Roots that do load from the OS are never supplemented, so a CA removed
/// from the OS store (or an enterprise trust policy) stays untrusted, and
/// `SSL_CERT_FILE` / `SSL_CERT_DIR` keep replacing the system store. When the
/// store is empty, aube warns and uses the bundle instead of failing
/// every request. Prefer [`client_builder`] for a new builder: it also
/// saves reqwest from reading the store again for every client.
///
/// A no-op on Windows and Apple targets, and compiled to a no-op when the
/// `rustls` feature is not enabled.
pub fn with_webpki_root_fallback(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(all(
        feature = "rustls",
        unix,
        not(target_os = "android"),
        not(target_vendor = "apple")
    ))]
    {
        let roots = system_roots::trusted_roots();
        if roots.from_system {
            builder
        } else {
            builder.tls_certs_merge(roots.certs.iter().cloned())
        }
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
