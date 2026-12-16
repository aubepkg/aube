#![cfg(all(
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]

//! Own test binary: the system roots are cached per process, and this test
//! must control the environment before the first client is built.

use std::io::Write;

#[test]
fn system_roots_are_read_once_per_process() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("roots.pem");
    let mut pem = std::fs::File::create(&bundle).unwrap();
    let der = &webpki_root_certs::TLS_SERVER_ROOT_CERTS[0];
    let encoded = base64_encode(der.as_ref());
    writeln!(pem, "-----BEGIN CERTIFICATE-----").unwrap();
    for line in encoded.as_bytes().chunks(64) {
        pem.write_all(line).unwrap();
        writeln!(pem).unwrap();
    }
    writeln!(pem, "-----END CERTIFICATE-----").unwrap();
    drop(pem);
    let empty_dir = dir.path().join("certs");
    std::fs::create_dir(&empty_dir).unwrap();
    // SAFETY: the only test in this binary, so no other thread touches the environment.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &bundle);
        std::env::set_var("SSL_CERT_DIR", &empty_dir);
    }
    let build = || {
        aube_util::http::with_webpki_root_fallback(reqwest::Client::builder())
            .use_rustls_tls()
            .build()
    };
    assert!(build().is_ok(), "the configured root should load");

    // Once loaded, later clients reuse the same roots instead of reading
    // the store again, so removing the bundle no longer affects them.
    std::fs::remove_file(&bundle).unwrap();
    assert!(
        reqwest::Client::builder().use_rustls_tls().build().is_err(),
        "a client that reads the store itself now finds no roots"
    );
    assert!(build().is_ok(), "the cached roots should be reused");
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
