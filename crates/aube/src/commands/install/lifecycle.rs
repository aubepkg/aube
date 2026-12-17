use miette::{Context, IntoDiagnostic, miette};

use super::bin_linking::{dep_modules_dir_for, materialized_pkg_dir};
use super::node_gyp_bootstrap;
use super::side_effects_cache::{
    SideEffectsCacheConfig, SideEffectsCacheEntry, SideEffectsCacheRestore,
};

/// Pinned snapshot of pnpm's lifecycle-script trust list. The release-plz PR
/// workflow refreshes it with `scripts/update-trusted-dependencies.bash`.
static DEFAULT_TRUSTED_DEPENDENCIES: std::sync::LazyLock<Box<[String]>> =
    std::sync::LazyLock::new(|| {
        serde_json::from_str::<Vec<String>>(include_str!(
            "../../../assets/trusted-dependencies.json"
        ))
        // WHY: this is a repository-owned generated asset validated by the
        // sync script; invalid JSON is a broken build artifact, not user input.
        .unwrap_or_else(|error| panic!("invalid bundled trusted-dependencies.json: {error}"))
        .into_boxed_slice()
    });

/// Run a root-package lifecycle hook, announcing it to the user if defined
/// and turning aube_scripts::Error into a miette::Report with context.
/// Silent when the hook isn't defined in package.json.
pub(super) async fn run_root_lifecycle(
    project_dir: &std::path::Path,
    modules_dir_name: &str,
    manifest: &aube_manifest::PackageJson,
    hook: aube_scripts::LifecycleHook,
) -> miette::Result<()> {
    run_root_lifecycle_script(project_dir, modules_dir_name, manifest, hook.script_name()).await
}

/// Run a named root-package lifecycle script.
///
/// Most install hooks use [`aube_scripts::LifecycleHook`], but pnpm's
/// root-only `pnpm:devPreinstall` hook is intentionally outside the npm
/// lifecycle enum. Keeping the spawn and error path here makes the special
/// hook behave exactly like the ordinary root lifecycle.
pub(super) async fn run_root_lifecycle_script(
    project_dir: &std::path::Path,
    modules_dir_name: &str,
    manifest: &aube_manifest::PackageJson,
    script_name: &str,
) -> miette::Result<()> {
    // Only announce when the hook is actually defined, so projects without
    // lifecycle scripts don't get noise in their install output.
    if !manifest.scripts.contains_key(script_name) {
        return Ok(());
    }
    tracing::debug!("Running {script_name} script...");
    aube_scripts::run_root_script_by_name(project_dir, modules_dir_name, manifest, script_name)
        .await
        .map_err(|e| miette!("root {script_name} script failed: {e}"))?;
    Ok(())
}

/// Build the dependency lifecycle-script `BuildPolicy` by merging
/// every supported source on the root manifest + workspace file:
///
/// - `package.json` / `pnpm-workspace.yaml` `pnpm.allowBuilds` map
///   (aube's superset format — patterns with bool values)
/// - `package.json` / `pnpm-workspace.yaml` `pnpm.onlyBuiltDependencies`
///   flat list (pnpm's canonical allowlist, used by nearly every
///   real-world pnpm project)
/// - `package.json` / `pnpm-workspace.yaml` `pnpm.neverBuiltDependencies`
///   flat list (pnpm's canonical denylist)
/// - the `--dangerously-allow-all-builds` escape hatch
///
/// Workspace and manifest entries in the `allowBuilds` map merge for the same
/// pattern, with an explicit denial from either source taking precedence. The
/// flat lists are pure append — deny always wins at `decide()` time.
pub(crate) fn build_policy_from_sources(
    manifest: &aube_manifest::PackageJson,
    workspace: &aube_manifest::WorkspaceConfig,
    dangerously_allow_all_builds: bool,
    use_default_trusted_dependencies: bool,
) -> (
    aube_scripts::BuildPolicy,
    Vec<aube_scripts::BuildPolicyError>,
) {
    build_policy_from_manifest_sources(
        std::iter::once(manifest),
        workspace,
        dangerously_allow_all_builds,
        use_default_trusted_dependencies,
    )
}

pub(crate) fn build_policy_from_manifest_sources<'a>(
    manifests: impl IntoIterator<Item = &'a aube_manifest::PackageJson>,
    workspace: &aube_manifest::WorkspaceConfig,
    dangerously_allow_all_builds: bool,
    use_default_trusted_dependencies: bool,
) -> (
    aube_scripts::BuildPolicy,
    Vec<aube_scripts::BuildPolicyError>,
) {
    let mut merged = std::collections::BTreeMap::new();
    let mut only_built = if use_default_trusted_dependencies {
        DEFAULT_TRUSTED_DEPENDENCIES.to_vec()
    } else {
        Vec::new()
    };
    let mut never_built = Vec::new();
    for manifest in manifests {
        for (pattern, allow) in manifest.pnpm_allow_builds() {
            merged
                .entry(pattern)
                .and_modify(|existing| merge_allow_build(existing, allow.clone()))
                .or_insert(allow);
        }
        only_built.extend(manifest.pnpm_only_built_dependencies());
        only_built.extend(manifest.trusted_dependencies());
        never_built.extend(manifest.pnpm_never_built_dependencies());
    }
    for (k, v) in workspace.allow_builds_raw() {
        merged
            .entry(k)
            .and_modify(|existing| merge_allow_build(existing, v.clone()))
            .or_insert(v);
    }
    only_built.extend(workspace.only_built_dependencies.iter().cloned());
    never_built.extend(workspace.never_built_dependencies.iter().cloned());
    aube_scripts::BuildPolicy::from_config(
        &merged,
        &only_built,
        &never_built,
        dangerously_allow_all_builds,
    )
}

fn merge_allow_build(
    existing: &mut aube_manifest::AllowBuildRaw,
    next: aube_manifest::AllowBuildRaw,
) {
    use aube_manifest::AllowBuildRaw;
    match (&*existing, next) {
        (AllowBuildRaw::Bool(false), _) | (_, AllowBuildRaw::Bool(true)) => {}
        (_, AllowBuildRaw::Bool(false)) => *existing = AllowBuildRaw::Bool(false),
        (AllowBuildRaw::Bool(true), other) => *existing = other,
        (AllowBuildRaw::Other(_), AllowBuildRaw::Other(_)) => {}
    }
}

#[derive(Debug, Clone)]
pub(crate) struct JailBuildPolicy {
    enabled: bool,
    denylist: aube_scripts::BuildPolicy,
    grants: Vec<(String, aube_manifest::JailBuildPermission)>,
}

impl JailBuildPolicy {
    pub(crate) fn from_settings(
        ctx: &aube_settings::ResolveCtx<'_>,
        workspace: &aube_manifest::WorkspaceConfig,
    ) -> (Self, Vec<String>) {
        // `paranoid=true` forces the jail on regardless of `jailBuilds`.
        let enabled =
            aube_settings::resolved::jail_builds(ctx) || aube_settings::resolved::paranoid(ctx);
        let jail_exclusions = aube_settings::resolved::jail_build_exclusions(ctx);
        let (denylist, denylist_warnings) = aube_scripts::BuildPolicy::denylist(&jail_exclusions);
        let mut warnings = denylist_warnings
            .into_iter()
            .map(|warning| format!("jailBuildExclusions: {warning}"))
            .collect::<Vec<_>>();
        let grants = workspace
            .jail_build_permissions
            .iter()
            .filter_map(|(pattern, grant)| {
                if let Err(err) = aube_scripts::pattern_matches(pattern, "", "") {
                    warnings.push(format!("jailBuildPermissions: {err}"));
                    return None;
                }
                Some((pattern.clone(), grant.clone()))
            })
            .collect();
        (
            Self {
                enabled,
                denylist,
                grants,
            },
            warnings,
        )
    }

