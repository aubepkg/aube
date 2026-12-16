//! End-to-end tests for [`RegistryClient::send_with_retry`] via the
//! real fetch entry points. Uses `wiremock` as a local HTTP fixture
//! so we can exercise 5xx / 429 / slow responses without touching
//! the network.
//!
//! Each test spins up a fresh `MockServer` and a `RegistryClient`
//! pointing at it, then asserts request counts + returned values.
//! Timeouts use sub-second values so the suite stays fast.
use super::*;
use crate::config::FetchPolicy;
use crate::{Error, Packument};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client_with(server: &MockServer, policy: FetchPolicy) -> RegistryClient {
    let config = NpmConfig {
        registry: format!("{}/", server.uri()),
        ..Default::default()
    };
    RegistryClient::from_config_with_policy(config, policy)
}

fn client_with_public_npmjs_host(server: &MockServer) -> RegistryClient {
    let config = NpmConfig {
        registry: format!("http://registry.npmjs.org:{}/", server.address().port()),
        ..Default::default()
    };
    let mut client = RegistryClient::from_config(config);
    client.http = reqwest::Client::builder()
        .resolve("registry.npmjs.org", *server.address())
        .build()
        .unwrap();
    client
}

fn make_packument_json() -> serde_json::Value {
    serde_json::json!({
        "name": "demo",
        "versions": {},
        "dist-tags": {},
    })
}

#[tokio::test]
async fn retries_on_503_then_succeeds() {
    let server = MockServer::start().await;
    // Two 503s, then a 200. `retries = 2` allows 3 total attempts,
    // so the third one gets through.
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_packument_json()))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let packument = client
        .fetch_packument("demo")
        .await
        .expect("retry recovery");
    assert_eq!(packument.name, "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3, "expected 3 attempts (2 retries)");
}

#[tokio::test]
async fn dist_tag_writes_send_web_auth_for_public_npmjs() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-auth-type", "web"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-auth-type", "web"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = client_with_public_npmjs_host(&server);
    client
        .put_dist_tag("demo", "beta", "1.2.3", None)
        .await
        .expect("put dist-tag should succeed");
    client
        .delete_dist_tag("demo", "beta", None)
        .await
        .expect("delete dist-tag should succeed");
}

#[tokio::test]
async fn dist_tag_writes_send_web_auth_and_otp_for_public_npmjs() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-auth-type", "web"))
        .and(header("npm-otp", "123456"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-auth-type", "web"))
        .and(header("npm-otp", "654321"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = client_with_public_npmjs_host(&server);
    client
        .put_dist_tag("demo", "beta", "1.2.3", Some("123456"))
        .await
        .expect("put dist-tag should succeed");
    client
        .delete_dist_tag("demo", "beta", Some("654321"))
        .await
        .expect("delete dist-tag should succeed");
}

#[tokio::test]
async fn dist_tag_writes_send_otp_header_without_web_auth_for_custom_registry() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-otp", "123456"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .and(header("npm-otp", "654321"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = client_with(&server, FetchPolicy::default());
    client
        .put_dist_tag("demo", "beta", "1.2.3", Some("123456"))
        .await
        .expect("put dist-tag should succeed");
    client
        .delete_dist_tag("demo", "beta", Some("654321"))
        .await
        .expect("delete dist-tag should succeed");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(
            !request.headers.contains_key("npm-auth-type"),
            "custom registries should not receive npm-auth-type"
        );
    }
}

#[tokio::test]
async fn dist_tag_writes_omit_otp_header_when_absent() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/-/package/demo/dist-tags/beta"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = client_with(&server, FetchPolicy::default());
    client
        .put_dist_tag("demo", "beta", "1.2.3", None)
        .await
        .expect("put dist-tag should succeed");
    client
        .delete_dist_tag("demo", "beta", None)
        .await
        .expect("delete dist-tag should succeed");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(
            !request.headers.contains_key("npm-otp"),
            "npm-otp should be omitted when no OTP is provided"
        );
    }
}

#[tokio::test]
async fn retry_exhaustion_surfaces_final_5xx() {
    let server = MockServer::start().await;
    // retries=1 ⇒ 2 total attempts, both 503.
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 1,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let err = client
        .fetch_packument("demo")
        .await
        .expect_err("exhausted retries should error");
    // reqwest surfaces non-2xx as `reqwest::Error` via
    // `error_for_status`, wrapped in our `Error::Http`.
    match err {
        Error::Http(inner) => assert_eq!(inner.status().map(|s| s.as_u16()), Some(503)),
        other => panic!("unexpected error: {other}"),
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "retries=1 means 2 total attempts");
}

#[tokio::test]
async fn non_retriable_4xx_does_not_retry() {
    let server = MockServer::start().await;
    // 404 is a terminal signal the caller needs, not a transient
    // failure. The retry helper must short-circuit after one try.
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 3,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let err = client
        .fetch_packument("missing")
        .await
        .expect_err("404 should surface");
    assert!(matches!(err, Error::NotFound(_)));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "404 must not trigger retries");
}

#[tokio::test]
async fn fetch_packument_rejects_declared_body_over_cap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 200 OK\r\n\
                  Content-Length: 1048576\r\n\
                  Content-Type: application/json\r\n\r\n\
                  {\"name\":\"demo\",\"versions\":{},\"dist-tags\":{}}",
            )
            .await;
    });

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        packument_max_bytes: 10,
        ..FetchPolicy::default()
    };
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    let client = RegistryClient::from_config_with_policy(config, policy);
    let err = client
        .fetch_packument("demo")
        .await
        .expect_err("declared oversized packument should be rejected");

    match err {
        Error::Io(inner) => assert!(
            inner
                .to_string()
                .contains("Content-Length 1048576 exceeds cap 10"),
            "unexpected error: {inner}"
        ),
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn retry_after_header_on_429_overrides_computed_backoff() {
    // Server asks for a 0-second wait explicitly; our default
    // backoff would be >= mintimeout (1ms here, but production
    // defaults are 10s). If the Retry-After header is honored,
    // the test completes essentially instantly; if it's ignored,
    // the test still passes with tight policy but via a different
    // code path. We assert the helper parses the header correctly
    // by also checking a distinct header value routes through.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_packument_json()))
        .mount(&server)
        .await;

    // Set the computed backoff extremely high so a test that
    // *ignored* Retry-After would timeout. We then put a short
    // tokio timeout around the call: if Retry-After is honored
    // (0s), the call completes well within 2s; otherwise it hits
    // the 60s default backoff and the timeout fires.
    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 60_000,
        retry_max_timeout_ms: 60_000,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let packument = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.fetch_packument("demo"),
    )
    .await
    .expect("Retry-After should be honored, overriding the 60s default backoff")
    .expect("request should succeed");
    assert_eq!(packument.name, "demo");
}

