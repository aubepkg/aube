use crate::progress::InstallProgress;
use aube_lockfile::{DriftStatus, LockfileGraph, LockfileKind};
use jdx_err::{Context, err};
use std::collections::HashMap;
use std::path::Path;

use super::frozen::FrozenMode;
use super::lockfile_dir::{load_lockfile, write_lockfile_dir_remapped};
use super::settings::{
    ResolverConfigInputs, configure_resolver, maybe_cleanup_unused_catalogs,
    stamp_pnpm_config_checksums,
};
use super::workspace::{LoadedLockfile, write_per_project_lockfiles};

pub(super) type ParsedLockfile = Option<LoadedLockfile>;

#[allow(clippy::too_many_arguments)]
pub(super) fn pre_parse_lockfile(
    lockfile_enabled: bool,
    mode: FrozenMode,
    lockfile_dir: &Path,
    lockfile_importer_key: &str,
    manifest: &aube_manifest::PackageJson,
    parse_options: aube_lockfile::ParseOptions,
    selected: Option<LockfileKind>,
    per_project: Option<(&Path, &[(String, aube_manifest::PackageJson)])>,
) -> jdx_err::Result<ParsedLockfile> {
    if !lockfile_enabled || !matches!(mode, FrozenMode::Fix | FrozenMode::Prefer) {
        return Ok(None);
    }
    match load_lockfile(
        lockfile_dir,
        lockfile_importer_key,
        manifest,
        parse_options,
        selected,
        per_project,
    ) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(aube_lockfile::Error::NotFound(_)) => Ok(None),
        Err(e) if active_lockfile_has_conflict_markers(lockfile_dir, selected) => {
            warn_lockfile_conflict_markers(lockfile_dir, &e);
            Ok(None)
        }
        Err(e) => Err(jdx_err::Report::diagnostic(e)).wrap_err("failed to parse lockfile"),
    }
}

pub(super) struct LockfileOnlyInput<'a> {
    pub cwd: &'a Path,
    pub mode: FrozenMode,
    pub lockfile_dir: &'a Path,
    pub lockfile_importer_key: &'a str,
    pub manifest: &'a aube_manifest::PackageJson,
    pub parse_options: aube_lockfile::ParseOptions,
    pub manifests: &'a [(String, aube_manifest::PackageJson)],
    pub per_project_write_selection: Option<&'a std::collections::BTreeSet<String>>,
    pub ws_config: &'a aube_manifest::workspace::WorkspaceConfig,
    pub workspace_catalogs: &'a crate::commands::CatalogMap,
    pub settings_ctx: &'a aube_settings::ResolveCtx<'a>,
    pub dependency_policy: &'a aube_resolver::DependencyPolicy,
    pub lockfile_pre_parse: Option<&'a LoadedLockfile>,
    pub lockfile_conflict_marker_warning_emitted: bool,
    pub existing_for_resolver: Option<&'a LockfileGraph>,
    pub write_kind: LockfileKind,
    pub lockfile_enabled: bool,
    pub lockfile_include_tarball_url: bool,
    pub shared_workspace_lockfile: bool,
    pub has_workspace: bool,
    pub is_workspace_project: bool,
    pub ignore_pnpmfile: bool,
    pub network_mode: aube_registry::NetworkMode,
    pub global_pnpmfile: Option<&'a Path>,
    pub pnpmfile: Option<&'a Path>,
    pub minimum_release_age_override: Option<u64>,
    pub ws_package_versions: &'a HashMap<String, String>,
    pub ignore_scripts: bool,
    pub write_lockfile: bool,
    pub prog_ref: Option<&'a InstallProgress>,
}