    fn should_jail(
        &self,
        name: &str,
        version: &str,
        source_key: Option<&str>,
        git_repository_key: Option<&str>,
    ) -> bool {
        self.enabled
            && !matches!(
                self.denylist.decide_package_with_git_repository(
                    name,
                    version,
                    source_key,
                    git_repository_key,
                ),
                aube_scripts::AllowDecision::Deny
            )
    }

    fn jail_for(
        &self,
        name: &str,
        version: &str,
        source_key: Option<&str>,
        git_repository_key: Option<&str>,
        package_dir: &std::path::Path,
        project_dir: &std::path::Path,
    ) -> Option<aube_scripts::ScriptJail> {
        if !self.should_jail(name, version, source_key, git_repository_key) {
            return None;
        }
        let mut env = Vec::new();
        let mut read_paths = Vec::new();
        let mut write_paths = Vec::new();
        let mut network = false;
        for (pattern, grant) in &self.grants {
            match aube_scripts::pattern_matches(pattern, name, version) {
                Ok(true) => {
                    env.extend(grant.env.iter().cloned());
                    read_paths.extend(
                        grant
                            .read
                            .iter()
                            .map(|path| resolve_jail_grant_path(project_dir, path)),
                    );
                    write_paths.extend(
                        grant
                            .write
                            .iter()
                            .map(|path| resolve_jail_grant_path(project_dir, path)),
                    );
                    network |= grant.network;
                }
                Ok(false) => {}
                Err(_) => {}
            }
        }
        Some(
            aube_scripts::ScriptJail::new(package_dir)
                .with_env(env)
                .with_read_paths(read_paths)
                .with_write_paths(write_paths)
                .with_network(network),
        )
    }
}

fn resolve_jail_grant_path(project_dir: &std::path::Path, raw: &str) -> std::path::PathBuf {
    let path = raw.trim();
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    let path = std::path::Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_dir.join(path)
    }
}

/// Resolve the link strategy (reflink / hardlink / copy) from CLI
/// override, `.npmrc` / `pnpm-workspace.yaml`, or filesystem detection.
/// Shared by the prewarm-GVS materializer (which needs the strategy
/// before the full linker is built) and the link phase proper.
///
/// `planned_gvs` tells the probe where the linker will actually write
/// files: when GVS is on, materialization targets the GVS dir (always
/// on the cache-store FS), and `node_modules/.aube/<dep_path>` is a
/// cross-FS-tolerant symlink. When GVS is off, materialization writes
/// straight into the project's `.aube/<dep_path>`. Probing the
/// destination the writes will hit avoids the cross-FS Copy verdict
/// that would otherwise mis-fire on an install where the project
/// lives on a different volume than the store but the GVS layer
/// already absorbs the FS boundary as a symlink.
pub(super) fn resolve_link_strategy(
    cwd: &std::path::Path,
    ctx: &aube_settings::ResolveCtx<'_>,
    planned_gvs: bool,
) -> miette::Result<aube_linker::LinkStrategy> {
    let package_import_method_cli =
        aube_settings::values::string_from_cli("packageImportMethod", ctx.cli);
    // Shared probe used by both the CLI and resolved-setting paths
    // below. The destination passed to `detect_strategy_cross` is the
    // dir the linker will materialize files into:
    //   * GVS enabled → `<store>/virtual-store/` (same FS as store →
    //     hardlink works even when the *project* is on another mount;
    //     the cross-FS hop is absorbed by the symlink from
    //     `node_modules/.aube/<dep_path>`).
    //   * GVS disabled → the project's `.aube/<dep_path>` lives on
    //     the project FS, so probe against `cwd` to catch the cross-
    //     FS case before every file `fs::copy` silently falls back.
    let auto_probe = || {
        // Open the store once and derive both paths from the same
        // handle. `open_store` performs lockfile + IO work; a second
        // call to fetch `virtual_store_dir` would repeat that on the
        // hot path of every `auto`-mode install.
        let store = super::super::open_store_with_ctx(cwd, ctx).ok();
        let store_dir = store.as_ref().map(|s| s.root().to_path_buf());
        // Probe against the GVS dir when GVS is on. The GVS dir won't
        // exist yet on a cold install, so create it before the probe
        // writes its test file. If creation fails (permission, ENOSPC,
        // …) `gvs_dir` falls back to `None` so the probe targets `cwd`
        // — better to under-probe than to probe a non-existent dir and
        // get a spurious `Copy` verdict.
        let gvs_dir = planned_gvs
            .then(|| store.as_ref().map(|s| s.virtual_store_dir()))
            .flatten()
            .filter(|gvs| std::fs::create_dir_all(gvs).is_ok());
        let probe_dst = gvs_dir.as_deref().unwrap_or(cwd);
        let strategy = match store_dir.as_deref() {
            Some(sd) => aube_linker::Linker::detect_strategy_cross(sd, probe_dst),
            None => aube_linker::Linker::detect_strategy(probe_dst),
        };
        // Two distinct cross-volume regimes, two different messages.
        // With GVS on, the probe targets the GVS dir (always same FS
        // as the store in a sane setup), so Copy here means the user
        // pointed `storeDir` and `cacheDir` at different volumes — a
        // real misconfiguration that costs per-file copies. Warn.
        // With GVS off, the probe targets `cwd`; a cross-volume verdict
        // there is the documented "project lives on an external mount"
        // regime where aube still outperforms other PMs, so log at
        // debug to keep the warning out of normal install output.
        if matches!(strategy, aube_linker::LinkStrategy::Copy)
            && let Some(sd) = store_dir.as_deref()
            && aube_util::fs::cross_volume(sd, probe_dst)
        {
            if gvs_dir.is_some() {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_GVS_CROSS_VOLUME,
                    store = %sd.display(),
                    gvs_dir = %probe_dst.display(),
                    "global virtual store dir is on a different volume than `storeDir`; \
                     install will fall back to per-file copy. Move the two onto one \
                     volume with `globalVirtualStoreDir` \
                     (`AUBE_GLOBAL_VIRTUAL_STORE_DIR`, virtual store only), \
                     `cacheDir` (`AUBE_CACHE_DIR`, the whole cache), or `storeDir` \
                     (`AUBE_STORE_DIR`)."
                );
            } else {
                tracing::debug!(
                    store = %sd.display(),
                    project = %cwd.display(),
                    "cross-volume install, using per-file copy. set `storeDir` to a path on the project volume for hardlink fast path."
                );
            }
        }
        strategy
    };
    let strategy = if let Some(cli) = package_import_method_cli.as_deref() {
        match cli.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => auto_probe(),
            "hardlink" => aube_linker::LinkStrategy::Hardlink,
            "copy" => aube_linker::LinkStrategy::Copy,
            "clone-or-copy" => aube_linker::LinkStrategy::Reflink,
            "clone" => {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_CLONE_STRATEGY_FALLBACK,
                    "package-import-method=clone: reflink will silently fall back to copy \
                     if the filesystem does not support it (strict enforcement is a known TODO)"
                );
                aube_linker::LinkStrategy::Reflink
            }
            other => {
                return Err(miette!(
                    "unknown --package-import-method value `{other}`; expected `auto`, `hardlink`, `copy`, `clone`, or `clone-or-copy`"
                ));
            }
        }
    } else {
        match aube_settings::resolved::package_import_method(ctx) {
            aube_settings::resolved::PackageImportMethod::Auto => auto_probe(),
            aube_settings::resolved::PackageImportMethod::Hardlink => {
                aube_linker::LinkStrategy::Hardlink
            }
            aube_settings::resolved::PackageImportMethod::Copy => aube_linker::LinkStrategy::Copy,
            aube_settings::resolved::PackageImportMethod::CloneOrCopy => {
                aube_linker::LinkStrategy::Reflink
            }
            aube_settings::resolved::PackageImportMethod::Clone => {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_CLONE_STRATEGY_FALLBACK,
                    "package-import-method=clone: reflink will silently fall back to copy \
                     if the filesystem does not support it (strict enforcement is a known TODO)"
                );
                aube_linker::LinkStrategy::Reflink
            }
        }
    };
    Ok(strategy)
}

