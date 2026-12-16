//! End-to-end tests for request hedging ([`RegistryClient::send_hedged`])
//! through the real fetch entry points, against a raw TCP server whose
//! first connections never answer. A hedge goes out on another connection,
//! so the server counts connections rather than requests.
use super::*;
use crate::config::FetchPolicy;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const TARBALL: &[u8] = b"pretend this is a gzipped tarball";

/// Serve `body` on every connection after the first `hung`, which read
/// the request and then go silent: no headers, no bytes.
async fn spawn_hanging_server(
    hung: usize,
    content_type: &'static str,
    body: Vec<u8>,
) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let count_handle = Arc::clone(&count);
    let body = Arc::new(body);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = count_handle.fetch_add(1, Ordering::SeqCst);
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if n < hung {
                    let _ = sock.read(&mut buf).await;
                    // Longer than any test waits, shorter than forever.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                // Keep-alive: answer every request on this connection.
                while matches!(sock.read(&mut buf).await, Ok(len) if len > 0) {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.flush().await;
                }
            });
        }
    });
    (addr, count)
}

/// Client with limiters registered for both kinds, which hedging needs.
/// [`hedge_policy`] keeps the default retry and stall settings (10 s stall
/// window, 5 min `fetchTimeout`) with a 100 ms hedge floor, so the first
/// hedge goes out after 200 ms.
fn hedging_client(addr: std::net::SocketAddr, policy: FetchPolicy) -> RegistryClient {
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    let client = RegistryClient::from_config_with_policy(config, policy);
    // Hedging needs a limiter for its permits, as an install registers.
    for kind in [HedgeKind::Metadata, HedgeKind::Tarball] {
        client.set_hedge_limiter(
            kind,
            Some(aube_util::adaptive::AdaptiveLimit::new(64, 1, 64)),
        );
    }
    client
}

fn hedge_policy() -> FetchPolicy {
    FetchPolicy {
        hedge_min_ms: 100,
        ..FetchPolicy::default()
    }
}

fn sha512(bytes: &[u8]) -> [u8; 64] {
    use sha2::Digest;
    let mut out = [0u8; 64];
    out.copy_from_slice(&sha2::Sha512::digest(bytes));
    out
}

#[tokio::test]
async fn hedged_tarball_beats_the_stall_window_and_keeps_its_integrity() {
    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let client = hedging_client(addr, hedge_policy());
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    let (bytes, digest) = client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("the hedge answers");
    let elapsed = started.elapsed();
    assert_eq!(&bytes[..], TARBALL);
    // The digest the caller checks against the lockfile `integrity` is
    // the hedge's own body, hashed as it streamed in.
    assert_eq!(digest, sha512(TARBALL));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        elapsed < Duration::from_secs(3),
        "a hedge must not wait out the 10s stall window, took {elapsed:?}"
    );
}

