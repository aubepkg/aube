//! BFS resolution driver.
//!
//! Bundles the per-resolution accumulators that used to live as
//! function-local variables in `Resolver::resolve_workspace`. The
//! driver borrows the parent `Resolver` for its mutable cache + read
//! hook plus all read-only configuration, while owning the state that
//! gets walked / mutated during the BFS itself: the queue, the
//! `resolved` graph, the time-based cutoff bookkeeping, the catalog
//! picks, the fetch scheduler, etc.
//!
//! Splitting this out turns `resolve_workspace` from a 2,000-line
//! function-with-macros into a thin orchestrator that constructs a
//! `ResolveDriver` and calls `run`. The per-task body still lives in
//! one method (`process_task`) for now — the per-branch dispatch
//! inside it (preprocess → local-source → workspace-link →
//! sibling-dedupe → lockfile-reuse → fetch-and-pick) is staged for a
//! later refactor.

use super::fetch::{FetchKey, FetchScheduler, TrustHistory};
use super::seed::seed_direct_deps;
use super::vulnerable::{is_vulnerable, prefer_non_vulnerable_pick};
use crate::local_source::{
    dep_path_for, is_non_registry_specifier, read_local_manifest, rebase_local,
    resolve_exec_manifest, resolve_git_source, resolve_remote_tarball, should_block_exotic_subdep,
};
use crate::locked_index::LockedIndex;
use crate::package_ext::{
    apply_package_extensions, apply_package_extensions_to_deps, pick_override_spec,
};
use crate::semver_util::{PickResult, version_satisfies};
use crate::{
    Error, ExoticSubdepDetails, FxHashMap, FxHashSet, ResolutionMode, ResolveTask, ResolvedPackage,
    Resolver, error, is_deprecation_allowed, is_supported,
};
use aube_lockfile::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::adaptive::{AdaptiveLimit, PersistentState};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) struct ResolveDriver<'a> {
    resolver: &'a mut Resolver,
    existing: Option<&'a LockfileGraph>,
    workspace_packages: &'a HashMap<String, String>,
    /// Workspace member name → importer path, for peer wiring.
    workspace_links: BTreeMap<String, String>,

    /// Borrowed set of names present in the existing lockfile. Used as
    /// a prefetch gate so packuments that will hit the lockfile-reuse
    /// path never burn a tokio spawn. Strictly an optimization — the
    /// wait-for-fetch loop calls `ensure_fetch` unconditionally.
    existing_names: FxHashSet<&'a str>,
    /// By-name index over `existing`'s packages. Collapses the three
    /// per-task `existing.packages.values().find(..)` scans (lockfile
    /// reuse, the `locked_version` hint, local-source integrity) from
    /// `O(lockfile)` to a single name-bucket lookup. Buckets preserve
    /// `BTreeMap::values()` order so the first match is identical to
    /// what a linear scan returns. Empty when `existing` is `None`.
    locked_index: LockedIndex<'a>,
    /// Each importer's locked package for each of its direct deps, keyed by
    /// `(importer, name)`. A root task reuses that version while it still
    /// satisfies the range, as pnpm does, rather than whichever locked
    /// version of the name sorts first.
    /// The edge's recorded specifier rides along so a changed spec (a new
    /// range, alias target or source) doesn't inherit the old pick.
    locked_importer_pkgs: FxHashMap<(&'a str, &'a str), LockedRootDep<'a>>,
    /// Per-importer set of declared dep names (`dependencies` ∪
    /// `devDependencies` ∪ `optionalDependencies`). Consulted by the
    /// peer-dep enqueue path to suppress `auto-install-peers` when the
    /// importer (or root, under `resolve-peers-from-workspace-root`)
    /// has already declared the peer.
    importer_declared_dep_names: BTreeMap<String, BTreeSet<String>>,
    /// Packages reached from surviving roots without following ambiguous
    /// optional-peer edges. These can supply peers without metadata fetches.
    independent_locked_packages: FxHashSet<String>,
    /// Providers already retained only through optional edges in the old lockfile.
    optional_only_locked_packages: FxHashSet<String>,
    /// A registry version shared by aliases must run readPackage only once
    /// when refreshing the declarations missing from a snapshot.
    refreshed_dependency_metadata: FxHashMap<(String, String), aube_registry::VersionMetadata>,
    /// Locked releases whose declarations `prefetch_locked_declarations`
    /// requested. Their cached responses hydrate those declarations in
    /// whichever wait loop receives them.
    prefetched_declarations: FxHashSet<(String, String)>,
    /// Raw declarations for those releases that landed while another task
    /// waited. `readPackage` runs only once the owning task reuses its lock,
    /// after its own skip checks.
    prefetched_raw_metadata: FxHashMap<(String, String), aube_registry::VersionMetadata>,

    /// Locked packages keyed by dep_path. The output graph's packages
    /// field.
    resolved: BTreeMap<String, LockedPackage>,
    /// `name → resolved versions seen this run`. Drives sibling dedupe.
    /// Pre-sized for typical monorepo (5000-dep graphs take one grow).
    resolved_versions: FxHashMap<String, Vec<String>>,
    /// Importer paths → direct dep records, populated as root tasks
    /// resolve.
    importers: BTreeMap<String, Vec<DirectDep>>,
    /// BFS queue of pending tasks. Seeded with the direct deps from
    /// every importer; the per-task body pushes transitives as it
    /// resolves.
    queue: VecDeque<ResolveTask>,
    /// dep_paths whose package has been written into `resolved` and
    /// whose transitives have been enqueued. The set holds `Arc<str>`
    /// so frequent re-checks against the same dep_path don't trigger
    /// allocations.
    visited: FxHashSet<Arc<str>>,
    /// Round-tripped to the lockfile's top-level `time:` block.
    /// Populated opportunistically from whatever packuments we fetch:
    /// empty when the metadata omits `time` (corgi from npmjs.org in
    /// default mode), filled otherwise.
    resolved_times: BTreeMap<String, String>,
    /// Per-importer record of optionals dropped on this run (platform
    /// mismatch or `pnpm.ignoredOptionalDependencies`).
    skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>>,
    /// Packument fetches that failed (registry 404, network error, etc.),
    /// keyed by request identity. Errors are stored here instead of
    /// propagated from `join_next` so a failed fetch for one package
    /// doesn't crash the wrong task or suppress another exact version.
    /// Checked after the fetch-wait loop to decide skip (optional) vs
    /// propagate (required).
    failed_fetches: FxHashMap<FetchKey, Error>,
    trust_histories: FxHashMap<String, TrustHistory>,
    /// Per name, the primer seed's registry stamp and the trust anchors for
    /// the releases it leaves out. `None` when the primer has no seed.
    primer_trust_anchors: FxHashMap<String, Option<(Option<String>, crate::trust::TrustAnchors)>>,
    /// Catalog picks gathered as the BFS rewrites `catalog:` task
    /// ranges. Outer key: catalog name. Inner: package name → spec.
    catalog_picks: BTreeMap<String, BTreeMap<String, String>>,
    /// Transitives parked while the TimeBased cutoff is still pending
    /// (i.e. wave 0 of direct deps hasn't finished). Re-enqueued in
    /// FIFO order once the cutoff fires.
    deferred_transitives: Vec<ResolveTask>,

    /// ISO-8601 UTC cutoff string used by the version picker. Seeded
    /// from `minimum_release_age` for supply-chain mitigation;
    /// extended by the TimeBased cutoff once wave 0 resolves.
    published_by: Option<String>,
    /// The TimeBased-resolution component of the cutoff, kept separate
    /// from the merged `published_by`. `None` until wave 0 fires the
    /// time-based wall (and stays `None` when time-based mode is off).
    /// Acts as a hard floor that even `minimumReleaseAgeExclude`-exempt
    /// versions must clear — the exclude relaxes only the
    /// minimumReleaseAge age-gate, never the time-based wall.
    time_cutoff: Option<String>,
    /// Direct deps still awaiting a terminal outcome (resolved,
    /// dropped, or filtered). Drops to zero once wave 0 completes and
    /// triggers the TimeBased cutoff computation.
    direct_deps_pending: usize,
    /// True when the TimeBased cutoff hasn't been computed yet. While
    /// true, transitives that reach the version-pick step are parked
    /// in `deferred_transitives`.
    cutoff_pending: bool,
    /// True when the resolver needs the packument's `time:` map (and
    /// must therefore take the full-packument path).
    needs_time: bool,

    packument_fetch_count: u32,
    packument_fetch_time: Duration,
    lockfile_reuse_count: u32,

    fetcher: FetchScheduler,
    /// (Persistent-state arc, semaphore arc) — the cross-run
    /// concurrency limiter state. `None` when the cross-run store
    /// isn't available; `Some` keeps the handles alive so we can
    /// persist the converged operating point at the end of `run`.
    packument_persist_handle: Option<(Arc<PersistentState>, Arc<AdaptiveLimit>)>,
}

impl<'a> ResolveDriver<'a> {
    pub(crate) fn new(
        resolver: &'a mut Resolver,
        manifests: &[(String, PackageJson)],
        existing: Option<&'a LockfileGraph>,
        workspace_packages: &'a HashMap<String, String>,
    ) -> Self {
        let mut queue: VecDeque<ResolveTask> = VecDeque::with_capacity(512);
        let mut importers: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
        let importer_declared_dep_names: BTreeMap<String, BTreeSet<String>> = manifests
            .iter()
            .map(|(importer_path, manifest)| {
                let mut names: BTreeSet<String> = manifest
                    .dependencies
                    .keys()
                    .chain(manifest.dev_dependencies.keys())
                    .chain(manifest.optional_dependencies.keys())
                    .cloned()
                    .collect();
                if resolver.auto_install_peers {
                    names.extend(
                        manifest
                            .peer_dependencies
                            .keys()
                            .filter(|name| !manifest.peer_dependency_is_optional(name))
                            .cloned(),
                    );
                }
                (importer_path.clone(), names)
            })
            .collect();
        // ISO-8601 UTC cutoff string. npm's registry `time` map uses
        // `Z`-suffixed UTC timestamps throughout, which sort
        // lexicographically — so a raw `String` doubles as a
        // comparable instant without pulling in a date library.
        let published_by: Option<String> = resolver
            .minimum_release_age
            .as_ref()
            .and_then(|m| m.cutoff());
        if let Some(c) = published_by.as_deref() {
            tracing::debug!("minimumReleaseAge cutoff: {}", c);
        }

        seed_direct_deps(
            manifests,
            &resolver.ignored_optional_dependencies,
            resolver.auto_install_peers,
            &mut queue,
            &mut importers,
        );
        let independent_locked_packages = independent_locked_packages(existing, &queue, resolver);
        let optional_only_locked_packages = optional_only_locked_packages(existing, resolver);

        // Adaptive packument concurrency. Loaded from the cross-run
        // persistent store when available so the limiter resumes the
        // converged operating point of the previous run instead of
        // cold ramping. Falls back to seed 256 (h2 stream cap) on a
        // fresh install. Floor 4 keeps progress under continuous
        // throttling. User-configured `networkConcurrency` is honored
        // as the seed.
        let packument_seed = resolver.packument_network_concurrency.unwrap_or(256).max(4);
        let packument_max = packument_seed.max(256);
        let persistent = aube_util::adaptive::global_persistent_state();
        let shared_semaphore = match persistent.as_ref() {
            Some(state) => AdaptiveLimit::from_persistent(
                state,
                "packument:default",
                packument_seed,
                4,
                packument_max,
            ),
            None => AdaptiveLimit::new(packument_seed, 4, packument_max),
        };
        let packument_persist_handle = persistent
            .as_ref()
            .map(|p| (Arc::clone(p), Arc::clone(&shared_semaphore)));
        // Hedged packument requests take their permits from the same
        // limiter, so duplicates never push past its current limit.
        resolver.client.set_hedge_limiter(
            aube_registry::client::HedgeKind::Metadata,
            Some(Arc::clone(&shared_semaphore)),
        );

        // Time-based mode and `minimumReleaseAge` both need the
        // packument's `time:` map. `registry-supports-time-field=true`
        // lets the cheaper abbreviated path stay on the hot path.
        let needs_time = super::fetch::policy_reads_publish_times(resolver)
            && !resolver.registry_supports_time_field;

        let direct_deps_pending = queue.len();
        let cutoff_pending = resolver.resolution_mode == ResolutionMode::TimeBased;
        let fetcher = FetchScheduler::new(resolver, shared_semaphore, needs_time);

        let existing_names: FxHashSet<&'a str> = existing
            .map(|g| g.packages.values().map(|p| p.name.as_str()).collect())
            .unwrap_or_default();
        let locked_index = LockedIndex::new(existing);
        let locked_importer_pkgs = locked_importer_pkgs(existing);

        let workspace_links: BTreeMap<String, String> = manifests
            .iter()
            .filter(|(path, _)| path != ".")
            .filter_map(|(path, manifest)| {
                let name = manifest.name.as_ref()?;
                workspace_packages
                    .contains_key(name)
                    .then(|| (name.clone(), path.clone()))
            })
            .collect();

        Self {
            resolver,
            existing,
            workspace_packages,
            workspace_links,
            existing_names,
            locked_index,
            locked_importer_pkgs,
            importer_declared_dep_names,
            independent_locked_packages,
            optional_only_locked_packages,
            refreshed_dependency_metadata: FxHashMap::default(),
            prefetched_declarations: FxHashSet::default(),
            prefetched_raw_metadata: FxHashMap::default(),
            resolved: BTreeMap::new(),
            resolved_versions: FxHashMap::with_capacity_and_hasher(1024, Default::default()),
            importers,
            queue,
            visited: FxHashSet::with_capacity_and_hasher(2048, Default::default()),
            resolved_times: BTreeMap::new(),
            skipped_optional_dependencies: BTreeMap::new(),
            failed_fetches: FxHashMap::default(),
            trust_histories: FxHashMap::default(),
            primer_trust_anchors: FxHashMap::default(),
            catalog_picks: BTreeMap::new(),
            deferred_transitives: Vec::new(),
            published_by,
            time_cutoff: None,
            direct_deps_pending,
            cutoff_pending,
            needs_time,
            packument_fetch_count: 0,
            packument_fetch_time: Duration::ZERO,
            lockfile_reuse_count: 0,
            fetcher,
            packument_persist_handle,
        }
    }

    pub(crate) async fn run(mut self) -> Result<LockfileGraph, Error> {
        let resolve_start = Instant::now();
        self.seed_initial_prefetches();
        self.bfs_loop().await?;
        self.fetcher.drain().await;

        let resolve_elapsed = resolve_start.elapsed();
        tracing::debug!(
            "resolver: {:.1?} total, {} packuments fetched ({:.1?} wall), {} reused from lockfile, {} packages resolved",
            resolve_elapsed,
            self.packument_fetch_count,
            self.packument_fetch_time,
            self.lockfile_reuse_count,
            self.resolved.len()
        );
        let resolved_count = self.resolved.len();
        let lockfile_reuse_count = self.lockfile_reuse_count;
        let packument_fetch_count = self.packument_fetch_count;
        let packument_cache_count = self.resolver.cache.len();
        let packument_version_count: usize = self
            .resolver
            .cache
            .values()
            .map(|packument| packument.versions.len())
            .sum();
        aube_util::diag::instant_lazy(aube_util::diag::Category::Resolver, "decision_mix", || {
            format!(
                r#"{{"resolved":{},"lockfile_reused":{},"packuments_fetched":{},"packuments_cached":{},"packument_versions_cached":{}}}"#,
                resolved_count,
                lockfile_reuse_count,
                packument_fetch_count,
                packument_cache_count,
                packument_version_count
            )
        });

        let contextualized = self.resolver.finalize_resolved_graph(
            self.importers,
            self.resolved,
            &self.resolved_versions,
            self.resolved_times,
            self.skipped_optional_dependencies,
            self.catalog_picks,
            self.workspace_links,
        )?;
        if let Some((state, sem)) = self.packument_persist_handle {
            sem.persist(&state, "packument:default");
        }
        Ok(contextualized)
    }