/// Walk every linked dependency, check its `package.json` for
/// lifecycle scripts, and run the ones the policy allows. Runs
/// `preinstall` → `install` → `postinstall` per package in that order;
/// `prepare` is skipped for deps (pnpm does the same).
///
/// `package_indices` gives us the stored `package.json` for each dep
/// without a second disk read, and the actual execution cwd is
/// `node_modules/.aube/<dep_path>/node_modules/<name>` — i.e. the
/// linked dir inside the virtual store.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DepLifecycleOutcome {
    pub(crate) scripts_run: usize,
    pub(crate) package_contents_changed: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_dep_lifecycle_scripts(
    project_dir: &std::path::Path,
    modules_dir_name: &str,
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: &aube_scripts::BuildPolicy,
    virtual_store_dir_max_length: usize,
    canonicalize_package_dir: bool,
    child_concurrency: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
    side_effects_cache: SideEffectsCacheConfig<'_>,
    jail_policy: &JailBuildPolicy,
    // `Some` enables selective mode: only deps whose in-tree `name`
    // (the alias when one is configured) is in the set are eligible,
    // and the policy is bypassed for those deps. `None` is the
    // default install path: every dep is eligible and the policy
    // gates which ones actually run. Match is by `pkg.name`, matching
    // pnpm's `pnpm rebuild <name>`.
    selected_names: Option<&std::collections::HashSet<String>>,
) -> miette::Result<DepLifecycleOutcome> {
    // Pass 1 (serial, cheap): walk the graph, keep only the packages
    // the policy allows AND that actually define at least one dep
    // lifecycle hook in their on-disk `package.json`. Filtering up front
    // means the fan-out below only spawns real work — no tokio task per
    // every 200-package graph for a graph that has 3 allowlisted deps.
    #[derive(Clone)]
    struct BuildJob {
        name: String,
        registry_name: String,
        version: String,
        source_key: Option<String>,
        git_repository_key: Option<String>,
        package_dir: std::path::PathBuf,
        /// Directory containing the dep package and its sibling
        /// symlinks — i.e. `package_dir`'s enclosing `node_modules/`.
        /// `<dep_modules_dir>/.bin` is prepended to PATH so the
        /// postinstall can call binaries declared in the dep's own
        /// `dependencies`. See `link_dep_bins` for the write side.
        dep_modules_dir: std::path::PathBuf,
        manifest: aube_manifest::PackageJson,
        cache_entry: Option<SideEffectsCacheEntry>,
    }

    let mut jobs: Vec<BuildJob> = Vec::new();
    for (dep_path, pkg) in &graph.packages {
        if let Some(selected) = selected_names {
            // Selective mode: user named this dep explicitly, so
            // bypass the policy. Match by `pkg.name` (the in-tree
            // alias when one is configured), matching pnpm's
            // `pnpm rebuild <name>`.
            if !selected.contains(&pkg.name) {
                continue;
            }
        } else {
            // Use registry_name(), not pkg.name. pkg.name is the in-tree
            // alias (`h3-safe`). Real package is `h3`. Allowlist entry for
            // `h3` would miss if we checked against the alias. Attacker
            // writes `"h3-safe": "npm:h3@0.19.0"` to sneak a denied pkg
            // through the allowlist. registry_name() strips alias back to
            // real name.
            let source_key = pkg.source_approval_key();
            let git_repository_key = pkg.git_repository_approval_key();
            match policy.decide_package_with_git_repository(
                pkg.registry_name(),
                &pkg.version,
                source_key.as_deref(),
                git_repository_key.as_deref(),
            ) {
                aube_scripts::AllowDecision::Allow => {}
                aube_scripts::AllowDecision::Deny | aube_scripts::AllowDecision::Unspecified => {
                    continue;
                }
            }
        }
        let package_dir = materialized_pkg_dir(
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            placements,
        );
        if !package_dir.exists() {
            tracing::debug!(
                "allowBuilds: skipping {} — {} not on disk",
                pkg.name,
                package_dir.display()
            );
            continue;
        }
        // With the global virtual store on Windows, changing directory through
        // an NTFS junction preserves the logical `.aube/<dep_path>` path.
        // Native build tools such as
        // node-gyp can then resolve a dependency to its graph-hashed GVS path
        // but interpret that path relative to the unhashed local `.aube/`
        // namespace, leaving an apparently missing `node_api.gyp`. POSIX
        // `getcwd` resolves the outer symlink and masks the same mismatch.
        // Enter the physical shared-store directory explicitly so the script
        // cwd and every nested dependency use the same namespace.
        let package_dir = if canonicalize_package_dir {
            lifecycle_package_dir(&package_dir, true)
                .await
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!(
                        "failed to resolve isolated package directory for {} at {}",
                        pkg.name,
                        package_dir.display()
                    )
                })?
        } else {
            package_dir
        };
        // Read the dep's `package.json` directly from its materialized
        // location. Previously we looked it up via `package_indices`,
        // but the fetch phase now skips `load_index` for packages
        // whose virtual-store entry already exists (which is every
        // package on a no-op re-install), so the map is sparse and
        // many dep_paths legitimately won't have an entry. The
        // on-disk file is hardlinked to the same bytes the store
        // would have pointed us at.
        //
        // `NotFound` is the only error we swallow here: some packages
        // legitimately ship without a top-level `package.json` (or
        // the field gets stripped by linkers that treat the virtual
        // store as opaque), and we shouldn't fail the install over
        // that. Every other I/O error — permission denied, disk
        // corruption, short reads — surfaces as a hard failure so
        // the user sees the real problem instead of a silently
        // skipped `node-gyp rebuild` or similar.
        let pkg_json_path = package_dir.join("package.json");
        let pkg_json_content = match std::fs::read_to_string(&pkg_json_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(miette!(
                    "failed to read package.json for {} at {}: {}",
                    pkg.name,
                    pkg_json_path.display(),
                    e
                ));
            }
        };
        let dep_manifest = aube_manifest::PackageJson::parse(&pkg_json_path, pkg_json_content)
            .map_err(miette::Report::new)
            .wrap_err_with(|| {
                format!(
                    "failed to parse package.json for {}{}",
                    pkg.name,
                    crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)
                )
            })?;
        // `has_dep_lifecycle_work` also accounts for the implicit
        // `node-gyp rebuild` fallback: a package with a top-level
        // `binding.gyp` and no `install`/`preinstall` script still has
        // work to run, and pre-filtering on `scripts` alone would drop
        // it before the fan-out even saw it.
        if !aube_scripts::has_dep_lifecycle_work(&package_dir, &dep_manifest) {
            continue;
        }
        let cache_entry = side_effects_cache
            .root()
            .map(|root| SideEffectsCacheEntry::new(root, &pkg.name, &pkg.version, &package_dir))
            .transpose()?;
        let dep_modules_dir = dep_modules_dir_for(&package_dir, &pkg.name);
        jobs.push(BuildJob {
            name: pkg.name.clone(),
            registry_name: pkg.registry_name().to_string(),
            version: pkg.version.clone(),
            source_key: pkg.source_approval_key(),
            git_repository_key: pkg.git_repository_approval_key(),
            package_dir,
            dep_modules_dir,
            manifest: dep_manifest,
            cache_entry,
        });
    }

    if jobs.is_empty() {
        return Ok(DepLifecycleOutcome::default());
    }

    // Pass 2 (parallel, bounded): fan out across `child_concurrency`
    // concurrent workers. Inside one job the three hooks
    // (preinstall → install → postinstall) still run sequentially —
    // pnpm's execution model is "at most N packages building in
    // parallel," not "at most N scripts running," so hook ordering
    // within a single package is preserved.
    //
    // Cancellation on first failure uses `JoinSet`, which aborts every
    // outstanding task when it's dropped. A plain `Vec<JoinHandle>`
    // would NOT be safe here — dropping a `tokio::spawn` handle lets
    // the task keep running detached, so a failing script would
    // silently leave N siblings still executing `postinstall` against
    // the user's machine after the install returned an error.
    // `join_next` also surfaces whichever task fails first rather than
    // waiting for the longest-running one to finish.
    let concurrency = child_concurrency.max(1);
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency));
    let project_dir = project_dir.to_path_buf();
    let modules_dir_name = modules_dir_name.to_string();
    let should_restore_side_effects_cache = side_effects_cache.should_restore();
    let should_save_side_effects_cache = side_effects_cache.should_save();
    let overwrite_side_effects_cache = side_effects_cache.overwrite_existing();
    let jail_policy = std::sync::Arc::new((*jail_policy).clone());
    let mut set: tokio::task::JoinSet<miette::Result<DepLifecycleOutcome>> =
        tokio::task::JoinSet::new();
    for job in jobs {
        let sem = semaphore.clone();
        let project_dir = project_dir.clone();
        let modules_dir_name = modules_dir_name.clone();
        let jail_policy = jail_policy.clone();
        let task = crate::dep_chain::scope_current(async move {
            let _permit = sem.acquire().await.unwrap();
            if should_restore_side_effects_cache && let Some(cache_entry) = job.cache_entry.clone()
            {
                let package_dir = job.package_dir.clone();
                let restore_result = tokio::task::spawn_blocking(move || {
                    cache_entry.restore_if_available(&package_dir)
                })
                .await
                .map_err(|e| {
                    miette!(
                        "side-effects-cache restore task panicked for {}@{}: {e}",
                        job.name,
                        job.version
                    )
                })?;
                match restore_result? {
                    SideEffectsCacheRestore::Restored => {
                        return Ok(DepLifecycleOutcome {
                            package_contents_changed: true,
                            ..Default::default()
                        });
                    }
                    SideEffectsCacheRestore::AlreadyApplied => {
                        return Ok(DepLifecycleOutcome::default());
                    }
                    SideEffectsCacheRestore::Miss => {}
                }
            }
            // Put a cheap lazy node-gyp shim behind the dep's own `.bin`.
            // Most lifecycle scripts never invoke node-gyp, so eagerly
            // installing its dependency tree here adds avoidable network and
            // linking work. The shim bootstraps on first execution and still
            // covers indirect calls from JS build helpers.
            let dep_bin_dir = job.dep_modules_dir.join(".bin");
            let node_gyp_bin_dir = node_gyp_bootstrap::lazy_shim_bin_dir(&dep_bin_dir)?;
            let tool_dirs: Vec<&std::path::Path> = node_gyp_bin_dir
                .as_deref()
                .map(|p| vec![p])
                .unwrap_or_default();
            let jail = jail_policy.jail_for(
                &job.registry_name,
                &job.version,
                job.source_key.as_deref(),
                job.git_repository_key.as_deref(),
                &job.package_dir,
                &project_dir,
            );
            let _jail_home_cleanup = jail.as_ref().map(aube_scripts::ScriptJailHomeCleanup::new);
            let mut ran_here = 0usize;
            for hook in aube_scripts::DEP_LIFECYCLE_HOOKS {
                let did_run = aube_scripts::run_dep_hook(
                    &job.package_dir,
                    &job.dep_modules_dir,
                    &project_dir,
                    &modules_dir_name,
                    &job.manifest,
                    hook,
                    &tool_dirs,
                    jail.as_ref(),
                )
                .await
                .map_err(|e| {
                    miette!(
                        "lifecycle script {} failed for {}@{}: {}",
                        hook.script_name(),
                        job.name,
                        job.version,
                        e
                    )
                })?;
                if did_run {
                    tracing::debug!(
                        "ran {} for {}@{}",
                        hook.script_name(),
                        job.name,
                        job.version
                    );
                    ran_here += 1;
                }
            }
            if should_save_side_effects_cache
                && ran_here > 0
                && let Some(cache_entry) = job.cache_entry.clone()
            {
                let package_dir = job.package_dir.clone();
                let save_result = tokio::task::spawn_blocking(move || {
                    cache_entry.save(&package_dir, overwrite_side_effects_cache)
                })
                .await
                .map_err(|e| {
                    miette!(
                        "side-effects-cache save task panicked for {}@{}: {e}",
                        job.name,
                        job.version
                    )
                })
                .and_then(|r| r);
                if let Err(e) = save_result {
                    tracing::debug!(
                        "side-effects-cache: ignoring cache save error for {}@{}: {e}",
                        job.name,
                        job.version
                    );
                }
            }
            Ok(DepLifecycleOutcome {
                scripts_run: ran_here,
                package_contents_changed: ran_here > 0,
            })
        });
        let task = crate::runtime::scope_current(task);
        let task = aube_scripts::scope_current(task);
        set.spawn(task);
    }

    let mut outcome = DepLifecycleOutcome::default();
    while let Some(res) = set.join_next().await {
        // `?` on the outer `Result` propagates a real task-level panic
        // (tokio's `JoinError`); `?` on the inner `miette::Result`
        // propagates a script failure. Either way, the function
        // returns, `set` is dropped, and the remaining in-flight
        // scripts are aborted before they can scribble on disk.
        let job_outcome = res.into_diagnostic()??;
        outcome.scripts_run += job_outcome.scripts_run;
        outcome.package_contents_changed |= job_outcome.package_contents_changed;
    }
    Ok(outcome)
}