#[tokio::test]
async fn hedged_buffered_and_streamed_tarballs_beat_the_stall_window() {
    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let client = hedging_client(addr, hedge_policy());
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .expect("the hedge answers");
    assert_eq!(&bytes[..], TARBALL);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() < Duration::from_secs(3));

    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let client = hedging_client(addr, hedge_policy());
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    let mut resp = client
        .start_tarball_stream(&url)
        .await
        .expect("the hedge answers");
    let mut body = Vec::new();
    while let Some(chunk) = client.next_tarball_chunk(&mut resp, &url).await.unwrap() {
        body.extend_from_slice(&chunk);
    }
    assert_eq!(body, TARBALL);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn hedged_packument_does_not_wait_for_fetch_timeout() {
    // Metadata requests have no stall window: before hedging, a request
    // with no response waited out the whole 5-minute `fetchTimeout`.
    let packument = serde_json::to_vec(&serde_json::json!({
        "name": "demo",
        "versions": {},
        "dist-tags": {},
    }))
    .unwrap();
    let (addr, count) = spawn_hanging_server(1, "application/json", packument).await;
    let client = hedging_client(addr, hedge_policy());
    let started = Instant::now();
    let packument = tokio::time::timeout(Duration::from_secs(10), client.fetch_packument("demo"))
        .await
        .expect("the hedge answers well before fetchTimeout")
        .expect("packument parses");
    assert_eq!(packument.name, "demo");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn fast_responses_are_not_hedged() {
    let (addr, count) = spawn_hanging_server(0, "application/octet-stream", TARBALL.to_vec()).await;
    let client = hedging_client(addr, hedge_policy());
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    for _ in 0..3 {
        client
            .fetch_tarball_bytes_streaming_sha512(&url, false)
            .await
            .unwrap();
    }
    // One pooled connection carried all three; no duplicate went out.
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_hedge_waits_for_a_limiter_permit() {
    // The caller holds the limiter's only permit, as a fetch task does
    // while its request runs. The hedge must not go out without one of
    // its own, so the request falls back to the stall window and retries.
    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let policy = FetchPolicy {
        stall_ms: 1_500,
        // First hedge after 1s, so a stall window that started late would
        // end near 2.5s.
        hedge_min_ms: 500,
        ..FetchPolicy::default()
    };
    let client = hedging_client(addr, policy);
    let limiter = aube_util::adaptive::AdaptiveLimit::new(1, 1, 1);
    let held = limiter.acquire().await;
    client.set_hedge_limiter(HedgeKind::Tarball, Some(Arc::clone(&limiter)));
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    let (bytes, _) = client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("the stall retry answers");
    assert_eq!(&bytes[..], TARBALL);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "no hedge without a permit, took {elapsed:?}"
    );
    // The stall window counts from the first send, not from the hedge
    // delay.
    assert!(
        elapsed < Duration::from_millis(2_200),
        "the stall window must not start late, took {elapsed:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    drop(held);
    assert_eq!(limiter.inflight(), 0, "hedging leaves no permit behind");
}

#[tokio::test]
async fn no_hedges_without_a_registered_limiter() {
    // A host that admits requests through its own limit, without telling
    // the client, must never see a duplicate it did not account for.
    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let config = NpmConfig {
        registry: format!("http://{addr}/"),
        ..Default::default()
    };
    let policy = FetchPolicy {
        stall_ms: 500,
        ..hedge_policy()
    };
    let client = RegistryClient::from_config_with_policy(config, policy);
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("the stall retry answers");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn hedging_can_be_disabled() {
    let (addr, count) = spawn_hanging_server(1, "application/octet-stream", TARBALL.to_vec()).await;
    let policy = FetchPolicy {
        stall_ms: 500,
        hedge_min_ms: 0,
        ..FetchPolicy::default()
    };
    let client = hedging_client(addr, policy);
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let started = Instant::now();
    client
        .fetch_tarball_bytes_streaming_sha512(&url, false)
        .await
        .expect("the stall retry answers");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_failed_hedge_gives_back_its_permit_while_the_original_waits() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    // The first connection never answers; the hedge's connection is
    // closed at once, so the hedge fails while the original still waits.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((mut sock, _)) = listener.accept().await {
            n += 1;
            if n == 1 {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        }
    });
    let client = Arc::new(hedging_client(addr, hedge_policy()));
    let limiter = aube_util::adaptive::AdaptiveLimit::new(64, 1, 64);
    client.set_hedge_limiter(HedgeKind::Tarball, Some(Arc::clone(&limiter)));
    let url = format!("http://{addr}/pkg/-/pkg-1.0.0.tgz");
    let fetch = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.start_tarball_stream(&url).await.map(|_| ()) }
    });
    // The hedge goes out at 200ms and fails right away.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!fetch.is_finished(), "the original is still waiting");
    assert_eq!(limiter.inflight(), 0, "the failed hedge holds no permit");
    fetch.abort();
}
