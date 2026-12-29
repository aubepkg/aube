use crate::{Error, FxHashMap, FxHashSet, Resolver};
use aube_registry::client::RegistryClient;
use aube_registry::{Packument, VersionTrustMetadata};
use aube_util::adaptive::AdaptiveLimit;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use tokio::task::JoinSet;

/// Bound synchronous cache reads and JSON parsing independently from registry
/// capacity. The permit moves into `spawn_blocking` so cancellation cannot
/// release it while the blocking task is still running.
static PACKUMENT_CACHE_IO: LazyLock<Arc<tokio::sync::Semaphore>> = LazyLock::new(|| {
    let concurrency = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 32));
    Arc::new(tokio::sync::Semaphore::new(concurrency))
});

/// Spawns and tracks in-flight packument fetches.
///
/// Owns the `JoinSet` of running fetch tasks plus the bookkeeping the
/// resolver needs to dedupe spawns (`active_fetches`) and to know
/// which packuments came from the bundled primer
/// (`primer_seeded_names`, so range misses against the primer's
/// capped history can trigger a live refetch before reporting
/// `ERR_AUBE_NO_MATCHING_VERSION`).
///
/// Pre-clones the immutable Resolver bits the spawn body needs so
/// `ensure_fetch` doesn't need a `&Resolver` borrow at call time —
/// keeping it compatible with the BFS loop's `&mut self.resolver.cache`
/// access pattern.
pub(super) struct FetchScheduler {
    in_flight: JoinSet<(FetchKey, Result<FetchResult, Error>)>,
    active_fetches: FxHashSet<FetchKey>,
    task_keys: FxHashMap<tokio::task::Id, FetchKey>,
    primer_seeded_names: FxHashSet<String>,
    primer_inventories: crate::primer::InventoryCache,
    sem: Arc<AdaptiveLimit>,
    client: Arc<RegistryClient>,
    cache_dir: Option<PathBuf>,
    full_cache_dir: Option<PathBuf>,
    mra_exclude: crate::trust::PackageVersionPolicy,
    force_metadata_primer: bool,
    needs_time: bool,
    primer_answers_miss: PrimerMissGate,
    /// Time-based resolution reads the publish times of the releases it
    /// picks, so a primer entry without them cannot answer for it.
    needs_publish_times: bool,
    /// `trustPolicy=no-downgrade` compares an exact optional release with the
    /// registry's history, which the primer does not carry.
    trust_needs_history: bool,
}

/// Whether resolution reads publish times: `resolution-mode=time-based`,
/// `minimumReleaseAge`, or `trustPolicy=no-downgrade`. True even when the
/// registry's abbreviated document carries `time`, so this, not
/// `needs_time`, decides whether metadata without publish times may answer.
pub(super) fn policy_reads_publish_times(resolver: &Resolver) -> bool {
    resolver.resolution_mode == crate::ResolutionMode::TimeBased
        || resolver.minimum_release_age.is_some()
        || resolver.dependency_policy.trust_policy == crate::TrustPolicy::NoDowngrade
}

