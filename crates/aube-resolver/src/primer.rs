use aube_manifest::BundledDependencies;
use aube_registry::{Attestations, Dist, NpmUser, Packument, PeerDepMeta, VersionMetadata};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

#[path = "primer_schema.rs"]
mod primer_schema;

pub(crate) use primer_schema::Seed;
use primer_schema::{
    PrimerBundledDependencies, PrimerDist, PrimerPackument, PrimerPeerDepMeta,
    PrimerVersionMetadata,
};

const PRIMER_FORMAT: &str = "rkyv-v1";
const PRUNE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const AUTO_PRUNE_COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);
const AUTO_PRUNE_DENOMINATOR: u8 = 100;

include!(concat!(env!("OUT_DIR"), "/primer_index.rs"));

#[derive(Default)]
pub struct PruneStats {
    pub files: u64,
    pub bytes: u64,
}

impl Seed {
    pub(crate) fn packument(&self) -> Packument {
        self.packument.to_packument()
    }

    /// Every release the registry listed when the primer was built, or `None`
    /// when the primer carries all of them and its own picks are the
    /// registry's.
    pub(crate) fn inventory(&self) -> Option<Inventory> {
        let p = &self.packument;
        if p.omitted.is_empty() && p.omitted_deprecated.is_empty() {
            return None;
        }
        let mut versions = BTreeMap::new();
        let mut time = BTreeMap::new();
        for v in &p.versions {
            versions.insert(
                v.version.clone(),
                Release {
                    deprecated: v.metadata.deprecated.is_some(),
                },
            );
            if let Some(published_at) = &v.published_at {
                time.insert(v.version.clone(), published_at.clone());
            }
        }
        for (omitted, deprecated) in [(&p.omitted, false), (&p.omitted_deprecated, true)] {
            for version in omitted.lines() {
                versions.insert(version.to_owned(), Release { deprecated });
            }
        }
        Some(Inventory {
            versions,
            dist_tags: p.dist_tags.clone(),
            time,
        })
    }

    /// Whether every release in the seed carries its publish time. Primers
    /// built from abbreviated registry documents have none. Without them a
    /// seed answers a `minimumReleaseAge` cutoff only through
    /// [`Self::answers_cutoff`], and never `trustPolicy=no-downgrade` or
    /// time-based resolution.
    pub(crate) fn has_publish_times(&self) -> bool {
        self.packument
            .versions
            .iter()
            .all(|v| v.published_at.is_some())
    }

    /// The registry modification the seed was built from. A cached packument
    /// with the same stamp is this seed's (or the identical document).
    pub(crate) fn modified(&self) -> Option<&str> {
        self.packument.modified.as_deref()
    }

    /// The earliest release of each trust rank over the package's whole
    /// history, for the releases the seed leaves out.
    pub(crate) fn trust_anchors(&self) -> crate::trust::TrustAnchors {
        let Some(trust) = self.packument.trust.as_ref() else {
            return crate::trust::TrustAnchors::default();
        };
        let ranks = |anchors: &[Option<primer_schema::PrimerTrustAnchor>]| {
            std::array::from_fn(|index| {
                anchors.get(index).and_then(Option::as_ref).map(|anchor| {
                    crate::trust::TrustAnchor {
                        version: anchor.version.clone(),
                        published_at: anchor.published_at.clone(),
                    }
                })
            })
        };
        crate::trust::TrustAnchors {
            all: ranks(&trust.all),
            stable: ranks(&trust.stable),
        }
    }

    /// Whether a pick against this entry honors a publish-time `cutoff`. The
    /// pick keeps a release whose publish time is unknown, so such a release
    /// is only known to be old enough when the registry last changed the
    /// whole package at or before the cutoff. [`covers_cutoff`] is the other
    /// half: it says the primer holds every release up to the cutoff.
    pub(crate) fn answers_cutoff(&self, cutoff: &str) -> bool {
        self.has_publish_times()
            || self
                .packument
                .modified
                .as_deref()
                // Same shape, so the strings compare as instants.
                .is_some_and(|modified| modified.len() == cutoff.len() && modified <= cutoff)
    }
}

