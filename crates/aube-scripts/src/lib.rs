//! Lifecycle script runner for aube.
//!
//! **Security model**:
//! - Scripts from the **root package** (the project's own `package.json`)
//!   run by default. They're written by the user, so they're trusted the
//!   same way a user trusts `aube run <script>`.
//! - Scripts from **installed dependencies** (e.g. `node-gyp` postinstall
//!   from a native module) are SKIPPED by default. A package runs its
//!   lifecycle scripts only if the active [`BuildPolicy`] allows it —
//!   configured via `pnpm.allowBuilds` in `package.json`, `allowBuilds`
//!   in `aube-workspace.yaml` (or `pnpm-workspace.yaml`), or the
//!   escape-hatch `--dangerously-allow-all-builds` flag.
//! - `--ignore-scripts` forces everything off, matching pnpm/npm.

pub mod content_sniff;
pub mod direct;
pub mod policy;

#[cfg(target_os = "linux")]
mod linux_jail;

#[cfg(windows)]
mod windows_job;

pub use content_sniff::{Suspicion, SuspicionKind, sniff_lifecycle};
pub use policy::{AllowDecision, BuildPolicy, BuildPolicyError, pattern_matches};

use aube_manifest::PackageJson;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

const MAX_SCRIPT_OUTPUT_RECORD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptOutputStream {
    Stdout,
    Stderr,
}

pub trait ScriptOutputReporter: Send + Sync + 'static {
    fn report(&self, stream: ScriptOutputStream, line: String);
}

/// Env var naming the executable that can dispatch aube's CLI — the running
/// program, whether that is aube itself or a host that embedded it. Aube's
/// `npm_execpath` shim reads it rather than baking a path into the cached
/// file, so a host that moves or upgrades keeps working. Set on every
/// lifecycle script, exactly like `AUBE_NODE_GYP_EXE`.
pub const CLI_EXE_ENV: &str = "AUBE_CLI_EXE";

/// Settings that affect every package-script shell aube spawns.
#[derive(Debug, Clone, Default)]
pub struct ScriptSettings {
    pub node_options: Option<String>,
    pub script_shell: Option<PathBuf>,
    pub unsafe_perm: Option<bool>,
    pub shell_emulator: bool,
    /// Directory of the project's resolved Node runtime. `None` when no
    /// runtime switching is active.
    pub node_bin_dir: Option<PathBuf>,
    /// The node exported as `NODE` (npm parity) — the program a
    /// script's `$NODE` / bare `node` re-spawns. A wrapper's shim; the
    /// real binary otherwise.
    pub node_program: Option<PathBuf>,
    /// The node exported as `npm_node_execpath` — the *real* binary
    /// node-gyp reads to find Node's install prefix. Equals
    /// [`Self::node_program`] unless a wrapper split them apart.
    pub node_execpath: Option<PathBuf>,
    /// Extra environment an embedder contributes to every script,
    /// applied last (after `env_clear`) so it survives the jail. Merge
    /// semantics against aube's own values are resolved upstream; these
    /// are plain overrides. (`NODE_OPTIONS` folding happens through
    /// [`Self::node_options`].)
    pub extra_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// The top-level package-manager command, exported as `npm_command`
    /// (npm/pnpm parity): `"run-script"` for `aube run`, `"install"`
    /// for install lifecycle hooks, `"rebuild"`, `"pack"`, etc. `None`
    /// leaves `npm_command` unset.
    pub command: Option<String>,
    /// Path to a runnable `node-gyp` stand-in, exported as
    /// `npm_config_node_gyp` (npm/pnpm parity). npm/pnpm point this at
    /// their bundled `node-gyp/bin/node-gyp.js`; aube bootstraps node-gyp
    /// lazily, so this is a tiny shim that resolves (and bootstraps on
    /// first use) the real node-gyp and forwards argv. `None` leaves
    /// `npm_config_node_gyp` unset.
    pub node_gyp_js: Option<PathBuf>,
    /// The proxy aube resolved for its own registry traffic, re-exported
    /// to lifecycle scripts as the standard `HTTPS_PROXY` / `HTTP_PROXY`
    /// / `NO_PROXY` env vars (plus `NODE_USE_ENV_PROXY=1`) so a script's
    /// own `fetch()` / `http` calls honor the same proxy. aube reaches
    /// scripts as `npm_config_proxy`, which Node ignores — only these
    /// vars work. `None` on each leaves the corresponding var unset; the
    /// proxy block is skipped entirely when both `http_proxy` and
    /// `https_proxy` are `None`.
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

/// Native build jail applied to dependency lifecycle scripts.
#[derive(Debug, Clone)]
pub struct ScriptJail {
    pub package_dir: PathBuf,
    pub env: Vec<String>,
    pub read_paths: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub network: bool,
}

impl ScriptJail {
    pub fn new(package_dir: impl Into<PathBuf>) -> Self {
        Self {
            package_dir: package_dir.into(),
            env: Vec::new(),
            read_paths: Vec::new(),
            write_paths: Vec::new(),
            network: false,
        }
    }

    pub fn with_env(mut self, env: impl IntoIterator<Item = String>) -> Self {
        self.env = env.into_iter().collect();
        self
    }

    pub fn with_read_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.read_paths = paths.into_iter().collect();
        self
    }

    pub fn with_write_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.write_paths = paths.into_iter().collect();
        self
    }

    pub fn with_network(mut self, network: bool) -> Self {
        self.network = network;
        self
    }
}

pub struct ScriptJailHomeCleanup {
    path: PathBuf,
}

impl ScriptJailHomeCleanup {
    pub fn new(jail: &ScriptJail) -> Self {
        Self {
            path: jail_home(&jail.package_dir),
        }
    }
}

impl Drop for ScriptJailHomeCleanup {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(err) = std::fs::remove_dir_all(&self.path)
        {
            tracing::debug!("failed to clean jail HOME {}: {err}", self.path.display());
        }
    }
}

#[derive(Clone, Default)]
struct ScriptSettingsState {
    settings: ScriptSettings,
    node_bin_dir_precedes_project_bins: bool,
    output_reporter: Option<std::sync::Arc<dyn ScriptOutputReporter>>,
    /// The npm-compatible executable exported as `npm_execpath`. See
    /// [`set_pm_execpath`].
    pm_execpath: Option<PathBuf>,
}

static SCRIPT_SETTINGS: std::sync::OnceLock<std::sync::RwLock<ScriptSettingsState>> =
    std::sync::OnceLock::new();

type ScriptSettingsSlot = std::sync::Arc<std::sync::RwLock<ScriptSettingsState>>;

tokio::task_local! {
    static INSTALL_SCRIPT_SETTINGS: ScriptSettingsSlot;
}

/// Run an install with an isolated script-settings snapshot.
pub async fn scope<F: std::future::Future>(future: F) -> F::Output {
    INSTALL_SCRIPT_SETTINGS
        .scope(
            std::sync::Arc::new(std::sync::RwLock::new(ScriptSettingsState::default())),
            future,
        )
        .await
}

/// Propagate the current install's script settings into a spawned task.
pub fn scope_current<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    let settings = INSTALL_SCRIPT_SETTINGS.try_with(std::sync::Arc::clone).ok();
    async move {
        match settings {
            Some(settings) => INSTALL_SCRIPT_SETTINGS.scope(settings, future).await,
            None => future.await,
        }
    }
}

fn script_settings_lock() -> &'static std::sync::RwLock<ScriptSettingsState> {
    SCRIPT_SETTINGS.get_or_init(|| std::sync::RwLock::new(ScriptSettingsState::default()))
}

/// Replace the current install's script settings snapshot, or the process-wide
/// fallback when called outside an install scope.
pub fn set_script_settings(settings: ScriptSettings) {
    set_script_settings_with_path_order(settings, false);
}

/// Replace the script settings and control whether the runtime bin directory
/// precedes project-local bins. Wrapping runtimes use `true` so a local `node`
/// cannot bypass their shim; selectors use `false`.
#[doc(hidden)]
pub fn set_script_settings_with_path_order(
    settings: ScriptSettings,
    node_bin_dir_precedes_project_bins: bool,
) {
    if INSTALL_SCRIPT_SETTINGS
        .try_with(|slot| match slot.write() {
            Ok(mut guard) => {
                guard.settings = settings.clone();
                guard.node_bin_dir_precedes_project_bins = node_bin_dir_precedes_project_bins;
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.settings = settings.clone();
                guard.node_bin_dir_precedes_project_bins = node_bin_dir_precedes_project_bins;
            }
        })
        .is_ok()
    {
        return;
    }
    match script_settings_lock().write() {
        Ok(mut guard) => {
            guard.settings = settings;
            guard.node_bin_dir_precedes_project_bins = node_bin_dir_precedes_project_bins;
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.settings = settings;
            guard.node_bin_dir_precedes_project_bins = node_bin_dir_precedes_project_bins;
        }
    }
}

/// Route lifecycle child output through an embedding host. When unset,
/// scripts inherit the parent process's stdout and stderr as usual.
pub fn set_output_reporter(reporter: Option<std::sync::Arc<dyn ScriptOutputReporter>>) {
    if INSTALL_SCRIPT_SETTINGS
        .try_with(|slot| match slot.write() {
            Ok(mut guard) => guard.output_reporter = reporter.clone(),
            Err(poisoned) => poisoned.into_inner().output_reporter = reporter.clone(),
        })
        .is_ok()
    {
        return;
    }
    match script_settings_lock().write() {
        Ok(mut guard) => guard.output_reporter = reporter,
        Err(poisoned) => poisoned.into_inner().output_reporter = reporter,
    }
}

/// Register the npm-compatible executable exported as `npm_execpath` — what
/// a lifecycle script re-invokes to reach *this* package manager
/// (`${npm_execpath} run build`).
///
/// Unset (the default) names aube's own binary when aube is the running
/// program, and leaves `npm_execpath` unset under an embedder: the running
/// executable is then the host's, and its CLI is not aube's. Pass a shim that
/// re-enters aube to restore the variable there.
pub fn set_pm_execpath(path: Option<PathBuf>) {
    if INSTALL_SCRIPT_SETTINGS
        .try_with(|slot| match slot.write() {
            Ok(mut guard) => guard.pm_execpath = path.clone(),
            Err(poisoned) => poisoned.into_inner().pm_execpath = path.clone(),
        })
        .is_ok()
    {
        return;
    }
    match script_settings_lock().write() {
        Ok(mut guard) => guard.pm_execpath = path,
        Err(poisoned) => poisoned.into_inner().pm_execpath = path,
    }
}