pub(super) async fn run_lockfile_only(input: LockfileOnlyInput<'_>) -> jdx_err::Result<()> {
    let LockfileOnlyInput {
        cwd,
        mode,
        lockfile_dir,
        lockfile_importer_key,
        manifest,
        parse_options,
        manifests,
        per_project_write_selection,
        ws_config,
        workspace_catalogs,
        settings_ctx,
        dependency_policy,
        lockfile_pre_parse,
        lockfile_conflict_marker_warning_emitted,
        existing_for_resolver,
        write_kind,
        lockfile_enabled,
        lockfile_include_tarball_url,
        shared_workspace_lockfile,
        has_workspace,
        is_workspace_project,
        ignore_pnpmfile,
        network_mode,
        global_pnpmfile,
        pnpmfile,
        minimum_release_age_override,
        ws_package_versions,
        ignore_scripts,
        write_lockfile,
        prog_ref,
    } = input;
    let selected = crate::commands::selected_lockfile_kind_with_ctx(settings_ctx)
        .map_err(jdx_err::Report::diagnostic)?;

    // `--no-frozen-lockfile` means "always re-resolve", so skip the
    // freshness check entirely in that mode. Otherwise (Prefer, Fix,
    // or CI's auto-Frozen) a fresh lockfile is a no-op — for Fix
    // specifically, "fresh" means "nothing to fix."
    let force_resolve = matches!(mode, FrozenMode::No);
    // Reuse the up-front pre-parse when we already have it so we
    // don't read and parse the same lockfile twice on
    // `--lockfile-only`. The borrowed form is all the freshness
    // check needs — `existing_for_resolver` still points at the
    // same graph for the resolver call below.
    let per_project = (!shared_workspace_lockfile && has_workspace).then_some((cwd, manifests));
    let load = || {
        load_lockfile(
            lockfile_dir,
            lockfile_importer_key,
            manifest,
            parse_options,
            selected,
            per_project,
        )
    };
    let parsed_owned;
    let parsed: Result<&LoadedLockfile, &aube_lockfile::Error> =
        if let Some(loaded) = lockfile_pre_parse {
            Ok(loaded)
        } else {
            parsed_owned = load();
            parsed_owned.as_ref()
        };
    if let Err(e) = parsed
        && !matches!(e, aube_lockfile::Error::NotFound(_))
    {
        if active_lockfile_has_conflict_markers(lockfile_dir, selected) {
            if !lockfile_conflict_marker_warning_emitted {
                warn_lockfile_conflict_markers(lockfile_dir, e);
            }
        } else {
            // Can't hand &Error to jdx_err::Report since Diagnostic
            // is only implemented on owned Error. Re-parse once to
            // get an owned Error value for the Diagnostic path.
            // Slightly wasteful on the error branch, install is
            // about to abort anyway so speed does not matter here.
            // What matters: keeping the source span and miette help
            // text instead of flattening to one line via `{e}`.
            match load() {
                Ok(_) => {
                    // Race: second parse succeeded while first failed.
                    // Surface the observed error text as a best
                    // effort flat message. Extremely unlikely.
                    return Err(err!("failed to parse lockfile: {e}"));
                }
                Err(owned) => {
                    return Err(jdx_err::Report::diagnostic(owned))
                        .wrap_err("failed to parse lockfile");
                }
            }
        }
    }
    let fresh = !force_resolve
        && match parsed {
            Ok(l) => {
                l.conflict.is_none()
                    && matches!(
                        check_patch_drift(cwd, &l.graph, l.kind)?,
                        DriftStatus::Fresh
                    )
            }
            Err(_) => true,
        }
        && matches!(
            parsed,
            Ok(LoadedLockfile { graph: g, kind, .. })
                if matches!(
                    g.check_drift_workspace_with_local_targets_for_kind(
                        manifests,
                        &npm_local_target_manifests(g, *kind, cwd, manifests, is_workspace_project),
                        &ws_config.overrides,
                        &ws_config.ignored_optional_dependencies,
                        workspace_catalogs,
                        is_workspace_project,
                        *kind,
                        per_project.is_some(),
                    ),
                    DriftStatus::Fresh,
                ) && matches!(g.check_catalogs_drift(workspace_catalogs), DriftStatus::Fresh)
                    && matches!(
                        g.check_settings_drift(
                            &super::settings::resolve_lockfile_settings(settings_ctx),
                            *kind,
                        ),
                        DriftStatus::Fresh
                    )
        );
    if fresh {
        tracing::debug!("--lockfile-only: lockfile already up to date");
        if let Some(p) = prog_ref {
            p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
        }
        if !write_lockfile {
            super::control::output(
                super::InstallOutputLevel::Info,
                None,
                "Dry run: lockfile is up to date; fetch/link steps were not run and node_modules were not modified",
            );
            return Ok(());
        }
        super::control::output(
            super::InstallOutputLevel::Info,
            None,
            "Lockfile is up to date, resolution step is skipped",
        );
        return Ok(());
    }
    if let Some(p) = prog_ref {
        p.set_phase("resolving");
    }
    super::control::check_cancelled()?;
    let client =
        std::sync::Arc::new(crate::commands::make_client(cwd).with_network_mode(network_mode));
    let pnpmfile_paths = if ignore_pnpmfile {
        Vec::new()
    } else {
        crate::pnpmfile::ordered_paths(
            crate::pnpmfile::detect_global(cwd, global_pnpmfile).as_deref(),
            crate::pnpmfile::detect(cwd, pnpmfile, ws_config.pnpmfile_path.as_deref()).as_deref(),
        )
    };
    crate::commands::run_pnpmfile_pre_resolution(&pnpmfile_paths, cwd, existing_for_resolver)
        .await?;
    super::control::check_cancelled()?;
    let (read_package_host, read_package_forwarders) =
        match crate::pnpmfile::ReadPackageHostChain::spawn(&pnpmfile_paths, cwd)
            .await
            .wrap_err("failed to start pnpmfile readPackage host")?
        {
            Some((h, f)) => (Some(h), f),
            None => (None, Vec::new()),
        };
    let read_package_hook: Option<Box<dyn aube_resolver::ReadPackageHook>> =
        read_package_host.map(|h| Box::new(h) as Box<dyn aube_resolver::ReadPackageHook>);
    let mut resolver = configure_resolver(
        aube_resolver::Resolver::new(client.clone()),
        cwd,
        manifest,
        ResolverConfigInputs {
            settings_ctx,
            workspace_config: ws_config,
            workspace_catalogs,
            minimum_release_age_override,
            // `lockfile=false` collapses to `None` so the resolver
            // doesn't waste a fetch widening a lockfile that will
            // never be written. With lockfiles enabled, a missing
            // With lockfiles enabled, `write_kind` is either the existing
            // format or the configured creation default.
            target_lockfile_kind: lockfile_enabled.then_some(write_kind),
            dependency_policy: dependency_policy.clone(),
            cache_full_packuments: true,
            ignore_scripts,
        },
        read_package_hook,
    );
    let mut graph = if has_workspace {
        resolver
            .resolve_workspace(manifests, existing_for_resolver, ws_package_versions)
            .await
    } else {
        resolver.resolve(manifest, existing_for_resolver).await
    }
    .map_err(jdx_err::Report::diagnostic)
    .wrap_err("failed to resolve dependencies")?;
    drop(resolver);
    // Drain the readPackage stderr forwarders so every `ctx.log`
    // record they captured during resolve flushes to stdout before
    // afterAllResolved emits its own pnpm:hook records — keeps
    // resolve-time logs strictly ahead of post-resolve logs in the
    // ndjson stream.
    crate::pnpmfile::ReadPackageHostChain::drain_forwarders(read_package_forwarders).await;
    crate::pnpmfile::run_after_all_resolved_chain(&pnpmfile_paths, cwd, &mut graph).await?;
    // Same metadata overlay as the main install path: carry forward
    // what a fresh resolve can't recover from the lockfile on disk
    // (bun's `lockfileVersion`, `license`, per-entry extras), so
    // `--lockfile-only` doesn't churn fields a regular install keeps.
    if let Ok(prior) = parsed {
        graph.overlay_metadata_from(&prior.graph);
    }
    // Same tarball-URL population pass as the main fetch branch —
    // keeps `--lockfile-only` and regular installs byte-identical.
    // Reuses the resolver's `client` (already built above) to avoid
    // re-walking `.npmrc` and rebuilding the rustls client just to
    // construct registry URLs.
    if let Some(format) = super::settings::resolve_pnpm_lockfile_format(settings_ctx) {
        graph.settings.pnpm_lockfile_format = Some(format);
    }
    if lockfile_include_tarball_url {
        let lo_client = client.as_ref();
        graph.settings.lockfile_include_tarball_url = true;
        for pkg in graph.packages.values_mut() {
            if pkg.local_source.is_some() {
                continue;
            }
            // Preserve any URL the parser already captured from an
            // aliased `resolved:` field — deriving from
            // `(registry_name, version)` would also work for
            // aliases but skips a redundant allocation.
            if pkg.tarball_url.is_none() {
                pkg.tarball_url = Some(lo_client.tarball_url(pkg.registry_name(), &pkg.version));
            }
        }
    }
    let lo_write_kind = write_kind;
    if matches!(lo_write_kind, LockfileKind::Pnpm | LockfileKind::Aube) {
        graph.patched_dependencies = crate::patches::read_patched_dependency_hashes(cwd)?;
    }
    // Same runtime-pin recording as the main install path.
    crate::runtime::refresh_lockfile_pin(
        &mut graph,
        manifest,
        crate::runtime::RuntimeSettings::from_ctx(settings_ctx),
        lo_write_kind,
    )
    .await?;
    // Mirror the streaming path: stamp pnpm's config checksums (pnpm-lock
    // only) before the graph hits disk so `--lockfile-only` and a regular
    // install stay byte-identical.
    let lo_local_pnpmfile = if ignore_pnpmfile {
        None
    } else {
        crate::pnpmfile::detect(cwd, pnpmfile, ws_config.pnpmfile_path.as_deref())
    };
    stamp_pnpm_config_checksums(
        &mut graph,
        lo_write_kind,
        manifest,
        settings_ctx,
        lo_local_pnpmfile.as_deref(),
    )
    .await;
    // Annotate the resolved graph with pnpm-parity snapshot metadata
    // (`optional: true`, `transitivePeerDependencies`) so `--lockfile-only`
    // output stays byte-identical to a regular install.
    crate::commands::prepare_resolved_graph_for_lockfile_write(&mut graph);
    if !write_lockfile {
        if let Some(p) = prog_ref {
            p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
        }
        super::control::output(
            super::InstallOutputLevel::Info,
            None,
            format!(
                "Dry run: resolved {} package(s); lockfile and node_modules were not modified",
                graph.packages.len()
            ),
        );
        return Ok(());
    }
    if shared_workspace_lockfile || !has_workspace {
        let lo_written = write_lockfile_dir_remapped(
            lockfile_dir,
            lockfile_importer_key,
            &graph,
            manifest,
            lo_write_kind,
        )
        .map_err(jdx_err::Report::diagnostic)
        .wrap_err("failed to write lockfile")?;
        tracing::debug!(
            "--lockfile-only: wrote {}",
            lo_written
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| lo_written.display().to_string())
        );
    } else {
        write_per_project_lockfiles(
            cwd,
            &graph,
            manifests,
            lo_write_kind,
            per_project_write_selection,
        )?;
    }
    // Prune unused catalog entries *after* the lockfile hits disk —
    // same ordering as the main install path below, so a
    // workspace-yaml write error can't block the command's
    // primary output.
    maybe_cleanup_unused_catalogs(cwd, settings_ctx, workspace_catalogs, &graph.catalogs)?;
    if let Some(p) = prog_ref {
        p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
    }
    super::control::output(
        super::InstallOutputLevel::Info,
        None,
        format!(
            "Lockfile written ({} packages); skipped node_modules linking",
            graph.packages.len()
        ),
    );
    Ok(())
}