/// A primer package's full release list, carried or not. A pick over it is
/// the pick the registry's document would give, so a release the primer
/// carries answers a range only when that pick lands on it.
pub(crate) struct Inventory {
    versions: BTreeMap<String, Release>,
    dist_tags: BTreeMap<String, String>,
    time: BTreeMap<String, String>,
}

pub(crate) struct Release {
    deprecated: bool,
}

impl crate::semver_util::VersionCandidate for Release {
    fn is_deprecated(&self) -> bool {
        self.deprecated
    }
}

/// Release lists of primer packages and which cached documents are the
/// primer's partial ones, keyed by name. Shared by every fetch and every
/// `resolve` call of one resolver, as its document cache is.
#[derive(Clone, Default)]
pub(crate) struct InventoryCache(std::sync::Arc<std::sync::Mutex<InventoryCacheInner>>);

#[derive(Default)]
struct InventoryCacheInner {
    lists: crate::FxHashMap<String, Option<std::sync::Arc<Inventory>>>,
    /// Names whose cached document came from the primer.
    partial: crate::FxHashSet<String>,
}

impl InventoryCache {
    /// Record the list for a seed that was just decoded, so the resolver
    /// does not decode it again.
    pub(crate) fn insert(&self, name: &str, inventory: Option<Inventory>) {
        self.lock()
            .lists
            .insert(name.to_owned(), inventory.map(std::sync::Arc::new));
    }

    /// Record whether the document the resolver now caches for `name` may be
    /// the primer's partial one.
    pub(crate) fn set_partial(&self, name: &str, partial: bool) {
        let mut inner = self.lock();
        if partial {
            inner.partial.insert(name.to_owned());
        } else {
            inner.partial.remove(name);
        }
    }

    /// The full release list of `name` when its cached document may be the
    /// primer's partial one and the primer omits some of its releases.
    pub(crate) fn partial_inventory(&self, name: &str) -> Option<std::sync::Arc<Inventory>> {
        if !self.lock().partial.contains(name) {
            return None;
        }
        self.get(name)
    }

