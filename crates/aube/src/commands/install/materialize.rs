use aube_lockfile::dep_path_filename::dep_path_to_filename;
use miette::{Context, IntoDiagnostic, miette};

// Inputs for the GVS-prewarm materializer task. Built once before
// fetch starts, moved into spawned task.
pub(super) struct GvsPrewarmInputs {
    pub graph: std::sync::Arc<aube_lockfile::LockfileGraph>,
    pub store: std::sync::Arc<aube_store::Store>,
    pub cwd: std::path::PathBuf,
    pub workspace_dirs: std::collections::BTreeMap<String, std::path::PathBuf>,
    pub virtual_store_dir_max_length: usize,
    pub link_strategy: aube_linker::LinkStrategy,
    pub link_concurrency: Option<usize>,
    pub patches: aube_linker::Patches,
    pub use_global_virtual_store_override: Option<bool>,
    pub virtual_store_plan: VirtualStorePlan,
    pub invalidate_changed_subtrees: bool,
}

/// Where this install materializes package trees, decided before the
/// fetch phase starts.
///
/// The fetch phase's already-linked shortcut skips a package's store
/// index whenever its `node_modules/.aube/<dep_path>` entry is one the
/// linker will accept as-is, and deciding that needs the layout. Under
/// the global virtual store the local entry name is keyed by dep_path
/// alone (`aube_dir_entry_name`) while the shared subdir folds in graph
/// hashes (`virtual_store_subdir`), so a build-state change moves the
/// expected target while the entry keeps *resolving* to the old one.
/// The linker classifies such an entry `Stale`, needs a `PackageIndex`
/// the fetch phase never handed it, and its only fallback is the
/// *unverified* `store.load_index` — which returns a stale index whose
/// CAS shards are gone and fails the link. The linker cannot
/// re-download; only fetch can. So the comparison happens there,
/// against these hashes, and a package that fails it falls through to
/// the verified index load that re-fetches when the store has drifted.
#[derive(Clone)]
pub(super) enum VirtualStorePlan {
    /// `.aube/<dep_path>` entries are symlinks into the shared store at
    /// `virtual_store`, under subdir names derived from `hashes`.
    Global {
        virtual_store: std::path::PathBuf,
        hashes: std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>,
        project_local: std::sync::Arc<std::collections::BTreeSet<String>>,
        /// Whether fetch may treat an already materialized shared entry
        /// as current. Off under `--force`, which rebuilds every entry
        /// this install did not place itself, and under the hoisted
        /// linker, which doesn't link from shared entries.
        trust_shared_entries: bool,
        require_shared_manifest: bool,
    },
    /// `.aube/<dep_path>` entries are per-project directories keyed by
    /// dep_path alone. Only unchanged subtrees survive the link phase's
    /// invalidation pass and can safely skip loading their store index.
    PerProject {
        // None means no previous subtree snapshot was available or used.
        // Some(empty) means a snapshot exists but no entries match it.
        reusable: Option<std::sync::Arc<std::collections::BTreeSet<String>>>,
        /// Finds the package trees the link phase will clone (macOS).
        /// `None` when this install links every package from the store.
        package_trees: Option<PackageTreeLookup>,
    },
}

/// Finds package trees the way the link phase will.
#[derive(Clone)]
pub(super) struct PackageTreeLookup {
    linker: std::sync::Arc<aube_linker::Linker>,
    /// Same meaning as `VirtualStorePlan::Global::require_shared_manifest`.
    require_manifest: bool,
}

impl PackageTreeLookup {
    fn find(&self, pkg: &aube_lockfile::LockedPackage) -> Option<std::path::PathBuf> {
        self.linker
            .existing_package_tree(pkg)
            .filter(|tree| !self.require_manifest || tree.join("package.json").is_file())
    }
}