pub(super) struct SelectLockfileInput<'a> {
    pub lockfile_enabled: bool,
    pub mode: FrozenMode,
    pub cwd: &'a Path,
    pub lockfile_dir: &'a Path,
    pub lockfile_importer_key: &'a str,
    pub manifest: &'a aube_manifest::PackageJson,
    pub parse_options: aube_lockfile::ParseOptions,
    pub selected: Option<LockfileKind>,
    pub manifests: &'a [(String, aube_manifest::PackageJson)],
    pub ws_config: &'a aube_manifest::workspace::WorkspaceConfig,
    pub workspace_catalogs: &'a crate::commands::CatalogMap,
    pub is_workspace_project: bool,
    pub per_project: Option<(&'a Path, &'a [(String, aube_manifest::PackageJson)])>,
    pub lockfile_pre_parse: Option<&'a LoadedLockfile>,
    pub lockfile_settings: &'a aube_lockfile::LockfileSettings,
}

pub(super) fn select_lockfile_result(
    input: SelectLockfileInput<'_>,
) -> jdx_err::Result<Result<(LockfileGraph, LockfileKind), aube_lockfile::Error>> {
    let SelectLockfileInput {
        lockfile_enabled,
        mode,
        cwd,
        lockfile_dir,
        lockfile_importer_key,
        manifest,
        parse_options,
        selected,
        manifests,
        ws_config,
        workspace_catalogs,
        is_workspace_project,
        per_project,
        lockfile_pre_parse,
        lockfile_settings,
    } = input;
    if !lockfile_enabled {
        tracing::debug!("lockfile=false: skipping lockfile parse, re-resolving");
        return Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())));
    }
    match mode {
        // Always re-resolve.
        FrozenMode::No => Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf()))),
        // Always fall through to re-resolve; `existing_for_resolver`
        // carries the current lockfile (if any) so the resolver
        // reuses locked versions for unchanged specs and only
        // re-resolves entries whose spec drifted.
        FrozenMode::Fix => Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf()))),
        FrozenMode::Frozen => {
            // Use the lockfile, but error out on any drift across all workspace importers.
            let parsed = load_lockfile(
                lockfile_dir,
                lockfile_importer_key,
                manifest,
                parse_options,
                selected,
                per_project,
            );
            if let Ok(LoadedLockfile {
                ref graph,
                kind,
                ref conflict,
            }) = parsed
            {
                if let Some(reason) = conflict {
                    return Err(err!(
                        "lockfile is out of date: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile"
                    )
                    .code(aube_codes::errors::ERR_AUBE_LOCKFILE_CONFIG_MISMATCH));
                }
                if let DriftStatus::Stale { reason } =
                    graph.check_catalogs_drift(workspace_catalogs)
                {
                    return Err(err!(
                        "lockfile is out of date with pnpm-workspace.yaml: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile"
                    ));
                }
                // aube-lock.yaml files written before aube recorded patch
                // hashes have no patchedDependencies block. Accept them
                // here so upgrading doesn't fail frozen CI installs; the
                // next non-frozen install records the hashes.
                let legacy_aube_lock =
                    kind == LockfileKind::Aube && graph.patched_dependencies.is_empty();
                if !legacy_aube_lock
                    && let DriftStatus::Stale { reason } = check_patch_drift(cwd, graph, kind)?
                {
                    return Err(err!(
                        "lockfile is out of date with patchedDependencies: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile"
                    )
                    .code(aube_codes::errors::ERR_AUBE_LOCKFILE_CONFIG_MISMATCH));
                }
                if let DriftStatus::Stale { reason } =
                    graph.check_settings_drift(lockfile_settings, kind)
                {
                    return Err(err!(
                        "lockfile is out of date with the current settings: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile"
                    )
                    .code(aube_codes::errors::ERR_AUBE_LOCKFILE_CONFIG_MISMATCH));
                }
                if let DriftStatus::Stale { reason } = graph
                    .check_drift_workspace_with_local_targets_for_kind(
                        manifests,
                        &npm_local_target_manifests(
                            graph,
                            kind,
                            cwd,
                            manifests,
                            is_workspace_project,
                        ),
                        &ws_config.overrides,
                        &ws_config.ignored_optional_dependencies,
                        workspace_catalogs,
                        is_workspace_project,
                        kind,
                        per_project.is_some(),
                    )
                {
                    return Err(err!(
                        "lockfile is out of date with package.json: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile, \
                         or run `{} --no-frozen-lockfile` to regenerate it",
                        aube_util::cmd("install")
                    ));
                }
            }
            Ok(parsed.map(|l| (l.graph, l.kind)))
        }
        FrozenMode::Prefer => {
            // Use the lockfile when fresh, otherwise pretend there isn't one
            // so the existing "no lockfile → resolve" branch handles it.
            // Reuse `lockfile_pre_parse` instead of parsing the same file
            // a second time — on Prefer-fresh we clone the graph so the
            // borrow held by `existing_for_resolver` keeps pointing at
            // the original (unused on the fresh path, but safe to leave).
            match lockfile_pre_parse {
                Some(LoadedLockfile {
                    graph,
                    kind,
                    conflict,
                }) => {
                    if let Some(reason) = conflict {
                        tracing::debug!("Lockfiles out of date ({reason}), re-resolving...");
                        Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())))
                    } else if let DriftStatus::Stale { reason } =
                        graph.check_catalogs_drift(workspace_catalogs)
                    {
                        tracing::debug!(
                            "Lockfile out of date with workspace catalogs ({reason}), re-resolving..."
                        );
                        Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())))
                    } else if let DriftStatus::Stale { reason } =
                        graph.check_settings_drift(lockfile_settings, *kind)
                    {
                        tracing::debug!(
                            "Lockfile out of date with lockfile settings ({reason}), re-resolving..."
                        );
                        Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())))
                    } else if let DriftStatus::Stale { reason } =
                        check_patch_drift(cwd, graph, *kind)?
                    {
                        tracing::debug!(
                            "Lockfile out of date with patchedDependencies ({reason}), re-resolving..."
                        );
                        Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())))
                    } else {
                        match graph.check_drift_workspace_with_local_targets_for_kind(
                            manifests,
                            &npm_local_target_manifests(
                                graph,
                                *kind,
                                cwd,
                                manifests,
                                is_workspace_project,
                            ),
                            &ws_config.overrides,
                            &ws_config.ignored_optional_dependencies,
                            workspace_catalogs,
                            is_workspace_project,
                            *kind,
                            per_project.is_some(),
                        ) {
                            DriftStatus::Fresh => Ok(Ok((graph.clone(), *kind))),
                            DriftStatus::Stale { reason } => {
                                tracing::debug!("Lockfile out of date ({reason}), re-resolving...");
                                Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())))
                            }
                        }
                    }
                }
                None => Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf()))),
            }
        }
    }
}