    /// The full release list of `name`, or `None` when the primer does not
    /// hold the package or carries all of its releases.
    pub(crate) fn get(&self, name: &str) -> Option<std::sync::Arc<Inventory>> {
        if let Some(known) = self.lock().lists.get(name) {
            return known.clone();
        }
        let inventory = get(name)
            .and_then(|seed| seed.inventory())
            .map(std::sync::Arc::new);
        self.lock().lists.insert(name.to_owned(), inventory.clone());
        inventory
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, InventoryCacheInner> {
        // Every critical section is a single get, insert or remove, so a
        // panic in another thread cannot leave the maps half-updated.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Inventory {
    /// Whether `packument` lacks a release this list holds: a partial
    /// primer document rather than the registry's complete one.
    pub(crate) fn exceeds(&self, packument: &aube_registry::ResolutionPackument) -> bool {
        self.versions
            .keys()
            .any(|version| !packument.versions.contains_key(version))
    }

    pub(crate) fn index(&self) -> crate::semver_util::VersionIndex<'_, Release> {
        crate::semver_util::VersionIndex {
            versions: &self.versions,
            dist_tags: &self.dist_tags,
            time: &self.time,
        }
    }
}

impl PrimerPackument {
    fn to_packument(&self) -> Packument {
        let mut time = BTreeMap::new();
        let versions = self
            .versions
            .iter()
            .map(|v| {
                if let Some(published_at) = v.published_at.as_ref() {
                    time.insert(v.version.clone(), published_at.clone());
                }
                (
                    v.version.clone(),
                    v.metadata.to_version_metadata(&self.name, &v.version),
                )
            })
            .collect();
        Packument {
            name: self.name.clone(),
            modified: self.modified.clone(),
            versions,
            dist_tags: self.dist_tags.clone(),
            time,
        }
    }
}

impl PrimerVersionMetadata {
    fn to_version_metadata(&self, name: &str, version: &str) -> VersionMetadata {
        VersionMetadata {
            name: name.to_owned(),
            version: version.to_owned(),
            dependencies: self.dependencies.clone(),
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: self.peer_dependencies.clone(),
            peer_dependencies_meta: self
                .peer_dependencies_meta
                .iter()
                .map(|(name, meta)| (name.clone(), meta.to_peer_dep_meta()))
                .collect(),
            optional_dependencies: self.optional_dependencies.clone(),
            bundled_dependencies: self
                .bundled_dependencies
                .as_ref()
                .map(PrimerBundledDependencies::to_bundled_dependencies),
            dist: self.dist.as_ref().map(|d| d.to_dist(name, version)),
            os: self.os.clone(),
            cpu: self.cpu.clone(),
            libc: self.libc.clone(),
            engines: self.engines.clone(),
            license: self.license.clone(),
            funding_url: self.funding_url.clone(),
            bin: self.bin.clone(),
            has_install_script: self.has_install_script,
            deprecated: self.deprecated.clone(),
            npm_user: (self.trusted_publisher || self.approver).then(|| NpmUser {
                approver: self.approver.then(|| serde_json::json!(true)),
                trusted_publisher: self
                    .trusted_publisher
                    .then(|| serde_json::json!({"id": "npm-primer"})),
            }),
        }
    }
}

impl PrimerPeerDepMeta {
    fn to_peer_dep_meta(&self) -> PeerDepMeta {
        PeerDepMeta {
            optional: self.optional,
        }
    }
}

impl PrimerBundledDependencies {
    fn to_bundled_dependencies(&self) -> BundledDependencies {
        match self {
            Self::List(v) => BundledDependencies::List(v.clone()),
            Self::All(v) => BundledDependencies::All(*v),
        }
    }
}

impl PrimerDist {
    fn to_dist(&self, name: &str, version: &str) -> Dist {
        Dist {
            tarball: self
                .tarball
                .clone()
                .unwrap_or_else(|| deterministic_tarball_url(name, version)),
            integrity: self.integrity.clone(),
            shasum: self.shasum.map(|digest| {
                digest
                    .iter()
                    .fold(String::with_capacity(40), |mut hex, byte| {
                        let _ = write!(hex, "{byte:02x}");
                        hex
                    })
            }),
            unpacked_size: None,
            attestations: self.provenance.then(|| Attestations {
                provenance: Some(serde_json::json!({
                    "predicateType": "https://slsa.dev/provenance/v1"
                })),
            }),
        }
    }
}

/// Reconstruct the npmjs tarball URL when the primer omitted it
/// (the common case — see PrimerDist::tarball docs). Mirrors
/// `RegistryClient::tarball_url`'s format for `registry.npmjs.org`.
/// In force-metadata-primer mode the URL is rewritten to the active
/// registry by the resolver, so this default is only consulted on
/// the default-registry path.
fn deterministic_tarball_url(name: &str, version: &str) -> String {
    let unscoped = name
        .strip_prefix('@')
        .and_then(|rest| rest.split('/').nth(1))
        .unwrap_or(name);
    format!("https://registry.npmjs.org/{name}/-/{unscoped}-{version}.tgz")
}

const NEWEST_MODIFIED: Option<&str> = option_env!("AUBE_PRIMER_NEWEST_MODIFIED");
static AUTO_PRUNED: OnceLock<()> = OnceLock::new();
static POPULAR_NAMES: OnceLock<Option<String>> = OnceLock::new();

// Process-wide, not thread-local: the resolver reads seeds on blocking
// threads. Each test injects under its own made-up package name.
#[cfg(test)]
static TEST_SEEDS: std::sync::Mutex<BTreeMap<String, Seed>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Answer `name` from `seed`, given in the generator's JSON form, until the
/// returned guard drops. Lets tests exercise seeds the bundled primer does
/// not hold, such as one built from an abbreviated document.
#[cfg(test)]
pub(crate) fn inject_test_seed(name: &str, seed: serde_json::Value) -> impl Drop {
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            test_seeds().remove(&self.0);
        }
    }
    let seed = serde_json::from_value(seed).expect("test seed matches the primer schema");
    test_seeds().insert(name.to_owned(), seed);
    Guard(name.to_owned())
}

