use super::make_client;
use crate::progress::InstallProgress;
use jdx_err::{Context, err};
use std::collections::BTreeMap;
use std::io::Write;

mod advisory;
mod args;
mod bin_linking;
pub(crate) mod control;
mod critical_path;
mod delta;
mod dep_selection;
mod fetch;
mod finalize;
mod frozen;
mod git_prepare;
mod gvs;
mod hidden_lockfile;
mod index_remap;
mod layout;
mod lifecycle;
mod link;
mod lockfile_dir;
mod lockfile_write_overlap;
mod materialize;
pub(crate) mod node_gyp_bootstrap;
mod resolve;
mod settings;
mod side_effects_cache;
mod startup;
mod summary;
mod sweep;
mod unreviewed_builds;
mod workspace;

pub(crate) use resolve::{
    check_patch_drift, lockfile_needs_peer_pass, lockfile_peer_context_options,
};

use advisory::resolve_osv_routing_settings;
pub use args::{EmbedderInstallOverrides, InstallArgs, InstallOptions};
pub(crate) use bin_linking::{
    LinkAllBinsInput, PreservedBinLinks, dep_modules_dir_for, link_all_bins, materialized_pkg_dir,
    remove_managed_bin_links, remove_unclaimed_preserved_bin_links,
};
pub use control::{
    INSTALL_OUTPUT_CODE_LIFECYCLE_SCRIPT, InstallControl, InstallEvent, InstallOutputLevel,
    InstallOutputMode, InstallPhase, InstallProgressSnapshot, InstallPrompt, InstallPromptDecision,
    InstallPromptDecisionFuture, InstallPromptDecisionHandler, InstallPromptFuture,
    InstallPromptHandler, InstallProvenanceFuture, InstallProvenanceSubject,
    InstallProvenanceVerifier, InstallReporter,
};
pub use dep_selection::DepSelection;
pub(super) use fetch::fetch_packages;
use fetch::{fetch_packages_with_root, import_local_source, version_from_dep_path};
pub use frozen::{FrozenMode, FrozenOverride, GlobalVirtualStoreFlags};
pub(crate) use gvs::detect_existing_global_virtual_store;
use index_remap::{remap_indices_to_contextualized, strip_peer_context_suffix};
pub(crate) use lifecycle::{
    JailBuildPolicy, build_policy_from_manifest_sources, build_policy_from_sources,
    import_verified_tarball, run_dep_lifecycle_scripts,
};
use lifecycle::{
    resolve_link_strategy, run_import_on_blocking, run_root_lifecycle, run_root_lifecycle_script,
    validate_required_scripts,
};
pub(super) use link::resolve_node_linker as node_linker;

/// The lockfile directory and importer key of the project at `cwd`.
pub(super) fn resolve_lockfile_location(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> jdx_err::Result<(std::path::PathBuf, String)> {
    layout::resolve_lockfile_location(cwd, manifest, settings_ctx, FrozenMode::No)
}

pub(crate) fn resolve_active_lockfile_dir(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> jdx_err::Result<std::path::PathBuf> {
    layout::resolve_lockfile_location(cwd, manifest, settings_ctx, FrozenMode::No)
        .map(|(dir, _)| dir)
}
use lockfile_dir::load_lockfile;
pub(super) use lockfile_dir::{
    parse_lockfile_dir_remapped_with_kind_and_options, write_lockfile_dir_remapped,
};
use materialize::{
    GvsPrewarmInputs, VirtualStorePlanInputs, combine_install_pipeline_errors, materialize_channel,
    plan_virtual_store, spawn_gvs_prewarm,
};
pub(crate) use settings::{PeerDependencyRules, effective_package_extensions};
pub(crate) use settings::{
    ResolverConfigInputs, configure_resolver, finalize_lockfile_graph, resolve_dependency_policy,
};
pub(crate) use settings::{
    resolve_catalog_prune, resolve_lockfile_settings, resolve_lockfile_settings_extra,
    resolve_pnpm_lockfile_format,
};
pub(crate) use settings::{
    resolve_minimum_release_age, resolve_overrides, resolve_strict_store_integrity,
    resolve_strict_store_pkg_content_check, resolve_verify_store_integrity,
};
pub(crate) use side_effects_cache::{SideEffectsCacheConfig, side_effects_cache_root};

use settings::{
    check_unmet_peers, default_streaming_network_concurrency, maybe_cleanup_unused_catalogs,
    resolve_git_shallow_hosts, resolve_link_concurrency, resolve_network_concurrency,
    resolve_side_effects_cache, resolve_side_effects_cache_readonly,
    resolve_strict_peer_dependencies,
};
use startup::{
    apply_force_state_reset, branch_lockfile_merge_due, emit_up_to_date, merge_branch_lockfiles,
    modules_cache_sweep_is_default, resolve_project_cwd, try_install_fast_path,
    warn_accepted_noop_install_settings,
};
use summary::print_already_up_to_date;
use workspace::{
    LoadedLockfile, filter_graph_to_importers, filter_graph_to_workspace_selection,
    importer_project_dir, per_project_write_selection, write_per_project_lockfiles,
};
pub(crate) use workspace::{WorkspaceInstallPlan, discover_workspace_plan};

#[cfg(test)]
mod reentrancy_tests {
    use super::*;

    fn explicit_options(project_dir: &std::path::Path) -> InstallOptions {
        let mut options = InstallOptions::with_mode(FrozenMode::Prefer);
        options.project_dir = Some(project_dir.to_path_buf());
        options.ignore_scripts = true;
        options.skip_root_lifecycle = true;
        options.network_mode = aube_registry::NetworkMode::Offline;
        options
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_directory_installs_can_run_concurrently() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(second.path().join("package.json"), "{}\n").unwrap();

        let (first_result, second_result) = tokio::join!(
            run(explicit_options(first.path())),
            run(explicit_options(second.path())),
        );

        first_result.unwrap();
        second_result.unwrap();
        assert!(first.path().join("aube-lock.yaml").is_file());
        assert!(second.path().join("aube-lock.yaml").is_file());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_installs_can_run_concurrently() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(second.path().join("package.json"), "{}\n").unwrap();
        let first_lock = super::super::take_project_lock(first.path()).unwrap();
        let second_lock = super::super::take_project_lock(second.path()).unwrap();

        let (first_result, second_result) = tokio::join!(
            run_with_project_lock(explicit_options(first.path()), &first_lock),
            run_with_project_lock(explicit_options(second.path()), &second_lock),
        );

        first_result.unwrap();
        second_result.unwrap();
        assert!(first.path().join("aube-lock.yaml").is_file());
        assert!(second.path().join("aube-lock.yaml").is_file());
    }
}

pub(crate) fn package_build_is_allowed(
    policy: &aube_scripts::BuildPolicy,
    pkg: &aube_lockfile::LockedPackage,
) -> bool {
    let source_key = pkg.source_approval_key();
    let git_repository_key = pkg.git_repository_approval_key();
    matches!(
        policy.decide_package_with_git_repository(
            pkg.registry_name(),
            &pkg.version,
            source_key.as_deref(),
            git_repository_key.as_deref(),
        ),
        aube_scripts::AllowDecision::Allow
    )
}

#[derive(Default)]
struct InstallPhaseTimings {
    path: Option<std::path::PathBuf>,
    phases_ms: BTreeMap<&'static str, u128>,
    /// Last kernel snapshot, captured immediately after the previous
    /// phase recorded. The next [`record`] call diffs against this and
    /// emits a `kernel.<phase>` event with the per-phase user/sys CPU,
    /// peak RSS, and page fault deltas.
    last_kernel_snap: Option<aube_util::diag_kernel::KernelSnapshot>,
}

impl InstallPhaseTimings {
    fn from_env() -> Self {
        Self {
            path: aube_util::env::embedder_env("BENCH_PHASES_FILE").map(std::path::PathBuf::from),
            phases_ms: BTreeMap::new(),
            last_kernel_snap: aube_util::diag_kernel::snapshot(),
        }
    }

    fn record(&mut self, phase: &'static str, elapsed: std::time::Duration) {
        if self.path.is_some() {
            self.phases_ms.insert(phase, elapsed.as_millis());
        }
        aube_util::diag::event(
            aube_util::diag::Category::InstallPhase,
            phase,
            elapsed,
            None,
        );
        // When kernel sampling is on, emit a per-phase kernel delta so
        // user/sys CPU split, page fault counts, and peak RSS land in
        // the trace alongside the wall-time phase event.
        if aube_util::diag_kernel::enabled()
            && let Some(after) = aube_util::diag_kernel::snapshot()
        {
            if let Some(before) = self.last_kernel_snap.take() {
                aube_util::diag_kernel::emit_phase_delta(phase, before, after);
            }
            self.last_kernel_snap = Some(after);
        }
    }

    fn write(
        &self,
        cwd: &std::path::Path,
        total: std::time::Duration,
        packages: usize,
        cached: usize,
        fetched: usize,
    ) {
        let Some(path) = &self.path else {
            return;
        };
        let payload = serde_json::json!({
            "cwd": cwd,
            "scenario": aube_util::env::embedder_env("BENCH_SCENARIO")
                .and_then(|s| s.into_string().ok()),
            "total_ms": total.as_millis(),
            "packages": packages,
            "cached": cached,
            "fetched": fetched,
            "phases_ms": self.phases_ms,
        });
        let Ok(line) = serde_json::to_string(&payload) else {
            return;
        };
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "{line}");
            }
            Err(e) => tracing::debug!("failed to write install phase timings: {e}"),
        }
    }
}

fn apply_computed_integrities(
    graph: &mut aube_lockfile::LockfileGraph,
    computed: &BTreeMap<String, String>,
) {
    if computed.is_empty() {
        return;
    }
    for pkg in graph.packages.values_mut() {
        if pkg.integrity.is_some() || pkg.local_source.is_some() {
            continue;
        }
        let canonical = strip_peer_context_suffix(&pkg.dep_path);
        if let Some(integrity) = computed.get(canonical) {
            pkg.integrity = Some(integrity.clone());
        }
    }
}

pub async fn run(opts: InstallOptions) -> jdx_err::Result<()> {
    let cwd = resolve_project_cwd(&opts)?;
    let lock = super::take_project_lock(&cwd)?;
    run_scoped(opts, cwd, None, lock).await
}

/// Run install while reusing a project lock owned by an outer command.
///
/// The guard determines the project directory, making lock reentrancy
/// invocation-scoped: only the command that owns this project's lock can
/// bypass acquisition. Concurrent installs for unrelated projects always
/// acquire their own filesystem lock.
pub(crate) async fn run_with_project_lock(
    opts: InstallOptions,
    lock: &super::project_lock::ProjectLock,
) -> jdx_err::Result<()> {
    run_with_project_lock_for(opts, lock, None).await
}

/// Resolve the whole workspace under its lock, optionally restricting
/// per-project lockfile writes to the importer being updated.
pub(super) async fn run_with_project_lock_for(
    mut opts: InstallOptions,
    lock: &super::project_lock::ProjectLock,
    write_importer: Option<String>,
) -> jdx_err::Result<()> {
    let cwd = lock.project_dir().to_path_buf();
    opts.project_dir = Some(cwd.clone());
    run_scoped(opts, cwd, write_importer, lock.clone()).await
}

async fn run_scoped(
    opts: InstallOptions,
    cwd: std::path::PathBuf,
    write_importer: Option<String>,
    lock: super::project_lock::ProjectLock,
) -> jdx_err::Result<()> {
    let control = opts.control.clone();
    let may_write_lockfile = !opts.dry_run && !matches!(opts.mode, FrozenMode::Frozen);
    let root = cwd.clone();
    let network = opts.network_mode;
    // Box the large install state machine before stacking task-local scopes.
    // Keeping it inline overflowed a Tokio worker stack in the parallel-install
    // regression test once runtime and script-settings scopes were added.
    let install: std::pin::Pin<Box<dyn std::future::Future<Output = jdx_err::Result<()>> + Send>> =
        Box::pin(async move {
            let mut after = AfterInstall::default();
            run_inner(opts, cwd, write_importer, &mut after).await?;
            if may_write_lockfile && let Some(plan) = &after.record {
                let control = control::current();
                crate::commands::verify::record_after_install(&root, plan, network, &control, lock)
                    .await?;
            }
            if let Some(total) = after.up_to_date {
                control::complete(total);
                #[cfg(unix)]
                InstallProgress::report_cached(total);
            }
            #[cfg(unix)]
            if let Some(hosted) = after.hosted {
                hosted.succeed();
            }
            Ok(())
        });
    control::scope(
        control,
        crate::runtime::scope(aube_scripts::scope(crate::dep_chain::scope(install))),
    )
    .await
}

/// What is left for the caller of [`run_inner`] to do when it succeeds.
#[derive(Default)]
struct AfterInstall {
    // The standalone display closes before builds and lifecycle scripts.
    // Keep the parent row open through those steps and verification.
    #[cfg(unix)]
    hosted: Option<std::sync::Arc<crate::progress::hosted::Hosted>>,
    record: Option<crate::commands::verify::RecordPlan>,
    /// The warm path's package count, to report completion with.
    up_to_date: Option<usize>,
}