#[tokio::test]
async fn retries_on_429_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_packument_json()))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let packument = client.fetch_packument("demo").await.expect("429 retry");
    assert_eq!(packument.name, "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn tarball_fetch_requests_identity_encoding() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .and(header("accept-encoding", "identity"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tgz bytes".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 0,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let url = format!("{}/pkg.tgz", server.uri());
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("tarball fetch should succeed");
    assert_eq!(&bytes[..], b"tgz bytes");
}

#[tokio::test]
async fn start_tarball_stream_retries_on_503_then_succeeds() {
    // Streaming tarball fetch used to skip retry entirely — a single
    // 503/connect-time hiccup from the registry would propagate
    // straight back to the caller. The initial-request retry covers
    // 5xx + transport errors before any chunks have streamed, while
    // still leaving mid-stream errors to the caller (which falls
    // back to the buffered fetch_tarball_bytes_streaming_sha512 path).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tgz bytes".to_vec()))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let url = format!("{}/pkg.tgz", server.uri());
    let resp = client
        .start_tarball_stream(&url)
        .await
        .expect("retry recovery");
    assert_eq!(resp.status(), 200);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3, "expected 3 attempts (2 retries)");
}

#[tokio::test]
async fn fetch_timeout_triggers_transport_error() {
    let server = MockServer::start().await;
    // Server delays 500ms; client timeout is 50ms. Every attempt
    // must time out before the body arrives. With retries=0 we get
    // exactly one attempt and a transport error.
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(make_packument_json())
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 50,
        retries: 0,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let err = client
        .fetch_packument("demo")
        .await
        .expect_err("timeout should surface");
    match err {
        Error::Http(inner) => assert!(
            inner.is_timeout() || inner.is_request(),
            "expected timeout-shaped reqwest error, got {inner:?}",
        ),
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn tarball_headers_timeout_retries_at_most_once_even_with_high_retry_budget() {
    // Headers-stage timeout: server delays the entire response past
    // client `fetchTimeout`, so the `Err` arm of `send().await` fires.
    // With `retries=5` the unbounded policy would attempt 6 times;
    // the timeout cap collapses that to 2 (1 initial + 1 retry). The
    // body-read path is covered separately by
    // `tarball_body_read_timeout_retries_at_most_once`.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(b"unused".to_vec())
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 50,
        retries: 5,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let url = format!("{}/pkg.tgz", server.uri());
    let err = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect_err("timeout should surface");
    match err {
        Error::Http(inner) => assert!(
            inner.is_timeout() || inner.is_request(),
            "expected timeout-shaped reqwest error, got {inner:?}",
        ),
        other => panic!("unexpected error: {other}"),
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "timeouts must cap retries at 1 regardless of fetchRetries",
    );
}

#[tokio::test]
async fn timeout_cap_counts_only_timeouts_not_other_retries() {
    // Mixed-error reproducer: a non-timeout failure (503) consumes
    // a global retry slot, then a timeout still gets its allowed
    // retry. If the cap were keyed off the global `attempt`
    // counter, the second timeout would surface immediately and
    // the user would get *zero* timeout retries instead of one.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/pkg.tgz"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(b"unused".to_vec())
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 50,
        retries: 5,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let url = format!("{}/pkg.tgz", server.uri());
    let _ = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect_err("all attempts fail");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        3,
        "expected 1 503 + 1 initial timeout + 1 capped timeout retry; \
             timeout cap must not consume non-timeout retry slots",
    );
}

#[tokio::test]
async fn tarball_body_read_timeout_retries_at_most_once() {
    // Body-read timeout: a different code path from headers-stage
    // timeouts. Server sends the 200 status line + headers
    // immediately, then stalls the body. reqwest's `fetchTimeout`
    // (idle read timeout for tarballs) fires inside `resp.chunk().await` during `read_body_capped`,
    // surfacing as `Error::Http(reqwest_timeout)` from the Ok-arm of
    // the retry loop — guarded by `timeout_retry_exhausted`. This
    // is the actual reproducer shape: `@cloudflare/workerd-*`
    // tarballs trickling under a degraded CDN edge.
    //
    // wiremock's `set_delay` delays the *whole* response (including
    // headers), so it can't reproduce this. We need a raw TCP
    // listener that splits header-write and body-stall.
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let count_handle = count.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            count_handle.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                // Drain the request — reqwest waits for headers before
                // returning from `send()`, so we must answer them.
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 1048576\r\n\
                              Content-Type: application/octet-stream\r\n\r\n",
                    )
                    .await;
                let _ = sock.flush().await;
                // Hold the connection without writing the body so the
                // client times out mid-`chunk()`. Bounded so the test
                // never wedges if the runtime forgets to drop us.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            });
        }
    });

    let policy = FetchPolicy {
        timeout_ms: 100,
        retries: 5,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    let client = RegistryClient::from_config_with_policy(config, policy);
    let url = format!("http://{addr}/pkg.tgz");
    let err = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect_err("body-read timeout should surface");
    assert!(
        matches!(&err, Error::Http(e) if e.is_timeout() || e.is_request()),
        "expected timeout-shaped error, got {err:?}",
    );
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "body-read timeouts must cap retries at 1 regardless of fetchRetries",
    );
}

/// Serve a 10-byte tarball one byte every 30ms, so the whole transfer takes
/// longer than a 200ms `fetchTimeout` while no single gap does.
async fn spawn_trickle_server() -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 10\r\n\
                              Content-Type: application/octet-stream\r\n\r\n",
                    )
                    .await;
                for _ in 0..10 {
                    let _ = sock.write_all(b"x").await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }
            });
        }
    });
    addr
}

