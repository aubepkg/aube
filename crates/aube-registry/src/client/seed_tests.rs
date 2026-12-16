//! Packuments that older aube versions copied from the bundled primer into
//! the packument caches ("primer seeds"). aube no longer writes them, and
//! every reader must treat one left on disk as absent.
use super::cache::{cached_is_fresh, packument_cache_path, read_cached_packument};
use super::*;
use crate::{Error, Packument};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A capped inventory: the primer only kept `1.0.0`.
fn capped() -> Packument {
    serde_json::from_value(serde_json::json!({
        "name": "demo",
        "dist-tags": {"latest": "1.0.0"},
        "versions": {"1.0.0": {"name": "demo", "version": "1.0.0"}},
        "time": {"1.0.0": "2024-01-01T00:00:00.000Z"}
    }))
    .unwrap()
}

fn complete_json() -> serde_json::Value {
    serde_json::json!({
        "name": "demo",
        "dist-tags": {"latest": "2.0.0"},
        "versions": {
            "1.0.0": {"name": "demo", "version": "1.0.0"},
            "2.0.0": {"name": "demo", "version": "2.0.0"}
        },
        "time": {
            "1.0.0": "2024-01-01T00:00:00.000Z",
            "2.0.0": "2024-02-01T00:00:00.000Z"
        }
    })
}

fn client_for(server: &MockServer, mode: NetworkMode) -> RegistryClient {
    RegistryClient::from_config(NpmConfig {
        registry: format!("{}/", server.uri()),
        ..Default::default()
    })
    .with_network_mode(mode)
}

const MODES: [NetworkMode; 3] = [
    NetworkMode::Online,
    NetworkMode::PreferOffline,
    NetworkMode::Offline,
];

#[test]
fn legacy_primer_seed_is_a_miss_for_every_lookup_in_every_mode() {
    let cache = tempfile::tempdir().unwrap();
    let full_cache = tempfile::tempdir().unwrap();
    let writer = RegistryClient::new("https://registry.npmjs.org/");
    writer.write_legacy_primer_seed("demo", cache.path(), &capped(), Some("\"p\""), false);
    writer.write_legacy_primer_seed("demo", full_cache.path(), &capped(), Some("\"p\""), true);

    for mode in MODES {
        let client = RegistryClient::new("https://registry.npmjs.org/").with_network_mode(mode);
        for lookup in [
            client.cached_packument_lookup("demo", cache.path()),
            client.cached_full_packument_lookup("demo", full_cache.path()),
            client
                .cached_resolution_packument("demo", full_cache.path())
                .revalidation,
        ] {
            assert!(lookup.packument.is_none(), "{mode:?}");
            assert!(!lookup.stale, "{mode:?}: a seed must not be revalidated");
            assert_eq!(lookup.contains_version("1.0.0"), None, "{mode:?}");
            assert!(lookup.version_metadata("1.0.0").is_none(), "{mode:?}");
        }
        assert!(
            client
                .cached_resolution_packument("demo", full_cache.path())
                .packument
                .is_none(),
            "{mode:?}"
        );
        assert!(
            client
                .cached_full_release_metadata("demo", full_cache.path(), "1.0.0")
                .is_none(),
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn offline_reads_never_answer_with_a_legacy_primer_seed() {
    let server = MockServer::start().await;
    let cache = tempfile::tempdir().unwrap();
    let full_cache = tempfile::tempdir().unwrap();
    let client = client_for(&server, NetworkMode::Offline);
    client.write_legacy_primer_seed("demo", cache.path(), &capped(), None, false);
    client.write_legacy_primer_seed("demo", full_cache.path(), &capped(), None, true);

    assert!(matches!(
        client.fetch_packument_cached("demo", cache.path()).await,
        Err(Error::Offline(_))
    ));
    assert!(matches!(
        client
            .fetch_packument_with_time_cached("demo", full_cache.path())
            .await,
        Err(Error::Offline(_))
    ));
    assert!(matches!(
        client
            .fetch_packument_full_cached("demo", full_cache.path())
            .await,
        Err(Error::Offline(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Online and prefer-offline reads fetch complete metadata without the
/// seed's validators, so a `304` can never re-stamp the capped history.
#[tokio::test]
async fn legacy_primer_seed_is_replaced_by_an_unconditional_fetch() {
    for mode in [NetworkMode::Online, NetworkMode::PreferOffline] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/demo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(complete_json()))
            .mount(&server)
            .await;
        let cache = tempfile::tempdir().unwrap();
        let full_cache = tempfile::tempdir().unwrap();
        let client = client_for(&server, mode);
        client.write_legacy_primer_seed("demo", cache.path(), &capped(), Some("\"p\""), false);
        client.write_legacy_primer_seed("demo", full_cache.path(), &capped(), Some("\"p\""), true);

        let abbreviated = client
            .fetch_packument_cached("demo", cache.path())
            .await
            .unwrap();
        let with_time = client
            .fetch_packument_with_time_cached("demo", full_cache.path())
            .await
            .unwrap();
        for packument in [abbreviated, with_time] {
            assert!(packument.versions.contains_key("2.0.0"), "{mode:?}");
        }

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "{mode:?}");
        for request in requests {
            assert!(!request.headers.contains_key("if-none-match"), "{mode:?}");
            assert!(
                !request.headers.contains_key("if-modified-since"),
                "{mode:?}"
            );
        }
        // The complete response replaced the seed on disk.
        let lookup = client.cached_full_packument_lookup("demo", full_cache.path());
        assert!(lookup.packument.unwrap().versions.contains_key("2.0.0"));
    }
}

#[test]
fn stale_fixture_is_not_a_legacy_seed_and_revalidates() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    client.seed_packument_cache("demo", dir.path(), &capped(), Some("etag"), None, false);

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert!(!cached_is_fresh(cached.fetched_at, cached.max_age_secs));
    let lookup = client.cached_packument_lookup("demo", dir.path());
    assert!(lookup.stale);
    assert!(lookup.packument.is_none());
    assert_eq!(lookup.contains_version("1.0.0"), Some(true));
}

#[test]
fn fresh_fixture_skips_revalidation() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    client.seed_packument_cache("demo", dir.path(), &capped(), Some("etag"), None, true);

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert!(cached.fetched_at > 0);
    assert_eq!(cached.max_age_secs, None);
    assert!(cached_is_fresh(cached.fetched_at, cached.max_age_secs));
}

#[test]
fn replace_packument_cache_overwrites_a_legacy_seed() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    let mut live = capped();
    live.name = "demo-live".to_owned();

    client.write_legacy_primer_seed("demo", dir.path(), &capped(), Some("etag"), false);
    client.replace_packument_cache("demo", dir.path(), &live);

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert_eq!(cached.packument.name, "demo-live");
    assert!(cached_is_fresh(cached.fetched_at, cached.max_age_secs));
}

#[test]
fn default_registry_detection_ignores_trailing_slash() {
    assert!(
        RegistryClient::new("https://registry.npmjs.org").uses_default_npm_registry_for("demo")
    );
    assert!(
        RegistryClient::new("https://registry.npmjs.org/").uses_default_npm_registry_for("demo")
    );
}