impl VirtualStorePlan {
    /// Whether `entry` is a `node_modules/.aube/<dep_path>` the linker
    /// will reuse without a `PackageIndex`. Mirrors `aube-linker`'s own
    /// freshness tests: `classify_entry_state` under the global virtual
    /// store (the stored target must be the subdir this graph expects
    /// *and* still exist) and the plain existence check the per-project
    /// materializer uses, provided subtree invalidation will preserve it.
    /// A package tree the linker can clone counts there as well.
    /// Under the global virtual store a shared entry that is already
    /// materialized also counts, even with no local link yet, because
    /// the linker reuses it without an index (`virtual_store_hit`).
    pub(super) fn entry_is_current(
        &self,
        entry: &std::path::Path,
        dep_path: &str,
        pkg: &aube_lockfile::LockedPackage,
        virtual_store_dir_max_length: usize,
        allow_shared_only: bool,
    ) -> bool {
        match self {
            Self::Global {
                virtual_store,
                hashes,
                trust_shared_entries,
                require_shared_manifest,
                ..
            } => {
                let expected = virtual_store.join(dep_path_to_filename(
                    &hashes.hashed_dep_path(dep_path),
                    virtual_store_dir_max_length,
                ));
                // Link step 1 reuses a shared entry that is already
                // materialized without a `PackageIndex`, whatever state
                // the local `.aube/<dep_path>` link is in (`virtual_store_hit`),
                // and an entry only appears there through an atomic
                // rename, so it is complete. That covers the warm repeat
                // install, where `node_modules` was deleted but the
                // global virtual store still holds every package.
                let shared_package_exists = || {
                    let package = expected.join("node_modules").join(&pkg.name);
                    if *require_shared_manifest {
                        // Preserve index metadata for packages without a
                        // manifest so strict checks can distinguish them
                        // from a shared entry that disappears later.
                        package.join("package.json").is_file()
                    } else {
                        package.exists()
                    }
                };
                if *trust_shared_entries && allow_shared_only {
                    return shared_package_exists();
                }
                // `read_link` then `exists`: the link has to name the
                // target this graph expects, and that target has to be
                // there. `exists` follows the link, so a dangling entry
                // is a miss.
                matches!(std::fs::read_link(entry), Ok(target) if target == expected)
                    && if *require_shared_manifest {
                        shared_package_exists()
                    } else {
                        entry.exists()
                    }
            }
            Self::PerProject {
                reusable,
                package_trees,
            } => {
                (reusable.as_ref().is_some_and(|set| set.contains(dep_path)) && entry.exists())
                    || (allow_shared_only
                        && package_trees
                            .as_ref()
                            .is_some_and(|trees| trees.find(pkg).is_some()))
            }
        }
    }

    pub(super) fn project_local_dep_paths(
        &self,
    ) -> Option<&std::sync::Arc<std::collections::BTreeSet<String>>> {
        match self {
            Self::Global { project_local, .. } => Some(project_local),
            Self::PerProject { .. } => None,
        }
    }

    /// Where the global virtual store keeps `dep_path`'s package
    /// directory under this graph's hashes. `None` in per-project mode
    /// and for packages kept project-local. Lets a reader that runs
    /// before linking (the engines check) find a package the fetch phase
    /// skipped because its shared entry already exists, while the local
    /// `.aube/<dep_path>` link is still missing. In per-project mode that
    /// place is the package tree the linker will clone, but only while the
    /// package has no manifest under `aube_dir`: an installed package may be
    /// patched, and the tree never is.
    pub(super) fn shared_package_dir(
        &self,
        aube_dir: &std::path::Path,
        dep_path: &str,
        pkg: &aube_lockfile::LockedPackage,
        virtual_store_dir_max_length: usize,
    ) -> Option<std::path::PathBuf> {
        match self {
            Self::Global {
                virtual_store,
                hashes,
                project_local,
                ..
            } if !project_local.contains(dep_path) => Some(
                virtual_store
                    .join(dep_path_to_filename(
                        &hashes.hashed_dep_path(dep_path),
                        virtual_store_dir_max_length,
                    ))
                    .join("node_modules")
                    .join(&pkg.name),
            ),
            Self::PerProject {
                package_trees: Some(trees),
                ..
            } => {
                let installed = aube_dir
                    .join(dep_path_to_filename(dep_path, virtual_store_dir_max_length))
                    .join("node_modules")
                    .join(&pkg.name)
                    .join("package.json");
                if installed.exists() {
                    None
                } else {
                    trees.find(pkg)
                }
            }
            _ => None,
        }
    }

    /// The graph hashes, when this install uses the global virtual
    /// store. `None` in per-project mode, where nothing reads them.
    fn hashes(&self) -> Option<&std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>> {
        match self {
            Self::Global { hashes, .. } => Some(hashes),
            Self::PerProject { .. } => None,
        }
    }
}