async fn assert_steady_tarball_download_succeeds(config: NpmConfig, addr: std::net::SocketAddr) {
    let policy = FetchPolicy {
        timeout_ms: 200,
        retries: 0,
        ..FetchPolicy::default()
    };
    let client = RegistryClient::from_config_with_policy(config, policy);
    let url = format!("http://{addr}/pkg.tgz");
    let started = std::time::Instant::now();
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("steady download must not hit fetchTimeout");
    assert_eq!(bytes.len(), 10);
    assert!(
        started.elapsed() > std::time::Duration::from_millis(200),
        "test must take longer than fetchTimeout to prove the point",
    );
}

#[tokio::test]
async fn tarball_download_slower_than_fetch_timeout_succeeds_while_data_flows() {
    // `fetchTimeout` bounds inactivity for tarballs, not the whole
    // transfer: a body that takes several times longer than the
    // timeout in total still completes as long as every gap between
    // chunks stays under it. Models a 100MB+ package on a slow link.
    let addr = spawn_trickle_server().await;
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    assert_steady_tarball_download_succeeds(config, addr).await;
}

#[tokio::test]
async fn tarball_download_from_registry_with_tls_material_gets_idle_timeout() {
    // Registries with their own CA / client cert get dedicated clients;
    // their tarball downloads must use the idle timeout too.
    let addr = spawn_trickle_server().await;
    let registry = format!("http://{addr}/");
    let mut config = NpmConfig {
        registry: registry.clone(),
        ..Default::default()
    };
    config.auth_by_uri.insert(
        crate::config::registry_uri_key_pub(&registry),
        crate::config::AuthConfig {
            tls: crate::config::TlsConfig {
                ca: vec!["not a certificate".to_string()],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert_steady_tarball_download_succeeds(config, addr).await;
}

#[tokio::test]
async fn warn_timeout_is_pure_observability_and_does_not_fail_request() {
    // Server returns a normal 200 after a 50ms delay. With
    // `warn_timeout_ms = 1`, the helper records the slow fetch
    // into the slow-metadata accumulator but the request must
    // still succeed — the setting is advisory, not a hard cutoff
    // (that's `timeout_ms`). This pins the invariant so a future
    // refactor doesn't turn the threshold into an error by
    // accident.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(make_packument_json())
                .set_delay(std::time::Duration::from_millis(50)),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 0,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        warn_timeout_ms: 1,
        min_speed_kibps: 0,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let packument = client
        .fetch_packument("demo")
        .await
        .expect("warn-threshold is advisory — request must still succeed");
    assert_eq!(packument.name, "demo");
}

#[tokio::test]
async fn retries_on_packument_body_decode_error_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{not valid json", "application/json"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_packument_json()))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let packument = client
        .fetch_packument("demo")
        .await
        .expect("decode error should be retried");
    assert_eq!(packument.name, "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "expected retry after decode error");
}

#[tokio::test]
async fn concurrent_corgi_fetches_for_same_name_coalesce_to_one_request() {
    // Two concurrent `fetch_packument_cached` calls for "demo"
    // must hit the registry exactly once: the second caller
    // waits on the per-name single-flight mutex and re-reads
    // the warmed disk cache on wake-up. The mock injects a
    // 100ms delay so both callers land inside the singleflight
    // window deterministically.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(make_packument_json()),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        ..FetchPolicy::default()
    };
    let client = std::sync::Arc::new(client_with(&server, policy));
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();

    let c1 = std::sync::Arc::clone(&client);
    let c2 = std::sync::Arc::clone(&client);
    let d1 = dir.clone();
    let d2 = dir.clone();
    let h1 = tokio::spawn(async move { c1.fetch_packument_cached("demo", &d1).await });
    let h2 = tokio::spawn(async move { c2.fetch_packument_cached("demo", &d2).await });
    let (r1, r2) = tokio::join!(h1, h2);
    let p1 = r1.unwrap().expect("first fetch ok");
    let p2 = r2.unwrap().expect("second fetch ok");
    assert_eq!(p1.name, "demo");
    assert_eq!(p2.name, "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected single-flight to coalesce concurrent fetches into one network call"
    );
}

#[tokio::test]
async fn concurrent_exact_refreshes_reuse_only_an_inventory_with_the_required_version() {
    for includes_second in [true, false] {
        let server = MockServer::start().await;
        let mut body = serde_json::json!({"name":"demo","versions":{
            "1.0.0":{"name":"demo","version":"1.0.0"},
            "2.0.0":{"name":"demo","version":"2.0.0"}
        }});
        if includes_second {
            body["versions"]["3.0.0"] = serde_json::json!({"name":"demo","version":"3.0.0"});
        }
        Mock::given(method("GET"))
            .and(path("/demo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(100))
                    .set_body_json(body),
            )
            .mount(&server)
            .await;
        let client = client_with(&server, FetchPolicy::default());
        let cache = tempfile::tempdir().unwrap();
        let old = serde_json::from_value(serde_json::json!({"name":"demo","versions":{
            "1.0.0":{"name":"demo","version":"1.0.0"}
        }}))
        .unwrap();
        client.seed_full_packument_cache("demo", cache.path(), &old, None, None, true);
        let (first, second) = tokio::join!(
            client.refresh_resolution_packument("demo", cache.path(), Some("2.0.0")),
            client.refresh_resolution_packument("demo", cache.path(), Some("3.0.0")),
        );
        assert!(first.unwrap().versions.contains_key("2.0.0"));
        assert_eq!(
            second.unwrap().versions.contains_key("3.0.0"),
            includes_second
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if includes_second { 1 } else { 2 }
        );
    }
}

#[tokio::test]
async fn concurrent_full_fetches_for_same_name_coalesce_to_one_request() {
    // Mirror of the corgi test for the full-packument path:
    // `fetch_packument_full_cached` must also dedup concurrent
    // calls. The resolver hits this variant whenever
    // `trustPolicy=no-downgrade` or `minimumReleaseAge` requires
    // the `time` field — which is the default for npmjs.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(serde_json::json!({
                    "name": "demo",
                    "versions": {},
                    "dist-tags": {},
                    "time": {},
                })),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        ..FetchPolicy::default()
    };
    let client = std::sync::Arc::new(client_with(&server, policy));
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();

    let c1 = std::sync::Arc::clone(&client);
    let c2 = std::sync::Arc::clone(&client);
    let d1 = dir.clone();
    let d2 = dir.clone();
    let h1 = tokio::spawn(async move { c1.fetch_packument_full_cached("demo", &d1).await });
    let h2 = tokio::spawn(async move { c2.fetch_packument_full_cached("demo", &d2).await });
    let (r1, r2) = tokio::join!(h1, h2);
    let v1 = r1.unwrap().expect("first fetch ok");
    let v2 = r2.unwrap().expect("second fetch ok");
    assert_eq!(v1["name"], "demo");
    assert_eq!(v2["name"], "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected single-flight to coalesce concurrent full-packument fetches"
    );
}