async fn run_inner(
    mut opts: InstallOptions,
    cwd: std::path::PathBuf,
    write_importer: Option<String>,
    after: &mut AfterInstall,
) -> jdx_err::Result<()> {
    // An embedding host (mise, or a wrapper) can describe how Node is
    // invoked for lifecycle scripts. Seed it into the scoped runtime slot
    // before `ensure` runs — `ensure` returns early when the slot is set,
    // so aube skips its own runtime resolution and scripts invoke the
    // host's Node. A per-call runtime wins over the process-wide one.
    crate::runtime::seed_install_embedder_runtime(opts.embedder_runtime.as_ref());
    if let Some(node) = crate::runtime::bin_node_executable() {
        aube_linker::sys::validate_node_executable(&node)?;
        // Launchers are runtime-specific and must not mutate another project's
        // dependency bins in the shared global virtual store.
        opts.cli_flags
            .push(("enableGlobalVirtualStore".into(), "false".into()));
    }
    opts.control.check_cancelled()?;
    aube_scripts::set_output_reporter(opts.control.script_output_reporter());
    let mode = opts.mode;
    let start = std::time::Instant::now();
    let mut phase_timings = InstallPhaseTimings::from_env();
    let _diag_sampler = aube_util::diag::spawn_concurrency_sampler().await;
    aube_util::diag::instant(aube_util::diag::Category::Install, "begin", None);
    let _diag_install = aube_util::diag::Span::new(aube_util::diag::Category::Install, "total");

    if !opts.dry_run {
        apply_force_state_reset(&cwd, &opts)?;
    }

    // The warm path historically tolerates workspace fields that cannot be
    // deserialized into the typed config as long as the raw settings needed
    // for freshness checks remain readable. Keep typed validation after the
    // fast-path gate so an already-current install retains that behavior.
    let files = crate::commands::FileSources::load(&cwd);
    let fast_path_workspace = aube_manifest::workspace::load_raw(&cwd).unwrap_or_default();
    let fast_path_settings_ctx =
        files.ctx(&fast_path_workspace, &opts.env_snapshot, &opts.cli_flags);

    let fast_path_total = if opts.dry_run {
        None
    } else {
        let global_virtual_store =
            super::global_virtual_store_dir_with_ctx(&cwd, &fast_path_settings_ctx);
        let gvs_lock = global_virtual_store
            .exists()
            .then(|| super::gvs_registry::lock_for_install(&global_virtual_store))
            .transpose()?;
        let total = try_install_fast_path(&cwd, &opts, mode, modules_cache_sweep_is_default(&cwd))?;
        if total.is_some()
            && let Some(lock) = gvs_lock.as_ref()
        {
            let aube_dir = super::resolve_virtual_store_dir(&fast_path_settings_ctx, &cwd);
            super::gvs_registry::register_fast_path_project(
                lock,
                &global_virtual_store,
                &cwd,
                &aube_dir,
            )
            .wrap_err(
                "install is current, but failed to register it with the global virtual store",
            )?;
        }
        total
    };
    if let Some(total) = fast_path_total {
        settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
        emit_up_to_date(&cwd);
        let manifest = super::load_manifest_or_default(&cwd)?;
        let (dir, importer_key) =
            resolve_lockfile_location(&cwd, &manifest, &fast_path_settings_ctx)?;
        after.record =
            crate::commands::verify::plan_recording(&fast_path_settings_ctx, &dir, &importer_key);
        after.up_to_date = Some(total);
        return Ok(());
    }

    // Full installs require typed workspace fields. Load the raw and typed
    // views together once the warm path has been ruled out, then use the same
    // raw map for all remaining setting resolution.
    let (ws_config_shared, raw_workspace) =
        aube_manifest::workspace::load_both(&cwd).wrap_err("failed to load workspace config")?;
    let settings_ctx = files.ctx(&raw_workspace, &opts.env_snapshot, &opts.cli_flags);
    // `ignoreScripts` also resolves from the env / `.npmrc` / workspace-yaml
    // chain, not just `--ignore-scripts`. Fold it in here, the one choke
    // point every entry point passes through (`install`, `ci`, `add`,
    // `remove`, `update`, `dlx`, `deploy`, and the `aube run`
    // auto-install — that last one has no command line of its own to
    // carry a flag). `||` rather than assignment: the flag is a clap
    // `bool` with no negative form, so an explicit `--ignore-scripts` (or
    // an embedder passing `ignoreScripts: true`) must not be overridden
    // by a lower-precedence `ignore-scripts=false`.
    opts.ignore_scripts =
        opts.ignore_scripts || aube_settings::resolved::ignore_scripts(&settings_ctx);

    // Yaml-only workspace roots (`pnpm-workspace.yaml` only, no root
    // `package.json`) install with a synthesized empty manifest so
    // every workspace member is installed without the root carrying
    // any deps or scripts itself. The synthesized manifest naturally
    // skips root lifecycle hooks, has no required-scripts to validate,
    // and threads through the rest of the pipeline as a manifest with
    // no direct deps would.
    let manifest = super::load_manifest_or_default(&cwd)?;
    let project_name = manifest.name.as_deref().unwrap_or("(unnamed)");

    // Catalog discovery walks up for the workspace yaml and also pulls
    // from package.json's `workspaces.catalog` / `pnpm.catalog`, so
    // `aube install` run from a monorepo subpackage still sees the root
    // workspace's catalog. See `discover_catalogs` for the precedence
    // order.
    let workspace_catalogs = super::discover_catalogs(&cwd)?;
    let lockfile_settings = settings::resolve_lockfile_settings(&settings_ctx);
    let packument_cache_dir =
        super::resolved_cache_dir_with_ctx(&cwd, &settings_ctx).join("packuments-v1");
    let explicit_store_dir_override = has_explicit_store_dir_override(&opts.cli_flags);
    let dependency_policy = resolve_dependency_policy(&manifest, &settings_ctx)?;
    // Resolve the project's Node runtime before anything can spawn
    // node: the root `preinstall` hooks below must already run on the
    // switched runtime, and the virtual-store keys downstream fold
    // the node major in. The lockfile pin (when recorded) wins over
    // the manifest range, and `--offline` blocks runtime downloads
    // the same way it blocks registry fetches.
    let mut runtime_settings = crate::runtime::RuntimeSettings::from_ctx(&settings_ctx);
    if opts.network_mode == aube_registry::NetworkMode::Offline {
        runtime_settings.network = aube_runtime::NetworkMode::Offline;
    }
    let strict_store_integrity_setting = settings::resolve_strict_store_integrity(&settings_ctx);
    let lockfile_parse_options = aube_lockfile::ParseOptions {
        strict_store_integrity: strict_store_integrity_setting,
    };
    if !opts.dry_run {
        crate::runtime::ensure(
            &cwd,
            Some(&manifest),
            runtime_settings,
            crate::runtime::lockfile_node_pin(&cwd, &manifest, lockfile_parse_options).as_ref(),
        )
        .await?;
    }
    if !opts.ignore_scripts {
        super::configure_script_settings(&settings_ctx, Some(opts.script_command));
    }

    let layout::InstallLayoutConfig {
        lockfile_dir,
        lockfile_importer_key,
        modules_dir_name,
        aube_dir,
        lockfile_enabled,
        shared_workspace_lockfile,
        lockfile_only_effective,
        lockfile_include_tarball_url,
    } = layout::resolve_install_layout(
        &cwd,
        &manifest,
        &settings_ctx,
        opts.lockfile_only,
        opts.strict_no_lockfile,
        mode,
    )?;

    if !opts.dry_run
        && branch_lockfile_merge_due(
            &cwd,
            &settings_ctx,
            lockfile_enabled,
            opts.merge_git_branch_lockfiles,
        )
    {
        // The merge rewrites the lockfile and deletes the branch ones.
        // Waiting may span a branch switch, so the branch is checked again.
        if opts.add_gate.is_some() {
            settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
            if branch_lockfile_merge_due(
                &cwd,
                &settings_ctx,
                lockfile_enabled,
                opts.merge_git_branch_lockfiles,
            ) {
                merge_branch_lockfiles(&cwd, &manifest, &settings_ctx)?;
            }
        } else {
            merge_branch_lockfiles(&cwd, &manifest, &settings_ctx)?;
        }
    }

    // Resolve the install-wide networking / integrity knobs once up
    // front so every downstream fetch site (the lockfile path, the
    // streaming-resolver path, and the forthcoming `aube fetch`
    // bridge) reads the same values. `network_concurrency_setting`
    // stays `Option<usize>` so each site can apply the dynamic
    // built-in fallback when the setting is absent.
    //
    // `sideEffectsCache` controls whether allowlisted dependency
    // lifecycle scripts can reuse a previously-cached post-build
    // package directory. It still respects aube's security model:
    // packages that are not allowed by BuildPolicy never run scripts
    // and never populate the side-effects cache.
    let network_concurrency_setting = resolve_network_concurrency(&settings_ctx);
    let link_concurrency_setting = resolve_link_concurrency(&settings_ctx);
    let verify_store_integrity_setting = resolve_verify_store_integrity(&settings_ctx);
    let strict_store_pkg_content_check_setting =
        resolve_strict_store_pkg_content_check(&settings_ctx);
    let side_effects_cache_setting = resolve_side_effects_cache(&settings_ctx);
    let side_effects_cache_readonly_setting = resolve_side_effects_cache_readonly(&settings_ctx);
    // `paranoid=true` forces unreviewed dep build scripts to error
    // instead of being silently skipped.
    let strict_dep_builds_setting = aube_settings::resolved::strict_dep_builds(&settings_ctx)
        || aube_settings::resolved::paranoid(&settings_ctx);
    let required_scripts =
        aube_settings::resolved::required_scripts(&settings_ctx).unwrap_or_default();
    validate_required_scripts(&cwd, &manifest, &required_scripts)?;
    warn_accepted_noop_install_settings(&settings_ctx);
    // `dlxCacheMaxAge` has no consumer yet (aube `dlx` uses a
    // tempdir per invocation) but resolving it here keeps the value
    // exercised through the same `ResolveCtx` the rest of the install
    // uses, so a future persistent-dlx-cache change can pick it up
    // without revisiting the resolver wiring.
    let _ = aube_settings::resolved::dlx_cache_max_age(&settings_ctx);
    tracing::debug!(
        "settings: network-concurrency={:?}, link-concurrency={:?}, verify-store-integrity={}, strict-store-pkg-content-check={}, side-effects-cache={}, side-effects-cache-readonly={}, strict-dep-builds={}",
        network_concurrency_setting,
        link_concurrency_setting,
        verify_store_integrity_setting,
        strict_store_pkg_content_check_setting,
        side_effects_cache_setting,
        side_effects_cache_readonly_setting,
        strict_dep_builds_setting,
    );

    // Resolve once for the whole install: both the fetch phase's
    // `AlreadyLinked` fast path and the linker's `aube_dir_entry_name`
    // need to encode `dep_path` into the same `.aube/<name>` filename.
    // Pinning the value here and threading it through both call sites
    // keeps them in lockstep, and the same resolved cap is re-read by
    // `aube list` / `aube why` / `aube patch` / `aube rebuild` so the
    // read-side encoding agrees with what the linker actually wrote.
    let virtual_store_dir_max_length = super::resolve_virtual_store_dir_max_length(&settings_ctx);

    let workspace_plan =
        discover_workspace_plan(&cwd, &manifest, &settings_ctx, &opts.workspace_filter)?;
    let workspace_packages = workspace_plan.workspace_packages;
    let has_workspace = workspace_plan.has_workspace;
    let is_workspace_project = workspace_plan.is_workspace_project;
    let link_all_workspace_importers = workspace_plan.link_all_workspace_importers;
    let manifests = workspace_plan.manifests;
    let ws_package_versions = workspace_plan.ws_package_versions;
    let ws_dirs = workspace_plan.ws_dirs;
    let lifecycle_manifests = workspace_plan.lifecycle_manifests;
    let dangerously_allow_all_builds =
        aube_settings::resolved::dangerously_allow_all_builds(&settings_ctx);
    // Importer keys whose per-project lockfiles a filtered install may
    // (re)write. `None` for an unfiltered install (write every importer).
    // Computed once and shared by the `--lockfile-only` short-circuit and
    // the streaming-install write so both paths stay scoped identically.
    let per_project_write_selection = match write_importer {
        Some(key) => Some(std::collections::BTreeSet::from([key])),
        None => per_project_write_selection(&cwd, &workspace_packages, &opts.workspace_filter)?,
    };
    let (build_policy, policy_warnings) =
        if let Some(override_policy) = opts.build_policy_override.as_deref() {
            (override_policy.clone(), Vec::new())
        } else {
            let (mut build_policy, policy_warnings) = build_policy_from_manifest_sources(
                lifecycle_manifests.iter().map(|(_, manifest)| manifest),
                &ws_config_shared,
                dangerously_allow_all_builds,
                // A nested git-prepare install inherits the outer project's
                // finished policy, which already holds the defaults when the
                // outer project wants them. Re-adding them here would undo an
                // opt-out the scratch clone's settings cannot see.
                opts.inherited_build_policy.is_none()
                    && aube_settings::resolved::use_default_trusted_dependencies(&settings_ctx),
            );
            if let Some(inherited) = opts.inherited_build_policy.as_deref() {
                build_policy.merge(inherited);
            }
            (build_policy, policy_warnings)
        };
    let inherited_build_policy_for_git_prepare = Some(std::sync::Arc::new(build_policy.clone()));
    // A clone that stays with the fetch paths after the verdict moves on.
    let git_prepare_add_gate = opts.add_gate.clone();

    // pnpm's root-only pre-resolution hook. Unlike the ordinary
    // `preinstall` lifecycle below, this runs exactly once from the
    // lockfile/workspace root and never fans out to member manifests.
    // The warm fast path returned above, so an already-current repeat
    // install naturally skips it.
    if opts.run_dev_preinstall && !opts.ignore_scripts && !opts.dry_run && !lockfile_only_effective
    {
        // One read decides both whether to wait for `aube add`'s name
        // gate and which hook runs.
        let root_dir = dev_preinstall_root(&cwd);
        let root_manifest = super::load_manifest_or_default(&root_dir)?;
        if root_manifest.scripts.contains_key(DEV_PREINSTALL) {
            settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
        }
        run_dev_preinstall_hook(&root_dir, &root_manifest).await?;
    }

    // 1b. Project `preinstall` lifecycle hooks.
    //     Workspace installs run the hook for every physical importer
    //     that will be linked, matching pnpm's recursive install
    //     behavior. Runs before the progress UI starts so script output
    //     cannot collide with the progress display.
    if !opts.dry_run
        && !opts.ignore_scripts
        && !lockfile_only_effective
        && !opts.skip_root_lifecycle
    {
        let phase_start = std::time::Instant::now();
        for (importer_path, importer_manifest) in &lifecycle_manifests {
            let project_dir = importer_project_dir(&cwd, importer_path);
            run_root_lifecycle(
                &project_dir,
                &modules_dir_name,
                importer_manifest,
                aube_scripts::LifecycleHook::PreInstall,
            )
            .await?;
        }
        phase_timings.record("root_preinstall", phase_start.elapsed());
    }
    // The engines check needs the Node version once the lockfile is
    // loaded. Probing it spawns `node --version`, which takes a few
    // milliseconds of process startup; begin now so that overlaps
    // lockfile parsing instead of blocking the install. Not earlier: the
    // runtime switch and the root `preinstall` hooks above can change
    // which Node the probed path runs, and the result is cached.
    crate::engines::prewarm_node_version(
        aube_settings::resolved::node_version(&settings_ctx).as_deref(),
    );
    // Progress UI. `None` on non-TTY stderr, in text mode (e.g. `-v`), or
    // when progress output is otherwise disabled. A normal install produces
    // *no* output other than the bar itself — everything else is tracing at
    // debug level, visible with `aube -v install`. Must be constructed after
    // any lifecycle script that writes to stderr.
    control::check_cancelled()?;
    #[cfg(unix)]
    let prog = InstallProgress::for_install(&mut after.hosted);
    #[cfg(not(unix))]
    let prog = InstallProgress::try_new();
    let prog_ref = prog.as_ref();

    let use_global_virtual_store_override =
        gvs::resolve_global_virtual_store_override(&settings_ctx, &manifests, &opts.env_snapshot);
    let engine_strict = aube_settings::resolved::engine_strict(&settings_ctx);
    // Fetch may skip packages whose shared virtual-store entry already
    // exists only when the isolated linker will link from those entries.
    // The hoisted linker copies from the store's index and files, so
    // fetch keeps verifying them; `--force` rebuilds everything.
    let trust_shared_entries_setting = !opts.force && {
        let cli = aube_settings::values::string_from_cli("nodeLinker", settings_ctx.cli);
        match cli.as_deref() {
            Some(cli) => matches!(
                cli.trim().parse::<aube_linker::NodeLinker>(),
                Ok(aube_linker::NodeLinker::Isolated)
            ),
            None => matches!(
                aube_settings::resolved::node_linker(&settings_ctx),
                aube_settings::resolved::NodeLinker::Isolated
            ),
        }
    };

    // Match the delta invalidation gate in run_link_phase. Force already
    // cleared the prior state, and filtered installs keep their own layout.
    let invalidate_changed_subtrees = trust_shared_entries_setting
        && !aube_settings::resolved::virtual_store_only(&settings_ctx)
        && !opts.dep_selection.is_filtered()
        && opts.workspace_filter.is_empty();

    // Remember which lockfile format the project currently uses so
    // every downstream write site (the `--lockfile-only` short-circuit
    // below *and* the re-resolve branch further down) can preserve it
    // instead of quietly converting the project to another filename.
    // Must happen before the `--lockfile-only` block so that path
    // doesn't bypass the format-preserving write logic. Skipped when
    // `lockfile=false` — no lockfile is read and no format is
    // preserved, so the install always writes nothing (see below).
    let selected_lockfile = super::selected_lockfile_kind_with_ctx(&settings_ctx)
        .map_err(jdx_err::Report::diagnostic)?;
    let source_kind_before = if lockfile_enabled {
        aube_lockfile::detect_existing_lockfile_kind_selecting(&lockfile_dir, selected_lockfile)
    } else {
        None
    };
    let write_kind = source_kind_before
        .or(selected_lockfile)
        .unwrap_or_else(|| super::default_lockfile_kind(&settings_ctx));

    // Hand any parseable lockfile to the resolver as `existing` so
    // unchanged specs reuse their already-pinned versions and only
    // entries whose spec actually drifted get re-resolved. Without
    // this, `aube install` after any manifest edit re-resolves every
    // transitive against the latest packument and silently bumps
    // versions that the previous lockfile had pinned (e.g.
    // `electron-to-chromium@1.5.344` → `1.5.343`), which is the
    // opposite of what pnpm/bun's default `install` does.
    //
    // Scope:
    //   - Fix: existing behavior (`--fix-lockfile`).
    //   - Prefer: default mode; the bug above lives here.
    //   - Frozen: short-circuits to the lockfile-as-truth branch and
    //     never calls the resolver, so parsing is wasted work.
    //   - No (`--no-frozen-lockfile`): kept as fresh-resolve so users
    //     who reach for that flag to bump transitives still get a
    //     fresh pass. Matching pnpm's "lockfile may drift but locked
    //     versions are still preferred" semantics is a separate
    //     decision and would change observable behavior on this path.
    //
    // We parse once and keep both the graph and its kind so the
    // `--lockfile-only` block below can reuse the same result for its
    // freshness check instead of re-reading + re-parsing the same file.
    //
    // Hard-fail on a real parse error: the prior in-arm parse in
    // `FrozenMode::Prefer` propagated parse errors out of
    // `lockfile_result`, and silently swallowing them here would leave
    // a corrupt lockfile masquerading as "no lockfile" and trigger a
    // full re-resolve without surfacing the actionable diagnostic.
    // `NotFound` is the one error we treat as expected — it just means
    // the lockfile is absent, which the downstream arms already handle.
    // Under `sharedWorkspaceLockfile=false` the lockfile is split across
    // the projects, so every read has to gather all of them.
    let per_project_lockfiles = (!shared_workspace_lockfile && has_workspace)
        .then_some((cwd.as_path(), manifests.as_slice()));
    after.record = crate::commands::verify::plan_recording(
        &settings_ctx,
        &lockfile_dir,
        &lockfile_importer_key,
    );
    // Tarballs are fetched while resolution is still running, so the
    // committed fingerprints have to be known before either starts.
    if lockfile_enabled
        && let Some(path) =
            aube_lockfile::active_lockfile_path_selecting(&lockfile_dir, selected_lockfile).1
    {
        crate::dep_chain::commit_files(aube_lockfile::pnpm::committed_package_files(&path));
    }
    let mut lockfile_pre_parse = resolve::pre_parse_lockfile(
        lockfile_enabled,
        mode,
        &lockfile_dir,
        &lockfile_importer_key,
        &manifest,
        lockfile_parse_options,
        selected_lockfile,
        per_project_lockfiles,
    )?;
    let lockfile_conflict_marker_warning_emitted = lockfile_pre_parse.is_none()
        && lockfile_enabled
        && matches!(mode, FrozenMode::Fix | FrozenMode::Prefer)
        && aube_lockfile::active_lockfile_has_conflict_markers_selecting(
            &lockfile_dir,
            selected_lockfile,
        );
    let existing_for_resolver: Option<&aube_lockfile::LockfileGraph> =
        lockfile_pre_parse.as_ref().map(|l| &l.graph);

    // `--lockfile-only` short-circuit. Resolves (or reuses a fresh
    // lockfile), writes the new lockfile, and exits before any tarball
    // fetch / link / lifecycle work. Runs *before* the FrozenMode match
    // so lockfile-only bypasses drift hard-errors entirely — pnpm's
    // `--lockfile-only` regenerates regardless of frozen mode, and we'd
    // otherwise be preempted by the auto-CI Frozen default.
    // `enableModulesDir=false` follows the same short-circuit so
    // projects that persistently disable node_modules materialization
    // share the exact same control flow. `--dry-run` reuses the resolve
    // and report path without writing the lockfile; unlike
    // `--lockfile-only`, explicit frozen mode still validates drift.
    if lockfile_only_effective || opts.dry_run {
        settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
        if opts.dry_run && opts.strict_no_lockfile && matches!(mode, FrozenMode::Frozen) {
            match resolve::select_lockfile_result(resolve::SelectLockfileInput {
                lockfile_enabled,
                mode,
                cwd: &cwd,
                lockfile_dir: &lockfile_dir,
                lockfile_importer_key: &lockfile_importer_key,
                manifest: &manifest,
                parse_options: lockfile_parse_options,
                selected: selected_lockfile,
                manifests: &manifests,
                ws_config: &ws_config_shared,
                workspace_catalogs: &workspace_catalogs,
                is_workspace_project,
                per_project: per_project_lockfiles,
                lockfile_pre_parse: lockfile_pre_parse.as_ref(),
                lockfile_settings: &lockfile_settings,
            })? {
                Ok(_) => {}
                Err(aube_lockfile::Error::NotFound(_)) => {
                    return Err(err!(
                        "no lockfile found and --frozen-lockfile is set\n\
                         help: commit pnpm-lock.yaml to your repository, or run \
                         `{} --no-frozen-lockfile` to generate one",
                        aube_util::cmd("install")
                    ));
                }
                Err(e) => {
                    return Err(jdx_err::Report::diagnostic(e))
                        .wrap_err("failed to parse lockfile");
                }
            }
        }
        resolve::run_lockfile_only(resolve::LockfileOnlyInput {
            cwd: &cwd,
            mode,
            lockfile_dir: &lockfile_dir,
            lockfile_importer_key: &lockfile_importer_key,
            manifest: &manifest,
            parse_options: lockfile_parse_options,
            manifests: &manifests,
            per_project_write_selection: per_project_write_selection.as_ref(),
            ws_config: &ws_config_shared,
            workspace_catalogs: &workspace_catalogs,
            settings_ctx: &settings_ctx,
            dependency_policy: &dependency_policy,
            lockfile_pre_parse: lockfile_pre_parse.as_ref(),
            lockfile_conflict_marker_warning_emitted,
            existing_for_resolver,
            write_kind,
            lockfile_enabled,
            lockfile_include_tarball_url,
            shared_workspace_lockfile,
            has_workspace,
            is_workspace_project,
            ignore_pnpmfile: opts.ignore_pnpmfile,
            network_mode: opts.network_mode,
            global_pnpmfile: opts.global_pnpmfile.as_deref(),
            pnpmfile: opts.pnpmfile.as_deref(),
            minimum_release_age_override: opts.minimum_release_age_override,
            ws_package_versions: &ws_package_versions,
            ignore_scripts: opts.ignore_scripts,
            write_lockfile: !opts.dry_run,
            prog_ref,
        })
        .await?;
        return Ok(());
    }

    // pnpm's hidden lockfile: with no project lockfile on disk, seed
    // the install from the copy the previous install left in the
    // modules dir. It takes the same path an on-disk lockfile would
    // (fresh → reused as-is, drifted → handed to the resolver as
    // `existing`), and the project lockfile is written afterwards.
    // Per-project lockfiles (`sharedWorkspaceLockfile=false`) have no
    // single graph to mirror, so they neither read nor write it.
    let hidden_lockfile_path = {
        let path = hidden_lockfile::path(&cwd, &modules_dir_name);
        if lockfile_enabled && (shared_workspace_lockfile || !has_workspace) {
            Some(path)
        } else {
            if opts.add_gate.is_some() && path.exists() {
                settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
            }
            hidden_lockfile::remove(&path);
            None
        }
    };
    let seeded_from_hidden_lockfile = match &hidden_lockfile_path {
        Some(path)
            if source_kind_before.is_none()
                && hidden_lockfile::seed_allowed(mode, opts.strict_no_lockfile) =>
        {
            lockfile_pre_parse =
                hidden_lockfile::read(path, &cwd, lockfile_parse_options).map(|graph| {
                    LoadedLockfile {
                        graph,
                        kind: aube_lockfile::LockfileKind::Aube,
                        conflict: None,
                    }
                });
            lockfile_pre_parse.is_some()
        }
        _ => false,
    };
    // The auto-CI frozen default only freezes an existing lockfile
    // (pnpm's `frozenLockfileIfExists`); a hidden-lockfile seed is
    // treated like a prefer-frozen install.
    let mode = if seeded_from_hidden_lockfile {
        tracing::debug!(
            "no lockfile found; seeding install from hidden lockfile {}",
            hidden_lockfile_path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        );
        match mode {
            FrozenMode::Frozen => FrozenMode::Prefer,
            other => other,
        }
    } else {
        mode
    };
    let existing_for_resolver: Option<&aube_lockfile::LockfileGraph> =
        lockfile_pre_parse.as_ref().map(|l| &l.graph);

    let planned_gvs =
        gvs::planned_global_virtual_store(use_global_virtual_store_override, &opts.env_snapshot);
    // A mode switch removes the whole modules tree, which a refusal could
    // not bring back.
    if opts.add_gate.is_some()
        && gvs::mode_change_pending(
            &cwd,
            &aube_dir,
            &modules_dir_name,
            planned_gvs,
            &settings_ctx,
        )
    {
        settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
    }
    gvs::reset_on_mode_change(
        &cwd,
        &aube_dir,
        &modules_dir_name,
        planned_gvs,
        &settings_ctx,
    )?;

    // 3. Parse or resolve lockfile, streaming tarball fetches during resolution
    let phase_start = std::time::Instant::now();
    let store = std::sync::Arc::new(super::open_store_with_ctx(&cwd, &settings_ctx)?);
    let _gvs_lock = planned_gvs
        .then(|| super::gvs_registry::lock_for_install(&store.virtual_store_dir()))
        .transpose()?;
    // Pre-create all 256 two-char shard directories in the CAS root.
    // `import_bytes` is called once per stored file (~7.5k for a medium
    // install) and previously did `mkdirp(parent)` per call — a stat
    // syscall that was the #1 hotspot in a dtrace/fs_usage profile.
    // With the shard tree pre-created, every `import_bytes` skips the
    // mkdirp entirely and lets its `create_new` open handle the
    // existence check atomically. Best-effort: a failure here is not
    // fatal because `import_bytes` retains the slow-path mkdirp
    // fallback when shards are missing.
    if let Err(e) = store.ensure_shards_exist() {
        tracing::debug!("ensure_shards_exist failed (slow path will cover): {e}");
    }
    // Linux/macOS fast-path gate: take an exclusive `try_lock` on
    // `<store>/v1/.install.lock`. If we get it, no other aube install is
    // running against this store right now, so the CAS write path can
    // skip the tempfile + persist_noclobber dance and write straight to
    // the final content-addressed path (`Store::enable_fast_path`). The
    // `Store` takes ownership of the guard so blocking imports retain it
    // even if their Tokio parent is aborted during error unwinding.
    // Contention falls back to the safe tempfile path — concurrent
    // installers still proceed, just at the existing speed.
    //
    // Linux normally uses atomic O_TMPFILE+linkat, but direct writes save
    // the anonymous-file publication syscall while this lock excludes other
    // aube writers. Windows keeps the tempfile path; the fast-path branch
    // in `aube-store` is unix-only (`OpenOptionsExt::mode`), so gating
    // the lock acquisition on Unix too avoids opening a lock file that
    // nothing would consult.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let lock_dir = store
            .root()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| store.root().to_path_buf());
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join(".install.lock");
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    store.enable_fast_path(file);
                    tracing::debug!("CAS fast path enabled (exclusive store lock acquired)");
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    tracing::debug!(
                        "another aube install is using this store; staying on tempfile path"
                    );
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    tracing::debug!("store lock probe failed ({e}); staying on tempfile path");
                }
            },
            Err(e) => {
                tracing::debug!(
                    "could not open store lock at {} ({e}); staying on tempfile path",
                    lock_path.display()
                );
            }
        }
    };

    let lockfile_result = resolve::select_lockfile_result(resolve::SelectLockfileInput {
        lockfile_enabled,
        mode,
        cwd: &cwd,
        lockfile_dir: &lockfile_dir,
        lockfile_importer_key: &lockfile_importer_key,
        manifest: &manifest,
        parse_options: lockfile_parse_options,
        selected: selected_lockfile,
        manifests: &manifests,
        ws_config: &ws_config_shared,
        workspace_catalogs: &workspace_catalogs,
        is_workspace_project,
        per_project: per_project_lockfiles,
        lockfile_pre_parse: lockfile_pre_parse.as_ref(),
        lockfile_settings: &lockfile_settings,
    })?;

    // Deprecation messages from freshly-resolved packages. Only the
    // no-lockfile branch below populates this; the lockfile-reuse branch
    // has no packument in hand. Rendered right before the install summary
    // once `filter_graph` has culled dropped packages.
    let deprecations: std::sync::Arc<
        std::sync::Mutex<Vec<crate::deprecations::DeprecationRecord>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    // Per-direct-dep packument snapshot rendered inline by the install
    // summary printer (`+ name@version  deprecated · latest …`). Only
    // populated by the resolve-from-packuments branch — the frozen
    // lockfile reuse path has no cache to read from, so badges silently
    // degrade to empty rather than triggering extra network.
    let mut direct_dep_info: std::collections::HashMap<String, aube_resolver::DirectDepInfo> =
        std::collections::HashMap::new();

    // Captures the prewarm task's `compute_graph_hashes` output so the
    // link phase can reuse it instead of recomputing the same 4-pass
    // BLAKE3 walk over `graph.packages`.
    let prewarm_graph_hashes;
    // Global virtual-store entries the prewarm placed itself, with the
    // hashes it named them under. The link phase trusts their dependency
    // links wherever its own hashes give the same name.
    let prewarm_placed: Option<(
        std::sync::Arc<aube_lockfile::graph_hash::GraphHashes>,
        Vec<String>,
    )>;
    let prewarm_project_local_dep_paths;
    // The virtual-store plan the fetch phase used. The engines check
    // reads package manifests from the shared entries it points at for
    // packages fetch skipped without loading an index.
    let engines_virtual_store_plan: Option<materialize::VirtualStorePlan>;
    // The cold-install lockfile write runs on a `spawn_blocking` task so it
    // overlaps `filter_graph` + the link phase (see
    // `lockfile_write_overlap`). The handle escapes the resolve match arm
    // and is joined before `run_finalize_phase` re-reads the graph, so a
    // write error still surfaces. `None` on every path that wrote inline
    // (lockfile-matched fast path, killswitch disabled, `lockfile=false`,
    // or after the rare catch-up integrity rewrite joined it early).
    let mut lockfile_write_handle: Option<lockfile_write_overlap::LockfileWriteHandle> = None;
    // Hidden-lockfile refresh on the lockfile-reuse path, overlapped with
    // fetch + link the same way and joined alongside the lockfile write.
    let mut hidden_lockfile_write_handle: Option<tokio::task::JoinHandle<()>> = None;
    // `aube add`'s live OSV check for the newly added packages, when it
    // can land during linking (see `deferred_osv_overlaps_link`): after
    // the virtual store is populated and before any `node_modules` link,
    // bin, the lockfile, the state file or script. A refusal leaves the
    // modules dir as it was.
    let mut deferred_osv: Option<super::add_supply_chain::PendingOsvVerdict> = None;
    // Removes the virtual store entries this attempt added if the install
    // ends before the add's OSV verdict clears (see `DeferredOsvRollback`).
    let mut _deferred_osv_rollback: Option<sweep::DeferredOsvRollback> = None;
    // Releases the overlapped lockfile write once `deferred_osv` clears.
    // Dropping it unsent skips the write.
    let mut lockfile_write_gate: Option<tokio::sync::oneshot::Sender<()>> = None;
    let (graph, package_indices, cached_count, fetch_count) = match lockfile_result {
        Ok((mut graph, kind)) => {
            // Only a fresh resolve folds `aube add`'s name gate into the
            // deferred OSV verdict; this path waits for it up front.
            settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
            // Both writes below take the full graph, before the
            // host-only platform filter trims it for the linker.
            if seeded_from_hidden_lockfile {
                // The graph came from the hidden lockfile and nothing is
                // on disk yet: write the project lockfile the way a
                // resolve would. The hidden copy is already current.
                let local_pnpmfile = if opts.ignore_pnpmfile {
                    None
                } else {
                    crate::pnpmfile::detect(
                        &cwd,
                        opts.pnpmfile.as_deref(),
                        ws_config_shared.pnpmfile_path.as_deref(),
                    )
                };
                settings::stamp_pnpm_config_checksums(
                    &mut graph,
                    write_kind,
                    &manifest,
                    &settings_ctx,
                    local_pnpmfile.as_deref(),
                )
                .await;
                if let Some(format) = lockfile_settings.pnpm_lockfile_format {
                    graph.settings.pnpm_lockfile_format = Some(format);
                }
                // The hidden copy does not record the config-derived
                // `settings:` entries, so a restored lockfile takes them
                // from the current configuration like a fresh resolve,
                // keeping the entries aube does not model.
                graph.settings.extra.retain(|key, _| {
                    !aube_lockfile::DERIVED_PNPM_SETTING_KEYS.contains(&key.as_str())
                });
                graph
                    .settings
                    .extra
                    .extend(resolve_lockfile_settings_extra(&settings_ctx));
                let write_inputs = lockfile_write_overlap::LockfileWriteInputs {
                    graph: graph.clone(),
                    manifest: manifest.clone(),
                    manifests: manifests.clone(),
                    lockfile_dir: lockfile_dir.clone(),
                    lockfile_importer_key: lockfile_importer_key.clone(),
                    cwd: cwd.clone(),
                    write_kind,
                    shared_workspace_lockfile,
                    has_workspace,
                    per_project_write_selection: per_project_write_selection.clone(),
                    hidden_lockfile: None,
                    gate: None,
                };
                lockfile_write_handle = Some(lockfile_write_overlap::spawn(write_inputs));
            } else if let Some(path) = hidden_lockfile_path.clone() {
                // npm / yarn / bun graphs only get their peer contexts
                // in the platform pass below, after the host filter, so
                // there's no full peer-correct graph to mirror. Drop
                // any older copy instead of letting it go stale.
                // An `aube-lock.yaml` in the project root that was reused
                // as-is already is the hidden copy, byte for byte, so
                // copy it rather than re-serializing the whole graph.
                let reused_aube_lockfile = (kind == aube_lockfile::LockfileKind::Aube
                    && lockfile_dir == cwd)
                    .then(|| {
                        aube_lockfile::active_lockfile_path_selecting(&lockfile_dir, Some(kind)).1
                    })
                    .flatten();
                if let Some(source) = reused_aube_lockfile {
                    hidden_lockfile_write_handle = Some(tokio::task::spawn_blocking(move || {
                        hidden_lockfile::copy_from(&path, &source);
                    }));
                } else if matches!(
                    kind,
                    aube_lockfile::LockfileKind::Aube | aube_lockfile::LockfileKind::Pnpm
                ) {
                    let hidden_graph = graph.clone();
                    let hidden_manifest = manifest.clone();
                    let hidden_cwd = cwd.clone();
                    hidden_lockfile_write_handle = Some(tokio::task::spawn_blocking(move || {
                        hidden_lockfile::write(&path, &hidden_cwd, &hidden_graph, &hidden_manifest);
                    }));
                } else {
                    hidden_lockfile::remove(&path);
                }
            }
            let graph = resolve::apply_lockfile_graph_platform_rules(
                graph,
                kind,
                &manifest,
                &ws_config_shared,
                &settings_ctx,
            )?;
            // The lockfile is the trust boundary: trustPolicy is enforced when
            // a version is selected, then the recorded version is trusted on
            // frozen and reused-lockfile installs. Re-fetching publishing
            // evidence here would turn a cold install into a metadata resolve.
            control::check_cancelled()?;
            let source_label = resolve::lockfile_source_label(kind);
            tracing::debug!(
                "{source_label}: {} packages for {project_name}",
                graph.packages.len()
            );
            tracing::debug!(
                "phase:resolve (from lockfile) {:.1?}",
                phase_start.elapsed()
            );
            phase_timings.record("resolve", phase_start.elapsed());

            // Lockfile path: the total is known upfront, so seed the overall
            // bar with the full package count and enter the fetch phase.
            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                p.set_total(graph.packages.len());
                p.set_phase("fetching");
            }
            // Seed the chain index for diagnostic enrichment on the
            // lockfile fast path. Same effect as the resolve-fresh
            // branch above — error wrappers in `dep_chain` now know
            // each package's ancestor path.
            crate::dep_chain::set_active(&graph);
            aube_registry::slow_metadata::flush_summary();

            // Post-resolve OSV `MAL-*` routing — lockfile-found
            // branch. `fresh_resolution = false` here because the
            // graph came from the lockfile and we never ran the
            // resolver, so the router falls through to the mirror
            // backend unless `osv_transitive_check` or
            // `advisoryCheckEveryInstall` forces the live API.
            // Same helper as the no-lockfile branch — kept here so
            // `aube ci`, `aube install --frozen-lockfile`, and
            // every frozen reinstall actually run the routing
            // (previously skipped, surfaced by review).
            let osv_settings = resolve_osv_routing_settings(&cwd);
            super::add_supply_chain::run_post_resolve_osv_routing(
                &cwd,
                &graph,
                /*fresh_resolution=*/ false,
                opts.osv_transitive_check,
                // The graph is the lockfile, so every pair is already
                // pinned: a scoped check has nothing new to query.
                if opts.osv_check_new_picks_only {
                    super::add_supply_chain::LiveOsvScope::NewPicks(Some(&graph), &opts.osv_cleared)
                } else {
                    super::add_supply_chain::LiveOsvScope::FullGraph
                },
                osv_settings.advisory_check,
                osv_settings.advisory_check_on_install,
                osv_settings.advisory_bloom_check,
                osv_settings.advisory_check_every_install,
                /*cap_new_picks_wait=*/ true,
            )
            .await?;

            // Check index cache, fetch missing tarballs. Tarball client
            // is lazy because eager construction costs ~20ms even when
            // no request gets sent, dominating no-op install time.
            //
            // Pipeline GVS materialization into the fetch tail. Same
            // shape as the no-lockfile branch. Channel feeds a
            // concurrent materializer that reflinks into GVS, hiding
            // link-step-1 cost behind the fetch tail.
            let phase_start = std::time::Instant::now();
            let network_mode = opts.network_mode;
            let cwd_for_client = cwd.clone();

            let lock_node_version = crate::engines::effective_node_version(
                aube_settings::resolved::node_version(&settings_ctx).as_deref(),
            );
            let lock_build_policy = std::sync::Arc::new(build_policy.clone());
            let lock_strategy = resolve_link_strategy(&cwd, &settings_ctx, planned_gvs)?;
            let (lock_patches, lock_patch_hashes) =
                crate::patches::load_patches_for_linker(&cwd, &graph.patched_dependencies)?;
            let (lock_materialize_tx, lock_materialize_rx) = materialize_channel();
            let graph = std::sync::Arc::new(graph);
            let lock_materialize_graph = match filter_graph_for_install(
                &cwd,
                &workspace_packages,
                &graph,
                &opts,
                has_workspace && !link_all_workspace_importers,
                false,
            )? {
                std::borrow::Cow::Borrowed(_) => graph.clone(),
                std::borrow::Cow::Owned(filtered) => std::sync::Arc::new(filtered),
            };
            // Hoisted out of the prewarm task (where it used to run
            // concurrently with fetch) because the already-linked
            // shortcut below cannot classify an entry without it. The
            // prewarm and link phases reuse the same hashes.
            let lock_virtual_store_plan = plan_virtual_store(VirtualStorePlanInputs {
                cwd: &cwd,
                aube_dir: &aube_dir,
                reuse_existing_entries: !explicit_store_dir_override,
                graph: &lock_materialize_graph,
                store: &store,
                link_strategy: lock_strategy,
                virtual_store_dir_max_length,
                use_global_virtual_store_override,
                patch_hashes: lock_patch_hashes,
                node_version: lock_node_version,
                build_policy: lock_build_policy,
                trust_shared_entries: trust_shared_entries_setting,
                require_shared_manifest: engine_strict,
            })
            .await?;
            prewarm_project_local_dep_paths =
                lock_virtual_store_plan.project_local_dep_paths().cloned();
            engines_virtual_store_plan = Some(lock_virtual_store_plan.clone());
            let lock_prewarm_inputs = GvsPrewarmInputs {
                graph: lock_materialize_graph,
                store: store.clone(),
                cwd: cwd.clone(),
                workspace_dirs: ws_dirs.clone(),
                virtual_store_dir_max_length,
                link_strategy: lock_strategy,
                link_concurrency: link_concurrency_setting,
                patches: lock_patches,
                use_global_virtual_store_override,
                virtual_store_plan: lock_virtual_store_plan.clone(),
                invalidate_changed_subtrees,
            };
            let lock_materialize_handle =
                spawn_gvs_prewarm(lock_prewarm_inputs, lock_materialize_rx);
            let lock_project_local_dep_paths = if planned_gvs
                && (opts.dep_selection.is_filtered()
                    || !opts.workspace_filter.is_empty()
                    || (has_workspace && !link_all_workspace_importers))
            {
                std::sync::Arc::new(gvs::project_local_closure(&graph))
            } else {
                prewarm_project_local_dep_paths.clone().unwrap_or_default()
            };

            let fetch_result = fetch_packages_with_root(
                &graph.packages,
                &store,
                || {
                    std::sync::Arc::new(
                        make_client(&cwd_for_client).with_network_mode(network_mode),
                    )
                },
                prog_ref,
                &cwd,
                &aube_dir,
                &packument_cache_dir,
                Some(lock_materialize_tx),
                /*already_linked_shortcut=*/
                (!explicit_store_dir_override).then_some(&lock_virtual_store_plan),
                &lock_project_local_dep_paths,
                virtual_store_dir_max_length,
                opts.ignore_scripts,
                network_concurrency_setting,
                verify_store_integrity_setting,
                strict_store_integrity_setting,
                strict_store_pkg_content_check_setting,
                opts.git_prepare_depth,
                inherited_build_policy_for_git_prepare.clone(),
                git_prepare_add_gate.as_ref(),
                resolve_git_shallow_hosts(&settings_ctx),
            )
            .await;
            // Don't abort the materializer on fetch err: the failing
            // fetch task drops its `tx`, so the materializer's `rx`
            // closes and it exits naturally. Awaiting first lets a real
            // materializer error (the likely root cause of a generic
            // "materializer task exited..." fetch err) surface instead.
            let (indices, cached, fetched, _) = match fetch_result {
                Ok(t) => t,
                Err(e) => {
                    return Err(combine_install_pipeline_errors(lock_materialize_handle, e).await);
                }
            };
            // Materializer stats roll into link via GVS-already-linked
            // fast path. Errors abort install.
            let prewarm = lock_materialize_handle.await??;
            // The locked graph is immutable after platform selection. Patches
            // are reread before linking, so keep recomputing for patched graphs.
            prewarm_graph_hashes = prewarm
                .graph_hashes
                .clone()
                .filter(|_| graph.patched_dependencies.is_empty());
            prewarm_placed = prewarm.graph_hashes.map(|hashes| (hashes, prewarm.placed));
            tracing::debug!(
                "phase:fetch {:.1?} ({fetched} packages)",
                phase_start.elapsed()
            );
            phase_timings.record("fetch", phase_start.elapsed());

            (graph, indices, cached, fetched)
        }
        Err(aube_lockfile::Error::NotFound(_))
            if !(matches!(mode, FrozenMode::Frozen) && opts.strict_no_lockfile) =>
        {
            // No lockfile — resolve + fetch tarballs concurrently
            tracing::debug!("No lockfile found, resolving dependencies for {project_name}...");
            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                // Seed the resolving-phase denominator floor from any
                // existing lockfile on disk. In FrozenMode::Fix /
                // Prefer we already parsed it into
                // `existing_for_resolver`; in FrozenMode::No the
                // pre-parse is skipped (we always re-resolve), so peek
                // the disk lockfile inline. The cost is one extra
                // parse on the fresh-resolve path, dwarfed by the
                // resolve itself — and the resulting estimate lets
                // the resolving bar show real progress instead of an
                // empty placeholder.
                let lockfile_estimate =
                    existing_for_resolver.map(|g| g.packages.len()).or_else(|| {
                        parse_lockfile_dir_remapped_with_kind_and_options(
                            &lockfile_dir,
                            &lockfile_importer_key,
                            &manifest,
                            lockfile_parse_options,
                            selected_lockfile,
                        )
                        .ok()
                        .map(|(g, _)| g.packages.len())
                    });
                if let Some(n) = lockfile_estimate {
                    p.set_total_floor(n);
                }
                p.set_phase("resolving");
            }
            // Resolve node version + build policy up front so the
            // GVS-prewarm materializer (spawned below the resolver
            // await) can compute the same graph hashes the link phase
            // will. Keeping a single source of truth avoids any
            // subdir-name drift between prewarm and link step 1.
            let node_version_for_prewarm = crate::engines::effective_node_version(
                aube_settings::resolved::node_version(&settings_ctx).as_deref(),
            );
            let build_policy_for_prewarm = std::sync::Arc::new(build_policy.clone());
            // A caller's client for this project (`aube add`'s) already
            // has its connections open.
            let client = match opts.registry_client.take() {
                Some(client) if client.network_mode() == opts.network_mode => client,
                _ => std::sync::Arc::new(make_client(&cwd).with_network_mode(opts.network_mode)),
            };
            // Speculative TLS + TCP + HTTP/2 handshake. Fires while the
            // rest of this function builds the resolver, parses the
            // manifest, and reads the lockfile. By the time the
            // resolver requests its first packument the connection
            // pool is already warm, hiding ~50-150 ms of handshake on
            // cold installs. `AUBE_DISABLE_SPECULATIVE_TLS=1` opts
            // out.
            client.prewarm_connection(|scope| {
                registry_scope_in_use(scope, &manifests, existing_for_resolver)
            });
            let tarball_client = client.clone();

            // Set up streaming resolver with disk-backed packument cache.
            // Resolver options are applied via `configure_resolver` so the
            // `--lockfile-only` short-circuit produces an identical lockfile.
            // `AUBE_CONCURRENCY` is an emergency override for users on slow
            // private registries (Artifactory, Nexus) where the default
            // 128 in-flight tarballs trigger 429/503 throttling. Honored
            // ahead of `network_concurrency_setting` so the env var wins
            // over npmrc + workspace yaml.
            let env_concurrency =
                aube_util::concurrency::parse_concurrency_env().map(|n| n as usize);
            let fetch_network_concurrency = env_concurrency
                .or(network_concurrency_setting)
                .unwrap_or_else(default_streaming_network_concurrency);
            // Channel capacity is decoupled from fetch concurrency: the
            // mpsc just buffers ResolvedPackage handoffs so the BFS
            // never blocks on send() while the fetch coordinator is
            // mid-tarball. Sized to absorb deep-tree bursts without
            // backpressure on graphs into the tens of thousands of
            // packages; fetch parallelism is still gated by
            // `fetch_network_concurrency` downstream.
            let stream_capacity = fetch_network_concurrency.saturating_mul(16).max(1024);
            let (resolver, resolved_rx) =
                aube_resolver::Resolver::with_stream_capacity(client, stream_capacity);
            let pnpmfile_paths = if opts.ignore_pnpmfile {
                Vec::new()
            } else {
                crate::pnpmfile::ordered_paths(
                    crate::pnpmfile::detect_global(&cwd, opts.global_pnpmfile.as_deref())
                        .as_deref(),
                    crate::pnpmfile::detect(
                        &cwd,
                        opts.pnpmfile.as_deref(),
                        ws_config_shared.pnpmfile_path.as_deref(),
                    )
                    .as_deref(),
                )
            };
            // pnpmfile hooks are project code that sees the added
            // packages' manifests, so they run only once `aube add`'s
            // name gate has cleared them.
            if !pnpmfile_paths.is_empty() {
                settle_add_gate(&mut opts.add_gate, &mut opts.osv_cleared).await?;
            }
            super::run_pnpmfile_pre_resolution(&pnpmfile_paths, &cwd, existing_for_resolver)
                .await?;
            control::check_cancelled()?;
            let (read_package_host, read_package_forwarders) =
                match crate::pnpmfile::ReadPackageHostChain::spawn(&pnpmfile_paths, &cwd)
                    .await
                    .wrap_err("failed to start pnpmfile readPackage host")?
                {
                    Some((h, f)) => (Some(h), f),
                    None => (None, Vec::new()),
                };
            let read_package_hook: Option<Box<dyn aube_resolver::ReadPackageHook>> =
                read_package_host.map(|h| Box::new(h) as Box<dyn aube_resolver::ReadPackageHook>);
            let mut resolver = configure_resolver(
                resolver,
                &cwd,
                &manifest,
                ResolverConfigInputs {
                    settings_ctx: &settings_ctx,
                    workspace_config: &ws_config_shared,
                    workspace_catalogs: &workspace_catalogs,
                    minimum_release_age_override: opts.minimum_release_age_override,
                    // Same disambiguation as the `--lockfile-only` path:
                    // `None` only when no lockfile will be written, so
                    // widening to every common platform doesn't happen
                    // just to be discarded.
                    target_lockfile_kind: lockfile_enabled.then_some(write_kind),
                    dependency_policy: dependency_policy.clone(),
                    cache_full_packuments: true,
                    ignore_scripts: opts.ignore_scripts,
                },
                read_package_hook,
            );
            // An `exec:` generator, reached directly or through a catalog,
            // override or local package, is project code too.
            if let Some(gate) = git_prepare_add_gate.clone() {
                resolver = resolver.with_exec_gate(std::sync::Arc::new(move || {
                    let gate = gate.clone();
                    Box::pin(async move { gate.wait_cleared().await.map_err(|e| e.to_string()) })
                }));
            }

            // Spawn the tarball fetch coordinator — it starts fetching as
            // packages arrive from the resolver, overlapping network I/O.
            // Clone the registry client up front so the post-fetch
            // lockfile-write step (below) can still use it to derive
            // tarball URLs when `lockfileIncludeTarballUrl=true` — the
            // `tokio::spawn` below moves one clone into the fetch
            // coordinator's task.
            let post_fetch_client = tarball_client.clone();
            let fetch_store = store.clone();
            let fetch_progress = prog.clone();
            let fetch_project_root = cwd.clone();
            let fetch_local_client = tarball_client.clone();
            let fetch_ignore_scripts = opts.ignore_scripts;
            let fetch_git_prepare_depth = opts.git_prepare_depth;
            let fetch_inherited_build_policy = inherited_build_policy_for_git_prepare.clone();
            let fetch_add_gate = git_prepare_add_gate.clone();
            // The task-local control does not follow `tokio::spawn`, so the
            // streaming loop holds its own handle to the host's verifier.
            let fetch_control = opts.control.clone();
            let fetch_scope_control = opts.control.clone();
            let fetch_verify_integrity =
                verify_store_integrity_setting || fetch_control.has_provenance_verifier();
            let fetch_strict_integrity = strict_store_integrity_setting;
            let fetch_strict_pkg_content_check = strict_store_pkg_content_check_setting;
            let fetch_git_shallow_hosts = resolve_git_shallow_hosts(&settings_ctx);
            // Host-side platform filter for the streaming fetch. The
            // resolver widens its graph filter for aube-lock.yaml so
            // the committed lockfile carries native optionals for every
            // common platform, but that widening mustn't make us
            // download every foreign-platform tarball up front — most
            // of them will disappear when `filter_graph` trims optional
            // edges below, and only a vanishingly rare broken-package
            // shape (required dep with platform constraints) actually
            // needs the fetch. A post-resolve catch-up pass picks up
            // those stragglers from the finalized graph; here we just
            // defer. `filter_graph` keys off the same narrow manifest
            // set, so a deferred package that survives the trim is
            // exactly one the catch-up must fetch.
            let (fetch_sup_os, fetch_sup_cpu, fetch_sup_libc) =
                aube_manifest::effective_supported_architectures(&manifest, &ws_config_shared);
            let fetch_supported_arch = aube_resolver::SupportedArchitectures {
                os: fetch_sup_os,
                cpu: fetch_sup_cpu,
                libc: fetch_sup_libc,
                ..Default::default()
            };
            // Each imported (dep_path, index) feeds the GVS-prewarm
            // materializer running concurrently with the rest of fetch.
            /*
             * Materialize channel sized from the cross run learned
             * recommendation when available, falling back to the
             * static default. Tokio mpsc cap is fixed at
             * construction so the only knob we can turn here is
             * the initial size for this process. Bounds 256 to
             * 16384 cap RAM and floor progress.
             */
            let (materialize_tx, materialize_rx) = materialize_channel();
            // Clone the shared deprecations accumulator into the
            // spawned task. The install command reads it back after
            // `filter_graph` prunes the post-resolve graph.
            // Started before the fetch coordinator so the coordinator can
            // stream the resolver's picks to it: with no prior lockfile
            // every public pick is a new one the OSV gate checks, so the
            // bloom prefetch asks OSV about the filter's hits while the
            // resolver is still running instead of after it.
            let osv_settings = resolve_osv_routing_settings(&cwd);
            let mut bloom_prefetch = super::add_supply_chain::prefetch_fresh_resolution_osv_bloom(
                &cwd,
                opts.network_mode,
                opts.osv_transitive_check,
                osv_settings.advisory_check,
                osv_settings.advisory_check_every_install,
                lockfile_pre_parse.is_none(),
            );
            let osv_resolved_tx = bloom_prefetch
                .as_mut()
                .and_then(|prefetch| prefetch.take_resolved_sender());
            let fetch_deprecations_tx = deprecations.clone();
            let fetch = Box::pin(async move {
                /*
                 * Adaptive tarball concurrency. Loaded from the
                 * cross run persistent store when available so the
                 * limiter starts where a previous run converged
                 * instead of cold ramping from the ceiling. Falls
                 * back to the `networkConcurrency` seed on first ever
                 * run. Floor 4 keeps progress under continuous
                 * 429 / 503. Persisted back at end of fetch phase
                 * so the next invocation benefits.
                 */
                // Honor user-configured `networkConcurrency` (or
                // `AUBE_NETWORK_CONCURRENCY` env override) as the
                // seed. Adaptive grow/shrink still operate around
                // it. Floor 4 keeps progress under continuous
                // throttling regardless of seed.
                let tarball_seed = fetch_network_concurrency.max(4);
                let tarball_max = tarball_seed.max(aube_registry::client::TARBALL_MAX_CONCURRENCY);
                let persistent = aube_util::adaptive::global_persistent_state();
                let semaphore = match persistent.as_ref() {
                    Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
                        state,
                        "tarball:default",
                        tarball_seed,
                        4,
                        tarball_max,
                    ),
                    None => aube_util::adaptive::AdaptiveLimit::new(tarball_seed, 4, tarball_max),
                };
                // Hedged tarball requests take their permits from the
                // same limiter, so duplicates never push past its limit.
                tarball_client.set_hedge_limiter(
                    aube_registry::client::HedgeKind::Tarball,
                    Some(std::sync::Arc::clone(&semaphore)),
                );
                let semaphore_for_persist = std::sync::Arc::clone(&semaphore);
                let persistent_for_save = persistent.clone();
                // Hoist env-driven flags out of the per-tarball loop.
                let streaming_sha512_enabled =
                    aube_util::env::embedder_env("DISABLE_STREAMING_SHA512").is_none();
                let tarball_stream_enabled =
                    aube_util::env::embedder_env("DISABLE_TARBALL_STREAM").is_none();
                // JoinSet over bare Vec<JoinHandle>. If the first
                // fetch errors and we return via `?`, a plain Vec
                // drops the remaining JoinHandles which detaches the
                // tasks. They keep fetching tarballs and writing
                // to the CAS while the CLI has already errored.
                // JoinSet aborts every outstanding task on drop,
                // matches the pattern ensure_dep_scripts uses.
                let mut handles: tokio::task::JoinSet<
                    jdx_err::Result<(String, aube_store::PackageIndex, Option<String>)>,
                > = tokio::task::JoinSet::new();
                let mut indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();
                let mut cached_count = 0usize;
                // Drives the resolving-phase denominator estimate.
                // `received + pkg.pending` is a non-strict lower bound
                // on the final resolved-package count; raising it via
                // `set_total_floor` makes the bar fill as the
                // BFS-frontier high-water mark grows. Tracked locally
                // because the resolver's view is per-send, not a
                // single shared atomic.
                let mut resolved_received: usize = 0;

                let mut resolved_rx = fetch::StreamingFetchQueue::new(resolved_rx);
                let allow_store_lookahead = !fetch_control.has_provenance_verifier();
                while let Some((pkg, verified_index)) = resolved_rx
                    .next(&fetch_store, &fetch_supported_arch, allow_store_lookahead)
                    .await?
                {
                    if let Some(tx) = osv_resolved_tx.as_ref()
                        && pkg.local_source.is_none()
                    {
                        let name = pkg.alias_of.as_ref().unwrap_or(&pkg.name);
                        // A full channel, or a prefetch that stopped
                        // listening (a failed bloom refresh), drops the
                        // pair; the gate checks the whole graph anyway.
                        let _ = tx.try_send((name.clone(), pkg.version.clone()));
                    }
                    if let Some(ref msg) = pkg.deprecated {
                        fetch_deprecations_tx.lock().unwrap().push(
                            crate::deprecations::DeprecationRecord {
                                name: pkg.name.clone(),
                                version: pkg.version.clone(),
                                dep_path: pkg.dep_path.clone(),
                                message: msg.clone(),
                            },
                        );
                    }
                    // Each resolved package bumps the overall denominator by
                    // one. Cached packages are immediately credited against
                    // the numerator; missing ones get a transient child row.
                    //
                    // Bumping the denominator *before* the platform-deferred
                    // skip below is intentional: the catch-up pass (after
                    // `filter_graph`) credits surviving deferred packages
                    // against the numerator, and skipping the increment
                    // here would let the numerator overrun the denominator
                    // (the historical "2/1 packages" display bug). The
                    // overcount on dropped optionals is reconciled by a
                    // single `set_total(graph.packages.len())` after
                    // `filter_graph` runs.
                    resolved_received += 1;
                    if let Some(p) = fetch_progress.as_ref() {
                        p.inc_total(1);
                        // Raise the resolving-phase denominator floor
                        // toward the resolver's current frontier so
                        // the bar fills against a meaningful target
                        // instead of an empty placeholder. Stamping
                        // the frontier on each `ResolvedPackage`
                        // keeps the protocol shape unchanged.
                        p.set_total_floor(resolved_received + pkg.pending);
                        if let Some(sz) = pkg.unpacked_size {
                            p.inc_estimated_bytes(&pkg.dep_path, sz);
                        }
                    }

                    // Defer platform-mismatched registry packages to
                    // the post-filter_graph catch-up pass: almost all
                    // of them are optional natives that `filter_graph`
                    // is about to drop, so fetching up front would just
                    // waste bandwidth. Local `file:`/`link:` deps
                    // always fetch here — they carry empty platform
                    // arrays and `is_supported` treats them as
                    // unconstrained.
                    if pkg.local_source.is_none()
                        && !aube_resolver::is_supported(
                            &pkg.os,
                            &pkg.cpu,
                            &pkg.libc,
                            &fetch_supported_arch,
                        )
                    {
                        tracing::debug!(
                            "deferring tarball fetch for {}@{}: platform mismatch (catch-up will cover survivors)",
                            pkg.name,
                            pkg.version
                        );
                        continue;
                    }

                    // Local (`file:` / `link:`) deps materialize from
                    // disk, not the registry — short-circuit the
                    // tarball pipeline.
                    if let Some(ref local) = pkg.local_source {
                        match import_local_source(
                            &fetch_store,
                            &fetch_project_root,
                            local,
                            Some(&fetch_local_client),
                            fetch_ignore_scripts,
                            fetch_git_prepare_depth,
                            fetch_inherited_build_policy.clone(),
                            fetch_add_gate.as_ref(),
                            &fetch_git_shallow_hosts,
                            &pkg.name,
                            &pkg.version,
                        )
                        .await
                        {
                            Ok(Some(index)) => {
                                // Send failure means the materializer
                                // task died. Bail now instead of
                                // continuing to import tarballs into a
                                // half-wired virtual store.
                                materialize_tx
                                    .send((pkg.dep_path.clone(), index.clone()))
                                    .await
                                    .map_err(|_| {
                                        err!("materializer task exited before fetch finished")
                                    })?;
                                indices.insert(pkg.dep_path, index);
                                cached_count += 1;
                                if let Some(p) = fetch_progress.as_ref() {
                                    p.inc_reused(1);
                                }
                            }
                            Ok(None) => {
                                if let Some(p) = fetch_progress.as_ref() {
                                    p.inc_reused(1);
                                }
                            }
                            Err(e) => return Err(e),
                        }
                        continue;
                    }

                    // Registry packages go past the host's provenance
                    // verifier before anything is loaded or downloaded.
                    fetch_control
                        .verify_provenance(vec![control::InstallProvenanceSubject::registry(
                            pkg.registry_name(),
                            &pkg.version,
                            pkg.integrity.as_deref(),
                        )])
                        .await?;

                    // Check index cache first. `registry_name()` is
                    // the real package name on the registry — equal
                    // to `name` for the common case, and the alias's
                    // real target for npm-alias entries (where the
                    // alias-qualified name would miss the cache and
                    // later 404 the tarball fetch). Integrity is part
                    // of the cache key so a github-sourced tarball
                    // under the same (name, version) can't return the
                    // registry-cached file list.
                    //
                    // `_verified`: see the matching call in
                    // `fetch_packages_with_root` for the full
                    // rationale — short version, a stat-per-file cache
                    // check is cheap, and dropping a stale index
                    // here re-fetches the tarball cleanly instead of
                    // letting the materializer die later with
                    // `ERR_AUBE_MISSING_STORE_FILE`.
                    let pkg_registry_name = pkg.registry_name().to_string();
                    let index = match verified_index {
                        fetch::StreamingIndex::Unchecked => fetch_store.load_index_verified(
                            &pkg_registry_name,
                            &pkg.version,
                            pkg.integrity.as_deref(),
                        ),
                        fetch::StreamingIndex::Checked(index) => index,
                    };
                    if let Some(index) = index {
                        materialize_tx
                            .send((pkg.dep_path.clone(), index.clone()))
                            .await
                            .map_err(|_| err!("materializer task exited before fetch finished"))?;
                        indices.insert(pkg.dep_path, index);
                        cached_count += 1;
                        if let Some(p) = fetch_progress.as_ref() {
                            p.inc_reused(1);
                        }
                        continue;
                    }

                    let sem = semaphore.clone();
                    let store = fetch_store.clone();
                    let client = tarball_client.clone();
                    let row = fetch_progress
                        .as_ref()
                        .map(|p| p.start_fetch(&pkg.name, &pkg.version));
                    let bytes_progress = fetch_progress.clone();

                    handles.spawn(crate::dep_chain::scope_current(async move {
                        let _row = row;
                        let _diag_tar = aube_util::diag::Span::new(aube_util::diag::Category::Fetch, "tarball")
                            .with_meta_fn(|| format!(r#"{{"name":{},"version":{}}}"#,
                                aube_util::diag::jstr(&pkg.name), aube_util::diag::jstr(&pkg.version)));
                        let _diag_tar_inflight = aube_util::diag::inflight(aube_util::diag::Slot::Tar);
                        let permit_wait = std::time::Instant::now();
                        let permit = sem.acquire().await;
                        let permit_wait_ms = permit_wait.elapsed();
                        let pkg_id_for_diag = format!("{}@{}", pkg.name, pkg.version);
                        if permit_wait_ms.as_millis() > 1 {
                            aube_util::diag::event_lazy(aube_util::diag::Category::Fetch, "tarball_permit_wait", permit_wait_ms, || format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(&pkg.name)));
                        }
                        aube_util::diag::attribute_wait(
                            aube_util::diag::Slot::Tar,
                            &pkg_id_for_diag,
                            permit_wait_ms,
                        );
                        let _tar_holder = aube_util::diag::register_holder(
                            aube_util::diag::Slot::Tar,
                            &pkg_id_for_diag,
                        );
                        let url = pkg.tarball_url.clone().unwrap_or_else(|| {
                            client.tarball_url(&pkg_registry_name, &pkg.version)
                        });

                        tracing::trace!("Fetching {}@{}", pkg.name, pkg.version);

                        let pkg_display_name = pkg.name.clone();
                        let pkg_version = pkg.version.clone();
                        let dep_path = pkg.dep_path.clone();
                        let integrity = pkg.integrity.clone();

                        let stream_eligible = tarball_stream_enabled
                            && integrity
                                .as_deref()
                                .is_none_or(|s| s.starts_with("sha512-"));
                        aube_util::diag::instant_lazy(aube_util::diag::Category::Fetch, "tarball_path", || format!(r#"{{"streaming":{},"name":{}}}"#, stream_eligible, aube_util::diag::jstr(&pkg.name)));
                        let mut stream_throttled = false;
                        // Set when the stream broke and the buffered fetch below replaces it.
                        let mut refetch = false;
                        if stream_eligible {
                            let streamed = crate::commands::install::lifecycle::fetch_and_import_tarball_streaming(
                                &client,
                                &store,
                                &url,
                                &pkg_display_name,
                                &pkg_registry_name,
                                &pkg_version,
                                integrity.as_deref(),
                                fetch_verify_integrity,
                                fetch_strict_integrity,
                                fetch_strict_pkg_content_check,
                            )
                            .await;
                            match streamed {
                                Ok((index, bytes_len, computed_integrity)) => {
                                    permit.record_success();
                                    if let Some(p) = bytes_progress.as_ref() {
                                        p.inc_downloaded_bytes(bytes_len);
                                    }
                                    return Ok::<_, jdx_err::Report>((
                                        dep_path,
                                        index,
                                        computed_integrity,
                                    ));
                                }
                                // A body that broke mid-stream is refetched whole
                                // by the buffered path below, which retries with
                                // backoff.
                                Err(e)
                                    if crate::commands::install::lifecycle::retry_stream_via_buffered_fetch(
                                        &client,
                                        &e,
                                        &pkg_display_name,
                                        &pkg_version,
                                    )
                                    .await =>
                                {
                                    stream_throttled = e.is_throttle;
                                    refetch = true;
                                }
                                Err(e) => {
                                    if e.is_throttle {
                                        permit.record_throttle();
                                    } else {
                                        permit.record_cancelled();
                                    }
                                    return Err(e.into());
                                }
                            }
                        }

                        let fetch_outcome = if streaming_sha512_enabled {
                            client
                                .fetch_tarball_bytes_streaming_sha512(&url, refetch)
                                .await
                                .map(|(b, d)| (b, Some(d)))
                                .map_err(|e| {
                                    let throttled = e.is_throttle();
                                    (
                                        err!("failed to fetch {}@{}: {e}{}",
                                            pkg.name,
                                            pkg.version,
                                            crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)),
                                        throttled,
                                    )
                                })
                        } else {
                            client.fetch_tarball_bytes(&url, refetch).await.map(|b| (b, None)).map_err(|e| {
                                let throttled = e.is_throttle();
                                (
                                    err!("failed to fetch {}@{}: {e}{}",
                                        pkg.name,
                                        pkg.version,
                                        crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)),
                                    throttled,
                                )
                            })
                        };
                        let (bytes, streamed_digest) = match fetch_outcome {
                            Ok(v) => {
                                if stream_throttled {
                                    permit.record_throttle();
                                } else {
                                    permit.record_success();
                                }
                                v
                            }
                            Err((report, throttled)) => {
                                if stream_throttled || throttled {
                                    permit.record_throttle();
                                } else {
                                    permit.record_cancelled();
                                }
                                return Err(report);
                            }
                        };
                        if let Some(p) = bytes_progress.as_ref() {
                            p.inc_downloaded_bytes(bytes.len() as u64);
                        }

                        let computed_integrity = integrity
                            .is_none()
                            .then(|| match streamed_digest.as_ref() {
                                Some(digest) => aube_store::sha512_integrity_from_digest(digest),
                                None => aube_store::sha512_integrity(&bytes),
                            });
                        let (index, _) = run_import_on_blocking(
                            store.clone(),
                            bytes,
                            streamed_digest,
                            pkg_display_name.clone(),
                            pkg_registry_name.clone(),
                            pkg_version.clone(),
                            integrity.clone(),
                            fetch_verify_integrity,
                            fetch_strict_integrity,
                            fetch_strict_pkg_content_check,
                        )
                        .await?;
                        if let Some(integrity) = computed_integrity.as_deref()
                            && let Err(e) =
                                store.save_index(&pkg_registry_name, &pkg_version, Some(integrity), &index)
                        {
                            tracing::warn!(
                                code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
                                "Failed to cache index for {}@{} with computed integrity: {e}",
                                pkg_display_name,
                                pkg_version
                            );
                        }

                        Ok::<_, jdx_err::Report>((dep_path, index, computed_integrity))
                    }));
                }
                // Resolution is over; let the OSV prefetch finish its queries.
                drop(osv_resolved_tx);

                // Collect all fetch results via JoinSet. Drop on
                // error aborts outstanding siblings.
                let fetch_count = handles.len();
                let mut computed_integrities: BTreeMap<String, String> = BTreeMap::new();
                while let Some(joined) = handles.join_next().await {
                    let (dep_path, index, computed_integrity) = joined??;
                    materialize_tx
                        .send((dep_path.clone(), index.clone()))
                        .await
                        .map_err(|_| err!("materializer task exited before fetch finished"))?;
                    if let Some(integrity) = computed_integrity {
                        computed_integrities
                            .insert(strip_peer_context_suffix(&dep_path).to_owned(), integrity);
                    }
                    indices.insert(dep_path, index);
                }
                // Explicitly drop the materialize sender so the
                // materializer consumer sees the channel close and
                // exits its receive loop.
                drop(materialize_tx);
                if let Some(state) = persistent_for_save.as_ref() {
                    semaphore_for_persist.persist(state, "tarball:default");
                }
                Ok::<_, jdx_err::Report>((indices, cached_count, fetch_count, computed_integrities))
            });
            let fetch = crate::dep_chain::scope_current(fetch);
            let fetch = crate::runtime::scope_current(fetch);
            let fetch = aube_scripts::scope_current(fetch);
            let fetch = control::scope(fetch_scope_control, fetch);
            let fetch_handle = tokio::spawn(fetch);

            // Run resolution (this streams packages to the fetch coordinator).
            // `existing_for_resolver` is `Some` when Fix / Prefer parsed a
            // lockfile cleanly; the resolver reuses already-pinned versions
            // for unchanged specs and only re-resolves entries whose spec
            // drifted. `No` mode (`--no-frozen-lockfile`) intentionally
            // stays at `None` so the user gets the fresh resolve they
            // asked for.
            aube_util::diag::instant(aube_util::diag::Category::Install, "resolve_begin", None);
            let _diag_resolve =
                aube_util::diag::Span::new(aube_util::diag::Category::Install, "phase_resolve");
            let resolve_result = if has_workspace {
                resolver
                    .resolve_workspace(&manifests, existing_for_resolver, &ws_package_versions)
                    .await
            } else {
                resolver.resolve(&manifest, existing_for_resolver).await
            }
            .map_err(jdx_err::Report::diagnostic)
            .wrap_err("failed to resolve dependencies");

            if resolve_result.is_err() {
                fetch_handle.abort();
                return resolve_result.map(|_| unreachable!());
            }
            let mut graph = resolve_result.unwrap();
            // Snapshot per-direct-dep packument facts before dropping the
            // resolver — its `cache` field owns the only copy and the
            // install summary printer runs much later, well after the
            // channel-closing drop below.
            direct_dep_info = resolver.direct_dep_info(&graph);
            // Drop the resolver to close the channel, signaling the fetch
            // coordinator to finish, then drain the readPackage stderr
            // forwarders so every `ctx.log` record from resolve flushes
            // to stdout before afterAllResolved emits its own pnpm:hook
            // records. Doing this in the order drop → drain → hook keeps
            // resolve-time logs strictly ahead of afterAllResolved-time
            // logs in the ndjson stream.
            drop(resolver);
            crate::pnpmfile::ReadPackageHostChain::drain_forwarders(read_package_forwarders).await;
            crate::pnpmfile::run_after_all_resolved_chain(&pnpmfile_paths, &cwd, &mut graph)
                .await?;
            // Overlay per-package metadata the resolver can't recover
            // from abbreviated (corgi) packuments — `license`,
            // `funding_url`, bun's `configVersion` — from the
            // existing lockfile when one was on disk. Without this,
            // `aube install --no-frozen-lockfile` drops those fields
            // on every re-resolve even though the resolved versions
            // didn't change, which churns the lockfile diff against
            // formats (npm, bun) that preserve them.
            // Reuse the pre-parsed lockfile when the resolver already
            // loaded it for seeding (Fix/Prefer modes). Skips a second
            // YAML parse pass over the same 5-50 KB file.
            if let Some(prior) = lockfile_pre_parse.as_ref() {
                graph.overlay_metadata_from(&prior.graph);
            } else if let Ok(prior) = load_lockfile(
                &lockfile_dir,
                &lockfile_importer_key,
                &manifest,
                lockfile_parse_options,
                selected_lockfile,
                per_project_lockfiles,
            ) {
                graph.overlay_metadata_from(&prior.graph);
            }
            // A pnpm-format lockfile's patchedDependencies block describes the
            // resolution that produced that lockfile; it is not authoritative
            // after manifest/workspace drift forced a fresh resolve. Replace
            // the metadata overlaid above with the current declarations so a
            // deleted patch from the stale lockfile is neither read during
            // materialization nor written back. Values are content hashes
            // computed against the project root; the linker never reads them
            // as paths because every key is also a current declaration.
            if matches!(
                write_kind,
                aube_lockfile::LockfileKind::Pnpm | aube_lockfile::LockfileKind::Aube
            ) {
                graph.patched_dependencies = crate::patches::read_patched_dependency_hashes(&cwd)?;
            }
            tracing::debug!("Resolved {} packages", graph.packages.len());
            // Seed the chain index for diagnostic enrichment. Any
            // post-resolver error wrapping `(name, version)` via
            // `crate::dep_chain::format_chain_for` now sees a
            // chain back to the importer.
            crate::dep_chain::set_active(&graph);
            aube_registry::slow_metadata::flush_summary();

            // Post-resolve OSV `MAL-*` routing — no-lockfile /
            // re-resolve branch. The lockfile-found branch has the
            // parallel call before its own fetch so both paths
            // run through the same router. See
            // `add_supply_chain::run_post_resolve_osv_routing` for
            // the decision table. Built here but awaited once the
            // virtual store materializer is running, so the live
            // OSV round trip overlaps with materializing instead of
            // delaying it. The verdict still lands before the
            // lockfile is written, anything is linked into
            // node_modules, or any script runs. With a pluggable
            // scanner configured it is awaited first, so a
            // confirmed-malicious advisory aborts without spawning
            // the scanner.
            let prior_lockfile = lockfile_pre_parse.as_ref().map(|l| &l.graph);
            let fresh_resolution =
                super::add_supply_chain::lockfile_has_new_picks(&cwd, prior_lockfile, &graph);
            // Bun-compatible security scanner runs against the
            // *resolved* graph — full transitive set with concrete
            // versions, matching Bun's contract. Fires before fetch
            // so a `fatal` advisory aborts without wasting bandwidth
            // on tarball downloads. Fail-closed on any subprocess
            // failure (see `commands::security_scanner`); empty
            // `securityScanner` (the default) short-circuits to a
            // no-op without spawning `node`.
            let scanner = super::with_settings_ctx(&cwd, aube_settings::resolved::security_scanner);
            // `aube add`'s check of only the newly added packages runs
            // in its own task, with its wait capped, so the round trip
            // overlaps fetch and linking. Not with a scanner, which
            // must see the full OSV verdict first.
            let mut pending_osv = if scanner.is_empty() {
                super::add_supply_chain::start_new_picks_osv_check(
                    &cwd,
                    &graph,
                    fresh_resolution,
                    opts.osv_transitive_check,
                    new_picks_live_scope(&opts, prior_lockfile),
                    osv_settings.advisory_check,
                    osv_settings.advisory_check_every_install,
                )
            } else {
                None
            };
            // `aube add`'s name gate joins that verdict, so it too can
            // land as late as linking. Every other route waits for it
            // here, before the scanner, the prewarm, and the full OSV
            // check that then uses what it really cleared.
            if let Some(add_gate) = opts.add_gate.take() {
                match pending_osv.as_mut() {
                    Some(pending) => pending.wait_for_add_gate(add_gate),
                    None => match add_gate.wait().await {
                        Ok(cleared) => opts.osv_cleared = cleared,
                        Err(refusal) => {
                            fetch_handle.abort();
                            return Err(refusal);
                        }
                    },
                }
            }
            let live_scope = new_picks_live_scope(&opts, prior_lockfile);
            let osv_gate = pending_osv.is_none().then(|| {
                super::add_supply_chain::run_post_resolve_osv_routing(
                    &cwd,
                    &graph,
                    fresh_resolution,
                    opts.osv_transitive_check,
                    live_scope,
                    osv_settings.advisory_check,
                    osv_settings.advisory_check_on_install,
                    osv_settings.advisory_bloom_check,
                    osv_settings.advisory_check_every_install,
                    // A scanner is started only after the OSV verdict,
                    // so a slow OSV answer must not let it run first.
                    scanner.is_empty(),
                )
            });
            // Waiting on the verdict until linking is safe only when
            // nothing before that point is visible: an isolated tree
            // (whose publish gate holds its links), the lockfile write
            // overlapped (so it can be held), and no catalog cleanup
            // rewriting the workspace file.
            //
            // The prewarm and the link both place virtual-store entries
            // before the verdict, and an entry can make an old dangling
            // link resolve. A refusal removes every entry that appeared
            // since this snapshot, which is safe only inside this
            // project's modules dir, where the project lock keeps other
            // installs from adding any.
            _deferred_osv_rollback = pending_osv.as_ref().and_then(|pending| {
                sweep::deferred_rollback_stays_in_project(&aube_dir, &cwd.join(&modules_dir_name))
                    .then(|| {
                        sweep::DeferredOsvRollback::snapshot(&aube_dir, pending.cleared_flag())
                    })
                    .flatten()
            });
            if _deferred_osv_rollback.is_some()
                && deferred_osv_overlaps_link(&settings_ctx, lockfile_enabled)?
            {
                deferred_osv = pending_osv.take();
            }
            // With nothing to take back, the verdict lands before the
            // prewarm places anything.
            if _deferred_osv_rollback.is_none()
                && let Some(pending) = pending_osv.take()
                && let Err(error) = pending
                    .verdict()
                    .await
                    .and_then(|()| control::check_cancelled())
            {
                fetch_handle.abort();
                return Err(error);
            }
            let osv_gate = if scanner.is_empty() {
                osv_gate
            } else {
                // The block moves the Option whether or not it holds a
                // future, so its borrow of `graph` ends here.
                if let Some(osv_gate) = { osv_gate } {
                    osv_gate.await?;
                }
                control::check_cancelled()?;
                None
            };
            if !scanner.is_empty() {
                let scanner_packages =
                    super::security_scanner::resolved_packages_for_scanner(&graph);
                super::security_scanner::run_scanner(&scanner, &cwd, &scanner_packages).await?;
            }

            control::check_cancelled()?;
            if let Some(p) = prog_ref {
                p.set_phase("fetching");
            }
            tracing::debug!("phase:resolve (fresh) {:.1?}", phase_start.elapsed());
            phase_timings.record("resolve", phase_start.elapsed());
            drop(_diag_resolve);
            aube_util::diag::instant(aube_util::diag::Category::Install, "resolve_end", None);

            // fetch_handle streams imported (dep_path, index) tuples
            // into the materializer, which reflinks each into
            // ~/.cache/aube/virtual-store. Used to run serially after
            // fetch as link step 1. Now overlaps with in-flight
            // downloads and post-resolve bookkeeping. Link step 1
            // below hits pkg_nm_dir.exists() fast path and only writes
            // the per-project .aube/<dep_path> symlink.
            let materialize_phase_start = std::time::Instant::now();
            let materialize_graph_arc = std::sync::Arc::new(
                filter_graph_for_install(
                    &cwd,
                    &workspace_packages,
                    &graph,
                    &opts,
                    has_workspace && !link_all_workspace_importers,
                    false,
                )?
                .into_owned(),
            );
            let materialize_strategy = resolve_link_strategy(&cwd, &settings_ctx, planned_gvs)?;
            let (materialize_patches, materialize_patch_hashes) =
                crate::patches::load_patches_for_linker(&cwd, &graph.patched_dependencies)?;
            // Shared with the catch-up fetch below, which needs it to
            // classify already-linked packages the same way the linker
            // will.
            let materialize_virtual_store_plan = plan_virtual_store(VirtualStorePlanInputs {
                cwd: &cwd,
                aube_dir: &aube_dir,
                reuse_existing_entries: !explicit_store_dir_override,
                graph: &materialize_graph_arc,
                store: &store,
                link_strategy: materialize_strategy,
                virtual_store_dir_max_length,
                use_global_virtual_store_override,
                patch_hashes: materialize_patch_hashes,
                node_version: node_version_for_prewarm.clone(),
                build_policy: build_policy_for_prewarm.clone(),
                trust_shared_entries: trust_shared_entries_setting,
                require_shared_manifest: engine_strict,
            })
            .await?;
            engines_virtual_store_plan = Some(materialize_virtual_store_plan.clone());
            let materialize_inputs = GvsPrewarmInputs {
                graph: materialize_graph_arc.clone(),
                store: store.clone(),
                cwd: cwd.clone(),
                workspace_dirs: ws_dirs.clone(),
                virtual_store_dir_max_length,
                link_strategy: materialize_strategy,
                link_concurrency: link_concurrency_setting,
                patches: materialize_patches,
                use_global_virtual_store_override,
                virtual_store_plan: materialize_virtual_store_plan.clone(),
                invalidate_changed_subtrees,
            };
            aube_util::diag::instant(
                aube_util::diag::Category::Install,
                "materialize_spawn",
                None,
            );
            let materialize_handle = spawn_gvs_prewarm(materialize_inputs, materialize_rx);

            // The deferred OSV verdict. Fetch and materialize keep
            // running in their own tasks while it waits on the network.
            // Rebinding inside a block drops the Option here, so the
            // future's borrow of `graph` ends before it is mutated below.
            let osv_verdict = {
                let osv_gate = osv_gate;
                match (osv_gate, pending_osv) {
                    (Some(osv_gate), _) => osv_gate.await,
                    (None, Some(pending)) => pending.verdict().await,
                    (None, None) => Ok(()),
                }
            };
            if let Err(error) = osv_verdict.and_then(|()| control::check_cancelled()) {
                // Aborting the fetch drops its sender, so the
                // materializer finishes what it already received and
                // returns. Awaiting it, rather than aborting it, keeps
                // its link workers from outliving the install's locks.
                fetch_handle.abort();
                let _ = materialize_handle.await;
                return Err(error);
            }
            drop(bloom_prefetch);

            // On fetch err, await the materializer (don't abort): the
            // failing fetch task drops its `tx`, so the materializer's
            // `rx` closes and it exits naturally. Awaiting first lets a
            // real materializer error (the likely root cause of a
            // generic "materializer task exited..." fetch err) surface
            // instead.
            let _diag_fetch_wait =
                aube_util::diag::Span::new(aube_util::diag::Category::Install, "phase_fetch_await");
            let fetch_phase_start = std::time::Instant::now();
            let fetch_result = match fetch_handle.await? {
                Ok(v) => v,
                Err(e) => {
                    return Err(combine_install_pipeline_errors(materialize_handle, e).await);
                }
            };
            let (canonical_indices, mut cached, mut fetched, computed_integrities) = fetch_result;
            tracing::debug!(
                "phase:fetch {:.1?} ({fetched} packages, {cached} cached)",
                fetch_phase_start.elapsed()
            );
            phase_timings.record("fetch", fetch_phase_start.elapsed());
            drop(_diag_fetch_wait);
            aube_util::diag::instant(aube_util::diag::Category::Install, "fetch_await_end", None);
            // Drain the materializer; its stats get rolled into the
            // final link stats below. Errors abort the install just like
            // a failing link phase would.
            let _diag_mat_wait = aube_util::diag::Span::new(
                aube_util::diag::Category::Install,
                "phase_materialize_await",
            );
            let materialize::PrewarmOutcome {
                stats: prewarm_stats,
                graph_hashes: prewarm_hashes_from_task,
                placed,
            } = materialize_handle.await??;
            prewarm_placed = prewarm_hashes_from_task
                .clone()
                .map(|hashes| (hashes, placed));
            drop(_diag_mat_wait);
            aube_util::diag::instant(
                aube_util::diag::Category::Install,
                "materialize_await_end",
                None,
            );
            prewarm_graph_hashes = prewarm_hashes_from_task;
            tracing::debug!(
                "phase:prewarm-gvs {:.1?} ({} packages, {} files)",
                materialize_phase_start.elapsed(),
                prewarm_stats.packages_linked,
                prewarm_stats.files_linked,
            );
            phase_timings.record("prewarm_gvs", materialize_phase_start.elapsed());

            // The fetch coordinator streamed `ResolvedPackage`s from the
            // resolver's *first pass*, which uses canonical `name@version`
            // dep_paths. After the resolver's peer-context post-pass, the
            // graph has contextualized dep_paths — same underlying files,
            // but the indices map needs to be re-keyed to match so the
            // linker can find each variant by the dep_path on its
            // `LockedPackage`. Multiple contextualized variants of the
            // same canonical package share a single set of files, so
            // only additional placements need to clone the PackageIndex.
            let mut indices = remap_indices_to_contextualized(canonical_indices, &graph);
            apply_computed_integrities(&mut graph, &computed_integrities);

            // Write the lockfile in whatever format the project was already
            // using, or the configured creation default when none existed.
            // Skipped entirely when `lockfile=false`.
            if lockfile_enabled {
                // When `lockfileIncludeTarballUrl=true`, record the
                // registry tarball URL on every registry-sourced
                // package so the writer can embed it in
                // `resolution.tarball:`. The client's `tarball_url`
                // helper honors per-scope registry overrides read
                // from `.npmrc`, so a `@mycorp:registry=...` override
                // still routes scoped packages through the right host.
                // Non-registry packages (local_source Some) already
                // carry their own URL and are left alone.
                if let Some(format) = lockfile_settings.pnpm_lockfile_format {
                    graph.settings.pnpm_lockfile_format = Some(format);
                }
                if lockfile_include_tarball_url {
                    graph.settings.lockfile_include_tarball_url = true;
                    for pkg in graph.packages.values_mut() {
                        if pkg.local_source.is_some() {
                            continue;
                        }
                        // Preserve any URL already present — the npm
                        // lockfile reader stashes the `resolved:` URL
                        // for aliased entries at parse time because
                        // `(alias, version)` doesn't resolve against
                        // the registry.
                        if pkg.tarball_url.is_none() {
                            pkg.tarball_url = Some(
                                post_fetch_client.tarball_url(pkg.registry_name(), &pkg.version),
                            );
                        }
                    }
                }
                // Record/refresh the devEngines runtime pin before the
                // graph hits disk (pnpm 10.14+ parity).
                crate::runtime::refresh_lockfile_pin(
                    &mut graph,
                    &manifest,
                    crate::runtime::RuntimeSettings::from_ctx(&settings_ctx),
                    write_kind,
                )
                .await?;
                // Record pnpm's config checksums (pnpm-lock.yaml only) so
                // the written lockfile carries the same drift markers pnpm
                // would. Resolve the local pnpmfile here where `opts` /
                // `ws_config_shared` live; the helper skips non-pnpm formats.
                let local_pnpmfile = if opts.ignore_pnpmfile {
                    None
                } else {
                    crate::pnpmfile::detect(
                        &cwd,
                        opts.pnpmfile.as_deref(),
                        ws_config_shared.pnpmfile_path.as_deref(),
                    )
                };
                settings::stamp_pnpm_config_checksums(
                    &mut graph,
                    write_kind,
                    &manifest,
                    &settings_ctx,
                    local_pnpmfile.as_deref(),
                )
                .await;
                // Annotate the full (pre-host-filter) graph with pnpm-parity
                // snapshot metadata (`optional: true`, `transitivePeerDependencies`)
                // before the write and before the host-only `filter_graph` below.
                crate::commands::prepare_resolved_graph_for_lockfile_write(&mut graph);
                // The serialize + reformat + atomic write is the slowest
                // serial span before the linker (10-55 ms on large trees).
                // When the overlap is on, hand it a clone of the prepared
                // graph and run it on a blocking thread so it overlaps
                // `filter_graph` + the link phase; the handle is joined
                // before `run_finalize_phase`.
                // `AUBE_DISABLE_LOCKFILE_WRITE_OVERLAP=1` reverts to the
                // inline serial write — byte-identical output, same error
                // point, and no graph clone (exactly the pre-overlap cost).
                if lockfile_write_overlap::overlap_enabled() {
                    let write_inputs = lockfile_write_overlap::LockfileWriteInputs {
                        graph: graph.clone(),
                        manifest: manifest.clone(),
                        manifests: manifests.clone(),
                        lockfile_dir: lockfile_dir.clone(),
                        lockfile_importer_key: lockfile_importer_key.clone(),
                        cwd: cwd.clone(),
                        write_kind,
                        shared_workspace_lockfile,
                        has_workspace,
                        per_project_write_selection: per_project_write_selection.clone(),
                        hidden_lockfile: hidden_lockfile_path.clone(),
                        gate: deferred_osv.is_some().then(|| {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            lockfile_write_gate = Some(tx);
                            rx
                        }),
                    };
                    lockfile_write_handle = Some(lockfile_write_overlap::spawn(write_inputs));
                } else {
                    // Killswitch-disabled inline write: borrow the call-site
                    // values directly (no graph clone — exactly the pre-overlap
                    // cost), same error point.
                    lockfile_write_overlap::write_one(
                        &graph,
                        &manifest,
                        &manifests,
                        &lockfile_dir,
                        &lockfile_importer_key,
                        &cwd,
                        write_kind,
                        shared_workspace_lockfile,
                        has_workspace,
                        per_project_write_selection.as_ref(),
                        hidden_lockfile_path.as_deref(),
                    )?;
                }
            } else {
                tracing::debug!("lockfile=false: skipping lockfile write");
            }
            let mut lockfile_graph_for_integrity_rewrite = lockfile_enabled.then(|| graph.clone());

            // Trim the in-memory graph down to host-installable optionals
            // before it reaches the linker. When the resolver widened its
            // platform filter for aube-lock.yaml, the graph (and now the
            // lockfile) carries native packages for every major platform;
            // `node_modules` must still only get the host's. Mirrors the
            // filter pass the lockfile-happy branch above runs against a
            // parsed lockfile. A no-op when the manifest didn't trigger
            // widening (graph was already host-only).
            let (sup_os, sup_cpu, sup_libc) =
                aube_manifest::effective_supported_architectures(&manifest, &ws_config_shared);
            let install_supported_architectures = aube_resolver::SupportedArchitectures {
                os: sup_os,
                cpu: sup_cpu,
                libc: sup_libc,
                ..Default::default()
            };
            let install_ignored_optional = aube_manifest::effective_ignored_optional_dependencies(
                &manifest,
                &ws_config_shared,
            );
            aube_resolver::platform::filter_graph(
                &mut graph,
                &install_supported_architectures,
                &install_ignored_optional,
            );

            // Platform pruning can remove an edge while keeping its target
            // via another importer. Recompute the final selection on this
            // surviving graph rather than reusing the prewarm closure.
            prewarm_project_local_dep_paths = None;

            // Reconcile the progress denominator and the running
            // estimated-download total. The streaming pass bumped
            // `inc_total` once per *resolved* package and recorded
            // each `unpacked_size`; `filter_graph` just dropped the
            // platform-mismatched optionals, so both totals overcount
            // by the culled entries (the historical "stays at 90%"
            // and over-inflated `~X MB` segments). Resetting against
            // the surviving graph produces a stable cur/total ratio
            // and a size estimate that reflects only what will
            // actually install.
            if let Some(p) = prog_ref {
                p.set_total(graph.packages.len());
                p.reconcile_estimated_bytes(graph.packages.keys());
            }

            // Catch-up fetch: the streaming coordinator deferred
            // platform-mismatched registry tarballs on the assumption
            // `filter_graph` would drop them. Anything still in
            // `graph.packages` without a store index is a survivor
            // (i.e. reached via a non-optional edge) and needs its
            // tarball before the linker runs. In practice this set is
            // usually empty: platform-constrained packages are almost
            // always `optionalDependencies`, and `filter_graph` culls
            // those. The rare non-empty case is a broken package that
            // declares `os`/`cpu` without marking itself optional — we
            // still install it with a warning, matching pnpm's
            // `packageIsInstallable` behavior.
            let missing_packages: BTreeMap<String, aube_lockfile::LockedPackage> = graph
                .packages
                .iter()
                // Only non-local registry tarballs are ever deferred by
                // the streaming platform-skip above (it fires solely for
                // `local_source.is_none()`), so the catch-up must scope to
                // those. Local `file:`/`link:` deps already ran their
                // `import_local_source` + `inc_reused` up front; link-only
                // deps legitimately leave no `indices` entry, so a plain
                // `!indices.contains_key` filter would re-import them and
                // double-credit `reused` (reused > resolved →
                // WARN_AUBE_PROGRESS_OVERFLOW).
                .filter(|(dep_path, pkg)| {
                    !indices.contains_key(*dep_path) && pkg.local_source.is_none()
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            // The catch-up rewrite below joins the held lockfile write,
            // so the deferred verdict has to land first. Nothing is linked
            // yet, and dropping `_deferred_osv_rollback` after a refusal
            // takes back any entry prewarm added, so `node_modules` stays
            // as it was.
            if !missing_packages.is_empty()
                && let Some(pending) = deferred_osv.take()
            {
                let verdict = pending
                    .verdict()
                    .await
                    .and_then(|()| control::check_cancelled());
                release_or_drop_lockfile_write(
                    verdict,
                    &mut lockfile_write_gate,
                    &mut lockfile_write_handle,
                )
                .await?;
            }
            if !missing_packages.is_empty() {
                tracing::debug!(
                    "catch-up fetch for {} package(s) deferred by the streaming filter but kept by filter_graph",
                    missing_packages.len()
                );
                let catchup_start = std::time::Instant::now();
                let cwd_for_catchup_client = cwd.clone();
                let catchup_network_mode = opts.network_mode;
                let project_local_dep_paths = if planned_gvs {
                    gvs::project_local_closure(&graph)
                } else {
                    Default::default()
                };
                let (catchup_indices, catchup_cached, catchup_fetched, catchup_integrities) =
                    fetch_packages_with_root(
                        &missing_packages,
                        &store,
                        || {
                            std::sync::Arc::new(
                                make_client(&cwd_for_catchup_client)
                                    .with_network_mode(catchup_network_mode),
                            )
                        },
                        prog_ref,
                        &cwd,
                        &aube_dir,
                        &packument_cache_dir,
                        /*materialize_tx=*/ None,
                        /*already_linked_shortcut=*/
                        (!explicit_store_dir_override).then_some(&materialize_virtual_store_plan),
                        &project_local_dep_paths,
                        virtual_store_dir_max_length,
                        opts.ignore_scripts,
                        network_concurrency_setting,
                        verify_store_integrity_setting,
                        strict_store_integrity_setting,
                        strict_store_pkg_content_check_setting,
                        opts.git_prepare_depth,
                        inherited_build_policy_for_git_prepare.clone(),
                        git_prepare_add_gate.as_ref(),
                        resolve_git_shallow_hosts(&settings_ctx),
                    )
                    .await?;
                if !catchup_integrities.is_empty() {
                    apply_computed_integrities(&mut graph, &catchup_integrities);
                    if let Some(lock_graph) = lockfile_graph_for_integrity_rewrite.as_mut() {
                        apply_computed_integrities(lock_graph, &catchup_integrities);
                        // The integrity rewrite overwrites the lockfile the
                        // overlapped write produced. Join the in-flight write
                        // first so the two never race the same atomic-write
                        // rename and the on-disk result is the rewrite (the
                        // serial ordering the inline path had: write, then
                        // catch-up rewrite). Consumes the handle so the
                        // post-match join is a no-op.
                        if let Some(handle) = lockfile_write_handle.take() {
                            lockfile_write_overlap::join(handle).await?;
                        }
                        if shared_workspace_lockfile || !has_workspace {
                            write_lockfile_dir_remapped(
                                &lockfile_dir,
                                &lockfile_importer_key,
                                lock_graph,
                                &manifest,
                                write_kind,
                            )
                            .map_err(jdx_err::Report::diagnostic)
                            .wrap_err("failed to write lockfile with computed integrity")?;
                            if let Some(path) = &hidden_lockfile_path {
                                hidden_lockfile::write(path, &cwd, lock_graph, &manifest);
                            }
                        } else {
                            write_per_project_lockfiles(
                                &cwd,
                                lock_graph,
                                &manifests,
                                write_kind,
                                per_project_write_selection.as_ref(),
                            )?;
                        }
                    }
                }
                indices.extend(catchup_indices);
                cached += catchup_cached;
                fetched += catchup_fetched;
                phase_timings.record("catchup_fetch", catchup_start.elapsed());
            }

            (std::sync::Arc::new(graph), indices, cached, fetched)
        }
        Err(aube_lockfile::Error::NotFound(_)) => {
            // Reachable when mode == Frozen, strict_no_lockfile == true,
            // and no lockfile is on disk. Today that's `aube ci` /
            // `aube clean-install`, which match `npm ci` semantics.
            return Err(err!(
                "no lockfile found and --frozen-lockfile is set\n\
                 help: commit pnpm-lock.yaml to your repository, or run \
                 `{} --no-frozen-lockfile` to generate one",
                aube_util::cmd("install")
            ));
        }
        Err(e) => {
            return Err(jdx_err::Report::diagnostic(e)).wrap_err("failed to parse lockfile");
        }
    };

    tracing::debug!("Packages: {cached_count} cached, {fetch_count} fetched");

    // `catalogPrune` (gated by the setting) rewrites
    // `aube-workspace.yaml` / `pnpm-workspace.yaml` to drop entries no
    // importer references. Runs once after we have the final graph so
    // the same helper covers both lockfile-read and fresh-resolve
    // paths (the `--lockfile-only` short-circuit above already handled
    // its own return). Pruning is independent of the lockfile write
    // below since the resolver already recorded the used subset in
    // `graph.catalogs`.
    maybe_cleanup_unused_catalogs(&cwd, &settings_ctx, &workspace_catalogs, &graph.catalogs)?;

    // 5a. Under `strict-peer-dependencies=true`, scan the resolved
    //     graph for unmet required peers and fail the install with the
    //     list. Default (strict=false) is silent, matching bun/npm/yarn
    //     — the previous pnpm-style warn-on-every-mismatch default
    //     produced a lot of noise on real-world trees and buried the
    //     genuinely actionable ones. Optional peers
    //     (peerDependenciesMeta.optional) are skipped either way, and
    //     `peerDependencyRules` escape hatches filter out matches
    //     before the strict check fires.
    //
    //     The `PeerDependencyRules::resolve` call is gated on strict
    //     because it reads across package.json / .npmrc /
    //     pnpm-workspace.yaml to build the three escape-hatch lists —
    //     allocation + file-source iteration nobody consumes on the
    //     silent default path.
    if resolve_strict_peer_dependencies(&settings_ctx) {
        let peer_rules = PeerDependencyRules::resolve(&manifest, &settings_ctx);
        check_unmet_peers(&graph, &peer_rules)?;
    }

    // 5b. Apply --prod / --dev / --no-optional filters. Drops the corresponding
    //     direct dep roots from every importer and prunes transitive packages
    //     only reachable through them. The filtered graph is what gets passed
    //     to the linker, so node_modules won't contain the excluded deps.
    //     The lockfile on disk is untouched.
    let graph_for_link = filter_graph_for_install(
        &cwd,
        &workspace_packages,
        &graph,
        &opts,
        has_workspace && !link_all_workspace_importers,
        true,
    )?;

    // 5c. Validate root + dependency `engines.node` constraints against
    //     the current Node version. Runs against `graph_for_link` so
    //     `--prod` / `--no-optional` excluded packages don't trip
    //     `engine-strict`: a dev-only dep pinning Node >=20 should not
    //     block a Node 18 production install. Defaults to warning on
    //     mismatch; fails the install when `engine-strict` is set in
    //     `.npmrc`. Packages with unparseable versions or ranges are
    //     treated as "no opinion" so malformed fields or unusual Node
    //     builds don't block installs.
    // 5c. Resolve node version, build policy, and validate engines.
    //     All three go through the `settings_ctx` loaded once at the
    //     top of `run`, so there's a single `.npmrc` read and a
    //     single workspace-yaml parse for the whole install.
    // `childConcurrency` caps how many dep lifecycle scripts run in
    // parallel during the post-link allowBuilds phase. Matches pnpm's
    // default of 5 when unset. Zero gets clamped up to 1 inside
    // `run_dep_lifecycle_scripts` so a malformed config can't wedge
    // the install.
    let child_concurrency = aube_settings::resolved::child_concurrency(&settings_ctx) as usize;
    let (jail_policy, jail_policy_warnings) =
        JailBuildPolicy::from_settings(&settings_ctx, &ws_config_shared);
    let node_version_override = aube_settings::resolved::node_version(&settings_ctx);
    let node_version = crate::engines::effective_node_version(node_version_override.as_deref());
    crate::engines::run_checks(
        &aube_dir,
        &manifest,
        &manifests,
        &graph_for_link,
        &package_indices,
        &store,
        node_version.as_deref(),
        engine_strict,
        virtual_store_dir_max_length,
        aube_util::embedder().self_engines_check,
        &|dep_path, pkg| {
            engines_virtual_store_plan.as_ref().and_then(|plan| {
                plan.shared_package_dir(&aube_dir, dep_path, pkg, virtual_store_dir_max_length)
            })
        },
    )?;

    // Emit policy-config warnings regardless of `--ignore-scripts`.
    // User wants to know about typos in `allowBuilds` even if scripts
    // will not run, otherwise they reenable scripts later and wonder
    // why nothing runs. Bar is active here (set_phase=linking comes
    // soon, set_phase=fetching already ran). Raw eprintln smears
    // output across bar frames. Route through safe_eprintln which
    // pauses the bar and holds the terminal lock for atomic output.
    for w in &policy_warnings {
        control::output(InstallOutputLevel::Warning, None, w.to_string());
    }
    for w in &jail_policy_warnings {
        control::output(InstallOutputLevel::Warning, None, w.to_string());
    }

    // `aube add`'s deferred OSV verdict lands inside the link phase, after
    // the virtual store is populated and before anything under the modules
    // dir changes. A refusal comes back as the link's error, and the held
    // lockfile write is then skipped.
    let linked = link::run_link_phase(link::LinkPhaseInput {
        cwd: &cwd,
        settings_ctx: &settings_ctx,
        store: store.as_ref(),
        graph_for_link: &graph_for_link,
        package_indices: &package_indices,
        ws_dirs: &ws_dirs,
        manifests: &manifests,
        manifest: &manifest,
        build_policy: &build_policy,
        node_version: node_version.as_deref(),
        prewarm_graph_hashes: prewarm_graph_hashes.as_ref(),
        prewarm_placed: prewarm_placed.as_ref(),
        project_local_dep_paths: prewarm_project_local_dep_paths,
        aube_dir: &aube_dir,
        modules_dir_name: &modules_dir_name,
        virtual_store_dir_max_length,
        link_concurrency_setting,
        use_global_virtual_store_override,
        planned_gvs,
        has_workspace,
        dep_selection_filtered: opts.dep_selection.is_filtered(),
        workspace_filter_empty: opts.workspace_filter.is_empty(),
        ignore_scripts: opts.ignore_scripts,
        force: opts.force,
        deferred_osv: deferred_osv.take(),
        prog_ref,
        phase_timings: &mut phase_timings,
    });
    let link::LinkPhaseOutput {
        stats,
        node_linker,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        managed_bin_links,
        bin_link_snapshot,
        gvs_dep_link_targets,
    } = release_or_drop_lockfile_write(
        linked,
        &mut lockfile_write_gate,
        &mut lockfile_write_handle,
    )
    .await?;
    // Join the overlapped lockfile write before finalize re-reads the
    // graph. The write ran concurrently with the link phase above; a write
    // error surfaces here (it is not dropped). `None` on every inline-write
    // path, so this is a no-op there.
    if let Some(handle) = lockfile_write_handle.take() {
        lockfile_write_overlap::join(handle).await?;
    }
    if let Some(handle) = hidden_lockfile_write_handle.take()
        && let Err(e) = handle.await
    {
        tracing::debug!("hidden lockfile write task failed: {e}");
    }
    finalize::run_finalize_phase(finalize::FinalizePhaseInput {
        cwd: &cwd,
        settings_ctx: &settings_ctx,
        store: store.as_ref(),
        graph: &graph,
        graph_for_link: &graph_for_link,
        ws_dirs: &ws_dirs,
        manifests: &manifests,
        manifest: &manifest,
        lifecycle_manifests: &lifecycle_manifests,
        direct_dep_info: &direct_dep_info,
        deprecations: &deprecations,
        build_policy: &build_policy,
        jail_policy: &jail_policy,
        stats: &stats,
        managed_bin_links: &managed_bin_links,
        bin_link_snapshot,
        gvs_dep_link_targets,
        node_linker,
        has_workspace,
        planned_gvs,
        virtual_store_only,
        current_leaf_hashes,
        current_subtree_hashes,
        patch_hashes,
        modules_dir_name: &modules_dir_name,
        aube_dir: &aube_dir,
        virtual_store_dir_max_length,
        child_concurrency,
        side_effects_cache_setting,
        side_effects_cache_readonly_setting,
        strict_dep_builds_setting,
        ignore_scripts: opts.ignore_scripts,
        skip_root_lifecycle: opts.skip_root_lifecycle,
        workspace_filter_empty: opts.workspace_filter.is_empty(),
        dep_selection: opts.dep_selection,
        cli_flags: &opts.cli_flags,
        cached_count,
        fetch_count,
        start,
        prog_ref,
        phase_timings: &mut phase_timings,
    })
    .await?;
    Ok(())
}