/// Everything [`plan_virtual_store`] needs to name each package's
/// virtual-store subdir. Mirrors the inputs the link phase folds into
/// `compute_graph_hashes_full`, minus the per-package content
/// fingerprints — those depend on trees the fetch phase hasn't imported
/// yet, so a source-backed dep and its ancestors simply miss the
/// already-linked shortcut and take the verified path instead.
pub(super) struct VirtualStorePlanInputs<'a> {
    pub cwd: &'a std::path::Path,
    pub aube_dir: &'a std::path::Path,
    pub reuse_existing_entries: bool,
    pub graph: &'a std::sync::Arc<aube_lockfile::LockfileGraph>,
    pub store: &'a aube_store::Store,
    pub link_strategy: aube_linker::LinkStrategy,
    pub virtual_store_dir_max_length: usize,
    pub use_global_virtual_store_override: Option<bool>,
    pub patch_hashes: std::collections::BTreeMap<String, String>,
    pub node_version: Option<String>,
    pub build_policy: std::sync::Arc<aube_scripts::BuildPolicy>,
    /// Let fetch skip a package whose shared entry is already
    /// materialized (see [`VirtualStorePlan::entry_is_current`]). Only
    /// the isolated linker links from shared entries; the hoisted linker
    /// copies from the store's own index and files, which fetch still
    /// has to verify. `--force` turns it off too.
    pub trust_shared_entries: bool,
    pub require_shared_manifest: bool,
}

/// Decide the virtual-store layout and, under the global virtual
/// store, compute the graph hashes that name every package's subdir.
///
/// This runs before the fetch phase rather than inside the prewarm
/// task that overlaps it, because the already-linked shortcut needs the
/// hashes to classify an entry correctly (see [`VirtualStorePlan`]).
/// Global-store hashes are reused by prewarm and link. Per-project
/// entries also need to match the prior install's subtree fingerprint:
/// the link phase deletes changed subtrees, so mere existence cannot
/// guarantee that it will reuse an entry without a package index.
pub(super) async fn plan_virtual_store(
    inputs: VirtualStorePlanInputs<'_>,
) -> miette::Result<VirtualStorePlan> {
    let VirtualStorePlanInputs {
        cwd,
        aube_dir,
        reuse_existing_entries,
        graph,
        store,
        link_strategy,
        virtual_store_dir_max_length,
        use_global_virtual_store_override,
        patch_hashes,
        node_version,
        build_policy,
        trust_shared_entries,
        require_shared_manifest,
    } = inputs;

    // Probe linker built exactly the way the prewarm and link phases
    // build theirs, so all three agree on whether the global virtual
    // store is in play.
    let mut probe = aube_linker::Linker::new(store, link_strategy)
        .with_virtual_store_dir_max_length(virtual_store_dir_max_length);
    if let Some(enabled) = use_global_virtual_store_override {
        probe = probe.with_use_global_virtual_store(enabled);
    }
    if !probe.uses_global_virtual_store() {
        if !reuse_existing_entries {
            return Ok(VirtualStorePlan::PerProject {
                reusable: Default::default(),
                package_trees: None,
            });
        }
        let cwd = cwd.to_path_buf();
        let graph = graph.clone();
        let reusable = tokio::task::spawn_blocking(move || {
            let prior = crate::state::read_state_subtree_hashes(&cwd)?;
            let (_, current) =
                super::delta::compute_leaf_and_subtree_hashes(&graph, &patch_hashes, &cwd);
            Some(std::sync::Arc::new(
                current
                    .into_iter()
                    .filter_map(|(dep_path, hash)| {
                        (prior.get(&dep_path) == Some(&hash)).then_some(dep_path)
                    })
                    .collect(),
            ))
        })
        .await
        .into_diagnostic()
        .wrap_err("per-project virtual store planning failed")?;
        return Ok(VirtualStorePlan::PerProject {
            reusable,
            package_trees: trust_shared_entries.then(|| PackageTreeLookup {
                linker: std::sync::Arc::new(probe.with_package_tree_destination(aube_dir)),
                require_manifest: require_shared_manifest,
            }),
        });
    }
    let virtual_store = store.virtual_store_dir();

    let engine = node_version
        .as_deref()
        .map(aube_lockfile::graph_hash::engine_name_default);
    let graph = graph.clone();
    aube_util::diag::instant(
        aube_util::diag::Category::Materialize,
        "hash_compute_spawn",
        None,
    );
    // CPU-bound BLAKE3 walk over every package; keep it off the tokio
    // worker so the caller's remaining setup keeps making progress.
    let (hashes, project_local) = tokio::task::spawn_blocking(move || {
        let _diag = aube_util::diag::Span::new(
            aube_util::diag::Category::Materialize,
            "graph_hash_compute",
        );
        let allow = |pkg: &aube_lockfile::LockedPackage| {
            super::package_build_is_allowed(&build_policy, pkg)
        };
        let patch_hash_fn = |name: &str, version: &str| -> Option<String> {
            let key = format!("{name}@{version}");
            patch_hashes.get(&key).cloned()
        };
        let hashes = aube_lockfile::graph_hash::compute_graph_hashes_with_patches(
            &graph,
            &allow,
            engine.as_ref(),
            &patch_hash_fn,
        );
        (hashes, super::gvs::project_local_closure(&graph))
    })
    .await
    .into_diagnostic()
    .wrap_err("graph_hash compute task failed")?;

    Ok(VirtualStorePlan::Global {
        virtual_store,
        hashes: std::sync::Arc::new(hashes),
        project_local: std::sync::Arc::new(project_local),
        trust_shared_entries,
        require_shared_manifest,
    })
}

