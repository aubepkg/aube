pub(crate) mod build_flags;
mod filtered;
mod global;
mod manifest;
mod no_save;
mod rollback;
mod spec;
mod supply_chain;

use super::install;
use build_flags::{
    apply_allow_build_flags, apply_deny_build_flags, parse_allow_build_value,
    parse_deny_build_value, reject_conflicting_build_flags,
};
use manifest::{
    AddGate, AddManifestOptions, update_manifest_for_add, workspace_protocol_override_from_flags,
};
use miette::{Context, IntoDiagnostic, miette};
use std::io::IsTerminal;

/// Options for embedders that need npm-style `install(dir, { add })`
/// semantics without routing through clap or process-global cwd state.
#[derive(Debug, Clone, Default)]
pub struct AddToProjectOptions {
    /// Save packages to `devDependencies`.
    pub save_dev: bool,
    /// Save concrete versions instead of applying the configured save prefix.
    pub save_exact: bool,
    /// Save packages to `optionalDependencies`.
    pub save_optional: bool,
    /// Save packages to `peerDependencies`. Combine with [`Self::save_dev`]
    /// to install the peer locally for development as well.
    pub save_peer: bool,
    /// Skip root and dependency lifecycle scripts regardless of project policy.
    pub ignore_scripts: bool,
    /// Ignore install freshness state and re-resolve/relink the project.
    pub force: bool,
    /// Allow dependency lifecycle scripts without the normal allowlist.
    pub dangerously_allow_all_builds: bool,
    /// Refuse network access and resolve exclusively from local caches.
    pub offline: bool,
    /// Dependency sections to materialize for this invocation.
    pub dep_selection: install::DepSelection,
    /// Force a live transitive OSV check even when resolution reused every
    /// version from the existing lockfile.
    pub osv_transitive_check: bool,
    /// Invocation-scoped output and cancellation controls for embedders.
    pub control: install::InstallControl,
    /// How an embedding host wants Node invoked for lifecycle scripts (see
    /// [`crate::commands::install::InstallOptions::embedder_runtime`]).
    /// `None` falls back to the process-wide
    /// [`crate::runtime::set_embedder_runtime`], else aube's own runtime
    /// resolution. Matches the `runtime` field on
    /// [`crate::embed::InstallOptions`].
    pub runtime: Option<crate::runtime::EmbedderRuntime>,
}

/// Resolve, save, and install packages in an explicitly selected project.
///
/// This is the in-process counterpart to [`run`] for embedders. It holds the
/// project lock across both manifest mutation and installation, and never
/// consults or changes the process-global logical cwd. Cancellation rolls the
/// manifest and lockfile back to their pre-call bytes. Other install failures
/// preserve the manifest change, matching CLI `add`, so the host can retry the
/// install without repeating the add operation.
pub async fn add_to_project(
    project_dir: &std::path::Path,
    packages: &[String],
    options: AddToProjectOptions,
) -> miette::Result<()> {
    add_to_project_with_overrides(
        project_dir,
        packages,
        options,
        install::EmbedderInstallOverrides::default(),
    )
    .await
}