/// For an npm lockfile in a workspace, the `package.json` of each
/// `file:`/`link:` target the lockfile records as an importer under a
/// project, so the drift check treats those importers as part of the
/// workspace and compares their dependencies too, as `npm ci` does. A
/// target whose `package.json` can't be read is left out, and so
/// reported as no longer in the workspace.
fn npm_local_target_manifests(
    graph: &LockfileGraph,
    kind: LockfileKind,
    project_root: &Path,
    manifests: &[(String, aube_manifest::PackageJson)],
    is_workspace_project: bool,
) -> Vec<(String, aube_manifest::PackageJson)> {
    if !is_workspace_project || !matches!(kind, LockfileKind::Npm | LockfileKind::NpmShrinkwrap) {
        return Vec::new();
    }
    let projects: Vec<&str> = manifests.iter().map(|(path, _)| path.as_str()).collect();
    graph
        .npm_local_importers(&projects)
        .into_iter()
        .filter_map(|importer| {
            // A `link:` target needs no `package.json`, and none of its
            // dependencies are recorded.
            let manifest = if graph.npm_importer_is_link_only(&importer) {
                aube_manifest::PackageJson::default()
            } else {
                aube_manifest::PackageJson::from_path(
                    &project_root.join(&importer).join("package.json"),
                )
                .ok()?
            };
            Some((importer, manifest))
        })
        .collect()
}