async fn lifecycle_package_dir(
    package_dir: &std::path::Path,
    canonicalize: bool,
) -> std::io::Result<std::path::PathBuf> {
    if canonicalize {
        let package_dir = package_dir.to_path_buf();
        tokio::task::spawn_blocking(move || crate::dirs::canonicalize(&package_dir))
            .await
            .map_err(std::io::Error::other)?
    } else {
        Ok(package_dir.to_path_buf())
    }
}

/// Verify + import + validate + save-index for a freshly fetched
/// tarball. Shared between the lockfile-driven fetch path and the
/// no-lockfile streaming fetch path so both honor the same integrity
/// and content-check settings. Runs inside `spawn_blocking` — no
/// async in this function.
#[allow(clippy::too_many_arguments)]
pub(super) fn import_verified_tarball(
    store: &aube_store::Store,
    bytes: &[u8],
    display_name: &str,
    registry_name: &str,
    version: &str,
    integrity: Option<&str>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
    // The caller already matched `bytes` against `integrity`.
    already_verified: bool,
    committed_fingerprint: Option<&str>,
) -> miette::Result<aube_store::PackageIndex> {
    if verify_integrity {
        if let Some(expected) = integrity {
            aube_store::verify_integrity(bytes, expected).map_err(|e| {
                miette!(
                    "{display_name}@{version}: {e}{}",
                    crate::dep_chain::format_chain_for(registry_name, version)
                )
            })?;
        } else if strict_integrity {
            // strict-store-integrity=true opts the user into
            // fail-closed. Default is off so ecosystem parity with
            // pnpm stays intact. A registry proxy that strips
            // dist.integrity will no longer slip past silently when
            // strict is on.
            return Err(miette!(
                "{display_name}@{version}: registry response has no `dist.integrity` and `strict-store-integrity` is on. Refusing to import unverified bytes.{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            ));
        } else {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_MISSING_INTEGRITY,
                "{display_name}@{version}: registry response has no `dist.integrity`, importing without content verification. Set `strict-store-integrity=true` to refuse instead."
            );
        }
    }
    let index = store.import_tarball(bytes).map_err(|e| {
        miette!(
            "failed to import {display_name}@{version}: {e}{}",
            crate::dep_chain::format_chain_for(registry_name, version)
        )
    })?;
    // strictStorePkgContentCheck: cross-check the freshly stored
    // package.json against the resolver-asserted (name, version)
    // before the index is cached or returned to the linker. Validate
    // against `registry_name` — the real package name that appears
    // in the tarball's own `package.json` — not the alias, or this
    // would fail every npm-aliased entry.
    if strict_pkg_content_check {
        aube_store::validate_pkg_content(&index, registry_name, version).map_err(|e| {
            miette!(
                "{display_name}@{version}: {e}{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            )
        })?;
    }
    if integrity.is_some() && (verify_integrity || already_verified) {
        check_package_files(
            &index,
            display_name,
            registry_name,
            version,
            committed_fingerprint,
        )?;
    }
    // Cache under `registry_name` so two aliases of the same real
    // package hit the same on-disk index file and avoid redundant
    // fetches. When `integrity` is `Some` the filename carries a
    // `+<hex>` suffix that discriminates same-(name, version)
    // tarballs from different sources; when `None` falls back to the
    // plain name@version key so warm installs still find the cache
    // on integrity-stripping proxies.
    if let Err(e) = store.save_index(registry_name, version, integrity, &index) {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
            "Failed to cache index for {display_name}@{version}: {e}"
        );
    }
    Ok(index)
}

/// Fail when a tarball that matched `integrity` holds other files than the
/// lockfile's `filesFingerprint` commits to.
fn check_package_files(
    index: &aube_store::PackageIndex,
    display_name: &str,
    registry_name: &str,
    version: &str,
    committed: Option<&str>,
) -> miette::Result<()> {
    let Some(committed) = committed else {
        return Ok(());
    };
    if aube_store::store_rewrites_content() {
        return Ok(());
    }
    let fingerprint = aube_store::index_files(index)
        .map_err(|e| miette!("failed to fingerprint {display_name}@{version}: {e}"))?
        .fingerprint;
    if fingerprint == committed {
        return Ok(());
    }
    Err(miette!(
        code = aube_codes::errors::ERR_AUBE_FILES_FINGERPRINT_MISMATCH,
        "{display_name}@{version}: the tarball matches its integrity, but its files have fingerprint {fingerprint} and the lockfile commits {committed}{}",
        crate::dep_chain::format_chain_for(registry_name, version)
    ))
}

/// Run `import_verified_tarball_streamed` on the blocking pool.
/// Centralizes the spawn_blocking + clone + into_diagnostic dance
/// that both fetch branches duplicate. Returns (index, elapsed)
/// so callers can record import phase time without rebuilding the
/// stopwatch outside.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_import_on_blocking(
    store: std::sync::Arc<aube_store::Store>,
    bytes: bytes::Bytes,
    streamed_digest: Option<[u8; 64]>,
    display_name: String,
    registry_name: String,
    version: String,
    integrity: Option<String>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
) -> miette::Result<(aube_store::PackageIndex, std::time::Duration)> {
    use miette::IntoDiagnostic;
    // Read here: the blocking thread is outside the install's task scope.
    let committed = integrity
        .as_deref()
        .and_then(crate::dep_chain::committed_files);
    tokio::task::spawn_blocking(move || -> miette::Result<_> {
        let import_start = std::time::Instant::now();
        let index = import_verified_tarball_streamed(
            &store,
            &bytes,
            streamed_digest.as_ref(),
            &display_name,
            &registry_name,
            &version,
            integrity.as_deref(),
            verify_integrity,
            strict_integrity,
            strict_pkg_content_check,
            committed.as_deref(),
        )?;
        Ok((index, import_start.elapsed()))
    })
    .await
    .into_diagnostic()?
}