/// The scope of the live OSV check after a resolve: only the newly
/// picked pairs for `aube add`, else the whole graph.
fn new_picks_live_scope<'a>(
    opts: &'a InstallOptions,
    prior_lockfile: Option<&'a aube_lockfile::LockfileGraph>,
) -> super::add_supply_chain::LiveOsvScope<'a> {
    if opts.osv_check_new_picks_only {
        super::add_supply_chain::LiveOsvScope::NewPicks(prior_lockfile, &opts.osv_cleared)
    } else {
        super::add_supply_chain::LiveOsvScope::FullGraph
    }
}

/// Whether an install of `manifests` (with the lockfile it starts from)
/// may fetch a package under `scope`: a direct dependency named into it,
/// an `npm:` alias or, for `@jsr`, a `jsr:` spec pointing at it, or a
/// locked package in it. Packages a resolve newly pulls in under the
/// scope are not seen; their registry just isn't warmed ahead of time.
fn registry_scope_in_use(
    scope: &str,
    manifests: &[(String, aube_manifest::PackageJson)],
    lockfile: Option<&aube_lockfile::LockfileGraph>,
) -> bool {
    let prefix = format!("{scope}/");
    let jsr = scope == aube_registry::jsr::JSR_NPM_SCOPE;
    manifests.iter().any(|(_, manifest)| {
        direct_dependency_specs(manifest).any(|(name, spec)| {
            name.starts_with(&prefix)
                || spec
                    .strip_prefix("npm:")
                    .is_some_and(|target| target.starts_with(&prefix))
                || (jsr && aube_util::pkg::is_jsr_spec(spec))
        })
    }) || lockfile.is_some_and(|graph| {
        graph
            .packages
            .values()
            .any(|pkg| pkg.registry_name().starts_with(&prefix))
    })
}