    /// True when the importer, the workspace root (if peers resolve
    /// from it), or an ancestor of `task` already supplies `dep_name`,
    /// so the peer needs no auto-install task of its own.
    fn peer_supplied_by_scope(&self, task: &ResolveTask, dep_name: &str) -> bool {
        let importer_declares_peer = self
            .importer_declared_dep_names
            .get(&task.importer)
            .is_some_and(|names| names.contains(dep_name));
        let root_declares_peer = self.resolver.resolve_peers_from_workspace_root
            && task.importer != "."
            && self
                .importer_declared_dep_names
                .get(".")
                .is_some_and(|names| names.contains(dep_name));
        let peer_dep_is_ancestor = task.ancestors.iter().any(|(name, _)| name == dep_name);
        importer_declares_peer || root_declares_peer || peer_dep_is_ancestor
    }

    /// Fire prefetches for every seeded root dep up front, so their
    /// packuments are already in flight by the time the first task is
    /// popped.
    fn seed_initial_prefetches(&mut self) {
        for task in self.queue.iter() {
            // Time-aware resolution needs publish times and trust evidence
            // from package history. Exact optionals use the compact-history
            // path so every platform variant can stay in the lockfile without
            // retaining every release's dependency metadata.
            if self.needs_time
                && task.dep_type == DepType::Optional
                && aube_util::semver::Version::parse(&task.range).is_ok()
            {
                let ready = self
                    .resolver
                    .cache
                    .get(task.name.as_str())
                    .is_some_and(|packument| packument.versions.contains_key(&task.range));
                if !ready {
                    self.fetcher.ensure_exact_optional_fetch(
                        task.name.as_str(),
                        task.range.as_str(),
                        self.published_by.as_deref(),
                        false,
                    );
                }
                continue;
            }
            if !self.resolver.is_prefetchable(
                task.name.as_str(),
                task.range.as_str(),
                self.workspace_packages,
            ) {
                continue;
            }
            if self.existing_names.contains(task.name.as_str()) {
                continue;
            }
            if !self.resolver.cache.contains_key(task.name.as_str()) {
                self.fetcher.ensure_fetch(
                    task.name.as_str(),
                    self.resolver
                        .primer_range_hint(task.name.as_str(), task.range.as_str()),
                    self.published_by.as_deref(),
                    false,
                );
            }
        }
        let roots: Vec<(String, String)> = self
            .queue
            .iter()
            .map(|task| (task.name.clone(), task.range.clone()))
            .collect();
        for (name, range) in roots {
            self.prefetch_locked_declarations(&name, &range);
        }
    }

    /// Decrement the pending-directs counter when a root task reaches
    /// a terminal state. Used by the TimeBased cutoff trigger at the
    /// top of the outer loop.
    fn note_root_done(&mut self) {
        if self.direct_deps_pending > 0 {
            self.direct_deps_pending -= 1;
        }
    }

    /// Spawn a packument fetch via the scheduler if one isn't already
    /// running for `name` and the packument isn't already cached.
    ///
    /// Gated *only* on in-flight + cache — callers that want to skip
    /// prefetching names already covered by the lockfile check
    /// `existing_names` explicitly before invoking this.
    /// `range` must be `None` unless it passed `Resolver::is_prefetchable`;
    /// see [`FetchScheduler::ensure_fetch`].
    fn ensure_fetch(&mut self, name: &str, range: Option<&str>) {
        let force_refresh = self.trust_histories.contains_key(name);
        let needs_full = !self.resolver.cache.contains_key(name) || force_refresh;
        let key = FetchKey::Full(name.to_string());
        if needs_full && !self.failed_fetches.contains_key(&key) {
            self.fetcher
                .ensure_fetch(name, range, self.published_by.as_deref(), force_refresh);
        }
    }

    fn ensure_exact_optional_fetch(&mut self, name: &str, version: &str) {
        let ready = self
            .resolver
            .cache
            .get(name)
            .is_some_and(|packument| packument.versions.contains_key(version));
        let key = FetchKey::Exact(name.to_string(), version.to_string());
        if !ready && !self.failed_fetches.contains_key(&key) {
            self.fetcher.ensure_exact_optional_fetch(
                name,
                version,
                self.published_by.as_deref(),
                false,
            );
        }
    }

    /// Like [`Self::ensure_exact_optional_fetch`], for a release the lockfile
    /// already selects: only its declarations are needed, so a local copy
    /// too stale to resolve ranges against still answers.
    fn ensure_locked_declarations_fetch(&mut self, name: &str, version: &str) {
        let ready = self
            .resolver
            .cache
            .get(name)
            .is_some_and(|packument| packument.versions.contains_key(version));
        let key = FetchKey::Exact(name.to_string(), version.to_string());
        if !ready && !self.failed_fetches.contains_key(&key) {
            self.fetcher.ensure_locked_declarations_fetch(
                name,
                version,
                self.published_by.as_deref(),
            );
        }
    }

    /// Start the metadata fetch a queued task will need even though the
    /// lockfile covers it.
    ///
    /// Names in the lockfile are not prefetched because they usually reuse
    /// the lock without metadata. An online resolve still reads the locked
    /// release's declarations when the lock can't tell a dependency from a
    /// satisfied optional peer (see `try_lockfile_reuse`), and that read used
    /// to start only once the task was popped, so a project with a hundred
    /// such packages waited for a hundred round trips one after another.
    /// Starting it at enqueue time lets those requests overlap like every
    /// other packument fetch. The task still decides from the same data; this
    /// only changes when the request is sent.
    fn prefetch_locked_declarations(&mut self, name: &str, range: &str) {
        if self.resolver.client.network_mode() == aube_registry::NetworkMode::Offline
            || !self.existing_names.contains(name)
            || !self
                .resolver
                .is_prefetchable(name, range, self.workspace_packages)
        {
            return;
        }
        let Some(locked) =
            self.locked_index
                .find_satisfying(name, range, name, &self.resolver.vulnerable_ranges)
        else {
            return;
        };
        let undeclared_optional_peer_edge =
            locked.peer_dependencies_meta.iter().any(|(peer, meta)| {
                meta.optional
                    && locked.dependencies.contains_key(peer)
                    && !locked.declared_dependencies.contains_key(peer)
            });
        let key = (name.to_string(), locked.version.clone());
        if undeclared_optional_peer_edge
            && !self.refreshed_dependency_metadata.contains_key(&key)
            && !self.prefetched_declarations.contains(&key)
        {
            self.ensure_locked_declarations_fetch(name, &key.1);
            self.prefetched_declarations.insert(key);
        }
    }

    fn cache_satisfies(&self, name: &str, exact_optional_version: Option<&str>) -> bool {
        let Some(packument) = self.resolver.cache.get(name) else {
            return false;
        };
        if let Some(version) = exact_optional_version {
            return packument.versions.contains_key(version);
        }
        !self.trust_histories.contains_key(name)
    }

    fn record_fetch_result(
        &mut self,
        name: String,
        packument: aube_registry::ResolutionPackument,
        trust_history: Option<TrustHistory>,
        cached_exact_version: Option<&str>,
    ) -> bool {
        let accepted = merge_fetch_result(
            &mut self.resolver.cache,
            &mut self.trust_histories,
            name.clone(),
            packument,
            trust_history,
            cached_exact_version,
        );
        if !accepted
            && let Some(version) = cached_exact_version
            && !self.cache_satisfies(&name, Some(version))
        {
            // A full fetch superseded this disk snapshot but lacks the
            // requested version. Retry live, never resurrect the old snapshot.
            self.fetcher.ensure_exact_optional_fetch(
                &name,
                version,
                self.published_by.as_deref(),
                true,
            );
        }
        accepted
    }

    /// Outer BFS loop. Pops tasks until the queue drains, with a
    /// TimeBased-cutoff trigger at the top that fires once wave 0
    /// completes.
    async fn bfs_loop(&mut self) -> Result<(), Error> {
        loop {
            // TimeBased cutoff trigger. Fires the first time
            // `direct_deps_pending` hits zero with the cutoff still
            // pending — at which point every direct dep has been
            // version-picked (or terminated in preprocessing),
            // `resolved_times` holds their publish times, and we can
            // derive the max to seed `published_by` for the
            // transitives we deferred.
            if self.cutoff_pending && self.direct_deps_pending == 0 {
                let direct_dep_paths: FxHashSet<&String> = self
                    .importers
                    .values()
                    .flat_map(|deps| deps.iter().map(|d| &d.dep_path))
                    .collect();
                let mut max_time: Option<&String> = None;
                for (dep_path, t) in self.resolved_times.iter() {
                    if !direct_dep_paths.contains(dep_path) {
                        continue;
                    }
                    if max_time.map(|m| t > m).unwrap_or(true) {
                        max_time = Some(t);
                    }
                }
                if let Some(existing_graph) = self.existing {
                    for (dep_path, t) in &existing_graph.times {
                        if !direct_dep_paths.contains(dep_path) {
                            continue;
                        }
                        if max_time.map(|m| t > m).unwrap_or(true) {
                            max_time = Some(t);
                        }
                    }
                }
                if let Some(m) = max_time {
                    tracing::debug!("time-based resolution cutoff: {}", m);
                    self.time_cutoff = Some(m.clone());
                    self.published_by = Some(match self.published_by.take() {
                        Some(existing) if existing.as_str() < m.as_str() => existing,
                        _ => m.clone(),
                    });
                }
                self.cutoff_pending = false;
                self.queue.extend(self.deferred_transitives.drain(..));
            }

            let Some(task) = self.queue.pop_front() else {
                if !self.deferred_transitives.is_empty() {
                    return Err(Error::Registry(
                        "(resolver)".to_string(),
                        format!(
                            "{} transitives still deferred when resolve completed",
                            self.deferred_transitives.len()
                        ),
                    ));
                }
                return Ok(());
            };

            self.process_task(task).await?;
        }
    }
}