/// Streaming-aware variant of [`import_verified_tarball`]. When
/// `streamed_sha512` is `Some`, the SRI is verified against the
/// precomputed digest and the buffered hash pass is skipped. When
/// the SRI uses a non-SHA-512 algo (legacy), the buffered fallback
/// re-hashes with the right algo. `None` is identical to calling
/// `import_verified_tarball` directly.
#[allow(clippy::too_many_arguments)]
pub(super) fn import_verified_tarball_streamed(
    store: &aube_store::Store,
    bytes: &[u8],
    streamed_sha512: Option<&[u8; 64]>,
    display_name: &str,
    registry_name: &str,
    version: &str,
    integrity: Option<&str>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
    committed_fingerprint: Option<&str>,
) -> miette::Result<aube_store::PackageIndex> {
    let already_verified = match (verify_integrity, streamed_sha512, integrity) {
        (true, Some(digest), Some(expected)) => {
            aube_store::verify_precomputed_sha512(digest, expected).map_err(|e| {
                miette!(
                    "{display_name}@{version}: {e}{}",
                    crate::dep_chain::format_chain_for(registry_name, version)
                )
            })?
        }
        _ => false,
    };
    import_verified_tarball(
        store,
        bytes,
        display_name,
        registry_name,
        version,
        integrity,
        verify_integrity && !already_verified,
        strict_integrity,
        strict_pkg_content_check,
        already_verified,
        committed_fingerprint,
    )
}

/// Upper bound on tarball body bytes buffered across every in-flight
/// download, from arrival until their import has read them. Without it, the fetch limiter's
/// 256 concurrent downloads could each hold up to the 1 MiB streaming
/// threshold.
const BUFFERED_BODY_BUDGET: u64 = 64 << 20;
static BUFFERED_BODY_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One download's share of [`BUFFERED_BODY_BUDGET`]. It moves into the
/// import with the buffered chunks and is returned when the import finishes,
/// or when a download ends without one.
#[derive(Default)]
struct BufferedBodyBytes(u64);

