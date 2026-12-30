use super::install::{FrozenMode, InstallOptions};
use crate::commands::add::build_flags::parse_allow_build_value;
use aube_manifest::AllowBuildRaw;
use jdx_err::{Context, err};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Default, usage_rs::Args)]
// dlx forwards everything after `<command>` to the bin it runs, including
// `--help` and `--version`. Let clap auto-inject its own `-h`/`--help` and
// `--version` handlers and they'd silently swallow those flags before they
// reach the binary — users would see aube's help screen instead of the
// tool's. Disable clap's built-in flags on this subcommand.
//
// `aube dlx --help` on its own (no command) still prints aube's dlx help:
// `params` is optional and the handler intercepts a leading `--help` /
// `-h` before treating anything as a command.
pub struct DlxArgs {
    /// Command (binary) to run, followed by arguments to pass through to
    /// it.
    ///
    /// The first positional is the command; the rest are forwarded
    /// verbatim to the binary. Without `--package`, a local
    /// `node_modules/.bin/<command>` wins when present; otherwise dlx
    /// installs into a throwaway project. Under `--shell-mode`/`-c` the
    /// positionals are joined into a single command line, and without
    /// `--package` its first word names the package to install.
    #[usage(arg, double_dash = "automatic")]
    pub params: Vec<String>,
    /// Evaluate the assembled command line as a shell line.
    ///
    /// `<scratch>/node_modules/.bin` is prepended to `PATH`. Use this
    /// for pipelines, redirects, or env expansion (`aube dlx -p cowsay
    /// -c 'cowsay hello | tr a-z A-Z'`).
    ///
    /// Without `--package`, the first word of the line is the package to
    /// install, and that package's binary runs in its place. Pass
    /// `--package` when the line starts with anything else, such as
    /// `echo hi | cowsay`. Unlike pnpm, a quoted line is split on
    /// whitespace to find the package.
    #[usage(short = 'c', long)]
    pub shell_mode: bool,
    /// Install a specific package (repeatable).
    ///
    /// Overrides inferring from the command.
    #[usage(short = 'p', long = "package")]
    pub package: Vec<String>,
    /// Allow named packages to run lifecycle scripts during the
    /// transient install. Use `--allow-build=<pkg>`.
    ///
    /// Repeatable — pass once per package. The named package's
    /// `preinstall` / `install` / `postinstall` scripts execute during
    /// the transient install. Requires the equals form
    /// (`--allow-build=<pkg>`); space-separated forms are rejected.
    /// Mirrors pnpm's `pnpm dlx --allow-build=<pkg>` compatibility
    /// surface while keeping dlx scripts skipped unless explicitly
    /// approved.
    #[usage(
        long = "allow-build",
        value_name = "PKG",
        require_equals = true,
        validate = "value != ''",
        validate_error = "The --allow-build flag is missing a package name. Please specify the package name(s) that are allowed to run installation scripts."
    )]
    pub allow_build: Vec<String>,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::LockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

/// `aube dlx [-p <pkg>]... <command> [args...]`
///
/// Install one or more packages into a throwaway project and run a binary
/// from them. Matches pnpm's `pnpm dlx` / npm's `npx` surface.
///
/// Flow:
///   1. Create a fresh tempfile::TempDir project with a minimal package.json.
///   2. Run the normal install pipeline there under a CwdGuard that restores
///      the original cwd on drop — including the panic path — so a crash
///      inside install::run can't leave the process with its cwd pointed at
///      an already-removed scratch dir.
///   3. Exec `<tmp>/node_modules/.bin/<command>` from the user's original cwd.
///   4. tempfile removes the scratch dir on drop.
pub async fn run(args: DlxArgs) -> jdx_err::Result<Option<i32>> {
    run_in(args, None).await
}