impl<'a> ResolveDriver<'a> {
    /// Drive a single task through preprocess → local-source → workspace-link → sibling-dedupe → lockfile-reuse → fetch-and-pick.
    ///
    /// Returns `Ok(())` whether the task settled on a version, was
    /// dropped by an override, or was deferred for the TimeBased
    /// cutoff. `Err(_)` propagates to the BFS loop and ends the
    /// resolve.
    #[allow(clippy::too_many_lines)]
    async fn process_task(&mut self, mut task: ResolveTask) -> Result<(), Error> {
        if !Self::preprocess_task(self.resolver, &mut task, &mut self.catalog_picks)? {
            if task.is_root {
                self.note_root_done();
            }
            return Ok(());
        }

        if is_non_registry_specifier(&task.range) {
            return self.handle_local_source_task(task).await;
        }

        if self.try_workspace_link(&task) {
            return Ok(());
        }

        if self.try_sibling_dedupe(&task) {
            return Ok(());
        }

        if self.try_lockfile_reuse(&task).await? {
            return Ok(());
        }

        // A matching lock entry only falls through when its dependency
        // declarations need metadata. Require that exact version from the
        // fetch path so a compact cache or capped primer cannot satisfy the
        // request with other releases and accidentally upgrade the package.
        let locked_metadata_version = self.find_locked(&task).map(|pkg| pkg.version.clone());

        // Packument not in cache. Spawn its fetch if one
        // isn't already running, then wait for packument
        // fetches to land until this task's packument is
        // available. Other fetches that happen to complete
        // while we're waiting get cached opportunistically,
        // which is exactly what lets the pipeline overlap
        // network and CPU: by the time a later task is
        // popped its packument is usually already sitting
        // in the cache because it landed while an earlier
        // task was being waited on.
        let wait_start = std::time::Instant::now();
        // Cache is keyed by the *registry* name — for aliased
        // tasks `task.name` is the user-facing alias (e.g.
        // `h3-v2`), which would never hit. `registry_name()`
        // returns the alias-resolved target (`h3`) on
        // aliased tasks and `task.name` otherwise.
        let fetch_name = task.registry_name().to_string();
        let _diag_task_wait =
            aube_util::diag::Span::new(aube_util::diag::Category::Resolver, "task_wait_packument")
                .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(&fetch_name)));
        let exact_fetch_version = locked_metadata_version.as_deref().or_else(|| {
            (self.needs_time
                && task.dep_type == DepType::Optional
                && aube_util::semver::Version::parse(&task.range).is_ok())
            .then_some(task.range.as_str())
        });
        let fetch_key = exact_fetch_version.map_or_else(
            || FetchKey::Full(fetch_name.clone()),
            |version| FetchKey::Exact(fetch_name.clone(), version.to_string()),
        );
        // A compact exact result that landed after an optional full-fetch
        // failure proves the package is reachable and leaves a trust-history
        // marker requiring authoritative full metadata. Discard the stale
        // prefetch failure so this range task can perform that refresh.
        if exact_fetch_version.is_none() && self.trust_histories.contains_key(&fetch_name) {
            self.failed_fetches.remove(&fetch_key);
        }
        while !self.cache_satisfies(&fetch_name, exact_fetch_version)
            && !locked_metadata_version.as_deref().is_some_and(|version| {
                let key = (fetch_name.clone(), version.to_string());
                self.refreshed_dependency_metadata.contains_key(&key)
                    || self.prefetched_raw_metadata.contains_key(&key)
            })
            && (!self.failed_fetches.contains_key(&fetch_key)
                || (exact_fetch_version.is_none()
                    && self.fetcher.has_active_exact_fetch(&fetch_name)))
        {
            if let Some(version) = locked_metadata_version.as_deref() {
                self.ensure_locked_declarations_fetch(&fetch_name, version);
            } else if let Some(version) = exact_fetch_version {
                self.ensure_exact_optional_fetch(&fetch_name, version);
            } else {
                let range = self
                    .resolver
                    .is_prefetchable(
                        task.name.as_str(),
                        task.range.as_str(),
                        self.workspace_packages,
                    )
                    .then_some(task.range.as_str());
                self.ensure_fetch(&fetch_name, range);
            }
            match self.fetcher.join_next().await {
                Some(Ok((key, Ok((name, packument, source, trust_history))))) => {
                    // A local read proves nothing about whether the registry
                    // can be reached, so it leaves a failed full fetch alone.
                    if source != super::fetch::FetchSource::LockedDeclarations
                        && let FetchKey::Exact(exact_name, _) = &key
                    {
                        self.failed_fetches
                            .remove(&FetchKey::Full(exact_name.clone()));
                    }
                    match source {
                        super::fetch::FetchSource::Primer => {
                            self.fetcher.note_primer_seeded(name.clone());
                        }
                        // The registry's document replaces the primer's
                        // partial one, so its picks need no second look.
                        super::fetch::FetchSource::Network => {
                            self.fetcher.take_primer_seeded(&name);
                        }
                        _ => {}
                    }
                    let local_exact =
                        source.is_disk() || source == super::fetch::FetchSource::LockedDeclarations;
                    if local_exact
                        && let FetchKey::Exact(_, fetched_version) = &key
                        && ((name == fetch_name
                            && locked_metadata_version.as_deref()
                                == Some(fetched_version.as_str()))
                            || self
                                .prefetched_declarations
                                .contains(&(name.clone(), fetched_version.clone())))
                        && let Some(metadata) = packument.versions.get(fetched_version)
                    {
                        // The lock already selects this release. Its cached
                        // declarations can hydrate that entry without letting
                        // an older disk inventory replace newer in-memory
                        // versions or trigger an unnecessary live refresh.
                        // A prefetched release can land while another task
                        // waits; it is kept raw, and its own task then reuses
                        // the lock without fetching again.
                        let metadata = metadata
                            .metadata()
                            .map_err(|error| Error::Registry(name.clone(), error.to_string()))?
                            .clone();
                        let own = name == fetch_name
                            && locked_metadata_version.as_deref() == Some(fetched_version.as_str());
                        self.packument_fetch_count += 1;
                        if !own {
                            self.prefetched_raw_metadata
                                .insert((name, fetched_version.clone()), metadata);
                            continue;
                        }
                        let metadata = self.prepare_dependency_metadata(metadata).await?;
                        self.refreshed_dependency_metadata
                            .insert((name, fetched_version.clone()), metadata);
                        self.failed_fetches.remove(&fetch_key);
                        break;
                    }
                    if source == super::fetch::FetchSource::LockedDeclarations {
                        // A stale copy of one release must never become the
                        // resolver's inventory for the name. Keep it for the
                        // task that reuses the locked release instead.
                        if let FetchKey::Exact(_, fetched_version) = &key
                            && let Some(metadata) = packument.versions.get(fetched_version)
                            && let Ok(metadata) = metadata.metadata()
                        {
                            self.prefetched_raw_metadata
                                .insert((name, fetched_version.clone()), metadata.clone());
                        }
                        continue;
                    }
                    let cached_exact_version = match &key {
                        FetchKey::Exact(_, version) if source.is_disk() => Some(version.as_str()),
                        _ => None,
                    };
                    let accepted = self.record_fetch_result(
                        name.clone(),
                        packument,
                        trust_history,
                        cached_exact_version,
                    );
                    // A complete document read from disk may predate releases
                    // the primer lists, so provenance, not missing releases,
                    // says whether a document is partial. Exact requests can
                    // return whole documents too, so the key does not matter.
                    if accepted && let Some(partial) = source.partial_document() {
                        self.resolver.primer_inventories.set_partial(&name, partial);
                    }
                    self.packument_fetch_count += 1;
                }
                Some(Ok((key, Err(e)))) => {
                    // Store failed fetches in the side table instead
                    // of propagating immediately. pnpm parity.
                    match &e {
                        crate::Error::Registry(_, _) => {}
                        _ => return Err(e),
                    }
                    self.failed_fetches.insert(key, e);
                }
                Some(Err(join_err)) => {
                    return Err(Error::Registry("(join)".to_string(), join_err.to_string()));
                }
                None => {
                    // join_next returns None only when the JoinSet is
                    // empty. ensure_fetch above guarantees at least one
                    // task is in flight if the cache still doesn't
                    // hold this name, so None means the spawn failed
                    // silently. Surface it.
                    return Err(Error::Registry(
                        fetch_name.clone(),
                        "packument fetch disappeared before completing".to_string(),
                    ));
                }
            }
        }
        self.packument_fetch_time += wait_start.elapsed();

        // A different request shape may have populated this task's data while
        // its own request failed (for example, a full fetch satisfying an
        // exact optional). In that case the usable cache entry wins.
        if self.cache_satisfies(&fetch_name, exact_fetch_version) {
            self.failed_fetches.remove(&fetch_key);
        }

        // Post-loop: if this task's packument fetch failed, decide
        // whether to skip (optional) or propagate (required).
        // For optional deps the error stays in `failed_fetches` so
        // sibling tasks that share the same transitive optional dep
        // don't re-fetch and re-fail for each importer.
        if task.dep_type == DepType::Optional && self.failed_fetches.contains_key(&fetch_key) {
            tracing::debug!(
                "skipping optional dep {}@{}: registry fetch failed",
                task.name,
                task.range,
            );
            if task.is_root {
                self.note_root_done();
            }
            return Ok(());
        }
        if let Some(e) = self.failed_fetches.remove(&fetch_key) {
            return Err(e);
        }

        // A locked package may only have needed its declaration metadata
        // refreshed. Reuse its exact child targets instead of resolving the
        // newly fetched ranges and changing otherwise untouched versions.
        if self.try_lockfile_reuse(&task).await? {
            return Ok(());
        }

        // TimeBased wave-0 gate. Transitives that reach
        // the version-pick step while the cutoff is still
        // unknown must wait until the direct deps have
        // been picked and the cutoff has been derived;
        // otherwise they'd pick against a `None` cutoff
        // and miss the filter. In `Highest` mode (the
        // default), `cutoff_pending` starts false and this
        // is a no-op.
        if self.cutoff_pending && !task.is_root {
            self.deferred_transitives.push(task);
            return Ok(());
        }

        // Version-pick + transitive enqueue. Was a separate
        // sub-loop over `processed_batch` in the old wave
        // code; here it's inline as the tail of the per-task
        // pipeline now that we know the packument is in
        // cache. `registry_name()` is the cache key for
        // aliased tasks (cache is populated under the real
        // registry name), so use the same accessor here.
        // Find locked version. The vulnerability check is a *post*
        // filter on the single name+range match (a vulnerable match is
        // dropped, not skipped past), so look up the first in-range
        // candidate and apply `.filter(..)` to it.
        let locked_version = self
            .locked_index
            .find_first_in_range(&task.name, &task.range)
            .map(|p| p.version.as_str())
            .filter(|v| !is_vulnerable(task.registry_name(), v, &self.resolver.vulnerable_ranges));

        // Direct deps in time-based and lowest-direct modes pick the
        // lowest satisfying version; everything else picks highest.
        let pick_lowest = matches!(
            self.resolver.resolution_mode,
            ResolutionMode::TimeBased | ResolutionMode::LowestDirect
        ) && task.is_root;
        // `minimumReleaseAgeExclude` is applied per-candidate-version
        // inside `pick_version` via the `is_age_exempt` closure below. A
        // name-only exclude rule matches every version; a `pkg@1.2.3`
        // rule waves only those versions. The exclude relaxes ONLY the
        // minimumReleaseAge age-gate — never the time-based hard wall —
        // so exempt versions are still checked against `exempt_cutoff`
        // (the time-based component alone) instead of being fully waved
        // through. Non-exempt versions are checked against the merged
        // `cutoff_for_pkg` = min(minimumReleaseAge, time-based). When
        // time-based mode is off, `exempt_cutoff` is `None`, so exempt
        // versions bypass the cutoff entirely (the prior behavior).
        let cutoff_for_pkg = self.published_by.as_deref();
        let exempt_cutoff = self.time_cutoff.as_deref();
        // Strict semantics in two cases:
        //   - `minimumReleaseAgeStrict=true` (the user opted in
        //     to hard failures), or
        //   - the cutoff comes from `--resolution-mode=time-based`
        //     alone, with no `minimumReleaseAge` configured. The
        //     time-based cutoff is intended as a hard wall — if
        //     no version fits, the *correct* fix is for the user
        //     to update the lockfile, not for the resolver to
        //     silently pick a different version.
        let strict = match self.resolver.minimum_release_age.as_ref() {
            Some(m) => m.strict,
            None => true,
        };
        let registry_name = task.registry_name().to_string();
        // `minimumReleaseAgeExclude` exemption, shared by the version
        // pick and the vulnerability re-pick below. Matches against the
        // registry name (not `task.name`, the user-facing alias) so an
        // `npm:real-pkg`-aliased dep is exempted by its real name — the
        // same identity the age/publish-time data and the trust-policy
        // sibling (`check_no_downgrade`) key on. Reuses an already-parsed
        // version when the caller has one, falling back to a name-only
        // match for unparseable versions.
        let mra_exclude = self
            .resolver
            .minimum_release_age
            .as_ref()
            .map(|m| &m.exclude);
        let is_age_exempt = |ver: &str, parsed: Option<&aube_util::semver::Version>| {
            mra_exclude.is_some_and(|ex| match parsed {
                Some(v) => ex.matches(&registry_name, v),
                None => match aube_util::semver::Version::parse(ver) {
                    Ok(v) => ex.matches(&registry_name, &v),
                    Err(_) => ex.matches_name_only(&registry_name),
                },
            })
        };
        // With `--offline` the registry cannot be asked, so a primer pick
        // stands as the best the cache can do.
        let uses_primer = (self.resolver.force_metadata_primer
            || self
                .resolver
                .client
                .uses_default_npm_registry_for(&registry_name))
            && self.resolver.client.network_mode() != aube_registry::NetworkMode::Offline;
        let selected_pick = loop {
            let packument = self.resolver.cache.get(&registry_name).ok_or_else(|| {
                Error::Registry(registry_name.clone(), "packument not in cache".to_string())
            })?;
            // A primer answer holds only the newest releases. When all of its
            // matches are too young, the lenient fallback would take the
            // lowest of them while the full history may hold an older match
            // the cutoff admits. Pick strictly, so that case refetches below.
            let primer_answer = self.fetcher.is_primer_seeded(&registry_name);
            let pick = crate::semver_util::pick_resolution_version(
                packument,
                task.range.as_str(),
                locked_version,
                pick_lowest,
                cutoff_for_pkg,
                exempt_cutoff,
                strict || primer_answer,
                is_age_exempt,
            );
            // Only the strict primer pick, not the user's settings, asked
            // for an age-gate failure; with no registry the primer's lenient
            // pick still stands.
            let lenient_on_failure =
                primer_answer && !strict && matches!(&pick, Ok(PickResult::AgeGated));
            let decode_failed = pick.is_err();
            // The primer carries only some of a package's releases. A pick
            // from a document that lacks releases the primer knows of stands
            // only if the same pick over the full release list lands on it;
            // otherwise the registry holds a better match (`17.0.5` for
            // `<17.0.6` where the primer has `16.18.126`, or an older release
            // in the lowest-version modes). Provenance is kept with the
            // resolver's cache, so a primer document is caught even when an
            // earlier `resolve` call put it there.
            // `(the full list picks otherwise, the pick is vulnerable)`.
            let (disagrees, vulnerable) = match &pick {
                Ok(result) if uses_primer => self
                    .resolver
                    .primer_inventories
                    .partial_inventory(&registry_name)
                    .map_or((false, false), |inventory| {
                        use crate::semver_util::VersionPick;
                        if !inventory.exceeds(packument) {
                            return (false, false);
                        }
                        let full = crate::semver_util::pick_version_key(
                            inventory.index(),
                            task.range.as_str(),
                            locked_version,
                            pick_lowest,
                            cutoff_for_pkg,
                            exempt_cutoff,
                            strict || primer_answer,
                            is_age_exempt,
                        );
                        match result {
                            // A vulnerable pick is re-picked among safe
                            // releases below, which may all be omitted ones.
                            PickResult::Found(meta) => (
                                full != VersionPick::Found(meta.version.as_str()),
                                is_vulnerable(
                                    &registry_name,
                                    &meta.version,
                                    &self.resolver.vulnerable_ranges,
                                ),
                            ),
                            // An omitted release may satisfy the range.
                            PickResult::NoMatch => (full != VersionPick::NoMatch, false),
                            // Omitted releases have no publish times, so only
                            // the registry can say.
                            PickResult::AgeGated => (true, false),
                        }
                    }),
                _ => (false, false),
            };
            // The registry decides these, but if it cannot be reached the pick
            // from the carried releases stands, as it did before the primer
            // kept release lists. A vulnerable pick only risks missing a better
            // safe release. Under a cutoff, the disagreement itself may be
            // false: omitted releases have no publish times, so they always
            // look old enough.
            let fallback = match &pick {
                Ok(PickResult::Found(meta))
                    if (vulnerable && !disagrees) || (disagrees && cutoff_for_pkg.is_some()) =>
                {
                    Some(*meta)
                }
                _ => None,
            };
            // Taken first, whatever else asks for the refresh: a failed refresh
            // re-picks leniently only once the primer's mark is gone.
            let primer_retry = matches!(&pick, Ok(PickResult::AgeGated | PickResult::NoMatch))
                && self.fetcher.take_primer_seeded(&registry_name);
            let refresh = decode_failed || disagrees || vulnerable || primer_retry;
            match pick {
                _ if refresh => {
                    if decode_failed
                        && let Some(dir) = self.resolver.packument_full_cache_dir.clone()
                    {
                        // Deferred metadata may come from disk or a live response.
                        // Invalidate it and retry through the fully typed path;
                        // a persistent schema error then fails that fetch.
                        let client = self.resolver.client.clone();
                        let name = registry_name.clone();
                        tokio::task::spawn_blocking(move || {
                            client.invalidate_full_packument_cache(&name, &dir)
                        })
                        .await
                        .map_err(|e| Error::Registry(registry_name.clone(), e.to_string()))?;
                    }
                    let fetch_start = std::time::Instant::now();
                    let live: Result<aube_registry::ResolutionPackument, _> = if self.needs_time {
                        match self.resolver.packument_full_cache_dir.as_ref() {
                            // The primer's document never reaches this cache,
                            // so there are no validators to send for it.
                            Some(dir) if !decode_failed => {
                                self.resolver
                                    .client
                                    .refresh_resolution_packument(&registry_name, dir, None)
                                    .await
                            }
                            // The entry was just invalidated. Decode every
                            // release now, so metadata that is still bad
                            // fails this fetch instead of the next pick,
                            // which would refresh again without end.
                            Some(dir) => self
                                .resolver
                                .client
                                .fetch_packument_with_time_cached(&registry_name, dir)
                                .await
                                .map(Into::into),
                            None => self
                                .resolver
                                .client
                                .fetch_packument_with_time(&registry_name)
                                .await
                                .map(Into::into),
                        }
                    } else {
                        match self.resolver.client.fetch_packument(&registry_name).await {
                            Ok(live) => {
                                if let Some(dir) = self.resolver.packument_cache_dir.as_ref() {
                                    self.resolver.client.replace_packument_cache(
                                        &registry_name,
                                        dir,
                                        &live,
                                    );
                                }
                                Ok(live.into())
                            }
                            Err(err) => Err(err),
                        }
                    };
                    let live = match live {
                        Ok(live) => live,
                        Err(error) if let Some(meta) = fallback => {
                            tracing::debug!(
                                "{registry_name}: keeping the pick from the primer's \
                                 releases: {error}"
                            );
                            break meta.clone();
                        }
                        // The primer stays in the cache, and with its mark
                        // taken the next pass picks from it leniently.
                        Err(_) if lenient_on_failure => continue,
                        Err(error) => {
                            return Err(Error::Registry(registry_name.clone(), error.to_string()));
                        }
                    };
                    self.packument_fetch_time += fetch_start.elapsed();
                    self.packument_fetch_count += 1;
                    self.resolver.cache.insert(registry_name.clone(), live);
                    // The registry's own document now, so a release the
                    // registry has since unpublished cannot send the
                    // resolver back again.
                    self.fetcher.take_primer_seeded(&registry_name);
                    self.resolver
                        .primer_inventories
                        .set_partial(&registry_name, false);
                    self.trust_histories.remove(&registry_name);
                }
                Ok(PickResult::Found(meta)) => break meta.clone(),
                // Only surface `AgeGate` when the cutoff actually
                // came from `minimumReleaseAge`. When it came from
                // `--resolution-mode=time-based` alone, the user
                // never opted into the supply-chain age gate, so
                // the failure should report as a plain no-match
                // instead of a misleading "older than 0 minutes".
                Ok(PickResult::AgeGated) => match self.resolver.minimum_release_age.as_ref() {
                    Some(mra) => {
                        return Err(Error::AgeGate(Box::new(error::build_age_gate(
                            &task,
                            &packument.materialize().map_err(|e| {
                                Error::Registry(registry_name.clone(), e.to_string())
                            })?,
                            mra.minutes,
                        ))));
                    }
                    None => {
                        return Err(Error::NoMatch(Box::new(error::build_no_match(
                            &task,
                            &packument.materialize().map_err(|e| {
                                Error::Registry(registry_name.clone(), e.to_string())
                            })?,
                        ))));
                    }
                },
                Ok(PickResult::NoMatch) => {
                    return Err(Error::NoMatch(Box::new(error::build_no_match(
                        &task,
                        &packument
                            .materialize()
                            .map_err(|e| Error::Registry(registry_name.clone(), e.to_string()))?,
                    ))));
                }
                Err(error) => return Err(error),
            }
        };
        let packument = self.resolver.cache.get(&registry_name).ok_or_else(|| {
            Error::Registry(registry_name.clone(), "packument not in cache".to_string())
        })?;
        // Vulnerability repicking still uses the full metadata scanner. Trust
        // policy uses the complete compact evidence collected at cache read.
        let full = if is_vulnerable(
            task.registry_name(),
            &selected_pick.version,
            &self.resolver.vulnerable_ranges,
        ) {
            Some(
                packument
                    .materialize()
                    .map_err(|e| Error::Registry(registry_name.clone(), e.to_string()))?,
            )
        } else {
            None
        };
        let picked_ref = if let Some(packument) = full.as_ref() {
            prefer_non_vulnerable_pick(
                task.registry_name(),
                packument,
                task.range.as_str(),
                &selected_pick,
                pick_lowest,
                cutoff_for_pkg,
                exempt_cutoff,
                &self.resolver.vulnerable_ranges,
                is_age_exempt,
            )
        } else {
            &selected_pick
        };
        // Trust checks retain every historical release's publishing evidence,
        // without decoding those releases' dependency maps.
        if self.resolver.dependency_policy.trust_policy == crate::TrustPolicy::NoDowngrade {
            if primer_describes(self.resolver, &registry_name)
                && !self.primer_trust_anchors.contains_key(&registry_name)
            {
                // Decoding a seed (and the first lookup's cache prune) must
                // not stall the resolve loop.
                let name = registry_name.clone();
                let loaded = tokio::task::spawn_blocking(move || load_primer_trust_anchors(&name))
                    .await
                    .map_err(|e| Error::Registry(registry_name.clone(), e.to_string()))?;
                self.primer_trust_anchors
                    .insert(registry_name.clone(), loaded);
            }
            let anchors = primer_trust_anchors(
                &self.primer_trust_anchors,
                self.resolver,
                &registry_name,
                packument.modified.as_deref(),
            );
            let result = crate::trust::check_no_downgrade_resolution(
                packument,
                picked_ref,
                self.trust_histories.get(&registry_name),
                anchors,
                &self.resolver.dependency_policy.trust_policy_exclude,
                self.resolver.dependency_policy.trust_policy_ignore_after,
            );
            result.map_err(|e| match e {
                crate::trust::TrustCheckError::Downgrade(d) => Error::TrustDowngrade(Box::new(d)),
                crate::trust::TrustCheckError::MissingTime(d) => {
                    Error::TrustCheckMissingTime(Box::new(d))
                }
            })?;
        }

        // Clone the picked metadata into an owned value so we can
        // both run the `readPackage` hook (which needs a
        // disjoint `&mut self` borrow) and, later, mutate the
        // resolver's own caches without holding a borrow into
        // `self.cache`. Also grab the publish-time entry now,
        // for the same reason.
        let mut picked_owned = picked_ref.clone();
        let picked_publish_time = packument.time.get(&picked_ref.version).cloned();
        // Skip the readPackage hook entirely for a `(name, version)`
        // pair we've already fully processed via a prior task. The
        // mutated dep maps only drive the transitive enqueue below,
        // and that block is short-circuited by the `visited` guard
        // later in this iteration — so running the hook here would
        // just burn an IPC round-trip whose result is discarded.
        let prehook_dep_path = dep_path_for(&task.name, &picked_ref.version);
        let already_visited = self.visited.contains(prehook_dep_path.as_str());

        if !already_visited {
            picked_owned = self.prepare_dependency_metadata(picked_owned).await?;
        }
        let version_meta = &picked_owned;

        // Optional deps that don't match the host platform get
        // silently dropped — pnpm parity. Required deps with a
        // bad platform still get installed; the warning matches
        // pnpm's `packageIsInstallable` behavior.
        let platform_ok = is_supported(
            &version_meta.os,
            &version_meta.cpu,
            &version_meta.libc,
            &self.resolver.supported_architectures,
        );
        if !platform_ok {
            if task.dep_type == DepType::Optional {
                tracing::debug!(
                    "skipping optional dep {}@{}: unsupported platform (os={:?} cpu={:?} libc={:?})",
                    task.name,
                    version_meta.version,
                    version_meta.os,
                    version_meta.cpu,
                    version_meta.libc
                );
                if task.is_root
                    && let Some(spec) = task.original_specifier.as_ref()
                {
                    self.skipped_optional_dependencies
                        .entry(task.importer.clone())
                        .or_default()
                        .insert(task.name.clone(), spec.clone());
                }
                if task.is_root {
                    self.note_root_done();
                }
                return Ok(());
            }
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNSUPPORTED_PLATFORM_INSTALL,
                "required dep {}@{} declares unsupported platform (os={:?} cpu={:?} libc={:?}); installing anyway",
                task.name,
                version_meta.version,
                version_meta.os,
                version_meta.cpu,
                version_meta.libc
            );
        }

        let version = version_meta.version.clone();
        let dep_path = dep_path_for(&task.name, &version);

        // Record the picked version's publish time so (a) the
        // time-based cutoff computation at the end of wave 0 can
        // derive `published_by` from the directs and (b) the
        // lockfile write emits a `time:` block. Gated on
        // `should_record_times()` — i.e. `resolution-mode=time-based`
        // only — because that's the sole case pnpm persists `time:`
        // to the lockfile (see `should_record_times` for the pnpm
        // source trail). pnpm captures `publishedAt` per-package
        // opportunistically in memory regardless of mode, but only
        // aggregates it into the lockfile under time-based resolution,
        // so Highest-mode installs (incl. `minimumReleaseAge` /
        // `trustPolicy`) stay `time:`-free here too.
        //
        // Fall back to the prior lockfile's time when the
        // packument doesn't carry one — `aube update` filters
        // direct deps out of `existing.packages` to force a
        // fresh resolve, so the lockfile-reuse fallback further
        // up doesn't fire for them. Without this fallback the
        // resolver-fetched corgi (no time) would silently drop
        // the dep's `time:` entry on every update, even when
        // the version didn't change. Reported in discussion
        // #345 (mrazauskas).
        if self.resolver.should_record_times() {
            if let Some(t) = picked_publish_time.as_ref() {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            } else if let Some(g) = self.existing
                && let Some(t) = g.times.get(&dep_path)
            {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            }
        }

        // Record root dep
        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }

        // Wire parent
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), version.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), version.clone());
            }
        }

        // Skip if already fully processed this exact version
        if self.visited.contains(dep_path.as_str()) {
            if task.is_root {
                self.note_root_done();
            }
            return Ok(());
        }
        self.visited.insert(std::sync::Arc::from(dep_path.as_str()));

        tracing::trace!("resolved {}@{}", task.name, version);

        // Forward a deprecation message to the install command,
        // subject to `allowedDeprecatedVersions` suppression.
        // User-facing rendering is the CLI's job — doing it here
        // would fire per resolved version with no way for the
        // caller to batch or filter direct-vs-transitive.
        let deprecated_msg: Option<Arc<str>> = version_meta.deprecated.as_deref().and_then(|msg| {
            let suppressed = is_deprecation_allowed(
                &task.name,
                &version,
                &self.resolver.dependency_policy.allowed_deprecated_versions,
            );
            (!suppressed).then(|| Arc::<str>::from(msg))
        });

        // Track this version
        self.resolved_versions
            .entry(task.name.clone())
            .or_default()
            .push(version.clone());

        // Prefer the modern SRI `dist.integrity`; fall back to the
        // legacy hex `dist.shasum` (as `sha1-<base64>`) the way npm's
        // classic client does. Scoped/private registries that predate —
        // or proxy without regenerating — `dist.integrity` still ship
        // `dist.shasum`, and deriving a verifiable integrity here keeps
        // them off the unverifiable tarball-only path, whose lockfile
        // entry the parser then rejects with no bypass.
        let integrity = version_meta.dist.as_ref().and_then(|d| {
            d.integrity
                .clone()
                .or_else(|| d.shasum.as_deref().and_then(aube_store::shasum_to_sri))
        });
        // Always stash the registry tarball URL on the locked
        // package. pnpm / yarn writers gate emission on
        // `lockfile_include_tarball_url` (so the pnpm
        // round-trip stays byte-identical for projects that
        // opted out); the npm writer emits `resolved:` on
        // every package entry unconditionally, which is what
        // npm itself writes. Carrying the URL on every
        // LockedPackage lets both policies work without a
        // second packument fetch at write time.
        let tarball_url = version_meta.dist.as_ref().map(|d| d.tarball.clone());

        // Stream this resolved package for early tarball fetching.
        // `alias_of` mirrors what the LockedPackage below
        // will carry — the streaming fetch consumer in
        // install.rs uses it to derive the real tarball URL
        // for aliased packages where `name` alone (`h3-v2`)
        // would 404.
        if let Some(ref tx) = self.resolver.resolved_tx {
            let pending =
                self.queue.len() + self.fetcher.in_flight_count() + self.deferred_transitives.len();
            let _ = tx
                .send(ResolvedPackage {
                    dep_path: dep_path.clone(),
                    name: task.name.clone(),
                    version: version.clone(),
                    integrity: integrity.clone(),
                    tarball_url: tarball_url.clone(),
                    alias_of: task.real_name.clone(),
                    local_source: None,
                    os: version_meta.os.iter().cloned().collect(),
                    cpu: version_meta.cpu.iter().cloned().collect(),
                    libc: version_meta.libc.iter().cloned().collect(),
                    deprecated: deprecated_msg.clone(),
                    unpacked_size: version_meta.dist.as_ref().and_then(|d| d.unpacked_size),
                    pending,
                })
                .await;
        }

        // Capture the declared peer deps now so the post-pass can compute
        // each consumer's peer context without re-reading the packument.
        // pnpm records a `peerDependencies: { x: '*' }` entry for every
        // `peerDependenciesMeta` key a package ships without an explicit
        // range (debug's optional `supports-color`, typescript-eslint's
        // optional `typescript`, …). Synthesize the same `*` so peer
        // context resolves these exactly like pnpm: an optional peer that
        // an ancestor, the workspace root, or any satisfying version
        // elsewhere in the graph provides gets a dep-path suffix, while
        // one nothing in the graph satisfies is left unresolved and
        // surfaces under `transitivePeerDependencies`. See the
        // optional-peer branch in `visit_peer_context`.
        let mut peer_deps = version_meta.peer_dependencies.clone();
        for name in version_meta.peer_dependencies_meta.keys() {
            peer_deps
                .entry(name.clone())
                .or_insert_with(|| "*".to_string());
        }
        let peer_meta: BTreeMap<String, aube_lockfile::PeerDepMeta> = version_meta
            .peer_dependencies_meta
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    aube_lockfile::PeerDepMeta {
                        optional: v.optional,
                    },
                )
            })
            .collect();
        // `bundledDependencies` names are shipped inside the
        // tarball itself and must not be resolved from the
        // registry. If we did enqueue them, we'd fetch a
        // (possibly different) version and plant a sibling
        // symlink inside `.aube/<parent>@ver/node_modules/`
        // that would shadow the bundled copy during Node's
        // directory walk. Compute the skip set once here and
        // store the names on the LockedPackage so restore
        // (from lockfile, skipping this code path) also
        // knows to avoid the sibling symlinks — see the
        // `.dependencies` write-through downstream.
        let bundled_names: FxHashSet<String> = version_meta
            .bundled_dependencies
            .as_ref()
            .map(|b| {
                b.names(&version_meta.dependencies)
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        self.resolved.insert(
            dep_path.clone(),
            LockedPackage {
                files: None,
                name: task.name.clone(),
                version: version.clone(),
                integrity,
                dependencies: BTreeMap::new(),
                optional_dependencies: BTreeMap::new(),
                peer_dependencies: peer_deps,
                peer_dependencies_meta: peer_meta,
                dep_path: dep_path.clone(),
                local_source: None,
                os: version_meta.os.iter().cloned().collect(),
                cpu: version_meta.cpu.iter().cloned().collect(),
                libc: version_meta.libc.iter().cloned().collect(),
                bundled_dependencies: {
                    let mut v: Vec<String> = bundled_names.iter().cloned().collect();
                    v.sort();
                    v
                },
                tarball_url,
                registry_git_hosted: false,
                // `name` is the alias for npm-aliased tasks
                // (`"h3-v2": "npm:h3@..."` → name = "h3-v2"),
                // so stash the real registry name here. The
                // lockfile writer + installer consult
                // `alias_of` whenever they need to hit the
                // registry, matching how the npm-lockfile
                // reader populates this field.
                alias_of: task.real_name.clone(),
                yarn_checksum: None,
                engines: version_meta.engines.clone(),
                // Rehydrate a string-form bin (`"bin": "cli.js"`)
                // into `{<command>: "cli.js"}` — registry packuments
                // leave the name off, expecting consumers to default
                // it to the package name. The command is named after
                // the real registry package (not an alias), without
                // its scope: `@scope/tool` installs a `tool` command,
                // which is the key npm and bun write.
                bin: {
                    let mut m = version_meta.bin.clone();
                    if let Some(path) = m.remove("") {
                        let real_name = task.real_name.as_deref().unwrap_or(&task.name);
                        let bin_name = real_name.rsplit('/').next().unwrap_or(real_name);
                        m.insert(bin_name.to_string(), path);
                    }
                    m
                },
                // Declared ranges straight from the packument's
                // `dependencies` / `optionalDependencies`. Fed
                // back out by npm / yarn / bun writers so
                // nested package entries keep the original
                // specifiers instead of collapsing to pins.
                declared_dependencies: {
                    let mut m = version_meta.dependencies.clone();
                    for (k, v) in &version_meta.optional_dependencies {
                        m.insert(k.clone(), v.clone());
                    }
                    m
                },
                license: version_meta.license.clone(),
                funding_url: version_meta.funding_url.clone(),
                optional: false,
                transitive_peer_dependencies: Vec::new(),
                // Record the registry's deprecation reason so the
                // pnpm/aube writers can emit the `deprecated:` field
                // pnpm keeps on package entries. Stored on the generic
                // meta map rather than a typed slot to match how bun
                // round-trips it. Uses the raw packument message, not
                // `deprecated_msg`: that one is gated by
                // `allowedDeprecatedVersions`, which only silences the
                // install warning — pnpm still records the field.
                // `hasInstallScript` rides along the same way so the npm
                // writer can flag new entries: `npm ci` only runs a
                // dependency's install scripts when the lock entry says so.
                extra_meta: {
                    let mut meta = BTreeMap::new();
                    if let Some(msg) = version_meta.deprecated.as_deref() {
                        meta.insert(
                            "deprecated".to_string(),
                            serde_json::Value::String(msg.to_string()),
                        );
                    }
                    if version_meta.has_install_script {
                        meta.insert("hasInstallScript".to_string(), true.into());
                    }
                    if let Some(shasum) =
                        version_meta.dist.as_ref().and_then(|d| d.shasum.as_deref())
                    {
                        meta.insert(
                            aube_lockfile::EXTRA_REGISTRY_SHASUM.to_string(),
                            serde_json::Value::String(shasum.to_string()),
                        );
                    }
                    if !bundled_names.is_empty() {
                        // Bundled children are not resolved, so remember which
                        // were optional for the npm writer to keep that section.
                        meta.insert(
                            aube_lockfile::npm::BUNDLED_OPTIONAL_KEY.to_string(),
                            serde_json::json!(version_meta.optional_dependencies),
                        );
                    }
                    meta
                },
            }
            .with_declared_dependencies_known(),
        );

        // Enqueue transitive deps. Kick off a background
        // packument fetch the instant we discover the dep
        // name — so by the time the task is popped off the
        // queue below, its packument is usually already in
        // flight (and often already in cache). This is where
        // the pipeline overlaps fetches with CPU work without
        // any explicit wave barrier.
        //
        // Compute the child ancestor chain once — the same
        // frame (this package's name + resolved version)
        // applies to every dep / optionalDep / peer we enqueue
        // below. Build it as a `Vec` (one allocation per package),
        // then freeze to an `Arc<[_]>` so each per-dep enqueue below
        // is a refcount bump rather than a deep clone of the chain.
        let mut child_ancestors = task.ancestors.to_vec();
        child_ancestors.push((task.name.clone(), version.clone()));
        let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();

        for (dep_name, dep_range) in &version_meta.dependencies {
            if bundled_names.contains(dep_name) {
                continue;
            }
            if self
                .resolver
                .dependency_policy
                .blocks_exotic_subdep(dep_name)
                && is_non_registry_specifier(dep_range)
            {
                return Err(Error::Registry(
                    dep_name.clone(),
                    format!(
                        "uses exotic specifier \"{dep_range}\" which is blocked \
                                 by blockExoticSubdeps (declared by {}); add \
                                 `blockExoticSubdepsExclude={dep_name}` to allow just \
                                 this package",
                        task.name
                    ),
                ));
            }
            if !self.existing_names.contains(dep_name.as_str())
                && self.resolver.is_prefetchable(
                    dep_name.as_str(),
                    dep_range.as_str(),
                    self.workspace_packages,
                )
            {
                self.ensure_fetch(
                    dep_name,
                    self.resolver.primer_range_hint(dep_name, dep_range),
                );
            }
            self.prefetch_locked_declarations(dep_name, dep_range);
            self.queue.push_back(ResolveTask::transitive(
                dep_name.clone(),
                dep_range.clone(),
                DepType::Production,
                dep_path.clone(),
                task.importer.clone(),
                child_ancestors.clone(),
            ));
        }

        for (dep_name, dep_range) in &version_meta.optional_dependencies {
            if bundled_names.contains(dep_name) {
                continue;
            }
            if self
                .resolver
                .ignored_optional_dependencies
                .contains(dep_name)
            {
                continue;
            }
            if self
                .resolver
                .dependency_policy
                .blocks_exotic_subdep(dep_name)
                && is_non_registry_specifier(dep_range)
            {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                    "skipping optional dependency {dep_name} of {} — \
                             exotic specifier \"{dep_range}\" blocked by blockExoticSubdeps",
                    task.name
                );
                continue;
            }
            if self.needs_time && aube_util::semver::Version::parse(dep_range).is_ok() {
                self.ensure_exact_optional_fetch(dep_name, dep_range);
            } else if !self.existing_names.contains(dep_name.as_str())
                && self.resolver.is_prefetchable(
                    dep_name.as_str(),
                    dep_range.as_str(),
                    self.workspace_packages,
                )
            {
                self.ensure_fetch(
                    dep_name,
                    self.resolver.primer_range_hint(dep_name, dep_range),
                );
            }
            self.prefetch_locked_declarations(dep_name, dep_range);
            self.queue.push_back(ResolveTask::transitive(
                dep_name.clone(),
                dep_range.clone(),
                DepType::Optional,
                dep_path.clone(),
                task.importer.clone(),
                child_ancestors.clone(),
            ));
        }

        // Peer dependencies: enqueue only required peers that
        // are truly missing from the importer/root scope. The
        // post-pass below (`apply_peer_contexts`) computes
        // which version each consumer sees, via ancestor
        // scope, and assigns peer-suffixed dep_paths.
        //
        // pnpm's `auto-install-peers=true` fills in missing
        // required peers, but it does not install optional peer
        // alternatives that the user did not ask for, and it
        // does not install a second compatible peer when the
        // importer already declares that peer name at an
        // incompatible version. In the latter case pnpm keeps
        // the user's direct dependency and reports an unmet
        // peer warning.
        //
        // When `auto-install-peers=false`, we skip enqueueing
        // peers entirely. Users are on the hook for adding
        // them to `package.json` themselves. Unmet peers still
        // surface as warnings via `detect_unmet_peers` after
        // resolve — in fact more so, since nothing gets
        // auto-installed.
        //
        // Skip peers that are already declared as regular or
        // optional deps of the same package — those already have a
        // task queued via the loops above, and duplicating would
        // just burn a queue slot.
        if self.resolver.auto_install_peers {
            for (dep_name, dep_range) in &version_meta.peer_dependencies {
                let peer_optional = version_meta
                    .peer_dependencies_meta
                    .get(dep_name)
                    .map(|m| m.optional)
                    .unwrap_or(false);
                // Optional peers are opt-in integrations, not
                // auto-install candidates. Users who need one must
                // declare it in their own manifest so the normal dep
                // loops above resolve it explicitly.
                if peer_optional {
                    continue;
                }
                if self.peer_supplied_by_scope(&task, dep_name) {
                    continue;
                }
                if version_meta.dependencies.contains_key(dep_name)
                    || version_meta.optional_dependencies.contains_key(dep_name)
                    || bundled_names.contains(dep_name)
                {
                    continue;
                }
                if self
                    .resolver
                    .dependency_policy
                    .blocks_exotic_subdep(dep_name)
                    && is_non_registry_specifier(dep_range)
                {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                        "skipping peer dependency {dep_name} of {} — \
                                 exotic specifier \"{dep_range}\" blocked \
                                 by blockExoticSubdeps",
                        task.name
                    );
                    continue;
                }
                if !self.existing_names.contains(dep_name.as_str())
                    && self.resolver.is_prefetchable(
                        dep_name.as_str(),
                        dep_range.as_str(),
                        self.workspace_packages,
                    )
                {
                    self.ensure_fetch(
                        dep_name,
                        self.resolver.primer_range_hint(dep_name, dep_range),
                    );
                }
                self.prefetch_locked_declarations(dep_name, dep_range);
                self.queue.push_back(ResolveTask::transitive(
                    dep_name.clone(),
                    dep_range.clone(),
                    DepType::Production,
                    dep_path.clone(),
                    task.importer.clone(),
                    child_ancestors.clone(),
                ));
            }
        }

        // Root task just completed its full version-pick
        // path. Decrement the pending-directs counter so
        // the TimeBased cutoff trigger at the top of the
        // outer loop can fire once wave 0 is resolved.
        if task.is_root {
            self.note_root_done();
        }
        Ok(())
    }

    /// Resolve a `file:` / `link:` / `git:` / remote-tarball task.
    ///
    /// Anchors `link:`/`file:` paths against the importer for root
    /// deps and against the parent package's source root for
    /// transitives (and the project root for override-substituted
    /// paths, since overrides are declared at the root). Git +
    /// remote-tarball specs anchor on nothing. Transitive
    /// relative `link:`/`file:` from a registry-hosted parent errors
    /// out because there is no on-disk path to resolve against.
    ///
    /// Side effects: wires the importer + parent edges, inserts the
    /// package into `resolved`, streams to the early-fetch consumer,
    /// and enqueues the local package's transitives (except for
    /// `link:`, whose transitives are the target's responsibility).
    async fn handle_local_source_task(&mut self, task: ResolveTask) -> Result<(), Error> {
        // Root-declared `pnpm.overrides` opts the user into the
        // rewritten `link:`/`file:` target by name, so they bypass
        // the exotic-subdep block — otherwise an override aimed at a
        // transitive of a registry package would always lose to the
        // default-on guard.
        if !task.range_from_override
            && should_block_exotic_subdep(
                &task,
                &self.resolved,
                self.resolver
                    .dependency_policy
                    .blocks_exotic_subdep(&task.name),
            )
        {
            return Err(Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
                name: task.name.clone(),
                spec: task.range.clone(),
                parent: task
                    .parent
                    .clone()
                    .unwrap_or_else(|| "<unknown>".to_string()),
                ancestors: task.ancestors.to_vec(),
                importer: task.importer.clone(),
            })));
        }
        // Pull the parent's on-disk package root, when the parent
        // is a directory-backed source. `exec:` stores the
        // generator script path, not the generated package
        // directory, so it cannot safely anchor relative transitive
        // local specifiers.
        let parent_source_root: Option<std::path::PathBuf> = (!task.is_root)
            .then(|| {
                task.parent
                    .as_ref()
                    .and_then(|dp| self.resolved.get(dp))
                    .and_then(|pkg| pkg.local_source.as_ref())
                    .and_then(|src| match src {
                        LocalSource::Directory(p)
                        | LocalSource::Link(p)
                        | LocalSource::Portal(p) => Some(self.resolver.project_root.join(p)),
                        _ => None,
                    })
            })
            .flatten();
        // Override-substituted link:/file: paths are
        // project-root-relative regardless of where the consumer
        // lives — pin them at the root before any importer/parent
        // fallback wins.
        let importer_root = if task.range_from_override {
            self.resolver.project_root.clone()
        } else {
            parent_source_root.clone().unwrap_or_else(|| {
                if task.importer == "." {
                    self.resolver.project_root.clone()
                } else {
                    self.resolver.project_root.join(&task.importer)
                }
            })
        };
        let Some(raw_local) = LocalSource::parse(&task.range, &importer_root) else {
            return Err(Error::Registry(
                task.name.clone(),
                format!("unparseable local specifier: {}", task.range),
            ));
        };
        // Git and remote-tarball specifiers don't reference a path,
        // so they pass through regardless of parent shape.
        // Absolute paths need no parent anchor. Relative local paths
        // require a parent source root or a project-root override.
        if !task.is_root
            && parent_source_root.is_none()
            && !task.range_from_override
            && raw_local.path().is_some_and(|path| !path.is_absolute())
        {
            return Err(Error::Registry(
                task.name.clone(),
                format!(
                    "transitive local specifier {} cannot be resolved without the parent package source root",
                    task.range
                ),
            ));
        }
        let mut local_peers = BTreeMap::new();
        let mut local_peers_meta = BTreeMap::new();
        let mut local_integrity = None;
        let mut local_bundles = Vec::new();
        let (mut local, real_version, mut target_deps, mut target_optional_deps, integrity) =
            if let LocalSource::Git(ref g) = raw_local {
                let shallow =
                    aube_store::git_host_in_list(&g.url, &self.resolver.git_shallow_hosts);
                let (resolved_local, manifest, integrity) =
                    resolve_git_source(&task.name, g, shallow, Some(self.resolver.client.as_ref()))
                        .await
                        .map_err(|e| {
                            Error::Registry(
                                task.name.clone(),
                                format!("git resolve {}: {e}", task.range),
                            )
                        })?;
                let integrity = integrity.or_else(|| {
                    self.locked_index.find_local_source_integrity(
                        &task.name,
                        &manifest.version,
                        &resolved_local,
                    )
                });
                local_peers = manifest.peer_dependencies;
                local_peers_meta = manifest.peer_dependencies_meta;
                (
                    resolved_local,
                    manifest.version,
                    manifest.dependencies,
                    BTreeMap::new(),
                    integrity,
                )
            } else if let LocalSource::RemoteTarball(ref t) = raw_local {
                let (resolved_local, manifest) =
                    resolve_remote_tarball(&task.name, t, self.resolver.client.as_ref())
                        .await
                        .map_err(|e| {
                            Error::Registry(
                                task.name.clone(),
                                format!("remote tarball {}: {e}", task.range),
                            )
                        })?;
                let integrity = match &resolved_local {
                    LocalSource::RemoteTarball(tarball) if !tarball.integrity.is_empty() => {
                        Some(tarball.integrity.clone())
                    }
                    _ => None,
                };
                local_peers = manifest.peer_dependencies;
                local_peers_meta = manifest.peer_dependencies_meta;
                (
                    resolved_local,
                    manifest.version,
                    manifest.dependencies,
                    BTreeMap::new(),
                    integrity,
                )
            } else {
                // Rewrite the path to be relative to the project root so
                // every downstream consumer can resolve it with a single
                // `project_root.join(rel)`.
                let local = rebase_local(&raw_local, &importer_root, &self.resolver.project_root);
                let (version, deps, optional_deps) =
                    if matches!(local, LocalSource::Exec(_)) {
                        if self.resolver.ignore_scripts {
                            return Err(Error::Registry(
                                task.name.clone(),
                                format!(
                                    "{} requires executing its generator, but scripts are disabled",
                                    local.specifier()
                                ),
                            ));
                        }
                        if let Some(gate) = &self.resolver.exec_gate {
                            gate()
                                .await
                                .map_err(|message| Error::Registry(task.name.clone(), message))?;
                        }
                        let (version, deps) =
                            resolve_exec_manifest(&task.name, &local, &self.resolver.project_root)
                                .await?;
                        (version, deps, BTreeMap::new())
                    } else {
                        let manifest = read_local_manifest(&raw_local, &importer_root)
                            .unwrap_or_else(|_| crate::local_source::LocalManifest {
                                name: task.name.clone(),
                                integrity: None,
                                bundled_dependencies: Vec::new(),
                                version: "0.0.0".to_string(),
                                dependencies: BTreeMap::new(),
                                optional_dependencies: BTreeMap::new(),
                                peer_dependencies: BTreeMap::new(),
                                peer_dependencies_meta: BTreeMap::new(),
                            });
                        local_integrity = manifest.integrity;
                        local_bundles = manifest.bundled_dependencies;
                        local_peers = manifest.peer_dependencies;
                        local_peers_meta = manifest.peer_dependencies_meta;
                        (
                            manifest.version,
                            manifest.dependencies,
                            manifest.optional_dependencies,
                        )
                    };
                (local, version, deps, optional_deps, local_integrity)
            };
        attach_integrity_to_git_source(&mut local, integrity.as_deref());
        // Apply `packageExtensions` to non-registry packages too. The
        // registry path applies them to the picked VersionMetadata; git /
        // remote-tarball / directory packages resolve through this path
        // with a flat dependency map, so without this an extension
        // targeting a git dep (e.g. a connector the package require()s at
        // runtime) is dropped and never linked as a sibling under the
        // global virtual store.
        apply_package_extensions_to_deps(
            &task.name,
            &real_version,
            &mut target_deps,
            &self.resolver.dependency_policy.package_extensions,
        );
        // After the extensions: one may re-add a child the tarball already ships.
        for name in &local_bundles {
            target_deps.remove(name);
            target_optional_deps.remove(name);
        }
        target_optional_deps.retain(|name, _| !target_deps.contains_key(name));
        let declared_dependencies: BTreeMap<String, String> = target_deps
            .iter()
            .chain(target_optional_deps.iter())
            .map(|(name, spec)| (name.clone(), spec.clone()))
            .collect();
        let dep_path = local.dep_path(&task.name);
        let linked_name = task.name.clone();

        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }

        // Wire parent → this exotic transitive. Without this, the
        // parent snapshot's `dependencies` map omits the
        // git/url/file subdep entirely, so the linker never creates
        // the sibling symlink inside the parent's node_modules and
        // the package fails to resolve at runtime. The value is the
        // dep_path tail (e.g. `git+<hash>`) so the linker can
        // reconstruct the full dep_path by concatenating
        // `{name}@{value}`.
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            // `local.dep_path(name)` always returns `{name}@{tail}`;
            // if that invariant ever breaks we'd silently store a
            // malformed dep value that the pnpm writer would emit
            // as-is.
            let name_prefix = format!("{}@", task.name);
            debug_assert!(
                dep_path.starts_with(&name_prefix),
                "local.dep_path returned {dep_path:?} without expected prefix {name_prefix:?}"
            );
            let dep_tail = dep_path
                .strip_prefix(&name_prefix)
                .unwrap_or(&dep_path)
                .to_string();
            parent_pkg
                .dependencies
                .insert(task.name.clone(), dep_tail.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), dep_tail);
            }
        }

        if self.visited.insert(std::sync::Arc::from(dep_path.as_str())) {
            self.resolved.insert(
                dep_path.clone(),
                LockedPackage {
                    name: linked_name.clone(),
                    version: real_version.clone(),
                    integrity: integrity.clone(),
                    dep_path: dep_path.clone(),
                    local_source: Some(local.clone()),
                    peer_dependencies: local_peers,
                    peer_dependencies_meta: local_peers_meta,
                    bundled_dependencies: local_bundles,
                    declared_dependencies,
                    ..Default::default()
                }
                .with_declared_dependencies_known(),
            );
            if let Some(ref tx) = self.resolver.resolved_tx {
                let pending = self.queue.len()
                    + self.fetcher.in_flight_count()
                    + self.deferred_transitives.len();
                let _ = tx
                    .send(ResolvedPackage {
                        dep_path: dep_path.clone(),
                        name: linked_name.clone(),
                        version: real_version.clone(),
                        integrity: integrity.clone(),
                        tarball_url: None,
                        // local_source deps aren't aliased —
                        // `file:`/`link:` specifiers go through the
                        // local-source branch, not the `npm:`
                        // rewrite.
                        alias_of: None,
                        local_source: Some(local.clone()),
                        // Local `file:`/`link:` packages never carry
                        // npm-style platform constraints — they're
                        // whatever the user points at, so the fetch
                        // coordinator treats them as unconstrained
                        // (always fetch).
                        os: aube_lockfile::PlatformList::new(),
                        cpu: aube_lockfile::PlatformList::new(),
                        libc: aube_lockfile::PlatformList::new(),
                        deprecated: None,
                        unpacked_size: None,
                        pending,
                    })
                    .await;
            }
            // Enqueue transitive deps of the local package
            // (directories, tarballs, portals, and exec outputs —
            // `link:` deps are fully the target's responsibility).
            if !matches!(local, LocalSource::Link(_)) {
                let mut child_ancestors = task.ancestors.to_vec();
                child_ancestors.push((linked_name.clone(), real_version.clone()));
                let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();
                for (child_name, child_range) in target_deps {
                    self.queue.push_back(ResolveTask::transitive(
                        child_name,
                        child_range,
                        DepType::Production,
                        dep_path.clone(),
                        task.importer.clone(),
                        child_ancestors.clone(),
                    ));
                }
                for (child_name, child_range) in target_optional_deps {
                    if self
                        .resolver
                        .ignored_optional_dependencies
                        .contains(&child_name)
                    {
                        continue;
                    }
                    let child_task = ResolveTask::transitive(
                        child_name.clone(),
                        child_range.clone(),
                        DepType::Optional,
                        dep_path.clone(),
                        task.importer.clone(),
                        child_ancestors.clone(),
                    );
                    if is_non_registry_specifier(&child_range)
                        && should_block_exotic_subdep(
                            &child_task,
                            &self.resolved,
                            self.resolver
                                .dependency_policy
                                .blocks_exotic_subdep(&child_name),
                        )
                    {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_EXOTIC_SUBDEP_SKIPPED,
                            "skipping optional dependency {child_name} of {linked_name} — \
                             exotic specifier \"{child_range}\" blocked by blockExoticSubdeps"
                        );
                        continue;
                    }
                    self.queue.push_back(child_task);
                }
            }
        }
        if task.is_root {
            self.note_root_done();
        }
        Ok(())
    }

    /// Apply catalog, override, and `npm:`/`jsr:` alias rewrites
    /// in-place on `task`.
    ///
    /// Runs a small fixed-point loop (capped at 2 iterations) over
    /// override → npm-alias → jsr-alias, since two interleavings need
    /// to work together: (1) an override whose value is itself an
    /// `npm:` alias, and (2) an alias-declared dep whose override
    /// targets the real package. After one alias rewrite the name is
    /// canonical, so two iterations is enough.
    ///
    /// Returns `Ok(true)` to continue processing, `Ok(false)` when an
    /// override of `"-"` dropped the dep entirely (caller should skip
    /// to the next task), or `Err(_)` for malformed `jsr:` specs.
    fn preprocess_task(
        resolver: &Resolver,
        task: &mut ResolveTask,
        catalog_picks: &mut BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<bool, Error> {
        // Catalog protocol: rewrite `catalog:` / `catalog:<name>` to
        // the workspace catalog's actual range *before* the override
        // loop, so overrides can still target a catalog dep by bare
        // name. The raw `catalog:...` text stays in `original_specifier`;
        // the separate lockfile field changes only if an override fires.
        //
        // The pick is only recorded in the lockfile's `catalogs:` block
        // when the catalog value survives the override pass below: pnpm
        // drops entries whose range an override replaced.
        //
        // pnpm applies overrides to the declared specifier before it
        // expands catalogs, so a version-qualified selector such as
        // `foo@^3` is tested against the literal `catalog:` text, never
        // intersects it, and leaves the dependency on its catalog entry.
        // `catalog_declaration` keeps that text for override matching
        // until an override replaces the declaration.
        let mut catalog_pick: Option<(String, String)> = None;
        let mut catalog_declaration: Option<String> = None;
        if let Some((catalog_name, real_range)) =
            resolver.resolve_catalog_spec(&task.name, &task.range)?
        {
            tracing::trace!("catalog: {} {} -> {}", task.name, task.range, real_range);
            catalog_declaration = Some(std::mem::replace(&mut task.range, real_range.clone()));
            catalog_pick = Some((catalog_name, real_range));
        }

        for _ in 0..2 {
            let mut changed = false;
            if let Some(override_spec) = pick_override_spec(
                &resolver.override_rules,
                &task.name,
                catalog_declaration.as_deref().unwrap_or(&task.range),
                &task.ancestors,
            ) {
                // pnpm's removal marker: an override value of `"-"`
                // drops the dep edge entirely. Skip before
                // catalog/alias rewrites so `-` never reaches the
                // registry resolver.
                if override_spec == "-" {
                    tracing::trace!("override: {}@{} -> dropped", task.name, task.range);
                    return Ok(false);
                }
                // An override may itself point at a catalog entry
                // (e.g. `"overrides": {"foo": "catalog:"}`). The
                // catalog pre-pass above already ran against the
                // original range, so resolve the indirection here
                // before assigning — otherwise `catalog:` leaks
                // through to the registry resolver.
                let effective_spec =
                    match resolver.resolve_catalog_spec(&task.name, &override_spec)? {
                        Some((_, real_range)) => real_range,
                        None => override_spec,
                    };
                // pnpm records the override-applied specifier for direct
                // importer dependencies. Keep ordinary `catalog:` dependencies
                // verbatim, but once an override fires use its effective value
                // (including catalog expansion) in the lockfile importer.
                // A `link:`/`file:` override is recorded relative to the
                // importer, as pnpm records it.
                if task.is_root {
                    task.lockfile_override_specifier = Some(
                        aube_lockfile::importer_relative_override(&effective_spec, &task.importer)
                            .unwrap_or_else(|| effective_spec.clone()),
                    );
                }
                // Overrides are declared at the project root, so a
                // substituted `link:`/`file:` path is project-root-relative
                // — mark the task so the local-source branch anchors it
                // correctly. That holds even when the override's value
                // equals the declaration: pnpm applies the override then
                // too, and resolves the path from the root.
                if is_non_registry_specifier(&effective_spec) {
                    task.range_from_override = true;
                }
                // The override replaced the catalog reference, so the
                // pre-pass pick no longer drives resolution. pnpm expands
                // a `catalog:` override value when it reads the config and
                // never records it in `catalogs:`, so neither does aube.
                catalog_pick = None;
                catalog_declaration = None;
                // A bare override value (not itself an `npm:`/`jsr:`
                // alias) targets `task.name`, undoing any alias the
                // task carried. That holds when the value equals the
                // current range too: a task rebuilt from a locked alias
                // edge already has the locked version as its range.
                // The alias pass below picks up a new target on the
                // next iteration if the override's value is an alias.
                if task.real_name.is_some()
                    && !effective_spec.starts_with("npm:")
                    && !effective_spec.starts_with("jsr:")
                {
                    task.real_name = None;
                }
                if task.range != effective_spec {
                    tracing::trace!(
                        "override: {}@{} -> {}",
                        task.name,
                        task.range,
                        effective_spec
                    );
                    task.range = effective_spec;
                    changed = true;
                }
            }
            if let Some(rest) = task.range.strip_prefix("npm:") {
                // The separator for a scoped alias is the `@` after
                // its package name, not the scope sigil. A missing
                // separator means the alias has no explicit range and
                // therefore follows npm's `latest` default.
                let range_separator = if rest.starts_with('@') {
                    rest.find('/').and_then(|slash_idx| {
                        rest[slash_idx + 1..]
                            .find('@')
                            .map(|at_idx| slash_idx + 1 + at_idx)
                    })
                } else {
                    rest.find('@')
                };
                let (real_name, real_range) = match range_separator {
                    Some(at_idx) => (&rest[..at_idx], &rest[at_idx + 1..]),
                    None => (rest, "latest"),
                };
                // Keep `task.name` as the user-facing alias; stash
                // the registry name on `real_name`. Only packument /
                // tarball fetch sites (via `task.registry_name()`)
                // hit the real package.
                if task.real_name.as_deref() != Some(real_name) || real_range != task.range {
                    tracing::trace!("npm alias: {} -> {}@{}", task.name, real_name, real_range);
                    task.real_name = Some(real_name.to_string());
                    task.range = real_range.to_string();
                    changed = true;
                }
            }
            // `jsr:<range>` and `jsr:<@scope/name>[@<range>]` both
            // land here. JSR's npm-compat endpoint serves every
            // package under `@jsr/<scope>__<name>`; keep `task.name`
            // as the JSR-facing identity and stash the npm-compat
            // name in `real_name`. Only registry IO should see
            // `@jsr/...`.
            if let Some(rest) = task.range.strip_prefix("jsr:") {
                let (jsr_name_raw, jsr_range) = if let Some(body) = rest.strip_prefix('@') {
                    match body.rfind('@') {
                        Some(rel_at) => {
                            // Indices are relative to `body`; add 1
                            // for the `@` we just stripped so we
                            // can slice against the original `rest`.
                            let at_idx = rel_at + 1;
                            (rest[..at_idx].to_string(), rest[at_idx + 1..].to_string())
                        }
                        None => (rest.to_string(), "latest".to_string()),
                    }
                } else {
                    // Bare range form — the manifest key carries the
                    // JSR name (e.g. `"@std/collections": "jsr:^1"`).
                    (task.name.clone(), rest.to_string())
                };
                match aube_registry::jsr::jsr_to_npm_name(&jsr_name_raw) {
                    Some(npm_name) => {
                        if task.real_name.as_deref() != Some(npm_name.as_str())
                            || jsr_range != task.range
                        {
                            tracing::trace!("jsr: {} -> {}@{}", task.name, npm_name, jsr_range);
                            task.real_name = Some(npm_name);
                            task.range = jsr_range;
                            changed = true;
                        }
                    }
                    None => {
                        return Err(Error::Registry(
                            task.name.clone(),
                            format!(
                                "invalid jsr: spec `{}` — expected `jsr:@scope/name[@range]`",
                                task.range,
                            ),
                        ));
                    }
                }
            }
            if !changed {
                break;
            }
        }
        if let Some((catalog_name, real_range)) = catalog_pick {
            catalog_picks
                .entry(catalog_name)
                .or_default()
                .insert(task.name.clone(), real_range);
        }
        Ok(true)
    }

    /// Apply the same extensions and readPackage hook when picking a version
    /// or refreshing a locked package's dependency declarations.
    async fn prepare_dependency_metadata(
        &mut self,
        mut metadata: aube_registry::VersionMetadata,
    ) -> Result<aube_registry::VersionMetadata, Error> {
        apply_package_extensions(
            &mut metadata,
            &self.resolver.dependency_policy.package_extensions,
        );
        // Hooks may edit dependencies, but cannot replace package identity
        // or artifact metadata. Preserve the existing fresh-resolution rules.
        if let Some(hook) = self.resolver.read_package_hook.as_mut() {
            let mut after = hook.read_package(metadata.clone()).await.map_err(|e| {
                Error::Registry(metadata.name.clone(), format!("readPackage hook: {e}"))
            })?;
            if after.name != metadata.name || after.version != metadata.version {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_HOOK_IDENTITY_REWRITTEN,
                    "[pnpmfile] readPackage rewrote {}@{} identity to {}@{}; \
                             aube ignores identity edits",
                    metadata.name,
                    metadata.version,
                    after.name,
                    after.version,
                );
            }
            after.name = metadata.name;
            after.version = metadata.version;
            after.dist = metadata.dist;
            after.os = metadata.os;
            after.cpu = metadata.cpu;
            after.libc = metadata.libc;
            after.bundled_dependencies = metadata.bundled_dependencies;
            after.has_install_script = metadata.has_install_script;
            after.deprecated = metadata.deprecated;
            metadata = after;
        }
        Ok(metadata)
    }

    fn optional_peer_is_independently_provided(&self, pkg: &LockedPackage, name: &str) -> bool {
        let Some(graph) = self.existing else {
            return false;
        };
        let Some(tail) = pkg.dependencies.get(name) else {
            return false;
        };
        aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
            .is_some_and(|key| self.independent_locked_packages.contains(&key))
    }

    fn optional_peer_was_optional_only(&self, pkg: &LockedPackage, name: &str) -> bool {
        let Some(graph) = self.existing else {
            return false;
        };
        let Some(tail) = pkg.dependencies.get(name) else {
            return false;
        };
        aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
            .is_some_and(|key| self.optional_only_locked_packages.contains(&key))
    }

    /// Whether the peer pass should rebind the optional peer `name` of
    /// `pkg` per context instead of reusing the snapshot's binding: the
    /// locked snapshots of `pkg`'s version bind it to different versions
    /// (or some leave it unbound), and the graph-wide lookup has an
    /// independently reachable, in-range provider to fall back on. Without
    /// that provider a context with no nearby one would lose its binding,
    /// so the snapshot's edge stays as the fallback.
    fn optional_peer_rebinds_per_context(&self, pkg: &LockedPackage, name: &str) -> bool {
        fn bound_version<'p>(variant: &'p LockedPackage, name: &str) -> Option<&'p str> {
            let tail = variant.dependencies.get(name)?;
            let tail = tail
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('@'))
                .unwrap_or(tail);
            tail.split('(').next()
        }
        if !self.resolver.dedupe_peer_dependents {
            return false;
        }
        let Some(range) = pkg.peer_dependencies.get(name) else {
            return false;
        };
        let bound = bound_version(pkg, name);
        let varies = self
            .locked_index
            .variants(&pkg.name, &pkg.version)
            .any(|variant| bound_version(variant, name) != bound);
        varies
            && self.locked_index.variants_named(name).any(|provider| {
                self.independent_locked_packages
                    .contains(&provider.dep_path)
                    && crate::peer_context::peer_version_satisfies(&provider.version, range)
            })
    }

    /// Wire `task` into the resolver graph as a reuse of an
    /// already-known `version`.
    ///
    /// Updates the importer's direct-dep list (when `task.is_root`),
    /// records the dep edge on the parent package's `dependencies`
    /// map (plus `optional_dependencies` when applicable), and bumps
    /// the pending-directs counter. Used by both the workspace-link
    /// and sibling-dedupe branches, which differ only in where they
    /// source the `version` from.
    fn link_to_existing_version(&mut self, task: &ResolveTask, version: &str) {
        let dep_path = dep_path_for(&task.name, version);
        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), version.to_string());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), version.to_string());
            }
        }
        if task.is_root {
            self.note_root_done();
        }
    }

    /// Try to resolve `task` against the workspace.
    ///
    /// Two cases link rather than going to the registry: an explicit
    /// `workspace:` protocol (range accepted unconditionally for
    /// `*`/`^`/`~`/`""`, range-checked otherwise) and a bare semver
    /// range whose name matches a workspace package whose version
    /// satisfies the range (yarn-v1 / npm / bun default). Returns
    /// true when the task was wired to the local workspace copy.
    fn try_workspace_link(&mut self, task: &ResolveTask) -> bool {
        let Some(ws_version) = self.workspace_packages.get(&task.name) else {
            return false;
        };
        let matches = match task.range.strip_prefix("workspace:") {
            // workspace:*, workspace:^, workspace:~ bind to whatever
            // local version is. pnpm's "don't pin me, just track
            // local" sigils.
            Some("" | "*" | "^" | "~") => true,
            // workspace:<range> must still satisfy the local version.
            Some(rest) => version_satisfies(ws_version, rest),
            // Bare semver paths. Special-case `*`/`""` so a workspace
            // with a placeholder version like `0.0.0-0` (common in
            // changesets-managed repos) still links instead of falling
            // through to the registry.
            None if task.range.is_empty() || task.range == "*" => true,
            None => version_satisfies(ws_version, &task.range),
        };
        if !matches {
            return false;
        }
        let ws_version = ws_version.clone();
        self.link_to_existing_version(task, &ws_version);
        true
    }

    /// Try to resolve `task` against an entry in the existing
    /// lockfile.
    ///
    /// Runs after sibling dedupe — these are the two "free" paths
    /// that avoid registry IO. When the lockfile carries a satisfying
    /// non-vulnerable entry, this:
    ///   1. drops optional deps whose platform doesn't fit the host
    ///      (so frozen installs work on a different machine than
    ///      where the lockfile was written),
    ///   2. wires up the importer + parent edges,
    ///   3. streams the resolved package to the early-fetch
    ///      consumer (`resolved_tx`),
    ///   4. re-inserts the locked package into `resolved` (carrying
    ///      peer deps forward so the post-pass sees them without a
    ///      packument refetch),
    ///   5. enqueues the locked package's transitives (stripping any
    ///      peer-context suffix and any `name@` prefix yarn/bun
    ///      writers carry).
    ///
    /// Returns true when a lockfile entry handled the task (whether
    /// fully resolved or dropped as a platform-mismatched optional).
    async fn try_lockfile_reuse(&mut self, task: &ResolveTask) -> Result<bool, Error> {
        let Some(locked_pkg) = self.find_locked(task) else {
            return Ok(false);
        };
        // Drop optional deps whose platform constraints don't match
        // the active host / supported set. Handles frozen/lockfile
        // installs on a different machine than the one that wrote
        // the lockfile.
        if task.dep_type == DepType::Optional
            && !is_supported(
                &locked_pkg.os,
                &locked_pkg.cpu,
                &locked_pkg.libc,
                &self.resolver.supported_architectures,
            )
        {
            tracing::debug!(
                "skipping optional dep {}@{}: platform mismatch",
                task.name,
                locked_pkg.version
            );
            if task.is_root
                && let Some(spec) = task.original_specifier.as_ref()
            {
                self.skipped_optional_dependencies
                    .entry(task.importer.clone())
                    .or_default()
                    .insert(task.name.clone(), spec.clone());
            }
            if task.is_root {
                self.note_root_done();
            }
            return Ok(true);
        }
        // Snapshots do not distinguish optional peers from dependencies
        // with the same name. That ambiguity also survives conversion to npm,
        // whose writer may omit the dependency declaration. Consult the
        // package metadata before dropping such an edge, even if the parsed
        // format normally carries a complete declaration map.
        // Online resolves verify declarations even when the locked target
        // survives: a format conversion may have lost the dependency type.
        // Offline, use available declarations or preserve the encoded edge
        // only when its exact target is independently reachable.
        let metadata_available = self
            .resolver
            .cache
            .get(task.registry_name())
            .is_some_and(|packument| packument.versions.contains_key(&locked_pkg.version));
        let refresh_declarations = locked_pkg
            .peer_dependencies_meta
            .iter()
            .any(|(name, meta)| {
                meta.optional
                    && locked_pkg.dependencies.contains_key(name)
                    && !locked_pkg.declared_dependencies.contains_key(name)
                    && (self.resolver.client.network_mode() != aube_registry::NetworkMode::Offline
                        || metadata_available
                        || (!self.optional_peer_is_independently_provided(locked_pkg, name)
                            && !self.optional_peer_was_optional_only(locked_pkg, name))
                        || self.refreshed_dependency_metadata.contains_key(&(
                            task.registry_name().to_string(),
                            locked_pkg.version.clone(),
                        )))
            });
        let mut hydrated;
        let locked_pkg = if refresh_declarations {
            let key = (task.registry_name().to_string(), locked_pkg.version.clone());
            let metadata = if let Some(metadata) = self.refreshed_dependency_metadata.get(&key) {
                metadata.clone()
            } else if let Some(metadata) = self.prefetched_raw_metadata.remove(&key) {
                let metadata = self.prepare_dependency_metadata(metadata).await?;
                self.refreshed_dependency_metadata
                    .insert(key, metadata.clone());
                metadata
            } else {
                let Some(packument) = self.resolver.cache.get(task.registry_name()) else {
                    return Ok(false);
                };
                let Some(metadata) = packument.versions.get(&locked_pkg.version) else {
                    return Ok(false);
                };
                let metadata = metadata
                    .metadata()
                    .map_err(|error| Error::Registry(task.name.clone(), error.to_string()))?
                    .clone();
                let metadata = self.prepare_dependency_metadata(metadata).await?;
                self.refreshed_dependency_metadata
                    .insert(key, metadata.clone());
                metadata
            };
            hydrated = locked_pkg.clone().with_declared_dependencies_known();
            hydrated.declared_dependencies = metadata.dependencies;
            hydrated
                .declared_dependencies
                .extend(metadata.optional_dependencies.clone());
            // A conversion may also have lost whether the real edge was
            // optional. Restore its type while retaining the locked target.
            hydrated.optional_dependencies = locked_pkg
                .dependencies
                .iter()
                .filter(|(name, _)| metadata.optional_dependencies.contains_key(*name))
                .map(|(name, version)| (name.clone(), version.clone()))
                .collect();
            &hydrated
        } else {
            locked_pkg
        };
        let version = locked_pkg.version.clone();
        let dep_path = dep_path_for(&task.name, &version);

        if task.is_root
            && let Some(deps) = self.importers.get_mut(&task.importer)
        {
            deps.push(DirectDep {
                name: task.name.clone(),
                dep_path: dep_path.clone(),
                dep_type: task.dep_type,
                specifier: task.lockfile_specifier(),
            });
        }
        if let Some(ref parent_dp) = task.parent
            && let Some(parent_pkg) = self.resolved.get_mut(parent_dp)
        {
            parent_pkg
                .dependencies
                .insert(task.name.clone(), version.clone());
            if task.dep_type == DepType::Optional {
                parent_pkg
                    .optional_dependencies
                    .insert(task.name.clone(), version.clone());
            }
        }
        if self.visited.insert(std::sync::Arc::from(dep_path.as_str())) {
            self.resolved_versions
                .entry(task.name.clone())
                .or_default()
                .push(version.clone());

            // Carry any round-tripped publish time forward so (a) the
            // cutoff computation at the end of wave 0 can see reused
            // directs alongside freshly-resolved ones and (b) the
            // next lockfile write preserves the existing `time:`
            // entry even when this install reuses the locked version
            // without re-fetching a packument.
            if self.resolver.should_record_times()
                && let Some(g) = self.existing
                && let Some(t) = g.times.get(&dep_path)
            {
                self.resolved_times.insert(dep_path.clone(), t.clone());
            }

            if let Some(ref tx) = self.resolver.resolved_tx {
                let pending = self.queue.len()
                    + self.fetcher.in_flight_count()
                    + self.deferred_transitives.len();
                let _ = tx
                    .send(ResolvedPackage {
                        dep_path: dep_path.clone(),
                        name: task.name.clone(),
                        version: version.clone(),
                        integrity: locked_pkg.integrity.clone(),
                        tarball_url: locked_pkg.tarball_url.clone(),
                        // Carry the alias identity through the reuse
                        // path — the existing `locked_pkg` already
                        // records it if the lockfile held an aliased
                        // entry, so the streaming fetch still hits
                        // the real registry name.
                        alias_of: locked_pkg.alias_of.clone(),
                        local_source: locked_pkg.local_source.clone(),
                        os: locked_pkg.os.clone(),
                        cpu: locked_pkg.cpu.clone(),
                        libc: locked_pkg.libc.clone(),
                        // Lockfile reuse skips the packument fetch, so
                        // we have no deprecation message to forward
                        // here. `aube deprecations` re-queries
                        // packuments live for the after-the-fact view.
                        deprecated: None,
                        // Same reasoning: lockfile reuse doesn't
                        // refetch the packument and LockedPackage
                        // doesn't carry size metadata, so the
                        // size-estimate segment stays absent.
                        unpacked_size: None,
                        pending,
                    })
                    .await;
            }

            // Carry declared peer deps forward from the existing
            // lockfile so subsequent peer-context computation sees
            // them without a re-fetch.
            self.resolved.insert(
                dep_path.clone(),
                LockedPackage {
                    files: locked_pkg.files.clone(),
                    name: task.name.clone(),
                    version: version.clone(),
                    integrity: locked_pkg.integrity.clone(),
                    dependencies: BTreeMap::new(),
                    optional_dependencies: BTreeMap::new(),
                    peer_dependencies: locked_pkg.peer_dependencies.clone(),
                    peer_dependencies_meta: locked_pkg.peer_dependencies_meta.clone(),
                    dep_path: dep_path.clone(),
                    local_source: locked_pkg.local_source.clone(),
                    os: locked_pkg.os.clone(),
                    cpu: locked_pkg.cpu.clone(),
                    libc: locked_pkg.libc.clone(),
                    bundled_dependencies: locked_pkg.bundled_dependencies.clone(),
                    optional: locked_pkg.optional,
                    transitive_peer_dependencies: locked_pkg.transitive_peer_dependencies.clone(),
                    tarball_url: locked_pkg.tarball_url.clone(),
                    registry_git_hosted: locked_pkg.registry_git_hosted,
                    alias_of: locked_pkg.alias_of.clone(),
                    yarn_checksum: locked_pkg.yarn_checksum.clone(),
                    engines: locked_pkg.engines.clone(),
                    bin: locked_pkg.bin.clone(),
                    declared_dependencies: locked_pkg.declared_dependencies.clone(),
                    license: locked_pkg.license.clone(),
                    funding_url: locked_pkg.funding_url.clone(),
                    extra_meta: locked_pkg.extra_meta.clone(),
                },
            );

            // Enqueue transitive deps from the locked package. Strip
            // any peer-context suffix off the version before treating
            // it as a semver range — a locked `"18.2.0(react@18.2.0)"`
            // tail should match against packuments as just `18.2.0`.
            // Also strip a leading `name@` if present: bun/yarn
            // parsers store transitive deps in `name@version` (full
            // dep_path) form, while pnpm stores bare versions. Without
            // the strip, a yarn/bun-locked `is-odd` would emit a
            // transitive task for is-number with range
            // `"is-number@6.0.0"`, which doesn't parse as semver. The
            // lockfile already omitted bundled dep edges on write, so
            // iterating `locked_pkg.dependencies` naturally skips them.
            let mut child_ancestors = task.ancestors.to_vec();
            child_ancestors.push((task.name.clone(), version.clone()));
            let child_ancestors: Arc<[(String, String)]> = child_ancestors.into();
            for (dep_name, dep_version) in &locked_pkg.dependencies {
                // Keep a locked optional binding when its provider survives.
                // Rebinding from scratch can lose an out-of-range provider that
                // pnpm retains. Removed independent providers still get pruned.
                let peer_only = locked_pkg
                    .peer_dependencies_meta
                    .get(dep_name)
                    .is_some_and(|meta| meta.optional)
                    && !locked_pkg.declared_dependencies.contains_key(dep_name);
                // Reuse picks one snapshot of this version, so a binding the
                // snapshots disagree on belongs to that snapshot's context
                // alone. Handing it to every context would rebind every
                // consumer of an independently reachable provider; let the
                // peer pass rebind each context as a fresh resolve does,
                // as long as it has an in-range provider to bind.
                let retained_optional_peer = peer_only
                    && (self.optional_peer_was_optional_only(locked_pkg, dep_name)
                        || (self.optional_peer_is_independently_provided(locked_pkg, dep_name)
                            && !self.optional_peer_rebinds_per_context(locked_pkg, dep_name)));
                if peer_only && !retained_optional_peer {
                    continue;
                }
                let prefix = format!("{dep_name}@");
                let stripped = dep_version.strip_prefix(&prefix).unwrap_or(dep_version);
                let mut canonical_version =
                    stripped.split('(').next().unwrap_or(stripped).to_string();
                // A peer supplied by the importer or an ancestor through a
                // `file:`/`link:`/git dep records that specifier as the
                // snapshot edge. Re-resolving it here would be a transitive
                // local source; the peer pass re-wires it instead. A name
                // the package also declares as a dependency resolves from
                // its declared range, and peers nothing else supplies keep
                // resolving.
                if locked_pkg.peer_dependencies.contains_key(dep_name)
                    && (is_non_registry_specifier(&canonical_version)
                        || canonical_version.starts_with("link+"))
                    && (task.ancestors.iter().any(|(name, _)| name == dep_name)
                        || self
                            .importer_declared_dep_names
                            .get(&task.importer)
                            .is_some_and(|names| names.contains(dep_name))
                        || self.resolver.resolve_peers_from_workspace_root
                            && self
                                .importer_declared_dep_names
                                .get(".")
                                .is_some_and(|names| names.contains(dep_name)))
                {
                    let declared = locked_pkg
                        .declared_dependencies_known()
                        .then(|| locked_pkg.declared_dependencies.get(dep_name))
                        .flatten();
                    let Some(declared) = declared else {
                        continue;
                    };
                    canonical_version = declared.clone();
                }
                let dep_type = if locked_pkg.optional_dependencies.contains_key(dep_name)
                    || (refresh_declarations && retained_optional_peer)
                {
                    DepType::Optional
                } else {
                    DepType::Production
                };
                self.prefetch_locked_declarations(dep_name, &canonical_version);
                let mut child = ResolveTask::transitive(
                    dep_name.clone(),
                    canonical_version,
                    dep_type,
                    dep_path.clone(),
                    task.importer.clone(),
                    child_ancestors.clone(),
                );
                // The edge records only the version, so an npm alias such as
                // `string-width-cjs: npm:string-width@^4.2.0` arrives here as
                // `string-width-cjs: 4.2.3`. Carry the alias target from the
                // locked child, or the task looks for a package literally
                // named `string-width-cjs` and lockfile reuse skips the
                // locked alias entry.
                child.real_name = self.locked_alias_target(dep_name, stripped);
                self.queue.push_back(child);
            }

            // npm lockfiles record a hoisted peer as a plain package
            // entry rather than an edge on the dependent, so the locked
            // `dependencies` above never reach it. Without an edge the
            // peer, and anything only it reaches, would vanish on the
            // next write; queue required peers the same way a fresh
            // resolve does.
            if self.resolver.auto_install_peers {
                for (dep_name, dep_range) in &locked_pkg.peer_dependencies {
                    let peer_optional = locked_pkg
                        .peer_dependencies_meta
                        .get(dep_name)
                        .is_some_and(|m| m.optional);
                    if peer_optional
                        || locked_pkg.dependencies.contains_key(dep_name)
                        || locked_pkg.bundled_dependencies.contains(dep_name)
                        || self.peer_supplied_by_scope(task, dep_name)
                        || (self
                            .resolver
                            .dependency_policy
                            .blocks_exotic_subdep(dep_name)
                            && is_non_registry_specifier(dep_range))
                    {
                        continue;
                    }
                    self.prefetch_locked_declarations(dep_name, dep_range);
                    self.queue.push_back(ResolveTask::transitive(
                        dep_name.clone(),
                        dep_range.clone(),
                        DepType::Production,
                        dep_path.clone(),
                        task.importer.clone(),
                        child_ancestors.clone(),
                    ));
                }
            }
        }
        self.lockfile_reuse_count += 1;
        if task.is_root {
            self.note_root_done();
        }
        Ok(true)
    }

    /// The registry package behind the locked edge `name: tail` when that
    /// edge is an npm alias, so a task rebuilt from the edge keeps the alias.
    fn locked_alias_target(&self, name: &str, tail: &str) -> Option<String> {
        let graph = self.existing?;
        let key =
            aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))?;
        graph.packages.get(&key)?.alias_of.clone()
    }

    /// The package `task`'s importer had locked for it, while that version
    /// still satisfies the range and isn't vulnerable.
    fn locked_root_pkg(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        if !task.is_root {
            return None;
        }
        let locked = self
            .locked_importer_pkgs
            .get(&(task.importer.as_str(), task.name.as_str()))?;
        let pkg = locked.pkg;
        // Same check as the importer edge match in `independent_locked_packages`.
        let spec_unchanged = locked.specifier.is_some_and(|spec| {
            spec == task.range || task.lockfile_specifier().as_deref() == Some(spec)
        });
        (spec_unchanged
            && pkg.name == task.name
            && pkg.registry_name() == task.registry_name()
            && version_satisfies(&pkg.version, &task.range)
            && !is_vulnerable(
                task.registry_name(),
                &pkg.version,
                &self.resolver.vulnerable_ranges,
            ))
        .then_some(pkg)
    }

    /// The locked package lockfile reuse settles `task` on: the importer's
    /// own locked version for a root dep, otherwise the first satisfying,
    /// non-vulnerable locked version of the name. An entry for another
    /// package under the same alias is never reused.
    fn find_locked(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        self.locked_root_pkg(task).or_else(|| {
            // Check the alias target inside the search, so a stale entry for an
            // old target doesn't hide a valid one later in the bucket.
            self.locked_index.variants_named(&task.name).find(|pkg| {
                pkg.registry_name() == task.registry_name()
                    && version_satisfies(&pkg.version, &task.range)
                    && !is_vulnerable(
                        task.registry_name(),
                        &pkg.version,
                        &self.resolver.vulnerable_ranges,
                    )
            })
        })
    }

    /// Try to resolve `task` against a version another task already
    /// settled on this run.
    ///
    /// In the wave-based code this was a post-fetch check; in the
    /// pipelined loop it runs up-front so dedupable tasks never block
    /// on a fetch or a lockfile scan. Returns true when a satisfying,
    /// non-vulnerable sibling version was found and wired in.
    fn try_sibling_dedupe(&mut self, task: &ResolveTask) -> bool {
        // A root dep keeps its importer's locked version: share it when it is
        // already resolved, and otherwise let lockfile reuse pick it up rather
        // than settling on whichever other version resolved first.
        let locked_root = self.locked_root_pkg(task);
        let Some(matched_ver) = self.resolved_versions.get(&task.name).and_then(|versions| {
            versions
                .iter()
                .find(|v| match locked_root {
                    Some(pkg) => **v == pkg.version,
                    None => {
                        // Names match, but an alias and the literal package
                        // can share one: only reuse the same registry package.
                        self.resolved
                            .get(&dep_path_for(&task.name, v))
                            .is_none_or(|pkg| pkg.registry_name() == task.registry_name())
                            && version_satisfies(v, &task.range)
                            && !is_vulnerable(
                                task.registry_name(),
                                v,
                                &self.resolver.vulnerable_ranges,
                            )
                    }
                })
                .cloned()
        }) else {
            return false;
        };
        self.link_to_existing_version(task, &matched_ver);
        true
    }
}