impl BufferedBodyBytes {
    /// Reserve `len` more bytes, or return `false` without reserving when
    /// that would exceed the budget.
    fn try_add(&mut self, len: u64) -> bool {
        use std::sync::atomic::Ordering;
        let reserved = BUFFERED_BODY_BYTES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                held.checked_add(len)
                    .filter(|&next| next <= BUFFERED_BODY_BUDGET)
            })
            .is_ok();
        if reserved {
            self.0 += len;
        }
        reserved
    }

    fn release(&mut self) {
        BUFFERED_BODY_BYTES.fetch_sub(
            std::mem::take(&mut self.0),
            std::sync::atomic::Ordering::AcqRel,
        );
    }
}

impl Drop for BufferedBodyBytes {
    fn drop(&mut self) {
        self.release();
    }
}

/// Fetch + import in one streaming pass. HTTP body chunks pipe through
/// SHA-512 hasher + a bounded channel into a blocking task that runs
/// gz+tar+CAS as bytes arrive. Bodies under 1 MiB are buffered whole
/// before the import starts, within `BUFFERED_BODY_BUDGET` across all
/// downloads; past that, RSS is bounded by the buffered prefix plus the
/// current tar entry, not the full tarball. SHA-512
/// verifies AFTER import: CAS files use
/// content-addressed BLAKE3 paths so a verify mismatch leaves orphan
/// shards but no package_index referencing them.
///
/// On by default. AUBE_DISABLE_TARBALL_STREAM=1 forces the buffered
/// path. Non-SHA-512 SRI auto-falls-back since streaming verify can't
/// re-hash with another algo.
#[allow(clippy::too_many_arguments)]
/// Error from [`fetch_and_import_tarball_streaming`] that
/// preserves whether the underlying registry call hit upstream
/// backpressure (HTTP 429/502/503/504/timeout). Callers feed
/// `is_throttle` into
/// [`aube_util::adaptive::AdaptivePermit::record_throttle`] so the
/// AIMD halving path actually fires when registries push back.
/// `From<TarballStreamErr> for miette::Report` lets `?` keep
/// working at sites that don't care about the distinction.
pub(super) struct TarballStreamErr {
    pub report: miette::Report,
    pub is_throttle: bool,
    /// The body read failed mid-stream on the wire (connection reset,
    /// truncated body, decode error). Nothing about the package is wrong,
    /// so callers retry through the buffered fetch, which re-requests the
    /// whole body with backoff.
    pub retryable: bool,
    /// The server went quiet mid-body. The registry did not ask us to slow
    /// down, so the refetch goes out without the retry backoff.
    pub stalled: bool,
}

impl From<TarballStreamErr> for miette::Report {
    fn from(e: TarballStreamErr) -> Self {
        e.report
    }
}