/// `dlx` rooted at an explicit `base_dir` instead of the process cwd for
/// runtime resolution and the local-bin fast path — the in-process
/// embedding entry. `None` reproduces the CLI behavior. The transient
/// install still runs in its own scratch project regardless.
pub async fn run_in(
    args: DlxArgs,
    base_dir: Option<std::path::PathBuf>,
) -> jdx_err::Result<Option<i32>> {
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let DlxArgs {
        params,
        package,
        allow_build,
        shell_mode,
        lockfile: _,
        network: _,
        virtual_store: _,
    } = args;
    for value in &allow_build {
        parse_allow_build_value(value).map_err(|error| err!("{error}"))?;
    }

    // Bare `aube dlx` or `aube dlx --help` / `-h` prints aube's dlx help.
    // Once a command is present, any further flags (including `--help`)
    // belong to the installed binary.
    let first = params.first().map(String::as_str);
    if matches!(first, None | Some("--help" | "-h")) && package.is_empty() {
        crate::print_subcommand_help("dlx")?;
        return Ok(None);
    }

    // When only `-p` is given, dlx needs at least one arg to serve as the
    // bin name; without it, we don't know which binary to exec.
    let command = params
        .first()
        .cloned()
        .ok_or_else(|| err!("dlx: missing command to run"))?;
    let bin_args: Vec<String> = params.iter().skip(1).cloned().collect();

    // Remember whether `-p` was given. With `-p` the user has named the
    // bin explicitly (`aube dlx -p which node-which`), so we run their
    // command verbatim. Without `-p` the command doubles as the package
    // name and we may need to cross-reference the installed package's
    // `bin` map — e.g. `@tanstack/cli` ships its bin under the name
    // `tanstack`, not `cli`.
    let explicit_package = !package.is_empty();

    // Derive the packages to install. `-p` wins; otherwise the command name
    // is the package name (the common `pnpm dlx <pkg>` case). Under
    // `--shell-mode` the first positional is a shell line, not a bin name,
    // so we fall back to the first whitespace-separated word for inference
    // when `-p` wasn't given. pnpm 12 takes the whole first positional as
    // the package instead, so a quoted line only works in aube.
    let install_specs: Vec<String> = if package.is_empty() {
        if shell_mode {
            let first_word = command
                .split_whitespace()
                .next()
                .ok_or_else(|| err!("dlx --shell-mode: missing command line to run"))?;
            vec![first_word.to_string()]
        } else {
            vec![command.clone()]
        }
    } else {
        package
    };

    // Resolve the runtime from the *user's* project up front — before the
    // local-bin fast path and before switching into the scratch dir. A dlx
    // scratch project has no version config, and the OnceCell context is
    // process-global, so resolving here (original cwd) is what makes both the
    // local-bin bin and `aubx` honor the project's .nvmrc / devEngines. The
    // fast path replaces the image immediately, so this must run before it or
    // a local `dlx` bin would launch with the ambient runtime.
    // An embedder's `base_dir` may be relative; anchor it to the process's
    // live cwd now (`join` keeps an absolute one as is), because the install
    // below switches into the scratch project and relative `file:` specs
    // are resolved against this directory. Not the cached `dirs::cwd()`:
    // a host process can change its cwd between calls.
    let initial_cwd = match base_dir {
        Some(dir) => std::env::current_dir()?.join(dir),
        None => crate::dirs::cwd()?,
    };
    crate::runtime::ensure_for_cwd(&initial_cwd).await?;

    let bin_name = bin_name_for(&command);
    if !explicit_package
        && !shell_mode
        && can_use_local_bin(&command)
        && let Some(project_dir) = crate::dirs::find_project_root(&initial_cwd)
    {
        let bin_path = super::project_modules_dir(&project_dir)
            .join(".bin")
            .join(&bin_name);
        if bin_path.exists() {
            // Local-bin fast path: no scratch dir was created, so nothing
            // needs to run after the tool. Hand off via image replacement
            // on the standalone binary (embedded/Windows supervise).
            return super::exec::exec_bin_terminal(
                &initial_cwd,
                &bin_path,
                &bin_name,
                &bin_args,
                false,
            )
            .await;
        }
    }

    let tmp = tempfile::Builder::new()
        .prefix("aube-dlx-")
        .tempdir()
        .wrap_err("failed to create dlx scratch dir")?;
    let project_dir = tmp.path().to_path_buf();

    let manifest = dlx_manifest(&install_specs, &allow_build, &initial_cwd)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    aube_util::fs_atomic::atomic_write(&project_dir.join("package.json"), &manifest_bytes)
        .wrap_err("failed to write dlx package.json")?;

    // install::run pulls its project dir from std::env::current_dir(), which
    // is process-global state. The CwdGuard below captures the current dir,
    // switches into the scratch project for the duration of the install, and
    // restores the original on drop — so the exec path below, any error
    // diagnostic rendering, and even a panic unwinding past this frame all
    // observe the user's real cwd instead of a dir that's about to vanish.
    // Pin `project_dir` to the scratch path explicitly so install::run
    // does not walk upward looking for a workspace root — the scratch
    // dir lives under TMPDIR, which inside a parent workspace would
    // otherwise resolve to that workspace and install the wrong tree.
    let prev_cwd = {
        let _cwd_guard = CwdGuard::switch_to(&project_dir)?;
        let mut opts = dlx_install_options(&allow_build);
        opts.project_dir = Some(project_dir.clone());
        let install_result = super::install::run(opts).await;
        let prev = _cwd_guard.original.clone();
        install_result.wrap_err("dlx install failed")?;
        prev
        // _cwd_guard drops here, restoring cwd.
    };

    // `dlx` installs into a scratch tempdir, which honors `modulesDir`
    // from the user's `~/.npmrc` / `aube-workspace.yaml` if it's set
    // globally. Read the same setting here so the scratch bin dir
    // matches where the install actually wrote the bins.
    let modules_dir = super::project_modules_dir(&project_dir);
    let bin_dir = modules_dir.join(".bin");
    let mut declares_bin = false;
    // The bin that stands in for the inferred package name. `None` only for
    // a `-p` shell line, which already names its own commands.
    let resolved_bin = if explicit_package {
        (!shell_mode).then_some(bin_name)
    } else {
        // A hoisted transitive dependency may own .bin/<inferred>.
        // Consult the requested package even when that shim exists.
        let (pkg_name, _) = synthesize_dlx_dep(&install_specs[0]);
        let inferred = bin_name_for(&install_specs[0]);
        let declared =
            tokio::task::spawn_blocking(move || resolve_bin_from_package(&modules_dir, &pkg_name))
                .await??;
        // The package word of a shell line only ever stands for the
        // package's own bin. A `.bin/<inferred>` it doesn't declare came
        // from a dependency it bundles.
        declares_bin = declared.is_some();
        Some(declared.unwrap_or(inferred))
    };
    if let Some(name) = &resolved_bin
        && ((shell_mode && !declares_bin) || !bin_dir.join(name).exists())
    {
        let usage = if shell_mode {
            "-p <package> -c '<command line>'"
        } else {
            "-p <package> <bin>"
        };
        return Err(err!("dlx: binary not found after install: {name}")
            .code(aube_codes::errors::ERR_AUBE_DLX_NO_BIN)
            .help(format!(
                "the package may ship the binary under a different name — try `{} {usage}`",
                aube_util::cmd("dlx")
            )));
    }

    // Run from the user's original cwd so the invoked tool sees their
    // project, not the scratch dir — this matches pnpm dlx.
    //
    // Under `--shell-mode` we evaluate the joined positionals as a shell
    // line with the scratch project's `node_modules/.bin` prepended to
    // PATH, so pipelines/redirects work and the freshly installed bin
    // resolves first. Otherwise we exec the bin directly so its argv
    // round-trips bit-for-bit.
    let status = if shell_mode {
        // In shell-mode the positionals are literal shell-line fragments
        // that the caller explicitly wants sh to interpret (pipes,
        // redirects, subshells), which is why this call does not
        // shell-quote like aube exec --shell-mode does. Join with space
        // preserves that contract.
        let line = std::iter::once(command.as_str())
            .chain(bin_args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        // Without `-p` the installed bin takes the package's place.
        let inferred_bin = resolved_bin.map(|name| (bin_dir.join(&name), name));
        let direct_line = match &inferred_bin {
            Some((_, name)) => replace_package_word(&line, &install_specs[0], name),
            None => line.clone(),
        };
        let path_dirs = crate::runtime::user_command_path_entries(vec![bin_dir]);
        let mut new_path = aube_scripts::prepend_paths(&path_dirs);
        // A line that is one plain command runs without a shell at all.
        // `sh -c <cmd>` does not exec in place — dash stays resident as the
        // command's parent — and a non-interactive `sh` waiting on a
        // foreground child does not relay signals to it, so
        // `process_guard`'s forward-to-the-child hop would stop at that
        // shell and never reach the tool (discussion #1059). Dropping the
        // shell makes the tool the direct child, which is what the
        // forwarding was written against. `direct_argv` resolves against
        // `new_path` (not the process PATH, which is what `execvp` would
        // search) and declines for anything a shell might actually be
        // interpreting — pipes, redirects, expansions — so the
        // `--shell-mode` contract is unchanged. An inferred bin must also
        // resolve to the installed file, which a name containing a space
        // would not.
        let direct =
            aube_scripts::direct::direct_argv(&direct_line, &new_path).filter(|(program, _, _)| {
                inferred_bin
                    .as_ref()
                    .is_none_or(|(path, _)| path == program)
            });
        let mut cmd = match direct {
            Some((program, arg0, argv)) => aube_scripts::spawn_program(&program, arg0, argv),
            None => match &inferred_bin {
                // A shell gets the bin as a full path: a bare name
                // could be one of its builtins or keywords (`echo`, `if`),
                // a scoped name is never looked up on `PATH`, and the name
                // comes from the package's manifest, so it must not be read
                // as shell syntax.
                Some((path, _)) => {
                    let path = path.to_str().ok_or_else(|| {
                        err!(
                            "dlx: cannot run {} in a shell: the path is not valid UTF-8",
                            path.display()
                        )
                    })?;
                    let rest = replace_package_word(&line, &install_specs[0], "");
                    aube_scripts::spawn_shell_program(path, &rest, &mut new_path)
                        .wrap_err("failed to prepare the dlx shell command")?
                }
                None => aube_scripts::spawn_shell(&line),
            },
        };
        crate::runtime::apply_child_env(&mut cmd);
        cmd.env("PATH", &new_path)
            .current_dir(&prev_cwd)
            .stderr(aube_scripts::child_stderr());
        crate::process_guard::spawn_and_wait(cmd)
            .await
            .wrap_err("failed to execute dlx shell command")?
    } else {
        let resolved_bin_name = resolved_bin.expect("only a shell line has no resolved bin");
        let bin_path = bin_dir.join(&resolved_bin_name);
        let cmd = super::exec::build_bin_command(
            &prev_cwd,
            &bin_path,
            &resolved_bin_name,
            &bin_args,
            &[],
            false,
        );
        crate::process_guard::spawn_and_wait(cmd)
            .await
            .wrap_err("failed to execute dlx binary")?
    };

    // tmp drops here, removing the scratch project.
    drop(tmp);

    if !status.success() {
        // Propagate the dlx binary's non-zero exit up to the binary's single
        // `std::process::exit` rather than terminating here, keeping the
        // command embed-safe. The scratch project (`tmp`) is already dropped.
        return Ok(Some(aube_scripts::exit_code_from_status(status)));
    }
    Ok(None)
}

fn dlx_manifest(
    install_specs: &[String],
    allow_build: &[String],
    invocation_dir: &std::path::Path,
) -> jdx_err::Result<serde_json::Value> {
    // Minimal package.json. Version specs and dist-tags pass through as-is
    // — the resolver handles them exactly as it would from a real manifest.
    let mut deps = serde_json::Map::new();
    for spec in install_specs {
        let (mut name, value) = synthesize_dlx_dep(spec);
        let value = anchor_local_spec(&value, invocation_dir)?;
        if deps.contains_key(&name) {
            let mut suffix = 2usize;
            while deps.contains_key(&format!("{name}-{suffix}")) {
                suffix += 1;
            }
            name = format!("{name}-{suffix}");
        }
        deps.insert(name, serde_json::Value::String(value));
    }
    let mut manifest = serde_json::Map::from_iter([
        (
            "name".to_string(),
            serde_json::Value::String("aube-dlx".to_string()),
        ),
        (
            "version".to_string(),
            serde_json::Value::String("0.0.0".to_string()),
        ),
        ("private".to_string(), serde_json::Value::Bool(true)),
        ("dependencies".to_string(), serde_json::Value::Object(deps)),
    ]);
    if !allow_build.is_empty() {
        let allow_builds = serde_json::Map::from_iter(
            allow_build
                .iter()
                .map(|name| (name.clone(), serde_json::Value::Bool(true))),
        );
        manifest.insert(
            "pnpm".to_string(),
            serde_json::json!({ "allowBuilds": allow_builds }),
        );
    }
    Ok(serde_json::Value::Object(manifest))
}

fn dlx_install_options(allow_build: &[String]) -> InstallOptions {
    let mut opts = InstallOptions::with_mode(FrozenMode::No);
    // Explicitly selected executables retain live checks even with a large
    // transitive graph; the bloom optimization is for bulk project installs.
    opts.osv_transitive_check = true;
    // `dlx` executes bins from a throwaway project and deletes that project
    // immediately. Keeping package materialization inside the scratch tree is
    // what lets Node walk through `node_modules/.aube/node_modules`, the
    // hidden hoist fallback used by CLIs with undeclared runtime imports.
    let gvs = super::global_virtual_store_flags();
    if gvs.is_set() {
        opts.cli_flags.extend(gvs.to_cli_flag_bag());
    } else {
        opts.cli_flags.push((
            "disable-global-virtual-store".to_string(),
            "false".to_string(),
        ));
    }
    if allow_build.is_empty() {
        // Force ignore-scripts on transient dlx installs. User asked to
        // run one bin. They did not ask postinstall scripts on fresh
        // downloaded pkg to run. Without this, a user with
        // `allowedBuildDependencies=["*"]` in ~/.npmrc (common for
        // convenience) gets every dlx'd package running arbitrary
        // postinstall code. That is how supply chain attacks land.
        opts.ignore_scripts = true;
        opts.cli_flags
            .push(("ignore-scripts".to_string(), "true".to_string()));
    } else {
        // The isolated dlx allowlist should skip unapproved transitive
        // builds, not fail the one-off command because the user's project
        // has strictDepBuilds/paranoid enabled.
        opts.cli_flags
            .push(("strictDepBuilds".to_string(), "false".to_string()));
        opts.cli_flags
            .push(("paranoid".to_string(), "false".to_string()));
        opts.build_policy_override = Some(Arc::new(dlx_build_policy(allow_build)));
    }
    opts
}

fn dlx_build_policy(allow_build: &[String]) -> aube_scripts::BuildPolicy {
    let allow_builds = BTreeMap::from_iter(
        allow_build
            .iter()
            .map(|name| (name.clone(), AllowBuildRaw::Bool(true))),
    );
    let (policy, warnings) = aube_scripts::BuildPolicy::from_config(&allow_builds, &[], &[], false);
    for warning in warnings {
        crate::progress::safe_eprintln(&format!("warn: --allow-build: {warning}"));
    }
    policy
}

/// RAII guard that swaps the process cwd on construction and restores it
/// on drop — including when the enclosing scope unwinds due to a panic.
struct CwdGuard {
    original: std::path::PathBuf,
}

impl CwdGuard {
    fn switch_to(new_dir: &std::path::Path) -> jdx_err::Result<Self> {
        let original = std::env::current_dir()?;
        std::env::set_current_dir(new_dir).wrap_err("failed to switch into dlx scratch dir")?;
        Ok(Self { original })
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        // Best-effort: if restoring the cwd fails we can't meaningfully
        // recover, but we also don't want to double-panic from Drop.
        let _ = std::env::set_current_dir(&self.original);
    }
}

/// Strip any `@version` suffix from a package spec, preserving `@scope/`
/// prefixes. Dlx defaults to the `latest` dist-tag when no version is given,
/// so the spec arm of `split_name_spec` becomes `"latest"` here.
fn split_spec(spec: &str) -> (&str, &str) {
    let (name, version) = super::split_name_spec(spec);
    (name, version.unwrap_or("latest"))
}

fn is_non_registry_spec(s: &str) -> bool {
    if s.starts_with("github:")
        || s.starts_with("gitlab:")
        || s.starts_with("bitbucket:")
        || s.starts_with("gist:")
        || s.starts_with("git+")
        || s.starts_with("git://")
        || s.starts_with("https://")
        || s.starts_with("http://")
        || s.starts_with("ssh://")
        || s.starts_with("file:")
        || s.starts_with("link:")
    {
        return true;
    }
    is_scp_form(s) || is_owner_repo_shorthand(s)
}

/// SCP-form `user@host:path` is only treated as Git for the three known
/// providers, matching pnpm 11. Unknown hosts fall through (pnpm treats
/// them as local paths).
fn is_scp_form(s: &str) -> bool {
    if s.contains("://") {
        return false;
    }
    let Some(colon) = s.find(':') else {
        return false;
    };
    let before = &s[..colon];
    let Some(at) = before.find('@') else {
        return false;
    };
    let user = &before[..at];
    let host = &before[at + 1..];
    if user.is_empty() || host.is_empty() {
        return false;
    }
    matches!(host, "github.com" | "gitlab.com" | "bitbucket.org")
}

/// Pnpm 11: a bare `owner/repo[#ref]` with no provider prefix defaults
/// to GitHub. Distinguished from registry specs (`name`, `@scope/name`,
/// `name@version`) by: no leading `@`, no `@` anywhere (registry version
/// separator), no `:` (URL/SCP), exactly one `/`, both halves non-empty.
fn is_owner_repo_shorthand(s: &str) -> bool {
    let body = s.split('#').next().unwrap_or(s);
    if body.starts_with('@') || body.contains('@') || body.contains(':') {
        return false;
    }
    let mut parts = body.splitn(2, '/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(repo) = parts.next() else {
        return false;
    };
    !owner.is_empty() && !repo.is_empty() && !repo.contains('/')
}

fn derive_dlx_pkg_name(spec: &str) -> Option<String> {
    let body = spec.split('#').next().unwrap_or(spec);
    let after_colon = body.rsplit(':').next().unwrap_or(body);
    // `\` too: a Windows `file:` path (`file:C:\tools\cli`) has no `/`.
    let last = after_colon
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(after_colon);
    let trimmed = last.strip_suffix(".git").unwrap_or(last);
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// A relative `file:` / `link:` spec made absolute against `invocation_dir`.
/// The scratch project dlx installs into lives under TMPDIR, so a path the
/// user wrote relative to where they ran `aube dlx` would otherwise resolve
/// against that scratch dir and never be found — `npx -p file:./tool`
/// resolves it from the invoking directory too. Every other spec passes
/// through unchanged.
fn anchor_local_spec(value: &str, invocation_dir: &std::path::Path) -> jdx_err::Result<String> {
    for prefix in ["file:", "link:"] {
        if let Some(path) = value.strip_prefix(prefix)
            && std::path::Path::new(path).is_relative()
        {
            // `package.json` holds UTF-8 strings, so a path that isn't
            // valid UTF-8 can't be written there without changing it.
            let anchored = invocation_dir.join(path);
            let anchored = anchored.to_str().ok_or_else(|| {
                err!(
                    "cannot resolve `{value}` from {}: the path is not valid UTF-8",
                    invocation_dir.display()
                )
            })?;
            return Ok(format!("{prefix}{anchored}"));
        }
    }
    Ok(value.to_string())
}

fn synthesize_dlx_dep(spec: &str) -> (String, String) {
    if is_owner_repo_shorthand(spec) {
        // Rewrite to the explicit `github:` form so the resolver picks
        // it up via the same code path as `aube dlx github:owner/repo`.
        let name = derive_dlx_pkg_name(spec).unwrap_or_else(|| "aube-dlx-pkg".to_string());
        return (name, format!("github:{spec}"));
    }
    if is_non_registry_spec(spec) {
        let name = derive_dlx_pkg_name(spec).unwrap_or_else(|| "aube-dlx-pkg".to_string());
        return (name, spec.to_string());
    }
    let (name, version) = split_spec(spec);
    (name.to_string(), version.to_string())
}

/// The binary name `aube dlx <cmd>` should resolve to — strip any version
/// suffix and any `@scope/` prefix, since `node_modules/.bin/` is flat and
/// scoped packages still land under their unscoped bin name.
fn bin_name_for(command: &str) -> String {
    if is_non_registry_spec(command) {
        return derive_dlx_pkg_name(command).unwrap_or_else(|| "aube-dlx-pkg".to_string());
    }
    let (name, _) = split_spec(command);
    name.rsplit('/').next().unwrap_or(name).to_string()
}

/// Swap the package spec that starts a shell line for the bin it installed,
/// leaving the rest of the line untouched: `@changesets/cli --version`
/// becomes `changeset --version`.
fn replace_package_word(line: &str, package_spec: &str, bin: &str) -> String {
    let line = line.trim_start();
    let rest = line.strip_prefix(package_spec).unwrap_or(line);
    format!("{bin}{rest}")
}

fn can_use_local_bin(command: &str) -> bool {
    !is_non_registry_spec(command) && super::split_name_spec(command).1.is_none()
}

/// Infer the command from the installed package's `bin` field. For example,
/// `aube dlx @tanstack/cli create` works (ships its bin as `tanstack`, not
/// `cli`) and `aube dlx which` works (ships `node-which`).
///
/// `modules_dir` is the project's resolved virtual-modules directory — the
/// same one we derive the `.bin` path from, so a user with a custom
/// `modulesDir` still sees the fallback work. Distinct targets require an explicit choice.
fn resolve_bin_from_package(
    modules_dir: &std::path::Path,
    pkg_name: &str,
) -> jdx_err::Result<Option<String>> {
    let pkg_json_path = modules_dir.join(pkg_name).join("package.json");
    let manifest = std::fs::read(pkg_json_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let Some(bin) = manifest.as_ref().and_then(|pkg| pkg.get("bin")) else {
        return Ok(None);
    };
    let inferred = pkg_name.rsplit('/').next().unwrap_or(pkg_name);
    match bin {
        serde_json::Value::String(_) => Ok(Some(inferred.to_string())),
        serde_json::Value::Object(bins) => {
            // Only consider entries eligible for linking into .bin.
            let candidates: Vec<_> = bins
                .iter()
                .filter_map(|(name, value)| {
                    let target = value.as_str()?;
                    aube_linker::validate_bin_name(name).ok()?;
                    aube_linker::validate_bin_target(target).ok()?;
                    let path = std::path::Path::new(target);
                    Some((name.as_str(), path.strip_prefix(".").unwrap_or(path)))
                })
                .collect();
            if candidates.iter().any(|&(name, _)| name == inferred) {
                return Ok(Some(inferred.to_string()));
            }
            let Some(&(name, first)) = candidates.first() else {
                return Ok(None);
            };
            // Aliases share one executable. Prefer the first in manifest order.
            if candidates.iter().all(|&(_, target)| target == first) {
                return Ok(Some(name.to_string()));
            }
            Err(err!(
                "dlx: {pkg_name} provides multiple binaries: {}",
                candidates
                    .iter()
                    .map(|&(name, _)| name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .code(aube_codes::errors::ERR_AUBE_DLX_AMBIGUOUS_BIN)
            .help(format!(
                "choose a binary with `{} -p <package> <bin>`",
                aube_util::cmd("dlx")
            )))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_spec_plain() {
        assert_eq!(split_spec("cowsay"), ("cowsay", "latest"));
    }

    #[test]
    fn split_spec_versioned() {
        assert_eq!(split_spec("cowsay@1.5.0"), ("cowsay", "1.5.0"));
    }

    #[test]
    fn split_spec_scoped() {
        assert_eq!(split_spec("@scope/foo"), ("@scope/foo", "latest"));
    }

    #[test]
    fn split_spec_scoped_versioned() {
        assert_eq!(split_spec("@scope/foo@2.0.0"), ("@scope/foo", "2.0.0"));
    }

    #[test]
    fn bin_name_strips_scope_and_version() {
        assert_eq!(bin_name_for("cowsay@1.5.0"), "cowsay");
        assert_eq!(bin_name_for("@scope/foo@2"), "foo");
        assert_eq!(bin_name_for("@scope/foo"), "foo");
    }

    #[test]
    fn replace_package_word_keeps_the_rest_of_the_line() {
        assert_eq!(
            replace_package_word("@changesets/cli --version", "@changesets/cli", "changeset"),
            "changeset --version"
        );
        assert_eq!(
            replace_package_word("  which@4 a  |  tr a b", "which@4", "node-which"),
            "node-which a  |  tr a b"
        );
    }

    #[test]
    fn local_bin_shortcut_only_applies_to_bare_registry_names() {
        assert!(can_use_local_bin("cowsay"));
        assert!(can_use_local_bin("@scope/foo"));
        assert!(!can_use_local_bin("cowsay@1.5.0"));
        assert!(!can_use_local_bin("cowsay@next"));
        assert!(!can_use_local_bin("@scope/foo@2"));
        assert!(!can_use_local_bin("github:owner/repo"));
    }

    #[test]
    fn dlx_install_disables_global_virtual_store() {
        let opts = dlx_install_options(&[]);
        assert!(opts.osv_transitive_check);
        let empty_workspace = std::collections::BTreeMap::new();
        let empty_env = Vec::new();
        let ctx = aube_settings::ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &empty_workspace,
            env: &empty_env,
            cli: &opts.cli_flags,
            embedder_defaults: &[],
        };
        assert_eq!(
            aube_settings::resolved::enable_global_virtual_store(&ctx),
            Some(false)
        );
    }

    #[test]
    fn dlx_install_skips_scripts_by_default() {
        let opts = dlx_install_options(&[]);
        assert!(opts.ignore_scripts);
        assert!(
            opts.cli_flags
                .iter()
                .any(|(key, value)| { key == "ignore-scripts" && value == "true" })
        );
    }

    #[test]
    fn dlx_install_allows_scripts_when_builds_are_approved() {
        let allow_build = vec!["esbuild".to_string()];
        let opts = dlx_install_options(&allow_build);
        assert!(!opts.ignore_scripts);
        assert!(opts.build_policy_override.is_some());
        assert!(
            opts.cli_flags
                .iter()
                .any(|(key, value)| { key == "strictDepBuilds" && value == "false" })
        );
        assert!(
            opts.cli_flags
                .iter()
                .any(|(key, value)| { key == "paranoid" && value == "false" })
        );
        assert!(
            !opts
                .cli_flags
                .iter()
                .any(|(key, _)| key == "ignore-scripts")
        );
    }

    #[test]
    fn dlx_build_policy_only_allows_explicit_approvals() {
        let allow_build = vec!["esbuild".to_string()];
        let policy = dlx_build_policy(&allow_build);
        assert_eq!(
            policy.decide("esbuild", "0.25.0"),
            aube_scripts::AllowDecision::Allow
        );
        assert_eq!(
            policy.decide("sharp", "0.33.0"),
            aube_scripts::AllowDecision::Unspecified
        );
    }

    #[test]
    fn dlx_manifest_records_allow_build_approvals() {
        let install_specs = vec!["vite".to_string()];
        let allow_build = vec!["esbuild".to_string()];
        let manifest =
            dlx_manifest(&install_specs, &allow_build, std::path::Path::new(".")).unwrap();
        assert_eq!(manifest["dependencies"]["vite"], "latest");
        assert_eq!(manifest["pnpm"]["allowBuilds"]["esbuild"], true);
    }

    #[test]
    fn dlx_manifest_omits_policy_when_no_builds_are_approved() {
        let install_specs = vec!["vite".to_string()];
        let manifest = dlx_manifest(&install_specs, &[], std::path::Path::new(".")).unwrap();
        assert!(manifest.get("pnpm").is_none());
    }

    fn write_pkg_json(modules_dir: &std::path::Path, pkg_name: &str, pkg_json: serde_json::Value) {
        let dir = modules_dir.join(pkg_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::to_string_pretty(&pkg_json).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn resolve_bin_single_object_bin_picks_it() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(
            tmp.path(),
            "@tanstack/cli",
            serde_json::json!({
                "name": "@tanstack/cli",
                "bin": {"tanstack": "dist/bin.js"},
            }),
        );
        assert_eq!(
            resolve_bin_from_package(tmp.path(), "@tanstack/cli").unwrap(),
            Some("tanstack".to_string())
        );
    }

    #[test]
    fn resolve_bin_object_with_matching_key_prefers_it() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(
            tmp.path(),
            "foo",
            serde_json::json!({
                "name": "foo",
                "bin": {"foo-helper": "y.js", "foo": "x.js"},
            }),
        );
        assert_eq!(
            resolve_bin_from_package(tmp.path(), "foo").unwrap(),
            Some("foo".to_string())
        );
    }

    #[test]
    fn resolve_bin_prefers_first_alias_over_hoisted_shim() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".bin")).unwrap();
        std::fs::write(tmp.path().join(".bin/cli"), "transitive").unwrap();
        write_pkg_json(
            tmp.path(),
            "@scope/cli",
            serde_json::json!({
                "bin": {"tool": "./bin/tool", "alias": "bin/tool", "tool2": ".//bin/tool"},
            }),
        );
        assert_eq!(
            resolve_bin_from_package(tmp.path(), "@scope/cli")
                .unwrap()
                .as_deref(),
            Some("tool")
        );
    }

    #[test]
    fn resolve_bin_skips_entries_rejected_by_linker() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(
            tmp.path(),
            "foo",
            serde_json::json!({
                "bin": {"../bad": "bin/tool", "bad": "../tool", "tool": "bin/tool"},
            }),
        );
        assert_eq!(
            resolve_bin_from_package(tmp.path(), "foo")
                .unwrap()
                .as_deref(),
            Some("tool")
        );
    }

    #[test]
    fn resolve_bin_lists_distinct_choices() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(
            tmp.path(),
            "foo",
            serde_json::json!({
                "name": "foo",
                "bin": {"a": "a.js", "b": "b.js"},
            }),
        );
        let err = resolve_bin_from_package(tmp.path(), "foo").unwrap_err();
        assert!(err.to_string().contains("a, b"));
    }

    #[test]
    fn resolve_bin_string_bin_returns_package_tail() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(
            tmp.path(),
            "@scope/foo",
            serde_json::json!({
                "name": "@scope/foo",
                "bin": "./x.js",
            }),
        );
        assert_eq!(
            resolve_bin_from_package(tmp.path(), "@scope/foo").unwrap(),
            Some("foo".to_string())
        );
    }

    #[test]
    fn resolve_bin_no_bin_field_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        write_pkg_json(tmp.path(), "foo", serde_json::json!({"name": "foo"}));
        assert_eq!(resolve_bin_from_package(tmp.path(), "foo").unwrap(), None);
    }

    #[test]
    fn synthesize_dlx_dep_handles_github_shorthand() {
        let (name, value) = synthesize_dlx_dep("github:user/repo");
        assert_eq!(name, "repo");
        assert_eq!(value, "github:user/repo");
    }

    #[test]
    fn synthesize_dlx_dep_handles_github_shorthand_with_ref() {
        let (name, value) = synthesize_dlx_dep("github:user/repo#v1.2.3");
        assert_eq!(name, "repo");
        assert_eq!(value, "github:user/repo#v1.2.3");
    }

    #[test]
    fn synthesize_dlx_dep_names_windows_file_paths_after_their_last_segment() {
        let (name, value) = synthesize_dlx_dep(r"file:C:\Users\me\tools\printer");
        assert_eq!(name, "printer");
        assert_eq!(value, r"file:C:\Users\me\tools\printer");
        let (name, _) = synthesize_dlx_dep(r"file:.\tools\printer");
        assert_eq!(name, "printer");
        assert_eq!(bin_name_for(r"file:C:\Users\me\tools\printer"), "printer");
    }

    #[test]
    fn anchor_local_spec_rejects_an_invocation_dir_that_is_not_utf8() {
        #[cfg(unix)]
        let dir = {
            use std::os::unix::ffi::OsStrExt;
            std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/work/\xff"))
        };
        #[cfg(windows)]
        let dir = {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = r"C:\work\".encode_utf16().collect();
            wide.push(0xD800);
            std::path::PathBuf::from(std::ffi::OsString::from_wide(&wide))
        };
        assert!(anchor_local_spec("file:./tool", &dir).is_err());
        assert_eq!(
            anchor_local_spec("^1.2.3", &dir).unwrap(),
            "^1.2.3",
            "specs that need no anchoring still pass through"
        );
    }

    #[test]
    fn anchor_local_spec_resolves_relative_paths_from_the_invocation_dir() {
        let dir = std::path::Path::new("/work/app");
        assert_eq!(
            anchor_local_spec("file:../tools/printer", dir).unwrap(),
            format!("file:{}", dir.join("../tools/printer").display())
        );
        assert_eq!(
            anchor_local_spec("link:./tool", dir).unwrap(),
            format!("link:{}", dir.join("./tool").display())
        );
        let absolute = std::env::temp_dir().join("tool");
        let absolute_spec = format!("file:{}", absolute.display());
        assert_eq!(
            anchor_local_spec(&absolute_spec, dir).unwrap(),
            absolute_spec
        );
        assert_eq!(
            anchor_local_spec("github:user/repo", dir).unwrap(),
            "github:user/repo"
        );
        assert_eq!(anchor_local_spec("^1.2.3", dir).unwrap(), "^1.2.3");
    }

    #[test]
    fn dlx_manifest_anchors_named_local_specs() {
        let dir = std::path::Path::new("/work/app");
        let manifest = dlx_manifest(&["printer@file:./printer".to_string()], &[], dir).unwrap();
        assert_eq!(
            manifest["dependencies"]["printer"],
            format!("file:{}", dir.join("./printer").display())
        );
    }

    #[test]
    fn synthesize_dlx_dep_handles_scp_url() {
        let (name, value) = synthesize_dlx_dep("git@github.com:user/repo.git");
        assert_eq!(name, "repo");
        assert_eq!(value, "git@github.com:user/repo.git");
    }

    #[test]
    fn synthesize_dlx_dep_handles_scp_url_bitbucket() {
        let (name, value) = synthesize_dlx_dep("git@bitbucket.org:pnpmjs/git-resolver.git");
        assert_eq!(name, "git-resolver");
        assert_eq!(value, "git@bitbucket.org:pnpmjs/git-resolver.git");
    }

    #[test]
    fn synthesize_dlx_dep_rejects_unknown_host_scp() {
        // pnpm 11 treats `user@unknown-host:path` as a local path, not Git.
        // Aube falls through to registry handling — the install will fail
        // later with a clearer error than silently cloning an arbitrary host.
        let (name, _) = synthesize_dlx_dep("alice@host.example.com:org/repo.git");
        assert_ne!(name, "repo");
    }

    #[test]
    fn synthesize_dlx_dep_handles_owner_repo_shorthand() {
        let (name, value) = synthesize_dlx_dep("zkochan/is-negative");
        assert_eq!(name, "is-negative");
        assert_eq!(value, "github:zkochan/is-negative");
    }

    #[test]
    fn synthesize_dlx_dep_handles_owner_repo_shorthand_with_ref() {
        let (name, value) = synthesize_dlx_dep("zkochan/is-negative#2.0.1");
        assert_eq!(name, "is-negative");
        assert_eq!(value, "github:zkochan/is-negative#2.0.1");
    }

    #[test]
    fn synthesize_dlx_dep_handles_git_plus_url() {
        let (name, value) = synthesize_dlx_dep("git+https://host/u/r.git#v1");
        assert_eq!(name, "r");
        assert_eq!(value, "git+https://host/u/r.git#v1");
    }

    #[test]
    fn synthesize_dlx_dep_registry_spec_unchanged() {
        let (name, value) = synthesize_dlx_dep("lodash@4.17.0");
        assert_eq!(name, "lodash");
        assert_eq!(value, "4.17.0");
    }

    #[test]
    fn synthesize_dlx_dep_scoped_registry_spec_unchanged() {
        let (name, value) = synthesize_dlx_dep("@babel/core@7.0.0");
        assert_eq!(name, "@babel/core");
        assert_eq!(value, "7.0.0");
    }

    #[test]
    fn bin_name_for_non_registry_spec_uses_repo_name() {
        assert_eq!(bin_name_for("github:user/repo"), "repo");
        assert_eq!(bin_name_for("git@github.com:user/repo.git"), "repo");
    }
}