/// Initial capacity for the (canonical_key, PackageIndex) channel
/// that feeds the GVS-prewarm materializer. Bounded so RSS on a
/// huge graph stays sane while a slow filesystem (Defender,
/// network share) backs up the materializer; backpressure only
/// kicks in under real producer/consumer skew.
///
/// Tokio mpsc capacity is fixed at construction, so a bigger
/// learned-from-prior-run value couldn't be applied to the
/// current channel anyway. A static cap keeps the construction
/// path obvious without dragging cross-run telemetry through the
/// hot send/recv loops for marginal gain.
pub(super) const MATERIALIZE_CHANNEL_CAPACITY: usize = 2048;

pub(super) type MaterializeChannel = (
    tokio::sync::mpsc::Sender<(String, aube_store::PackageIndex)>,
    tokio::sync::mpsc::Receiver<(String, aube_store::PackageIndex)>,
);

/// What the fetch-time materializer hands the link phase.
pub(super) struct PrewarmOutcome {
    pub stats: aube_linker::LinkStats,
    /// Graph hashes the global virtual-store prewarm named entries with;
    /// `None` for the per-project materializer.
    pub graph_hashes: Option<std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>>,
    /// Dep paths whose global virtual-store entry the prewarm placed itself
    /// under `graph_hashes`, rather than finding one already there.
    pub placed: Vec<String>,
}

pub(super) type MaterializeJoinHandle = tokio::task::JoinHandle<miette::Result<PrewarmOutcome>>;

pub(super) fn materialize_channel() -> MaterializeChannel {
    let (tx, rx) = tokio::sync::mpsc::channel(MATERIALIZE_CHANNEL_CAPACITY);
    aube_util::diag::register_channel("materialize", &tx, MATERIALIZE_CHANNEL_CAPACITY);
    (tx, rx)
}

/// Spawn the GVS-prewarm consumer with the given inputs and rx.
/// Centralizes the JoinHandle type + tokio::spawn boilerplate.
pub(super) fn spawn_gvs_prewarm(
    inputs: GvsPrewarmInputs,
    rx: tokio::sync::mpsc::Receiver<(String, aube_store::PackageIndex)>,
) -> MaterializeJoinHandle {
    tokio::spawn(run_gvs_prewarm_materializer(inputs, rx))
}

/// When the fetch task fails the surfaced error is often just
/// "materializer task exited before fetch finished" — a symptom of the
/// materializer dying first (its `rx` was dropped, fetch's `tx.send`
/// returned Err). Await the materializer (don't abort) so its real
/// error joins the chain. The returned report shows both errors:
///
/// * top message = how the pipeline aborted (the fetch error)
/// * source chain = why the materializer task failed (root cause)
///
/// If the materializer succeeded the fetch error was the real one and
/// is returned unchanged.
pub(super) async fn combine_install_pipeline_errors(
    materialize_handle: MaterializeJoinHandle,
    fetch_err: miette::Report,
) -> miette::Report {
    let mat_err = match materialize_handle.await {
        Ok(Ok(_)) => return fetch_err,
        Ok(Err(err)) => err,
        Err(join_err) => Err::<(), _>(join_err)
            .into_diagnostic()
            .unwrap_err()
            .wrap_err("materializer task panicked"),
    };
    mat_err.wrap_err(format!("install aborted: {fetch_err}"))
}