/// Every `(name, spec)` a manifest declares, across all four sections.
fn direct_dependency_specs(
    manifest: &aube_manifest::PackageJson,
) -> impl Iterator<Item = (&str, &str)> {
    manifest.all_dependencies().chain(
        manifest
            .optional_dependencies
            .iter()
            .chain(&manifest.peer_dependencies)
            .map(|(name, spec)| (name.as_str(), spec.as_str())),
    )
}

/// Wait for `aube add`'s name gate, when it still runs alongside this
/// install, and keep what its OSV check really cleared. Called before
/// anything an install path could make visible, on every path that does
/// not fold the gate into the deferred OSV verdict.
async fn settle_add_gate(
    add_gate: &mut Option<super::add_supply_chain::AddGateVerdict>,
    osv_cleared: &mut super::add_supply_chain::OsvCleared,
) -> jdx_err::Result<()> {
    if let Some(gate) = add_gate.take() {
        *osv_cleared = gate.wait().await?;
    }
    Ok(())
}

/// Whether `aube add`'s live OSV verdict can land during linking. Nothing
/// a user or a script could pick up may change before it: the isolated
/// layout's publish gate holds every `node_modules` change until then (a
/// hoisted tree has no such point), a lockfile write must be the
/// overlapped one so its gate can hold it (`lockfile=false` has none to
/// hold), and catalog cleanup must be off because it rewrites the
/// workspace file before linking. The link phase blocks its thread on the
/// verdict, which needs the multi-thread runtime.
fn deferred_osv_overlaps_link(
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    lockfile_enabled: bool,
) -> jdx_err::Result<bool> {
    Ok(tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    }) && link::resolve_node_linker(settings_ctx)? == aube_linker::NodeLinker::Isolated
        && !resolve_catalog_prune(settings_ctx)
        && (!lockfile_enabled || lockfile_write_overlap::overlap_enabled()))
}