pub(crate) async fn add_to_project_with_overrides(
    project_dir: &std::path::Path,
    packages: &[String],
    options: AddToProjectOptions,
    overrides: install::EmbedderInstallOverrides,
) -> miette::Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    // Adding to a workspace member mutates that member's manifest, but the
    // subsequent install owns the workspace-root lockfile and virtual store.
    // Serialize on the same root lock as the CLI add path.
    let lock = super::take_install_project_lock(project_dir)?;
    options.control.check_cancelled()?;
    let mut setting_overrides = Vec::new();
    overrides.append_to(&mut setting_overrides);
    let manifest_path = project_dir.join("package.json");
    let original_manifest = std::fs::read(&manifest_path)
        .into_diagnostic()
        .wrap_err("failed to snapshot package.json before embedded add")?;
    let lockfile_path = no_save::lockfile_path_for_project(lock.project_dir())?;
    let original_lockfile = no_save::snapshot_lockfile(&lockfile_path)?;
    let mutation_control = options.control.clone();
    let mutation_result = install::control::scope(options.control.clone(), async {
        tokio::select! {
            biased;
            _ = mutation_control.cancelled() => mutation_control.check_cancelled(),
            result = async {
                let gate: Option<AddGate<'_>> = if options.offline {
                    None
                } else {
                    Some(Box::pin(supply_chain::run_cli_name_gates(
                        lock.project_dir(),
                        packages,
                        false,
                        crate::commands::add_supply_chain::LowDownloadPrompt::Host(
                            options.control.clone(),
                        ),
                        &setting_overrides,
                        None,
                    )))
                };
                update_manifest_for_add(
                    project_dir,
                    packages,
                    AddManifestOptions {
                        save_dev: options.save_dev,
                        save_exact: options.save_exact,
                        save_optional: options.save_optional,
                        save_peer: options.save_peer,
                        network_mode: if options.offline {
                            aube_registry::NetworkMode::Offline
                        } else {
                            aube_registry::NetworkMode::Online
                        },
                        save_catalog: None,
                        workspace_protocol_override: None,
                        setting_overrides: setting_overrides.clone(),
                        registry_client: None,
                    },
                    false,
                    gate,
                )
                .await
            } => result,
        }
    })
    .await;
    let operation_result = match mutation_result {
        Err(error) => Err(error),
        Ok(()) => {
            let mut install_options = install::InstallOptions::with_mode(install::FrozenMode::Fix);
            install_options.project_dir = Some(project_dir.to_path_buf());
            install_options.ignore_scripts = options.ignore_scripts;
            install_options.run_dev_preinstall = true;
            install_options.script_command = "add";
            install_options.force = options.force;
            install_options.dep_selection = options.dep_selection;
            install_options.osv_transitive_check = options.osv_transitive_check && !options.offline;
            apply_dangerously_allow_all_builds(
                &mut install_options,
                options.dangerously_allow_all_builds,
            );
            install_options.control = options.control;
            install_options.embedder_runtime = options.runtime;
            install_options.cli_flags.extend(setting_overrides);
            if options.offline {
                install_options.network_mode = aube_registry::NetworkMode::Offline;
            }
            install::run_with_project_lock(install_options, &lock).await
        }
    };
    if let Err(error) = operation_result {
        let cancelled = error
            .code()
            .is_some_and(|code| code.to_string() == aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED);
        if cancelled {
            let manifest_restore =
                aube_util::fs_atomic::atomic_write(&manifest_path, &original_manifest);
            let lockfile_restore = no_save::restore_lockfile(&lockfile_path, &original_lockfile);
            if let Err(restore_error) = manifest_restore {
                return Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED,
                    "install cancelled and package.json rollback failed: {restore_error}"
                ));
            }
            if let Err(restore_error) = lockfile_restore {
                return Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED,
                    "install cancelled and lockfile rollback failed: {restore_error}"
                ));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Debug, Clone, usage_rs::Args)]
