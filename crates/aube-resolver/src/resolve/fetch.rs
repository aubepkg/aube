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
    sem: Arc<AdaptiveLimit>,
    client: Arc<RegistryClient>,
    cache_dir: Option<PathBuf>,
    full_cache_dir: Option<PathBuf>,
    mra_exclude: crate::trust::PackageVersionPolicy,
    force_metadata_primer: bool,
    needs_time: bool,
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

impl FetchScheduler {
    pub(super) fn new(resolver: &Resolver, sem: Arc<AdaptiveLimit>, needs_time: bool) -> Self {
        Self {
            in_flight: JoinSet::new(),
            active_fetches: FxHashSet::default(),
            task_keys: FxHashMap::default(),
            primer_seeded_names: FxHashSet::default(),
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
            cutoff: cutoff.map(str::to_owned),
            needs_publish_times: self.needs_publish_times,
            trust_needs_history: self.trust_needs_history,
            force_metadata_primer: self.force_metadata_primer,
            sem: self.sem.clone(),
            needs_time: self.needs_time,
            force_refresh,
            primer_range: range.map(str::to_owned),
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
    /// The range this fetch was spawned for. The primer keeps only each
    /// package's newest releases, so it often lacks an older major a range
    /// pins (`typescript@^5` behind nightlies, `next@15` behind canaries).
    /// Answering from it anyway sends the resolver back for the full
    /// document one package at a time, so such a fetch goes to the
    /// registry instead.
    primer_range: Option<String>,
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
        // requested version: a 304 cannot fill in a capped primer's history.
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
    let offline = client.network_mode() != aube_registry::NetworkMode::Online;
    // `--prefer-offline` and `--offline` take any cached entry, but the
    // registry client leaves a primer seed to this function: it has no publish
    // times. Without a policy that reads them, it answers like any other entry,
    // even when this build's primer is empty or lacks the package.
    if offline
        && !force_refresh
        && primer_inputs.cutoff.is_none()
        && !primer_inputs.needs_publish_times
        && let Some(seed) = cached.take_primer_seed()
    {
        // The seed holds the primer's capped version list, so a range it
        // cannot satisfy must still reach the registry, as for the primer.
        // Exact fetches stay disk answers: they check for their version.
        let source = if required_version.is_none() {
            FetchSource::Primer
        } else {
            FetchSource::Disk
        };
        return Ok((name, seed.into(), source, None));
    }
    // A stale primer seed holds only what the primer holds. When the primer
    // answers the cutoff, revalidating it would ask the registry a question
    // the install that wrote it answered without one. Offline, the primer
    // answers in the seed's place so its publish-time checks apply.
    let primer_seed_answers =
        cached.is_primer_seed() && (primer_inputs.primer_answers_cutoff || offline);
    let primer_eligible = allow_primer && !force_refresh && (!cached.stale || primer_seed_answers);
    // An exact fetch needs one release, so its answer stays in memory:
    // writing the capped primer to the shared cache could replace a full
    // response another install has just written.
    if primer_eligible
        && let Some(fetched) = fetch_primer(&primer_inputs, None, required_version.is_none())
    {
        return Ok(fetched);
    }
    // A primer seed's validators would let a `304` hand back its capped
    // history as the registry's answer, and the resolver would then report no
    // matching version. When that history cannot satisfy the range, ask the
    // registry unconditionally.
    let bypass_seed = cached.is_primer_seed()
        && primer_inputs.primer_range.as_deref().is_some_and(|range| {
            cached
                .retained_packument()
                .is_some_and(|seed| !satisfies_range(seed, range))
        });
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
            Some(dir) if force_refresh || bypass_seed => {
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
        if bypass_seed {
            client
                .refresh_packument_cached(&name, dir)
                .await
                .map(Into::into)
        } else {
            client
                .fetch_packument_cached_after_lookup(&name, dir, cached)
                .await
                .map(Into::into)
        }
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
            if primer_fallback
                && let Some(fetched) = fetch_primer(&primer_inputs, required_version, false)
            {
                return Ok(fetched);
            }
            // Other ranges share this fetch, and the primer may satisfy them.
            // Answer as it would have without this fetch's range: a range it
            // cannot satisfy still takes the resolver's refetch on no match.
            if primer_eligible && primer_inputs.primer_range.is_some() {
                let mut any_range = primer_inputs.clone();
                any_range.primer_range = None;
                if let Some(fetched) = fetch_primer(&any_range, None, false) {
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

fn fetch_primer(
    inputs: &FetchInputs,
    required_version: Option<&str>,
    seed_cache: bool,
) -> Option<FetchResult> {
    let FetchInputs {
        name,
        client,
        cache_dir,
        full_cache_dir,
        primer_covers_cutoff,
        cutoff,
        needs_publish_times,
        trust_needs_history,
        force_metadata_primer,
        needs_time,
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
        if inputs
            .primer_range
            .as_deref()
            .is_some_and(|range| !satisfies_range(&packument, range))
        {
            return None;
        }
        if *force_metadata_primer {
            for version in packument.versions.values_mut() {
                let tarball = client.tarball_url(&version.name, &version.version);
                version.dist = version.dist.take().map(|mut dist| {
                    dist.tarball = tarball;
                    dist
                });
            }
        }
        // Error fallbacks stay in memory: they must not replace an existing
        // authoritative inventory with the primer's capped history.
        //
        // Seeds carry no validators. The registry's `304` for them would vouch
        // for the whole document, re-stamping the capped history as complete
        // and fresh, so revalidating a seed always downloads the document.
        if seed_cache && *needs_time {
            if let Some(dir) = full_cache_dir.as_ref() {
                client.seed_full_packument_cache(name, dir, &packument, None, None, false);
            }
        } else if seed_cache && let Some(dir) = cache_dir.as_ref() {
            client.seed_packument_cache(name, dir, &packument, None, None, false);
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
/// it declares: a cache entry past its freshness window, the capped primer
/// seed a previous install wrote stale on purpose, or the bundled primer.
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
    Ok(fetch_primer(&declarations, Some(version), false)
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

    /// A stale primer seed and the primer agree, so when the primer answers
    /// the `minimumReleaseAge` cutoff the next install reuses the primer, as
    /// the install that seeded it did. Without a cutoff it still revalidates.
    #[tokio::test]
    async fn stale_primer_seed_reuses_the_primer_only_under_a_covered_cutoff() {
        // The registry last changed the package at its `modified` time, so
        // every release the primer holds is at least that old.
        let Some((name, primer, cutoff)) =
            crate::primer::popular_package_names()
                .lines()
                .find_map(|name| {
                    let primer = crate::primer::get(name)?.packument();
                    let modified = primer.modified.clone()?;
                    Some((name, primer, modified))
                })
        else {
            return;
        };
        let cutoff = cutoff.as_str();
        if !crate::primer::covers_cutoff(cutoff) {
            return;
        }
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&primer).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        client.seed_full_packument_cache(name, cache.path(), &primer, None, None, false);
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_fetch(name, None, Some(cutoff), false);
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = scheduler.join_next().await
        else {
            panic!("full fetch under a cutoff did not complete");
        };
        assert!(matches!(source, FetchSource::Primer));
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        scheduler.ensure_fetch(name, None, None, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = scheduler.join_next().await
        else {
            panic!("full fetch without a cutoff did not complete");
        };
        assert!(!matches!(source, FetchSource::Primer));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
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

    /// A primer seed an earlier install wrote to disk holds the same untimed
    /// releases, and `--prefer-offline` / `--offline` would otherwise take it
    /// as an answer. It gets the same publish-time checks as the primer.
    #[tokio::test]
    async fn cached_primer_seed_cannot_answer_a_cutoff_before_its_changes_offline() {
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
            client.seed_full_packument_cache(name, cache.path(), &primer, None, None, false);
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

    /// Without a cutoff, `--prefer-offline` keeps answering from a primer seed
    /// without asking the registry.
    #[tokio::test]
    async fn cached_primer_seed_answers_prefer_offline_without_a_cutoff() {
        let name = "untimed-prefer-offline-demo";
        let (_seed, primer, registry_doc) =
            untimed_primer_package(name, "2000-01-01T00:00:00.000Z");
        let (registry, requests, server) =
            serve_registry(serde_json::to_vec(&registry_doc).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(
            RegistryClient::new(&registry)
                .with_network_mode(aube_registry::NetworkMode::PreferOffline),
        );
        client.seed_full_packument_cache(name, cache.path(), &primer, None, None, false);
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf())
            .with_force_metadata_primer(true);
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

        scheduler.ensure_fetch(name, None, None, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, packument, _, _))))) = scheduler.join_next().await
        else {
            panic!("full fetch did not complete");
        };
        assert_eq!(packument.versions.len(), primer.versions.len());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        server.abort();
    }

    /// Without a cutoff, an offline install takes a primer seed like any other
    /// cached entry, even when this build's primer does not carry the package.
    #[tokio::test]
    async fn cached_primer_seed_answers_offline_without_a_cutoff_or_a_primer_entry() {
        let name = "not-in-any-primer-demo";
        assert!(crate::primer::get(name).is_none());
        let seed: Packument = serde_json::from_value(serde_json::json!({
            "name": name,
            "versions": {"1.0.0": {"name": name, "version": "1.0.0"}},
            "dist-tags": {"latest": "1.0.0"}
        }))
        .unwrap();
        for mode in [
            aube_registry::NetworkMode::PreferOffline,
            aube_registry::NetworkMode::Offline,
        ] {
            let cache = tempfile::tempdir().unwrap();
            let client =
                Arc::new(RegistryClient::new("https://registry.npmjs.org").with_network_mode(mode));
            client.seed_full_packument_cache(name, cache.path(), &seed, None, None, false);
            let resolver = Resolver::new(Arc::clone(&client))
                .with_packument_full_cache(cache.path().to_path_buf());
            let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);

            scheduler.ensure_fetch(name, None, None, false);
            let Some(Ok((FetchKey::Full(_), Ok((_, packument, source, _))))) =
                scheduler.join_next().await
            else {
                panic!("{mode:?}: full fetch did not answer from the seed");
            };
            // Answered locally; marked as the primer so a range outside the
            // capped list still reaches the registry.
            assert_eq!(source, FetchSource::Primer, "{mode:?}");
            assert!(packument.versions.contains_key("1.0.0"), "{mode:?}");

            scheduler.ensure_exact_optional_fetch(name, "1.0.0", None, false);
            let Some(Ok((FetchKey::Exact(..), Ok((_, packument, _, _))))) =
                scheduler.join_next().await
            else {
                panic!("{mode:?}: exact fetch did not answer from the seed");
            };
            assert!(packument.versions.contains_key("1.0.0"), "{mode:?}");
        }
    }

    /// A seed holds the primer's capped version list, so a range it cannot
    /// satisfy under `--prefer-offline` still asks the registry, as a range
    /// the primer itself cannot satisfy does.
    #[tokio::test]
    async fn prefer_offline_range_outside_a_cached_seed_asks_the_registry() {
        let name = "not-in-any-primer-demo";
        let seed: Packument = serde_json::from_value(serde_json::json!({
            "name": name,
            "versions": {"1.0.0": {"name": name, "version": "1.0.0"}},
            "dist-tags": {"latest": "1.0.0"}
        }))
        .unwrap();
        let mut full = seed.clone();
        let mut newer = full.versions["1.0.0"].clone();
        newer.version = "2.0.0".to_string();
        full.versions.insert("2.0.0".to_string(), newer);
        full.dist_tags
            .insert("latest".to_string(), "2.0.0".to_string());
        for version in ["1.0.0", "2.0.0"] {
            full.time
                .insert(version.to_string(), "2020-01-01T00:00:00.000Z".to_string());
        }
        let (registry, requests, server) = serve_registry(serde_json::to_vec(&full).unwrap()).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(
            RegistryClient::new(&registry)
                .with_network_mode(aube_registry::NetworkMode::PreferOffline),
        );
        client.seed_full_packument_cache(name, cache.path(), &seed, None, None, false);
        let mut resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf());
        let mut manifest = aube_manifest::PackageJson::default();
        manifest.dependencies.insert(name.into(), "^2.0.0".into());

        let graph = resolver.resolve(&manifest, None).await.unwrap();
        assert!(
            graph
                .packages
                .values()
                .any(|pkg| pkg.name == name && pkg.version == "2.0.0")
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    /// Offline, an exact optional fetch can fall back to the primer, which
    /// answers when its publish-time checks pass. `trustPolicy=no-downgrade`
    /// needs registry history the primer lacks, so it keeps the primer out.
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
        client.seed_full_packument_cache(name, cache.path(), &primer, None, None, false);

        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), true);
        scheduler.ensure_exact_optional_fetch(name, &version, Some(&cutoff), false);
        let Some(Ok((FetchKey::Exact(..), result))) = scheduler.join_next().await else {
            panic!("offline exact fetch under no-downgrade did not complete");
        };
        assert!(result.is_err(), "no-downgrade took the primer's answer");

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

    /// A seed written to the packument cache holds only the primer's newest
    /// releases. Revalidating it must download the document: a `304` would
    /// return the capped history as the registry's complete answer.
    #[tokio::test]
    async fn primer_seed_written_to_the_cache_is_never_revalidated() {
        let name = "primer-seed-validators-demo";
        let live = serde_json::to_vec(&serde_json::json!({
            "name": name,
            "dist-tags": {"latest": "2.0.0"},
            "versions": {
                "1.0.0": {"name": name, "version": "1.0.0"},
                "2.0.0": {"name": name, "version": "2.0.0"}
            },
            "time": {
                "1.0.0": "2024-01-01T00:00:00.000Z",
                "2.0.0": "2024-02-01T00:00:00.000Z"
            }
        }))
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let conditional = Arc::new(AtomicUsize::new(0));
        let server = {
            let conditional = Arc::clone(&conditional);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let live = live.clone();
                    let conditional = Arc::clone(&conditional);
                    tokio::spawn(async move {
                        let mut buf = [0_u8; 4096];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                        if request.contains("if-none-match")
                            || request.contains("if-modified-since")
                        {
                            conditional.fetch_add(1, Ordering::Relaxed);
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"live\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            live.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&live).await;
                    });
                }
            })
        };
        // An older primer carried the full document's validators.
        let _seed = crate::primer::inject_test_seed(
            name,
            serde_json::json!({"e": "\"live\"", "lm": "Thu, 01 Feb 2024 00:00:00 GMT", "p": {
                "n": name,
                "m": "2024-02-01T00:00:00.000Z",
                "d": {"latest": "2.0.0"},
                "v": [{"v": "2.0.0", "t": "2024-02-01T00:00:00.000Z"}]
            }}),
        );
        for needs_time in [true, false] {
            let cache = tempfile::tempdir().unwrap();
            let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)))
                .with_force_metadata_primer(true);
            let resolver = if needs_time {
                resolver.with_packument_full_cache(cache.path().to_path_buf())
            } else {
                resolver.with_packument_cache(cache.path().to_path_buf())
            };
            let mut seeding =
                FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
            seeding.ensure_fetch(name, None, None, false);
            let Some(Ok((_, Ok((_, _, source, _))))) = seeding.join_next().await else {
                panic!("seeding fetch did not complete");
            };
            assert_eq!(source, FetchSource::Primer);

            // Without a covered cutoff the stale seed is revalidated.
            let mut revalidating =
                FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);
            revalidating.ensure_fetch(name, None, Some("9999-12-31T23:59:59.999Z"), false);
            let Some(Ok((_, Ok((_, packument, source, _))))) = revalidating.join_next().await
            else {
                panic!("revalidating fetch did not complete");
            };
            let label = format!("needs_time: {needs_time}");
            assert_eq!(source, FetchSource::Network, "{label}");
            assert!(packument.versions.contains_key("1.0.0"), "{label}");
            assert_eq!(conditional.load(Ordering::Relaxed), 0, "{label}");
        }
        server.abort();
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