/// Releases the held lockfile write when `result` (the deferred OSV
/// verdict, or the link it landed in) is `Ok`, or drops its gate so the
/// write is skipped and returns the error once the write task has
/// finished. Without a held write it returns `result` as is.
async fn release_or_drop_lockfile_write<T>(
    result: jdx_err::Result<T>,
    gate: &mut Option<tokio::sync::oneshot::Sender<()>>,
    handle: &mut Option<lockfile_write_overlap::LockfileWriteHandle>,
) -> jdx_err::Result<T> {
    match result {
        Ok(value) => {
            if let Some(gate) = gate.take() {
                // The receiver is gone only if the write task already
                // ended, and its join reports why.
                let _ = gate.send(());
            }
            Ok(value)
        }
        Err(error) => {
            if let Some(gate) = gate.take() {
                drop(gate);
                if let Some(handle) = handle.take()
                    && let Err(write_error) = lockfile_write_overlap::join(handle).await
                {
                    tracing::debug!("held lockfile write ended with an error: {write_error:?}");
                }
            }
            Err(error)
        }
    }
}

fn filter_graph_for_install<'g>(
    cwd: &std::path::Path,
    workspace_packages: &[std::path::PathBuf],
    graph: &'g aube_lockfile::LockfileGraph,
    opts: &InstallOptions,
    filter_to_root_importer: bool,
    log_dropped_packages: bool,
) -> jdx_err::Result<std::borrow::Cow<'g, aube_lockfile::LockfileGraph>> {
    use std::borrow::Cow;

    let mut filtered = if opts.dep_selection.is_filtered() {
        let sel = opts.dep_selection;
        let selected = graph.filter_deps(|d| {
            if sel.prod_only() && d.dep_type == aube_lockfile::DepType::Dev {
                return false;
            }
            if sel.dev_only() && d.dep_type != aube_lockfile::DepType::Dev {
                return false;
            }
            if sel.skip_optional() && d.dep_type == aube_lockfile::DepType::Optional {
                return false;
            }
            true
        });
        let dropped = graph.packages.len() - selected.packages.len();
        if log_dropped_packages && dropped > 0 {
            tracing::debug!("{}: skipping {dropped} packages", sel.label());
        }
        Cow::Owned(selected)
    } else {
        Cow::Borrowed(graph)
    };

    if !opts.workspace_filter.is_empty() {
        filtered = Cow::Owned(filter_graph_to_workspace_selection(
            cwd,
            workspace_packages,
            &filtered,
            &opts.workspace_filter,
        )?);
    } else if filter_to_root_importer {
        filtered = Cow::Owned(filter_graph_to_importers(&filtered, ["."]));
    }

    Ok(filtered)
}