#[tokio::test]
async fn concurrent_typed_revalidations_for_same_name_coalesce_to_one_request() {
    // Companion to the corgi/full tests for the typed
    // revalidation path. Seeds a stale full-cache entry so
    // `cached_packument_lookup` hands back `Some(Full(...))`,
    // which routes both concurrent callers through
    // `revalidate_full_packument_typed`. The winner does the
    // conditional GET and writes a fresh cache; the loser
    // re-reads the now-warm cache via the typed deserializer
    // and skips the network entirely.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(serde_json::json!({
                    "name": "demo",
                    "versions": {},
                    "dist-tags": {},
                    "time": {},
                })),
        )
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        ..FetchPolicy::default()
    };
    let client = std::sync::Arc::new(client_with(&server, policy));
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_path_buf();

    let seed = Packument {
        name: "demo".to_owned(),
        modified: None,
        versions: BTreeMap::new(),
        dist_tags: BTreeMap::new(),
        time: BTreeMap::new(),
    };
    client.seed_full_packument_cache("demo", &dir, &seed, None, None, false);

    let lookup1 = client.cached_packument_lookup("demo", &dir);
    let lookup2 = client.cached_packument_lookup("demo", &dir);
    assert!(lookup1.stale, "seed should be reported as stale");
    assert!(lookup2.stale, "seed should be reported as stale");

    let c1 = std::sync::Arc::clone(&client);
    let c2 = std::sync::Arc::clone(&client);
    let d1 = dir.clone();
    let d2 = dir.clone();
    let h1 = tokio::spawn(async move {
        c1.fetch_packument_with_time_cached_after_lookup("demo", &d1, lookup1)
            .await
    });
    let h2 = tokio::spawn(async move {
        c2.fetch_packument_with_time_cached_after_lookup("demo", &d2, lookup2)
            .await
    });
    let (r1, r2) = tokio::join!(h1, h2);
    let p1 = r1.unwrap().expect("first revalidate ok");
    let p2 = r2.unwrap().expect("second revalidate ok");
    assert_eq!(p1.name, "demo");
    assert_eq!(p2.name, "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected single-flight to coalesce concurrent typed revalidations into one network call"
    );
}

#[tokio::test]
async fn full_packument_cached_retries_on_body_decode_error_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{not valid json", "application/json"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "demo",
            "versions": {},
            "dist-tags": {},
            "time": {},
        })))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 2,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let temp = tempfile::tempdir().unwrap();
    let packument = client
        .fetch_packument_full_cached("demo", temp.path())
        .await
        .expect("decode error should be retried on full packument path");
    assert_eq!(packument["name"], "demo");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "expected retry after decode error");
}

#[tokio::test]
async fn body_decode_retry_does_not_multiply_total_attempt_count() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{not valid json", "application/json"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let policy = FetchPolicy {
        timeout_ms: 5_000,
        retries: 1,
        retry_factor: 1,
        retry_min_timeout_ms: 1,
        retry_max_timeout_ms: 1,
        ..FetchPolicy::default()
    };
    let client = client_with(&server, policy);
    let err = client
        .fetch_packument("demo")
        .await
        .expect_err("retry budget should be exhausted after two total attempts");
    match err {
        Error::Http(inner) => assert_eq!(inner.status().map(|s| s.as_u16()), Some(503)),
        other => panic!("unexpected error: {other}"),
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "expected total attempts to stay capped");
}

#[tokio::test]
async fn scoped_packument_request_is_url_encoded() {
    // Artifactory's npm remote rejects the literal `@scope/pkg`
    // path form with 406 and only accepts `@scope%2Fpkg`. The
    // corgi Accept header must include `application/json` and
    // `*/*` fallbacks for the same reason. wiremock normalizes
    // `%2F` to `/` in its path matcher, so match on any GET and
    // assert the raw request line instead.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "@scope/pkg",
            "versions": {},
            "dist-tags": {},
        })))
        .mount(&server)
        .await;

    let client = client_with(&server, FetchPolicy::default());
    let packument = client
        .fetch_packument("@scope/pkg")
        .await
        .expect("scoped packument fetch must succeed");
    assert_eq!(packument.name, "@scope/pkg");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let raw = requests[0].url.as_str();
    assert!(
        raw.contains("/@scope%2Fpkg"),
        "expected %2F-encoded scope separator, got {raw}"
    );
    let accept = requests[0]
        .headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(
        accept, "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*",
        "corgi Accept header must include JSON and */* fallbacks",
    );
}