pub struct AddArgs {
    /// Package(s) to add
    pub packages: Vec<String>,
    /// Add as dev dependency.
    #[usage(short = 'D', long)]
    pub save_dev: bool,
    /// Pin the exact resolved version (no `^` prefix).
    #[usage(short = 'E', long)]
    pub save_exact: bool,
    /// Install the package globally.
    ///
    /// Installs into the aube global directory and links package
    /// binaries into the global bin directory. Mirrors `pnpm add -g`:
    /// each package gets its own isolated install, while a
    /// comma-separated list (`a,b`) shares one install that is replaced
    /// and removed as a whole.
    #[usage(short = 'g', long)]
    pub global: bool,
    /// Add as optional dependency.
    #[usage(short = 'O', long)]
    pub save_optional: bool,
    /// Pre-approve a dependency's lifecycle scripts as part of the add.
    ///
    /// Writes `allowBuilds: { <pkg>: true }` into the workspace yaml
    /// (or `package.json#aube.allowBuilds`) before the install runs,
    /// so the named package's `preinstall` / `install` / `postinstall`
    /// scripts execute on this invocation. Repeatable — pass the flag
    /// once per package. Mirrors `pnpm add --allow-build=<pkg>`.
    ///
    /// Conflicts with `--no-save`, which only snapshots `package.json`
    /// and the lockfile and would leave an orphaned approval in the
    /// workspace yaml on restore. Also conflicts with `--deny-build` for
    /// the same package name.
    #[usage(
        long = "allow-build",
        value_name = "PKG",
        conflicts = "--no-save",
        require_equals = true,
        validate = "value != ''",
        validate_error = "The --allow-build flag is missing a package name. Please specify the package name(s) that are allowed to run installation scripts."
    )]
    pub allow_build: Vec<String>,
    /// Bypass the similar-name, new-name, and `lowDownloadThreshold`
    /// confirm prompts / refusals for this invocation.
    ///
    /// `aube add` looks up each candidate's weekly download count and
    /// prompts (interactive) or fails (CI) when the count is below
    /// `lowDownloadThreshold`, resembles a top-100,000 npm package,
    /// or is newer than `minimumPackageAge`. The flag is intended
    /// for cases where you've already verified the package out-of-band.
    /// It does not affect the OSV malicious-package check, which remains
    /// a hard block.
    #[usage(long)]
    pub allow_low_downloads: bool,
    /// Allow every dependency's lifecycle scripts to run.
    ///
    /// Bypasses the `allowBuilds` allowlist for this invocation. Do not
    /// use in CI. Mirrors pnpm's `--dangerously-allow-all-builds`.
    #[usage(long)]
    pub dangerously_allow_all_builds: bool,
    /// Mark a dependency's lifecycle scripts as reviewed and denied.
    ///
    /// Writes `allowBuilds: { <pkg>: false }` into the workspace yaml
    /// (or `package.json#aube.allowBuilds`) before the install runs,
    /// so the named package's lifecycle scripts stay skipped without
    /// tripping `strictDepBuilds=true`. Repeatable — pass the flag
    /// once per package.
    ///
    /// Conflicts with `--no-save`, which only snapshots `package.json`
    /// and the lockfile and would leave an orphaned denial in the
    /// workspace yaml on restore. Also conflicts with `--allow-build` for
    /// the same package name and with `--dangerously-allow-all-builds`.
    #[usage(
        long = "deny-build",
        value_name = "PKG",
        conflicts("--no-save", "--dangerously-allow-all-builds"),
        require_equals = true,
        validate = "value != ''",
        validate_error = "The --deny-build flag is missing a package name. Please specify the package name(s) that are denied from running installation scripts."
    )]
    pub deny_build: Vec<String>,
    /// Skip root and approved dependency lifecycle scripts.
    #[usage(long, hide)]
    pub ignore_scripts: bool,
    /// Install without persisting the dependency to `package.json`.
    ///
    /// Snapshots `package.json` and the lockfile, links the named
    /// packages into `node_modules`, and then restores both files —
    /// so the dependency is usable for the current process but the
    /// project's committed state is untouched.
    ///
    /// Handy for one-off experiments and for scripts that install a
    /// tool transiently. Mirrors `pnpm add --no-save`. Conflicts with
    /// `-g`/`--global`, which has to persist the install to its global
    /// manifest.
    #[usage(long, conflicts = "--global")]
    pub no_save: bool,
    /// Inverse of `--save-workspace-protocol`.
    ///
    /// Forces the manifest specifier into a registry-style spec
    /// (`^<version>`) for this invocation, even when
    /// `linkWorkspacePackages` matched a local sibling. The install
    /// pipeline still prefers the local workspace copy at resolve
    /// time — this flag only controls what's written to
    /// `package.json`. Mirrors `pnpm add --no-save-workspace-protocol`.
    #[usage(long, overrides = "--save-workspace-protocol")]
    pub no_save_workspace_protocol: bool,
    /// Save the new dependency into the workspace's default catalog.
    ///
    /// Writes `catalog:` into `package.json` and seeds/upserts the
    /// resolved range under `catalog:` in the workspace yaml. Mirrors
    /// `pnpm add --save-catalog`.
    ///
    /// Workspace and aliased specs (`workspace:*`, `npm:`, `jsr:`) are
    /// never catalogized — the manifest gets the original spec and
    /// the catalog yaml is left alone. If the package is already in
    /// the target catalog, the existing entry is preserved (never
    /// overwritten); the manifest then gets `catalog:` only when the
    /// existing entry is compatible with the user's range.
    ///
    /// Conflicts with `--no-save`: catalog mutations write to the
    /// workspace yaml, which the `--no-save` restore path doesn't
    /// snapshot — combining the two would silently leave an orphaned
    /// catalog entry behind.
    #[usage(long, conflicts("--save-catalog-name", "--no-save"))]
    pub save_catalog: bool,
    /// Save the new dependency into a *named* catalog.
    ///
    /// Writes the entry to `catalogs.<name>` in the workspace yaml and
    /// `catalog:<name>` into `package.json`. Same workspace/alias
    /// exclusions and `--no-save` conflict as `--save-catalog`. Mirrors
    /// `pnpm add --save-catalog-name=<name>`.
    #[usage(long, value_name = "NAME", conflicts = "--no-save")]
    pub save_catalog_name: Option<String>,
    /// Add as a peer dependency (written to `peerDependencies` in
    /// package.json).
    ///
    /// By convention you usually pair this with `--save-dev` so the
    /// peer is also installed for local development; that's what pnpm
    /// does.
    #[usage(long, conflicts = "--save-optional")]
    pub save_peer: bool,
    /// Force the manifest specifier into `workspace:` form for this
    /// invocation, overriding `saveWorkspaceProtocol` from the
    /// workspace yaml / `.npmrc` / env.
    ///
    /// Only meaningful when `linkWorkspacePackages` (or a workspace
    /// sibling already exists for the named package). With this flag
    /// the entry written to `package.json` is `workspace:^` (rolling)
    /// or `workspace:^<version>` (pinned), depending on the resolved
    /// `saveWorkspaceProtocol` value.
    #[usage(long, overrides = "--no-save-workspace-protocol")]
    pub save_workspace_protocol: bool,
    /// Add the dependency to the workspace root's `package.json`.
    ///
    /// Applies regardless of the current working directory: walks up
    /// from cwd looking for `aube-workspace.yaml`, `pnpm-workspace.yaml`,
    /// or a `package.json` with a `workspaces` field and runs the add
    /// against that directory.
    #[usage(short = 'w', long, conflicts = "--global")]
    pub workspace: bool,
    /// Allow `add` to run in a workspace root.
    ///
    /// By default aube refuses to add dependencies to the root
    /// `package.json` of a workspace (a directory containing
    /// `aube-workspace.yaml`, `pnpm-workspace.yaml`, or a `package.json`
    /// with a `workspaces` field) because deps added there end up
    /// shared by every package and usually reflect a mistake. Pass
    /// this flag to opt in. Mirrors `pnpm add -W`.
    #[usage(short = 'W', long)]
    pub ignore_workspace_root_check: bool,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::LockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