pub(super) type TrustHistory = std::collections::BTreeMap<String, VersionTrustMetadata>;
pub(super) type FetchResult = (
    String,
    aube_registry::ResolutionPackument,
    FetchSource,
    Option<TrustHistory>,
);
pub(super) type FetchOutcome =
    Option<Result<(FetchKey, Result<FetchResult, Error>), tokio::task::JoinError>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum FetchKey {
    Full(String),
    Exact(String, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchSource {
    Disk,
    Primer,
    Network,
    Exact,
    /// One locked release's metadata, read from a local copy that may be too
    /// stale to resolve ranges against. Never enters the resolver cache.
    LockedDeclarations,
}

impl FetchSource {
    pub(super) fn is_disk(self) -> bool {
        matches!(self, Self::Disk)
    }

    /// Whether a document from this source may be the primer's partial one.
    /// `None` for a source that never replaces a whole document.
    pub(super) fn partial_document(self) -> Option<bool> {
        match self {
            Self::Primer => Some(true),
            Self::Disk | Self::Network => Some(false),
            Self::Exact | Self::LockedDeclarations => None,
        }
    }
}

impl FetchScheduler {
    pub(super) fn new(resolver: &Resolver, sem: Arc<AdaptiveLimit>, needs_time: bool) -> Self {
        let cache_root = if needs_time {
            resolver.packument_full_cache_dir.clone()
        } else {
            resolver.packument_cache_dir.clone()
        };
        Self {
            in_flight: JoinSet::new(),
            active_fetches: FxHashSet::default(),
            task_keys: FxHashMap::default(),
            primer_seeded_names: FxHashSet::default(),
            primer_inventories: resolver.primer_inventories.clone(),
            sem,
            client: resolver.client.clone(),
            cache_dir: resolver.packument_cache_dir.clone(),
            full_cache_dir: resolver.packument_full_cache_dir.clone(),
            mra_exclude: resolver
                .minimum_release_age
                .as_ref()
                .map(|m| m.exclude.clone())
                .unwrap_or_else(crate::trust::PackageVersionPolicy::empty),
            force_metadata_primer: resolver.force_metadata_primer,
            needs_time,
            primer_answers_miss: PrimerMissGate {
                // `--prefer-offline` and `--offline` take local metadata over
                // the registry's, and the primer is local metadata. They leave
                // a cold cache unclaimed for the next online resolve.
                prefers_local: resolver.client.network_mode() != aube_registry::NetworkMode::Online,
                cache_root,
                cold: Arc::default(),
            },
            needs_publish_times: resolver.resolution_mode == crate::ResolutionMode::TimeBased,
            trust_needs_history: resolver.dependency_policy.trust_policy
                == crate::TrustPolicy::NoDowngrade,
        }
    }

    fn fetch_inputs(
        &self,
        name: &str,
        range: Option<&str>,
        published_by: Option<&str>,
        force_refresh: bool,
    ) -> FetchInputs {
        // Only a name-only exclude lets us skip the cutoff sight-unseen;
        // a version-specific rule still needs publish times to tell which
        // versions are exempt, so it falls through to the cutoff check.
        let cutoff = published_by.filter(|_| !self.mra_exclude.matches_name_only(name));
        // Any exclude rule naming the package, version-specific included,
        // can admit a release newer than the primer, so only the registry
        // can answer for it.
        let primer_answers_cutoff = !self.mra_exclude.names_package(name)
            && published_by.is_some_and(crate::primer::covers_cutoff);
        FetchInputs {
            name: name.to_string(),
            client: self.client.clone(),
            cache_dir: self.cache_dir.clone(),
            full_cache_dir: self.full_cache_dir.clone(),
            primer_covers_cutoff: cutoff.is_none_or(crate::primer::covers_cutoff),
            primer_answers_cutoff,
            primer_answers_miss: self.primer_answers_miss.clone(),
            cutoff: cutoff.map(str::to_owned),
            needs_publish_times: self.needs_publish_times,
            trust_needs_history: self.trust_needs_history,
            force_metadata_primer: self.force_metadata_primer,
            sem: self.sem.clone(),
            needs_time: self.needs_time,
            force_refresh,
            primer_range: range.map(str::to_owned),
            primer_inventories: self.primer_inventories.clone(),
        }
    }

    pub(super) fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Whether an exact request for any version of `name` is still running.
    /// A successful exact response can supersede a retained full-fetch error
    /// by proving the package is reachable and requiring a fresh full fetch.
    pub(super) fn has_active_exact_fetch(&self, name: &str) -> bool {
        self.active_fetches
            .iter()
            .any(|key| matches!(key, FetchKey::Exact(active_name, _) if active_name == name))
    }

    /// Spawn a full fetch for `name` unless one was already scheduled.
    ///
    /// `range` is the range the fetch is for, when it is a plain semver
    /// range or dist-tag. The bundled primer answers the fetch only if some
    /// release it holds satisfies that range.
    ///
    /// The caller is responsible for the resolver-cache gate — passing
    /// a name that's already in the cache wastes a spawn but is
    /// otherwise harmless.
    pub(super) fn ensure_fetch(
        &mut self,
        name: &str,
        range: Option<&str>,
        published_by: Option<&str>,
        force_refresh: bool,
    ) {
        let key = FetchKey::Full(name.to_string());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.fetch_inputs(name, range, published_by, force_refresh);
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            inputs.primer_answers_miss.settle().await;
            let result = fetch_one_packument(inputs, true, None).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Fetch an exact optional dependency without retaining every historical
    /// version's dependency metadata. The full document is decoded into its
    /// publish-time/trust subset so policy checks keep their semantics.
    pub(super) fn ensure_exact_optional_fetch(
        &mut self,
        name: &str,
        version: &str,
        published_by: Option<&str>,
        force_refresh: bool,
    ) {
        let key = FetchKey::Exact(name.to_string(), version.to_string());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.fetch_inputs(name, None, published_by, force_refresh);
        let version = version.to_string();
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            inputs.primer_answers_miss.settle().await;
            let result = fetch_exact_optional_packument(inputs, version).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Read the dependency declarations of a release the lockfile already
    /// selects. Shares the exact-fetch key, so it dedupes with
    /// [`Self::ensure_exact_optional_fetch`] for the same release.
    pub(super) fn ensure_locked_declarations_fetch(
        &mut self,
        name: &str,
        version: &str,
        published_by: Option<&str>,
    ) {
        let key = FetchKey::Exact(name.to_string(), version.to_string());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.fetch_inputs(name, None, published_by, false);
        let version = version.to_string();
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            inputs.primer_answers_miss.settle().await;
            let result = fetch_locked_declarations(inputs, version).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Wait for the next in-flight fetch to complete.
    pub(super) async fn join_next(&mut self) -> FetchOutcome {
        match self.in_flight.join_next_with_id().await {
            Some(Ok((id, outcome))) => {
                self.task_keys.remove(&id);
                self.active_fetches.remove(&outcome.0);
                Some(Ok(outcome))
            }
            Some(Err(error)) => {
                if let Some(key) = self.task_keys.remove(&error.id()) {
                    self.active_fetches.remove(&key);
                }
                Some(Err(error))
            }
            None => None,
        }
    }

    pub(super) fn note_primer_seeded(&mut self, name: String) {
        self.primer_seeded_names.insert(name);
    }

    /// Whether the cached packument for `name` is still the primer's answer.
    pub(super) fn is_primer_seeded(&self, name: &str) -> bool {
        self.primer_seeded_names.contains(name)
    }

    /// Returns true if `name` was marked as primer-seeded, removing it.
    pub(super) fn take_primer_seeded(&mut self, name: &str) -> bool {
        self.primer_seeded_names.remove(name)
    }

    pub(super) async fn drain(&mut self) {
        while self.join_next().await.is_some() {}
    }
}

/// Inputs the packument-fetch task needs once it's spawned.
///
/// All fields are owned/`Arc`-cloned so the future can be moved into
/// the resolver's `JoinSet` without borrowing the outer scope.
#[derive(Clone)]
struct FetchInputs {
    name: String,
    client: Arc<RegistryClient>,
    cache_dir: Option<PathBuf>,
    full_cache_dir: Option<PathBuf>,
    /// Precomputed from the resolver's `minimum_release_age` exclude
    /// list and `published_by` cutoff — if false, the primer is
    /// bypassed even when it would otherwise be eligible.
    primer_covers_cutoff: bool,
    /// The primer holds every release published before the
    /// `minimumReleaseAge` cutoff, so the registry cannot answer a range
    /// differently. Without a cutoff the primer is only a cold-start answer:
    /// newer releases exist, and a later install must ask the registry.
    primer_answers_cutoff: bool,
    /// Whether the primer may answer a cache miss without answering the
    /// cutoff. See [`PrimerMissGate`].
    primer_answers_miss: PrimerMissGate,
    /// The `minimumReleaseAge` cutoff picks from this packument answer to,
    /// unless the package is exempt by name.
    cutoff: Option<String>,
    /// See [`FetchScheduler::needs_publish_times`].
    needs_publish_times: bool,
    /// See [`FetchScheduler::trust_needs_history`].
    trust_needs_history: bool,
    /// `force_metadata_primer` from the resolver: when true, use the
    /// primer even for non-default registries (and rewrite tarball URLs
    /// to the active registry).
    force_metadata_primer: bool,
    sem: Arc<AdaptiveLimit>,
    /// True when the caller needs the packument's `time:` map and
    /// must therefore use the full-packument path.
    needs_time: bool,
    /// Ignore an apparently fresh full-packument disk entry because a newer
    /// compact response proved that it is incomplete.
    force_refresh: bool,
    /// The range this fetch was spawned for. The primer keeps only some of
    /// each package's releases, so it can lack the one a range picks
    /// (`next@15.0.3` behind canaries, `<17.0.6` between two carried
    /// releases). Answering from it anyway sends the resolver back for the
    /// full document one package at a time, so such a fetch goes to the
    /// registry instead.
    primer_range: Option<String>,
    /// The resolver's release lists of primer packages.
    primer_inventories: crate::primer::InventoryCache,
}

/// Reuse the authoritative full cache for both ranges and exact optionals.
async fn fetch_cached_resolution(
    inputs: &FetchInputs,
) -> Result<Option<aube_registry::client::CachedResolutionPackumentLookup>, Error> {
    if !inputs.needs_time || inputs.force_refresh {
        return Ok(None);
    }
    let Some(dir) = inputs.full_cache_dir.clone() else {
        return Ok(None);
    };
    let permit = Arc::clone(&PACKUMENT_CACHE_IO)
        .acquire_owned()
        .await
        .map_err(|e| Error::Registry(inputs.name.clone(), e.to_string()))?;
    let client = Arc::clone(&inputs.client);
    let name = inputs.name.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        Some(client.cached_resolution_packument(&name, &dir))
    })
    .await
    .map_err(|e| Error::Registry(inputs.name.clone(), e.to_string()))
}

/// Body of the per-packument fetch task spawned by the resolver.
///
/// Returns the result source so callers can distinguish incomplete local
/// metadata from a live registry response.
async fn fetch_one_packument(
    mut inputs: FetchInputs,
    allow_primer: bool,
    required_version: Option<&str>,
) -> Result<FetchResult, Error> {
    let _diag_span =
        aube_util::diag::Span::new(aube_util::diag::Category::Resolver, "packument_fetch")
            .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(&inputs.name)));
    let _diag_inflight = aube_util::diag::inflight(aube_util::diag::Slot::Pack);
    let requested_refresh = inputs.force_refresh;
    let mut selective = fetch_cached_resolution(&inputs).await?;
    if let Some(version) = required_version
        && let Some(lookup) = selective.as_ref()
        && lookup
            .packument
            .as_ref()
            .map(|packument| packument.versions.contains_key(version))
            .or_else(|| lookup.revalidation.contains_version(version))
            == Some(false)
    {
        // Do not send a validator for an inventory already known to lack the
        // requested version: a 304 would only re-confirm that inventory.
        inputs.force_refresh = true;
        selective = None;
    }
    if let Some(indexed) = selective
        .as_mut()
        .and_then(|lookup| lookup.packument.take())
    {
        aube_util::diag::instant_lazy(
            aube_util::diag::Category::Resolver,
            "packument_disk_hit",
            || {
                format!(
                    r#"{{"name":{},"versions":{}}}"#,
                    aube_util::diag::jstr(&inputs.name),
                    indexed.versions.len()
                )
            },
        );
        return Ok((inputs.name, indexed, FetchSource::Disk, None));
    }
    let mut primer_inputs = inputs.clone();
    // An incomplete inventory needs a live refresh, but must not disable an
    // otherwise eligible offline fallback. Explicit refresh requests still do.
    primer_inputs.force_refresh = requested_refresh;
    let FetchInputs {
        name,
        client,
        cache_dir,
        full_cache_dir,
        sem,
        needs_time,
        force_refresh,
        ..
    } = inputs;
    let cache_lookup_dir = if needs_time {
        full_cache_dir.clone()
    } else {
        cache_dir.clone()
    };
    let mut cached = if force_refresh && needs_time {
        // Bypass validators without deleting usable versions if the request fails.
        Default::default()
    } else if let Some(lookup) = selective {
        lookup.revalidation
    } else if let Some(cache_lookup_dir) = cache_lookup_dir {
        let cache_io_permit = Arc::clone(&PACKUMENT_CACHE_IO)
            .acquire_owned()
            .await
            .map_err(|e| Error::Registry(name.clone(), e.to_string()))?;
        let lookup_client = Arc::clone(&client);
        let lookup_name = name.clone();
        tokio::task::spawn_blocking(move || {
            let _cache_io_permit = cache_io_permit;
            if needs_time {
                lookup_client.cached_full_packument_lookup(&lookup_name, &cache_lookup_dir)
            } else {
                lookup_client.cached_packument_lookup(&lookup_name, &cache_lookup_dir)
            }
        })
        .await
        .map_err(|e| Error::Registry(name.clone(), format!("packument cache lookup: {e}")))?
    } else {
        Default::default()
    };
    if let Some(packument) = cached.packument.take() {
        aube_util::diag::instant_lazy(
            aube_util::diag::Category::Resolver,
            "packument_disk_hit",
            || {
                format!(
                    r#"{{"name":{},"versions":{}}}"#,
                    aube_util::diag::jstr(&name),
                    packument.versions.len()
                )
            },
        );
        return Ok((name, packument.into(), FetchSource::Disk, None));
    }
    // The primer answers a miss when the registry could not answer
    // differently, and otherwise only where it stands in for metadata aube
    // has not fetched yet. It never writes to the disk cache, so a later
    // install asks this question again.
    let primer_eligible = allow_primer && !force_refresh && !cached.stale && {
        // Claim a cold cache even when the cutoff decides, so the next
        // resolve is not cold just because the primer answered everything.
        let answers_miss = primer_inputs.primer_answers_miss.allows().await;
        primer_inputs.primer_answers_cutoff || answers_miss
    };
    if primer_eligible && let Some(fetched) = fetch_primer(&primer_inputs, None) {
        return Ok(fetched);
    }
    let primer_fallback = required_version.is_some() && !cached.stale;
    // The adaptive limit models registry capacity. Local metadata does not
    // consume that capacity and must not queue behind slow HTTP requests.
    let permit_wait = std::time::Instant::now();
    let permit = sem.acquire().await;
    let permit_wait_ms = permit_wait.elapsed();
    if permit_wait_ms.as_millis() > 1 {
        aube_util::diag::event_lazy(
            aube_util::diag::Category::Resolver,
            "packument_permit_wait",
            permit_wait_ms,
            || format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(&name)),
        );
    }
    aube_util::diag::attribute_wait(aube_util::diag::Slot::Pack, &name, permit_wait_ms);
    let _holder_guard = aube_util::diag::register_holder(aube_util::diag::Slot::Pack, &name);
    let fetch_outcome = if needs_time {
        match full_cache_dir.as_ref() {
            Some(dir) if force_refresh => {
                client
                    .refresh_resolution_packument(
                        &name,
                        dir,
                        if requested_refresh {
                            None
                        } else {
                            required_version
                        },
                    )
                    .await
            }
            Some(dir) => {
                client
                    .fetch_resolution_packument_after_lookup(&name, dir, cached)
                    .await
            }
            None => client
                .fetch_packument_with_time(&name)
                .await
                .map(Into::into),
        }
    } else if let Some(ref dir) = cache_dir {
        client
            .fetch_packument_cached_after_lookup(&name, dir, cached)
            .await
            .map(Into::into)
    } else {
        client.fetch_packument(&name).await.map(Into::into)
    };
    let packument = match fetch_outcome {
        Ok(p) => {
            permit.record_success();
            p
        }
        Err(e) => {
            if e.is_throttle() {
                permit.record_throttle();
            } else {
                permit.record_cancelled();
            }
            if primer_fallback && let Some(fetched) = fetch_primer(&primer_inputs, required_version)
            {
                return Ok(fetched);
            }
            // Other ranges share this fetch, and the primer may satisfy them.
            // Answer as it would have without this fetch's range: a range it
            // cannot satisfy still takes the resolver's refetch on no match.
            if primer_eligible && primer_inputs.primer_range.is_some() {
                let mut any_range = primer_inputs.clone();
                any_range.primer_range = None;
                if let Some(fetched) = fetch_primer(&any_range, None) {
                    return Ok(fetched);
                }
            }
            return Err(Error::Registry(name.clone(), e.to_string()));
        }
    };
    aube_util::diag::instant_lazy(
        aube_util::diag::Category::Resolver,
        "packument_network_hit",
        || {
            format!(
                r#"{{"name":{},"versions":{}}}"#,
                aube_util::diag::jstr(&name),
                packument.versions.len()
            )
        },
    );
    Ok((name, packument, FetchSource::Network, None))
}

/// Whether the primer may answer a cache miss it cannot answer by the
/// `minimumReleaseAge` cutoff: the network mode prefers local metadata, or the
/// resolve started from an empty packument cache. The cache check runs once
/// per resolve on the blocking pool. Every fetch task settles it before doing
/// anything else, so no write from this resolve can make its own cache look
/// warm.
#[derive(Clone)]
struct PrimerMissGate {
    prefers_local: bool,
    cache_root: Option<PathBuf>,
    cold: Arc<tokio::sync::OnceCell<bool>>,
}

impl PrimerMissGate {
    async fn settle(&self) {
        self.allows().await;
    }

    async fn allows(&self) -> bool {
        if self.prefers_local {
            return true;
        }
        *self
            .cold
            .get_or_init(|| async {
                let cache_root = self.cache_root.clone();
                // A failed check is not cold: the registry answers instead.
                tokio::task::spawn_blocking(move || {
                    claim_cold_packument_cache(cache_root.as_deref())
                })
                .await
                .unwrap_or(false)
            })
            .await
    }
}

/// Whether a resolve reading `cache_root` starts cold: the cache holds no
/// packument yet (or none is configured). Leaves a marker so only the first
/// resolve into an empty cache counts as cold, even when the primer answered
/// every package and nothing else was written. A cache that cannot take the
/// marker is not cold: every later resolve would find it empty again.
fn claim_cold_packument_cache(cache_root: Option<&std::path::Path>) -> bool {
    let Some(dir) = cache_root else {
        return true;
    };
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return false;
    }
    match std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(PRIMER_COLD_START_MARKER), b""))
    {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!(
                "failed to mark packument cache {} as used: {e}",
                dir.display()
            );
            false
        }
    }
}

/// Not a `.json` file, so cache listing and lookups never read it.
const PRIMER_COLD_START_MARKER: &str = ".primer-cold-start";