#[test]
fn selective_cache_obeys_expiry_origin_and_invalidation() {
    let cache = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.example");
    let full: Packument = serde_json::from_value(
        serde_json::json!({"name":"demo","versions":{"1.0.0":{"name":"demo","version":"1.0.0"}}}),
    )
    .unwrap();
    client.seed_full_packument_cache("demo", cache.path(), &full, None, None, true);
    assert!(
        client
            .cached_resolution_packument("demo", cache.path())
            .packument
            .is_some()
    );
    assert!(
        RegistryClient::new("https://other.example")
            .cached_resolution_packument("demo", cache.path())
            .packument
            .is_none()
    );
    client.invalidate_full_packument_cache("demo", cache.path());
    assert!(
        client
            .cached_resolution_packument("demo", cache.path())
            .packument
            .is_none()
    );
    client.seed_full_packument_cache("demo", cache.path(), &full, None, None, false);
    assert!(
        client
            .cached_resolution_packument("demo", cache.path())
            .packument
            .is_none()
    );
    // A legacy primer seed is a miss even in the offline modes, with nothing
    // retained for revalidation.
    client.invalidate_full_packument_cache("demo", cache.path());
    client.write_legacy_primer_seed("demo", cache.path(), &full, None, true);
    for mode in [
        crate::NetworkMode::Offline,
        crate::NetworkMode::PreferOffline,
    ] {
        let lookup = RegistryClient::new("https://registry.example")
            .with_network_mode(mode)
            .cached_resolution_packument("demo", cache.path());
        assert!(lookup.packument.is_none(), "{mode:?}");
        assert_eq!(
            lookup.revalidation.contains_version("1.0.0"),
            None,
            "{mode:?}"
        );
    }
    // Any other expired entry answers offline.
    let path = super::cache::packument_full_cache_path(
        cache.path(),
        "demo",
        client.config.registry_for("demo"),
    )
    .unwrap();
    super::cache::write_cached_full_packument(&path, None, None, 1, None, &full).unwrap();
    for mode in [
        crate::NetworkMode::Offline,
        crate::NetworkMode::PreferOffline,
    ] {
        assert!(
            RegistryClient::new("https://registry.example")
                .with_network_mode(mode)
                .cached_resolution_packument("demo", cache.path())
                .packument
                .is_some(),
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn selective_read_keeps_raw_view_fields_and_owns_its_snapshot() {
    let cache = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.example");
    let raw = serde_json::json!({"name":"demo", "description":"keep this", "versions":{
        "1.0.0":{"name":"demo","version":"1.0.0","dependencies":{"child":"^2"},"custom":{"future":"field"}}
    }});
    let path = super::cache::packument_full_cache_path(
        cache.path(),
        "demo",
        client.config.registry_for("demo"),
    )
    .unwrap();
    super::cache::write_cached_full_packument(
        &path,
        Some("tag"),
        None,
        super::cache::now_secs(),
        Some(1800),
        &raw,
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    let projected = client
        .cached_resolution_packument("demo", cache.path())
        .packument
        .unwrap();
    assert_eq!(
        client
            .fetch_packument_full_cached("demo", cache.path())
            .await
            .unwrap(),
        raw
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    client.invalidate_full_packument_cache("demo", cache.path());
    assert_eq!(
        projected.versions["1.0.0"].metadata().unwrap().dependencies["child"],
        "^2"
    );
    assert!(!path.exists()); // Reading the snapshot never republishes an invalidated entry.
}

#[tokio::test]
async fn selective_stale_lookup_carries_metadata_and_validators_into_revalidation() {
    let cache = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let client = client_with(&server, FetchPolicy::default());
    let full: Packument = serde_json::from_value(serde_json::json!({
        "name":"demo", "versions":{"1.0.0":{"name":"demo","version":"1.0.0","dependencies":{"child":"^1"}}},
        "time":{"1.0.0":"2024-01-01"}
    })).unwrap();
    client.seed_full_packument_cache("demo", cache.path(), &full, Some("old-tag"), None, false);
    let lookup = client.cached_resolution_packument("demo", cache.path());
    assert!(lookup.packument.is_none());
    assert!(lookup.revalidation.stale);
    // The retained entry is sufficient even if the file disappears before
    // revalidation, proving the selective lookup carries its first read on.
    client.invalidate_full_packument_cache("demo", cache.path());
    Mock::given(method("GET"))
        .and(path("/demo"))
        .and(header("if-none-match", "old-tag"))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&server)
        .await;
    let fetched = client
        .fetch_resolution_packument_after_lookup("demo", cache.path(), lookup.revalidation)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(fetched.materialize().unwrap()).unwrap(),
        serde_json::to_value(full).unwrap()
    );
}

#[tokio::test]
async fn stale_revalidation_preserves_view_fields_and_trust_history() {
    for selective in [true, false] {
        let cache = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let client = client_with(&server, FetchPolicy::default());
        let raw = serde_json::json!({
            "name":"demo", "description":"kept for view", "future":{"escaped":"a\nb"},
            "versions":{
                "1.0.0":{"name":"demo","version":"1.0.0","custom":[true, null, 3],
                    "_npmUser":{"trustedPublisher":{"id":"github"}}},
                "2.0.0":{"name":"demo","version":"2.0.0","dependencies":{"child":"^1"}}
            },
            "time":{"1.0.0":"2024-01-01", "2.0.0":"2024-02-01"}
        });
        let cache_path = super::cache::packument_full_cache_path(
            cache.path(),
            "demo",
            client.config.registry_for("demo"),
        )
        .unwrap();
        super::cache::write_cached_full_packument(
            &cache_path,
            Some("tag"),
            Some("yesterday"),
            1,
            Some(0),
            &raw,
        )
        .unwrap();
        let lookup = client.cached_resolution_packument("demo", cache.path());
        assert_eq!(lookup.revalidation.contains_version("2.0.0"), Some(true));
        assert_eq!(lookup.revalidation.contains_version("3.0.0"), Some(false));
        Mock::given(method("GET"))
            .and(path("/demo"))
            .and(header("if-none-match", "tag"))
            .and(header("if-modified-since", "yesterday"))
            .respond_with(ResponseTemplate::new(304).insert_header("Cache-Control", "max-age=600"))
            .expect(1)
            .mount(&server)
            .await;
        let fetched = if selective {
            client
                .fetch_resolution_packument_after_lookup("demo", cache.path(), lookup.revalidation)
                .await
                .unwrap()
        } else {
            client
                .fetch_packument_with_time_cached_after_lookup(
                    "demo",
                    cache.path(),
                    lookup.revalidation,
                )
                .await
                .unwrap()
                .into()
        };
        assert_eq!(
            fetched.versions["2.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        assert!(
            fetched.versions["1.0.0"]
                .trust_metadata()
                .npm_user
                .is_some()
        );
        let cached: super::cache::CachedFullPackument =
            super::cache::read_cached_full_packument(&cache_path).unwrap();
        assert_eq!(cached.packument, raw);
        assert_eq!(cached.etag.as_deref(), Some("tag"));
        assert_eq!(cached.last_modified.as_deref(), Some("yesterday"));
        assert_eq!(cached.max_age_secs, Some(600));
        assert!(cached.fetched_at > 0);
    }
}

#[tokio::test]
async fn stale_refresh_normalizes_duplicate_fields_before_typed_decode() {
    for selective in [true, false] {
        let cache = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let client = client_with(&server, FetchPolicy::default());
        let old: Packument = serde_json::from_value(serde_json::json!({
            "name":"demo", "versions":{"1.0.0":{"name":"demo","version":"1.0.0"}}
        }))
        .unwrap();
        client.seed_full_packument_cache("demo", cache.path(), &old, Some("old"), None, false);
        let lookup = client.cached_resolution_packument("demo", cache.path());
        let raw = r#"{"name":"old","name":"demo","description":"for view","versions":{
            "2.0.0":{"name":"demo","version":"wrong","version":"2.0.0",
            "dependencies":{"old":"1"},"dependencies":{"child":"2"}}
        }}"#;
        Mock::given(method("GET"))
            .and(path("/demo"))
            .and(header("if-none-match", "old"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(raw, "application/json")
                    .insert_header("Cache-Control", "max-age=600"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let fetched = if selective {
            client
                .fetch_resolution_packument_after_lookup("demo", cache.path(), lookup.revalidation)
                .await
                .unwrap()
        } else {
            client
                .fetch_packument_with_time_cached_after_lookup(
                    "demo",
                    cache.path(),
                    lookup.revalidation,
                )
                .await
                .unwrap()
                .into()
        };
        let metadata = fetched.versions["2.0.0"].metadata().unwrap();
        assert_eq!(metadata.version, "2.0.0");
        assert_eq!(metadata.dependencies["child"], "2");
        assert!(!metadata.dependencies.contains_key("old"));
        let fresh = client
            .cached_resolution_packument("demo", cache.path())
            .packument
            .unwrap();
        assert_eq!(
            fresh.versions["2.0.0"].metadata().unwrap().dependencies["child"],
            "2"
        );
        assert_eq!(
            client
                .fetch_packument_full_cached("demo", cache.path())
                .await
                .unwrap(),
            serde_json::from_str::<serde_json::Value>(raw).unwrap()
        );
    }
}

#[tokio::test]
async fn concurrent_stale_resolution_lookups_share_revalidation_and_new_history() {
    let cache = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let client = client_with(&server, FetchPolicy::default());
    let old: Packument = serde_json::from_value(serde_json::json!({
        "name":"demo", "versions":{"1.0.0":{"name":"demo","version":"1.0.0"}}
    }))
    .unwrap();
    client.seed_full_packument_cache("demo", cache.path(), &old, Some("old-tag"), None, false);
    let first = client.cached_resolution_packument("demo", cache.path());
    let second = client.cached_resolution_packument("demo", cache.path());
    let new = serde_json::json!({
        "name":"demo", "description":"new raw metadata", "versions":{
            "1.0.0":{"name":"demo","version":"1.0.0","_npmUser":{"approver":{"name":"approved"}}},
            "2.0.0":{"name":"demo","version":"2.0.0"}
        }, "time":{"1.0.0":"2024-01-01", "2.0.0":"2024-02-01"}
    });
    Mock::given(method("GET"))
        .and(path("/demo"))
        .and(header("if-none-match", "old-tag"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(&new)
                .insert_header("ETag", "new-tag")
                .insert_header("Cache-Control", "max-age=600")
                .set_delay(std::time::Duration::from_millis(100)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (first, second) = tokio::join!(
        client.fetch_resolution_packument_after_lookup("demo", cache.path(), first.revalidation),
        client.fetch_resolution_packument_after_lookup("demo", cache.path(), second.revalidation),
    );
    for result in [first, second] {
        let packument = result.unwrap();
        assert!(packument.versions.contains_key("2.0.0"));
        assert!(
            packument.versions["1.0.0"]
                .trust_metadata()
                .npm_user
                .as_ref()
                .and_then(|u| u.approver.as_ref())
                .is_some()
        );
    }
    assert_eq!(
        client
            .fetch_packument_full_cached("demo", cache.path())
            .await
            .unwrap(),
        new
    );
}

#[test]
fn selective_cache_rejects_malformed_historical_download_metadata() {
    let cache = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.example");
    let path = super::cache::packument_full_cache_path(
        cache.path(),
        "demo",
        client.config.registry_for("demo"),
    )
    .unwrap();
    for dist in [
        serde_json::json!({"attestations":{"provenance":{"predicateType":"https://slsa.dev/provenance/v1"}}}),
        serde_json::json!({"tarball":42}),
        serde_json::json!({"tarball":"url","integrity":42}),
        serde_json::json!({"tarball":"url","unpackedSize":"large"}),
    ] {
        let raw = serde_json::json!({"name":"demo", "versions":{
            "1.0.0":{"name":"demo","version":"1.0.0","dist":dist},
            "2.0.0":{"name":"demo","version":"2.0.0","dist":{"tarball":"url"}}
        },"dist-tags":{"latest":"2.0.0"}});
        super::cache::write_cached_full_packument(
            &path,
            None,
            None,
            super::cache::now_secs(),
            None,
            &raw,
        )
        .unwrap();
        assert!(
            client
                .cached_resolution_packument("demo", cache.path())
                .packument
                .is_none()
        );
        assert!(
            client
                .cached_full_packument_lookup("demo", cache.path())
                .packument
                .is_none()
        );
    }
}

#[tokio::test]
async fn cold_resolution_keeps_full_cache_and_historical_trust_evidence() {
    let server = MockServer::start().await;
    let raw = serde_json::json!({
        "name": "demo", "description": "preserve for view", "future": {"field": [1, 2]},
        "versions": {
            "1.0.0": {"name":"demo", "version":"1.0.0", "dependencies":{"old":"^1"},
                "_npmUser":{"name":"bot","trustedPublisher":{"id":"github","oidcConfigId":"id"}},
                "dist":{"tarball":"https://example.test/old.tgz", "attestations":{"provenance":{"predicateType":"https://slsa.dev/provenance/v1"}}}},
            "2.0.0": {"name":"demo", "version":"2.0.0", "dependencies":{"child":"^2"},
                "optionalDependencies":{"optional":"3"}, "peerDependencies":{"peer":"*"},
                "dist":{"tarball":"https://example.test/new.tgz"}}
        },
        "time":{"1.0.0":"2024-01-01", "2.0.0":"2024-02-01"},
        "dist-tags":{"latest":"2.0.0"}
    });
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&raw))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_with(&server, FetchPolicy::default());
    let cache = tempfile::tempdir().unwrap();
    let projected = client
        .fetch_resolution_packument_after_lookup("demo", cache.path(), Default::default())
        .await
        .unwrap();
    let full: Packument = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(projected.materialize().unwrap()).unwrap(),
        serde_json::to_value(full).unwrap()
    );
    let history: crate::PackumentTrustHistory = serde_json::from_value(raw.clone()).unwrap();
    for (version, candidate) in &projected.versions {
        assert_eq!(
            serde_json::to_value(candidate.trust_metadata()).unwrap(),
            serde_json::to_value(&history.versions[version]).unwrap()
        );
    }
    let offline = client.with_network_mode(NetworkMode::Offline);
    assert_eq!(
        offline
            .fetch_packument_full_cached("demo", cache.path())
            .await
            .unwrap(),
        raw
    );
}

#[tokio::test]
async fn cold_resolution_reports_invalid_selected_and_historical_metadata() {
    for (versions, selected_error) in [
        (
            serde_json::json!({"1.0.0":{"name":"demo","version":"1.0.0","dependencies":42}}),
            true,
        ),
        (
            serde_json::json!({"1.0.0":{"dist":{"tarball":42}}, "2.0.0":{"name":"demo","version":"2.0.0"}}),
            false,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/demo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"name":"demo", "versions":versions})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let cache = tempfile::tempdir().unwrap();
        let result = client_with(&server, FetchPolicy::default())
            .fetch_resolution_packument_after_lookup("demo", cache.path(), Default::default())
            .await;
        if selected_error {
            assert!(result.unwrap().versions["1.0.0"].metadata().is_err());
        } else {
            assert!(result.is_err());
        }
    }
}

#[tokio::test]
async fn resolution_retries_invalid_json_inside_unused_fields() {
    for stale in [false, true] {
        for invalid in [
            r#"{"name":"demo","future":{"ignored":[tru]}}"#,
            r#"{"name":"demo","future":{"ignored":"\uZZZZ"}}"#,
            r#"{"name":"demo","versions":{}} trailing"#,
            r#"{"name":"demo","future":{"ignored":"\uD800"}}"#,
            r#"{"name":"demo","future":{"ignored":1e999}}"#,
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/demo"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(invalid, "application/json"))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/demo"))
                .respond_with(ResponseTemplate::new(200).set_body_json(make_packument_json()))
                .expect(1)
                .mount(&server)
                .await;
            let client = client_with(
                &server,
                FetchPolicy {
                    retries: 1,
                    retry_min_timeout_ms: 1,
                    retry_max_timeout_ms: 1,
                    ..FetchPolicy::default()
                },
            );
            let cache = tempfile::tempdir().unwrap();
            let lookup = if stale {
                let packument: Packument = serde_json::from_value(make_packument_json()).unwrap();
                client.seed_full_packument_cache(
                    "demo",
                    cache.path(),
                    &packument,
                    Some("old-tag"),
                    None,
                    false,
                );
                client
                    .cached_resolution_packument("demo", cache.path())
                    .revalidation
            } else {
                Default::default()
            };
            assert_eq!(
                client
                    .fetch_resolution_packument_after_lookup("demo", cache.path(), lookup)
                    .await
                    .unwrap()
                    .name,
                "demo"
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn fetch_packument_with_time_requests_full_document() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/demo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "demo",
            "versions": {},
            "dist-tags": {"latest": "1.0.0"},
            "time": {"1.0.0": "2018-05-30T00:00:00.000Z"},
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client_with(&server, FetchPolicy::default());
    let packument = client.fetch_packument_with_time("demo").await.unwrap();
    assert!(packument.time.contains_key("1.0.0"));
    assert_eq!(
        packument.dist_tags.get("latest").map(String::as_str),
        Some("1.0.0")
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests[0].headers.get("accept").unwrap().to_str().unwrap(),
        PACKUMENT_FULL_ACCEPT
    );
}

#[derive(Debug)]
struct Wrapped(std::io::Error);

impl std::fmt::Display for Wrapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("error decoding response body")
    }
}

impl std::error::Error for Wrapped {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[test]
fn h2_data_frame_flood_switches_metadata_to_http1() {
    let client = RegistryClient::from_config(NpmConfig::default());
    let registry = client.config.registry.clone();
    assert!(std::ptr::eq(client.http_for(&registry), &client.http));

    client.fall_back_from_h2_flood(&Wrapped(std::io::Error::other("unrelated")));
    assert!(std::ptr::eq(client.http_for(&registry), &client.http));

    client.fall_back_from_h2_flood(&Wrapped(std::io::Error::other(
        "detected excessive load generating behavior (too_many_data_frames)",
    )));
    assert!(std::ptr::eq(
        client.http_for(&registry),
        client.http_tarball_for(&registry)
    ));
}

/// Serve a 10-byte tarball. The first `stalled` connections send the
/// headers and half the body, then go silent like a CDN flow that lost
/// its packets; later connections send the whole body. Returns the
/// address and a count of accepted connections.
async fn spawn_mid_body_stall_server(
    stalled: usize,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_handle = count.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let n = count_handle.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 10\r\n\
                              Content-Type: application/octet-stream\r\n\r\n\
                              xxxxx",
                    )
                    .await;
                let _ = sock.flush().await;
                if n < stalled {
                    // Bounded so the test never wedges.
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    return;
                }
                let _ = sock.write_all(b"xxxxx").await;
                let _ = sock.flush().await;
            });
        }
    });
    (addr, count)
}

