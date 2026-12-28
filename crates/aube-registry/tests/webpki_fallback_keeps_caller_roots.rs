#![cfg(all(
    feature = "rustls",
    unix,
    not(target_os = "android"),
    not(target_vendor = "apple")
))]

//! Own test binary: aube-util caches the system roots per process, and this
//! test must point the system store at its own CA before the first load.

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

fn new_ca(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.distinguished_name.push(DnType::CommonName, name);
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

fn pem(der: &CertificateDer<'_>) -> String {
    use base64::Engine as _;
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// Serve HTTPS on loopback with a `localhost` leaf issued by `ca`.
async fn serve(ca: &CertifiedIssuer<'static, KeyPair>) -> String {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let leaf = params.signed_by(&key, ca).unwrap();
    let mut config = ServerConfig::builder_with_provider(std::sync::Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut request = [0u8; 1024];
                let _ = tls.read(&mut request).await;
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    format!("https://localhost:{port}/")
}

#[tokio::test]
async fn webpki_root_fallback_keeps_a_callers_own_roots_when_the_system_store_is_usable() {
    let system_ca = new_ca("aube test system ca");
    let private_ca = new_ca("aube test private ca");
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("system.pem");
    std::fs::write(&bundle, pem(system_ca.der())).unwrap();
    let empty_dir = dir.path().join("certs");
    std::fs::create_dir(&empty_dir).unwrap();
    // SAFETY: the only test in this binary, and no client exists yet.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &bundle);
        std::env::set_var("SSL_CERT_DIR", &empty_dir);
    }
    let url = serve(&system_ca).await;

    // The shared builder trusts the (usable) system store.
    let system_client = aube_util::http::client_builder()
        .use_rustls_tls()
        .build()
        .unwrap();
    system_client
        .get(&url)
        .send()
        .await
        .expect("client_builder trusts the system store");

    // A caller that limited its builder to a private CA keeps that limit:
    // the helper must not add the system roots to it.
    let private_root = reqwest::Certificate::from_der(private_ca.der()).unwrap();
    let restricted = aube_util::http::with_webpki_root_fallback(
        reqwest::Client::builder().tls_certs_only([private_root]),
    )
    .use_rustls_tls()
    .build()
    .unwrap();
    assert!(
        restricted.get(&url).send().await.is_err(),
        "with_webpki_root_fallback widened a caller's private-CA-only policy"
    );
}