/// Find peer providers whose locked roots are still requested. Following
/// only real dependency edges prevents a stale optional-peer binding (or a cycle of
/// such bindings) from proving its own reachability during an offline repair.
fn independent_locked_packages(
    existing: Option<&LockfileGraph>,
    tasks: &VecDeque<ResolveTask>,
    resolver: &Resolver,
) -> FxHashSet<String> {
    let reached = FxHashSet::default();
    let Some(graph) = existing else {
        return reached;
    };
    // Changed overrides can remove or replace an otherwise ordinary edge.
    if graph.overrides != resolver.lockfile_overrides() {
        return reached;
    }
    let mut pending = Vec::new();
    let mut catalog_picks = BTreeMap::new();
    for task in tasks {
        // Seeded tasks are roots. Run the same catalog/override/alias passes
        // as resolution so the importer check sees the final recorded specifier.
        let mut preprocessed = ResolveTask::root(
            task.name.clone(),
            task.range.clone(),
            task.dep_type,
            task.importer.clone(),
        );
        if !matches!(
            ResolveDriver::preprocess_task(resolver, &mut preprocessed, &mut catalog_picks),
            Ok(true)
        ) {
            // Normal processing reports invalid specs and counts removed roots.
            continue;
        }
        let lockfile_specifier = preprocessed.lockfile_specifier();
        if let Some(dep) = graph.importers.get(&task.importer).and_then(|deps| {
            deps.iter().find(|dep| {
                dep.name == task.name
                    && dep.dep_type == task.dep_type
                    && (dep.specifier.as_deref() == Some(task.range.as_str())
                        || dep.specifier == lockfile_specifier)
            })
        }) && let Some(key) = locked_importer_dep_key(graph, dep)
        {
            pending.push((key, task.dep_type == DepType::Optional));
        }
    }
    // Preserved importers keep their locked packages in the written lockfile.
    for dep in resolver
        .preserved_importers
        .iter()
        .filter_map(|importer| graph.importers.get(importer))
        .flatten()
    {
        if let Some(key) = locked_importer_dep_key(graph, dep) {
            pending.push((key, dep.dep_type == DepType::Optional));
        }
    }
    walk_independent_locked_packages(graph, pending, resolver)
}