fn stall_client(addr: std::net::SocketAddr, retries: u32) -> RegistryClient {
    let policy = FetchPolicy {
        timeout_ms: 10_000,
        retries,
        retry_factor: 1,
        // A long backoff proves a stall skips it.
        retry_min_timeout_ms: 10_000,
        retry_max_timeout_ms: 10_000,
        stall_ms: 100,
        ..FetchPolicy::default()
    };
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    RegistryClient::from_config_with_policy(config, policy)
}

#[tokio::test]
async fn tarball_body_that_stalls_is_refetched_without_waiting_for_fetch_timeout() {
    let (addr, count) = spawn_mid_body_stall_server(1).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let started = std::time::Instant::now();
    let (bytes, _) = client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("refetch after a stall succeeds");
    assert_eq!(bytes.len(), 10);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "a stall must not wait out fetchTimeout or the retry backoff, took {:?}",
        started.elapsed(),
    );

    let (addr, count) = spawn_mid_body_stall_server(1).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("refetch after a stall succeeds");
    assert_eq!(bytes.len(), 10);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn tarball_stalls_do_not_use_up_the_timeout_retry() {
    // Two stalls, then a good response on the third and last attempt.
    let (addr, count) = spawn_mid_body_stall_server(2).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let (bytes, _) = client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("third attempt succeeds");
    assert_eq!(bytes.len(), 10);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[tokio::test]
async fn last_tarball_attempt_waits_through_a_pause_longer_than_the_stall_window() {
    // A server that pauses 300ms mid-body, three times the stall window.
    // With no retry left the read must keep waiting under `fetchTimeout`
    // instead of failing on a stall.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 10\r\n\
                              Content-Type: application/octet-stream\r\n\r\n\
                              xxxxx",
                    )
                    .await;
                let _ = sock.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = sock.write_all(b"xxxxx").await;
                let _ = sock.flush().await;
            });
        }
    });
    let client = stall_client(addr, 0);
    let url = format!("http://{addr}/pkg.tgz");
    let (bytes, _) = client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("last attempt ignores the stall window");
    assert_eq!(bytes.len(), 10);

    let mut resp = client.start_tarball_stream(&url).await.unwrap();
    let mut total = 0;
    while let Some(chunk) = client.next_tarball_chunk(&mut resp, &url).await.unwrap() {
        total += chunk.len();
    }
    assert_eq!(total, 10, "streaming with no retry left must not stall out");
}