fn script_settings_state() -> ScriptSettingsState {
    if let Ok(state) = INSTALL_SCRIPT_SETTINGS.try_with(|slot| match slot.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }) {
        return state;
    }
    match script_settings_lock().read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn script_settings() -> ScriptSettings {
    script_settings_state().settings
}

#[cfg(test)]
mod scoped_settings_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn install_script_settings_are_isolated_and_propagated() {
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let first_barrier = std::sync::Arc::clone(&barrier);
        let second_barrier = std::sync::Arc::clone(&barrier);

        let first = scope(async move {
            set_script_settings_with_path_order(
                ScriptSettings {
                    command: Some("first".to_string()),
                    ..ScriptSettings::default()
                },
                true,
            );
            first_barrier.wait().await;
            tokio::spawn(scope_current(async {
                let state = script_settings_state();
                (
                    state.settings.command,
                    state.node_bin_dir_precedes_project_bins,
                )
            }))
            .await
            .unwrap()
        });
        let second = scope(async move {
            set_script_settings(ScriptSettings {
                command: Some("second".to_string()),
                ..ScriptSettings::default()
            });
            second_barrier.wait().await;
            tokio::spawn(scope_current(async {
                let state = script_settings_state();
                (
                    state.settings.command,
                    state.node_bin_dir_precedes_project_bins,
                )
            }))
            .await
            .unwrap()
        });

        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.0.as_deref(), Some("first"));
        assert!(first.1);
        assert_eq!(second.0.as_deref(), Some("second"));
        assert!(!second.1);
    }
}

/// Prepend `bin_dir` to the current `PATH` using the platform's path
/// separator (`:` on Unix, `;` on Windows).
pub fn prepend_path(bin_dir: &Path) -> std::ffi::OsString {
    prepend_paths(std::slice::from_ref(&bin_dir.to_path_buf()))
}

/// [`prepend_path`] for multiple directories, prepended in order.
pub fn prepend_paths(bin_dirs: &[PathBuf]) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut entries: Vec<PathBuf> = bin_dirs.to_vec();
    entries.extend(std::env::split_paths(&path));
    std::env::join_paths(entries).unwrap_or(path)
}

/// Place a runtime bin directory around project-local bin directories.
/// Wrappers lead so a local `node` cannot bypass their shim; selectors follow
/// so package-provided commands retain normal precedence.
pub fn order_path_entries(
    mut project_bins: Vec<PathBuf>,
    runtime_bin: Option<&Path>,
    runtime_precedes_project_bins: bool,
) -> Vec<PathBuf> {
    let Some(runtime_bin) = runtime_bin else {
        return project_bins;
    };
    if runtime_precedes_project_bins {
        project_bins.insert(0, runtime_bin.to_path_buf());
    } else {
        project_bins.push(runtime_bin.to_path_buf());
    }
    project_bins
}

#[cfg(test)]
mod path_entry_tests {
    use super::*;

    #[test]
    fn wrapper_runtime_leads_project_bins() {
        let runtime = Path::new("/shim");
        let project = PathBuf::from("/project/node_modules/.bin");
        assert_eq!(
            order_path_entries(vec![project.clone()], Some(runtime), true),
            vec![runtime.to_path_buf(), project]
        );
    }

    #[test]
    fn selector_runtime_follows_project_bins() {
        let runtime = Path::new("/opt/node/bin");
        let project = PathBuf::from("/project/node_modules/.bin");
        assert_eq!(
            order_path_entries(vec![project.clone()], Some(runtime), false),
            vec![project, runtime.to_path_buf()]
        );
    }
}

/// Spawn a shell command line. On Unix we go through `sh -c`, on
/// Windows through `cmd.exe /d /s /c` — matching what npm passes in
/// `@npmcli/run-script`.
///
/// On Windows, the script command line is appended with
/// [`std::os::windows::process::CommandExt::raw_arg`] instead of
/// the normal `.arg()` path. `.arg()` would run the string through
/// Rust's `CommandLineToArgvW`-oriented encoder, which wraps it in
/// `"..."` and escapes interior `"` as `\"` — but `cmd.exe` parses
/// command lines with a different set of rules and does not
/// understand `\"`, so a script like
/// `node -e "require('is-odd')(3)"` arrives mangled. `raw_arg`
/// hands the command line to `CreateProcessW` verbatim, so we
/// control the exact bytes cmd.exe sees. We wrap the whole script
/// in an outer pair of double quotes, which `/s` tells cmd.exe to
/// strip (just those outer quotes — the rest of the string is
/// preserved literally). This is the same trick
/// `@npmcli/run-script` and `node-cross-spawn` use.
pub fn spawn_shell(script_cmd: &str) -> tokio::process::Command {
    let settings = script_settings();
    spawn_shell_with_settings(script_cmd, &settings)
}

/// Spawn a shell line that runs the installed bin at `program`, a full path,
/// followed by `rest`, which is shell source and reaches the shell unchanged.
/// `program`'s directory must be the caller's to write in, and the caller
/// must set `search_path` as the child's `PATH` afterwards.
///
/// `cmd.exe` expands `%NAME%` inside double quotes and, on a command line,
/// has no escape for it. Passing the path in a variable doesn't help either:
/// each side of a pipe runs in a second `cmd.exe`, which expands the
/// substituted value again. So a path containing `%` can't be in the line
/// and `cmd.exe` has to look a name up. The bin's own name could find
/// another file, in the working directory or earlier on `PATH`, so its
/// `.cmd` shim is copied to a random name and the directory goes last on
/// `search_path`, where it takes precedence over nothing.
pub fn spawn_shell_program(
    program: &str,
    rest: &str,
    search_path: &mut std::ffi::OsString,
) -> std::io::Result<tokio::process::Command> {
    let settings = script_settings();
    #[cfg(windows)]
    let word = if settings.script_shell.is_none() && program.contains('%') {
        use std::hash::{BuildHasher, Hasher};
        let dir = Path::new(program).parent().unwrap_or(Path::new(""));
        let random = std::hash::RandomState::new().build_hasher().finish();
        let name = format!("aube-{random:016x}");
        // The shim finds its target relative to its own directory.
        std::fs::copy(format!("{program}.cmd"), dir.join(format!("{name}.cmd")))?;
        let entries: Vec<_> = std::env::split_paths(&*search_path)
            .chain([dir.to_path_buf()])
            .collect();
        *search_path = std::env::join_paths(entries).map_err(std::io::Error::other)?;
        name
    } else {
        // A Windows path can't contain a double quote.
        format!("\"{program}\"")
    };
    #[cfg(unix)]
    let word = {
        let _ = search_path;
        shell_quote_arg(program)
    };
    Ok(spawn_shell_with_settings(
        &format!("{word}{rest}"),
        &settings,
    ))
}

/// Spawn a resolved program directly, skipping the shell.
///
/// The counterpart to [`spawn_shell`] for a script body that
/// [`direct::direct_argv`] found to be a single plain command. `program`
/// is the absolute path `direct_argv` resolved; `arg0` is the program as
/// written in the script body, passed through as `argv[0]` so the child
/// sees what a shell would have given it.
///
/// Env parity with the shell path is structural, not a parallel list:
/// this calls the same [`apply_script_settings_env`] and shares
/// `kill_on_drop`. Which now kills the tool itself rather than a shell
/// holding it as a child — strictly more direct, and the reason the
/// Windows Job Object story in [`spawn_shell`] does not apply here (the
/// fast path is Unix-only).
pub fn spawn_program<I, S>(program: &Path, arg0: &str, args: I) -> tokio::process::Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let settings = script_settings();
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().arg0(arg0);
    }
    #[cfg(not(unix))]
    let _ = arg0;
    cmd.args(args);
    apply_script_settings_env(&mut cmd, &settings);
    cmd.kill_on_drop(true);
    cmd
}

fn spawn_shell_with_settings(
    script_cmd: &str,
    settings: &ScriptSettings,
) -> tokio::process::Command {
    #[cfg(unix)]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new(
            settings
                .script_shell
                .as_deref()
                .unwrap_or_else(|| Path::new("sh")),
        );
        cmd.arg("-c").arg(script_cmd);
        cmd
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new(
            settings
                .script_shell
                .as_deref()
                .unwrap_or_else(|| Path::new("cmd.exe")),
        );
        if settings.script_shell.is_some() {
            cmd.arg("-c").arg(script_cmd);
        } else {
            // `/d` skips AutoRun, `/s` flips the quote-stripping rule
            // so only the *outer* `"..."` pair is removed, `/c` runs
            // the command and exits. Build the raw argv tail manually
            // so cmd.exe sees the original script bytes.
            cmd.raw_arg("/d /s /c \"").raw_arg(script_cmd).raw_arg("\"");
        }
        cmd
    };
    apply_script_settings_env(&mut cmd, settings);
    // Aborting the `JoinSet` that drives the parallel lifecycle pass
    // drops the spawned `Child`, which without `kill_on_drop` would
    // leave the shell running detached (Discussion #654). On Windows
    // that's only half the fix — `TerminateProcess` on `cmd.exe`
    // doesn't reach grandchildren like `node-gyp` → `MSBuild` → `node`;
    // [`run_command_killing_descendants`] also assigns the shell to a
    // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` job object to reap the
    // whole tree.
    cmd.kill_on_drop(true);
    cmd
}

#[cfg(target_os = "macos")]
fn sbpl_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn push_write_rule(rules: &mut Vec<String>, path: &Path) {
    let path = sbpl_escape(&path.to_string_lossy());
    let rule = format!("(allow file-write* (subpath \"{path}\"))");
    if !rules.iter().any(|existing| existing == &rule) {
        rules.push(rule);
    }
}

#[cfg(target_os = "macos")]
fn jail_profile(jail: &ScriptJail, home: &Path) -> String {
    let mut rules = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(allow network* (local unix))".to_string(),
        "(deny file-write*)".to_string(),
    ];
    if !jail.network {
        rules.insert(2, "(deny network*)".to_string());
    }

    for path in [
        Path::new("/tmp"),
        Path::new("/private/tmp"),
        Path::new("/dev"),
    ] {
        push_write_rule(&mut rules, path);
    }
    for path in [&jail.package_dir, home] {
        push_write_rule(&mut rules, path);
    }
    for path in &jail.write_paths {
        push_write_rule(&mut rules, path);
    }
    for path in [&jail.package_dir, home] {
        if let Ok(canonical) = path.canonicalize() {
            push_write_rule(&mut rules, &canonical);
        }
    }
    for path in &jail.write_paths {
        if let Ok(canonical) = path.canonicalize() {
            push_write_rule(&mut rules, &canonical);
        }
    }
    rules.join("\n")
}