fn has_explicit_store_dir_override(cli_flags: &[(String, String)]) -> bool {
    super::has_embedder_store_override()
        || aube_settings::values::string_from_cli("storeDir", cli_flags).is_some()
}

/// Run pnpm's root-only pre-resolution hook from the workspace/lockfile root.
///
/// Kept as a command-level boundary because `update` resolves before chaining
/// into the install pipeline and must invoke the same hook before its resolver.
pub(crate) async fn run_dev_preinstall(
    project_dir: &std::path::Path,
    ignore_scripts: bool,
    dry_run: bool,
    lockfile_only: bool,
    initialize_environment_for: Option<&str>,
) -> jdx_err::Result<()> {
    if ignore_scripts || dry_run || lockfile_only {
        return Ok(());
    }
    let root_dir = dev_preinstall_root(project_dir);
    if let Some(command) = initialize_environment_for {
        crate::runtime::ensure_for_cwd(&root_dir).await?;
        super::configure_script_settings_for_cwd(&root_dir, Some(command))?;
    }
    let root_manifest = super::load_manifest_or_default(&root_dir)?;
    run_dev_preinstall_hook(&root_dir, &root_manifest).await
}

const DEV_PREINSTALL: &str = "pnpm:devPreinstall";

/// The workspace root, where `pnpm:devPreinstall` runs.
fn dev_preinstall_root(project_dir: &std::path::Path) -> std::path::PathBuf {
    crate::dirs::find_workspace_root(project_dir).unwrap_or_else(|| project_dir.to_path_buf())
}