#[tokio::test]
async fn streamed_tarball_chunk_read_reports_a_stall_as_throttle() {
    let (addr, _) = spawn_mid_body_stall_server(1).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let mut resp = client.start_tarball_stream(&url).await.unwrap();
    let err = loop {
        match client.next_tarball_chunk(&mut resp, &url).await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("stalled body must not end cleanly"),
            Err(e) => break e,
        }
    };
    assert!(matches!(err, Error::BodyStalled { .. }), "got {err:?}");
    assert!(err.is_throttle(), "a stall feeds the adaptive limiter");
}

/// Serve a 10-byte tarball on every connection after the first
/// `silent` ones, which read the request and never answer: the
/// connection is up, but the flow behind it is gone.
async fn spawn_silent_first_server(
    silent: usize,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_handle = count.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = count_handle.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                if n < silent {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    return;
                }
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 10\r\n\
                              Content-Type: application/octet-stream\r\n\r\n\
                              xxxxxxxxxx",
                    )
                    .await;
                let _ = sock.flush().await;
            });
        }
    });
    (addr, count)
}

#[tokio::test]
async fn tarball_request_without_response_headers_is_resent_after_the_stall_window() {
    let (addr, count) = spawn_silent_first_server(1).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let started = std::time::Instant::now();
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("resent request succeeds");
    assert_eq!(bytes.len(), 10);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );

    let (addr, count) = spawn_silent_first_server(1).await;
    let client = stall_client(addr, 2);
    let url = format!("http://{addr}/pkg.tgz");
    let mut resp = client
        .start_tarball_stream(&url)
        .await
        .expect("resent stream request succeeds");
    let mut total = 0;
    while let Some(chunk) = client.next_tarball_chunk(&mut resp, &url).await.unwrap() {
        total += chunk.len();
    }
    assert_eq!(total, 10);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn last_tarball_attempt_waits_for_slow_response_headers() {
    // With no retry left, a server that takes three stall windows to
    // answer must still be waited for.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 10\r\n\
                              Content-Type: application/octet-stream\r\n\r\n\
                              xxxxxxxxxx",
                    )
                    .await;
                let _ = sock.flush().await;
            });
        }
    });
    let client = stall_client(addr, 0);
    let url = format!("http://{addr}/pkg.tgz");
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("last attempt ignores the stall window");
    assert_eq!(bytes.len(), 10);
}