/// Index each importer's locked direct deps by `(importer, name)`.
/// An importer's locked package for one direct dep, with the specifier the
/// importer recorded for that edge.
struct LockedRootDep<'a> {
    pkg: &'a LockedPackage,
    specifier: Option<&'a str>,
}

fn locked_importer_pkgs(
    existing: Option<&LockfileGraph>,
) -> FxHashMap<(&str, &str), LockedRootDep<'_>> {
    let mut pkgs = FxHashMap::default();
    let Some(graph) = existing else {
        return pkgs;
    };
    for (importer, deps) in &graph.importers {
        for dep in deps {
            if let Some(pkg) =
                locked_importer_dep_key(graph, dep).and_then(|key| graph.packages.get(&key))
            {
                let specifier = dep.specifier.as_deref();
                pkgs.insert(
                    (importer.as_str(), dep.name.as_str()),
                    LockedRootDep { pkg, specifier },
                );
            }
        }
    }
    pkgs
}

fn locked_importer_dep_key(
    graph: &LockfileGraph,
    dep: &aube_lockfile::DirectDep,
) -> Option<String> {
    if graph.packages.contains_key(&dep.dep_path) {
        return Some(dep.dep_path.clone());
    }
    // An npm alias in a pnpm importer can carry the registry package name in
    // its tail. Resolve that stored edge too.
    let tail = dep.dep_path.strip_prefix(&format!("{}@", dep.name))?;
    aube_lockfile::resolve_dep_edge(&dep.name, tail, |key| graph.packages.contains_key(key))
}