#[cfg(target_os = "macos")]
fn spawn_jailed_shell(
    script_cmd: &str,
    settings: &ScriptSettings,
    jail: &ScriptJail,
    home: &Path,
) -> tokio::process::Command {
    let shell = settings
        .script_shell
        .as_deref()
        .unwrap_or_else(|| Path::new("sh"));
    let profile = jail_profile(jail, home);
    let mut cmd = tokio::process::Command::new("sandbox-exec");
    cmd.arg("-p")
        .arg(profile)
        .arg("--")
        .arg(shell)
        .arg("-c")
        .arg(script_cmd);
    apply_script_settings_env(&mut cmd, settings);
    // Matches the unjailed path — see `spawn_shell_with_settings`.
    cmd.kill_on_drop(true);
    cmd
}

#[cfg(target_os = "linux")]
fn spawn_jailed_shell(
    script_cmd: &str,
    settings: &ScriptSettings,
    jail: &ScriptJail,
    home: &Path,
) -> tokio::process::Command {
    let mut cmd = spawn_shell_with_settings(script_cmd, settings);
    let jail = jail.clone();
    let home = home.to_path_buf();
    unsafe {
        cmd.pre_exec(move || {
            linux_jail::apply_landlock(&jail, &home).map_err(std::io::Error::other)?;
            if !jail.network {
                linux_jail::apply_seccomp_net_filter().map_err(std::io::Error::other)?;
            }
            Ok(())
        });
    }
    cmd
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn spawn_jailed_shell(
    script_cmd: &str,
    settings: &ScriptSettings,
    _jail: &ScriptJail,
    _home: &Path,
) -> tokio::process::Command {
    spawn_shell_with_settings(script_cmd, settings)
}

/// Shell-quote one arg for safe splicing into a shell command line.
///
/// Used by `aube run <script> -- args`. Args get joined into the
/// script string, then sh -c or cmd /c reparses the whole thing. If
/// user arg contains $, backticks, ;, |, &, (, ), etc, the shell
/// interprets those as metacharacters. That is shell injection.
/// `aube run echo 'hello; rm -rf ~'` would run two commands. Same
/// issue npm had pre-2016. Quote each arg so shell treats it as one
/// literal token.
///
/// Unix: wrap in single quotes. sh treats interior of '...' as pure
/// literal with one exception, embedded single quote. Handle that
/// with the standard '\'' escape trick: close the single-quoted
/// string, emit an escaped quote, reopen. Works in every POSIX sh.
///
/// Windows cmd.exe: wrap in double quotes. cmd interprets many
/// metachars even inside double quotes, but CreateProcessW hands the
/// string to our spawn_shell that uses `/d /s /c "..."`, the outer
/// quotes get stripped per /s rule and the content runs. Escape
/// interior " and backslash per CommandLineToArgvW. Full cmd.exe
/// metachar caret-escaping is a rabbit hole, so this is best-effort,
/// works for the common cases, matches what node's shell-quote does.
pub fn shell_quote_arg(arg: &str) -> String {
    #[cfg(unix)]
    {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('\'');
        for ch in arg.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }
    #[cfg(windows)]
    {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        let mut backslashes: usize = 0;
        for ch in arg.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    for _ in 0..backslashes * 2 + 1 {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                }
                // cmd.exe expands %VAR% even inside double quotes.
                // Outer `/s /c "..."` only strips the outermost
                // quote pair, the shell still runs env expansion
                // on the body. Argument like `%COMSPEC%` would
                // otherwise get replaced with the shell path
                // before the child saw it. Double the percent so
                // cmd passes a literal `%` through. Full
                // caret-escaping of `^ & | < > ( )` is a deeper
                // rabbit hole, this handles the common injection
                // vector.
                '%' => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push_str("%%");
                }
                _ => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
        }
        for _ in 0..backslashes * 2 {
            out.push('\\');
        }
        out.push('"');
        out
    }
}

/// Translate child ExitStatus to a parent exit code.
///
/// On Unix a signal-killed child has None from .code(). Old code
/// collapsed that to 1. That loses signal identity: SIGKILL (OOM
/// killer, exit 137), SIGSEGV (139), Ctrl-C (130) all look like
/// plain exit 1. CI pipelines watching for 137 to detect OOM cannot
/// distinguish it from a normal script error anymore. Bash convention
/// is 128 + signum, match that.
///
/// Windows has no signal concept so .code() is always Some, the
/// fallback 1 is dead code there but keeps the function total.
pub fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// User agent string exported to lifecycle scripts as
/// `npm_config_user_agent`. Mirrors pnpm's format
/// (`<name>/<version> <os> <arch>`) so dep build scripts that sniff
/// the env var to detect the running PM (e.g. `husky`,
/// `unrs-resolver`) recognize aube without falling back to npm-mode.
/// OS/arch use Node's `process.platform` / `process.arch` vocabulary
/// (`darwin`/`linux`/`win32`, `x64`/`arm64`), not Rust's native
/// `std::env::consts::{OS,ARCH}` values, so tools that parse the full
/// UA string identify the platform the same way npm/yarn/pnpm do.
pub fn aube_user_agent() -> String {
    format!(
        "{} {} {}",
        aube_util::embedder().user_agent,
        node_platform(),
        node_arch(),
    )
}

fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn node_arch() -> &'static str {
    // Mappings from Rust's `std::env::consts::ARCH` to Node's
    // `process.arch`. Common arches first; the rare ones at the bottom
    // exist so the test below stays a real guarantee on every host
    // Rust ships, not just x64/arm64. Pass-through covers `arm`,
    // `mips`, `riscv64`, `s390x` — those tokens match between the two
    // vocabularies.
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "powerpc" => "ppc",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

/// Resolve `npm_execpath` from the three inputs that decide it: the
/// registered override ([`set_pm_execpath`]), whether a host embeds aube, and
/// this process's own executable.
///
/// A host's override always wins. Failing that, only a standalone aube can
/// name itself — embedded, the running executable answers to the host's CLI,
/// so there is nothing to name and the variable stays unset.
fn pm_execpath_for(
    registered: Option<PathBuf>,
    embedded: bool,
    aube_exe: Option<PathBuf>,
) -> Option<PathBuf> {
    registered.or_else(|| (!embedded).then_some(aube_exe).flatten())
}

fn apply_script_settings_env(cmd: &mut tokio::process::Command, settings: &ScriptSettings) {
    // Strip credentials that aube itself owns before we spawn any
    // lifecycle script. AUBE_AUTH_TOKEN is aube's own registry login
    // token. No transitive postinstall has any business reading it.
    // NPM_TOKEN and NODE_AUTH_TOKEN stay untouched because release
    // flows ("npm publish" in a postpublish script) genuinely need
    // them. Matches what pnpm does today.
    cmd.env_remove("AUBE_AUTH_TOKEN");
    // pnpm parity: every lifecycle script gets `npm_config_user_agent`
    // so dep postinstalls can detect the running PM. Set here (not at
    // spawn time) so it flows through both the jailed and the
    // non-jailed paths.
    cmd.env("npm_config_user_agent", aube_user_agent());
    // `npm_execpath`: the package-manager binary that drove the script.
    // Tools (and pnpm's own `$npm_execpath run …` postinstalls) read it
    // to re-invoke the *same* PM. Standalone, that is `current_exe()` —
    // the aube binary; ignore the rare resolution failure rather than
    // abort the script. Embedded, `current_exe()` is the *host* binary,
    // whose CLI is its own, so a `${npm_execpath} run …` would land in
    // the host's command surface: the caller supplies a shim that
    // re-enters aube instead, and `None` leaves the variable unset (no
    // reachable aube CLI) rather than naming a program that would
    // misparse the command. `current_exe()` is still resolved here for
    // `AUBE_CLI_EXE` / `AUBE_NODE_GYP_EXE`, so resolve it once.
    //
    // The removal is unconditional and comes first: a non-jailed spawn
    // inherits this process's environment, so an aube running inside
    // someone else's npm lifecycle would otherwise pass that outer
    // manager's `npm_execpath` straight through to its own scripts — a
    // stale path aube never chose, exactly where "unset" is the answer.
    let aube_exe = std::env::current_exe().ok();
    let pm_execpath = pm_execpath_for(
        script_settings_state().pm_execpath,
        aube_util::is_embedded(),
        aube_exe.clone(),
    );
    cmd.env_remove("npm_execpath");
    if let Some(execpath) = pm_execpath.as_deref() {
        cmd.env("npm_execpath", execpath);
    }
    // `AUBE_CLI_EXE`: the executable that dispatches aube's CLI behind the
    // private `__aube-cli` argv token — the running program, whether that
    // is aube itself or an embedding host. The `npm_execpath` shim above
    // reads it instead of baking a path into the cached file. Cleared
    // first for the same reason as `npm_execpath`: should `current_exe()`
    // fail, an inherited value would point the shim at whatever binary
    // ran somewhere further up, not at this process.
    cmd.env_remove(CLI_EXE_ENV);
    if let Some(exe) = aube_exe.as_deref() {
        cmd.env(CLI_EXE_ENV, exe);
    }
    // `npm_node_execpath` / `NODE`: the node binaries scripts should use
    // — the switched runtime's node, or the ambient `node` on PATH. `NODE`
    // is the program a script re-spawns (a wrapper's shim); the execpath
    // is the *real* binary node-gyp reads for Node's install prefix. They
    // coincide unless a wrapping embedder split them. Set here (not at
    // spawn) so they survive the jail's `env_clear`.
    let node_execpath = settings
        .node_execpath
        .as_deref()
        .or(settings.node_program.as_deref());
    if let Some(execpath) = node_execpath {
        cmd.env("npm_node_execpath", execpath);
    }
    if let Some(node) = settings.node_program.as_deref().or(node_execpath) {
        cmd.env("NODE", node);
    }
    // `npm_command`: the top-level PM command (run-script / install / …).
    if let Some(command) = settings.command.as_deref() {
        cmd.env("npm_command", command);
    }
    // `npm_config_node_gyp`: path to a runnable node-gyp. npm/pnpm bundle
    // node-gyp and point this at its `bin/node-gyp.js`; aube hands out a
    // lazy shim that resolves the bootstrapped node-gyp on first use. The
    // shim trampolines back into aube via `AUBE_NODE_GYP_EXE`, so always
    // stamp the running aube — it must be a real aube that implements
    // `__node-gyp-bootstrap`, never an inherited/user-set value (which
    // could be stale or wrong). `aube run` stamps the same value at its
    // own spawn site; keeping both unconditional holds the two paths in
    // lockstep. `AUBE_NODE_GYP_PROJECT_DIR` is optional — the shim falls
    // back to the script's cwd.
    if let Some(node_gyp_js) = settings.node_gyp_js.as_deref() {
        cmd.env("npm_config_node_gyp", node_gyp_js);
        if let Some(exe) = aube_exe.as_deref() {
            cmd.env("AUBE_NODE_GYP_EXE", exe);
        }
    }
    if let Some(node_options) = settings.node_options.as_deref() {
        cmd.env("NODE_OPTIONS", node_options);
    }
    if let Some(unsafe_perm) = settings.unsafe_perm {
        cmd.env(
            "npm_config_unsafe_perm",
            if unsafe_perm { "true" } else { "false" },
        );
    }
    if settings.shell_emulator {
        cmd.env("npm_config_shell_emulator", "true");
    }
    // Proxy passthrough. aube already resolved a proxy for its own
    // registry traffic and forwards it to scripts as `npm_config_proxy`,
    // but Node's built-in `fetch`/`http`/`https` only read the standard
    // `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` vars, and only when
    // `NODE_USE_ENV_PROXY=1` is set (Node 24+). Stamp all four so a
    // dependency's install script hits the same proxy aube does. A proxy
    // URL is not a secret, so this is safe to leak past the jail. Skip
    // the whole block when no proxy is configured — no reason to flip
    // Node's experimental env-proxy flag (which warns on Node 24) for a
    // direct connection. Use the plain env var, never
    // `NODE_OPTIONS=--use-env-proxy`: Node < 24 rejects that unknown
    // flag and refuses to start, breaking installs; the plain var is
    // silently ignored there instead. Set after `env_clear` (like `NODE`
    // above) so it survives the jail.
    if settings.http_proxy.is_some() || settings.https_proxy.is_some() {
        if let Some(https) = settings.https_proxy.as_deref() {
            cmd.env("HTTPS_PROXY", https);
        }
        if let Some(http) = settings.http_proxy.as_deref() {
            cmd.env("HTTP_PROXY", http);
        }
        if let Some(no_proxy) = settings.no_proxy.as_deref() {
            cmd.env("NO_PROXY", no_proxy);
        }
        cmd.env("NODE_USE_ENV_PROXY", "1");
    }
    // Embedder-contributed env, applied last (after `env_clear`, so it
    // survives the jail) and after every aube-set var, so a wrapping
    // host has the final say. `NODE_OPTIONS` is not among these — it is
    // folded into `settings.node_options` upstream to preserve the
    // user's value.
    for (key, value) in &settings.extra_env {
        cmd.env(key, value);
    }
}