pub async fn run(
    args: AddArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    // A package name can't start with `-`, so this is a flag aube doesn't know. Without
    // the check it would be looked up in the registry (and advisory database) as a package.
    if let Some(flag) = args.packages.iter().find(|p| p.starts_with('-')) {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_INVALID_PACKAGE_NAME,
            "unknown option `{flag}` for `{}`",
            aube_util::cmd("add")
        ));
    }
    if !filter.is_empty() && !args.global && !args.workspace {
        return filtered::run(args, &filter).await;
    }

    let AddArgs {
        packages,
        global,
        save_dev,
        save_optional,
        save_exact,
        save_peer,
        save_workspace_protocol,
        no_save_workspace_protocol,
        workspace,
        ignore_scripts,
        no_save,
        ignore_workspace_root_check,
        save_catalog,
        save_catalog_name,
        allow_build,
        allow_low_downloads,
        dangerously_allow_all_builds,
        deny_build,
        lockfile,
        network,
        virtual_store,
    } = args;
    for value in &allow_build {
        parse_allow_build_value(value).map_err(|error| miette!("{error}"))?;
    }
    for value in &deny_build {
        parse_deny_build_value(value).map_err(|error| miette!("{error}"))?;
    }
    let save_catalog_target = save_catalog_name.or_else(|| {
        if save_catalog {
            Some("default".to_string())
        } else {
            None
        }
    });
    let packages = &packages[..];
    if packages.is_empty() {
        return Err(miette!("no packages specified"));
    }
    reject_conflicting_build_flags(&allow_build, &deny_build)?;

    if global {
        return global::run_global(
            packages,
            global::GlobalAddOptions {
                allow_build,
                allow_low_downloads,
                dangerously_allow_all_builds,
                deny_build,
                lockfile,
                network,
                virtual_store,
            },
        )
        .await;
    }

    // `--workspace` / `-w`: redirect the add at the workspace root
    // (directory containing `aube-workspace.yaml` / `pnpm-workspace.yaml`)
    // before anything reads `dirs::cwd()`. We chdir into it so the
    // downstream install pipeline treats the root as the project.
    if workspace {
        let start = std::env::current_dir()
            .into_diagnostic()
            .wrap_err("failed to read current dir")?;
        let root = super::find_workspace_root(&start).wrap_err("--workspace")?;
        if root != start {
            std::env::set_current_dir(&root)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to chdir into {}", root.display()))?;
        }
        crate::dirs::set_cwd(&root)?;
    }

    // pnpm `install <pkg>` (= aube `add <pkg>`) creates an empty
    // package.json when run in a directory with no manifest, so users
    // can bootstrap a project with a single command. Match that: if no
    // ancestor has a package.json (within the home boundary), write a
    // minimal `{}` in cwd before resolving the project root. The
    // `--global`/`-g` path returned earlier; `--workspace` already
    // redirected to a known root above. An explicit `-C <dir>` /
    // `--prefix` names the project directory exactly, as in pnpm and
    // npm, so it gets its own manifest rather than adopting an ancestor's.
    // Declared workspace members keep the workspace-root install.
    let initial_cwd = crate::dirs::cwd()?;
    let mut exact_dir = crate::dirs::dir_flag_given();
    if exact_dir && let Some(root) = crate::dirs::find_workspace_root(&initial_cwd) {
        let members = aube_workspace::find_workspace_packages(&root)
            .into_diagnostic()
            .wrap_err("failed to enumerate workspace packages")?;
        exact_dir = !members.iter().any(|m| m == &initial_cwd);
    }
    let needs_manifest = if exact_dir {
        !initial_cwd.join("package.json").exists()
    } else {
        crate::dirs::find_project_root(&initial_cwd).is_none()
    };
    if needs_manifest {
        std::fs::write(initial_cwd.join("package.json"), "{}\n")
            .into_diagnostic()
            .wrap_err("failed to create package.json")?;
    }
    let cwd = if exact_dir {
        initial_cwd
    } else {
        crate::dirs::project_root()?
    };

    // Refuse to add into a workspace root unless the caller opts out.
    // Matches pnpm: deps added here are shared by every workspace
    // package and usually reflect a mistake. `-W` /
    // `--ignore-workspace-root-check` bypasses the check, and `-w` /
    // `--workspace` implies the bypass since the user explicitly
    // targeted the root. We trip on a *declared* package-pattern list,
    // not on the materialized glob — an empty `packages/*` directory
    // is still a workspace root the user should opt into. Bare
    // catalog-only yaml is not a workspace root, and a `package.json`
    // without a `workspaces` field isn't either.
    if !ignore_workspace_root_check && !workspace {
        // `WorkspaceConfig::load` already returns an empty `packages`
        // list when no yaml exists, so propagating errors here only
        // surfaces genuine yaml problems (permission denied, malformed
        // YAML) instead of silently letting `add` proceed against what
        // might actually be a workspace root.
        let ws = aube_manifest::WorkspaceConfig::load(&cwd)
            .into_diagnostic()
            .wrap_err("failed to read workspace config")?;
        let yaml_has_packages = !ws.packages.is_empty();
        // `package.json` read errors fall through intentionally: the
        // install pipeline below re-reads and parses the same file and
        // surfaces a richer miette diagnostic pointing at the offending
        // byte. Duplicating that error here would double-report.
        let pkg_json_has_workspaces =
            aube_manifest::PackageJson::from_path(&cwd.join("package.json"))
                .ok()
                .and_then(|m| m.workspaces)
                .is_some_and(|w| !w.patterns().is_empty());
        if yaml_has_packages || pkg_json_has_workspaces {
            return Err(miette!(
                "refusing to add dependencies to the workspace root. \
                 If this is intentional, pass --ignore-workspace-root-check (-W)."
            ));
        }
    }

    let lock = if exact_dir {
        super::take_project_lock(&cwd)?
    } else {
        super::take_install_project_lock(&cwd)?
    };
    let manifest_path = cwd.join("package.json");

    // 1. Read existing package.json. Snapshot the raw bytes when
    // `--no-save` is in effect so we can restore both the manifest
    // *and* the lockfile after the resolver/install pipeline (both
    // re-read from disk) has done its work — the user gets the new
    // package linked into `node_modules` while their committed
    // project state stays exactly as they wrote it.
    //
    // The lockfile path matches whatever
    // the install pipeline will write to: detect the existing lockfile
    // kind on disk (pnpm, npm, yarn, bun, …) so a
    // project using `pnpm-lock.yaml` doesn't end up with both a
    // restored aube-lock.yaml *and* a leftover modified pnpm-lock.yaml.
    // When no lockfile exists yet the resolver uses the configured
    // creation default, so we target that path and the restore step
    // deletes it (since `lockfile_bytes` is `None`).
    let lockfile_path = no_save::lockfile_path_for_project(&cwd)?;
    let no_save_snapshot = if no_save {
        Some(no_save::snapshot_manifest_and_lockfile(
            &manifest_path,
            &lockfile_path,
        )?)
    } else {
        None
    };
    // `--allow-build=<pkg>` / `--deny-build=<pkg>` pre-review dep
    // lifecycle scripts as part of the add. The install pipeline
    // re-reads the map from disk, so writing before manifest mutation
    // keeps failure-mode reasoning local.
    if !allow_build.is_empty() {
        apply_allow_build_flags(&cwd, &allow_build)?;
    }
    if !deny_build.is_empty() {
        apply_deny_build_flags(&cwd, &deny_build)?;
    }

    // OSV / downloads gates key off the typed package names. The
    // Bun-style `securityScanner` is intentionally NOT called here: it
    // runs post-resolve from `install::run` against the full resolved
    // graph (matching Bun's contract), with concrete versions +
    // transitives the OSV/downloads probes wouldn't see at this stage.
    //
    // When no gate can stop to ask (no terminal, or
    // `--allow-low-downloads`), the gates run in their own task while
    // `package.json` is written and the install resolves, fetches, and
    // fills the store. The install waits for their verdict before it
    // writes the lockfile, links anything into `node_modules`, or runs a
    // script, and a refusal restores `package.json`. A gate that may
    // prompt decides before the manifest changes instead, so the prompt
    // never sits next to a half-made change. `--save-catalog` also
    // rewrites the workspace yaml, and a symlinked `package.json` would
    // come back as a plain file; the restore covers neither. `--no-save`
    // puts its own snapshot back afterwards, which would undo the
    // refusal's care for an edit made meanwhile.
    let gate_may_prompt =
        !allow_low_downloads && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut manifest_options = AddManifestOptions {
        save_dev,
        save_exact,
        save_optional,
        save_peer,
        network_mode: aube_registry::NetworkMode::Online,
        workspace_protocol_override: workspace_protocol_override_from_flags(
            save_workspace_protocol,
            no_save_workspace_protocol,
        ),
        setting_overrides: Vec::new(),
        save_catalog: save_catalog_target,
        registry_client: None,
    };
    let manifest_is_symlink =
        std::fs::symlink_metadata(&manifest_path).is_ok_and(|meta| meta.file_type().is_symlink());
    let overlapped_gate = if gate_may_prompt
        || manifest_options.save_catalog.is_some()
        || manifest_is_symlink
        || no_save
    {
        None
    } else {
        Some(start_overlapped_gate(
            &cwd,
            packages,
            allow_low_downloads,
            &mut manifest_options,
        )?)
    };

    // 4. Run install. It re-reads the mutated package.json, runs the
    // resolver (reusing locked entries for unchanged specs), writes the
    // lockfile, and links node_modules in one pipeline. `Fix` mode is
    // the right semantic here: package.json just gained a new spec,
    // so the lockfile is by definition stale on that one entry — Prefer
    // would risk taking the from-lockfile fast path and missing the
    // new dep. Wrapping in a `Result` so the restore step below runs
    // even on failure — a network error mid-resolve would otherwise
    // leave the mutated `package.json` on disk, breaking `--no-save`.
    // `with_mode()` already skips root lifecycle hooks (chained-call
    // contract) so `aube add` doesn't re-run the root postinstall /
    // prepare on every invocation.
    // `osv_transitive_check = true` routes the resolved transitive
    // set through OSV's `MAL-*` batch query post-resolve, so a
    // malicious dep-of-dep fails the install with the same
    // `ERR_AUBE_MALICIOUS_PACKAGE` as the CLI-name gate above.
    // `osv_check_new_picks_only` limits that live query to the
    // packages this add brings in (the added specs plus any
    // transitive the lockfile didn't already pin), so adding one
    // package to a large project doesn't re-query every locked dep.
    let mut install_opts =
        install::InstallOptions::with_mode(super::chained_frozen_mode(install::FrozenMode::Fix));
    apply_dangerously_allow_all_builds(&mut install_opts, dangerously_allow_all_builds);
    install_opts.ignore_scripts = ignore_scripts;
    install_opts.run_dev_preinstall = true;
    install_opts.script_command = "add";
    install_opts.osv_transitive_check = true;
    install_opts.osv_check_new_picks_only = true;

    let pipeline_result: miette::Result<()> = match overlapped_gate {
        None => {
            // The gate runs while the new specs' packuments download,
            // and `update_manifest_for_add` awaits it before writing.
            // It also records which packages OSV already cleared, so the
            // install's live check doesn't ask about them again.
            let osv_cleared = std::sync::OnceLock::new();
            let gate = supply_chain::run_cli_name_gates(
                &cwd,
                packages,
                allow_low_downloads,
                crate::commands::add_supply_chain::LowDownloadPrompt::Terminal,
                &[],
                Some(&osv_cleared),
            );
            update_manifest_for_add(
                &cwd,
                packages,
                manifest_options,
                !no_save,
                Some(Box::pin(gate)),
            )
            .await?;
            install_opts.osv_cleared = osv_cleared.into_inner().unwrap_or_default();
            install::run_with_project_lock(install_opts, &lock).await
        }
        Some(gate) => {
            let rollback =
                rollback::RefusedAddRollback::capture(&manifest_path, lock.project_dir())?;
            // Caught before `package.json` changes, so a signal that ends
            // the add before the gate clears puts it back first.
            let mut signals = rollback::TerminationSignals::register();
            let pipeline = async {
                // A refusal that lands while the packuments still download
                // stops the add before `package.json` is written. A failed
                // update still waits for the gate, so its refusal wins, as
                // it does when the gate runs first.
                let update =
                    update_manifest_for_add(&cwd, packages, manifest_options, !no_save, None);
                let updated = tokio::select! {
                    updated = update => updated,
                    refusal = gate.refusal() => return Err(refusal),
                };
                if let Err(error) = updated {
                    // Nothing was written, so only the gate's refusal is
                    // left to report.
                    return Err(gate.refusal_or(error).await);
                }
                rollback.note_written()?;
                install_opts.osv_cleared = gate.provisional_osv_cleared.clone();
                install_opts.add_gate = Some(gate.verdict.clone());
                if gate.client_dir == lock.project_dir() {
                    install_opts.registry_client = Some(gate.registry_client.clone());
                }
                let result = install::run_with_project_lock(install_opts, &lock).await;
                gate.settle_install(result, &rollback).await
            };
            let signal = tokio::select! {
                result = pipeline => Ok(result),
                signal = signals.recv() => Err(signal),
            };
            match signal {
                Ok(result) => result,
                Err(signal) => {
                    if !gate.verdict.has_cleared()
                        && let Err(error) = rollback.restore()
                    {
                        tracing::debug!("could not restore package.json: {error}");
                    }
                    rollback::die_from(signal)
                }
            }
        }
    };

    // 5. Under `--no-save`, restore the snapshotted `package.json` and
    // lockfile so neither shows up in `git status`. The user's
    // `node_modules` keeps the freshly linked package — matching
    // pnpm's `--no-save` semantics. We do this regardless of whether
    // the install succeeded so failures still leave the project
    // pristine. If the lockfile didn't exist before, delete the one
    // we just wrote.
    //
    // Both restores are attempted independently — if the manifest
    // write fails, we still try the lockfile restore so the project
    // doesn't get stuck in a half-mutated state. Any errors from this
    // step (and the captured `pipeline_result`) are folded together
    // before returning, so the caller sees the *first* relevant
    // failure rather than silently dropping later ones.
    let restore_errors = if let Some(snapshot) = no_save_snapshot {
        let errors =
            no_save::restore_manifest_and_lockfile(snapshot, &manifest_path, &lockfile_path);
        if errors.is_empty() {
            eprintln!("Restored package.json and lockfile (--no-save)");
        }
        errors
    } else {
        Vec::new()
    };

    // Order matters: surface the pipeline error first when present —
    // it's the root cause and the restore errors are downstream
    // fallout. With no pipeline error, surface the first restore
    // failure (subsequent ones are usually variants of the same
    // filesystem problem).
    pipeline_result?;
    if let Some(first) = restore_errors.into_iter().next() {
        return Err(first);
    }
    Ok(())
}