/// pnpm keeps an existing optional-only provider on an unrelated add. A provider
/// that previously had a real dependency path must still lose its peer-only
/// bindings when that path is removed.
fn optional_only_locked_packages(
    existing: Option<&LockfileGraph>,
    resolver: &Resolver,
) -> FxHashSet<String> {
    let Some(graph) = existing else {
        return FxHashSet::default();
    };
    if graph.overrides != resolver.lockfile_overrides() {
        return FxHashSet::default();
    }
    // Historical reachability must not depend on this run's filters.
    let independent = crate::peer_context::independently_reachable_packages(graph);
    graph
        .packages
        .iter()
        .filter(|(key, pkg)| {
            pkg.optional && pkg.local_source.is_none() && !independent.contains(key.as_str())
        })
        .map(|(key, _)| key.clone())
        .collect()
}

fn walk_independent_locked_packages(
    graph: &LockfileGraph,
    mut pending: Vec<(String, bool)>,
    resolver: &Resolver,
) -> FxHashSet<String> {
    let mut reached = FxHashSet::default();
    while let Some((key, optional)) = pending.pop() {
        let Some(pkg) = graph.packages.get(&key) else {
            continue;
        };
        if optional
            && (resolver.ignored_optional_dependencies.contains(&pkg.name)
                || !is_supported(
                    &pkg.os,
                    &pkg.cpu,
                    &pkg.libc,
                    &resolver.supported_architectures,
                ))
        {
            continue;
        }
        if is_vulnerable(
            pkg.registry_name(),
            &pkg.version,
            &resolver.vulnerable_ranges,
        ) {
            continue;
        }
        if pkg.local_source.is_some() || !reached.insert(key) {
            continue;
        }
        for (name, tail) in &pkg.dependencies {
            if pkg
                .peer_dependencies_meta
                .get(name)
                .is_some_and(|meta| meta.optional)
                && !pkg.declared_dependencies.contains_key(name)
            {
                continue;
            }
            if let Some(child) =
                aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))
            {
                pending.push((child, pkg.optional_dependencies.contains_key(name)));
            }
        }
    }
    reached
}