fn fetch_primer(inputs: &FetchInputs, required_version: Option<&str>) -> Option<FetchResult> {
    let FetchInputs {
        name,
        client,
        primer_covers_cutoff,
        cutoff,
        needs_publish_times,
        trust_needs_history,
        force_metadata_primer,
        force_refresh,
        ..
    } = inputs;
    if !*force_refresh
        && (*force_metadata_primer || client.uses_default_npm_registry_for(name))
        && *primer_covers_cutoff
        && let Some(seed) = crate::primer::get(name)
        && cutoff
            .as_deref()
            .is_none_or(|cutoff| seed.answers_cutoff(cutoff))
        && (!*needs_publish_times || seed.has_publish_times())
        // `no-downgrade` compares a pick with every earlier release's
        // evidence by publish time; without times it would be skipped.
        && (!*trust_needs_history || seed.has_publish_times())
    {
        let mut packument = seed.packument();
        if required_version.is_some_and(|version| !packument.versions.contains_key(version)) {
            return None;
        }
        let inventory = seed.inventory();
        if inputs
            .primer_range
            .as_deref()
            .is_some_and(|range| !primer_answers(&packument, inventory.as_ref(), range))
        {
            return None;
        }
        inputs.primer_inventories.insert(name, inventory);
        if *force_metadata_primer {
            for version in packument.versions.values_mut() {
                let tarball = client.tarball_url(&version.name, &version.version);
                version.dist = version.dist.take().map(|mut dist| {
                    dist.tarball = tarball;
                    dist
                });
            }
        }
        aube_util::diag::instant_lazy(
            aube_util::diag::Category::Resolver,
            "packument_primer_hit",
            || {
                format!(
                    r#"{{"name":{},"versions":{}}}"#,
                    aube_util::diag::jstr(name),
                    packument.versions.len()
                )
            },
        );
        return Some((name.clone(), packument.into(), FetchSource::Primer, None));
    }
    None
}

/// Whether the primer's `packument` gives the registry's answer for `range`,
/// a semver range or dist-tag, ignoring the age cutoff. With the package's
/// full release list, the pick over that list must be a release `packument`
/// carries: the primer keeps only some releases, and a carried one that
/// satisfies the range (`16.18.126` for `<17.0.6`) is not necessarily the
/// one the registry's document gives (`17.0.5`).
fn primer_answers(
    packument: &Packument,
    inventory: Option<&crate::primer::Inventory>,
    range: &str,
) -> bool {
    let Some(inventory) = inventory else {
        return satisfies_range(packument, range);
    };
    matches!(
        crate::semver_util::pick_version_key(
            inventory.index(),
            range,
            None,
            false,
            None,
            None,
            false,
            |_, _| false,
        ),
        crate::semver_util::VersionPick::Found(version) if packument.versions.contains_key(version)
    )
}

/// Whether some release in `packument` satisfies `range`, a semver range or
/// dist-tag, ignoring the age cutoff.
fn satisfies_range(packument: &Packument, range: &str) -> bool {
    let index = crate::semver_util::VersionIndex {
        versions: &packument.versions,
        dist_tags: &packument.dist_tags,
        time: &packument.time,
    };
    crate::semver_util::pick_version_key(index, range, None, false, None, None, false, |_, _| false)
        != crate::semver_util::VersionPick::NoMatch
}

async fn fetch_exact_optional_packument(
    inputs: FetchInputs,
    version: String,
) -> Result<FetchResult, Error> {
    if inputs.needs_time && inputs.full_cache_dir.is_some() {
        // Exact optional fetches already download the full document for trust
        // history. Reuse the canonical full cache and selective decoder so a
        // later install can use that response without another full download.
        // Offline there is nothing to download, so the primer may answer, under
        // the same publish-time checks as a range, unless the trust policy
        // needs the history only the registry has.
        let allow_primer = inputs.client.network_mode() != aube_registry::NetworkMode::Online
            && !inputs.trust_needs_history;
        return fetch_full_exact_optional(inputs, version, allow_primer).await;
    }
    let permit = inputs.sem.acquire().await;
    let name = inputs.name.clone();
    let fetched = inputs
        .client
        .fetch_exact_version_packument(&name, &version)
        .await;
    match fetched {
        Ok(exact) => {
            permit.record_success();
            let mut versions = std::collections::BTreeMap::new();
            versions.insert(version, exact.metadata);
            Ok((
                name.clone(),
                Packument {
                    name,
                    modified: None,
                    versions,
                    dist_tags: std::collections::BTreeMap::new(),
                    time: exact.history.time,
                }
                .into(),
                FetchSource::Exact,
                Some(exact.history.versions),
            ))
        }
        Err(err) => {
            tracing::debug!(
                "compact exact metadata fetch failed for optional dep {name}@{version}; falling back to full packument: {err}"
            );
            permit.record_cancelled();
            fetch_full_exact_optional(inputs, version, true).await
        }
    }
}

/// Dependency declarations for a release the lockfile already selects.
///
/// A published release never changes, so any local copy of it answers what
/// it declares: a cache entry past its freshness window, or the bundled
/// primer.
/// Only the version list can be out of date, and nothing here picks a
/// version. Without this, a warm `aube add` downloaded the whole packument
/// (39 MB for vite) of every locked package with a satisfied optional peer.
async fn fetch_locked_declarations(
    inputs: FetchInputs,
    version: String,
) -> Result<FetchResult, Error> {
    if let Some(metadata) = local_release_metadata(&inputs, &version).await? {
        aube_util::diag::instant_lazy(
            aube_util::diag::Category::Resolver,
            "packument_locked_declarations_local",
            || {
                format!(
                    r#"{{"name":{},"version":{}}}"#,
                    aube_util::diag::jstr(&inputs.name),
                    aube_util::diag::jstr(&version)
                )
            },
        );
        let mut versions = std::collections::BTreeMap::new();
        versions.insert(version, metadata);
        let name = inputs.name;
        return Ok((
            name.clone(),
            Packument {
                name,
                modified: None,
                versions,
                dist_tags: std::collections::BTreeMap::new(),
                time: std::collections::BTreeMap::new(),
            }
            .into(),
            FetchSource::LockedDeclarations,
            None,
        ));
    }
    fetch_exact_optional_packument(inputs, version).await
}

async fn local_release_metadata(
    inputs: &FetchInputs,
    version: &str,
) -> Result<Option<aube_registry::VersionMetadata>, Error> {
    let dir = if inputs.needs_time {
        inputs.full_cache_dir.clone()
    } else {
        inputs.cache_dir.clone()
    };
    if let Some(dir) = dir {
        let permit = Arc::clone(&PACKUMENT_CACHE_IO)
            .acquire_owned()
            .await
            .map_err(|e| Error::Registry(inputs.name.clone(), e.to_string()))?;
        let client = Arc::clone(&inputs.client);
        let name = inputs.name.clone();
        let wanted = version.to_string();
        let needs_time = inputs.needs_time;
        let cached = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if needs_time {
                client.cached_full_release_metadata(&name, &dir, &wanted)
            } else {
                client
                    .cached_packument_lookup(&name, &dir)
                    .version_metadata(&wanted)
                    .cloned()
            }
        })
        .await
        .map_err(|e| Error::Registry(inputs.name.clone(), e.to_string()))?;
        if cached.is_some() {
            return Ok(cached);
        }
    }
    // Nothing here picks a version, so the primer's missing publish times
    // cannot let a release past a cutoff.
    let declarations = FetchInputs {
        cutoff: None,
        needs_publish_times: false,
        trust_needs_history: false,
        ..inputs.clone()
    };
    Ok(fetch_primer(&declarations, Some(version))
        .and_then(|(_, packument, _, _)| packument.versions.get(version)?.metadata().ok().cloned()))
}