#[tokio::test]
async fn tarball_retry_skips_dead_pooled_connections() {
    // Every connection answers its first request and then goes silent,
    // like the flows of a pool that a middlebox stopped forwarding. Two
    // concurrent downloads leave two such connections idle in the pool.
    // A third download stalls on one of them; its retry must open a new
    // connection instead of trying the other dead one.
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = std::sync::Arc::new(AtomicUsize::new(0));
    let dead_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let (conns, dead) = (connections.clone(), dead_hits.clone());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            conns.fetch_add(1, Ordering::SeqCst);
            let dead = dead.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let mut answered = false;
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if answered => {
                            dead.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(_) => {
                            answered = true;
                            // Hold the first answer (well inside the stall
                            // window) so both opening downloads need a
                            // connection of their own.
                            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\n\
                                          Content-Length: 10\r\n\
                                          Content-Type: application/octet-stream\r\n\r\n\
                                          xxxxxxxxxx",
                                )
                                .await;
                            let _ = sock.flush().await;
                        }
                    }
                }
            });
        }
    });
    let client = stall_client(addr, 2);
    let (a, b) = (
        format!("http://{addr}/a.tgz"),
        format!("http://{addr}/b.tgz"),
    );
    let (ra, rb) = tokio::join!(
        client.fetch_tarball_bytes(&a, false),
        client.fetch_tarball_bytes(&b, false)
    );
    ra.unwrap();
    rb.unwrap();
    assert_eq!(connections.load(Ordering::SeqCst), 2);

    let c = format!("http://{addr}/c.tgz");
    let bytes = client
        .fetch_tarball_bytes(&c, false)
        .await
        .expect("retry on a new connection succeeds");
    assert_eq!(bytes.len(), 10);
    assert_eq!(
        dead_hits.load(Ordering::SeqCst),
        1,
        "the retry went to another dead pooled connection",
    );
    assert_eq!(connections.load(Ordering::SeqCst), 3);
}