#[cfg(test)]
fn test_seeds() -> std::sync::MutexGuard<'static, BTreeMap<String, Seed>> {
    // A panicking test can poison the lock; the map itself stays valid.
    TEST_SEEDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn get(name: &str) -> Option<Seed> {
    #[cfg(test)]
    if let Some(seed) = test_seeds().get(name).cloned() {
        return Some(seed);
    }
    let (_, offset, len) = PRIMER_INDEX
        .binary_search_by(|(candidate, _, _)| candidate.cmp(&name))
        .ok()
        .and_then(|idx| PRIMER_INDEX.get(idx))?;
    auto_prune_once();
    let end = offset.checked_add(*len)?;
    let compressed = PRIMER_BLOB.get(*offset..end)?;
    let archived = zstd::stream::decode_all(Cursor::new(compressed)).ok()?;
    rkyv::from_bytes::<Seed, rkyv::rancor::Error>(&archived).ok()
}

/// Whether the primer can answer for publishes up to `cutoff`. The stamp is
/// the newest registry modification among the primer's packuments, written by
/// `build.rs` in the same form as the cutoff.
pub(crate) fn covers_cutoff(cutoff: &str) -> bool {
    NEWEST_MODIFIED.is_some_and(|newest_modified| newest_modified >= cutoff)
}

/// Ranked public npm package names used as typo/squatting reference data.
///
/// Release builds embed the top 100,000 names. Development and downstream
/// builds without the generated artifact fall back to the metadata-primer
/// names, so callers always get a valid newline-delimited corpus.
pub fn popular_package_names() -> &'static str {
    POPULAR_NAMES
        .get_or_init(|| {
            let decoded = zstd::stream::decode_all(Cursor::new(POPULAR_NAMES_BLOB)).ok()?;
            String::from_utf8(decoded).ok()
        })
        .as_deref()
        .unwrap_or_default()
}

fn auto_prune_once() {
    AUTO_PRUNED.get_or_init(|| {
        if let Some(dir) = primer_cache_dir() {
            auto_prune(&dir);
        }
    });
}

fn auto_prune(dir: &Path) {
    if !random_byte().is_multiple_of(AUTO_PRUNE_DENOMINATOR) {
        return;
    }
    if let Err(e) = prune_old(dir, PRUNE_AGE, false, Some(AUTO_PRUNE_COOLDOWN)) {
        tracing::debug!("failed to prune old primer cache files: {e}");
    }
}

pub fn prune_cache(dry_run: bool, age: Duration) -> std::io::Result<PruneStats> {
    let Some(dir) = primer_cache_dir() else {
        return Ok(PruneStats::default());
    };
    prune_old(&dir, age, dry_run, None)
}