async fn fetch_full_exact_optional(
    inputs: FetchInputs,
    version: String,
    allow_primer: bool,
) -> Result<FetchResult, Error> {
    let mut refresh_inputs = inputs.clone();
    // Live exact fetches do not seed a capped primer. Preserve the existing
    // primer fallback when an uncached compact request has failed, though.
    let fetched = fetch_one_packument(inputs, allow_primer, Some(&version)).await?;
    if fetched.1.versions.contains_key(&version) {
        return Ok(fetched);
    }
    if !refresh_inputs.force_refresh && matches!(fetched.2, FetchSource::Disk | FetchSource::Primer)
    {
        // A primer fallback can still omit the requested version. A live
        // response is authoritative and must not trigger another download.
        refresh_inputs.force_refresh = true;
        let refreshed = fetch_one_packument(refresh_inputs, false, Some(&version)).await?;
        if refreshed.1.versions.contains_key(&version) {
            return Ok(refreshed);
        }
    }
    Err(Error::Registry(
        fetched.0,
        format!("version {version} is missing from the full packument"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve_registry_responses(
        bodies: Vec<Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let server = {
            let requests = Arc::clone(&requests);
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let request = requests.fetch_add(1, Ordering::Relaxed);
                    let body = bodies[request.min(bodies.len() - 1)].clone();
                    tokio::spawn(async move {
                        let mut buf = [0_u8; 2048];
                        let _ = socket.read(&mut buf).await;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        socket.write_all(&body).await.unwrap();
                    });
                }
            })
        };
        (registry, requests, server)
    }

    async fn serve_registry(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        serve_registry_responses(vec![body]).await
    }

    #[tokio::test]
    async fn exact_optional_uses_fresh_full_cache_without_network_capacity() {
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new("http://127.0.0.1:9"));
        let full: Packument = serde_json::from_value(serde_json::json!({
            "name":"cache-only-demo", "versions": {
                "1.0.0":{"name":"cache-only-demo","version":"1.0.0","dependencies":{"child":"^1"}},
                "2.0.0":{"name":"cache-only-demo","version":"2.0.0","deprecated":"old"}
            }, "time":{"1.0.0":"2024-01-01","2.0.0":"2024-02-01"}
        }))
        .unwrap();
        client.seed_full_packument_cache("cache-only-demo", cache.path(), &full, None, None, true);
        let limiter = AdaptiveLimit::new(1, 1, 1);
        let _held = limiter.acquire().await;
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, limiter, true);
        scheduler.ensure_exact_optional_fetch("cache-only-demo", "1.0.0", None, false);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), scheduler.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .1
            .unwrap();
        assert_eq!(result.2, FetchSource::Disk);
        assert!(result.3.is_none()); // Complete inventory, not an exact-only response.
        assert_eq!(result.1.versions.len(), 2);
        assert_eq!(
            result.1.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        assert_eq!(result.1.time, full.time);
    }

    #[tokio::test]
    async fn exact_optional_populates_the_full_cache_for_later_installs() {
        let cache = tempfile::tempdir().unwrap();
        let body = serde_json::json!({
            "name":"shared", "versions": {
                "1.0.0":{"name":"shared","version":"1.0.0","dependencies":{"child":"^1"}},
                "2.0.0":{"name":"shared","version":"2.0.0","_npmUser":{"approver":{"name":"approved"}}}
            }, "time":{"1.0.0":"2024-01-01","2.0.0":"2024-02-01"}
        });
        let (registry, requests, server) = serve_registry(serde_json::to_vec(&body).unwrap()).await;
        let client = Arc::new(RegistryClient::new(&registry));
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut first = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        first.ensure_exact_optional_fetch("shared", "1.0.0", None, false);
        let (_, result) = first.join_next().await.unwrap().unwrap();
        let (_, packument, source, history) = result.unwrap();
        assert_eq!(source, FetchSource::Network);
        assert!(history.is_none()); // The full inventory carries its own trust history.
        assert_eq!(packument.versions.len(), 2);
        assert!(
            packument.versions["2.0.0"]
                .trust_metadata()
                .npm_user
                .as_ref()
                .and_then(|u| u.approver.as_ref())
                .is_some()
        );
        assert_eq!(
            packument.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        // A separate resolver must reuse the disk response even while all
        // registry capacity is occupied. Request the other version to prove
        // that this is the canonical full cache, not an exact-version entry.
        let client = Arc::new(RegistryClient::new(&registry));
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let limiter = AdaptiveLimit::new(1, 1, 1);
        let _held = limiter.acquire().await;
        let mut second = FetchScheduler::new(&resolver, limiter, true);
        second.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
        let (_, result) =
            tokio::time::timeout(std::time::Duration::from_secs(2), second.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        let (_, packument, source, _) = result.unwrap();
        assert_eq!(source, FetchSource::Disk);
        assert_eq!(packument.versions.len(), 2);
        assert!(
            packument.versions["2.0.0"]
                .trust_metadata()
                .npm_user
                .as_ref()
                .and_then(|u| u.approver.as_ref())
                .is_some()
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn superseded_exact_cache_snapshot_can_retry_live() {
        let cache = tempfile::tempdir().unwrap();
        let exact =
            serde_json::json!({"name":"shared", "version":"1.0.0", "dependencies":{"fresh":"^2"}});
        let history = serde_json::json!({"name":"shared", "versions":{"1.0.0":exact.clone()}, "time":{"1.0.0":"2024-01-01"}});
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&history).unwrap()).await;
        let client = Arc::new(RegistryClient::new(&registry));
        let old = serde_json::from_value(serde_json::json!({"name":"shared", "versions":{"1.0.0":{"name":"shared","version":"1.0.0","dependencies":{"old":"^1"}}}})).unwrap();
        client.seed_full_packument_cache("shared", cache.path(), &old, None, None, true);
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch("shared", "1.0.0", None, true);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        let (_, packument, source, _) = result.unwrap();
        assert_eq!(source, FetchSource::Network);
        assert_eq!(
            packument.versions["1.0.0"].metadata().unwrap().dependencies["fresh"],
            "^2"
        );
        assert!(requests.load(Ordering::Relaxed) > 0);
        server.abort();
    }

    #[tokio::test]
    async fn malformed_selected_disk_metadata_is_invalidated_and_refetched() {
        let cache = tempfile::tempdir().unwrap();
        let bad = serde_json::json!({"name":"shared", "versions":{"1.0.0":{"name":"shared","version":"1.0.0","dependencies":42}}, "dist-tags":{"latest":"1.0.0"}});
        let good = serde_json::json!({"name":"shared", "versions":{"1.0.0":{"name":"shared","version":"1.0.0","dist":{"tarball":"https://example.com/shared.tgz"}}}, "dist-tags":{"latest":"1.0.0"}, "time":{"1.0.0":"2024-01-01T00:00:00.000Z"}});
        let (registry, requests, server) = serve_registry_responses(vec![
            serde_json::to_vec(&bad).unwrap(),
            serde_json::to_vec(&good).unwrap(),
        ])
        .await;
        let client = Arc::new(RegistryClient::new(&registry));
        // Raw JSON is cached before typed decoding rejects the first response.
        assert!(
            client
                .fetch_packument_with_time_cached("shared", cache.path())
                .await
                .is_err()
        );
        assert!(
            client
                .cached_resolution_packument("shared", cache.path())
                .packument
                .is_some()
        );
        let mut resolver =
            Resolver::new(client.clone()).with_packument_full_cache(cache.path().to_path_buf());
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert("shared".into(), "1.0.0".into());
        let graph = resolver.resolve(&manifest, None).await.unwrap();
        assert_eq!(graph.packages.len(), 1);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert!(
            client
                .cached_resolution_packument("shared", cache.path())
                .packument
                .unwrap()
                .versions["1.0.0"]
                .metadata()
                .is_ok()
        );
        server.abort();
    }

    #[tokio::test]
    async fn completed_full_fetch_can_force_refresh_a_fresh_disk_entry() {
        let Some(name) = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())
        else {
            return;
        };
        let stale = crate::primer::get(name).unwrap().packument();
        let Some(mut new_metadata) = stale.versions.values().next().cloned() else {
            return;
        };
        let new_version = "9999.0.0";
        new_metadata.version = new_version.to_string();
        let mut fresh = stale.clone();
        fresh.versions.insert(new_version.to_string(), new_metadata);
        let stale_len = stale.versions.len();
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&fresh).unwrap()).await;

        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        client.seed_full_packument_cache(name, cache.path(), &stale, None, None, true);
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_fetch(name, None, None, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, first, _, _))))) = scheduler.join_next().await
        else {
            panic!("cached full fetch did not complete");
        };
        assert_eq!(first.versions.len(), stale_len);
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        scheduler.ensure_fetch(name, None, None, true);
        let Some(Ok((FetchKey::Full(_), Ok((_, refreshed, _, _))))) = scheduler.join_next().await
        else {
            panic!("forced full refresh did not restart");
        };
        assert!(refreshed.versions.contains_key(new_version));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    fn packument_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(packument_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "json") {
                found.push(path);
            }
        }
        found
    }

    fn primer_test_package() -> Option<(&'static str, Packument)> {
        let name = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())?;
        Some((name, crate::primer::get(name)?.packument()))
    }

    async fn fetch_source(
        scheduler: &mut FetchScheduler,
        name: &str,
        cutoff: Option<&str>,
    ) -> FetchSource {
        scheduler.ensure_fetch(name, None, cutoff, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = scheduler.join_next().await
        else {
            panic!("full fetch of {name} did not complete");
        };
        source
    }

    fn primer_resolver(
        client: &Arc<RegistryClient>,
        cache: &std::path::Path,
        needs_time: bool,
    ) -> Resolver {
        let resolver = Resolver::new(Arc::clone(client)).with_force_metadata_primer(true);
        if needs_time {
            resolver.with_packument_full_cache(cache.to_path_buf())
        } else {
            resolver.with_packument_cache(cache.to_path_buf())
        }
    }

    /// The primer answers from the binary and writes nothing to the
    /// packument cache. Without a `minimumReleaseAge` cutoff it is only the
    /// cold-start answer, so the next resolve into the same cache asks the
    /// registry, even when the primer answered everything the first time.
    #[tokio::test]
    async fn primer_answers_a_cold_start_without_writing_a_seed() {
        let Some((name, primer)) = primer_test_package() else {
            return;
        };
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&primer).unwrap()).await;
        for needs_time in [true, false] {
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(RegistryClient::new(&registry));
            let resolver = primer_resolver(&client, cache.path(), needs_time);
            let before = requests.load(Ordering::Relaxed);

            let mut cold = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
            assert_eq!(
                fetch_source(&mut cold, name, None).await,
                FetchSource::Primer
            );
            assert!(
                packument_files(cache.path()).is_empty(),
                "primer seeded the cache"
            );
            assert_eq!(requests.load(Ordering::Relaxed), before);

            let mut warm = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
            assert_eq!(
                fetch_source(&mut warm, name, None).await,
                FetchSource::Network
            );
            assert_eq!(requests.load(Ordering::Relaxed), before + 1);
        }
        server.abort();
    }

    #[test]
    fn cold_cache_claim_needs_the_marker() {
        let cache = tempfile::tempdir().unwrap();
        let dir = cache.path().join("packuments");
        assert!(claim_cold_packument_cache(Some(&dir)));
        assert!(dir.join(PRIMER_COLD_START_MARKER).exists());
        assert!(!claim_cold_packument_cache(Some(&dir)));
        assert!(claim_cold_packument_cache(None));

        // A path the marker can't be written under is warm, not cold forever.
        let blocker = cache.path().join("not-a-dir");
        std::fs::write(&blocker, b"").unwrap();
        assert!(!claim_cold_packument_cache(Some(
            &blocker.join("packuments")
        )));
    }

    /// The cold-start decision belongs to the resolve, not to the moment the
    /// primer is first consulted: an exact optional fetch that writes the
    /// cache first must not make the rest of the same resolve look warm.
    #[tokio::test]
    async fn own_cache_writes_do_not_end_a_cold_start() {
        let Some((name, _)) = primer_test_package() else {
            return;
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "name": "aube-test-exact-optional",
            "versions": {"1.0.0": {"name": "aube-test-exact-optional", "version": "1.0.0"}},
            "time": {"1.0.0": "2024-01-01T00:00:00.000Z"}
        }))
        .unwrap();
        let (registry, requests, server) = serve_registry(body).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        let resolver = primer_resolver(&client, cache.path(), true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_exact_optional_fetch("aube-test-exact-optional", "1.0.0", None, false);
        let Some(Ok((FetchKey::Exact(..), Ok(_)))) = scheduler.join_next().await else {
            panic!("exact optional fetch did not complete");
        };
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert!(!packument_files(cache.path()).is_empty());

        assert_eq!(
            fetch_source(&mut scheduler, name, None).await,
            FetchSource::Primer
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// The repeat install #2023 sped up: with a cache from an earlier install
    /// (here an old primer seed, which must be ignored), the primer answers
    /// again without a request when it covers the cutoff. Without a cutoff
    /// the old seed neither answers nor revalidates.
    #[tokio::test]
    async fn repeat_resolve_answers_from_the_primer_and_ignores_old_seeds() {
        let Some((name, primer)) = primer_test_package() else {
            return;
        };
        // The registry last changed the package at its `modified` time, so
        // every release the primer holds is at least that old.
        let Some(cutoff) = primer.modified.clone() else {
            return;
        };
        let cutoff = cutoff.as_str();
        if !crate::primer::covers_cutoff(cutoff) {
            return;
        }
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&primer).unwrap()).await;
        for needs_time in [true, false] {
            for mode in [
                aube_registry::NetworkMode::Online,
                aube_registry::NetworkMode::PreferOffline,
            ] {
                let cache = tempfile::tempdir().unwrap();
                let client = Arc::new(RegistryClient::new(&registry).with_network_mode(mode));
                client.write_legacy_primer_seed(
                    name,
                    cache.path(),
                    &primer,
                    Some("\"primer\""),
                    needs_time,
                );
                let resolver = primer_resolver(&client, cache.path(), needs_time);
                let mut scheduler =
                    FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
                let before = requests.load(Ordering::Relaxed);

                let source = fetch_source(&mut scheduler, name, Some(cutoff)).await;
                assert_eq!(source, FetchSource::Primer, "{mode:?}");
                assert_eq!(requests.load(Ordering::Relaxed), before, "{mode:?}");

                // Without a cutoff an online resolve asks the registry. Under
                // `--prefer-offline` the binary's primer answers, not the seed.
                let source = fetch_source(&mut scheduler, name, None).await;
                let online = mode == aube_registry::NetworkMode::Online;
                let expected = if online {
                    FetchSource::Network
                } else {
                    FetchSource::Primer
                };
                assert_eq!(source, expected, "{mode:?}");
                assert_eq!(
                    requests.load(Ordering::Relaxed),
                    before + usize::from(online),
                    "{mode:?}"
                );
            }
        }
        server.abort();
    }

    /// Offline, an old seed is not metadata. The binary's primer answers in
    /// its place for a package it carries; for one it lacks, the seed does not
    /// stand in, so the fetch fails as for any uncached package.
    #[tokio::test]
    async fn offline_resolve_does_not_answer_from_an_old_seed() {
        let Some((name, primer)) = primer_test_package() else {
            return;
        };
        let mut uncarried = primer.clone();
        uncarried.name = "aube-test-not-in-the-primer".to_owned();
        for needs_time in [true, false] {
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(
                RegistryClient::new("http://127.0.0.1:9")
                    .with_network_mode(aube_registry::NetworkMode::Offline),
            );
            for seed in [&primer, &uncarried] {
                client.write_legacy_primer_seed(&seed.name, cache.path(), seed, None, needs_time);
            }
            let resolver = primer_resolver(&client, cache.path(), needs_time);
            let mut scheduler =
                FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
            assert_eq!(
                fetch_source(&mut scheduler, name, None).await,
                FetchSource::Primer
            );

            scheduler.ensure_fetch(&uncarried.name, None, None, false);
            let Some(Ok((FetchKey::Full(_), result))) = scheduler.join_next().await else {
                panic!("offline fetch did not complete");
            };
            assert!(result.is_err(), "an old seed answered offline");
        }
    }

    /// A seed an older build wrote holds that build's primer: a different
    /// `modified` stamp and release list. Trust checks recognize the primer's
    /// own document by its `modified` stamp to add the history it left out,
    /// so a resolve that read the old seed would check `trustPolicy` against
    /// capped history alone. Under `--offline` and `--prefer-offline` the
    /// bundled primer answers instead, with its own stamp and releases.
    #[tokio::test]
    async fn offline_resolve_uses_the_bundled_primer_document_not_an_older_seed() {
        let Some((name, primer)) = primer_test_package() else {
            return;
        };
        let mut older = primer.clone();
        older.modified = Some("2000-01-01T00:00:00.000Z".to_owned());
        let newest = older.versions.keys().next_back().cloned().unwrap();
        older.versions.remove(&newest);
        older.time.remove(&newest);
        for needs_time in [true, false] {
            for mode in [
                aube_registry::NetworkMode::Offline,
                aube_registry::NetworkMode::PreferOffline,
            ] {
                let cache = tempfile::tempdir().unwrap();
                let client =
                    Arc::new(RegistryClient::new("http://127.0.0.1:9").with_network_mode(mode));
                client.write_legacy_primer_seed(name, cache.path(), &older, None, needs_time);
                let resolver = primer_resolver(&client, cache.path(), needs_time);
                let mut scheduler =
                    FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
                scheduler.ensure_fetch(name, None, None, false);
                let Some(Ok((FetchKey::Full(_), Ok((_, packument, source, _))))) =
                    scheduler.join_next().await
                else {
                    panic!("{mode:?} fetch of {name} did not complete");
                };
                assert_eq!(source, FetchSource::Primer, "{mode:?}");
                assert_eq!(packument.modified, primer.modified, "{mode:?}");
                assert!(packument.versions.contains_key(&newest), "{mode:?}");
            }
        }
    }

    /// A primer seed with no publish times, as one built from the abbreviated
    /// registry document has, plus the registry's copy of it with every
    /// release dated `published`. The bundled primer carries publish times, so
    /// the seed is injected; it answers while the returned guard lives.
    fn untimed_primer_package(name: &str, published: &str) -> (impl Drop, Packument, Packument) {
        let guard = crate::primer::inject_test_seed(
            name,
            serde_json::json!({"p": {
                "n": name,
                "m": UNTIMED_SEED_MODIFIED,
                "d": {"latest": "1.1.0"},
                "v": [{"v": "1.0.0"}, {"v": "1.1.0"}]
            }}),
        );
        let primer = crate::primer::get(name)
            .expect("the injected seed answers")
            .packument();
        let mut registry = primer.clone();
        for version in primer.versions.keys() {
            registry.time.insert(version.clone(), published.to_string());
        }
        (guard, primer, registry)
    }

    /// When the registry last changed [`untimed_primer_package`]'s package.
    const UNTIMED_SEED_MODIFIED: &str = "2024-06-01T00:00:00.000Z";

    /// The pick keeps a release whose publish time is unknown, and the primer
    /// records none. Under a `minimumReleaseAge` cutoff the registry changed
    /// the package after, the primer cannot tell which of its releases are too
    /// new, so the registry has to answer.
    #[tokio::test]
    async fn primer_without_publish_times_cannot_answer_a_cutoff_before_its_changes() {
        let cutoff = "1970-01-01T00:00:00.000Z";
        if !crate::primer::covers_cutoff(cutoff) {
            return;
        }
        let name = "untimed-cutoff-demo";
        let (_seed, _, registry_doc) = untimed_primer_package(name, "2000-01-01T00:00:00.000Z");
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&registry_doc).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_fetch(name, None, Some(cutoff), false);
        let Some(Ok((FetchKey::Full(_), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("full fetch under a cutoff did not complete");
        };
        let pick = crate::semver_util::pick_resolution_version(
            &packument,
            "*",
            None,
            false,
            Some(cutoff),
            None,
            true,
            |_, _| false,
        )
        .unwrap();
        assert!(
            matches!(pick, crate::semver_util::PickResult::AgeGated),
            "{name}: picked a release published after {cutoff} from {source:?}"
        );
        assert_ne!(source, FetchSource::Primer);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// A primer seed an older aube wrote to disk holds the same untimed
    /// releases. `--prefer-offline` / `--offline` never take it as an answer,
    /// and the primer that could stand in for it fails the same publish-time
    /// checks.
    #[tokio::test]
    async fn old_primer_seed_cannot_answer_a_cutoff_before_its_changes_offline() {
        let cutoff = "1970-01-01T00:00:00.000Z";
        if !crate::primer::covers_cutoff(cutoff) {
            return;
        }
        let name = "untimed-cached-cutoff-demo";
        let (_seed, primer, registry_doc) =
            untimed_primer_package(name, "2000-01-01T00:00:00.000Z");
        for mode in [
            aube_registry::NetworkMode::PreferOffline,
            aube_registry::NetworkMode::Offline,
        ] {
            let (registry, requests, server) =
                serve_registry(serde_json::to_vec(&registry_doc).unwrap()).await;
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(RegistryClient::new(&registry).with_network_mode(mode));
            client.write_legacy_primer_seed(name, cache.path(), &primer, None, true);
            let resolver = Resolver::new(Arc::clone(&client))
                .with_packument_full_cache(cache.path().to_path_buf())
                .with_force_metadata_primer(true);
            let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

            scheduler.ensure_fetch(name, None, Some(cutoff), false);
            let Some(Ok((FetchKey::Full(_), result))) = scheduler.join_next().await else {
                panic!("{mode:?}: full fetch under a cutoff did not complete");
            };
            if mode == aube_registry::NetworkMode::Offline {
                assert!(result.is_err(), "{mode:?}: answered from the primer seed");
                assert_eq!(requests.load(Ordering::Relaxed), 0);
            } else {
                let (_, packument, source, _) = result.unwrap();
                let pick = crate::semver_util::pick_resolution_version(
                    &packument,
                    "*",
                    None,
                    false,
                    Some(cutoff),
                    None,
                    true,
                    |_, _| false,
                )
                .unwrap();
                assert!(
                    matches!(pick, crate::semver_util::PickResult::AgeGated),
                    "{mode:?}: {name} picked a release published after {cutoff} from {source:?}"
                );
                assert_eq!(requests.load(Ordering::Relaxed), 1);
            }
            server.abort();
        }
    }

    /// Offline, an exact optional fetch can fall back to the primer, which
    /// answers when its publish-time checks pass.
    #[tokio::test]
    async fn offline_exact_optional_fetch_answers_from_the_primer_under_its_checks() {
        // A cutoff at the seed's last change is one it answers.
        let cutoff = UNTIMED_SEED_MODIFIED.to_owned();
        if !crate::primer::covers_cutoff(&cutoff) {
            return;
        }
        let name = "untimed-exact-optional-demo";
        let (_seed, primer, _) = untimed_primer_package(name, "2000-01-01T00:00:00.000Z");
        let Some(version) = primer.versions.keys().next().cloned() else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(
            RegistryClient::new("https://registry.npmjs.org")
                .with_network_mode(aube_registry::NetworkMode::Offline),
        );
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_dependency_policy(crate::DependencyPolicy {
                trust_policy: crate::TrustPolicy::Off,
                ..Default::default()
            });
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch(name, &version, Some(&cutoff), false);
        let Some(Ok((FetchKey::Exact(..), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("offline exact fetch under a satisfied cutoff did not complete");
        };
        assert_eq!(source, FetchSource::Primer);
        assert!(packument.versions.contains_key(&version));

        // Under a cutoff before the package's last change, it still cannot.
        scheduler.ensure_exact_optional_fetch(
            name,
            &version,
            Some("1970-01-01T00:00:00.000Z"),
            false,
        );
        let Some(Ok((FetchKey::Exact(..), result))) = scheduler.join_next().await else {
            panic!("offline exact fetch under an unmet cutoff did not complete");
        };
        assert!(result.is_err());
    }

    /// An exact fetch the primer answers needs one release, so it leaves the
    /// shared cache alone instead of writing the capped primer there.
    #[tokio::test]
    async fn exact_primer_answer_does_not_seed_the_cache() {
        let Some((name, primer)) = crate::primer::popular_package_names()
            .lines()
            .find_map(|name| Some((name, crate::primer::get(name)?.packument())))
        else {
            return;
        };
        let Some(version) = primer.versions.keys().next().cloned() else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(
            RegistryClient::new("https://registry.npmjs.org")
                .with_network_mode(aube_registry::NetworkMode::Offline),
        );
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_dependency_policy(crate::DependencyPolicy {
                trust_policy: crate::TrustPolicy::Off,
                ..Default::default()
            });
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_exact_optional_fetch(name, &version, None, false);
        let Some(Ok((FetchKey::Exact(..), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("offline exact fetch did not complete");
        };
        assert_eq!(source, FetchSource::Primer);
        assert!(packument.versions.contains_key(&version));
        assert!(
            client
                .cached_full_packument_lookup(name, cache.path())
                .contains_version(&version)
                .is_none(),
            "the exact answer seeded the shared cache"
        );
    }

    /// Time-based resolution derives its cutoff from the publish times of the
    /// direct dependencies it picks, so a primer without them cannot answer
    /// even before any cutoff is known.
    #[tokio::test]
    async fn time_based_resolution_reads_publish_times_from_the_registry() {
        let name = "untimed-time-based-demo";
        let (_seed, _, registry_doc) = untimed_primer_package(name, "2000-01-01T00:00:00.000Z");
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&registry_doc).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_force_metadata_primer(true)
            .with_resolution_mode(crate::ResolutionMode::TimeBased);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_fetch(name, None, None, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("full fetch did not complete");
        };
        assert_ne!(source, FetchSource::Primer);
        assert_eq!(packument.time.len(), packument.versions.len());
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// A seed built from the abbreviated registry document has no publish
    /// times. Answering from it while a policy reads them would pass every
    /// release through `minimumReleaseAge` and skip the trust-downgrade check,
    /// so the registry answers instead. A seed with publish times still does.
    #[tokio::test]
    async fn primer_answers_a_policy_only_with_publish_times() {
        let name = "primer-policy-demo";
        let live = serde_json::json!({
            "name": name,
            "dist-tags": {"latest": "1.1.0"},
            "versions": {
                "1.0.0": {"name": name, "version": "1.0.0"},
                "1.1.0": {"name": name, "version": "1.1.0"}
            },
            "time": {
                "1.0.0": "2024-01-01T00:00:00.000Z",
                "1.1.0": "2024-02-01T00:00:00.000Z"
            }
        });
        let seed = |with_times: bool| {
            let time = |t: &str| with_times.then(|| t.to_string());
            serde_json::json!({"p": {
                "n": name,
                "m": "2024-02-01T00:00:00.000Z",
                "d": {"latest": "1.1.0"},
                "v": [
                    {"v": "1.0.0", "t": time("2024-01-01T00:00:00.000Z")},
                    {"v": "1.1.0", "t": time("2024-02-01T00:00:00.000Z")}
                ]
            }})
        };
        let no_trust = || crate::DependencyPolicy {
            trust_policy: crate::TrustPolicy::Off,
            ..Default::default()
        };
        let release_age = || crate::MinimumReleaseAge {
            minutes: 1440,
            exclude: crate::trust::PackageVersionPolicy::empty(),
            strict: false,
        };
        let cases = [
            // (policy, seed has publish times, primer answers)
            ("trustPolicy=no-downgrade", false, false),
            ("minimumReleaseAge", false, false),
            ("resolution-mode=time-based", false, false),
            ("none", false, true),
            ("trustPolicy=no-downgrade", true, true),
            ("minimumReleaseAge", true, true),
        ];
        for (policy, with_times, primer_answers) in cases {
            let (registry, requests, server) =
                serve_registry(serde_json::to_vec(&live).unwrap()).await;
            let _seed = crate::primer::inject_test_seed(name, seed(with_times));
            let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
                .with_force_metadata_primer(true);
            let resolver = match policy {
                "trustPolicy=no-downgrade" => resolver,
                "minimumReleaseAge" => resolver
                    .with_dependency_policy(no_trust())
                    .with_minimum_release_age(Some(release_age())),
                "resolution-mode=time-based" => resolver
                    .with_dependency_policy(no_trust())
                    .with_resolution_mode(crate::ResolutionMode::TimeBased),
                _ => resolver.with_dependency_policy(no_trust()),
            };
            let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

            // The seed's package last changed after this cutoff, so without
            // publish times its releases can't be told apart from newer ones.
            let published_by =
                (policy == "minimumReleaseAge").then_some("2024-01-15T00:00:00.000Z");
            // The primer only answers a cutoff it was built after.
            if published_by.is_some_and(|cutoff| !crate::primer::covers_cutoff(cutoff)) {
                continue;
            }
            scheduler.ensure_fetch(name, None, published_by, false);
            let Some(Ok((FetchKey::Full(_), Ok((_, packument, source, _))))) =
                scheduler.join_next().await
            else {
                panic!("fetch under {policy} did not complete");
            };
            let label = format!("policy {policy}, seed with times: {with_times}");
            if primer_answers {
                assert_eq!(source, FetchSource::Primer, "{label}");
                assert_eq!(requests.load(Ordering::Relaxed), 0, "{label}");
            } else {
                assert_eq!(source, FetchSource::Network, "{label}");
                assert_eq!(requests.load(Ordering::Relaxed), 1, "{label}");
                assert_eq!(packument.time.len(), 2, "{label}");
            }
            server.abort();
        }
    }

    /// Reading a locked release's declarations picks no version and checks
    /// no policy, so a seed without publish times still answers it.
    #[tokio::test]
    async fn locked_declarations_read_a_seed_without_publish_times() {
        let name = "primer-locked-demo";
        let _seed = crate::primer::inject_test_seed(
            name,
            serde_json::json!({"p": {"n": name, "v": [
                {"v": "1.0.0", "m": {"d": {"child": "^1"}}}
            ]}}),
        );
        let resolver = Resolver::new(Arc::new(RegistryClient::new("http://127.0.0.1:9")))
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_locked_declarations_fetch(name, "1.0.0", None);
        let Some(Ok((FetchKey::Exact(..), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("locked declarations fetch did not complete");
        };
        assert_eq!(source, FetchSource::LockedDeclarations);
        assert_eq!(
            packument.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
    }

    #[tokio::test]
    async fn disk_metadata_does_not_wait_for_a_network_permit() {
        let Some(name) = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())
        else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new("https://registry.npmjs.org"));
        client.seed_packument_cache(
            name,
            cache.path(),
            &crate::primer::get(name).unwrap().packument(),
            None,
            None,
            true,
        );
        let limiter = AdaptiveLimit::new(1, 1, 1);
        let held_network_permit = limiter.acquire().await;
        let resolver = Resolver::new(client).with_packument_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, limiter, false);

        scheduler.ensure_fetch(name, None, None, false);
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(1), scheduler.join_next())
                .await
                .expect("disk lookup queued behind the network permit");
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = outcome else {
            panic!("disk fetch did not complete");
        };
        assert_eq!(source, FetchSource::Disk);
        drop(held_network_permit);
    }

    #[tokio::test]
    async fn primer_metadata_does_not_wait_for_a_network_permit() {
        let Some(name) = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())
        else {
            return;
        };
        let limiter = AdaptiveLimit::new(1, 1, 1);
        let held_network_permit = limiter.acquire().await;
        let resolver = Resolver::new(Arc::new(RegistryClient::new("https://registry.npmjs.org")))
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, limiter, false);

        scheduler.ensure_fetch(name, None, None, false);
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(1), scheduler.join_next())
                .await
                .expect("primer lookup queued behind the network permit");
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = outcome else {
            panic!("primer fetch did not complete");
        };
        assert_eq!(source, FetchSource::Primer);
        drop(held_network_permit);
    }

    /// Serves `body` with `max-age=0`, except that a conditional request gets
    /// `304`.
    async fn serve_conditional_registry(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let conditional = Arc::new(AtomicUsize::new(0));
        let server = {
            let conditional = Arc::clone(&conditional);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let body = body.clone();
                    let conditional = Arc::clone(&conditional);
                    tokio::spawn(async move {
                        let mut buf = [0_u8; 4096];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                        if request.contains("if-none-match") {
                            conditional.fetch_add(1, Ordering::Relaxed);
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncache-control: max-age=0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    });
                }
            })
        };
        (registry, conditional, server)
    }

    /// A seed an older aube wrote from its primer keeps the primer's
    /// validators. A `304` must not pass its capped history off as the
    /// registry's, so the request goes out unconditional and its response
    /// replaces the seed with the registry's caching policy.
    #[tokio::test]
    async fn legacy_primer_seed_is_not_revalidated() {
        let seed: Packument = serde_json::from_value(serde_json::json!({
            "name": "seeded-demo",
            "versions": { "2.0.0": { "name": "seeded-demo", "version": "2.0.0" } },
            "dist-tags": { "latest": "2.0.0" },
            "time": { "2.0.0": "2024-02-01T00:00:00.000Z" }
        }))
        .unwrap();
        let live = serde_json::to_vec(&serde_json::json!({
            "name": "seeded-demo",
            "versions": {
                "1.0.0": { "name": "seeded-demo", "version": "1.0.0" },
                "2.0.0": { "name": "seeded-demo", "version": "2.0.0" }
            },
            "dist-tags": { "latest": "2.0.0" },
            "time": {
                "1.0.0": "2024-01-01T00:00:00.000Z",
                "2.0.0": "2024-02-01T00:00:00.000Z"
            }
        }))
        .unwrap();
        for needs_time in [true, false] {
            let (registry, conditional, server) = serve_conditional_registry(live.clone()).await;
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(RegistryClient::new(&registry));
            let resolver = if needs_time {
                Resolver::new(Arc::clone(&client))
                    .with_packument_full_cache(cache.path().to_path_buf())
            } else {
                Resolver::new(Arc::clone(&client)).with_packument_cache(cache.path().to_path_buf())
            };
            client.write_legacy_primer_seed(
                "seeded-demo",
                cache.path(),
                &seed,
                Some("\"seed\""),
                needs_time,
            );
            let mut scheduler =
                FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);

            scheduler.ensure_fetch("seeded-demo", Some("^1"), None, false);
            let Some(Ok((_, Ok((_, packument, _, _))))) = scheduler.join_next().await else {
                panic!("fetch did not complete (needs_time={needs_time})");
            };
            assert!(
                packument.versions.contains_key("1.0.0"),
                "capped seed answered ^1 (needs_time={needs_time})"
            );
            assert_eq!(conditional.load(Ordering::Relaxed), 0);
            // The replacement keeps the response's own freshness policy.
            let written = if needs_time {
                client.cached_full_packument_lookup("seeded-demo", cache.path())
            } else {
                client.cached_packument_lookup("seeded-demo", cache.path())
            };
            assert_eq!(written.contains_version("1.0.0"), Some(true));
            assert!(written.stale, "max-age=0 dropped (needs_time={needs_time})");
            server.abort();
        }
    }

    #[test]
    fn satisfies_range_checks_ranges_and_dist_tags() {
        let packument: Packument = serde_json::from_value(serde_json::json!({
            "name": "demo",
            "versions": {
                "6.0.0-dev.1": { "name": "demo", "version": "6.0.0-dev.1" },
                "5.9.3": { "name": "demo", "version": "5.9.3" }
            },
            "dist-tags": { "latest": "5.9.3", "next": "6.0.0-dev.1" }
        }))
        .unwrap();
        for range in ["^5", ">=5.9.3", "latest", "next", "*"] {
            assert!(satisfies_range(&packument, range), "{range}");
        }
        for range in ["^4", "<5.9.3", "beta", "^6"] {
            assert!(!satisfies_range(&packument, range), "{range}");
        }
    }

    /// A primer entry carrying `16.18.126` and `18.0.0` of a package whose
    /// registry document also lists `17.0.4`, `17.0.5` and a deprecated
    /// `16.19.0`.
    fn partial_seed() -> crate::primer::Seed {
        let release = |v: &str| serde_json::json!({ "v": v, "m": {} });
        serde_json::from_value(serde_json::json!({
            "p": {
                "n": "demo",
                "d": { "latest": "18.0.0" },
                "v": [release("16.18.126"), release("18.0.0")],
                "o": ["17.0.4", "17.0.5"],
                "od": ["16.19.0"],
            }
        }))
        .unwrap()
    }

    #[test]
    fn primer_answers_only_with_the_registry_pick() {
        let seed = partial_seed();
        let packument = seed.packument();
        let inventory = seed.inventory().expect("the seed omits releases");
        // The deprecated `16.19.0` does not outrank the carried `16.18.126`.
        for range in ["^16", "^18", "latest", "*", "16.18.126"] {
            assert!(
                primer_answers(&packument, Some(&inventory), range),
                "{range}"
            );
        }
        // A carried release satisfies each of these, but the registry's
        // document gives an omitted one.
        for range in ["<17.0.6", "^16 || ^17"] {
            assert!(satisfies_range(&packument, range), "{range}");
            assert!(
                !primer_answers(&packument, Some(&inventory), range),
                "{range}"
            );
        }
        for range in ["~17.0.0", "17.0.4"] {
            assert!(
                !primer_answers(&packument, Some(&inventory), range),
                "{range}"
            );
        }
    }

    #[test]
    fn complete_primer_entry_has_no_inventory() {
        let seed: crate::primer::Seed = serde_json::from_value(serde_json::json!({
            "p": { "n": "demo", "v": [{ "v": "1.0.0", "m": {} }] }
        }))
        .unwrap();
        assert!(seed.inventory().is_none());
    }

    /// A primer package whose lowest stable release is one the primer omits,
    /// while the primer still answers `>=0.0.0` (its highest pick is carried).
    /// Returns the name and that lowest release. `None` when the build embeds
    /// no such entry.
    fn primer_entry_missing_its_lowest_release() -> Option<(String, String)> {
        primer_entries_missing_their_lowest_release().next()
    }

    fn primer_entries_missing_their_lowest_release() -> impl Iterator<Item = (String, String)> {
        crate::primer::popular_package_names()
            .lines()
            .filter_map(|name| {
                let seed = crate::primer::get(name)?;
                let inventory = seed.inventory()?;
                let carried = seed.packument();
                let range = ">=0.0.0";
                let crate::semver_util::VersionPick::Found(lowest) =
                    crate::semver_util::pick_version_key(
                        inventory.index(),
                        range,
                        None,
                        true,
                        None,
                        None,
                        false,
                        |_, _| false,
                    )
                else {
                    return None;
                };
                (!carried.versions.contains_key(lowest)
                    && primer_answers(&carried, Some(&inventory), range))
                .then(|| (name.to_string(), lowest.to_string()))
            })
    }

    fn single_release_body(name: &str, version: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "name": name,
            "versions": { version: { "name": name, "version": version } },
            "dist-tags": { "latest": version },
        }))
        .unwrap()
    }

    fn resolves(graph: &aube_lockfile::LockfileGraph, name: &str, version: &str) -> bool {
        graph
            .packages
            .values()
            .any(|pkg| pkg.name == name && pkg.version == version)
    }

    /// In a lowest-version mode the primer answers the fetch (its highest pick
    /// is a release it carries), but the lowest release in the range is one
    /// it omits. The resolver must take that release from the registry rather
    /// than the lowest release the primer happens to carry.
    /// Skipped when the build embeds no primer entry that omits a release.
    #[tokio::test]
    async fn lowest_pick_the_primer_omits_comes_from_the_registry() {
        let Some((name, lowest)) = primer_entry_missing_its_lowest_release() else {
            return;
        };
        let (registry, requests, server) =
            serve_registry(single_release_body(&name, &lowest)).await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_resolution_mode(crate::ResolutionMode::LowestDirect);
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &lowest),
            "{name}@{lowest} not resolved"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// A fresh registry document on disk may predate releases the primer
    /// lists. It is still the registry's complete answer, so its pick stands
    /// and the install needs no network, as an offline install would not have.
    /// Skipped when the build embeds no primer entry that omits a release.
    #[tokio::test]
    async fn older_complete_document_on_disk_is_not_taken_for_a_primer_one() {
        let Some((name, lowest)) = primer_entry_missing_its_lowest_release() else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let body = single_release_body(&name, &lowest);
        let (registry, requests, server) = serve_registry(body.clone()).await;
        let client = Arc::new(RegistryClient::new(&registry));
        let older: aube_registry::Packument = serde_json::from_slice(&body).unwrap();
        client.seed_full_packument_cache(&name, cache.path(), &older, None, None, true);
        let mut resolver = Resolver::new(client)
            .with_force_metadata_primer(true)
            .with_packument_full_cache(cache.path().to_path_buf());
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &lowest),
            "{name}@{lowest} not resolved"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        server.abort();
    }

    /// When the only reason to fetch a primer package's full document is
    /// that its pick is vulnerable and the registry cannot be reached, the
    /// re-pick still works from the releases the primer carries, as it did
    /// before the primer kept release lists.
    /// Skipped when the build embeds no suitable primer entry.
    #[tokio::test]
    async fn vulnerable_primer_pick_uses_carried_releases_when_the_registry_is_down() {
        // A carried release with no dependencies is the only safe one, so the
        // resolve needs no other package from the unreachable registry.
        let Some((name, safe)) =
            primer_entries_missing_their_lowest_release().find_map(|(name, _)| {
                let seed = crate::primer::get(&name)?.packument();
                let latest = seed.dist_tags.get("latest")?;
                let safe = seed.versions.values().find(|meta| {
                    !meta.version.contains('-')
                        && &meta.version != latest
                        && meta.dependencies.is_empty()
                        && meta.optional_dependencies.is_empty()
                        && meta.peer_dependencies.is_empty()
                })?;
                Some((name, safe.version.clone()))
            })
        else {
            return;
        };
        let (registry, server) = serve_not_found().await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_vulnerable_ranges(
                [(name.clone(), vec![format!("<{safe} || >{safe}")])]
                    .into_iter()
                    .collect(),
            );
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(resolves(&graph, &name, &safe), "{name}@{safe} not resolved");
        server.abort();
    }

    /// Every release the primer carries is younger than the cutoff, so the
    /// strict primer pick is age-gated while the full list's untimed omitted
    /// releases pass. With the registry down, the resolver re-picks leniently
    /// from the primer's releases once and settles, rather than asking the
    /// registry again forever.
    /// Skipped when the build embeds no suitable primer entry.
    #[tokio::test]
    async fn age_gated_primer_pick_settles_when_the_registry_is_down() {
        let Some((name, minutes)) =
            primer_entries_missing_their_lowest_release().find_map(|(name, _)| {
                let seed = crate::primer::get(&name)?.packument();
                let oldest = seed.time.values().min()?.clone();
                (0..16).map(|k| (24 * 60) << k).find_map(|minutes: u64| {
                    let cutoff = crate::trust::cutoff_iso8601(minutes)?;
                    (cutoff.len() == oldest.len()
                        && cutoff < oldest
                        && crate::primer::covers_cutoff(&cutoff))
                    .then(|| (name.clone(), minutes))
                })
            })
        else {
            return;
        };
        let (registry, server) = serve_not_found().await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_minimum_release_age(Some(crate::MinimumReleaseAge {
                minutes,
                ..Default::default()
            }));
        let mut manifest = aube_manifest::PackageJson::default();
        manifest.dependencies.insert(name, ">=0.0.0".to_string());

        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            resolver.resolve(&manifest, None),
        )
        .await;

        assert!(settled.is_ok(), "the resolve never settled");
        server.abort();
    }

    /// Under a release-age cutoff, omitted releases have no publish times and
    /// always look old enough, so the full list may disagree with a pick the
    /// registry would confirm. If the registry cannot be reached, the pick
    /// from the carried releases stands instead of failing the install.
    /// Skipped when the build embeds no suitable primer entry, or when its
    /// primer is too old to answer even a one-year cutoff.
    #[tokio::test]
    async fn cutoff_disagreement_keeps_the_primer_pick_when_the_registry_is_down() {
        // The primer answers under a cutoff only if its data is newer than it.
        let Some(minutes) = [24 * 60, 30 * 24 * 60, 365 * 24 * 60]
            .into_iter()
            .find(|&minutes| {
                crate::trust::cutoff_iso8601(minutes)
                    .is_some_and(|cutoff| crate::primer::covers_cutoff(&cutoff))
            })
        else {
            return;
        };
        // The carried lowest release must have no dependencies, so the resolve
        // needs no other package from the unreachable registry.
        let Some((name, carried)) =
            primer_entries_missing_their_lowest_release().find_map(|(name, lowest)| {
                let seed: aube_registry::ResolutionPackument =
                    crate::primer::get(&name)?.packument().into();
                let Ok(crate::semver_util::PickResult::Found(meta)) =
                    crate::semver_util::pick_resolution_version(
                        &seed,
                        ">=0.0.0",
                        None,
                        true,
                        None,
                        None,
                        false,
                        |_, _| false,
                    )
                else {
                    return None;
                };
                (meta.version != lowest
                    && meta.dependencies.is_empty()
                    && meta.optional_dependencies.is_empty()
                    && meta.peer_dependencies.is_empty())
                .then(|| (name, meta.version.clone()))
            })
        else {
            return;
        };
        let (registry, server) = serve_not_found().await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_minimum_release_age(Some(crate::MinimumReleaseAge {
                minutes,
                ..Default::default()
            }))
            .with_resolution_mode(crate::ResolutionMode::LowestDirect);
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &carried),
            "{name}@{carried} not resolved"
        );
        server.abort();
    }

    /// The resolver keeps its documents across `resolve` calls. A partial
    /// primer document from the first call must still be checked in the
    /// second, here for a range only an omitted release satisfies.
    /// Skipped when the build embeds no primer entry that omits a release.
    #[tokio::test]
    async fn primer_document_from_an_earlier_resolve_is_still_checked() {
        // The first call picks a carried release with no dependencies, so the
        // single-document registry below is never asked for another package.
        let Some((name, lowest, carried)) =
            primer_entries_missing_their_lowest_release().find_map(|(name, lowest)| {
                let seed = crate::primer::get(&name)?.packument();
                let carried = seed.versions.values().find(|meta| {
                    !meta.version.contains('-')
                        && meta.dependencies.is_empty()
                        && meta.optional_dependencies.is_empty()
                        && meta.peer_dependencies.is_empty()
                })?;
                Some((name, lowest, carried.version.clone()))
            })
        else {
            return;
        };
        let (registry, requests, server) =
            serve_registry(single_release_body(&name, &lowest)).await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true);
        let mut manifest = aube_manifest::PackageJson::default();
        manifest.dependencies.insert(name.clone(), carried.clone());
        resolver.resolve(&manifest, None).await.unwrap();
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        manifest
            .dependencies
            .insert(name.clone(), format!("<={lowest}"));
        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &lowest),
            "{name}@{lowest} not resolved"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// Audit remediation re-picks a vulnerable release among the safe ones in
    /// range. From a partial primer document the only safe release may be one
    /// the primer omits, so the resolver must take the registry's document.
    /// Skipped when the build embeds no primer entry that omits a release.
    #[tokio::test]
    async fn vulnerable_primer_pick_looks_for_safe_releases_in_the_registry() {
        let Some((name, lowest)) = primer_entry_missing_its_lowest_release() else {
            return;
        };
        let (registry, requests, server) =
            serve_registry(single_release_body(&name, &lowest)).await;
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_vulnerable_ranges(
                [(name.clone(), vec![format!(">{lowest}")])]
                    .into_iter()
                    .collect(),
            );
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &lowest),
            "{name}@{lowest} not resolved"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// A registry that keeps serving undecodable metadata for the picked
    /// release must fail the install, not send the resolver back to the
    /// registry for the same document again and again.
    #[tokio::test]
    async fn persistently_bad_release_metadata_fails_instead_of_refetching() {
        let body = serde_json::to_vec(&serde_json::json!({
            "name": "bad-metadata-demo",
            "versions": {
                "1.0.0": { "name": "bad-metadata-demo", "version": "1.0.0", "dependencies": 42 }
            },
            "dist-tags": { "latest": "1.0.0" },
            "time": { "1.0.0": "2020-01-01T00:00:00.000Z" },
        }))
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let (registry, requests, server) = serve_registry(body).await;
        // The cutoff makes the resolver use publish times and the full cache.
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_packument_full_cache(cache.path().join("full"))
            .with_minimum_release_age(Some(crate::MinimumReleaseAge {
                minutes: 60,
                ..Default::default()
            }));
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert("bad-metadata-demo".to_string(), "^1".to_string());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            resolver.resolve(&manifest, None),
        )
        .await
        .expect("the resolver kept refetching bad metadata");

        assert!(result.is_err());
        assert!(requests.load(Ordering::Relaxed) <= 2);
        server.abort();
    }

    /// The same rejected pick when the resolver needs publish times and keeps
    /// a full-packument cache: the refresh asks the registry outright.
    /// Skipped when the build embeds no primer entry that omits a release.
    #[tokio::test]
    async fn rejected_primer_pick_with_publish_times_comes_from_the_registry() {
        let Some((name, lowest)) = primer_entry_missing_its_lowest_release() else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let (registry, conditional, server) =
            serve_conditional_registry(single_release_body(&name, &lowest)).await;
        let (exclude, errors) = crate::trust::PackageVersionPolicy::parse_lossy([name.as_str()]);
        assert!(errors.is_empty());
        // Exempting the package lets the primer answer despite the cutoff,
        // while the cutoff still makes the resolver use publish times.
        let mut resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true)
            .with_packument_full_cache(cache.path().join("full"))
            .with_minimum_release_age(Some(crate::MinimumReleaseAge {
                minutes: 1440,
                exclude,
                strict: false,
            }))
            .with_resolution_mode(crate::ResolutionMode::LowestDirect);
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), ">=0.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();

        assert!(
            resolves(&graph, &name, &lowest),
            "{name}@{lowest} not resolved"
        );
        assert_eq!(conditional.load(Ordering::Relaxed), 0);
        server.abort();
    }

    /// A range none of the primer's releases satisfies goes straight to the
    /// registry, falling back to the primer if the registry fails; a range it
    /// does satisfy is still answered from the primer.
    /// Skipped when the build embeds no primer; the range check itself is
    /// covered by `satisfies_range_checks_ranges_and_dist_tags`.
    #[tokio::test]
    async fn primer_answers_only_ranges_it_can_satisfy() {
        let Some((name, oldest)) =
            crate::primer::popular_package_names()
                .lines()
                .find_map(|name| {
                    let primer = crate::primer::get(name)?.packument();
                    let oldest = primer
                        .versions
                        .keys()
                        .filter_map(|v| aube_util::semver::Version::parse(v).ok())
                        .min()?;
                    Some((name, oldest))
                })
        else {
            return;
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "name": name,
            "versions": { "0.0.0-old": { "name": name, "version": "0.0.0-old" } },
            "dist-tags": {},
        }))
        .unwrap();
        let (registry, requests, server) = serve_registry_responses(vec![body]).await;
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), false);

        scheduler.ensure_fetch(name, Some(&format!(">={oldest}")), None, false);
        let Some(Ok((_, Ok((_, _, source, _))))) = scheduler.join_next().await else {
            panic!("satisfiable primer fetch did not complete");
        };
        assert_eq!(source, FetchSource::Primer);
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), false);
        scheduler.ensure_fetch(name, Some(&format!("<{oldest}")), None, false);
        let Some(Ok((_, Ok((_, packument, source, _))))) = scheduler.join_next().await else {
            panic!("unsatisfiable primer fetch did not complete");
        };
        assert_eq!(source, FetchSource::Network);
        assert!(packument.versions.contains_key("0.0.0-old"));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();

        // A failed request: other ranges sharing the fetch may still be
        // satisfied by the primer, so it answers rather than failing them.
        let (registry, server) = serve_not_found().await;
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), false);
        scheduler.ensure_fetch(name, Some(&format!("<{oldest}")), None, false);
        let Some(Ok((_, Ok((_, _, source, _))))) = scheduler.join_next().await else {
            panic!("failed range-skipped fetch did not fall back to the primer");
        };
        assert_eq!(source, FetchSource::Primer);
        server.abort();
    }

    /// Answers every request with `404`, which the client does not retry.
    async fn serve_not_found() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        (registry, server)
    }

    #[tokio::test]
    async fn missing_exact_version_fallback_returns_a_terminal_error() {
        let body = serde_json::to_vec(&serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" }
            },
            "dist-tags": { "latest": "1.0.0" },
            "time": { "1.0.0": "2024-01-01T00:00:00.000Z" }
        }))
        .unwrap();
        let (registry, requests, server) = serve_registry(body).await;
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)));
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
        let Some(Ok((FetchKey::Exact(_, version), Err(Error::Registry(_, message))))) =
            scheduler.join_next().await
        else {
            panic!("missing exact version did not return a terminal registry error");
        };
        assert_eq!(version, "2.0.0");
        assert!(message.contains("version 2.0.0 is missing"));
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn exact_optional_revalidates_complete_but_refreshes_incomplete_inventories() {
        for complete in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let registry = format!("http://{}/", listener.local_addr().unwrap());
            let body = serde_json::json!({"name":"shared","versions":{
                "1.0.0":{"name":"shared","version":"1.0.0"},
                "2.0.0":{"name":"shared","version":"2.0.0"}
            },"time":{"1.0.0":"2024-01-01","2.0.0":"2024-02-01"}})
            .to_string();
            let mut inventory: Packument = serde_json::from_str(&body).unwrap();
            if !complete {
                inventory.versions.remove("2.0.0");
            }
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 2048];
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                assert_eq!(request.contains("if-none-match: \"old\""), complete);
                if complete {
                    socket.write_all(b"HTTP/1.1 304 Not Modified\r\ncontent-length: 0\r\ncache-control: max-age=3600\r\nconnection: close\r\n\r\n").await.unwrap();
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(RegistryClient::new(&registry));
            client.seed_full_packument_cache(
                "shared",
                cache.path(),
                &inventory,
                Some("\"old\""),
                None,
                false,
            );
            let resolver =
                Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
            let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
            scheduler.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
            let (_, result) =
                tokio::time::timeout(std::time::Duration::from_secs(2), scheduler.join_next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            assert!(result.unwrap().1.versions.contains_key("2.0.0"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn exact_optional_preserves_offline_primer_fallback() {
        let Some(name) = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())
        else {
            return;
        };
        let primer = crate::primer::get(name).unwrap().packument();
        let version = primer.versions.keys().next().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://registry.npmjs.org")
            .with_network_mode(aube_registry::NetworkMode::Offline);
        let resolver =
            Resolver::new(Arc::new(client)).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch(name, version, None, false);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        let (_, packument, source, _) = result.unwrap();
        assert_eq!(source, FetchSource::Primer);
        assert!(packument.versions.contains_key(version));
    }

    #[tokio::test]
    async fn incomplete_exact_cache_preserves_offline_fallback_unless_refresh_was_requested() {
        let Some(name) = crate::primer::popular_package_names()
            .lines()
            .find(|name| crate::primer::get(name).is_some())
        else {
            return;
        };
        let mut primer = crate::primer::get(name).unwrap().packument();
        let version = primer.versions.keys().next().unwrap().clone();
        primer.versions.remove(&version);
        for force_refresh in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let client = RegistryClient::new("https://registry.npmjs.org")
                .with_network_mode(aube_registry::NetworkMode::Offline);
            client.seed_full_packument_cache(name, cache.path(), &primer, None, None, true);
            let client = Arc::new(client);
            let resolver =
                Resolver::new(client.clone()).with_packument_full_cache(cache.path().to_path_buf());
            let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
            scheduler.ensure_exact_optional_fetch(name, &version, None, force_refresh);
            let (_, result) = scheduler.join_next().await.unwrap().unwrap();
            if force_refresh {
                assert!(result.is_err());
            } else {
                let (_, packument, source, _) = result.unwrap();
                assert_eq!(source, FetchSource::Primer);
                assert!(packument.versions.contains_key(&version));
            }
            let retained = client
                .cached_resolution_packument(name, cache.path())
                .packument
                .unwrap();
            assert!(!retained.versions.contains_key(&version));
            assert_eq!(retained.versions.len(), primer.versions.len());
        }
    }

    #[tokio::test]
    async fn failed_exact_full_fetch_does_not_repeat_without_a_primer() {
        let (registry, requests, server) = serve_registry(b"not json".to_vec()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::from_config_with_policy(
            aube_registry::config::NpmConfig {
                registry,
                ..Default::default()
            },
            aube_registry::config::FetchPolicy {
                retries: 0,
                ..Default::default()
            },
        );
        let resolver =
            Resolver::new(Arc::new(client)).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch("shared", "1.0.0", None, false);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        assert!(result.is_err());
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn failed_exact_refresh_preserves_other_cached_versions_for_offline_use() {
        let (registry, requests, server) = serve_registry(b"not json".to_vec()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::from_config_with_policy(
            aube_registry::config::NpmConfig {
                registry: registry.clone(),
                ..Default::default()
            },
            aube_registry::config::FetchPolicy {
                retries: 0,
                ..Default::default()
            },
        ));
        let old = serde_json::from_value(serde_json::json!({"name":"shared","versions":{
            "1.0.0":{"name":"shared","version":"1.0.0"}
        }}))
        .unwrap();
        client.seed_full_packument_cache("shared", cache.path(), &old, None, None, true);
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        assert!(result.is_err());
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        let offline =
            RegistryClient::new(&registry).with_network_mode(aube_registry::NetworkMode::Offline);
        let resolver =
            Resolver::new(Arc::new(offline)).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch("shared", "1.0.0", None, false);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        let (_, packument, source, _) = result.unwrap();
        assert_eq!(source, FetchSource::Disk);
        assert!(packument.versions.contains_key("1.0.0"));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn live_missing_exact_version_keeps_the_full_cache_without_retrying() {
        let body = serde_json::json!({"name":"shared","versions":{
            "1.0.0":{"name":"shared","version":"1.0.0"}
        }});
        let (registry, requests, server) = serve_registry(serde_json::to_vec(&body).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        let resolver =
            Resolver::new(client.clone()).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
        let (_, result) = scheduler.join_next().await.unwrap().unwrap();
        assert!(
            matches!(result, Err(Error::Registry(_, message)) if message.contains("version 2.0.0 is missing"))
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert!(
            client
                .cached_resolution_packument("shared", cache.path())
                .packument
                .unwrap()
                .versions
                .contains_key("1.0.0")
        );
        server.abort();
    }

    #[tokio::test]
    async fn exact_optional_refreshes_an_incomplete_disk_entry() {
        let incomplete = serde_json::from_value(serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" }
            },
            "dist-tags": { "latest": "1.0.0" },
            "time": { "1.0.0": "2024-01-01T00:00:00.000Z" }
        }))
        .unwrap();
        let refreshed = serde_json::to_vec(&serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" },
                "2.0.0": { "name": "shared", "version": "2.0.0" }
            },
            "dist-tags": { "latest": "2.0.0" },
            "time": {
                "1.0.0": "2024-01-01T00:00:00.000Z",
                "2.0.0": "2024-02-01T00:00:00.000Z"
            }
        }))
        .unwrap();
        let (registry, requests, server) = serve_registry(refreshed).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        client.seed_full_packument_cache("shared", cache.path(), &incomplete, None, None, true);
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_exact_optional_fetch("shared", "2.0.0", None, false);
        let Some(Ok((FetchKey::Exact(_, _), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("forced exact fallback refresh did not complete");
        };
        assert!(packument.versions.contains_key("2.0.0"));
        assert_eq!(source, FetchSource::Network);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    async fn panic_fetch(key: FetchKey) -> (FetchKey, Result<FetchResult, Error>) {
        let _ = key;
        panic!("simulated fetch panic");
    }

    #[tokio::test]
    async fn join_error_releases_the_active_fetch_key() {
        let resolver = Resolver::new(Arc::new(RegistryClient::new("http://127.0.0.1:0")));
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), false);
        let key = FetchKey::Full("shared".to_string());
        scheduler.active_fetches.insert(key.clone());
        let handle = scheduler.in_flight.spawn(panic_fetch(key.clone()));
        scheduler.task_keys.insert(handle.id(), key.clone());

        assert!(matches!(scheduler.join_next().await, Some(Err(_))));
        assert!(!scheduler.active_fetches.contains(&key));
        assert!(scheduler.task_keys.is_empty());
    }

    #[test]
    fn active_exact_fetch_is_reported_by_package_name() {
        let resolver = Resolver::new(Arc::new(RegistryClient::new("http://127.0.0.1:0")));
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), false);
        scheduler
            .active_fetches
            .insert(FetchKey::Exact("shared".to_string(), "1.0.0".to_string()));

        assert!(scheduler.has_active_exact_fetch("shared"));
        assert!(!scheduler.has_active_exact_fetch("other"));
    }
}