/// Apply the manifest-derived `npm_package_*` env (name, version,
/// absolute `npm_package_json` path, and the deep-flattened
/// `engines`/`config`/`bin`) plus `npm_lifecycle_script` (the raw
/// script body) to a lifecycle or `aube run` command. Call last so the
/// values land *after* any jail `env_clear`. `script_dir` is the
/// directory the script runs in, whose `package.json` is the manifest
/// being executed; `lifecycle_script` is the raw script body exported
/// as `npm_lifecycle_script`.
///
/// pnpm rebuilds the `npm_package_*` namespace per package: it drops
/// every inherited `npm_package_*` key and stamps only the running
/// manifest's allowlist. We mirror that — scrub first, then re-stamp —
/// so a script never sees a parent/sibling package's fields (verified
/// against pnpm 11.5). Without the scrub, non-allowlisted inherited
/// keys (e.g. an outer `npm run`'s `npm_package_description`) would
/// leak through on the unjailed path and break allowlist parity. On
/// the jailed path the prior `env_clear` already dropped them, so the
/// scrub is a harmless no-op there.
pub fn apply_npm_manifest_env(
    cmd: &mut tokio::process::Command,
    manifest: &PackageJson,
    script_dir: &Path,
    lifecycle_script: &str,
) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("npm_package_")) {
            cmd.env_remove(&key);
        }
    }
    cmd.env("npm_lifecycle_script", lifecycle_script);
    cmd.env("npm_package_json", script_dir.join("package.json"));
    for (key, value) in manifest.npm_package_env() {
        cmd.env(key, value);
    }
}

fn safe_jail_env_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "TERM",
        "LANG",
        "LC_ALL",
        "INIT_CWD",
        "npm_lifecycle_event",
        "npm_package_name",
        "npm_package_version",
    ];
    if EXACT.contains(&key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    if lower.contains("token")
        || lower.contains("auth")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("secret")
    {
        return false;
    }
    key.starts_with("npm_config_")
}

fn inherit_jail_env_key(key: &str, extra_env: &[String]) -> bool {
    (safe_jail_env_key(key) || extra_env.iter().any(|env| env == key))
        && !matches!(
            key,
            "PATH" | "HOME" | "npm_lifecycle_event" | "npm_package_name" | "npm_package_version"
        )
}

fn jail_home(package_dir: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    package_dir.hash(&mut hasher);
    let hash = hasher.finish();
    let name = package_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("package")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    std::env::temp_dir()
        .join("aube-jail")
        .join(std::process::id().to_string())
        .join(format!("{name}-{hash:016x}"))
}

fn apply_jail_env(
    cmd: &mut tokio::process::Command,
    path_env: &std::ffi::OsStr,
    home: &Path,
    project_root: &Path,
    manifest: &PackageJson,
    script_name: &str,
    extra_env: &[String],
) {
    cmd.env_clear();
    cmd.env("PATH", path_env)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("TMP", home)
        .env("TEMP", home)
        // `run_script` stamps this before entering the jail, but `env_clear`
        // removes it. Restore the outer project so the lazy node-gyp shim
        // inherits the right registry/auth and bootstrap-lock context.
        // `apply_script_settings_env` runs after this and intentionally lets
        // an embedder's `extra_env` override the default.
        .env("AUBE_NODE_GYP_PROJECT_DIR", project_root)
        .env("npm_lifecycle_event", script_name);
    if std::env::var_os("INIT_CWD").is_none() {
        cmd.env("INIT_CWD", project_root);
    }
    if let Some(ref name) = manifest.name {
        cmd.env("npm_package_name", name);
    }
    if let Some(ref version) = manifest.version {
        cmd.env("npm_package_version", version);
    }
    for (key, val) in std::env::vars_os() {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        if inherit_jail_env_key(key_str, extra_env) {
            cmd.env(key, val);
        }
    }
}

/// Lifecycle hooks that `aube install` runs against the root package's
/// `scripts` field, in this order: `preinstall` → (dependencies link) →
/// `install` → `postinstall` → `prepare`. Matches pnpm / npm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleHook {
    PreInstall,
    Install,
    PostInstall,
    Prepare,
}

impl LifecycleHook {
    pub fn script_name(self) -> &'static str {
        match self {
            Self::PreInstall => "preinstall",
            Self::Install => "install",
            Self::PostInstall => "postinstall",
            Self::Prepare => "prepare",
        }
    }
}

/// Dependency lifecycle hooks, in the order aube runs them for each
/// allowlisted package. `prepare` is intentionally omitted — it's meant
/// for the root package and git-dep preparation, not installed tarballs.
pub const DEP_LIFECYCLE_HOOKS: [LifecycleHook; 3] = [
    LifecycleHook::PreInstall,
    LifecycleHook::Install,
    LifecycleHook::PostInstall,
];

/// Holds the real stderr fd saved before `aube` redirects fd 2 to
/// `/dev/null` under `--silent`. Child processes spawned through
/// `child_stderr()` get a fresh dup of this fd so their stderr still
/// reaches the user's terminal — `--silent` only silences aube's own
/// output, not the scripts / binaries it invokes (matches `pnpm
/// --loglevel silent`). A value of `-1` means silent mode is off and
/// children should inherit stderr normally.
#[cfg(unix)]
static SAVED_STDERR_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Called once by `aube` after it saves + redirects fd 2. Passing
/// the caller-owned saved fd here means child processes spawned via
/// `child_stderr()` will write to the real terminal stderr instead of
/// `/dev/null`.
#[cfg(unix)]
pub fn set_saved_stderr_fd(fd: std::os::fd::RawFd) {
    SAVED_STDERR_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
}

/// Windows has no equivalent fd-based silencing plumbing: aube's
/// `SilentStderrGuard` is `libc::dup`/`libc::dup2` on fd 2, and those
/// calls are gated to unix in `aube`. The stub keeps the public
/// API shape identical so call sites compile unchanged.
#[cfg(not(unix))]
pub fn set_saved_stderr_fd(_fd: i32) {}

/// Returns a `Stdio` suitable for a child process's stderr. When silent
/// mode is active, this dups the saved real-stderr fd so the child
/// bypasses the `/dev/null` redirect on fd 2. Otherwise returns
/// `Stdio::inherit()`.
#[cfg(unix)]
pub fn child_stderr() -> std::process::Stdio {
    let fd = SAVED_STDERR_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd < 0 {
        return std::process::Stdio::inherit();
    }
    // SAFETY: `fd` was registered by `set_saved_stderr_fd` from a live
    // `dup` that `aube`'s `SilentStderrGuard` keeps open for the
    // duration of main. `BorrowedFd` only borrows, so this does not
    // transfer ownership.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    match borrowed.try_clone_to_owned() {
        Ok(owned) => std::process::Stdio::from(owned),
        Err(_) => std::process::Stdio::inherit(),
    }
}

#[cfg(not(unix))]
pub fn child_stderr() -> std::process::Stdio {
    std::process::Stdio::inherit()
}