    /// A seed written from the primer keeps the primer's validators. When its
    /// capped history cannot satisfy the range, a `304` must not pass that
    /// history off as the registry's, so the request goes out unconditional
    /// and its response replaces the seed with the registry's caching policy.
    #[tokio::test]
    async fn primer_seed_that_cannot_satisfy_the_range_is_not_revalidated() {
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
                client.seed_full_packument_cache(
                    "seeded-demo",
                    cache.path(),
                    &seed,
                    Some("\"seed\""),
                    None,
                    false,
                );
                Resolver::new(Arc::clone(&client))
                    .with_packument_full_cache(cache.path().to_path_buf())
            } else {
                client.seed_packument_cache(
                    "seeded-demo",
                    cache.path(),
                    &seed,
                    Some("\"seed\""),
                    None,
                    false,
                );
                Resolver::new(Arc::clone(&client)).with_packument_cache(cache.path().to_path_buf())
            };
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
            assert!(!written.is_primer_seed());
            server.abort();
        }
    }

    /// A `304` for a seed's validators answers the range the seed satisfies
    /// but leaves the entry a seed, so it never stands in as complete
    /// registry metadata for a later install or overwrites a newer entry.
    #[tokio::test]
    async fn revalidated_primer_seed_stays_a_seed() {
        let seed: Packument = serde_json::from_value(serde_json::json!({
            "name": "seeded-demo",
            "versions": { "2.0.0": { "name": "seeded-demo", "version": "2.0.0" } },
            "dist-tags": { "latest": "2.0.0" },
            "time": { "2.0.0": "2024-02-01T00:00:00.000Z" }
        }))
        .unwrap();
        for needs_time in [true, false] {
            let (registry, conditional, server) = serve_conditional_registry(Vec::new()).await;
            let cache = tempfile::tempdir().unwrap();
            let client = Arc::new(RegistryClient::new(&registry));
            let resolver = if needs_time {
                client.seed_full_packument_cache(
                    "seeded-demo",
                    cache.path(),
                    &seed,
                    Some("\"seed\""),
                    None,
                    false,
                );
                Resolver::new(Arc::clone(&client))
                    .with_packument_full_cache(cache.path().to_path_buf())
            } else {
                client.seed_packument_cache(
                    "seeded-demo",
                    cache.path(),
                    &seed,
                    Some("\"seed\""),
                    None,
                    false,
                );
                Resolver::new(Arc::clone(&client)).with_packument_cache(cache.path().to_path_buf())
            };
            let mut scheduler =
                FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), needs_time);

            scheduler.ensure_fetch("seeded-demo", Some("^2"), None, false);
            let Some(Ok((_, Ok((_, packument, _, _))))) = scheduler.join_next().await else {
                panic!("fetch did not complete (needs_time={needs_time})");
            };
            assert!(packument.versions.contains_key("2.0.0"));
            assert_eq!(conditional.load(Ordering::Relaxed), 1);
            let retained = if needs_time {
                client.cached_full_packument_lookup("seeded-demo", cache.path())
            } else {
                client.cached_packument_lookup("seeded-demo", cache.path())
            };
            assert!(
                retained.is_primer_seed(),
                "304 re-stamped the seed (needs_time={needs_time})"
            );
            server.abort();
        }
    }

    /// A concurrent revalidation can re-stamp a capped seed as fresh just
    /// before a refresh takes the single-flight lock; the refresh must still
    /// ask the registry rather than return that entry.
    #[tokio::test]
    async fn refresh_ignores_a_fresh_cached_entry() {
        let capped: Packument = serde_json::from_value(serde_json::json!({
            "name": "seeded-demo",
            "versions": { "2.0.0": { "name": "seeded-demo", "version": "2.0.0" } },
            "dist-tags": { "latest": "2.0.0" }
        }))
        .unwrap();
        let live = serde_json::to_vec(&serde_json::json!({
            "name": "seeded-demo",
            "versions": {
                "1.0.0": { "name": "seeded-demo", "version": "1.0.0" },
                "2.0.0": { "name": "seeded-demo", "version": "2.0.0" }
            },
            "dist-tags": { "latest": "2.0.0" }
        }))
        .unwrap();
        let (registry, conditional, server) = serve_conditional_registry(live).await;
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new(&registry);
        client.seed_packument_cache(
            "seeded-demo",
            cache.path(),
            &capped,
            Some("\"seed\""),
            None,
            true,
        );

        let refreshed = client
            .refresh_packument_cached("seeded-demo", cache.path())
            .await
            .unwrap();
        assert!(refreshed.versions.contains_key("1.0.0"));
        assert_eq!(conditional.load(Ordering::Relaxed), 0);
        server.abort();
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
                        .filter_map(|v| node_semver::Version::parse(v).ok())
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