fn prune_old(
    dir: &Path,
    age: Duration,
    dry_run: bool,
    sentinel_cooldown: Option<Duration>,
) -> std::io::Result<PruneStats> {
    let mut stats = PruneStats::default();
    std::fs::create_dir_all(dir)?;
    let sentinel = dir.join(".auto_prune");
    if let Some(cooldown) = sentinel_cooldown
        && let Ok(modified) = sentinel.metadata().and_then(|m| m.modified())
        && modified.elapsed().unwrap_or_default() < cooldown
    {
        return Ok(stats);
    }
    if sentinel_cooldown.is_some() {
        touch(&sentinel)?;
    }
    let entries = std::fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_primer_cache_file(name) {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.modified()?.elapsed().unwrap_or_default() > age {
            stats.files += 1;
            stats.bytes += metadata.len();
            if !dry_run {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(stats)
}

fn touch(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(b"\n")
}

fn is_primer_cache_file(name: &str) -> bool {
    name.starts_with(&format!("{PRIMER_FORMAT}-")) && name.ends_with(".rkyv")
}

fn random_byte() -> u8 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    (nanos as u8) ^ (std::process::id() as u8)
}

fn primer_cache_dir() -> Option<PathBuf> {
    // First-class config knob, read under the active embedder's brand
    // (`AUBE_CACHE_DIR` for standalone aube, `<BRAND>_CACHE_DIR` for an embedder
    // with its own `config_env_prefix`) via `config_env` — never the branded
    // `AUBE_*` form under such a host. A value that is not Unicode is ignored
    // here too: the `cacheDir` setting cannot read it, and the primer has to
    // stay beside the packument cache.
    if let Some(base) =
        aube_util::env::config_env("CACHE_DIR").and_then(|base| base.into_string().ok())
    {
        return Some(PathBuf::from(base).join("primer"));
    }
    // Active embedder's `cache_namespace` (standalone aube → "aube"), not a literal,
    // so the primer lands beside the packument cache in aube-store's `cache_dir`
    // rather than under an aube-named path in a host embedder's $XDG_CACHE.
    cache_base_dir().map(|p| p.join(aube_util::embedder().cache_namespace).join("primer"))
}

#[cfg(unix)]
fn cache_base_dir() -> Option<PathBuf> {
    aube_util::env::xdg_cache_home()
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
}

#[cfg(windows)]
fn cache_base_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_primer_loads() {
        let Some((name, _, _)) = PRIMER_INDEX.first() else {
            return;
        };
        assert!(super::get(name).is_some());
    }

    #[test]
    fn coverage_stamp_is_the_newest_packument_modification() {
        let modified: Vec<String> = PRIMER_INDEX
            .iter()
            .filter_map(|(name, _, _)| super::get(name)?.packument.modified)
            .collect();
        let Some(stamp) = NEWEST_MODIFIED else {
            // Every timestamp the registry writes is 24 bytes long.
            assert!(modified.iter().all(|modified| modified.len() != 24));
            return;
        };
        assert!(modified.iter().any(|modified| modified == stamp));
        assert!(
            modified
                .iter()
                .filter(|modified| modified.len() == 24)
                .all(|modified| modified.as_str() <= stamp)
        );
        assert!(covers_cutoff(stamp));
        assert!(!covers_cutoff("9999-12-31T23:59:59.999Z"));
    }

    /// The resolver refuses a seed without publish times while a policy
    /// reads them, so a primer built from abbreviated documents would
    /// never answer a default install.
    #[test]
    fn bundled_primer_carries_publish_times() {
        for (name, _, _) in PRIMER_INDEX {
            let seed = super::get(name).expect("primer hit");
            assert!(
                seed.has_publish_times(),
                "{name} lacks publish times; was the primer built from abbreviated documents?"
            );
        }
    }

    /// Anchors span each package's whole history, the kept releases
    /// included, so trust evidence on a kept release implies an anchor of
    /// its rank published no later than it. Holds for every valid primer,
    /// including one whose packages carry no evidence at all, and fails for
    /// a generator that drops anchors.
    #[test]
    fn bundled_primer_anchors_cover_kept_evidence() {
        for (name, _, _) in PRIMER_INDEX {
            let seed = super::get(name).expect("primer hit");
            let anchors = seed.trust_anchors();
            // Every stable release is also a release.
            for (all, stable) in anchors.all.iter().zip(&anchors.stable) {
                if let Some(stable) = stable {
                    let all = all.as_ref().expect("a stable anchor implies one overall");
                    assert!(all.published_at <= stable.published_at, "{name}");
                }
            }
            let packument = seed.packument();
            for (version, meta) in &packument.versions {
                let Some(evidence) = crate::trust::evidence_for(meta) else {
                    continue;
                };
                let Some(published_at) = packument.time.get(version) else {
                    continue;
                };
                let rank = usize::from(evidence.rank()) - 1;
                let stable = aube_util::semver::Version::parse(version)
                    .is_ok_and(|parsed| parsed.pre_release.is_empty());
                let mut lists = vec![("all", &anchors.all)];
                if stable {
                    lists.push(("stable", &anchors.stable));
                }
                for (kind, list) in lists {
                    let anchor = list[rank].as_ref().unwrap_or_else(|| {
                        panic!("{name}@{version} carries {evidence:?} but no {kind} anchor")
                    });
                    assert!(
                        anchor.published_at.as_str() <= published_at.as_str(),
                        "{name}@{version}: {kind} anchor {} is later",
                        anchor.version
                    );
                }
            }
        }
    }

    #[test]
    fn seed_publish_times_require_every_release() {
        let seed = |versions: serde_json::Value| -> Seed {
            serde_json::from_value(serde_json::json!({"p": {"n": "demo", "v": versions}})).unwrap()
        };
        assert!(
            seed(serde_json::json!([
                {"v": "1.0.0", "t": "2024-01-01T00:00:00.000Z"},
                {"v": "1.1.0", "t": "2024-02-01T00:00:00.000Z"}
            ]))
            .has_publish_times()
        );
        assert!(
            !seed(serde_json::json!([
                {"v": "1.0.0", "t": "2024-01-01T00:00:00.000Z"},
                {"v": "1.1.0"}
            ]))
            .has_publish_times()
        );
        assert!(!seed(serde_json::json!([{"v": "1.0.0"}])).has_publish_times());
    }

    #[test]
    fn seed_carries_staged_publish_and_trusted_publisher_evidence() {
        let seed: Seed = serde_json::from_value(serde_json::json!({"p": {"n": "demo", "v": [
            {"v": "1.0.0", "t": "2024-01-01T00:00:00.000Z", "m": {"ap": true, "dt": {"a": true}}},
            {"v": "1.1.0", "t": "2024-02-01T00:00:00.000Z", "m": {"u": true, "dt": {"a": true}}},
            {"v": "1.2.0", "t": "2024-03-01T00:00:00.000Z", "m": {"dt": {"a": true}}}
        ]}}))
        .unwrap();
        let packument = seed.packument();
        let evidence = |version: &str| crate::trust::evidence_for(&packument.versions[version]);
        assert_eq!(
            evidence("1.0.0"),
            Some(crate::trust::TrustEvidence::StagedPublish)
        );
        assert_eq!(
            evidence("1.1.0"),
            Some(crate::trust::TrustEvidence::TrustedPublisher)
        );
        assert_eq!(
            evidence("1.2.0"),
            Some(crate::trust::TrustEvidence::Provenance)
        );
    }

    fn seed(modified: Option<&str>, published: [Option<&str>; 2]) -> Seed {
        let versions: Vec<_> = ["1.0.0", "1.1.0"]
            .into_iter()
            .zip(published)
            .map(|(version, published)| serde_json::json!({"v": version, "t": published}))
            .collect();
        serde_json::from_value(serde_json::json!({
            "p": {"n": "foo", "m": modified, "v": versions}
        }))
        .unwrap()
    }

    #[test]
    fn untimed_releases_answer_only_cutoffs_after_the_last_change() {
        let untimed = seed(Some("2026-12-16T13:00:00.000Z"), [None, None]);
        assert!(!untimed.has_publish_times());
        assert!(untimed.answers_cutoff("2026-12-16T13:00:00.000Z"));
        assert!(untimed.answers_cutoff("2026-12-17T00:00:00.000Z"));
        assert!(!untimed.answers_cutoff("2026-12-16T12:59:59.999Z"));
        // A last change the cutoff cannot be compared with proves nothing.
        assert!(!seed(None, [None, None]).answers_cutoff("2026-12-17T00:00:00.000Z"));
        assert!(!seed(Some("2026-12-16"), [None, None]).answers_cutoff("2026-12-17T00:00:00.000Z"));
    }

    #[test]
    fn timed_releases_answer_any_cutoff() {
        // The pick filters releases by their own publish times.
        let timed = seed(
            Some("2026-12-16T13:00:00.000Z"),
            [
                Some("2026-01-01T00:00:00.000Z"),
                Some("2026-12-16T13:00:00.000Z"),
            ],
        );
        assert!(timed.has_publish_times());
        assert!(timed.answers_cutoff("1970-01-01T00:00:00.000Z"));
        let partly = seed(
            Some("2026-12-16T13:00:00.000Z"),
            [Some("2026-01-01T00:00:00.000Z"), None],
        );
        assert!(!partly.has_publish_times());
        assert!(!partly.answers_cutoff("2026-12-01T00:00:00.000Z"));
    }

    #[test]
    fn bundled_popular_names_load() {
        let names = popular_package_names();
        if !PRIMER_INDEX.is_empty() {
            assert!(!names.is_empty());
        }
        assert!(names.lines().all(|name| !name.is_empty()));
    }

    #[test]
    fn bundled_primer_synthesizes_tarball_urls() {
        // The generator omits the tarball URL when it matches the
        // deterministic `{registry}/{name}/-/{unscoped}-{version}.tgz`
        // pattern. Verify the runtime fills it in correctly: every
        // dist must surface a tarball URL whose path segments match
        // the package name + version we asked for, so a synthesis bug
        // that drops or swaps either field can't pass silently.
        let Some((name, _, _)) = PRIMER_INDEX.first() else {
            return;
        };
        let packument = super::get(name).expect("primer hit").packument();
        let (version, meta) = packument
            .versions
            .iter()
            .find(|(_, v)| v.dist.is_some())
            .expect("packument has at least one version with dist metadata");
        let dist = meta.dist.as_ref().unwrap();
        assert!(
            dist.tarball.starts_with("https://"),
            "tarball: {}",
            dist.tarball
        );
        assert!(dist.tarball.ends_with(".tgz"), "tarball: {}", dist.tarball);
        assert!(
            dist.tarball.contains(*name),
            "tarball {} missing package name {name}",
            dist.tarball,
        );
        assert!(
            dist.tarball.contains(version),
            "tarball {} missing version {version}",
            dist.tarball,
        );
    }

    #[test]
    fn bundled_primer_carries_registry_shasums() {
        let Some((name, _, _)) = PRIMER_INDEX.first() else {
            return;
        };
        let packument = super::get(name).expect("primer hit").packument();
        for (version, meta) in &packument.versions {
            let Some(dist) = meta.dist.as_ref() else {
                continue;
            };
            let shasum = dist
                .shasum
                .as_deref()
                .unwrap_or_else(|| panic!("{name}@{version} lost its dist.shasum"));
            assert!(
                shasum.len() == 40 && shasum.bytes().all(|b| b.is_ascii_hexdigit()),
                "{name}@{version} shasum: {shasum}"
            );
        }
    }

    #[test]
    fn primer_dist_returns_its_shasum() {
        let seed: PrimerDist = serde_json::from_str(
            r#"{"i":"sha512-abc","s":"0123456789abcdef0123456789abcdef01234567"}"#,
        )
        .unwrap();
        let dist = seed.to_dist("foo", "1.0.0");
        assert_eq!(
            dist.shasum.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        let legacy: PrimerDist = serde_json::from_str(r#"{"i":"sha512-abc"}"#).unwrap();
        assert_eq!(legacy.to_dist("foo", "1.0.0").shasum, None);
    }

    #[test]
    fn deterministic_tarball_url_handles_scoped_names() {
        assert_eq!(
            deterministic_tarball_url("react", "18.2.0"),
            "https://registry.npmjs.org/react/-/react-18.2.0.tgz"
        );
        assert_eq!(
            deterministic_tarball_url("@types/node", "20.10.0"),
            "https://registry.npmjs.org/@types/node/-/node-20.10.0.tgz"
        );
    }

    #[test]
    fn primer_cache_file_match_is_narrow() {
        assert!(is_primer_cache_file("rkyv-v1-abc.rkyv"));
        assert!(!is_primer_cache_file(".auto_prune"));
        assert!(!is_primer_cache_file("rkyv-v1-abc.tmp"));
        assert!(!is_primer_cache_file("other-v1-abc.rkyv"));
    }

    #[test]
    fn prune_removes_old_extracted_primer_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(dir.join("rkyv-v1-old-0-old.rkyv"), "{}").unwrap();
        std::fs::write(dir.join("packument.json"), "{}").unwrap();
        let stats = prune_old(dir, Duration::from_secs(0), false, None).unwrap();
        assert_eq!(stats.files, 1);
        assert!(!dir.join("rkyv-v1-old-0-old.rkyv").exists());
        assert!(dir.join("packument.json").exists());
    }

    #[test]
    fn prune_sentinel_uses_own_cooldown() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let primer_file = dir.join("rkyv-v1-old-0-old.rkyv");
        std::fs::write(&primer_file, "{}").unwrap();
        touch(&dir.join(".auto_prune")).unwrap();

        let stats = prune_old(
            dir,
            Duration::from_secs(0),
            false,
            Some(Duration::from_secs(60)),
        )
        .unwrap();

        assert_eq!(stats.files, 0);
        assert!(primer_file.exists());
    }
}