/// Write `line` plus a newline to the parent's real stderr. Used by
/// the recursive-run output multiplexer, which pipes child stderr
/// through aube and re-emits each line with a `<package>: ` prefix —
/// `eprintln!` writes to fd 2, which `SilentStderrGuard` has redirected
/// to `/dev/null` under `--silent`, so child stderr would otherwise be
/// silently swallowed in `--silent --parallel` mode. Routes through the
/// saved real-stderr fd when silent mode is active, fd 2 otherwise.
///
/// `write_all` of a pre-built `<line>\n` buffer issues a single short
/// write to the kernel; on TTYs and pipes the kernel's `PIPE_BUF`
/// (= 4096+ on every supported unix) atomicity keeps lines from
/// concurrent pump tasks intact without explicit locking. The dup
/// happens per line so we don't share a long-lived `File` handle that
/// would need its own lock — a duplicate `write` syscall pair is
/// cheaper than an `Arc<Mutex<File>>` and correct under concurrency.
#[cfg(unix)]
pub fn write_line_to_real_stderr(line: &str) {
    use std::io::Write;
    let saved = SAVED_STDERR_FD.load(std::sync::atomic::Ordering::SeqCst);
    let fd = if saved >= 0 { saved } else { 2 };
    // SAFETY: `fd` is either the saved real-stderr fd (kept live by
    // `SilentStderrGuard` for the duration of main) or fd 2 (always
    // open). `BorrowedFd` only borrows; ownership stays with the
    // saved-fd / std-stream side and `try_clone_to_owned` issues a
    // `dup` so dropping the resulting `File` does not close fd 2 or
    // the saved fd.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    let Ok(owned) = borrowed.try_clone_to_owned() else {
        return;
    };
    let mut file = std::fs::File::from(owned);
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    let _ = file.write_all(buf.as_bytes());
}

#[cfg(not(unix))]
pub fn write_line_to_real_stderr(line: &str) {
    eprintln!("{line}");
}

/// Spawn `cmd`, wait for it, and on Windows attach the shell to a
/// kill-on-job-close job object so an aborted lifecycle script reaps
/// its full descendant tree instead of leaving orphans behind.
///
/// `kill_on_drop(true)` on the parent `Command` (set by
/// [`spawn_shell_with_settings`]) covers `TerminateProcess` /
/// `SIGKILL` on the direct shell. That alone is enough on Unix
/// because most build tooling handles the parent dying — and the
/// shell itself is the foreground process for the subscript pipeline.
/// On Windows the shell's grandchildren (`node-gyp` → `MSBuild` →
/// `node`) are *not* part of the shell's job by default, so killing
/// the shell leaves them running detached. Discussion #654 is the
/// in-the-wild bug: `aube add --global` failed, aube exited, and
/// node/MSBuild kept writing to the console.
///
/// We mitigate by spawning, then assigning the child process handle
/// to a job created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The
/// `_job` binding's `Drop` (called when this future returns, panics,
/// or is aborted) closes the last job handle, and the kernel kills
/// every assigned process — including everything the shell has
/// spawned by that point. There is a microscopic race between spawn
/// and `AssignProcessToJobObject`, but the shell does not have time
/// to spawn anything in that window; the `tokio::process::Child`
/// returns control to us synchronously after `CreateProcessW`
/// returns.
///
/// Job-object failures are fail-open: restricted Windows environments
/// (nested-job parents, container policy, handle quota) can refuse
/// either `CreateJobObjectW` or `AssignProcessToJobObject`. In those
/// cases we surface a `WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE`
/// warning and run the script anyway — degrading to the
/// `kill_on_drop`-only path that aube used before this fix. Failing
/// closed would block lifecycle scripts entirely on those hosts,
/// which is a worse regression than the orphaning we're trying to
/// avoid.
async fn run_command_killing_descendants(
    mut cmd: tokio::process::Command,
    script_name: &str,
) -> Result<std::process::ExitStatus, Error> {
    let output_reporter = script_settings_state().output_reporter;
    if output_reporter.is_some() {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    #[cfg(windows)]
    let _job = match windows_job::JobObject::new() {
        Ok(job) => {
            // raw_handle() returns None only if the child has already
            // been reaped, which can't happen between spawn() and the
            // very next line.
            if let Some(handle) = child.raw_handle()
                && let Err(err) = job.assign(handle)
            {
                // Realistic causes: parent job created without
                // JOB_OBJECT_LIMIT_BREAKAWAY_OK (pre-Win8 nested-job
                // restrictions, enterprise policy), or the shell
                // already exited. In either case the kill-tree
                // guarantee is gone — log loud enough that CI logs
                // pick it up.
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE,
                    "windows: AssignProcessToJobObject failed for `{script_name}` shell ({err}); \
                     grandchildren may be orphaned if the script is aborted"
                );
            }
            Some(job)
        }
        Err(err) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_WINDOWS_JOB_OBJECT_UNAVAILABLE,
                "windows: CreateJobObjectW failed for `{script_name}` shell ({err}); \
                 running without orphan-reaping — grandchildren may leak if aborted"
            );
            None
        }
    };
    let Some(reporter) = output_reporter else {
        return child
            .wait()
            .await
            .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()));
    };
    let stdout = child.stdout.take().ok_or_else(|| {
        Error::Spawn(
            script_name.to_string(),
            "failed to capture lifecycle stdout".to_string(),
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        Error::Spawn(
            script_name.to_string(),
            "failed to capture lifecycle stderr".to_string(),
        )
    })?;
    let (status, stdout_result, stderr_result) = tokio::join!(
        child.wait(),
        report_script_output(stdout, ScriptOutputStream::Stdout, reporter.clone()),
        report_script_output(stderr, ScriptOutputStream::Stderr, reporter),
    );
    stdout_result.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    stderr_result.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    status.map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))
}

async fn report_script_output<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    stream: ScriptOutputStream,
    reporter: std::sync::Arc<dyn ScriptOutputReporter>,
) -> std::io::Result<()> {
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buffer = Vec::new();
    let mut continued_record = false;
    loop {
        buffer.clear();
        let mut limited = (&mut reader).take(MAX_SCRIPT_OUTPUT_RECORD_BYTES as u64);
        if limited.read_until(b'\n', &mut buffer).await? == 0 {
            return Ok(());
        }
        let record_terminated = buffer.last() == Some(&b'\n');
        if record_terminated {
            buffer.pop();
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
        }
        if !(continued_record && record_terminated && buffer.is_empty()) {
            reporter.report(stream, String::from_utf8_lossy(&buffer).into_owned());
        }
        continued_record = !record_terminated;
    }
}

#[cfg(test)]
mod script_output_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[derive(Default)]
    struct RecordingReporter(std::sync::Mutex<Vec<String>>);

    impl ScriptOutputReporter for RecordingReporter {
        fn report(&self, _stream: ScriptOutputStream, line: String) {
            self.0.lock().unwrap().push(line);
        }
    }

    #[tokio::test]
    async fn unterminated_output_is_reported_in_bounded_chunks() {
        let reporter = std::sync::Arc::new(RecordingReporter::default());
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut output = vec![b'x'; MAX_SCRIPT_OUTPUT_RECORD_BYTES * 2 + 17];
        output.extend_from_slice(b"\nnext\n");
        let write = tokio::spawn(async move {
            writer.write_all(&output).await.unwrap();
        });

        report_script_output(reader, ScriptOutputStream::Stdout, reporter.clone())
            .await
            .unwrap();
        write.await.unwrap();

        let messages = reporter.0.lock().unwrap();
        assert_eq!(
            messages.iter().map(String::len).collect::<Vec<_>>(),
            [
                MAX_SCRIPT_OUTPUT_RECORD_BYTES,
                MAX_SCRIPT_OUTPUT_RECORD_BYTES,
                17,
                4,
            ]
        );
        assert_eq!(messages.last().map(String::as_str), Some("next"));
    }
}

/// Run a single npm-style script line through `sh -c` with the usual
/// environment (`$PATH` extended with `node_modules/.bin`, `INIT_CWD`,
/// `npm_lifecycle_event`, `npm_package_name`, `npm_package_version`).
///
/// `extra_bin_dirs` are prepended to `PATH` in order, *before* the
/// project-level `.bin`. Dep lifecycle scripts pass the dep's own
/// sibling `node_modules/.bin/` so transitive binaries (e.g.
/// `prebuild-install`, `node-gyp`) declared in the dep's
/// `dependencies` are reachable, optionally followed by aube-owned
/// tool dirs (e.g. the bootstrapped node-gyp). Root scripts pass
/// `&[]` — their transitive bins are already hoisted into the
/// project-level `.bin`.
///
/// Inherits stdio from the parent so the user sees script output live, unless
/// an embedding host installed a [`ScriptOutputReporter`].
/// Returns Err on non-zero exit so install fails fast if a lifecycle
/// script breaks, matching pnpm.
#[allow(clippy::too_many_arguments)]
pub async fn run_script(
    script_dir: &Path,
    project_root: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    script_name: &str,
    script_cmd: &str,
    extra_bin_dirs: &[&Path],
    jail: Option<&ScriptJail>,
) -> Result<(), Error> {
    // Per-script diag span. Tags the package name (when present) and the
    // script name so the analyzer can attribute postinstall / preinstall /
    // build cost to the exact lifecycle entry rather than the aggregate
    // `dep_lifecycle` phase total.
    let _diag = aube_util::diag::Span::new(aube_util::diag::Category::Script, "run_script")
        .with_meta_fn(|| {
            let pkg = manifest.name.as_deref().unwrap_or("(root)");
            format!(
                r#"{{"pkg":{},"script":{}}}"#,
                aube_util::diag::jstr(pkg),
                aube_util::diag::jstr(script_name)
            )
        });
    // PATH prepends (most-local-first): `extra_bin_dirs` in caller
    // order, then the project root's `<modules_dir>/.bin`. For root
    // scripts `script_dir == project_root` and `extra_bin_dirs` is
    // empty, which matches the old behavior. `modules_dir_name`
    // honors pnpm's `modulesDir` setting — defaults to
    // `"node_modules"` at the call site, but a workspace may have
    // configured something else.
    let project_bin = project_root.join(modules_dir_name).join(".bin");
    let state = script_settings_state();
    let settings = &state.settings;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut project_bins: Vec<PathBuf> = Vec::with_capacity(extra_bin_dirs.len() + 1);
    for dir in extra_bin_dirs {
        project_bins.push(dir.to_path_buf());
    }
    project_bins.push(project_bin);
    let mut entries = order_path_entries(
        project_bins,
        settings.node_bin_dir.as_deref(),
        state.node_bin_dir_precedes_project_bins,
    );
    entries.extend(std::env::split_paths(&path));
    let new_path = std::env::join_paths(entries).unwrap_or(path);
    let jail_home = jail.map(|j| jail_home(&j.package_dir));
    if let Some(home) = &jail_home {
        std::fs::create_dir_all(home)
            .map_err(|e| Error::Spawn(script_name.to_string(), e.to_string()))?;
    }
    let mut cmd = match (jail, jail_home.as_deref()) {
        (Some(jail), Some(home)) => spawn_jailed_shell(script_cmd, settings, jail, home),
        _ => spawn_shell_with_settings(script_cmd, settings),
    };
    cmd.current_dir(script_dir)
        .stderr(child_stderr())
        .env("PATH", &new_path)
        .env("npm_lifecycle_event", script_name);

    // Pass INIT_CWD the way npm/pnpm do — the directory the user
    // invoked the package manager from, *not* the script's own cwd.
    // Native-module build tooling (node-gyp, prebuild-install, etc.)
    // reads INIT_CWD to locate the project root when caching binaries.
    // Preserve if already set by a parent aube invocation so nested
    // scripts see the outermost cwd.
    if std::env::var_os("INIT_CWD").is_none() {
        cmd.env("INIT_CWD", project_root);
    }

    if let (Some(jail), Some(home)) = (jail, jail_home.as_deref()) {
        apply_jail_env(
            &mut cmd,
            &new_path,
            home,
            project_root,
            manifest,
            script_name,
            &jail.env,
        );
        apply_script_settings_env(&mut cmd, settings);
    } else {
        // The lazy node-gyp shim needs the outer project for registry/auth
        // settings and bootstrap locking. The jailed branch restores this in
        // `apply_jail_env` after clearing the environment.
        cmd.env("AUBE_NODE_GYP_PROJECT_DIR", project_root);
    }

    // npm-compat manifest env, applied last so it survives the jail's
    // `env_clear`: name/version/json plus the deep-flattened
    // engines/config/bin, and the raw script body (`npm_lifecycle_script`).
    apply_npm_manifest_env(&mut cmd, manifest, script_dir, script_cmd);

    tracing::debug!("lifecycle: {script_name} → {script_cmd}");
    let status = run_command_killing_descendants(cmd, script_name).await?;

    if !status.success() {
        return Err(Error::NonZeroExit {
            script: script_name.to_string(),
            code: status.code(),
        });
    }

    Ok(())
}