// Consumes (canonical_key, index) from rx as tarballs land in the CAS,
// reflinks each into the global virtual store. Returns aggregate
// LinkStats plus computed graph hashes so the caller's link phase
// reuses them. Hides 30-200ms of GVS reflinks behind the in-flight
// download tail. Non-GVS installs drain rx as a no-op consumer.
pub(super) async fn run_gvs_prewarm_materializer(
    inputs: GvsPrewarmInputs,
    materialize_rx: tokio::sync::mpsc::Receiver<(String, aube_store::PackageIndex)>,
) -> miette::Result<PrewarmOutcome> {
    let GvsPrewarmInputs {
        graph,
        store,
        cwd,
        workspace_dirs,
        virtual_store_dir_max_length,
        link_strategy,
        link_concurrency,
        patches,
        use_global_virtual_store_override,
        virtual_store_plan,
        invalidate_changed_subtrees,
    } = inputs;

    // Same builder state `plan_virtual_store` probed with, so
    // `virtual_store_plan` and this linker agree on the layout.
    let mut probe = aube_linker::Linker::new(store.as_ref(), link_strategy)
        .with_virtual_store_dir_max_length(virtual_store_dir_max_length);
    if let Some(enabled) = use_global_virtual_store_override {
        probe = probe.with_use_global_virtual_store(enabled);
    }
    let Some(graph_hashes_arc) = virtual_store_plan.hashes().cloned() else {
        let reusable = match &virtual_store_plan {
            VirtualStorePlan::PerProject { reusable, .. } if invalidate_changed_subtrees => {
                reusable.as_deref()
            }
            _ => None,
        };
        return run_aube_dir_materializer(
            probe,
            graph,
            cwd,
            &workspace_dirs,
            link_concurrency,
            materialize_rx,
            reusable,
        )
        .await;
    };

    let linker_hashes = graph_hashes_arc.clone();
    let linker_task = tokio::task::spawn_blocking(move || {
        let mut linker = probe.with_graph_hashes((*linker_hashes).clone());
        if !patches.is_empty() {
            linker = linker.with_patches(patches);
        }
        std::sync::Arc::new(linker)
    });

    let nested_link_targets =
        aube_linker::build_workspace_nested_link_targets(&cwd, &graph, &workspace_dirs)
            .map(std::sync::Arc::new);

    // Channel emits `pkg.dep_path` (canonical on resolver first-pass,
    // contextualized on post-pass). When the received key is canonical
    // and fans out to one-or-more peer-contextualized variants in the
    // graph, this map points canonical -> {contextualized}. Identity
    // entries (canonical == dep_path) skip the map and fall back to a
    // direct graph lookup at receive time.
    let mut canonical_to_contextualized: aube_util::collections::FxMap<
        String,
        aube_util::collections::FxSet<String>,
    > = aube_util::collections::FxMap::default();
    for (dep_path, pkg) in &graph.packages {
        if pkg.local_source.is_some() {
            continue;
        }
        let canonical = pkg.canonical_dep_path();
        if canonical != *dep_path {
            canonical_to_contextualized
                .entry(canonical)
                .or_default()
                .insert(dep_path.clone());
        }
    }

    // Packages whose graph hash folds in a content fingerprint — every
    // globally-shareable source dep (git / remote tarball) plus all of
    // its transitive ancestors. Prewarm runs before fetch and so hashes
    // them content-less, while the link phase hashes them content-ful;
    // materializing them here would strand a duplicate content-less
    // cohort in the global store whose source leaves (skipped at receive
    // time because their trees aren't fetched yet) dangle — a
    // duplicate-singleton "Cannot find module" class of bug. Defer the
    // whole set to the link phase, which materializes every node at its
    // final content-ful path.
    let content_affected = aube_lockfile::graph_hash::content_affected_dep_paths(&graph);
    let project_local = virtual_store_plan
        .project_local_dep_paths()
        .cloned()
        .unwrap_or_default();

    let linker = linker_task
        .await
        .into_diagnostic()
        .wrap_err("prewarm linker setup failed")?;
    aube_util::diag::instant(
        aube_util::diag::Category::Materialize,
        "drain_rx_begin",
        None,
    );

    /*
     * Adaptive linker parallelism. The signal is the same as the
     * network limiter for ceiling/throttle behavior, but with
     * CUSUM-driven shrink disabled. Per-package
     * `ensure_in_virtual_store` wall on storage-bound workloads
     * has high intrinsic variance (Defender scans, NTFS
     * cold-cache, COW reflink fall-through to copy) that has no
     * upstream queue to relieve — treating rising RTT as
     * backpressure was observed to collapse the limit from seed
     * 16 down to 12 on Windows, queueing 1195 packages behind a
     * 12-permit cap (mean 2456ms permit_wait).
     *
     * `record_throttle` shrink remains active for real IO errors.
     * `link_concurrency` setting is a *seed* (when set); default
     * seed clamps `default_linker_parallelism()` into [16, 48].
     * Floor 8 prevents pathological collapse under throttle
     * cascades; ceiling 64 caps concurrent open file descriptors.
     */
    let permit_seed = link_concurrency.unwrap_or_else(aube_linker::default_linker_parallelism);
    let linker_persistent = aube_util::adaptive::global_persistent_state();
    let sem = match linker_persistent.as_ref() {
        Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
            state,
            "linker_prewarm:default",
            permit_seed.clamp(16, 48),
            8,
            64,
        ),
        None => aube_util::adaptive::AdaptiveLimit::new(permit_seed.clamp(16, 48), 8, 64),
    };
    sem.disable_cusum_shrink();
    let linker_sem_for_persist = std::sync::Arc::clone(&sem);
    let linker_persistent_for_save = linker_persistent.clone();
    let mut in_flight: Vec<
        tokio::task::JoinHandle<miette::Result<(String, aube_linker::LinkStats)>>,
    > = Vec::new();
    let mut rx = materialize_rx;
    while let Some((key, index)) = rx.recv().await {
        // canonical_to_contextualized only stores entries where
        // canonical != dep_path. Identity packages (the common case)
        // fall through to a direct graph lookup. Without this fallback
        // the lockfile path — which emits dep_path == canonical for
        // every non-peer-suffixed package — would silently skip
        // materialize for every identity entry.
        let dep_paths: Vec<String> = if let Some(set) = canonical_to_contextualized.get(&key) {
            set.iter().cloned().collect()
        } else if graph.packages.contains_key(&key) {
            vec![key.clone()]
        } else {
            continue;
        };
        let index = std::sync::Arc::new(index);
        for dep_path in dep_paths {
            let Some(pkg) = graph.packages.get(&dep_path).cloned() else {
                continue;
            };
            if pkg.local_source.is_some() {
                continue;
            }
            if content_affected.contains(&dep_path) || project_local.contains(&dep_path) {
                continue;
            }
            let linker = linker.clone();
            let sem = sem.clone();
            let index = index.clone();
            let nested_link_targets = nested_link_targets.clone();
            in_flight.push(tokio::spawn(async move {
                let _diag_pkg =
                    aube_util::diag::Span::new(aube_util::diag::Category::Materialize, "package")
                        .with_meta_fn(|| {
                            format!(r#"{{"dep_path":{}}}"#, aube_util::diag::jstr(&dep_path))
                        });
                let _diag_pkg_inflight = aube_util::diag::inflight(aube_util::diag::Slot::Imp);
                let permit_wait = std::time::Instant::now();
                let permit = sem.acquire().await;
                let permit_wait_ms = permit_wait.elapsed();
                if permit_wait_ms.as_millis() > 1 {
                    aube_util::diag::event_lazy(
                        aube_util::diag::Category::Materialize,
                        "permit_wait",
                        permit_wait_ms,
                        || format!(r#"{{"dep_path":{}}}"#, aube_util::diag::jstr(&dep_path)),
                    );
                }
                let dep_path_for_err = dep_path.clone();
                let outcome = tokio::task::spawn_blocking(move || -> miette::Result<_> {
                    let _diag_blk = aube_util::diag::Span::new(
                        aube_util::diag::Category::Materialize,
                        "package_blocking",
                    );
                    let mut stats = aube_linker::LinkStats::default();
                    linker
                        .ensure_in_virtual_store(
                            &dep_path,
                            &pkg,
                            &index,
                            &mut stats,
                            nested_link_targets.as_deref(),
                        )
                        .map_err(|e| miette!("prewarm GVS for {dep_path_for_err}: {e}"))?;
                    Ok((dep_path, stats))
                })
                .await
                .into_diagnostic()?;
                match &outcome {
                    Ok(_) => permit.record_success(),
                    Err(_) => permit.record_cancelled(),
                }
                outcome
            }));
        }
    }
    let mut total = aube_linker::LinkStats::default();
    let mut placed = Vec::new();
    // Await every worker even after one fails: returning on the first
    // error would detach the rest, and they could keep writing to the
    // store after the install has returned and released its locks.
    let mut first_error = None;
    for handle in in_flight {
        let (dep_path, s) = match handle.await.into_diagnostic().and_then(|r| r) {
            Ok(done) => done,
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        // `packages_linked` stays 1 only when this call materialized the
        // entry and won the rename; a lost race or an existing entry
        // leaves it at 0.
        if s.packages_linked > 0 {
            placed.push(dep_path);
        }
        total.packages_linked += s.packages_linked;
        total.packages_cached += s.packages_cached;
        total.files_linked += s.files_linked;
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    if let Some(state) = linker_persistent_for_save.as_ref() {
        linker_sem_for_persist.persist(state, "linker_prewarm:default");
    }
    Ok(PrewarmOutcome {
        stats: total,
        graph_hashes: Some(graph_hashes_arc),
        placed,
    })
}

/// Per-project materializer: pipelines the link work into the fetch
/// phase under non-GVS mode. Each (canonical_key, PackageIndex) the
/// fetch coordinator emits triggers a `materialize_into` against the
/// per-project `.aube/<dep_path>/`, so by the time fetch finishes
/// the dedicated link phase only has to create the top-level
/// `node_modules/<name>` symlinks.
async fn run_aube_dir_materializer(
    linker: aube_linker::Linker,
    graph: std::sync::Arc<aube_lockfile::LockfileGraph>,
    cwd: std::path::PathBuf,
    workspace_dirs: &std::collections::BTreeMap<String, std::path::PathBuf>,
    link_concurrency: Option<usize>,
    materialize_rx: tokio::sync::mpsc::Receiver<(String, aube_store::PackageIndex)>,
    reusable: Option<&std::collections::BTreeSet<String>>,
) -> miette::Result<PrewarmOutcome> {
    let aube_dir = std::sync::Arc::new(linker.aube_dir_for(&cwd));
    aube_linker::mkdirp(&aube_dir).map_err(|e| miette!("create {}: {e}", aube_dir.display()))?;
    let nested_link_targets =
        aube_linker::build_workspace_nested_link_targets(&cwd, &graph, workspace_dirs)
            .map(std::sync::Arc::new);

    // Channel emits `pkg.dep_path` (canonical on the resolver's
    // first-pass packages, contextualized on post-pass). When the
    // received key is a canonical that fans out to one-or-more
    // peer-contextualized variants in the graph, this map points
    // canonical -> {contextualized dep_paths}. Identity entries
    // (canonical == dep_path) are skipped because the receive loop
    // falls back to a direct graph lookup for those.
    let mut canonical_to_contextualized: aube_util::collections::FxMap<
        String,
        aube_util::collections::FxSet<String>,
    > = aube_util::collections::FxMap::default();
    for (dep_path, pkg) in &graph.packages {
        if pkg.local_source.is_some() {
            continue;
        }
        let canonical = pkg.canonical_dep_path();
        if canonical != *dep_path {
            canonical_to_contextualized
                .entry(canonical)
                .or_default()
                .insert(dep_path.clone());
        }
    }

    let linker = std::sync::Arc::new(linker);
    /*
     * Adaptive per-project materialize parallelism. Same gradient
     * controller as the prewarm path, with CUSUM-driven shrink
     * disabled for the same reason: per-package `ensure_in_aube_dir`
     * wall is filesystem-bound (Defender, NTFS cold-cache, COW
     * fall-through) and rising RTT here is intrinsic noise rather
     * than upstream backpressure. `record_throttle` shrink remains
     * active for real IO errors. Floor 8 prevents pathological
     * collapse under throttle cascades; persisted under
     * `linker_per_project:default` so the next process resumes
     * the converged operating point.
     */
    let permit_seed = link_concurrency.unwrap_or_else(aube_linker::default_linker_parallelism);
    let perproj_persistent = aube_util::adaptive::global_persistent_state();
    let sem = match perproj_persistent.as_ref() {
        Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
            state,
            "linker_per_project:default",
            permit_seed.clamp(16, 48),
            8,
            64,
        ),
        None => aube_util::adaptive::AdaptiveLimit::new(permit_seed.clamp(16, 48), 8, 64),
    };
    sem.disable_cusum_shrink();
    let perproj_sem_for_persist = std::sync::Arc::clone(&sem);
    let perproj_persistent_for_save = perproj_persistent.clone();
    // On a failure, stop queueing work but await what is already
    // running: dropping the JoinSet would abort only the async side,
    // and started `spawn_blocking` writes could outlive the install.
    let mut in_flight: tokio::task::JoinSet<miette::Result<aube_linker::LinkStats>> =
        tokio::task::JoinSet::new();
    let mut total = aube_linker::LinkStats::default();
    let mut first_error: Option<miette::Report> = None;
    let mut rx = materialize_rx;
    while let Some((key, index)) = rx.recv().await {
        // Surface task failures while still receiving so a sustained
        // I/O error stops before we queue hundreds more.
        while let Some(joined) = in_flight.try_join_next() {
            match joined.into_diagnostic().and_then(|r| r) {
                Ok(s) => {
                    total.packages_linked += s.packages_linked;
                    total.packages_cached += s.packages_cached;
                    total.files_linked += s.files_linked;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if first_error.is_some() {
            break;
        }

        let dep_paths: Vec<String> = if let Some(set) = canonical_to_contextualized.get(&key) {
            set.iter().cloned().collect()
        } else if graph.packages.contains_key(&key) {
            vec![key.clone()]
        } else {
            continue;
        };
        let index = std::sync::Arc::new(index);
        for dep_path in dep_paths {
            // On an unfiltered warm install the link phase removes new and
            // changed subtrees before linking. Don't materialize trees that
            // would immediately be thrown away. The final linker still has
            // their verified package indices and applies its usual checks.
            if reusable.is_some_and(|set| !set.contains(&dep_path)) {
                continue;
            }
            let Some(pkg) = graph.packages.get(&dep_path).cloned() else {
                continue;
            };
            if pkg.local_source.is_some() {
                continue;
            }
            let linker = linker.clone();
            let sem = sem.clone();
            let index = index.clone();
            let aube_dir = aube_dir.clone();
            let nested_link_targets = nested_link_targets.clone();
            in_flight.spawn(async move {
                let permit = sem.acquire().await;
                let dep_path_for_err = dep_path.clone();
                let outcome = tokio::task::spawn_blocking(move || -> miette::Result<_> {
                    let mut stats = aube_linker::LinkStats::default();
                    linker
                        .ensure_in_aube_dir(
                            &aube_dir,
                            &dep_path,
                            &pkg,
                            &index,
                            &mut stats,
                            nested_link_targets.as_deref(),
                        )
                        .map_err(|e| miette!("materialize {dep_path_for_err}: {e}"))?;
                    Ok(stats)
                })
                .await
                .into_diagnostic()?;
                match &outcome {
                    Ok(_) => permit.record_success(),
                    Err(_) => permit.record_cancelled(),
                }
                outcome
            });
        }
    }
    while let Some(joined) = in_flight.join_next().await {
        match joined.into_diagnostic().and_then(|r| r) {
            Ok(s) => {
                total.packages_linked += s.packages_linked;
                total.packages_cached += s.packages_cached;
                total.files_linked += s.files_linked;
            }
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    if let Some(state) = perproj_persistent_for_save.as_ref() {
        perproj_sem_for_persist.persist(state, "linker_per_project:default");
    }
    Ok(PrewarmOutcome {
        stats: total,
        graph_hashes: None,
        placed: Vec::new(),
    })
}

#[cfg(test)]
mod combine_pipeline_errors_tests {
    use super::{PrewarmOutcome, combine_install_pipeline_errors};
    use miette::miette;

    fn fmt_chain(report: &miette::Report) -> String {
        let mut out = report.to_string();
        let mut src = report.source();
        while let Some(e) = src {
            out.push_str(" :: ");
            out.push_str(&e.to_string());
            src = e.source();
        }
        out
    }

    #[tokio::test]
    async fn returns_fetch_err_when_materializer_succeeded() {
        let handle = tokio::spawn(async {
            Ok(PrewarmOutcome {
                stats: aube_linker::LinkStats::default(),
                graph_hashes: None,
                placed: Vec::new(),
            })
        });
        let fetch_err = miette!("network down: timed out fetching foo@1.0");
        let combined = combine_install_pipeline_errors(handle, fetch_err).await;
        assert!(
            combined.to_string().contains("network down"),
            "got: {}",
            combined
        );
    }

    #[tokio::test]
    async fn nests_both_errors_when_materializer_failed() {
        let handle = tokio::spawn(async {
            Err::<PrewarmOutcome, _>(miette!("materialize foo@1.0: permission denied"))
        });
        // The fetch task surfaces the channel-closed symptom.
        let fetch_err = miette!("materializer task exited before fetch finished");
        let combined = combine_install_pipeline_errors(handle, fetch_err).await;
        let chain = fmt_chain(&combined);
        // Both errors visible: fetch's symptom on top, materializer's
        // root cause in the chain below.
        assert!(
            chain.contains("materializer task exited before fetch finished"),
            "fetch err missing from chain: {chain}"
        );
        assert!(
            chain.contains("permission denied"),
            "materializer err missing from chain: {chain}"
        );
    }
}