/// `aube add`'s name gates running in their own task alongside the
/// manifest update and the install (see `run`).
struct OverlappedGate {
    verdict: crate::commands::add_supply_chain::AddGateVerdict,
    /// What the gate's OSV check is expected to clear, for the install's
    /// live check while the gate is still out.
    provisional_osv_cleared: crate::commands::add_supply_chain::OsvCleared,
    /// The registry client the gates use, built for `client_dir`, which
    /// the manifest update and the install reuse when they work on the
    /// same project.
    registry_client: std::sync::Arc<aube_registry::client::RegistryClient>,
    client_dir: std::path::PathBuf,
    /// Keeps the gate running; dropping it cancels the probes.
    _task: tokio_util::task::AbortOnDropHandle<()>,
}

/// Start the gates for `packages`. When they run against the same
/// project as the manifest update, both share one registry client, which
/// `manifest_options` then carries.
fn start_overlapped_gate(
    cwd: &std::path::Path,
    packages: &[String],
    allow_low_downloads: bool,
    manifest_options: &mut AddManifestOptions,
) -> miette::Result<OverlappedGate> {
    let client_dir = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let registry_client = std::sync::Arc::new(crate::commands::make_client(&client_dir));
    if client_dir == cwd {
        manifest_options.registry_client = Some(registry_client.clone());
    }
    let gates = supply_chain::CliNameGates::prepare(
        cwd,
        packages,
        allow_low_downloads,
        crate::commands::add_supply_chain::LowDownloadPrompt::Terminal,
        &[],
        registry_client.clone(),
    )?;
    // One probe client for the gate and the install's live OSV check, so
    // both ask `api.osv.dev` over the same connection. When it can't be
    // built, each builds its own and applies its policy to the failure.
    let probe_client = aube_registry::supply_chain::build_probe_client().ok();
    let provisional_osv_cleared = gates.provisional_osv_cleared(probe_client.clone());
    let (verdict, task) =
        crate::commands::add_supply_chain::AddGateVerdict::spawn(gates.run(probe_client));
    Ok(OverlappedGate {
        verdict,
        provisional_osv_cleared,
        registry_client,
        client_dir,
        _task: task,
    })
}