/// Decide whether a failed stream is refetched through the buffered path,
/// and wait out the backoff first (skipped after a stall). Returns `false`
/// when the error is not a wire error or `fetchRetries` is 0, so the caller
/// reports it.
pub(super) async fn retry_stream_via_buffered_fetch(
    client: &aube_registry::client::RegistryClient,
    err: &TarballStreamErr,
    display_name: &str,
    version: &str,
) -> bool {
    if !err.retryable || client.fetch_retries() == 0 {
        return false;
    }
    let wait = if err.stalled {
        std::time::Duration::ZERO
    } else {
        client.first_retry_backoff()
    };
    tracing::warn!(
        backoff_ms = wait.as_millis() as u64,
        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
        "retrying {display_name}@{version} through the buffered fetch after a stream error: {}",
        err.report
    );
    tokio::time::sleep(wait).await;
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_and_import_tarball_streaming(
    client: &aube_registry::client::RegistryClient,
    store: &std::sync::Arc<aube_store::Store>,
    url: &str,
    display_name: &str,
    registry_name: &str,
    version: &str,
    integrity: Option<&str>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
) -> Result<(aube_store::PackageIndex, u64, Option<String>), TarballStreamErr> {
    use sha2::Digest;

    // Local-error helper. Anything we observe past the response
    // headers (chunk read errors are an exception, see below) is
    // either local IO, hash mismatch, or content validation —
    // none of which respond to backing off the registry, so they
    // should not trip the AIMD throttle path.
    let local = |report: miette::Report| TarballStreamErr {
        report,
        is_throttle: false,
        retryable: false,
        stalled: false,
    };
    // Network-error helper, used for chunk read errors during
    // body streaming. Connection resets, read timeouts and stalls
    // mid-body are the same kind of upstream signal as a 503 reply.
    let net = |e: aube_registry::Error, ctx: miette::Report| TarballStreamErr {
        is_throttle: e.is_throttle(),
        retryable: matches!(
            e,
            aube_registry::Error::Http(_) | aube_registry::Error::BodyStalled { .. }
        ),
        stalled: matches!(e, aube_registry::Error::BodyStalled { .. }),
        report: ctx,
    };

    let mut resp = client.start_tarball_stream(url).await.map_err(|e| {
        let is_throttle = e.is_throttle();
        TarballStreamErr {
            report: miette!(
                "failed to fetch {display_name}@{version}: {e}{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            ),
            is_throttle,
            // The request itself already retried inside `start_tarball_stream`.
            retryable: false,
            stalled: false,
        }
    })?;

    let cap = client.tarball_max_bytes();
    let (chunk_tx, chunk_rx) =
        tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(8);

    let store_for_import = store.clone();
    let display_for_import = display_name.to_string();
    let version_for_import = version.to_string();
    let registry_for_import = registry_name.to_string();
    // The reservation travels with the buffered chunks into the import, so
    // bytes still queued for a blocking thread keep counting against the
    // budget until the import has read them or is dropped.
    let mut start_import = Some(
        move |buffered: Vec<bytes::Bytes>, reservation: BufferedBodyBytes| {
            tokio::task::spawn_blocking(move || {
                let _reservation = reservation;
                let reader = aube_util::io::ChunkReader::with_buffered(buffered, chunk_rx);
                store_for_import.import_tarball_reader(reader).map_err(|e| {
                    miette!(
                        "failed to import {display_for_import}@{version_for_import}: {e}{}",
                        crate::dep_chain::format_chain_for(
                            &registry_for_import,
                            &version_for_import
                        )
                    )
                })
            })
        },
    );
    // The import runs on the blocking pool, which Linux caps at 8 threads
    // shared with package materialization. Started at the first chunk, an
    // import held its thread for the whole download, mostly idle on the
    // network, and materialization fell behind until downloads ended. So
    // the body is buffered here until it ends or passes this size; most
    // tarballs are tens of KB, and only large ones still stream. A download
    // that would take the process-wide buffered total past its budget starts
    // streaming at once instead.
    const STREAM_AFTER_BYTES: u64 = 1 << 20;
    let mut buffered: Vec<bytes::Bytes> = Vec::new();
    let mut reservation = BufferedBodyBytes::default();
    let mut import_handle: Option<
        tokio::task::JoinHandle<miette::Result<aube_store::PackageIndex>>,
    > = None;

    // Hash every byte the server sent, regardless of whether the
    // import task consumed them. tar end-of-archive can fire before
    // gzip padding finishes streaming. importer drops rx, send fails,
    // but SHA-512 still has to cover the full body or partial-stream
    // SRI passes when verify is on.
    let mut hasher = sha2::Sha512::new();
    let mut total: u64 = 0;
    let mut chunk_tx = Some(chunk_tx);
    let stream_err: Option<aube_registry::Error> = loop {
        match client.next_tarball_chunk(&mut resp, url).await {
            Ok(Some(chunk)) => {
                if cap > 0 && total.saturating_add(chunk.len() as u64) > cap {
                    if import_handle.is_some()
                        && let Some(tx) = chunk_tx.as_ref()
                    {
                        let _ = tx
                            .send(Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("tarball body exceeds cap {cap}"),
                            )))
                            .await;
                    }
                    break Some(aube_registry::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("tarball body exceeds cap {cap}"),
                    )));
                }
                total += chunk.len() as u64;
                hasher.update(&chunk);
                if import_handle.is_none() {
                    let fits = reservation.try_add(chunk.len() as u64);
                    buffered.push(chunk);
                    if !fits || total >= STREAM_AFTER_BYTES {
                        import_handle = start_import.take().map(|start| {
                            start(
                                std::mem::take(&mut buffered),
                                std::mem::take(&mut reservation),
                            )
                        });
                    }
                } else if let Some(tx) = chunk_tx.as_ref()
                    && tx.send(Ok(chunk)).await.is_err()
                {
                    // Import task closed the channel (tar EOF hit).
                    // Drop the sender and keep draining the response
                    // so SHA-512 covers the full tarball body.
                    chunk_tx = None;
                }
            }
            Ok(None) => break None,
            Err(e) => {
                if import_handle.is_some()
                    && let Some(tx) = chunk_tx.as_ref()
                {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                }
                break Some(e);
            }
        }
    };
    drop(chunk_tx);

    // A body that ended below the streaming threshold is imported whole;
    // a failed stream that never reached it is not imported at all.
    if import_handle.is_none()
        && stream_err.is_none()
        && let Some(start) = start_import.take()
    {
        import_handle = Some(start(buffered, std::mem::take(&mut reservation)));
    }
    // A stream that failed before its import started returns its bytes here.
    drop(reservation);
    let import_result = match import_handle {
        Some(handle) => Some(handle.await.into_diagnostic().map_err(local)?),
        None => None,
    };
    if let Some(e) = stream_err {
        // Stash the Display rendering before `net` consumes `e`
        // for `is_throttle()` — the user-facing diagnostic must
        // still name the underlying cause (timeout, status 503,
        // connection reset). Dropping it would leave triage with
        // a bare "stream error for foo@1.2.3".
        let cause = e.to_string();
        return Err(net(
            e,
            miette!(
                "stream error for {display_name}@{version}: {cause}{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            ),
        ));
    }
    // A clean stream always starts the import above.
    let Some(import_result) = import_result else {
        return Err(local(miette!(
            "{display_name}@{version}: tarball import never started"
        )));
    };
    let mut index = import_result.map_err(local)?;

    let mut sha512 = [0u8; 64];
    sha512.copy_from_slice(&hasher.finalize()[..]);
    let computed_integrity = integrity
        .is_none()
        .then(|| aube_store::sha512_integrity_from_digest(&sha512));

    if verify_integrity {
        if let Some(expected) = integrity {
            // Returns true on SHA-512 match, false on non-SHA-512 algo.
            // Streaming path can't fall back to re-hash with another
            // algo (no buffered bytes), so non-SHA-512 SRI bails and
            // the caller falls back to the buffered path.
            let matched =
                aube_store::verify_precomputed_sha512(&sha512, expected).map_err(|e| {
                    local(miette!(
                        "{display_name}@{version}: {e}{}",
                        crate::dep_chain::format_chain_for(registry_name, version)
                    ))
                })?;
            if !matched {
                return Err(local(miette!(
                    "{display_name}@{version}: SRI uses non-SHA-512 algo, streaming path cannot re-hash. Set AUBE_DISABLE_TARBALL_STREAM=1 to force buffered fetch{}",
                    crate::dep_chain::format_chain_for(registry_name, version)
                )));
            }
        } else if strict_integrity {
            return Err(local(miette!(
                "{display_name}@{version}: registry response has no `dist.integrity` and `strict-store-integrity` is on. Refusing to import unverified bytes.{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            )));
        } else {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_MISSING_INTEGRITY,
                "{display_name}@{version}: registry response has no `dist.integrity`, importing without content verification. Set `strict-store-integrity=true` to refuse instead."
            );
        }
    }

    if strict_pkg_content_check {
        aube_store::validate_pkg_content(&index, registry_name, version).map_err(|e| {
            local(miette!(
                "{display_name}@{version}: {e}{}",
                crate::dep_chain::format_chain_for(registry_name, version)
            ))
        })?;
    }

    if let Some(integrity) = integrity
        .filter(|_| verify_integrity)
        .or(computed_integrity.as_deref())
    {
        // Fingerprinting reads manifests from the store, off the async worker.
        if let Some(committed) = crate::dep_chain::committed_files(integrity) {
            let (display, registry, version) = (
                display_name.to_string(),
                registry_name.to_string(),
                version.to_string(),
            );
            index = tokio::task::spawn_blocking(move || {
                check_package_files(&index, &display, &registry, &version, Some(&committed))
                    .map(|()| index)
            })
            .await
            .map_err(|e| local(miette!("fingerprint task failed: {e}")))?
            .map_err(local)?;
        }
    }

    let cache_integrity = integrity.or(computed_integrity.as_deref());
    if let Err(e) = store.save_index(registry_name, version, cache_integrity, &index) {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
            "Failed to cache index for {display_name}@{version}: {e}"
        );
    }

    Ok((index, total, computed_integrity))
}

pub(super) fn validate_required_scripts(
    project_dir: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    required: &[String],
) -> miette::Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let mut missing = Vec::new();
    collect_missing_required_scripts(".", manifest, required, &mut missing);
    for pkg_dir in aube_workspace::find_workspace_packages(project_dir)
        .map_err(|e| miette!("failed to discover workspace packages: {e}"))?
    {
        let manifest_path = pkg_dir.join("package.json");
        let pkg_manifest = aube_manifest::PackageJson::from_path(&manifest_path)
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to read {}", manifest_path.display()))?;
        let label = pkg_manifest
            .name
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| {
                pkg_dir
                    .strip_prefix(project_dir)
                    .unwrap_or(&pkg_dir)
                    .display()
                    .to_string()
            });
        collect_missing_required_scripts(&label, &pkg_manifest, required, &mut missing);
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(miette!(
            "requiredScripts check failed:\n{}",
            missing
                .into_iter()
                .map(|(pkg, script)| format!("  - {pkg} is missing `{script}`"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
    }
}

fn collect_missing_required_scripts(
    label: &str,
    manifest: &aube_manifest::PackageJson,
    required: &[String],
    missing: &mut Vec<(String, String)>,
) {
    for script in required {
        if !manifest.scripts.contains_key(script) {
            missing.push((label.to_string(), script.clone()));
        }
    }
}

/// One dependency whose build scripts were skipped because it's not
/// on the `allowBuilds` allowlist. `suspicions` is the result of
/// running the content sniff against the dep's lifecycle script
/// bodies; empty when the scripts looked clean (the common case).
/// The sniff is derived from the live materialized tree and not
/// persisted to install state.
#[derive(Debug, Clone)]
pub(in crate::commands::install) struct UnreviewedBuild {
    pub spec_key: String,
    pub suspicions: Vec<aube_scripts::Suspicion>,
}

pub(super) fn unreviewed_dep_builds(
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: &aube_scripts::BuildPolicy,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
) -> miette::Result<Vec<UnreviewedBuild>> {
    let mut unreviewed = Vec::new();
    for (dep_path, pkg) in &graph.packages {
        let source_key = pkg.source_approval_key();
        let git_repository_key = pkg.git_repository_approval_key();
        if !matches!(
            policy.decide_package_with_git_repository(
                pkg.registry_name(),
                &pkg.version,
                source_key.as_deref(),
                git_repository_key.as_deref(),
            ),
            aube_scripts::AllowDecision::Unspecified
        ) {
            continue;
        }
        let package_dir = materialized_pkg_dir(
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            placements,
        );
        if !package_dir.exists() {
            continue;
        }
        let pkg_json_path = package_dir.join("package.json");
        let pkg_json_content = match std::fs::read_to_string(&pkg_json_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(miette!(
                    "failed to read package.json for {} at {}: {}",
                    pkg.name,
                    pkg_json_path.display(),
                    e
                ));
            }
        };
        let dep_manifest = aube_manifest::PackageJson::parse(&pkg_json_path, pkg_json_content)
            .map_err(miette::Report::new)
            .wrap_err_with(|| {
                format!(
                    "failed to parse package.json for {}{}",
                    pkg.name,
                    crate::dep_chain::format_chain_for(&pkg.name, &pkg.version)
                )
            })?;
        if aube_scripts::has_dep_lifecycle_work(&package_dir, &dep_manifest) {
            unreviewed.push(UnreviewedBuild {
                spec_key: pkg.source_approval_key().unwrap_or_else(|| pkg.spec_key()),
                suspicions: aube_scripts::sniff_lifecycle(&dep_manifest),
            });
        }
    }
    unreviewed.sort_by(|a, b| a.spec_key.cmp(&b.spec_key));
    unreviewed.dedup_by(|a, b| a.spec_key == b.spec_key);
    Ok(unreviewed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_body_budget_refuses_past_the_cap_and_frees_on_drop() {
        let mut first = BufferedBodyBytes::default();
        assert!(first.try_add(BUFFERED_BODY_BUDGET));
        let mut second = BufferedBodyBytes::default();
        assert!(!second.try_add(1), "budget is full");
        drop(first);
        assert!(
            second.try_add(1),
            "dropping a reservation returns its bytes"
        );
        second.release();
        assert!(second.try_add(BUFFERED_BODY_BUDGET));
    }

    #[tokio::test]
    async fn global_virtual_store_lifecycle_uses_physical_package_dir() {
        let temp = tempfile::tempdir().unwrap();
        let physical = temp
            .path()
            .join("shared-store")
            .join("pkg@1.0.0")
            .join("node_modules")
            .join("pkg");
        std::fs::create_dir_all(&physical).unwrap();
        let logical = temp
            .path()
            .join("project")
            .join("node_modules")
            .join(".aube")
            .join("pkg@1.0.0");
        std::fs::create_dir_all(logical.parent().unwrap()).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            physical.parent().and_then(std::path::Path::parent).unwrap(),
            &logical,
        )
        .unwrap();
        #[cfg(windows)]
        {
            let target = physical.parent().and_then(std::path::Path::parent).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&logical)
                .arg(target)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let logical_package = logical.join("node_modules/pkg");
        assert_eq!(
            lifecycle_package_dir(&logical_package, true).await.unwrap(),
            crate::dirs::canonicalize(&physical).unwrap()
        );
        assert_eq!(
            lifecycle_package_dir(&logical_package, false)
                .await
                .unwrap(),
            logical_package
        );
    }

    #[test]
    fn pnpm_trusted_dependencies_are_allowed_by_default() {
        let manifest = aube_manifest::PackageJson::default();
        let workspace = aube_manifest::WorkspaceConfig::default();
        let (policy, warnings) = build_policy_from_sources(&manifest, &workspace, false, true);

        assert!(warnings.is_empty());
        assert_eq!(
            policy.decide("esbuild", "0.28.1"),
            aube_scripts::AllowDecision::Allow
        );
        assert_eq!(
            policy.decide("sharp", "0.35.2"),
            aube_scripts::AllowDecision::Allow
        );
        assert_eq!(
            policy.decide("not-on-the-pnpm-trusted-list", "0.28.1"),
            aube_scripts::AllowDecision::Unspecified
        );
    }

    #[test]
    fn explicit_deny_overrides_default_trust() {
        let manifest = manifest_with_allow_build("esbuild", false);
        let workspace = aube_manifest::WorkspaceConfig::default();
        let (policy, warnings) = build_policy_from_sources(&manifest, &workspace, false, true);

        assert!(warnings.is_empty());
        assert_eq!(
            policy.decide("esbuild", "0.28.1"),
            aube_scripts::AllowDecision::Deny
        );
    }

    #[test]
    fn project_deny_overrides_workspace_allow() {
        let manifest = manifest_with_allow_build("esbuild", false);
        let mut workspace = aube_manifest::WorkspaceConfig::default();
        workspace
            .allow_builds
            .insert("esbuild".to_string(), yaml_serde::Value::Bool(true));
        let (policy, warnings) = build_policy_from_sources(&manifest, &workspace, false, true);

        assert!(warnings.is_empty());
        assert_eq!(
            policy.decide("esbuild", "0.28.1"),
            aube_scripts::AllowDecision::Deny
        );
    }

    #[test]
    fn workspace_deny_overrides_default_trust() {
        let manifest = aube_manifest::PackageJson::default();
        let mut workspace = aube_manifest::WorkspaceConfig::default();
        workspace
            .allow_builds
            .insert("esbuild".to_string(), yaml_serde::Value::Bool(false));
        let (policy, warnings) = build_policy_from_sources(&manifest, &workspace, false, true);

        assert!(warnings.is_empty());
        assert_eq!(
            policy.decide("esbuild", "0.28.1"),
            aube_scripts::AllowDecision::Deny
        );
    }

    #[test]
    fn default_trusted_dependencies_can_be_disabled() {
        let manifest = manifest_with_allow_build("native-dep", true);
        let workspace = aube_manifest::WorkspaceConfig::default();
        let trusted = DEFAULT_TRUSTED_DEPENDENCIES
            .first()
            .expect("bundled trust list is not empty");

        let (policy, _) = build_policy_from_sources(&manifest, &workspace, false, true);
        assert_eq!(
            policy.decide(trusted, "1.0.0"),
            aube_scripts::AllowDecision::Allow
        );

        let (policy, _) = build_policy_from_sources(&manifest, &workspace, false, false);
        assert_eq!(
            policy.decide(trusted, "1.0.0"),
            aube_scripts::AllowDecision::Unspecified
        );
        assert_eq!(
            policy.decide("native-dep", "1.0.0"),
            aube_scripts::AllowDecision::Allow
        );
    }

    #[test]
    fn member_allow_build_conflict_denies() {
        let allow_manifest = manifest_with_allow_build("native-dep", true);
        let deny_manifest = manifest_with_allow_build("native-dep", false);
        let workspace = aube_manifest::WorkspaceConfig::default();
        let (policy, warnings) = build_policy_from_manifest_sources(
            [&allow_manifest, &deny_manifest],
            &workspace,
            false,
            true,
        );

        assert!(warnings.is_empty());
        assert_eq!(
            policy.decide("native-dep", "1.0.0"),
            aube_scripts::AllowDecision::Deny
        );
    }

    fn manifest_with_allow_build(name: &str, allow: bool) -> aube_manifest::PackageJson {
        let mut pnpm = serde_json::Map::new();
        let mut allow_builds = serde_json::Map::new();
        allow_builds.insert(name.to_string(), serde_json::Value::Bool(allow));
        pnpm.insert(
            "allowBuilds".to_string(),
            serde_json::Value::Object(allow_builds),
        );

        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .extra
            .insert("pnpm".to_string(), serde_json::Value::Object(pnpm));
        manifest
    }
}