/// Run a lifecycle hook against the root package, if a script for it is
/// defined. Returns `Ok(false)` if the hook wasn't defined (no-op),
/// `Ok(true)` if it ran successfully.
///
/// The caller is responsible for gating on `--ignore-scripts`.
pub async fn run_root_hook(
    project_dir: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    hook: LifecycleHook,
) -> Result<bool, Error> {
    run_root_script_by_name(project_dir, modules_dir_name, manifest, hook.script_name()).await
}

/// Run a named root-package script if it's defined. Used by commands
/// (pack, publish, version) that need to run lifecycle hooks outside
/// the install-focused [`LifecycleHook`] enum. Returns `Ok(false)` if
/// the script isn't defined.
///
/// The caller is responsible for gating on `--ignore-scripts`.
pub async fn run_root_script_by_name(
    project_dir: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    name: &str,
) -> Result<bool, Error> {
    let Some(script_cmd) = manifest.scripts.get(name) else {
        return Ok(false);
    };
    run_script(
        project_dir,
        project_dir,
        modules_dir_name,
        manifest,
        name,
        script_cmd,
        &[],
        None,
    )
    .await?;
    Ok(true)
}

/// Single source of truth for the implicit `node-gyp rebuild`
/// fallback: returns `Some("node-gyp rebuild")` when the package ships
/// a `binding.gyp` at its root AND the manifest leaves both `install`
/// and `preinstall` empty (either one is the author's explicit
/// opt-out from the default).
///
/// `has_binding_gyp` is passed by the caller so this helper is
/// agnostic to *how* presence was detected — the install pipeline
/// stats the materialized package dir, while `aube ignored-builds`
/// reads the store `PackageIndex` since the package may not be
/// linked into `node_modules` yet. Both paths must agree on the gate
/// condition, so they both go through this.
pub fn implicit_install_script(
    manifest: &PackageJson,
    has_binding_gyp: bool,
) -> Option<&'static str> {
    if !has_binding_gyp {
        return None;
    }
    if manifest
        .scripts
        .contains_key(LifecycleHook::Install.script_name())
        || manifest
            .scripts
            .contains_key(LifecycleHook::PreInstall.script_name())
    {
        return None;
    }
    Some("node-gyp rebuild")
}

/// Default `install` command for a materialized dependency directory.
/// Thin wrapper around [`implicit_install_script`] that supplies
/// `has_binding_gyp` by stat'ing `<package_dir>/binding.gyp`.
pub fn default_install_script(package_dir: &Path, manifest: &PackageJson) -> Option<&'static str> {
    implicit_install_script(manifest, package_dir.join("binding.gyp").is_file())
}

/// True if [`run_dep_hook`] would actually execute something for this
/// package across any of the dependency lifecycle hooks. Callers use
/// this to skip fan-out work for packages that have nothing to run —
/// including the implicit `node-gyp rebuild` default.
pub fn has_dep_lifecycle_work(package_dir: &Path, manifest: &PackageJson) -> bool {
    if DEP_LIFECYCLE_HOOKS
        .iter()
        .any(|h| manifest.scripts.contains_key(h.script_name()))
    {
        return true;
    }
    default_install_script(package_dir, manifest).is_some()
}

/// Run a lifecycle hook against an installed dependency's package
/// directory. Mirrors [`run_root_hook`] but spawns inside `package_dir`
/// (the actual linked package directory, e.g.
/// `node_modules/.aube/<dep_path>/node_modules/<name>`). The manifest
/// is the dependency's own `package.json`, *not* the project root's.
///
/// `dep_modules_dir` is the dep's sibling `node_modules/` — i.e.
/// `package_dir`'s parent for unscoped packages, or `package_dir`'s
/// grandparent for scoped (`@scope/name`). `<dep_modules_dir>/.bin`
/// is prepended to `PATH` so the dep's postinstall can spawn tools
/// declared in its own `dependencies` (the transitive-bin case —
/// `prebuild-install`, `node-gyp`, `napi-postinstall`). The install
/// driver writes shims there via `link_dep_bins`; `rebuild` mirrors
/// the same pass.
///
/// `<package_dir>/node_modules/.bin` is prepended ahead of it, for the
/// dependencies that live inside the package itself: bundled deps, and
/// under `nodeLinker=hoisted` any dep a version conflict nested there.
///
/// For the `install` hook specifically, if the manifest leaves both
/// `install` and `preinstall` empty but the package has a top-level
/// `binding.gyp`, this falls back to running `node-gyp rebuild` — the
/// node-gyp default that npm and pnpm both honor so native modules
/// without a prebuilt binary still compile on install.
///
/// `tool_bin_dirs` are prepended to `PATH` *after* the dep's own
/// `.bin` so that aube-bootstrapped tools (e.g. node-gyp) fill the
/// gap for deps that shell out to them without declaring them as
/// their own `dependencies`. The dep's local bin still wins if it
/// shipped its own copy.
///
/// The caller is responsible for gating on `BuildPolicy` and
/// `--ignore-scripts`. Returns `Ok(false)` if the hook wasn't defined.
#[allow(clippy::too_many_arguments)]
pub async fn run_dep_hook(
    package_dir: &Path,
    dep_modules_dir: &Path,
    project_root: &Path,
    modules_dir_name: &str,
    manifest: &PackageJson,
    hook: LifecycleHook,
    tool_bin_dirs: &[&Path],
    jail: Option<&ScriptJail>,
) -> Result<bool, Error> {
    let name = hook.script_name();
    let script_cmd: &str = match manifest.scripts.get(name) {
        Some(s) => s.as_str(),
        None => match hook {
            LifecycleHook::Install => match default_install_script(package_dir, manifest) {
                Some(s) => s,
                None => return Ok(false),
            },
            _ => return Ok(false),
        },
    };
    // Most-local-first, the way Node resolves and `@npmcli/run-script`
    // builds `PATH`: the package's *own* nested `node_modules/.bin`,
    // then the `.bin` of the directory the package sits in.
    //
    // The nested one matters under `nodeLinker=hoisted`. A version
    // conflict places the losing copy at
    // `<requester>/node_modules/<dep>`, so its bin is written to
    // `<requester>/node_modules/.bin` — one level *below* the `.bin`
    // that holds the requester's siblings. Without this entry the
    // requester's own install script couldn't see the dependency it
    // forced to nest. Nested `node_modules` is always literally
    // `node_modules` (Node looks for nothing else), so `modules_dir`
    // doesn't apply here.
    let nested_bin_dir = package_dir.join("node_modules").join(".bin");
    let dep_bin_dir = dep_modules_dir.join(".bin");
    let mut bin_dirs: Vec<&Path> = Vec::with_capacity(tool_bin_dirs.len() + 2);
    if nested_bin_dir != dep_bin_dir {
        bin_dirs.push(&nested_bin_dir);
    }
    bin_dirs.push(&dep_bin_dir);
    bin_dirs.extend(tool_bin_dirs.iter().copied());
    run_script(
        package_dir,
        project_root,
        modules_dir_name,
        manifest,
        name,
        script_cmd,
        &bin_dirs,
        jail,
    )
    .await?;
    Ok(true)
}

#[derive(Debug, thiserror::Error, jdx_err::Diagnostic)]
pub enum Error {
    #[error("failed to spawn script {0}: {1}")]
    #[diagnostic(code(ERR_AUBE_SCRIPT_SPAWN))]
    Spawn(String, String),
    #[error("script `{script}` exited with code {code:?}")]
    #[diagnostic(code(ERR_AUBE_SCRIPT_NON_ZERO_EXIT))]
    NonZeroExit { script: String, code: Option<i32> },
}

#[cfg(test)]
mod user_agent_tests {
    use super::*;