/// Trust anchors for the releases a primer seed leaves out, while the cached
/// packument is that seed. Its registry stamp tells: a live document changed
/// since the primer was built carries a different one, and an unchanged
/// one holds the same history the anchors were taken from.
///
/// Reads `memo`, which [`load_primer_trust_anchors`] fills for each name
/// [`primer_describes`].
fn primer_trust_anchors<'m>(
    memo: &'m FxHashMap<String, Option<(Option<String>, crate::trust::TrustAnchors)>>,
    resolver: &crate::Resolver,
    name: &str,
    modified: Option<&str>,
) -> Option<&'m crate::trust::TrustAnchors> {
    let modified = modified?;
    if !primer_describes(resolver, name) {
        return None;
    }
    let (seed_modified, anchors) = memo.get(name)?.as_ref()?;
    (seed_modified.as_deref() == Some(modified)).then_some(anchors)
}

/// Whether the primer describes `name` as served by the active registry: it
/// is built from npmjs only.
fn primer_describes(resolver: &crate::Resolver, name: &str) -> bool {
    resolver.force_metadata_primer || resolver.client.uses_default_npm_registry_for(name)
}

/// The seed's registry stamp and trust anchors. Decodes the seed, so call it
/// off the async workers.
fn load_primer_trust_anchors(name: &str) -> Option<(Option<String>, crate::trust::TrustAnchors)> {
    crate::primer::get(name).map(|seed| (seed.modified().map(str::to_owned), seed.trust_anchors()))
}