pub(crate) fn check_patch_drift(
    cwd: &Path,
    graph: &LockfileGraph,
    kind: LockfileKind,
) -> jdx_err::Result<DriftStatus> {
    if !matches!(kind, LockfileKind::Pnpm | LockfileKind::Aube) {
        return Ok(DriftStatus::Fresh);
    }
    Ok(
        match crate::patches::pnpm_patch_hash_drift(cwd, &graph.patched_dependencies)? {
            Some(reason) => DriftStatus::Stale { reason },
            None => DriftStatus::Fresh,
        },
    )
}

fn active_lockfile_has_conflict_markers(
    lockfile_dir: &Path,
    selected: Option<LockfileKind>,
) -> bool {
    aube_lockfile::active_lockfile_has_conflict_markers_selecting(lockfile_dir, selected)
}

fn warn_lockfile_conflict_markers(lockfile_dir: &Path, err: &aube_lockfile::Error) {
    tracing::warn!(
        code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONFLICT_MARKERS,
        "lockfile in {} contains Git conflict markers; regenerating from package.json ({err})",
        lockfile_dir.display()
    );
}

pub(super) fn apply_lockfile_graph_platform_rules(
    mut graph: LockfileGraph,
    kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> jdx_err::Result<LockfileGraph> {
    // Drop optional deps that don't match the current platform
    // (or are in `pnpm.ignoredOptionalDependencies`) before we
    // start fetching tarballs. The resolver's inline filter
    // never runs on the lockfile-happy path, so this pass is
    // what makes cross-platform lockfile installs work.
    let (sup_os, sup_cpu, sup_libc) =
        aube_manifest::effective_supported_architectures(manifest, ws_config);
    let supported_architectures = aube_resolver::SupportedArchitectures {
        os: sup_os,
        cpu: sup_cpu,
        libc: sup_libc,
        ..Default::default()
    };
    let ignored_optional_deps =
        aube_manifest::effective_ignored_optional_dependencies(manifest, ws_config);
    // npm/bun lockfiles serialize a flat, pre-hoisted tree
    // with no peer context — they rely on Node's upward
    // `node_modules/` walk to find peer deps, which the
    // isolated virtual store breaks. Fresh resolves flow
    // through `Resolver::resolve_workspace`, which runs
    // `hoist_auto_installed_peers` + `apply_peer_contexts` on
    // its way out; the lockfile path has to replicate those
    // two steps explicitly or peer-dependent packages
    // (e.g. `@tanstack/devtools-vite` peering on `vite`)
    // install with no sibling peer link and die at runtime
    // with `Cannot find package`.
    //
    // `aube-lock.yaml` / `pnpm-lock.yaml` already carry
    // peer-context suffixes and peer edges merged into
    // `dependencies`, so we skip them — re-running the pass
    // would double-suffix every key.
    //
    // Yarn v1 has the same flat shape but is intentionally
    // omitted: real-world `yarn.lock` files don't record
    // `peerDependencies` per entry (yarn 1.22 emits them
    // only on the workspace root), so running the pass would
    // be a no-op. Making yarn v1 imports peer-correct needs
    // a packument fetch on the import path to graft peer
    // ranges back onto each `LockedPackage` — a deeper
    // change than this match arm.
    //
    // The hoist must run *before* `filter_graph`: bun records
    // peer-only-installed packages (e.g. `@mui/material` when
    // the importer only depends on `@textea/json-viewer`, which
    // peers on MUI) in its packages map, but our bun parser
    // doesn't merge those into the consumer's `dependencies`
    // map. `filter_graph`'s GC walk only follows `dependencies`,
    // so without the hoist running first it prunes every
    // peer-only package as unreachable — and a post-prune hoist
    // has nothing left to promote.
    let needs_peer_pass = lockfile_needs_peer_pass(kind);
    // Time the hoist on its own, then `filter_graph` runs untimed
    // (it's not part of the peer pass), then apply is timed below.
    // Snapshotting `pkgs_before` after `filter_graph` keeps the
    // logged delta a pure measure of `apply_peer_contexts`'s
    // additions, not filter_graph's prunes.
    let mut hoist_elapsed: Option<std::time::Duration> = None;
    if needs_peer_pass {
        let hoist_start = std::time::Instant::now();
        graph = aube_resolver::hoist_auto_installed_peers(graph);
        hoist_elapsed = Some(hoist_start.elapsed());
    }
    aube_resolver::platform::filter_graph(
        &mut graph,
        &supported_architectures,
        &ignored_optional_deps,
    );
    if let Some(hoist_elapsed) = hoist_elapsed {
        let peer_options = lockfile_peer_context_options(settings_ctx);
        let pkgs_before = graph.packages.len();
        let apply_start = std::time::Instant::now();
        graph = aube_resolver::apply_peer_contexts(graph, &peer_options)
            .map_err(|e| err!("peer-context pass failed: {e}"))?;
        tracing::debug!(
            "peer-context pass (lockfile={:?}) {} → {} packages in {:.1?}",
            kind,
            pkgs_before,
            graph.packages.len(),
            hoist_elapsed + apply_start.elapsed()
        );
    }
    Ok(graph)
}

/// Whether a graph read from a lockfile of this kind still needs the
/// `hoist_auto_installed_peers` + `apply_peer_contexts` passes. npm and bun
/// lockfiles record no peer context; aube and pnpm lockfiles already carry
/// peer suffixes, so re-running the pass would double-suffix every key.
pub(crate) fn lockfile_needs_peer_pass(kind: LockfileKind) -> bool {
    matches!(
        kind,
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap | LockfileKind::Bun
    )
}

/// Peer-context settings for contextualizing a lockfile-sourced graph.
pub(crate) fn lockfile_peer_context_options(
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> aube_resolver::PeerContextOptions {
    aube_resolver::PeerContextOptions {
        dedupe_peer_dependents: super::settings::resolve_dedupe_peer_dependents(settings_ctx),
        dedupe_peers: super::settings::resolve_dedupe_peers(settings_ctx),
        resolve_from_workspace_root: super::settings::resolve_peers_from_workspace_root(
            settings_ctx,
        ),
        peers_suffix_max_length: super::settings::resolve_peers_suffix_max_length(settings_ctx),
        workspace_links: Default::default(),
    }
}

pub(super) fn lockfile_source_label(kind: LockfileKind) -> &'static str {
    match kind {
        LockfileKind::Aube => "Lockfile",
        LockfileKind::Pnpm => "pnpm-lock.yaml",
        LockfileKind::Yarn | LockfileKind::YarnBerry => "yarn.lock",
        LockfileKind::Npm => "package-lock.json",
        LockfileKind::NpmShrinkwrap => "npm-shrinkwrap.json",
        LockfileKind::Bun => "bun.lock",
    }
}