    #[test]
    fn user_agent_uses_node_style_platform_and_arch() {
        let ua = aube_user_agent();
        // Format: "aube/<version> <platform> <arch>"
        assert!(ua.starts_with("aube/"), "unexpected prefix: {ua}");
        let parts: Vec<&str> = ua.split(' ').collect();
        assert_eq!(parts.len(), 3, "expected 3 space-separated fields: {ua}");
        // Platform must be a Node-style token, not Rust's `macos`/`windows`.
        let platform = parts[1];
        assert!(
            matches!(
                platform,
                "darwin" | "linux" | "win32" | "freebsd" | "openbsd" | "netbsd" | "dragonfly"
            ),
            "platform `{platform}` should follow Node's `process.platform` vocabulary"
        );
        // Arch must be a Node-style token, not Rust's `x86_64`/`aarch64`.
        // Allowlist is the union of mapped outputs (`node_arch`) and the
        // pass-through tokens that already match Node's vocabulary.
        let arch = parts[2];
        assert!(
            matches!(
                arch,
                "x64"
                    | "arm64"
                    | "ia32"
                    | "arm"
                    | "ppc"
                    | "ppc64"
                    | "loong64"
                    | "mips"
                    | "riscv64"
                    | "s390x"
            ),
            "arch `{arch}` should follow Node's `process.arch` vocabulary"
        );
    }
}

#[cfg(test)]
mod spawn_program_tests {
    use super::*;

    fn env_keys(cmd: &tokio::process::Command) -> Vec<String> {
        let mut keys: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        keys.sort();
        keys
    }

    /// The direct path must be indistinguishable from the shell path as
    /// far as the child's environment goes. Diffing the two commands
    /// pins that mechanically, rather than trusting that two call sites
    /// stamp the same list — `aube run` exports a documented `npm_*`
    /// surface that build tooling reads.
    #[tokio::test]
    async fn spawn_program_stamps_the_same_env_as_spawn_shell() {
        let settings = ScriptSettings {
            node_options: Some("--max-old-space-size=100".to_string()),
            node_program: Some(PathBuf::from("/usr/bin/node")),
            node_execpath: Some(PathBuf::from("/usr/bin/node")),
            command: Some("run-script".to_string()),
            http_proxy: Some("http://proxy.invalid".to_string()),
            https_proxy: Some("http://proxy.invalid".to_string()),
            ..ScriptSettings::default()
        };
        scope(async move {
            set_script_settings(settings);
            let shell = spawn_shell("tool --flag");
            let direct = spawn_program(Path::new("/usr/bin/tool"), "tool", ["--flag"]);
            assert_eq!(
                env_keys(&shell),
                env_keys(&direct),
                "direct exec must export the same env keys as `sh -c`"
            );
        })
        .await;
    }

    /// A dep's own nested `node_modules/.bin` must beat the `.bin` of the
    /// directory the dep sits in. Under `nodeLinker=hoisted` a version
    /// conflict places the losing copy at `<requester>/node_modules/<dep>`,
    /// so the requester's install script has to look inside itself first
    /// — otherwise it silently runs whichever version won the hoist.
    /// Reproduced with `bcrypt`, whose `install` picked up
    /// `node-pre-gyp@2` from the root instead of its own `^1.0.5`.
    #[cfg(unix)]
    #[tokio::test]
    async fn dep_hook_prefers_the_packages_own_nested_bin() {
        // `tempfile` is not a dep of this crate; std::env::temp_dir plus
        // nanos is enough, matching `aborting_script_kills_grandchildren`.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aube-test-nested-bin-{nanos}"));
        let root = root.as_path();
        let package_dir = root.join("node_modules/requester");
        let marker = root.join("which-ran.txt");

        // Sibling `.bin` (the hoist winner) and the requester's own nested
        // `.bin` (the copy it actually declares) both offer `tool`.
        for (bin_dir, tag) in [
            (root.join("node_modules/.bin"), "sibling"),
            (package_dir.join("node_modules/.bin"), "nested"),
        ] {
            std::fs::create_dir_all(&bin_dir).unwrap();
            let tool = bin_dir.join("tool");
            std::fs::write(
                &tool,
                format!("#!/bin/sh\nprintf {tag} > \"{}\"\n", marker.display()),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&tool).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&tool, perms).unwrap();
        }

        let mut scripts = std::collections::BTreeMap::new();
        scripts.insert("postinstall".to_string(), "tool".to_string());
        let manifest = PackageJson {
            name: Some("requester".to_string()),
            version: Some("1.0.0".to_string()),
            scripts,
            ..PackageJson::default()
        };

        let ran = run_dep_hook(
            &package_dir,
            // What `dep_modules_dir_for` yields for this package: the
            // `node_modules/` the package itself sits in.
            &root.join("node_modules"),
            root,
            "node_modules",
            &manifest,
            LifecycleHook::PostInstall,
            &[],
            None,
        )
        .await
        .unwrap();

        let which_ran = std::fs::read_to_string(&marker);
        let _ = std::fs::remove_dir_all(root);
        assert!(ran, "postinstall is defined, so it should have run");
        assert_eq!(
            which_ran.unwrap(),
            "nested",
            "the package's own nested `.bin` must win over its siblings'"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_program_runs_the_program_with_its_args() {
        let mut cmd = spawn_program(Path::new("/bin/echo"), "echo", ["a b", "$HOME"]);
        let out = cmd.output().await.unwrap();
        assert!(out.status.success());
        // `$HOME` arrives literally: there is no shell to expand it.
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a b $HOME\n");
    }
}

#[cfg(test)]
mod jail_tests {
    use super::*;

    #[test]
    fn jail_home_uses_full_package_path() {
        let a = jail_home(Path::new("/tmp/project/node_modules/@scope-a/native"));
        let b = jail_home(Path::new("/tmp/project/node_modules/@scope-b/native"));

        assert_ne!(a, b);
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("native-")
        );
        assert!(
            b.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("native-")
        );
    }

    #[test]
    fn jail_home_cleanup_removes_temp_home() {
        let package_dir = std::env::temp_dir()
            .join("aube-jail-cleanup-test")
            .join(std::process::id().to_string())
            .join("node_modules")
            .join("native");
        let jail = ScriptJail::new(&package_dir);
        let home = jail_home(&package_dir);
        std::fs::create_dir_all(home.join(".cache")).unwrap();
        std::fs::write(home.join(".cache").join("marker"), "x").unwrap();

        {
            let _cleanup = ScriptJailHomeCleanup::new(&jail);
        }

        assert!(!home.exists());
    }

    #[test]
    fn parent_env_cannot_override_explicit_jail_metadata() {
        for key in [
            "PATH",
            "HOME",
            "npm_lifecycle_event",
            "npm_package_name",
            "npm_package_version",
        ] {
            assert!(!inherit_jail_env_key(key, &[]));
        }
        assert!(inherit_jail_env_key("INIT_CWD", &[]));
        assert!(inherit_jail_env_key("npm_config_arch", &[]));
        assert!(!inherit_jail_env_key("npm_config__authToken", &[]));
        assert!(inherit_jail_env_key(
            "SHARP_DIST_BASE_URL",
            &["SHARP_DIST_BASE_URL".to_string()]
        ));
    }

    #[test]
    fn jail_env_preserves_script_settings_after_clear() {
        let mut cmd = tokio::process::Command::new("node");
        let manifest = PackageJson {
            name: Some("pkg".to_string()),
            version: Some("1.2.3".to_string()),
            ..Default::default()
        };
        let settings = ScriptSettings {
            node_options: Some("--conditions=aube".to_string()),
            unsafe_perm: Some(false),
            shell_emulator: true,
            ..Default::default()
        };

        apply_jail_env(
            &mut cmd,
            std::ffi::OsStr::new("/bin"),
            Path::new("/tmp/aube-jail/home"),
            Path::new("/tmp/project"),
            &manifest,
            "postinstall",
            &[],
        );
        apply_script_settings_env(&mut cmd, &settings);

        let envs = cmd.as_std().get_envs().collect::<Vec<_>>();
        let env = |name: &str| {
            envs.iter()
                .find(|(key, _)| *key == std::ffi::OsStr::new(name))
                .and_then(|(_, val)| *val)
                .and_then(|val| val.to_str())
        };

        assert_eq!(env("NODE_OPTIONS"), Some("--conditions=aube"));
        assert_eq!(env("npm_config_unsafe_perm"), Some("false"));
        assert_eq!(env("npm_config_shell_emulator"), Some("true"));
        assert_eq!(env("AUBE_NODE_GYP_PROJECT_DIR"), Some("/tmp/project"));
        assert_eq!(env("npm_lifecycle_event"), Some("postinstall"));
        assert_eq!(env("npm_package_name"), Some("pkg"));
        assert_eq!(env("npm_package_version"), Some("1.2.3"));
    }