impl OverlappedGate {
    /// Resolves only if the gate refuses, with its refusal.
    async fn refusal(&self) -> miette::Report {
        match self.verdict.wait().await {
            Err(refusal) => refusal,
            Ok(_) => std::future::pending().await,
        }
    }

    /// The gate's refusal if it refuses, else `error`.
    async fn refusal_or(&self, error: miette::Report) -> miette::Report {
        match self.verdict.settle().await {
            crate::commands::add_supply_chain::AddGateSettled::Refused(Some(refusal)) => refusal,
            _ => error,
        }
    }

    /// Combine the install's result with the gate's verdict. On a
    /// refusal, `package.json` goes back to `original_manifest`; the
    /// install has written nothing else the project can see. The
    /// refusal is the error unless the install already returned it.
    async fn settle_install(
        &self,
        result: miette::Result<()>,
        rollback: &rollback::RefusedAddRollback,
    ) -> miette::Result<()> {
        use crate::commands::add_supply_chain::AddGateSettled;
        let refusal = match (result, self.verdict.settle().await) {
            (result, AddGateSettled::Cleared) => return result,
            (_, AddGateSettled::Refused(Some(refusal))) => refusal,
            (Err(refusal), AddGateSettled::Refused(None)) => refusal,
            (Ok(()), AddGateSettled::Refused(None)) => {
                miette!("refusing to add: the supply-chain checks did not clear the package")
            }
        };
        self.settle_refusal(refusal, rollback)
    }

    /// Undo the add for `refusal` and return it, noting a restore that
    /// failed.
    fn settle_refusal(
        &self,
        refusal: miette::Report,
        rollback: &rollback::RefusedAddRollback,
    ) -> miette::Result<()> {
        match rollback.restore() {
            Ok(()) => Err(refusal),
            Err(error) => Err(refusal.wrap_err(format!(
                "failed to restore package.json after the refusal: {error}"
            ))),
        }
    }
}

pub(super) fn apply_dangerously_allow_all_builds(
    install_opts: &mut install::InstallOptions,
    enabled: bool,
) {
    if enabled {
        install_opts.dangerously_allow_all_builds = true;
        install_opts.cli_flags.push((
            "dangerously-allow-all-builds".to_string(),
            "true".to_string(),
        ));
    }
}