fn merge_fetch_result(
    cache: &mut FxHashMap<String, aube_registry::ResolutionPackument>,
    trust_histories: &mut FxHashMap<String, TrustHistory>,
    name: String,
    mut packument: aube_registry::ResolutionPackument,
    trust_history: Option<TrustHistory>,
    cached_exact_version: Option<&str>,
) -> bool {
    // Exact cache reads may race a full refresh (or another live exact
    // response). They are only authoritative while the resolver has no data.
    if cached_exact_version.is_some() && cache.contains_key(&name) {
        return false;
    }
    let Some(history) = trust_history else {
        if trust_histories.contains_key(&name)
            && let Some(existing) = cache.get(&name)
        {
            let missing_versions = existing
                .versions
                .iter()
                .filter(|(version, _)| !packument.versions.contains_key(*version))
                .map(|(version, metadata)| (version.clone(), metadata.clone()))
                .collect::<Vec<_>>();
            if !missing_versions.is_empty() {
                for (version, metadata) in missing_versions {
                    packument.versions.insert(version, metadata);
                }
                // Compact history contains publish times for every historical
                // release used by no-downgrade checks, not only the selected
                // version retained in `versions`.
                for (version, time) in &existing.time {
                    packument
                        .time
                        .entry(version.clone())
                        .or_insert_with(|| time.clone());
                }
                cache.insert(name, packument);
                return true;
            }
        }
        cache.insert(name.clone(), packument);
        trust_histories.remove(&name);
        return true;
    };

    // A full result is normally authoritative. It can be stale, though: a
    // later exact endpoint response may contain a newly published version
    // that the cached full packument lacks. Preserve the full data while
    // merging that missing exact version and its fresher compact history.
    if !trust_histories.contains_key(&name)
        && let Some(existing) = cache.get_mut(&name)
    {
        let has_missing_version = packument
            .versions
            .keys()
            .any(|version| !existing.versions.contains_key(version));
        if !has_missing_version {
            return true;
        }
        existing.versions.append(&mut packument.versions);
        existing.time.append(&mut packument.time);
        trust_histories.insert(name, history);
        return true;
    }

    if let Some(existing) = cache.get_mut(&name) {
        existing.versions.append(&mut packument.versions);
        existing.time.append(&mut packument.time);
    } else {
        cache.insert(name.clone(), packument);
    }
    trust_histories.entry(name).or_default().extend(history);
    true
}

fn attach_integrity_to_git_source(local: &mut LocalSource, integrity: Option<&str>) {
    if let LocalSource::Git(git) = local
        && git.integrity.is_none()
    {
        git.integrity = integrity.map(str::to_string);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::GitSource;

    #[test]
    fn primer_trust_anchors_apply_only_to_the_seed_document() {
        let name = "primer-trust-stamp-demo";
        let _seed = crate::primer::inject_test_seed(
            name,
            serde_json::json!({"p": {
                "n": name,
                "m": "2025-03-01T00:00:00.000Z",
                "v": [{"v": "3.0.0", "t": "2025-03-01T00:00:00.000Z"}],
                "tr": {"a": [{"v": "1.0.0", "t": "2025-01-01T00:00:00.000Z"}, null, null]}
            }}),
        );
        let client = std::sync::Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:9/",
        ));
        let forced = Resolver::new(client.clone()).with_force_metadata_primer(true);
        let memo = FxHashMap::from_iter([(name.to_owned(), load_primer_trust_anchors(name))]);
        let seed_stamp = Some("2025-03-01T00:00:00.000Z");
        let anchors = primer_trust_anchors(&memo, &forced, name, seed_stamp)
            .expect("the seed's own document gets its anchors");
        assert_eq!(anchors.all[0].as_ref().unwrap().version, "1.0.0");
        // A live document changed since the primer was built holds its whole
        // history itself.
        let live_stamp = Some("2025-04-01T00:00:00.000Z");
        assert!(primer_trust_anchors(&memo, &forced, name, live_stamp).is_none());
        assert!(primer_trust_anchors(&memo, &forced, name, None).is_none());
        // The primer describes npmjs packages only.
        let other_registry = Resolver::new(client);
        assert!(primer_trust_anchors(&memo, &other_registry, name, seed_stamp).is_none());
    }

    fn test_packument(versions: &[&str]) -> aube_registry::ResolutionPackument {
        aube_registry::Packument {
            name: "shared".to_string(),
            modified: None,
            versions: versions
                .iter()
                .map(|version| {
                    (
                        (*version).to_string(),
                        serde_json::from_value(serde_json::json!({
                            "name": "shared",
                            "version": version,
                        }))
                        .unwrap(),
                    )
                })
                .collect(),
            dist_tags: BTreeMap::new(),
            time: versions
                .iter()
                .map(|version| {
                    (
                        (*version).to_string(),
                        "2024-01-01T00:00:00.000Z".to_string(),
                    )
                })
                .collect(),
        }
        .into()
    }

    fn test_history() -> TrustHistory {
        [(
            "0.9.0".to_string(),
            aube_registry::VersionTrustMetadata {
                npm_user: None,
                dist: None,
            },
        )]
        .into_iter()
        .collect()
    }

    #[test]
    fn cached_exact_snapshot_cannot_replace_a_completed_refresh() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();
        let mut refreshed = test_packument(&["1.0.0", "2.0.0"]);
        refreshed
            .time
            .insert("1.0.0".into(), "refreshed-time".into());
        let expected = serde_json::to_value(refreshed.materialize().unwrap()).unwrap();
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".into(),
            refreshed,
            None,
            None,
        );
        assert!(!merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".into(),
            test_packument(&["1.0.0"]),
            None,
            Some("1.0.0"),
        ));
        assert_eq!(
            serde_json::to_value(cache["shared"].materialize().unwrap()).unwrap(),
            expected
        );
        // Even a version missing from the fresh response must be retried live,
        // not reintroduced together with an obsolete trust/time snapshot.
        assert!(!merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".into(),
            test_packument(&["3.0.0"]),
            None,
            Some("3.0.0"),
        ));
        assert!(!cache["shared"].versions.contains_key("3.0.0"));
    }

    #[test]
    fn full_refresh_replaces_an_earlier_cached_exact_snapshot() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();
        assert!(merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".into(),
            test_packument(&["1.0.0"]),
            None,
            Some("1.0.0"),
        ));
        let refreshed = test_packument(&["2.0.0"]);
        let expected = serde_json::to_value(refreshed.materialize().unwrap()).unwrap();
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".into(),
            refreshed,
            None,
            None,
        );
        assert_eq!(
            serde_json::to_value(cache["shared"].materialize().unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn full_fetch_remains_authoritative_when_it_finishes_first() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0", "2.0.0"]),
            None,
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0"]),
            Some(test_history()),
            None,
        );

        assert_eq!(cache["shared"].versions.len(), 2);
        assert!(!histories.contains_key("shared"));
    }

    #[test]
    fn full_fetch_replaces_compact_result_when_it_finishes_last() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0"]),
            Some(test_history()),
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0", "2.0.0"]),
            None,
            None,
        );

        assert_eq!(cache["shared"].versions.len(), 2);
        assert!(!histories.contains_key("shared"));
    }

    #[test]
    fn stale_full_fetch_preserves_compact_version_when_it_finishes_last() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        let mut compact = test_packument(&["2.0.0"]);
        compact
            .time
            .insert("0.9.0".to_string(), "2023-01-01T00:00:00.000Z".to_string());
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            compact,
            Some(test_history()),
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0"]),
            None,
            None,
        );

        assert_eq!(
            cache["shared"]
                .versions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0"]
        );
        assert!(histories.contains_key("shared"));
        assert_eq!(cache["shared"].time["0.9.0"], "2023-01-01T00:00:00.000Z");
    }

    #[test]
    fn compact_fetch_adds_exact_version_missing_from_stale_full_result() {
        let mut cache = FxHashMap::default();
        let mut histories = FxHashMap::default();

        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["1.0.0"]),
            None,
            None,
        );
        merge_fetch_result(
            &mut cache,
            &mut histories,
            "shared".to_string(),
            test_packument(&["2.0.0"]),
            Some(test_history()),
            None,
        );

        assert_eq!(
            cache["shared"]
                .versions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0"]
        );
        assert!(histories.contains_key("shared"));
    }

    #[test]
    fn attach_integrity_to_git_source_fills_missing_git_integrity() {
        let mut source = LocalSource::Git(GitSource {
            url: "https://github.com/acme/dep.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            integrity: None,
            subpath: None,
        });

        attach_integrity_to_git_source(&mut source, Some("sha512-old"));

        let LocalSource::Git(git) = source else {
            unreachable!();
        };
        assert_eq!(git.integrity.as_deref(), Some("sha512-old"));
    }
}