/// Run `root_manifest`'s `pnpm:devPreinstall` hook, if it has one.
async fn run_dev_preinstall_hook(
    root_dir: &std::path::Path,
    root_manifest: &aube_manifest::PackageJson,
) -> jdx_err::Result<()> {
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(root_dir);
    run_root_lifecycle_script(root_dir, &modules_dir_name, root_manifest, DEV_PREINSTALL).await
}

#[cfg(test)]
mod computed_integrity_tests {
    use super::*;

    #[test]
    fn computed_integrity_updates_peer_variants() {
        let mut graph = aube_lockfile::LockfileGraph::default();
        graph.packages.insert(
            "consumer@1.0.0(peer@2.0.0)".into(),
            aube_lockfile::LockedPackage {
                name: "consumer".into(),
                version: "1.0.0".into(),
                dep_path: "consumer@1.0.0(peer@2.0.0)".into(),
                ..Default::default()
            },
        );
        graph.packages.insert(
            "already@1.0.0".into(),
            aube_lockfile::LockedPackage {
                name: "already".into(),
                version: "1.0.0".into(),
                dep_path: "already@1.0.0".into(),
                integrity: Some("sha512-existing".into()),
                ..Default::default()
            },
        );
        let computed = BTreeMap::from([
            ("consumer@1.0.0".into(), "sha512-computed".into()),
            ("already@1.0.0".into(), "sha512-new".into()),
        ]);

        apply_computed_integrities(&mut graph, &computed);

        assert_eq!(
            graph.packages["consumer@1.0.0(peer@2.0.0)"]
                .integrity
                .as_deref(),
            Some("sha512-computed")
        );
        assert_eq!(
            graph.packages["already@1.0.0"].integrity.as_deref(),
            Some("sha512-existing")
        );
    }
}

#[cfg(test)]
mod explicit_store_dir_override_tests {
    use super::has_explicit_store_dir_override;

    #[test]
    fn recognizes_canonical_and_kebab_case_cli_keys() {
        assert!(has_explicit_store_dir_override(&[(
            "storeDir".into(),
            "/store".into(),
        )]));
        assert!(has_explicit_store_dir_override(&[(
            "store-dir".into(),
            "/store".into(),
        )]));
        assert!(!has_explicit_store_dir_override(&[(
            "cache-dir".into(),
            "/cache".into(),
        )]));
    }
}