    #[test]
    fn embedder_env_overrides_jailed_node_gyp_project_default() {
        let mut cmd = tokio::process::Command::new("node");
        let settings = ScriptSettings {
            extra_env: vec![(
                "AUBE_NODE_GYP_PROJECT_DIR".into(),
                "/tmp/embedder-project".into(),
            )],
            ..Default::default()
        };

        apply_jail_env(
            &mut cmd,
            std::ffi::OsStr::new("/bin"),
            Path::new("/tmp/aube-jail/home"),
            Path::new("/tmp/project"),
            &PackageJson::default(),
            "postinstall",
            &[],
        );
        apply_script_settings_env(&mut cmd, &settings);

        let project_dir = cmd
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("AUBE_NODE_GYP_PROJECT_DIR"))
            .and_then(|(_, value)| value)
            .and_then(|value| value.to_str());
        assert_eq!(project_dir, Some("/tmp/embedder-project"));
    }

    fn proxy_env(settings: ScriptSettings) -> impl Fn(&str) -> Option<String> {
        let mut cmd = tokio::process::Command::new("node");
        apply_script_settings_env(&mut cmd, &settings);
        let envs: Vec<_> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        move |name: &str| {
            envs.iter()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.clone())
        }
    }

    #[test]
    fn proxy_vars_stamped_when_proxy_configured() {
        let env = proxy_env(ScriptSettings {
            https_proxy: Some("http://proxy.example:8080".to_string()),
            http_proxy: Some("http://proxy.example:8080".to_string()),
            no_proxy: Some("localhost,127.0.0.1".to_string()),
            ..Default::default()
        });
        assert_eq!(
            env("HTTPS_PROXY").as_deref(),
            Some("http://proxy.example:8080")
        );
        assert_eq!(
            env("HTTP_PROXY").as_deref(),
            Some("http://proxy.example:8080")
        );
        assert_eq!(env("NO_PROXY").as_deref(), Some("localhost,127.0.0.1"));
        // Node ignores the proxy vars unless this flag is set (Node 24+);
        // it must be the plain env var, not `--use-env-proxy`.
        assert_eq!(env("NODE_USE_ENV_PROXY").as_deref(), Some("1"));
    }

    /// Standalone: the running binary *is* the package manager, so a
    /// script's `${npm_execpath} run …` reaches aube's own CLI.
    #[test]
    fn npm_execpath_defaults_to_the_running_binary() {
        let env = proxy_env(ScriptSettings::default());
        assert!(!aube_util::is_embedded());
        assert_eq!(
            env("npm_execpath").map(PathBuf::from),
            std::env::current_exe().ok()
        );
    }

    /// Embedded, the caller hands over a shim that re-enters aube through
    /// the host — the host's own binary would parse `run verify-build` as
    /// one of *its* commands. Set inside an install scope, which is also
    /// what keeps it out of the sibling tests above.
    #[tokio::test]
    async fn pm_execpath_overrides_the_running_binary() {
        scope(async {
            set_pm_execpath(Some(PathBuf::from("/cache/aube/tools/pm-exec/aube")));
            let env = proxy_env(ScriptSettings::default());
            assert_eq!(
                env("npm_execpath").as_deref(),
                Some("/cache/aube/tools/pm-exec/aube")
            );
        })
        .await;
    }

    /// The decision table `apply_script_settings_env` stamps from. The
    /// embedded-with-no-override row is the one that cannot be reached from
    /// a test process (registering a host profile is once-per-process), and
    /// it is the row that matters: nothing to name means nothing stamped.
    #[test]
    fn pm_execpath_resolution_table() {
        let exe = Some(PathBuf::from("/usr/bin/aube"));
        let shim = Some(PathBuf::from("/cache/aube/tools/pm-exec/aube"));
        assert_eq!(pm_execpath_for(None, false, exe.clone()), exe);
        assert_eq!(pm_execpath_for(None, true, exe.clone()), None);
        assert_eq!(pm_execpath_for(shim.clone(), true, exe.clone()), shim);
        assert_eq!(pm_execpath_for(shim.clone(), false, exe), shim);
        assert_eq!(pm_execpath_for(None, false, None), None);
    }

    /// The shim resolves the dispatching executable from the environment
    /// rather than baking it in, so every script has to carry it.
    #[test]
    fn cli_exe_is_stamped_for_the_shim() {
        let env = proxy_env(ScriptSettings::default());
        assert_eq!(
            env(CLI_EXE_ENV).map(PathBuf::from),
            std::env::current_exe().ok()
        );
    }

    #[test]
    fn proxy_block_skipped_when_no_proxy_configured() {
        // With no proxy resolved, none of the passthrough vars — and
        // crucially not the experimental `NODE_USE_ENV_PROXY` flag —
        // should be stamped onto the script env.
        let env = proxy_env(ScriptSettings::default());
        assert_eq!(env("HTTPS_PROXY"), None);
        assert_eq!(env("HTTP_PROXY"), None);
        assert_eq!(env("NO_PROXY"), None);
        assert_eq!(env("NODE_USE_ENV_PROXY"), None);
    }

    #[test]
    fn no_proxy_alone_does_not_trigger_passthrough() {
        // `NO_PROXY` without an actual proxy URL is meaningless, and we
        // must not flip Node's env-proxy flag for a direct connection.
        let env = proxy_env(ScriptSettings {
            no_proxy: Some("example.com".to_string()),
            ..Default::default()
        });
        assert_eq!(env("NO_PROXY"), None);
        assert_eq!(env("NODE_USE_ENV_PROXY"), None);
    }

    #[test]
    fn wrapper_node_and_execpath_are_stamped_distinctly() {
        // A wrapping embedder: `NODE` is the shim (so `$NODE` stays
        // wrapped) while `npm_node_execpath` is the real binary node-gyp
        // reads. Embedder `extra_env` lands last.
        let env = proxy_env(ScriptSettings {
            node_program: Some(PathBuf::from("/shim/node")),
            node_execpath: Some(PathBuf::from("/real/node-24.4.1/bin/node")),
            extra_env: vec![("MYTOOL_WRAPPED".into(), "1".into())],
            ..Default::default()
        });
        assert_eq!(env("NODE").as_deref(), Some("/shim/node"));
        assert_eq!(
            env("npm_node_execpath").as_deref(),
            Some("/real/node-24.4.1/bin/node")
        );
        assert_eq!(env("MYTOOL_WRAPPED").as_deref(), Some("1"));
    }

    #[test]
    fn node_execpath_falls_back_to_node_program() {
        // A selector supplies only `node_program`; both vars point at it.
        let env = proxy_env(ScriptSettings {
            node_program: Some(PathBuf::from("/opt/node/bin/node")),
            ..Default::default()
        });
        assert_eq!(env("NODE").as_deref(), Some("/opt/node/bin/node"));
        assert_eq!(
            env("npm_node_execpath").as_deref(),
            Some("/opt/node/bin/node")
        );
    }
}

#[cfg(all(test, windows))]
mod windows_quote_tests {
    use super::shell_quote_arg;

    #[test]
    fn windows_path_backslash_not_doubled() {
        let q = shell_quote_arg(r"C:\Users\me\file.txt");
        assert_eq!(q, "\"C:\\Users\\me\\file.txt\"");
    }

    #[test]
    fn windows_trailing_backslash_doubled_before_close_quote() {
        let q = shell_quote_arg(r"C:\path\");
        assert_eq!(q, "\"C:\\path\\\\\"");
    }

    #[test]
    fn windows_quote_in_arg_escapes_with_backslash() {
        assert_eq!(shell_quote_arg(r#"a"b"#), "\"a\\\"b\"");
        assert_eq!(shell_quote_arg(r#"a\"b"#), "\"a\\\\\\\"b\"");
        assert_eq!(shell_quote_arg(r#"a\\"b"#), "\"a\\\\\\\\\\\"b\"");
    }
}

#[cfg(all(test, windows))]
mod windows_shell_program_tests {
    use super::spawn_shell_program;

    #[tokio::test]
    async fn percent_path_runs_the_shim_without_changing_path_precedence() {
        let root = std::env::temp_dir().join(format!("aube-shell-program-{}", std::process::id()));
        // cmd.exe would expand `%PATH%` if it saw it.
        let bin_dir = root.join("50% %PATH%");
        let host_dir = root.join("host");
        for (dir, says) in [(&bin_dir, "installed"), (&host_dir, "host")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("tool.cmd"), format!("@echo {says} %*\r\n")).unwrap();
        }

        let program = bin_dir.join("tool");
        let mut search_path = host_dir.clone().into_os_string();
        let mut cmd = spawn_shell_program(
            program.to_str().unwrap(),
            " hi & tool there",
            &mut search_path,
        )
        .unwrap();
        let output = cmd
            .env("PATH", &search_path)
            .current_dir(&host_dir)
            .stdout(std::process::Stdio::piped())
            .output()
            .await
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        // Only the first word is the installed bin. A later `tool` still
        // finds the one the host put first on `PATH`.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<_> = stdout.lines().map(str::trim).collect();
        assert_eq!(lines, ["installed hi", "host there"]);
        assert_eq!(
            std::env::split_paths(&search_path).collect::<Vec<_>>(),
            [host_dir, bin_dir]
        );
    }
}

// Regression test for Discussion #654: aborting the lifecycle JoinSet
// after a failed `aube add --global` left node-gyp / MSBuild / node
// running orphaned on Windows because `TerminateProcess` on the cmd.exe
// shell does not propagate to its descendants. The Job Object the
// spawn helper now attaches the shell to must reap the entire process
// tree when the parent future is dropped.
#[cfg(all(test, windows))]
mod windows_job_object_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn is_process_alive(pid: u32) -> bool {
        // SAFETY: documented entry points; we close any handle we
        // successfully obtain. `OpenProcess` returns NULL once the
        // pid has been reaped or never existed.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }

    async fn wait_until<F: Fn() -> bool>(check: F, timeout: Duration) -> bool {
        let start = Instant::now();
        while !check() {
            if start.elapsed() > timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
        true
    }

    #[tokio::test]
    async fn aborting_script_kills_grandchildren() {
        // Unique pid-file path per test run so concurrent test
        // executions don't stomp each other. `tempfile` is not a
        // dep of this crate; std::env::temp_dir + nanos is enough.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!("aube-test-grandchild-{nanos}.pid"));
        // Background a hidden powershell that writes its own PID
        // and then sleeps long enough that the test will fail if it
        // isn't reaped. `start /b` detaches the powershell from the
        // cmd.exe shell — exactly the orphaned-grandchild shape that
        // node-gyp / MSBuild produce in Discussion #654. The trailing
        // `ping` keeps the shell itself alive for ~8s so the test
        // can race a liveness check against the running grandchild
        // before aborting the parent future.
        let script = format!(
            "start /b powershell -NoProfile -WindowStyle Hidden -Command \
             \"$pid | Out-File -Encoding ascii -FilePath '{}'; Start-Sleep 60\" \
             & ping -n 10 127.0.0.1 >nul",
            pid_file.display()
        );
        let cmd = spawn_shell_with_settings(&script, &ScriptSettings::default());
        let task = tokio::spawn(async move {
            let _ = run_command_killing_descendants(cmd, "test-grandchild").await;
        });

        let appeared = wait_until(
            || {
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .is_some()
            },
            Duration::from_secs(20),
        )
        .await;
        assert!(appeared, "grandchild never wrote pid file at {pid_file:?}");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("read pid file")
            .trim()
            .parse()
            .expect("pid file was parseable before reading");
        assert!(
            is_process_alive(pid),
            "grandchild pid {pid} not alive immediately after writing pid file"
        );

        // Drop the future mid-`child.wait().await`. The `_job` local
        // in `run_command_killing_descendants` drops with it, which
        // closes the last handle and fires `KILL_ON_JOB_CLOSE` —
        // killing both the shell *and* the detached powershell.
        task.abort();
        let _ = task.await;

        let reaped = wait_until(|| !is_process_alive(pid), Duration::from_secs(10)).await;
        let _ = std::fs::remove_file(&pid_file);
        assert!(
            reaped,
            "grandchild pid {pid} survived parent abort — job object did not kill the tree"
        );
    }
}
