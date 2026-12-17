//! Platform-specific directory-link and bin-shim creation.
//!
//! ## Directory links ([`create_dir_link`])
//!
//! On Unix, [`create_dir_link`] is a thin wrapper around
//! `std::os::unix::fs::symlink` — same semantics as any other
//! symlink-based linker.
//!
//! On Windows, [`create_dir_link`] creates an **NTFS junction**
//! rather than a real symlink. Junctions don't require Developer
//! Mode or admin rights, which is the whole reason pnpm and npm use
//! them for `node_modules` tree layout on Windows (they go through
//! Node's `fs.symlink(target, path, 'junction')`, which translates
//! to the same `FSCTL_SET_REPARSE_POINT` dance the `junction` crate
//! wraps). Real Windows symlinks via `std::os::windows::fs::
//! symlink_dir` would require either elevated privileges or
//! Developer Mode — neither of which is available on GitHub-hosted
//! `windows-latest` runners or on vanilla Windows developer
//! machines, so using real symlinks would break installs in both
//! places.
//!
//! There is one wrinkle vs. Unix symlinks that callers must honor:
//! **Junctions only accept absolute targets.** If the caller passes
//! a relative target, this helper resolves it against the link's
//! parent directory before handing it to `junction::create`.
//!
//! ## Bin shims ([`create_bin_shim`])
//!
//! Two dials control the shape of each entry:
//!
//! - `prefer_symlinked_executables` (POSIX only). Default `None` is
//!   "platform default", which on POSIX is a plain symlink — same as
//!   pnpm's `preferSymlinkedExecutables=true`. `Some(false)` falls
//!   back to a shell-script shim matching the Windows shell wrapper;
//!   callers opt into this when they need `extendNodePath` to
//!   actually set `NODE_PATH` (a bare symlink can't export env vars).
//!   Windows never creates real symlinks here — Developer Mode /
//!   admin rights would be required, and both are commonly absent on
//!   CI and developer machines.
//!
//! - `extend_node_path`. When `true`, shell/cmd/powershell shims set
//!   `NODE_PATH` to `$basedir/..` (the top-level `node_modules`) so
//!   the shimmed binary can resolve modules regardless of where it's
//!   invoked from. Matches pnpm's `extendNodePath=true`. No-op when
//!   the final output is a symlink (POSIX default) — symlinks can't
//!   export env vars, which is why callers who care pair it with
//!   `prefer_symlinked_executables=false`.
//!
//! On Windows, `create_bin_shim` writes three plain-text wrapper
//! scripts into the bin directory — `.cmd` (for cmd.exe), `.ps1`
//! (PowerShell), and an extensionless shell script (Git Bash /
//! MSYS2). This is the same approach pnpm and npm use via
//! `cmd-shim`, and it avoids the need for Developer Mode or admin
//! rights entirely.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Create a directory link from `link` to `target`.
///
/// - Unix: a plain symlink (relative or absolute target OK).
/// - Windows: an NTFS junction (relative targets are resolved to
///   absolute against `link`'s parent first).
pub fn create_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let abs_target = if target.is_absolute() {
            target.to_path_buf()
        } else {
            let parent = link.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "junction link has no parent directory",
                )
            })?;
            normalize_path(&parent.join(target))
        };
        create_junction_with_retry(&abs_target, link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory links are not supported on this platform",
        ))
    }
}

#[cfg(windows)]
fn create_junction_with_retry(target: &Path, link: &Path) -> io::Result<()> {
    let mut attempt = 0;
    let mut delay_ms = 50u64;
    loop {
        match junction::create(target, link) {
            Ok(()) => return Ok(()),
            Err(e) if is_retriable_link_error(&e) && attempt < 9 => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                delay_ms = (delay_ms * 2).min(2000);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(windows)]
fn is_retriable_link_error(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}

/// Options controlling the shape of a generated bin entry.
///
/// `Default` preserves the pre-settings behavior: POSIX symlink,
/// Windows shim without `NODE_PATH`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BinShimOptions<'a> {
    /// Export `NODE_PATH` in shell / cmd / PowerShell shims so the
    /// shimmed binary can resolve transitives that live outside the
    /// directory tree walked by Node from the cwd. Has no effect when
    /// the final entry is a POSIX symlink (symlinks can't export env
    /// vars). When `hidden_modules_dir` is set, the shim's NODE_PATH
    /// becomes a colon/semicolon-separated list of: the bin's
    /// top-level `node_modules`, then the hidden modules dir at
    /// `<virtual_store>/node_modules`. Otherwise it's just the
    /// top-level `node_modules`.
    pub extend_node_path: bool,
    /// POSIX-only. `None` → platform default (symlink). `Some(true)` is
    /// equivalent. `Some(false)` writes a shell-script shim instead, so
    /// `extend_node_path` can actually inject `NODE_PATH`. Ignored on
    /// Windows — shims are always used there.
    pub prefer_symlinked_executables: Option<bool>,
    /// Absolute path to the virtual store's hidden modules dir
    /// (`<project>/node_modules/.aube/node_modules`). When set and
    /// `extend_node_path=true`, the generated shim includes it in
    /// `NODE_PATH` so transitives hoisted there resolve when the
    /// shimmed binary asks Node for them — pnpm's `.pnpm/node_modules`
    /// behavior. Independent of `bin_dir` so workspace-member bin
    /// shims (whose `bin_dir` is nowhere near `.aube/`) get the same
    /// resolution shape as the root importer's `.bin/`.
    pub hidden_modules_dir: Option<&'a Path>,
}

/// Target and environment recovered from an aube-generated bin wrapper.
///
/// Paths are resolved against the wrapper's parent. `node_path` is an
/// OS-native path list ready to pass to [`std::process::Command::env`].
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedBinShim {
    pub target: PathBuf,
    pub node_path: Option<OsString>,
}

/// An installed wrapper together with its optional host-owned Node binding.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedBinShimWithNode {
    pub shim: ResolvedBinShim,
    /// Runtime bound by the installer, if any.
    pub node: Option<PathBuf>,
    /// Arguments from the bound script's Node shebang.
    pub node_args: Vec<String>,
}

/// Create bin shims, binding Node scripts to the supplied absolute executable.
/// Other interpreters and native binaries retain the ordinary launcher behavior.
/// The runtime path remains lexical and the generated launcher leaves PATH alone.
pub fn create_bin_shim_with_node(
    bin_dir: &Path,
    name: &str,
    target: &Path,
    opts: BinShimOptions<'_>,
    node: &Path,
) -> io::Result<()> {
    validate_bin_name(name)?;
    validate_node_executable(node)?;
    if matches!(detect_bin_launch(target), BinLaunch::Interpreter(ref prog) if matches!(prog.as_str(), "node" | "node.exe" | "nodejs" | "nodejs.exe"))
    {
        create_bound_node_shim(bin_dir, name, target, node, opts)
    } else {
        create_bin_shim(bin_dir, name, target, opts)
    }
}

/// Create bin shims for a package binary.
///
/// - Unix (default / `prefer_symlinked_executables != Some(false)`):
///   a symlink from `bin_dir/<name>` to `target`, with the target
///   chmod'd to 755.
/// - Unix (`prefer_symlinked_executables = Some(false)`): a shell
///   wrapper that `exec`s `target` directly or via its detected
///   interpreter. If `extend_node_path` is set, the wrapper exports
///   `NODE_PATH` first.
/// - Windows: three wrapper scripts in `bin_dir`:
///   - `<name>.cmd` — batch wrapper for cmd.exe
///   - `<name>.ps1` — PowerShell wrapper
///   - `<name>` (no extension) — shell wrapper for Git Bash / MSYS2
///
///   `extend_node_path` sets `NODE_PATH` near the top of each wrapper.
///
/// The `target` path should be absolute; generated wrappers embed a
/// path relative to the wrapper's own parent directory so the tree
/// stays relocatable even for scoped bin names under `.bin/@scope/`.
pub fn create_bin_shim(
    bin_dir: &Path,
    name: &str,
    target: &Path,
    opts: BinShimOptions<'_>,
) -> io::Result<()> {
    validate_bin_name(name)?;
    #[cfg(unix)]
    {
        let write_shim = matches!(opts.prefer_symlinked_executables, Some(false));
        let link_path = bin_dir.join(name);
        let link_parent = link_path.parent().unwrap_or(bin_dir);
        std::fs::create_dir_all(link_parent)?;
        let _ = std::fs::remove_file(&link_path);
        if write_shim {
            let rel = relative_bin_target(link_parent, target);
            let node_path = opts
                .extend_node_path
                .then(|| shim_node_path(link_parent, bin_dir, opts.hidden_modules_dir, "/", ":"));
            let launch = detect_bin_launch(target);
            std::fs::write(
                &link_path,
                generate_posix_shim(&launch, &rel, node_path.as_deref()),
            )?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&link_path, std::fs::Permissions::from_mode(0o755))?;
            if matches!(launch, BinLaunch::Direct) && target.exists() {
                let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755));
            }
        } else {
            std::os::unix::fs::symlink(target, &link_path)?;
            use std::os::unix::fs::PermissionsExt;
            if target.exists() {
                let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755));
            }
        }
    }
    #[cfg(windows)]
    {
        let link_path = bin_dir.join(name);
        let link_parent = link_path.parent().unwrap_or(bin_dir);
        // Clear stale shims or legacy symlinks. Old aube versions wrote
        // these as junctions. `remove_file` fails on a junction, so
        // fall through to `remove_dir` to avoid leaving a stale entry
        // that later `fs::write` cannot overwrite (ERROR_ALREADY_EXISTS).
        for p in win_shim_paths(bin_dir, name) {
            if std::fs::remove_file(&p).is_err() {
                let _ = std::fs::remove_dir(&p);
            }
        }
        // Tolerate `AlreadyExists` from the parent mkdir. Rayon-parallel
        // callers race on the same `.bin/`. Windows also returns os 183
        // spuriously when the dir sits behind a junction, even when the
        // dir is visible.
        if let Err(e) = std::fs::create_dir_all(link_parent)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }

        let rel = relative_bin_target(link_parent, target);
        let launch = detect_bin_launch(target);

        let rel_backslash = rel.replace('/', "\\");
        let rel_fwdslash = rel.replace('\\', "/");
        // cmd.exe wants backslash paths; PowerShell + the Git-Bash `.sh`
        // wrapper want forward-slash paths. NODE_PATH itself is parsed by
        // Node.js, which on Windows always splits on `;` (`path.delimiter`)
        // regardless of which shell launched it, so every Windows shim uses
        // `;`. Mixing `:` here would make Node treat the multi-entry value
        // as one invalid path and silently drop the hidden-modules entry.
        let node_path_backslash = opts
            .extend_node_path
            .then(|| shim_node_path(link_parent, bin_dir, opts.hidden_modules_dir, "\\", ";"));
        let node_path_fwdslash = opts
            .extend_node_path
            .then(|| shim_node_path(link_parent, bin_dir, opts.hidden_modules_dir, "/", ";"));

        write_shim_file(
            &bin_dir.join(format!("{name}.cmd")),
            generate_cmd_shim(&launch, &rel_backslash, node_path_backslash.as_deref()).as_bytes(),
        )?;
        write_shim_file(
            &bin_dir.join(format!("{name}.ps1")),
            generate_ps1_shim(&launch, &rel_fwdslash, node_path_fwdslash.as_deref()).as_bytes(),
        )?;
        write_shim_file(
            &bin_dir.join(name),
            generate_sh_shim(&launch, &rel_fwdslash, node_path_fwdslash.as_deref()).as_bytes(),
        )?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (bin_dir, name, target, opts);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "bin shims are not supported on this platform",
        ));
    }
    Ok(())
}

/// Reject bin-entry keys that would let a hostile `package.json`
/// aim a shim outside its `.bin/` directory. npm/pnpm had the same
/// class of bug (GHSA-p4v2-fp7g-q4rg / CVE-2024-27298). Accepts a
/// bare filename, or exactly one scope-prefix segment `@scope/name`
/// to match pnpm's `.bin/@scope/` layout.
pub fn validate_bin_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 255 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bin name: {name:?}"),
        ));
    }
    let parts: Vec<&str> = name.split('/').collect();
    let ok = match parts.as_slice() {
        [bare] => is_safe_bin_component(bare),
        [scope, bare] => {
            scope.starts_with('@')
                && scope.len() > 1
                && is_safe_bin_component(scope)
                && is_safe_bin_component(bare)
        }
        _ => false,
    };
    if !ok {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bin name: {name:?}"),
        ));
    }
    Ok(())
}

/// Reject relative bin target paths that escape the package root,
/// are absolute, or carry Windows drive / UNC prefixes.
pub fn validate_bin_target(rel: &str) -> io::Result<()> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bin target: {rel:?}"),
        ));
    }
    // Shell-metachar reject: the generated `.cmd` / `.ps1` / sh shims
    // splice this string into double-quoted command lines that PowerShell
    // (`$(...)`, `` ` ``, `$env:`) and cmd.exe (`%VAR%`) re-evaluate
    // before invocation. npm / pnpm / yarn all reject these on `bin`
    // targets too — no real package ships such a path.
    for ch in rel.chars() {
        if matches!(
            ch,
            '$' | '`'
                | '%'
                | '"'
                | '\''
                | '&'
                | '|'
                | '^'
                | ';'
                | '<'
                | '>'
                | '('
                | ')'
                | '!'
                | '*'
                | '?'
        ) || ch.is_control()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bin target contains shell metacharacter: {rel:?}"),
            ));
        }
    }
    let path = Path::new(rel);
    if path.is_absolute()
        || path.has_root()
        || rel.starts_with('/')
        || rel.len() >= 2 && rel.as_bytes()[1] == b':'
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("absolute bin target: {rel:?}"),
        ));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("bin target escapes package: {rel:?}"),
                ));
            }
        }
    }
    Ok(())
}

fn is_safe_bin_component(s: &str) -> bool {
    if s.is_empty() || s == "." || s == ".." {
        return false;
    }
    if s.bytes()
        .any(|b| b == 0 || b == b'/' || b == b'\\' || b.is_ascii_control())
    {
        return false;
    }
    // Windows-only extras: `:` opens an NTFS alternate data stream
    // and separates drive letters, reserved device names map to
    // physical devices, and trailing dot / space gets stripped by
    // the filesystem so `con.` collides with `con`. npm, pnpm, and
    // bun all accept these on POSIX so this reject must stay
    // platform-gated — otherwise packages with a legitimate `:` in
    // their bin key (a handful of cordova / ionic tools) stop
    // linking on Linux and macOS.
    #[cfg(windows)]
    {
        if s.contains(':') || is_windows_reserved(s) || s.ends_with('.') || s.ends_with(' ') {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn is_windows_reserved(s: &str) -> bool {
    let stem = match s.find('.') {
        Some(i) => &s[..i],
        None => s,
    };
    let upper = stem.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "NUL" | "AUX" => true,
        s if s.len() == 4
            && (s.starts_with("COM") || s.starts_with("LPT"))
            && s.as_bytes()[3].is_ascii_digit()
            && s.as_bytes()[3] != b'0' =>
        {
            true
        }
        _ => false,
    }
}

/// Remove bin shims previously created by [`create_bin_shim`].
///
/// On Unix, removes the symlink. On Windows, removes the `.cmd`,
/// `.ps1`, and extensionless wrapper scripts.
pub fn remove_bin_shim(bin_dir: &Path, name: &str) {
    if validate_bin_name(name).is_err() {
        return;
    }
    let link_path = bin_dir.join(name);
    let _ = std::fs::remove_file(&link_path);
    #[cfg(windows)]
    for p in win_shim_paths(bin_dir, name).into_iter().skip(1) {
        let _ = std::fs::remove_file(&p);
    }
    if let Some(parent) = link_path.parent()
        && parent != bin_dir
    {
        let _ = std::fs::remove_dir(parent);
    }
}

/// Atomic shim write. Stale dir or junction at `dst` makes `fs::write`
/// fail with `ERROR_ALREADY_EXISTS` (os 183). Try direct write first.
/// On that error, wipe whatever blocks the path (file, dir, junction)
/// and retry once. Fast path stays allocation-free.
#[cfg(windows)]
fn write_shim_file(dst: &Path, contents: &[u8]) -> io::Result<()> {
    match std::fs::write(dst, contents) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(183) => {
            // `remove_dir` (non-recursive) clears an empty dir or a
            // junction. A populated dir at a shim path is a real
            // conflict. Let the retry write surface that error instead
            // of silently wiping the subtree with `remove_dir_all`.
            let _ = std::fs::remove_file(dst);
            let _ = std::fs::remove_dir(dst);
            std::fs::write(dst, contents)
        }
        Err(e) => Err(e),
    }
}

/// Paths of every Windows shim file `create_bin_shim` writes for
/// `name`: the extensionless wrapper, the `.cmd` stub, and the
/// `.ps1` stub. Index 0 is the extensionless wrapper — callers that
/// already unlinked it (the unix-first branch of `remove_bin_shim`)
/// can skip it with `.into_iter().skip(1)`.
#[cfg(windows)]
fn win_shim_paths(bin_dir: &Path, name: &str) -> [PathBuf; 3] {
    [
        bin_dir.join(name),
        bin_dir.join(format!("{name}.cmd")),
        bin_dir.join(format!("{name}.ps1")),
    ]
}

/// Compute the relative path from `base_dir` to `target`, using
/// forward slashes.
///
/// On Windows, strip any `\\?\` verbatim drive prefix from both inputs
/// before diffing. Mixing a plain `C:\…` base with a verbatim
/// `\\?\C:\…` target makes `pathdiff` treat the two `Component::Prefix`
/// values as distinct (`Disk` != `VerbatimDisk`) and fall back to
/// returning the raw absolute target. The raw target then gets
/// interpolated into the `.cmd` shim as `"%~dp0\\\\?\\<target>"`, which
/// `cmd.exe` + Node surface as the classic `Cannot find module
/// '<bin>\\?\\<target>'` error. Stripping on both sides keeps the
/// prefix components equal so `pathdiff` produces the expected
/// `..\\…` form.
fn relative_bin_target(base_dir: &Path, target: &Path) -> String {
    let base = aube_util::path::strip_verbatim_prefix(base_dir);
    let target = aube_util::path::strip_verbatim_prefix(target);
    pathdiff::diff_paths(&target, &base)
        .unwrap_or(target)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Build the value the bin shim assigns to `NODE_PATH`. Always starts
/// with the `node_modules/` that holds the `.bin/` directory itself
/// (recovers Node's `cwd` walk-up from a shim invoked outside its
/// project). When the caller supplies `hidden_modules_dir`, that path
/// is appended so transitives hoisted to `<virtual_store>/node_modules`
/// — the only place auto-installed peers like `typescript` live for an
/// isolated install — resolve too. Matches the load-bearing entries of
/// pnpm's own NODE_PATH (the bin's `node_modules`, then the hidden
/// `.pnpm/node_modules`).
///
/// `path_sep` is `/` on POSIX/PowerShell/Git-Bash and `\` for cmd.exe;
/// `list_sep` is `:` on POSIX, `;` on cmd.exe. Each entry is prefixed
/// with `$basedir/` (or `%dp0%` for cmd via the caller's prefix —
/// cmd's `%~dp0` already ends with a backslash so no extra path-sep is
/// emitted between prefix and entry).
fn shim_node_path(
    link_parent: &Path,
    bin_dir: &Path,
    hidden_modules_dir: Option<&Path>,
    path_sep: &str,
    list_sep: &str,
) -> String {
    let (basedir_prefix, basedir_suffix) = if path_sep == "\\" {
        // cmd: `%dp0%` already ends in a backslash, so don't emit one.
        ("%dp0%", "")
    } else {
        ("$basedir", "/")
    };
    let normalize = |rel: String| -> String {
        if path_sep == "\\" {
            rel.replace('/', "\\")
        } else {
            rel.replace('\\', "/")
        }
    };
    let mut entries: Vec<String> = Vec::with_capacity(2);
    let top = normalize(relative_bin_target(
        link_parent,
        bin_dir.parent().unwrap_or(bin_dir),
    ));
    entries.push(format!("{basedir_prefix}{basedir_suffix}{top}"));
    if let Some(hidden) = hidden_modules_dir {
        let rel = normalize(relative_bin_target(link_parent, hidden));
        entries.push(format!("{basedir_prefix}{basedir_suffix}{rel}"));
    }
    entries.join(list_sep)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BinLaunch {
    Direct,
    Interpreter(String),
}

/// Read the shebang line of `target` to determine how a bin shim
/// launches it. Known script extensions retain their interpreter
/// fallback. Existing targets with native executable magic are launched
/// directly, as are `.exe` targets that a postinstall may replace with a
/// host-native executable after the shim has already been written.
///
/// Only reads the first 256 bytes — enough for any realistic shebang
/// line without pulling large bundled scripts into memory.
fn detect_bin_launch(target: &Path) -> BinLaunch {
    let mut buf = [0u8; 256];
    let (n, target_exists) = match std::fs::File::open(target) {
        Ok(mut file) => (file.read(&mut buf).unwrap_or(0), true),
        Err(_) => (0, false),
    };
    let content = &buf[..n];
    if n > 2
        && content.starts_with(b"#!")
        && let Some(line_end) = content.iter().position(|&b| b == b'\n')
    {
        let line = String::from_utf8_lossy(&content[2..line_end]);
        let line = line.trim();
        // Strip `/usr/bin/env ` prefix (with optional -S flag)
        let prog = if let Some(rest) = line.strip_prefix("/usr/bin/env") {
            let rest = rest.trim_start();
            let rest = rest.strip_prefix("-S").map_or(rest, |r| r.trim_start());
            // Strip leading env var assignments (KEY=val)
            rest.split_whitespace()
                .find(|s| !s.contains('='))
                .unwrap_or("node")
        } else {
            // Absolute path like /usr/bin/node → take basename
            line.split_whitespace()
                .next()
                .and_then(|p| p.rsplit('/').next())
                .unwrap_or("node")
        };
        // `prog` is later interpolated verbatim into `.cmd` / `.ps1`
        // / `.sh` shim templates. Any byte outside a conservative
        // identifier class would let an attacker-published bin
        // script (whose shebang we are parsing right here) break
        // out of the shim's quoted strings and run arbitrary cmd
        // commands on every shim invocation. Reject anything that
        // is not shell-safe on every supported platform and fall
        // through to the extension-based default.
        if is_safe_prog(prog) {
            return BinLaunch::Interpreter(prog.to_string());
        }
        // Unsafe shebang. Log it rather than rewriting silently so
        // the fall-through is visible in install output. Both path
        // and prog go through Debug formatting so any terminal
        // escape sequences smuggled in either one are printed as
        // escaped literals rather than acted on by the terminal.
        tracing::warn!("ignoring unsafe shebang interpreter in {target:?}: {prog:?}");
    }
    default_launch_for_target(
        target,
        content,
        target_exists && !content.starts_with(b"#!"),
    )
}

/// The character class `prog` is allowed to draw from. Derived from
/// the set of tokens that appear as real npm package interpreter
/// shebangs (`node`, `bash`, `sh`, `python3`, `python3.11`, `ruby`,
/// `deno`, `bun`) — all ASCII alphanumerics plus `.`, `_`, `+`, `-`.
/// Rejects `"`, `&`, `|`, `<`, `>`, `^`, `%`, NUL, whitespace, and
/// every other cmd.exe / PowerShell / sh metacharacter.
fn is_safe_prog(prog: &str) -> bool {
    if prog.is_empty() || prog.len() > 64 {
        return false;
    }
    // The first character must be alphanumeric. A leading `-`, `.`,
    // `_`, or `+` is rejected even though those characters are safe
    // in the interior, because no real interpreter name starts with
    // one and a leading `-` would otherwise produce a shim that
    // looks like a CLI flag when inspected.
    let mut chars = prog.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
}

fn default_launch_for_target(target: &Path, content: &[u8], allow_direct: bool) -> BinLaunch {
    match target.extension().and_then(|e| e.to_str()) {
        Some("js" | "cjs" | "mjs") => BinLaunch::Interpreter("node".to_string()),
        Some("cmd" | "bat") => BinLaunch::Interpreter("cmd".to_string()),
        Some("ps1") => BinLaunch::Interpreter("pwsh".to_string()),
        Some("sh") => BinLaunch::Interpreter("sh".to_string()),
        Some(ext) if allow_direct && ext.eq_ignore_ascii_case("exe") => BinLaunch::Direct,
        _ if allow_direct && has_native_executable_magic(content) => BinLaunch::Direct,
        // Only a hashbang may start JavaScript with `#`, so a file that
        // opens with a `#` comment but no `#!` is a shebang-less shell
        // script (pnpm 12's placeholder bin), which the kernel would
        // hand to `sh` after ENOEXEC.
        None if content.starts_with(b"#") && !content.starts_with(b"#!") => {
            BinLaunch::Interpreter("sh".to_string())
        }
        _ => BinLaunch::Interpreter("node".to_string()),
    }
}

fn has_native_executable_magic(content: &[u8]) -> bool {
    const FOUR_BYTE_MAGICS: [[u8; 4]; 9] = [
        *b"\x7fELF",
        [0xfe, 0xed, 0xfa, 0xce],
        [0xce, 0xfa, 0xed, 0xfe],
        [0xfe, 0xed, 0xfa, 0xcf],
        [0xcf, 0xfa, 0xed, 0xfe],
        [0xca, 0xfe, 0xba, 0xbe],
        [0xbe, 0xba, 0xfe, 0xca],
        [0xca, 0xfe, 0xba, 0xbf],
        [0xbf, 0xba, 0xfe, 0xca],
    ];
    content.starts_with(b"MZ")
        || content
            .get(..4)
            .is_some_and(|magic| FOUR_BYTE_MAGICS.iter().any(|candidate| magic == candidate))
}

/// Run-time substitute for any `prog` that reaches a shim generator
/// without passing `is_safe_prog`. Every caller in this crate goes
/// through `detect_bin_launch` and never trips this branch, but a
/// future caller that bypasses that path would otherwise produce a
/// shim with attacker-controlled bytes. A `tracing::error!` is emitted
/// so the regression is visible in release builds too, not only in
/// debug.
fn safe_prog(prog: &str) -> &str {
    if is_safe_prog(prog) {
        prog
    } else {
        tracing::error!(
            code = aube_codes::errors::ERR_AUBE_UNSAFE_SHEBANG_INTERPRETER,
            "refusing to splice unsafe prog {prog:?} into shim, substituting \"node\""
        );
        "node"
    }
}

#[cfg(windows)]
fn generate_cmd_shim(
    launch: &BinLaunch,
    rel_target_backslash: &str,
    node_path_value: Option<&str>,
) -> String {
    if matches!(launch, BinLaunch::Direct) {
        let node_path =
            node_path_value.map_or(String::new(), |val| format!("@SET NODE_PATH={val}\r\n"));
        return format!(
            "{CMD_SHIM_PROLOGUE}\
             @SETLOCAL\r\n\
             @CALL :find_dp0\r\n\
             {node_path}\
             @\"%dp0%\\{}\" %*\r\n",
            rel_target_backslash.replace('%', "%%")
        );
    }
    let BinLaunch::Interpreter(prog) = launch else {
        unreachable!();
    };
    let prog = safe_prog(prog);
    let node_path =
        node_path_value.map_or(String::new(), |val| format!("@SET NODE_PATH={val}\r\n"));
    format!(
        "{CMD_SHIM_PROLOGUE}\
         @SETLOCAL\r\n\
         @CALL :find_dp0\r\n\
         {node_path}\
         @IF EXIST \"%dp0%\\{prog}.exe\" (\r\n\
         \x20 \"%dp0%\\{prog}.exe\" \"%dp0%\\{rel_target_backslash}\" %*\r\n\
         ) ELSE (\r\n\
         \x20 @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
         \x20 {prog} \"%dp0%\\{rel_target_backslash}\" %*\r\n\
         )\r\n"
    )
}

#[cfg(windows)]
fn generate_ps1_shim(
    launch: &BinLaunch,
    rel_target_fwdslash: &str,
    node_path_value: Option<&str>,
) -> String {
    if matches!(launch, BinLaunch::Direct) {
        let node_path =
            node_path_value.map_or(String::new(), |val| format!("$env:NODE_PATH=\"{val}\"\n"));
        return format!(
            "#!/usr/bin/env pwsh\n\
             $basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n\
             {node_path}\
             $ret=0\n\
             if ($MyInvocation.ExpectingInput) {{\n\
             \x20 $input | & \"$basedir/{rel_target_fwdslash}\" $args\n\
             }} else {{\n\
             \x20 & \"$basedir/{rel_target_fwdslash}\" $args\n\
             }}\n\
             $ret=$LASTEXITCODE\n\
             exit $ret\n"
        );
    }
    let BinLaunch::Interpreter(prog) = launch else {
        unreachable!();
    };
    let prog = safe_prog(prog);
    let node_path =
        node_path_value.map_or(String::new(), |val| format!("$env:NODE_PATH=\"{val}\"\n"));
    format!(
        "#!/usr/bin/env pwsh\n\
         $basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n\
         \n\
         {node_path}\
         $exe=\"\"\n\
         if ($PSVersionTable.PSVersion -lt \"6.0\" -or $IsWindows) {{\n\
         \x20 $exe=\".exe\"\n\
         }}\n\
         $ret=0\n\
         if (Test-Path \"$basedir/{prog}$exe\") {{\n\
         \x20 if ($MyInvocation.ExpectingInput) {{\n\
         \x20\x20\x20 $input | & \"$basedir/{prog}$exe\" \"$basedir/{rel_target_fwdslash}\" $args\n\
         \x20 }} else {{\n\
         \x20\x20\x20 & \"$basedir/{prog}$exe\" \"$basedir/{rel_target_fwdslash}\" $args\n\
         \x20 }}\n\
         \x20 $ret=$LASTEXITCODE\n\
         }} else {{\n\
         \x20 if ($MyInvocation.ExpectingInput) {{\n\
         \x20\x20\x20 $input | & \"{prog}$exe\" \"$basedir/{rel_target_fwdslash}\" $args\n\
         \x20 }} else {{\n\
         \x20\x20\x20 & \"{prog}$exe\" \"$basedir/{rel_target_fwdslash}\" $args\n\
         \x20 }}\n\
         \x20 $ret=$LASTEXITCODE\n\
         }}\n\
         exit $ret\n"
    )
}

#[cfg(windows)]
fn generate_sh_shim(
    launch: &BinLaunch,
    rel_target_fwdslash: &str,
    node_path_value: Option<&str>,
) -> String {
    if matches!(launch, BinLaunch::Direct) {
        let node_path =
            node_path_value.map_or(String::new(), |val| format!("export NODE_PATH=\"{val}\"\n"));
        return format!(
            "#!/bin/sh\n\
             basedir=$(dirname \"$(echo \"$0\" | sed -e 's,\\\\,/,g')\")\n\
             \n\
             case `uname` in\n\
             \x20\x20\x20 *CYGWIN*|*MINGW*|*MSYS*)\n\
             \x20\x20\x20\x20\x20\x20\x20 if command -v cygpath > /dev/null 2>&1; then\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20 basedir=`cygpath -w \"$basedir\"`\n\
             \x20\x20\x20\x20\x20\x20\x20 fi\n\
             \x20\x20\x20 ;;\n\
             esac\n\
             \n\
             {node_path}\
             exec \"$basedir/{rel_target_fwdslash}\" \"$@\"\n"
        );
    }
    let BinLaunch::Interpreter(prog) = launch else {
        unreachable!();
    };
    let prog = safe_prog(prog);
    let node_path =
        node_path_value.map_or(String::new(), |val| format!("export NODE_PATH=\"{val}\"\n"));
    format!(
        "#!/bin/sh\n\
         basedir=$(dirname \"$(echo \"$0\" | sed -e 's,\\\\,/,g')\")\n\
         \n\
         case `uname` in\n\
         \x20\x20\x20 *CYGWIN*|*MINGW*|*MSYS*)\n\
         \x20\x20\x20\x20\x20\x20\x20 if command -v cygpath > /dev/null 2>&1; then\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20 basedir=`cygpath -w \"$basedir\"`\n\
         \x20\x20\x20\x20\x20\x20\x20 fi\n\
         \x20\x20\x20 ;;\n\
         esac\n\
         \n\
         {node_path}\
         if [ -x \"$basedir/{prog}\" ]; then\n\
         \x20 exec \"$basedir/{prog}\" \"$basedir/{rel_target_fwdslash}\" \"$@\"\n\
         else\n\
         \x20 exec {prog} \"$basedir/{rel_target_fwdslash}\" \"$@\"\n\
         fi\n"
    )
}

/// The metadata also lets `aube exec --node-arg` unwrap a bound launcher
/// without silently switching it back to the caller's Node.
const NODE_SHIM_MARKER: &str = "# aube-node-shim v1 ";

#[derive(serde::Serialize, serde::Deserialize)]
struct NodeShimBinding {
    target: String,
    node: PathBuf,
    args: Vec<String>,
}

/// Validate before removing any existing launcher. In particular, a relative
/// runtime would change meaning with the caller's working directory.
pub fn validate_node_executable(node: &Path) -> io::Result<()> {
    if !node.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Node executable must be absolute",
        ));
    }
    let text = shim_path_text(node)?;
    if cfg!(windows) && text.contains('"') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows Node executable paths cannot contain quotes",
        ));
    }
    Ok(())
}

fn shim_path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|s| !s.contains(['\0', '\n', '\r']))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "bin launcher paths must be UTF-8 without NUL or newlines",
            )
        })
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn bound_node_args(target: &Path) -> io::Result<Vec<String>> {
    let mut bytes = Vec::new();
    match std::fs::File::open(target) {
        Ok(file) => {
            file.take(4096).read_to_end(&mut bytes)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    if !bytes.starts_with(b"#!") {
        return Ok(Vec::new());
    }
    let line = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = std::str::from_utf8(line).map_err(io::Error::other)?;
    let mut words = line[2..].split_whitespace();
    // The interpreter has already been classified as Node. Preserve its
    // simple flags; reject ambiguous quoting instead of silently dropping it.
    while let Some(word) = words.next() {
        if word.contains('=') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "environment assignments in Node shebangs are not supported for bound launchers",
            ));
        }
        if matches!(
            word.rsplit('/').next(),
            Some("node" | "node.exe" | "nodejs" | "nodejs.exe")
        ) {
            return words
                .map(|arg| {
                    if arg.contains(['\'', '"', '\\']) {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "quoted Node shebang arguments are not supported for bound launchers",
                        ))
                    } else {
                        Ok(arg.to_owned())
                    }
                })
                .collect();
        }
    }
    Ok(Vec::new())
}

fn bound_node_shim_text(
    bin_dir: &Path,
    parent: &Path,
    target: &Path,
    node: &Path,
    opts: BinShimOptions<'_>,
) -> io::Result<(String, NodeShimBinding)> {
    let rel = relative_bin_target(parent, target);
    shim_path_text(Path::new(&rel))?;
    let binding = NodeShimBinding {
        target: rel.clone(),
        node: node.to_path_buf(),
        args: bound_node_args(target)?,
    };
    let metadata = hex::encode(serde_json::to_vec(&binding).map_err(io::Error::other)?);
    let node_text = shim_path_text(node)?;
    let args = binding
        .args
        .iter()
        .map(|arg| format!(" {}", sh_quote(arg)))
        .collect::<String>();
    let node_path = opts.extend_node_path.then(|| {
        shim_node_path(
            parent,
            bin_dir,
            opts.hidden_modules_dir,
            "/",
            if cfg!(windows) { ";" } else { ":" },
        )
    });
    let node_path = node_path.map_or(String::new(), |value| {
        format!("export NODE_PATH=\"{value}\"\n")
    });
    #[cfg(windows)]
    let node_text = &node_text.replace('\\', "/");
    let shell = format!(
        "#!/bin/sh\n{POSIX_SHIM_MARKER_PREFIX}{rel}\n{NODE_SHIM_MARKER}{metadata}\n{POSIX_SHIM_BASEDIR}{node_path}exec {}{args} \"$basedir/\"{} \"$@\"\n",
        sh_quote(node_text),
        sh_quote(&rel),
    );
    Ok((shell, binding))
}

fn create_bound_node_shim(
    bin_dir: &Path,
    name: &str,
    target: &Path,
    node: &Path,
    opts: BinShimOptions<'_>,
) -> io::Result<()> {
    let link = bin_dir.join(name);
    let parent = link.parent().unwrap_or(bin_dir);
    #[cfg_attr(not(windows), allow(unused_variables))]
    let (shell, binding) = bound_node_shim_text(bin_dir, parent, target, node, opts)?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        // Unlink first: package scripts may be hardlinked into the CAS.
        if let Err(error) = std::fs::remove_file(&link)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        std::fs::write(&link, shell)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let rel = binding.target.clone();
        let metadata = hex::encode(serde_json::to_vec(&binding).map_err(io::Error::other)?);
        let node_text = &shim_path_text(node)?.replace('\\', "/");
        let cmd_quote = |value: &str| format!("\"{}\"", value.replace('%', "%%"));
        let ps_quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
        let cmd_args = binding
            .args
            .iter()
            .map(|arg| format!(" {}", cmd_quote(arg)))
            .collect::<String>();
        let ps_args = binding
            .args
            .iter()
            .map(|arg| format!(" {}", ps_quote(arg)))
            .collect::<String>();
        let cmd_node_path = opts
            .extend_node_path
            .then(|| shim_node_path(parent, bin_dir, opts.hidden_modules_dir, "\\", ";"))
            .map_or(String::new(), |value| format!("@SET NODE_PATH={value}\r\n"));
        let ps_node_path = opts
            .extend_node_path
            .then(|| shim_node_path(parent, bin_dir, opts.hidden_modules_dir, "/", ";"))
            .map_or(String::new(), |value| {
                format!("$env:NODE_PATH=\"{value}\"\n")
            });
        let cmd = format!(
            "{CMD_SHIM_PROLOGUE}@SETLOCAL DisableDelayedExpansion\r\n@CALL :find_dp0\r\n@REM {NODE_SHIM_MARKER}{metadata}\r\n{cmd_node_path}@{}{cmd_args} \"%dp0%\\{}\" %*\r\n",
            cmd_quote(node_text),
            rel.replace('/', "\\").replace('%', "%%")
        );
        let ps = format!(
            "#!/usr/bin/env pwsh\n{NODE_SHIM_MARKER}{metadata}\n$basedir=Split-Path $MyInvocation.MyCommand.Definition -Parent\n{ps_node_path}$target=Join-Path $basedir {}\nif ($MyInvocation.ExpectingInput) {{\n  $input | & {}{ps_args} $target $args\n}} else {{\n  & {}{ps_args} $target $args\n}}\nexit $LASTEXITCODE\n",
            ps_quote(&rel),
            ps_quote(node_text),
            ps_quote(node_text)
        );
        // Old installs can leave junctions, including dangling ones, at any
        // launcher path. Match ordinary shim cleanup without removing contents.
        for path in win_shim_paths(bin_dir, name) {
            if std::fs::remove_file(&path).is_err() {
                let _ = std::fs::remove_dir(&path);
            }
        }
        write_shim_file(&link, shell.as_bytes())?;
        write_shim_file(&bin_dir.join(format!("{name}.cmd")), cmd.as_bytes())?;
        write_shim_file(&bin_dir.join(format!("{name}.ps1")), ps.as_bytes())?;
    }
    Ok(())
}

/// Marker the POSIX shim writer stamps into every generated file so
/// [`parse_posix_shim_target`] can unambiguously identify our shims and
/// recover the `$basedir`-relative target path on uninstall. Any format
/// change here must bump the version suffix so older shims stop being
/// recognized (forcing a reinstall) rather than being silently
/// misparsed.
pub const POSIX_SHIM_MARKER_PREFIX: &str = "# aube-bin-shim v2 target=";

/// Resolve the invoked shim through absolute and relative symlink hops before
/// deriving `$basedir`. The 40-hop cap matches the Linux kernel's `ELOOP`
/// limit and prevents a user-created symlink cycle from hanging execution.
const POSIX_SHIM_BASEDIR: &str = "link=\"$0\"\n\
hops=0\n\
while [ -L \"$link\" ] && [ \"$hops\" -lt 40 ]; do\n\
  hops=$((hops+1))\n\
  target=$(readlink \"$link\")\n\
  case \"$target\" in\n\
    /*) link=\"$target\" ;;\n\
    *)  link=\"$(dirname \"$link\")/$target\" ;;\n\
  esac\n\
done\n\
basedir=$(dirname \"$link\")\n";

/// POSIX shell-script shim used when `prefer_symlinked_executables=false`
/// (so `extend_node_path` can actually inject `NODE_PATH`). Mirrors the
/// Windows `generate_sh_shim` output without the cygpath dance, with a
/// stamped [`POSIX_SHIM_MARKER_PREFIX`] comment at the top so
/// `unlink_bins` can locate the embedded target without having to parse
/// the shell body.
#[cfg(unix)]
fn generate_posix_shim(
    launch: &BinLaunch,
    rel_target_fwdslash: &str,
    node_path_value: Option<&str>,
) -> String {
    let node_path =
        node_path_value.map_or(String::new(), |val| format!("export NODE_PATH=\"{val}\"\n"));
    if matches!(launch, BinLaunch::Direct) {
        return format!(
            "#!/bin/sh\n\
             {POSIX_SHIM_MARKER_PREFIX}{rel_target_fwdslash}\n\
             {POSIX_SHIM_BASEDIR}\
             {node_path}\
             exec \"$basedir/{rel_target_fwdslash}\" \"$@\"\n"
        );
    }
    let BinLaunch::Interpreter(prog) = launch else {
        unreachable!();
    };
    let prog = safe_prog(prog);
    format!(
        "#!/bin/sh\n\
         {POSIX_SHIM_MARKER_PREFIX}{rel_target_fwdslash}\n\
         {POSIX_SHIM_BASEDIR}\
         {node_path}\
         if [ -x \"$basedir/{prog}\" ]; then\n\
         \x20 exec \"$basedir/{prog}\" \"$basedir/{rel_target_fwdslash}\" \"$@\"\n\
         else\n\
         \x20 exec {prog} \"$basedir/{rel_target_fwdslash}\" \"$@\"\n\
         fi\n"
    )
}

/// Recover the `$basedir`-relative target embedded by
/// [`generate_posix_shim`]. Returns `None` for any content that lacks
/// the [`POSIX_SHIM_MARKER_PREFIX`] marker — including shims written by
/// other tools and older aube versions if the marker is ever bumped.
/// Lives in this module so the format contract stays in one file with
/// its writer.
pub fn parse_posix_shim_target(content: &str) -> Option<&str> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(POSIX_SHIM_MARKER_PREFIX) {
            return Some(rest);
        }
    }
    None
}

/// Whether the wrapper `bin_dir/<name>` is byte for byte one
/// [`create_bin_shim`] would write for the target it names, under either
/// `extend_node_path` setting. `false` for anything else, including a
/// wrapper bound to a Node other than `node`.
#[cfg(unix)]
pub fn bin_shim_is_intact(
    bin_dir: &Path,
    name: &str,
    hidden_modules_dir: &Path,
    node: Option<&Path>,
) -> bool {
    let path = bin_dir.join(name);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return false;
    };
    let (Some(rel), Some(parent)) = (parse_posix_shim_target(&content), path.parent()) else {
        return false;
    };
    let target = aube_util::path::normalize_lexical(&parent.join(rel));
    // `rel` comes from the file under test and is spliced into the shell, so
    // only the spelling aube itself writes for that target is accepted.
    if relative_bin_target(parent, &target) != rel {
        return false;
    }
    if content
        .lines()
        .any(|line| line.starts_with(NODE_SHIM_MARKER))
    {
        let Some(node) = node else {
            return false;
        };
        return [false, true].into_iter().any(|extend_node_path| {
            [None, Some(hidden_modules_dir)]
                .into_iter()
                .any(|hidden_modules_dir| {
                    let opts = BinShimOptions {
                        extend_node_path,
                        prefer_symlinked_executables: None,
                        hidden_modules_dir,
                    };
                    bound_node_shim_text(bin_dir, parent, &target, node, opts)
                        .is_ok_and(|(text, _)| text == content)
                })
        });
    }
    // The ordinary shim splices `rel` into double quotes, where these still
    // act. A canonical spelling can contain them: a planted alias directory
    // named `$(cmd)` that links to the real target. (Node-bound shims above
    // single-quote it.)
    if rel.contains(['$', '`', '"', '\\']) || rel.chars().any(char::is_control) {
        return false;
    }
    let launch = detect_bin_launch(&target);
    [None, Some(None), Some(Some(hidden_modules_dir))]
        .into_iter()
        .any(|extend| {
            let node_path = extend.map(|hidden| shim_node_path(parent, bin_dir, hidden, "/", ":"));
            generate_posix_shim(&launch, rel, node_path.as_deref()) == content
        })
}

/// Windows wrappers are only checked for the target they run.
#[cfg(not(unix))]
pub fn bin_shim_is_intact(
    _bin_dir: &Path,
    _name: &str,
    _hidden_modules_dir: &Path,
    _node: Option<&Path>,
) -> bool {
    true
}

/// Maximum wrapper size accepted by [`resolve_bin_shim`]. Generated wrappers
/// are normally under 2 KiB; the larger cap accommodates long Windows paths
/// without reading arbitrary foreign files into memory.
const MAX_BIN_SHIM_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy)]
enum BinShimStyle {
    Posix,
    Cmd,
}

/// Decode an aube-generated wrapper without executing it.
///
/// Only regular files at most 64 KiB are inspected. POSIX wrappers must carry
/// aube's versioned marker; cmd wrappers must match the generated `@SETLOCAL`
/// and local-interpreter branch shape. Symlinks and unrecognized wrappers
/// return `Ok(None)`.
pub fn resolve_bin_shim(path: &Path) -> io::Result<Option<ResolvedBinShim>> {
    resolve_bin_shim_with_node(path).map(|shim| shim.map(|shim| shim.shim))
}

/// The target of a direct-launch `.cmd` wrapper, the format written for native
/// executables. [`resolve_bin_shim`] does not decode it: it has no aube marker,
/// so the caller must check that the target is one it expects.
pub fn resolve_direct_bin_shim(path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(rel) = direct_cmd_shim_target(path)? else {
        return Ok(None);
    };
    Ok(path
        .parent()
        .and_then(|parent| resolve_shim_relative_path(parent, &rel, BinShimStyle::Posix)))
}

/// Decode an aube wrapper including its host-owned Node binding, if present.
/// Uses the same file and size restrictions as [`resolve_bin_shim`].
pub fn resolve_bin_shim_with_node(path: &Path) -> io::Result<Option<ResolvedBinShimWithNode>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_BIN_SHIM_BYTES {
        return Ok(None);
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)?
        .take(MAX_BIN_SHIM_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BIN_SHIM_BYTES {
        return Ok(None);
    }
    let Ok(content) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let normalized = normalize_cmd_shim(content);
    let content = normalized.as_ref();

    let parsed = if let Some(target) = parse_posix_shim_target(content) {
        Some((
            BinShimStyle::Posix,
            target,
            content.lines().find_map(|line| {
                line.strip_prefix("export NODE_PATH=\"")
                    .and_then(|value| value.strip_suffix('"'))
            }),
        ))
    } else {
        parse_cmd_shim_target(content).map(|target| {
            (
                BinShimStyle::Cmd,
                target,
                content
                    .lines()
                    .find_map(|line| line.strip_prefix("@SET NODE_PATH="))
                    .map(|value| value.trim_end_matches('\r')),
            )
        })
    };
    let binding = node_shim_binding(content)?;
    let parsed = parsed.or_else(|| {
        binding.as_ref().map(|binding| {
            (
                BinShimStyle::Cmd,
                binding.target.as_str(),
                content
                    .lines()
                    .find_map(|line| line.strip_prefix("@SET NODE_PATH=")),
            )
        })
    });
    let Some((style, target, raw_node_path)) = parsed else {
        return Ok(None);
    };
    let Some(target) = resolve_shim_relative_path(parent, target, style) else {
        return Ok(None);
    };

    let node_path = match raw_node_path {
        Some(value) => {
            let Some(node_path) = resolve_shim_node_path(parent, value, style) else {
                return Ok(None);
            };
            Some(node_path)
        }
        None => None,
    };

    let (node, node_args) = binding.map_or((None, Vec::new()), |binding| {
        (Some(binding.node), binding.args)
    });
    Ok(Some(ResolvedBinShimWithNode {
        shim: ResolvedBinShim { target, node_path },
        node,
        node_args,
    }))
}

fn node_shim_binding(content: &str) -> io::Result<Option<NodeShimBinding>> {
    content
        .lines()
        .find_map(|line| {
            line.strip_prefix("@REM ")
                .unwrap_or(line)
                .strip_prefix(NODE_SHIM_MARKER)
        })
        .map(|value| {
            let bytes = hex::decode(value.trim()).map_err(io::Error::other)?;
            serde_json::from_slice::<NodeShimBinding>(&bytes).map_err(io::Error::other)
        })
        .transpose()
}

/// The forward-slash target of a generated direct-launch `.cmd` wrapper
/// (`@SETLOCAL`, an optional `NODE_PATH`, then one invocation line), or
/// `None` for anything else.
fn direct_cmd_shim_target(path: &Path) -> io::Result<Option<String>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_BIN_SHIM_BYTES {
        return Ok(None);
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    Ok(parse_direct_cmd_shim_target(&normalize_cmd_shim(&content))
        .map(|target| target.replace('\\', "/")))
}

/// Header of every generated `.cmd` shim. cmd.exe sets `%~dp0` to the
/// current folder, not the batch file's folder, when the file is started by
/// a quoted name found through PATH (`cmd /c ""npm" -v"`). It is correct
/// inside a `CALL`ed subroutine, so the shim captures it there into `dp0`
/// (the same pattern npm's `cmd-shim` uses).
const CMD_SHIM_PROLOGUE: &str =
    "@GOTO start\r\n:find_dp0\r\n@SET \"dp0=%~dp0\"\r\n@EXIT /b\r\n:start\r\n";

/// Rewrite a current-format `.cmd` shim into the legacy shape (`%~dp0`, no
/// prologue) so a single set of parsers decodes both generations. Content
/// that is not a current-format shim is returned unchanged.
fn normalize_cmd_shim(content: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let Some(rest) = content.strip_prefix(CMD_SHIM_PROLOGUE) else {
        return Cow::Borrowed(content);
    };
    let Some((setlocal, rest)) = rest.split_once("\r\n") else {
        return Cow::Borrowed(content);
    };
    let Some(rest) = rest.strip_prefix("@CALL :find_dp0\r\n") else {
        return Cow::Borrowed(content);
    };
    // Read `%` left to right as cmd.exe does, so an escaped `%%` stays one
    // literal and `%%dp0%%` in a target is not taken for the variable.
    let rest = format!("{setlocal}\r\n{rest}");
    let mut out = String::with_capacity(rest.len());
    let mut tail = rest.as_str();
    while let Some(at) = tail.find('%') {
        out.push_str(&tail[..at]);
        tail = &tail[at..];
        let (token, replacement) = if tail.starts_with("%%") {
            ("%%", "%%")
        } else if tail.starts_with("%dp0%") {
            ("%dp0%", "%~dp0")
        } else {
            ("%", "%")
        };
        out.push_str(replacement);
        tail = &tail[token.len()..];
    }
    out.push_str(tail);
    Cow::Owned(out)
}

fn parse_direct_cmd_shim_target(content: &str) -> Option<String> {
    let mut lines = content.lines().map(|line| line.trim_end_matches('\r'));
    if lines.next()? != "@SETLOCAL" {
        return None;
    }
    let mut line = lines.next()?;
    if line.starts_with("@SET NODE_PATH=") {
        line = lines.next()?;
    }
    let target = line.strip_prefix("@\"%~dp0\\")?.strip_suffix("\" %*")?;
    if target.is_empty() || target.contains('"') || lines.next().is_some() {
        return None;
    }
    // cmd.exe expands `%VAR%` before running the line, so the only `%` a
    // known target holds is the `%%` the writer emits for a literal one.
    let mut decoded = String::with_capacity(target.len());
    let mut chars = target.chars();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next() != Some('%') {
            return None;
        }
        decoded.push(c);
    }
    Some(decoded)
}

/// Whether `path` is a launcher `create_bin_shim` wrote for a Windows
/// command: the `<name>.cmd` wrapper, or the extensionless / `<name>.ps1`
/// sibling of one. The `.cmd` wrapper is the only member that is always
/// decodable, so it vouches for the family; a sibling additionally has to
/// mention the same relative target, which a replaced file will not. A
/// direct-launch (native target) wrapper carries no marker, so its target
/// must additionally resolve under one of `roots`.
pub fn is_generated_windows_launcher(path: &Path, roots: &[&Path]) -> io::Result<bool> {
    let (Some(dir), Some(file_name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(false);
    };
    let stem = file_name
        .strip_suffix(".cmd")
        .or_else(|| file_name.strip_suffix(".ps1"))
        .unwrap_or(file_name);
    let cmd_path = dir.join(format!("{stem}.cmd"));
    let rel = match resolve_bin_shim(&cmd_path) {
        Ok(Some(shim)) => relative_bin_target(dir, &shim.target),
        // Native targets get a direct-launch wrapper that `resolve_bin_shim`
        // deliberately does not decode.
        Ok(None) => match direct_cmd_shim_target(&cmd_path)? {
            // That format has no aube-specific marker, so a foreign wrapper
            // written in the same shape would pass. Only claim it when its
            // target sits under one of the caller's install roots.
            Some(rel)
                if resolve_shim_relative_path(dir, &rel, BinShimStyle::Posix)
                    .is_some_and(|target| roots.iter().any(|root| target.starts_with(root))) =>
            {
                rel
            }
            _ => return Ok(false),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if file_name.ends_with(".cmd") {
        return Ok(true);
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_BIN_SHIM_BYTES {
        return Ok(false);
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Ok(false);
    };
    Ok(if file_name.ends_with(".ps1") {
        sibling_launcher_matches(&content, "#!/usr/bin/env pwsh", ("& ", " $args"), &rel)
    } else {
        sibling_launcher_matches(&content, "#!/bin/sh", ("exec ", " \"$@\""), &rel)
    })
}

/// Structural match of a generated `.ps1` / extensionless launcher against
/// the relative target its `.cmd` wrapper records. A bound-Node launcher
/// names its target in metadata that is compared as data; an ordinary one
/// must carry the generated shebang and an invocation line that ends in the
/// quoted target. Merely mentioning the path does not qualify.
fn sibling_launcher_matches(
    content: &str,
    shebang: &str,
    (call_prefix, call_suffix): (&str, &str),
    rel: &str,
) -> bool {
    if content.lines().next().map(|l| l.trim_end_matches('\r')) != Some(shebang) {
        return false;
    }
    if let Ok(Some(binding)) = node_shim_binding(content) {
        return binding.target == rel;
    }
    let quoted = format!("\"$basedir/{rel}\"{call_suffix}");
    content.lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix("$input | ").unwrap_or(line);
        line.starts_with(call_prefix) && line.ends_with(&quoted)
    })
}

fn parse_cmd_shim_target(content: &str) -> Option<&str> {
    let mut lines = content.lines();
    if lines.next()?.trim_end_matches('\r') != "@SETLOCAL" {
        return None;
    }

    let mut line = lines.next()?.trim_end_matches('\r');
    if line.starts_with("@SET NODE_PATH=") {
        line = lines.next()?.trim_end_matches('\r');
    }

    let if_prefix = "@IF EXIST \"%~dp0\\";
    let program = line.strip_prefix(if_prefix)?.strip_suffix(".exe\" (")?;
    if !is_safe_prog(program) {
        return None;
    }

    let local_line = lines.next()?.trim_end_matches('\r');
    let target = local_line
        .strip_prefix("  \"%~dp0\\")?
        .strip_prefix(program)?
        .strip_prefix(".exe\" \"%~dp0\\")?
        .strip_suffix("\" %*")?;
    if lines.next()?.trim_end_matches('\r') != ") ELSE ("
        || lines.next()?.trim_end_matches('\r') != "  @SET PATHEXT=%PATHEXT:;.JS;=;%"
    {
        return None;
    }

    let fallback_target = lines
        .next()?
        .trim_end_matches('\r')
        .strip_prefix("  ")?
        .strip_prefix(program)?
        .strip_prefix(" \"%~dp0\\")?
        .strip_suffix("\" %*")?;
    if fallback_target != target || lines.next()?.trim_end_matches('\r') != ")" {
        return None;
    }
    lines.next().is_none().then_some(target)
}

fn resolve_shim_relative_path(
    parent: &Path,
    relative: &str,
    style: BinShimStyle,
) -> Option<PathBuf> {
    if relative.is_empty()
        || relative.contains('\0')
        || relative.starts_with('/')
        || relative.starts_with('\\')
        || relative.len() >= 2 && relative.as_bytes()[1] == b':'
    {
        return None;
    }
    let relative = match style {
        BinShimStyle::Posix => relative.to_string(),
        BinShimStyle::Cmd => relative.replace('\\', std::path::MAIN_SEPARATOR_STR),
    };
    Some(normalize_path(&parent.join(relative)))
}

fn resolve_shim_node_path(parent: &Path, value: &str, style: BinShimStyle) -> Option<OsString> {
    // Windows extensionless shims use a semicolon-delimited NODE_PATH even
    // though their shell syntax otherwise resembles the POSIX wrapper.
    if matches!(style, BinShimStyle::Posix) && value.contains(';') {
        return None;
    }
    let (separator, prefix) = match style {
        BinShimStyle::Posix => (':', "$basedir/"),
        BinShimStyle::Cmd => (';', "%~dp0"),
    };
    let paths = value
        .split(separator)
        .map(|entry| {
            let relative = entry.strip_prefix(prefix)?;
            resolve_shim_relative_path(parent, relative, style)
        })
        .collect::<Option<Vec<_>>>()?;
    std::env::join_paths(paths).ok()
}

/// Collapse `.` / `..` components without touching the filesystem.
/// Used on Windows to give `junction::create` an absolute target when
/// the caller computed a relative `../../foo` — `canonicalize` isn't
/// an option because it requires the target to already exist and
/// strips the UNC prefix the junction API is happy to accept.
/// Also exposed cross-platform so callers can resolve relative paths
/// stored in POSIX shims without tripping over macOS's `/var` →
/// `/private/var` symlink (canonicalize eagerly follows that symlink,
/// which throws off the `..` count in shim-embedded relative targets).
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if !matches!(
                    out.last(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    out.pop();
                } else {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.iter().map(|c| c.as_os_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn bound_node_preserves_path_arguments_and_runtime_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("space ' dollar $ and ` quotes");
        let bin = root.join("bin");
        let project_bin = root.join("project-bin");
        std::fs::create_dir_all(&project_bin).unwrap();
        let write_exe = |path: &Path, text: &str| {
            std::fs::write(path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exe(
            &project_bin.join("node"),
            "#!/bin/sh\nprintf 'project node\\n'\n",
        );
        let first = root.join("node-one");
        let second = root.join("node-two");
        for (path, label) in [(&first, "one"), (&second, "two")] {
            write_exe(
                path,
                &format!(
                    "#!/bin/sh\nprintf 'runtime {label}\\n'\nprintf '%s\\n' \"$@\"\nnode\nexit 23\n"
                ),
            );
        }
        let runtime = root.join("25");
        symlink(&first, &runtime).unwrap();
        let target = root.join("cli.js");
        let source = "#!/usr/bin/env -S node --no-warnings\nconsole.log('hello');\n";
        std::fs::write(&target, source).unwrap();
        create_bin_shim_with_node(&bin, "cli", &target, BinShimOptions::default(), &runtime)
            .unwrap();
        assert!(
            !std::fs::symlink_metadata(bin.join("cli"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), source);
        let resolved = resolve_bin_shim_with_node(&bin.join("cli"))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.node.as_deref(), Some(runtime.as_path()));
        assert_eq!(resolved.node_args, ["--no-warnings"]);
        let path = std::env::join_paths([
            project_bin.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .unwrap();
        let run = || {
            std::process::Command::new(bin.join("cli"))
                .env("PATH", &path)
                .arg("two words")
                .arg("$(false) ' literal")
                .output()
                .unwrap()
        };
        let output = run();
        assert_eq!(output.status.code(), Some(23));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.starts_with("runtime one\n--no-warnings\n"),
            "{stdout}"
        );
        assert!(
            stdout.ends_with("two words\n$(false) ' literal\nproject node\n"),
            "{stdout}"
        );
        std::fs::remove_file(&runtime).unwrap();
        symlink(&second, &runtime).unwrap();
        assert!(
            String::from_utf8(run().stdout)
                .unwrap()
                .starts_with("runtime two\n")
        );
        std::fs::remove_file(&runtime).unwrap();
        let output = run();
        assert!(!output.status.success());
        assert!(
            output.stdout.is_empty(),
            "must not fall back to PATH's node"
        );
    }

    #[cfg(windows)]
    #[test]
    fn bound_node_windows_launchers_keep_native_child_path() {
        let installed_node = std::process::Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .expect("Node is available on the Windows CI runner");
        assert!(installed_node.status.success());
        let installed_node =
            PathBuf::from(String::from_utf8(installed_node.stdout).unwrap().trim());
        let tmp = tempfile::tempdir().unwrap();
        let runtime_dir = tmp.path().join("runtime space & 100% !");
        let project_dir = tmp.path().join("project node");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let runtime = runtime_dir.join("node.exe");
        let project_node = project_dir.join("node.exe");
        std::fs::copy(&installed_node, &runtime).unwrap();
        std::fs::copy(&installed_node, &project_node).unwrap();
        let target = tmp.path().join("cli.js");
        std::fs::write(&target, r#"#!/usr/bin/env -S node --no-warnings
const cp = require('node:child_process');
const child = cp.spawnSync('node', ['-p', 'process.execPath'], {encoding:'utf8'});
if (child.status !== 0) throw new Error(child.stderr || String(child.error));
console.log(JSON.stringify({node:process.execPath, child:child.stdout.trim(), path:process.env.PATH, args:process.argv.slice(2), flags:process.execArgv}));
process.exit(17);
"#).unwrap();
        let bin = tmp.path().join("bin");
        create_bin_shim_with_node(&bin, "cli", &target, BinShimOptions::default(), &runtime)
            .unwrap();
        let path = std::env::join_paths(
            std::iter::once(project_dir)
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/d", "/c"]).arg(bin.join("cli.cmd"));
        let mut powershell = std::process::Command::new("powershell.exe");
        powershell
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(bin.join("cli.ps1"));
        for mut command in [cmd, powershell] {
            let output = command
                .env("PATH", &path)
                .arg("two words")
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(17),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                std::fs::canonicalize(result["node"].as_str().unwrap()).unwrap(),
                std::fs::canonicalize(&runtime).unwrap()
            );
            assert_eq!(
                std::fs::canonicalize(result["child"].as_str().unwrap()).unwrap(),
                std::fs::canonicalize(&project_node).unwrap()
            );
            assert_eq!(result["path"].as_str().unwrap(), path.to_str().unwrap());
            assert_eq!(result["args"], serde_json::json!(["two words"]));
            assert_eq!(result["flags"], serde_json::json!(["--no-warnings"]));
        }
        let resolved = resolve_bin_shim_with_node(&bin.join("cli.cmd"))
            .unwrap()
            .unwrap();
        assert_eq!(resolved.node, Some(runtime));
        assert_eq!(resolved.node_args, ["--no-warnings"]);
    }

    #[cfg(windows)]
    #[test]
    fn bound_node_replaces_legacy_junctions_without_touching_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let legacy = tmp.path().join("legacy");
        let dangling = tmp.path().join("dangling");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::create_dir(&dangling).unwrap();
        std::fs::write(legacy.join("keep"), "untouched").unwrap();
        for (i, path) in win_shim_paths(&bin, "cli").iter().enumerate() {
            junction::create(if i == 1 { &dangling } else { &legacy }, path).unwrap();
        }
        std::fs::remove_dir(&dangling).unwrap();
        let target = tmp.path().join("cli.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        create_bin_shim_with_node(
            &bin,
            "cli",
            &target,
            BinShimOptions::default(),
            &tmp.path().join("node.exe"),
        )
        .unwrap();
        for path in win_shim_paths(&bin, "cli") {
            assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
            assert!(
                std::fs::read_to_string(path)
                    .unwrap()
                    .contains(NODE_SHIM_MARKER)
            );
        }
        assert_eq!(
            std::fs::read_to_string(legacy.join("keep")).unwrap(),
            "untouched"
        );
    }

    #[test]
    fn bound_node_rejects_relative_runtime_before_replacing_existing_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("cli.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("cli"), "existing").unwrap();
        assert!(
            create_bin_shim_with_node(
                &bin,
                "cli",
                &target,
                BinShimOptions::default(),
                Path::new("node")
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(bin.join("cli")).unwrap(),
            "existing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bound_node_leaves_other_interpreters_and_native_bins_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let runtime = tmp.path().join("missing-node");
        let target = tmp.path().join("shell");
        std::fs::write(&target, "#!/bin/sh\nprintf 'shell works'\n").unwrap();
        create_bin_shim_with_node(&bin, "shell", &target, BinShimOptions::default(), &runtime)
            .unwrap();
        let output = std::process::Command::new(bin.join("shell"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"shell works");
        // A copy named like the command: Ubuntu's uutils `echo` refuses to
        // run under a name other than the file it was executed from.
        let native = tmp.path().join("native-echo");
        std::fs::copy("/bin/echo", &native).unwrap();
        create_bin_shim_with_node(
            &bin,
            "native-echo",
            &native,
            BinShimOptions::default(),
            &runtime,
        )
        .unwrap();
        let output = std::process::Command::new(bin.join("native-echo"))
            .arg("native works")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"native works\n");
    }

    #[test]
    fn validate_bin_name_accepts_bare_and_scope() {
        assert!(validate_bin_name("foo").is_ok());
        assert!(validate_bin_name("foo-bar.js").is_ok());
        assert!(validate_bin_name("@scope/foo").is_ok());
    }

    #[test]
    fn validate_bin_name_rejects_traversal_and_separators() {
        for bad in [
            "",
            "..",
            ".",
            "../../../etc/passwd",
            "a/b/c",
            "a\\b",
            "foo\0",
            "/etc/cron.d/evil",
            "\\\\server\\share\\x",
            "C:\\x",
            "@scope/../x",
            "@/foo",
            "scope/foo",
        ] {
            assert!(validate_bin_name(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn validate_bin_target_rejects_shell_metacharacters() {
        for bad in [
            "bin/$(calc).js",
            "bin/$env:USERPROFILE.js",
            "bin/`id`.js",
            "bin/%PATH%.js",
            "bin/foo&bar.js",
            "bin/foo|bar.js",
            "bin/foo;bar.js",
            "bin/foo>bar.js",
            "bin/foo<bar.js",
            "bin/foo\"bar.js",
            "bin/foo'bar.js",
            "bin/foo!bar.js",
        ] {
            assert!(
                validate_bin_target(bad).is_err(),
                "must reject shell metachar payload {bad:?}"
            );
        }
    }

    #[test]
    fn validate_bin_target_rejects_absolute_and_traversal() {
        assert!(validate_bin_target("bin/cli.js").is_ok());
        assert!(validate_bin_target("./cli.js").is_ok());
        for bad in [
            "",
            "/etc/passwd",
            "../../../etc/passwd",
            "bin/../../../etc/passwd",
            "C:/Windows/x",
            "bin\\cli.js",
            "cli\0.js",
        ] {
            assert!(validate_bin_target(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn create_bin_shim_rejects_traversing_name() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join(".bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let target = dir.path().join("cli.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        let err = create_bin_shim(
            &bin_dir,
            "../../../evil",
            &target,
            BinShimOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn detect_interpreter_shebang_env_node() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_shebang_env_with_s_flag() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(
            &script,
            "#!/usr/bin/env -S node --harmony\nconsole.log('hi');\n",
        )
        .unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_shebang_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, "#!/usr/bin/node\nconsole.log('hi');\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_shebang_env_python() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.py");
        std::fs::write(&script, "#!/usr/bin/env python3\nprint('hi')\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("python3".to_string())
        );
    }

    #[test]
    fn detect_interpreter_shebang_with_env_vars() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(
            &script,
            "#!/usr/bin/env NODE_OPTIONS=--max-old-space-size=4096 node\nconsole.log('hi');\n",
        )
        .unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_no_shebang_js() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, "console.log('hi');\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_nonexistent_file_defaults_to_node() {
        assert_eq!(
            detect_bin_launch(Path::new("/nonexistent/file.js")),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_launch_uses_direct_mode_for_no_shebang_native_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("native.exe");
        std::fs::write(&target, b"\x7fELF").unwrap();
        assert_eq!(detect_bin_launch(&target), BinLaunch::Direct);
    }

    #[test]
    fn detect_launch_uses_direct_mode_for_extensionless_native_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("native");
        std::fs::write(&target, b"\xcf\xfa\xed\xfe").unwrap();
        assert_eq!(detect_bin_launch(&target), BinLaunch::Direct);
    }

    #[test]
    fn detect_launch_keeps_extensionless_javascript_on_node() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cli");
        std::fs::write(&target, b"console.log('hi')\n").unwrap();
        assert_eq!(
            detect_bin_launch(&target),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_launch_runs_shebangless_hash_comment_script_with_sh() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("pnpm");
        std::fs::write(&target, b"# placeholder\nexec node \"$0.mjs\" \"$@\"\n").unwrap();
        assert_eq!(
            detect_bin_launch(&target),
            BinLaunch::Interpreter("sh".to_string())
        );
    }

    #[test]
    fn detect_launch_keeps_hash_comment_file_with_unknown_extension_on_node() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cli.custom");
        std::fs::write(&target, b"# comment\n").unwrap();
        assert_eq!(
            detect_bin_launch(&target),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_launch_keeps_unknown_text_extension_on_node() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cli.custom");
        std::fs::write(&target, b"console.log('hi')\n").unwrap();
        assert_eq!(
            detect_bin_launch(&target),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn relative_bin_target_computes_path() {
        let bin_dir = Path::new("/project/node_modules/.bin");
        let target =
            Path::new("/project/node_modules/.aube/is-odd@3.0.1/node_modules/is-odd/cli.js");
        let rel = relative_bin_target(bin_dir, target);
        assert_eq!(rel, "../.aube/is-odd@3.0.1/node_modules/is-odd/cli.js");
    }

    #[cfg(windows)]
    #[test]
    fn relative_bin_target_strips_verbatim_prefix_from_target() {
        // `std::fs::canonicalize` on Windows returns `\\?\C:\…`. If a
        // canonicalized `target` flows in next to a plain-drive
        // `base_dir`, `pathdiff` sees `Disk` vs `VerbatimDisk` prefix
        // components and falls back to the absolute target — which
        // then gets spliced into the `.cmd` shim as
        // `%~dp0\\?\<target>` and surfaces as Node's
        // `Cannot find module '<bin>\?\<target>'`.
        let base = Path::new(r"C:\pkg\bin");
        let target = Path::new(r"\\?\C:\pkg\global-aube\abc\node_modules\p\bin\p.cjs");
        let rel = relative_bin_target(base, target);
        assert_eq!(rel, "../global-aube/abc/node_modules/p/bin/p.cjs");
    }

    #[cfg(windows)]
    #[test]
    fn relative_bin_target_strips_verbatim_prefix_from_base() {
        let base = Path::new(r"\\?\C:\pkg\bin");
        let target = Path::new(r"C:\pkg\global-aube\abc\node_modules\p\bin\p.cjs");
        let rel = relative_bin_target(base, target);
        assert_eq!(rel, "../global-aube/abc/node_modules/p/bin/p.cjs");
    }

    #[cfg(windows)]
    #[test]
    fn relative_bin_target_preserves_unc_share_prefix() {
        // `\\?\UNC\…` identifies a real network share and has no
        // non-verbatim equivalent — strip_verbatim must leave it
        // alone so the shim points at the share, not at a bogus
        // drive-rooted path.
        let base = Path::new(r"\\?\UNC\server\share\pkg\bin");
        let target = Path::new(r"\\?\UNC\server\share\pkg\lib\cli.js");
        let rel = relative_bin_target(base, target);
        assert_eq!(rel, "../lib/cli.js");
    }

    #[cfg(windows)]
    #[test]
    fn normalize_collapses_parent_and_cur_dir() {
        let p = Path::new(r"C:\a\b\.\..\c\d\..\e");
        assert_eq!(normalize_path(p), PathBuf::from(r"C:\a\c\e"));
    }

    #[cfg(windows)]
    #[test]
    fn creates_junction_without_developer_mode() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("marker.txt"), b"hi").unwrap();

        let link = dir.path().join("parent").join("link");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        // Relative target, mimicking how the linker builds them.
        let rel = Path::new("..").join("target");
        create_dir_link(&rel, &link).unwrap();

        assert_eq!(std::fs::read(link.join("marker.txt")).unwrap(), b"hi");
    }

    #[test]
    fn direct_cmd_shim_parser_accepts_only_the_generated_shape() {
        assert_eq!(
            parse_direct_cmd_shim_target("@SETLOCAL\r\n@\"%~dp0\\..\\pkg\\tool.exe\" %*\r\n")
                .as_deref(),
            Some("..\\pkg\\tool.exe")
        );
        assert_eq!(
            parse_direct_cmd_shim_target(
                "@SETLOCAL\r\n@SET NODE_PATH=%~dp0\\..\r\n@\"%~dp0\\t.exe\" %*\r\n"
            )
            .as_deref(),
            Some("t.exe")
        );
        // A literal `%` is written as `%%`; only that form decodes.
        assert_eq!(
            parse_direct_cmd_shim_target("@SETLOCAL\r\n@\"%~dp0\\..\\100%%\\t.exe\" %*\r\n")
                .as_deref(),
            Some("..\\100%\\t.exe")
        );
        assert_eq!(
            parse_direct_cmd_shim_target("@SETLOCAL\r\n@\"%~dp0\\..\\100%\\t.exe\" %*\r\n"),
            None
        );
        assert_eq!(
            parse_direct_cmd_shim_target("@SETLOCAL\r\n@\"%~dp0\\t.exe\" %*\r\necho extra\r\n"),
            None
        );
        assert_eq!(parse_direct_cmd_shim_target("echo hi\r\n"), None);
        assert_eq!(
            parse_direct_cmd_shim_target("@SETLOCAL\r\n@\"%~dp0\\%OS%\\t.exe\" %*\r\n"),
            None
        );
    }

    #[test]
    fn direct_cmd_shim_resolves_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join(".bin/tool.cmd");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::fs::write(&shim, "@SETLOCAL\r\n@\"%~dp0\\..\\pkg\\tool.exe\" %*\r\n").unwrap();
        assert!(resolve_bin_shim(&shim).unwrap().is_none());
        assert_eq!(
            aube_util::path::normalize_lexical(&resolve_direct_bin_shim(&shim).unwrap().unwrap()),
            dir.path().join("pkg/tool.exe")
        );
    }

    #[test]
    fn direct_windows_launcher_needs_a_target_under_an_install_root() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let write_family = |name: &str, rel: &str| {
            let back = rel.replace('/', "\\");
            std::fs::write(
                bin_dir.join(format!("{name}.cmd")),
                format!("@SETLOCAL\r\n@\"%~dp0\\{back}\" %*\r\n"),
            )
            .unwrap();
            std::fs::write(
                bin_dir.join(format!("{name}.ps1")),
                format!("#!/usr/bin/env pwsh\n  & \"$basedir/{rel}\" $args\n"),
            )
            .unwrap();
            std::fs::write(
                bin_dir.join(name),
                format!("#!/bin/sh\nexec \"$basedir/{rel}\" \"$@\"\n"),
            )
            .unwrap();
        };
        write_family("ours", "../.aube/p@1.0.0/node_modules/p/t.exe");
        write_family("foreign", "../../tools/t.exe");
        let roots = normalize_path(&dir.path().join("node_modules/.aube"));

        for file in ["ours", "ours.cmd", "ours.ps1"] {
            assert!(is_generated_windows_launcher(&bin_dir.join(file), &[&roots]).unwrap());
        }
        for file in ["foreign", "foreign.cmd", "foreign.ps1"] {
            assert!(!is_generated_windows_launcher(&bin_dir.join(file), &[&roots]).unwrap());
        }
    }

    #[test]
    fn sibling_launcher_matches_requires_the_generated_shape() {
        let rel = "../.aube/it's@1.0.0/node_modules/it's/cli.js";
        let ps1 = format!(
            "#!/usr/bin/env pwsh\n$ret=0\nif ($MyInvocation.ExpectingInput) {{\n  $input | & \"$basedir/node$exe\" \"$basedir/{rel}\" $args\n}} else {{\n  & \"$basedir/node$exe\" \"$basedir/{rel}\" $args\n}}\n"
        );
        let shebang = "#!/usr/bin/env pwsh";
        let call = ("& ", " $args");
        assert!(sibling_launcher_matches(&ps1, shebang, call, rel));
        assert!(!sibling_launcher_matches(
            &ps1,
            shebang,
            call,
            "../other.js"
        ));

        // Mentioning the path in a comment or variable is not enough.
        let replaced =
            format!("#!/usr/bin/env pwsh\n# was \"$basedir/{rel}\" $args\n$old = '{rel}'\n");
        assert!(!sibling_launcher_matches(&replaced, shebang, call, rel));
        let no_shebang = ps1.replacen("#!/usr/bin/env pwsh\n", "", 1);
        assert!(!sibling_launcher_matches(&no_shebang, shebang, call, rel));

        // Bound-Node launchers carry the target as metadata, so quoting in
        // the script body (a doubled apostrophe) is irrelevant.
        let binding = NodeShimBinding {
            target: rel.to_string(),
            node: PathBuf::from("/usr/bin/node"),
            args: Vec::new(),
        };
        let metadata = hex::encode(serde_json::to_vec(&binding).unwrap());
        let bound = format!(
            "#!/usr/bin/env pwsh\n{NODE_SHIM_MARKER}{metadata}\n$target=Join-Path $basedir 'it''s'\n"
        );
        assert!(sibling_launcher_matches(&bound, shebang, call, rel));
        assert!(!sibling_launcher_matches(
            &bound,
            shebang,
            call,
            "../other.js"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn generated_windows_launcher_recognizes_family_but_not_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        let pkg_dir = dir
            .path()
            .join("node_modules/.aube/tool@1.0.0/node_modules/tool");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\n").unwrap();
        create_bin_shim(&bin_dir, "tool", &script, BinShimOptions::default()).unwrap();
        let roots = normalize_path(&dir.path().join("node_modules"));

        for file in ["tool", "tool.cmd", "tool.ps1"] {
            assert!(is_generated_windows_launcher(&bin_dir.join(file), &[&roots]).unwrap());
        }

        let native = pkg_dir.join("native.exe");
        std::fs::write(&native, b"MZ").unwrap();
        create_bin_shim(&bin_dir, "native", &native, BinShimOptions::default()).unwrap();
        for file in ["native", "native.cmd", "native.ps1"] {
            assert!(is_generated_windows_launcher(&bin_dir.join(file), &[&roots]).unwrap());
        }

        std::fs::write(bin_dir.join("tool.ps1"), "Write-Host 'mine'\n").unwrap();
        assert!(!is_generated_windows_launcher(&bin_dir.join("tool.ps1"), &[&roots]).unwrap());
        std::fs::write(bin_dir.join("other.ps1"), "Write-Host 'mine'\n").unwrap();
        assert!(!is_generated_windows_launcher(&bin_dir.join("other.ps1"), &[&roots]).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn native_launcher_with_a_percent_path_resolves_and_is_recognized() {
        // `verify` reads a native launcher with `resolve_direct_bin_shim`;
        // stale-launcher cleanup asks `is_generated_windows_launcher`.
        let dir = tempfile::tempdir().unwrap();
        let modules = dir.path().join("node_modules");
        let bin_dir = modules.join(".bin");
        let pkg_dir = modules.join("100%dp0%");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let native = pkg_dir.join("tool.exe");
        std::fs::write(&native, b"MZ").unwrap();
        create_bin_shim(&bin_dir, "tool", &native, BinShimOptions::default()).unwrap();

        let resolved = resolve_direct_bin_shim(&bin_dir.join("tool.cmd"))
            .unwrap()
            .unwrap();
        assert_eq!(
            aube_util::path::normalize_lexical(&resolved),
            aube_util::path::normalize_lexical(&native)
        );
        let roots = normalize_path(&modules);
        for file in ["tool", "tool.cmd", "tool.ps1"] {
            assert!(is_generated_windows_launcher(&bin_dir.join(file), &[&roots]).unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn create_bin_shim_writes_three_files() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir
            .path()
            .join("node_modules/.aube/is-odd@3.0.1/node_modules/is-odd");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(&bin_dir, "is-odd", &script, BinShimOptions::default()).unwrap();

        // All three files must exist
        assert!(bin_dir.join("is-odd.cmd").exists());
        assert!(bin_dir.join("is-odd.ps1").exists());
        assert!(bin_dir.join("is-odd").exists());

        // .cmd should reference node and the relative target
        let cmd = std::fs::read_to_string(bin_dir.join("is-odd.cmd")).unwrap();
        assert!(cmd.contains("node.exe"));
        assert!(cmd.contains(".aube"));

        // .ps1 should reference node
        let ps1 = std::fs::read_to_string(bin_dir.join("is-odd.ps1")).unwrap();
        assert!(ps1.contains("node$exe"));

        // extensionless should be a shell script
        let sh = std::fs::read_to_string(bin_dir.join("is-odd")).unwrap();
        assert!(sh.starts_with("#!/bin/sh"));
    }

    #[cfg(windows)]
    #[test]
    fn create_bin_shim_cleans_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('v1');\n").unwrap();

        // First shim
        create_bin_shim(&bin_dir, "mycli", &script, BinShimOptions::default()).unwrap();
        let cmd1 = std::fs::read_to_string(bin_dir.join("mycli.cmd")).unwrap();

        // Update script and re-shim
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('v2');\n").unwrap();
        create_bin_shim(&bin_dir, "mycli", &script, BinShimOptions::default()).unwrap();
        let cmd2 = std::fs::read_to_string(bin_dir.join("mycli.cmd")).unwrap();

        // Content should be the same (same target path), but no error from overwrite
        assert_eq!(cmd1, cmd2);
    }

    #[cfg(windows)]
    #[test]
    fn remove_bin_shim_removes_all_files() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "console.log('hi');\n").unwrap();

        create_bin_shim(&bin_dir, "mycli", &script, BinShimOptions::default()).unwrap();
        assert!(bin_dir.join("mycli.cmd").exists());
        assert!(bin_dir.join("mycli.ps1").exists());
        assert!(bin_dir.join("mycli").exists());

        remove_bin_shim(&bin_dir, "mycli");
        assert!(!bin_dir.join("mycli.cmd").exists());
        assert!(!bin_dir.join("mycli.ps1").exists());
        assert!(!bin_dir.join("mycli").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_bin_shim_creates_symlink_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(&bin_dir, "mycli", &script, BinShimOptions::default()).unwrap();

        let link = bin_dir.join("mycli");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());

        // Target should be executable
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o755, 0o755);
    }

    #[test]
    #[cfg(unix)]
    fn create_bin_shim_creates_parent_for_scoped_bin_name() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir.path().join(
            "node_modules/.aube/config-inspector@1.4.2/node_modules/@eslint/config-inspector",
        );
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("bin.mjs");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "@eslint/config-inspector",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let shim_path = bin_dir.join("@eslint/config-inspector");
        assert!(shim_path.exists());
        let content = std::fs::read_to_string(shim_path).unwrap();
        let rel = parse_posix_shim_target(&content).expect("shim should carry its marker");
        assert_eq!(
            rel,
            "../../.aube/config-inspector@1.4.2/node_modules/@eslint/config-inspector/bin.mjs",
        );
        assert!(content.contains("export NODE_PATH=\"$basedir/../..\""));
    }

    #[test]
    fn remove_bin_shim_removes_empty_scoped_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "@scope/mycli",
            &script,
            BinShimOptions {
                extend_node_path: false,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();
        assert!(bin_dir.join("@scope").exists());

        remove_bin_shim(&bin_dir, "@scope/mycli");
        assert!(!bin_dir.join("@scope/mycli").exists());
        assert!(!bin_dir.join("@scope").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_bin_shim_writes_posix_shim_when_symlink_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: false,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let path = bin_dir.join("mycli");
        // Must be a regular file, not a symlink.
        let meta = path.symlink_metadata().unwrap();
        assert!(!meta.file_type().is_symlink());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("#!/bin/sh"));
        assert!(content.contains("exec \"$basedir/node\""));
        // Marker comment has to land in the shim so `parse_posix_shim_target`
        // can round-trip the target on uninstall.
        assert!(content.contains(POSIX_SHIM_MARKER_PREFIX));
        // NODE_PATH should NOT be exported when extend_node_path=false.
        assert!(!content.contains("NODE_PATH"));
        // Must be marked executable.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[cfg(unix)]
    #[test]
    fn posix_shim_executes_target_through_external_symlink_chain() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        let pkg_dir = dir.path().join("node_modules/pkg/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let target = pkg_dir.join("tool");
        std::fs::write(&target, "#!/bin/sh\necho shim-target\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "tool",
            &target,
            BinShimOptions {
                extend_node_path: false,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let absolute_hop = dir.path().join("absolute-hop");
        symlink(bin_dir.join("tool"), &absolute_hop).unwrap();
        let path_dir = dir.path().join("local/bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        let relative_hop = path_dir.join("tool");
        symlink("../../absolute-hop", &relative_hop).unwrap();

        let output = std::process::Command::new(&relative_hop).output().unwrap();
        assert!(
            output.status.success(),
            "shim failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "shim-target\n");
    }

    #[cfg(unix)]
    #[test]
    fn posix_shim_executes_non_script_target_replaced_after_linking() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let target = pkg_dir.join("native.exe");
        std::fs::write(&target, "postinstall has not run yet\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "native",
            &target,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let shim = bin_dir.join("native");
        let content = std::fs::read_to_string(&shim).unwrap();
        assert!(content.contains("exec \"$basedir/../../pkg/native.exe\" \"$@\""));
        assert!(!content.contains("exec node"));

        std::fs::write(&target, "#!/bin/sh\nprintf 'native-%s\\n' \"$1\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();

        let output = std::process::Command::new(&shim)
            .arg("ok")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"native-ok\n");
    }

    #[cfg(unix)]
    #[test]
    fn parse_posix_shim_target_round_trips_generator_output() {
        // The parser and generator live together so this loop-back
        // guards the format contract end-to-end: anything that
        // changes the marker on one side breaks this test.
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir
            .path()
            .join("node_modules/.aube/semver@1.0.0/node_modules/semver");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("bin/semver.js");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "#!/usr/bin/env node\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "semver",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let content = std::fs::read_to_string(bin_dir.join("semver")).unwrap();
        let rel = parse_posix_shim_target(&content).expect("shim should carry its marker");
        assert_eq!(
            rel,
            "../.aube/semver@1.0.0/node_modules/semver/bin/semver.js",
        );
    }

    #[test]
    fn parse_posix_shim_target_rejects_foreign_scripts() {
        // Arbitrary shell content without our marker must not match —
        // otherwise `unlink_bins` would start removing bins owned by
        // other tooling.
        assert!(parse_posix_shim_target("#!/bin/sh\necho hi\n").is_none());
        // A stray `exec` line with `$basedir/...` isn't enough: the
        // dedicated marker is the only anchor.
        assert!(
            parse_posix_shim_target("#!/bin/sh\nexec node \"$basedir/../pkg/cli.js\" \"$@\"\n",)
                .is_none()
        );
    }

    #[test]
    fn resolve_bin_shim_rejects_oversized_and_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = dir.path().join("oversized");
        std::fs::write(&oversized, vec![b'x'; MAX_BIN_SHIM_BYTES as usize + 1]).unwrap();
        assert_eq!(resolve_bin_shim(&oversized).unwrap(), None);

        let foreign = dir.path().join("foreign.cmd");
        std::fs::write(
            &foreign,
            "@SETLOCAL\r\n\
             @IF EXIST \"%~dp0\\node.exe\" (\r\n\
             \x20 \"%~dp0\\node.exe\" \"%~dp0\\payload.exe\" %*\r\n\
             ) ELSE (\r\n\
             \x20 @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
             \x20 node \"%~dp0\\payload.exe\" %*\r\n\
             )\r\n\
             @ECHO foreign behavior\r\n",
        )
        .unwrap();
        assert_eq!(resolve_bin_shim(&foreign).unwrap(), None);

        let malformed_env = dir.path().join("malformed-env");
        std::fs::write(
            &malformed_env,
            "#!/bin/sh\n\
             # aube-bin-shim v1 target=pkg/tool\n\
             export NODE_PATH=\"not-basedir-relative\"\n",
        )
        .unwrap();
        assert_eq!(resolve_bin_shim(&malformed_env).unwrap(), None);

        let windows_env = dir.path().join("windows-env");
        std::fs::write(
            &windows_env,
            "#!/bin/sh\n\
             # aube-bin-shim v1 target=pkg/tool\n\
             export NODE_PATH=\"$basedir/..;$basedir/../.aube/node_modules\"\n",
        )
        .unwrap();
        assert_eq!(resolve_bin_shim(&windows_env).unwrap(), None);
    }

    #[test]
    fn resolve_bin_shim_decodes_cmd_target_and_multi_entry_node_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let shim = bin_dir.join("tool.cmd");
        std::fs::write(
            &shim,
            "@SETLOCAL\r\n\
             @SET NODE_PATH=%~dp0..;%~dp0..\\.aube\\node_modules\r\n\
             @IF EXIST \"%~dp0\\node.exe\" (\r\n\
             \x20 \"%~dp0\\node.exe\" \"%~dp0\\..\\pkg\\tool.exe\" %*\r\n\
             ) ELSE (\r\n\
             \x20 @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
             \x20 node \"%~dp0\\..\\pkg\\tool.exe\" %*\r\n\
             )\r\n",
        )
        .unwrap();

        let resolved = resolve_bin_shim(&shim).unwrap().unwrap();
        assert_eq!(
            resolved.target,
            dir.path().join("node_modules/pkg/tool.exe")
        );
        assert_eq!(
            resolved.node_path,
            Some(
                std::env::join_paths([
                    dir.path().join("node_modules"),
                    dir.path()
                        .join("node_modules")
                        .join(".aube")
                        .join("node_modules"),
                ])
                .unwrap()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_bin_shim_injects_node_path_in_posix_shim() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let content = std::fs::read_to_string(bin_dir.join("mycli")).unwrap();
        assert!(content.contains("export NODE_PATH=\"$basedir/..\""));
    }

    #[cfg(unix)]
    #[test]
    fn create_bin_shim_appends_hidden_modules_to_node_path() {
        // The regression this guards: without the hidden-modules entry,
        // tools like `astro check` invoked from a shimmed bin can't see
        // auto-installed peers (e.g. `typescript`) that aube hoists to
        // `<project>/node_modules/.aube/node_modules/`. The single
        // `$basedir/..` entry only covers the top-level `node_modules/`,
        // which holds direct deps but never transitives.
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let hidden = dir.path().join("node_modules/.aube/node_modules");
        std::fs::create_dir_all(&hidden).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: Some(hidden.as_path()),
            },
        )
        .unwrap();

        let content = std::fs::read_to_string(bin_dir.join("mycli")).unwrap();
        assert!(
            content.contains("export NODE_PATH=\"$basedir/..:$basedir/../.aube/node_modules\""),
            "expected two-entry NODE_PATH, got:\n{content}"
        );
        let resolved = resolve_bin_shim(&bin_dir.join("mycli")).unwrap().unwrap();
        assert_eq!(resolved.target, script);
        assert_eq!(
            resolved.node_path,
            Some(std::env::join_paths([dir.path().join("node_modules"), hidden]).unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_bin_shim_ignores_node_path_for_symlink() {
        // extend_node_path is meaningless when the output is a bare
        // symlink — no file to inject an env export into. The symlink
        // still gets created, and the test only confirms that the
        // Some(true) / None paths behave identically.
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: None,
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let link = bin_dir.join("mycli");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(windows)]
    #[test]
    fn create_bin_shim_injects_node_path_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\nconsole.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: None,
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let cmd = std::fs::read_to_string(bin_dir.join("mycli.cmd")).unwrap();
        assert!(cmd.contains("@SET NODE_PATH=%dp0%.."));
        let ps1 = std::fs::read_to_string(bin_dir.join("mycli.ps1")).unwrap();
        assert!(ps1.contains("$env:NODE_PATH=\"$basedir/..\""));
        let sh = std::fs::read_to_string(bin_dir.join("mycli")).unwrap();
        assert!(sh.contains("export NODE_PATH=\"$basedir/..\""));
    }

    #[cfg(windows)]
    #[test]
    fn create_bin_shim_appends_hidden_modules_on_windows_uses_semicolon() {
        // Regression: Node.js on Windows splits NODE_PATH on `;`
        // (`path.delimiter`) regardless of which shell launched it.
        // The ps1 / .sh wrappers use forward-slash paths but must
        // still join with `;`, or Node treats the multi-entry value
        // as one invalid path and drops the hidden-modules entry.
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let hidden = dir.path().join("node_modules/.aube/node_modules");
        std::fs::create_dir_all(&hidden).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "#!/usr/bin/env node\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: None,
                hidden_modules_dir: Some(hidden.as_path()),
            },
        )
        .unwrap();

        let cmd = std::fs::read_to_string(bin_dir.join("mycli.cmd")).unwrap();
        assert!(
            cmd.contains("@SET NODE_PATH=%dp0%..;%dp0%..\\.aube\\node_modules"),
            "cmd shim should join with `;` and use backslashes:\n{cmd}"
        );
        let ps1 = std::fs::read_to_string(bin_dir.join("mycli.ps1")).unwrap();
        assert!(
            ps1.contains("$env:NODE_PATH=\"$basedir/..;$basedir/../.aube/node_modules\""),
            "ps1 shim should join with `;` even though paths use `/`:\n{ps1}"
        );
        let sh = std::fs::read_to_string(bin_dir.join("mycli")).unwrap();
        assert!(
            sh.contains("export NODE_PATH=\"$basedir/..;$basedir/../.aube/node_modules\""),
            "windows .sh shim must use `;` so Node parses both entries:\n{sh}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn create_bin_shim_omits_node_path_when_false() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let script = pkg_dir.join("cli.js");
        std::fs::write(&script, "console.log('hi');\n").unwrap();

        create_bin_shim(
            &bin_dir,
            "mycli",
            &script,
            BinShimOptions {
                extend_node_path: false,
                prefer_symlinked_executables: None,
                hidden_modules_dir: None,
            },
        )
        .unwrap();

        let cmd = std::fs::read_to_string(bin_dir.join("mycli.cmd")).unwrap();
        assert!(!cmd.contains("NODE_PATH"));
    }

    // ---------------------------------------------------------------
    // Shebang sanitization (defense against shim-injection RCE).
    //
    // `detect_bin_launch` feeds `prog` verbatim into the cmd / ps1 /
    // sh shim templates via `format!`. An attacker-published bin
    // script whose shebang carries cmd.exe metacharacters would break
    // out of the quoted path in the generated `.cmd` and execute
    // arbitrary commands on every shim invocation. `is_safe_prog`
    // must block every such case and fall through to the
    // extension-based default.
    // ---------------------------------------------------------------

    #[test]
    fn is_safe_prog_accepts_real_world_interpreters() {
        assert!(is_safe_prog("node"));
        assert!(is_safe_prog("bash"));
        assert!(is_safe_prog("sh"));
        assert!(is_safe_prog("python3"));
        assert!(is_safe_prog("python3.11"));
        assert!(is_safe_prog("ruby"));
        assert!(is_safe_prog("deno"));
        assert!(is_safe_prog("bun"));
        assert!(is_safe_prog("node18"));
        assert!(is_safe_prog("node-18"));
        assert!(is_safe_prog("pwsh"));
        assert!(is_safe_prog("c++"));
        assert!(is_safe_prog("ocaml-ng"));
        assert!(is_safe_prog("tsx_dev"));
    }

    #[test]
    fn is_safe_prog_rejects_cmd_metachars() {
        assert!(!is_safe_prog("node\"&calc&\""));
        assert!(!is_safe_prog("node&calc"));
        assert!(!is_safe_prog("node|evil"));
        assert!(!is_safe_prog("node>out"));
        assert!(!is_safe_prog("node<in"));
        assert!(!is_safe_prog("node^x"));
        assert!(!is_safe_prog("node%PATH%"));
        assert!(!is_safe_prog("a b"));
        assert!(!is_safe_prog("node;rm"));
        assert!(!is_safe_prog("node`evil`"));
        assert!(!is_safe_prog("node$(evil)"));
        assert!(!is_safe_prog("node\\evil"));
        assert!(!is_safe_prog("node/evil"));
        assert!(!is_safe_prog("node'evil'"));
    }

    #[test]
    fn is_safe_prog_rejects_non_ascii() {
        // Non-ASCII Unicode identifiers are valid in some systems but
        // never appear in legitimate shebangs and are a signal of an
        // attack attempting to smuggle lookalike glyphs past naive
        // string compares. Reject on principle.
        assert!(!is_safe_prog("ｎode"));
        assert!(!is_safe_prog("node\u{00a0}"));
        assert!(!is_safe_prog("nöde"));
    }

    #[test]
    fn is_safe_prog_rejects_control_chars() {
        assert!(!is_safe_prog("node\0"));
        assert!(!is_safe_prog("node\n"));
        assert!(!is_safe_prog("node\r"));
        assert!(!is_safe_prog("node\t"));
    }

    #[test]
    fn is_safe_prog_rejects_empty_and_oversize() {
        assert!(!is_safe_prog(""));
        let oversize = "a".repeat(65);
        assert!(!is_safe_prog(&oversize));
        let at_limit = "a".repeat(64);
        assert!(is_safe_prog(&at_limit));
    }

    #[test]
    fn is_safe_prog_rejects_non_alphanumeric_leading_char() {
        // No real interpreter name starts with `-`, `.`, `_`, or
        // `+`, and a leading `-` would make the resulting shim
        // resemble a CLI flag. Reject these even though the same
        // characters are fine in the interior.
        assert!(!is_safe_prog("-node"));
        assert!(!is_safe_prog(".node"));
        assert!(!is_safe_prog("_node"));
        assert!(!is_safe_prog("+node"));
        // Interior punctuation still allowed.
        assert!(is_safe_prog("python3.11"));
        assert!(is_safe_prog("node-18"));
        assert!(is_safe_prog("tsx_dev"));
        assert!(is_safe_prog("c++"));
    }

    #[test]
    fn detect_interpreter_absolute_path_with_cmd_injection_falls_back() {
        // The classic payload. Without sanitization the generated
        // .cmd shim would contain `"%~dp0\node"&calc&".exe"` which
        // cmd.exe parses as an `&calc&` command sequence.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, b"#!/usr/bin/node\"&calc&\"\nbody\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_env_style_with_cmd_injection_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, b"#!/usr/bin/env \"node&calc&\"\nbody\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_env_flags_with_cmd_injection_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        std::fs::write(&script, b"#!/usr/bin/env \"x&calc.exe&\"\nbody\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    #[test]
    fn detect_interpreter_fallback_uses_extension() {
        // Unsafe shebang plus a `.sh` extension falls back to `sh`,
        // not `node`, because the extension-based default is chosen
        // after the sanitization rejection.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.sh");
        std::fs::write(&script, b"#!/usr/bin/env \"bash&evil&\"\nbody\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("sh".to_string())
        );
    }

    #[test]
    fn detect_interpreter_valid_dotted_version_passes() {
        // Legitimate case: `python3.11` must still work.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.py");
        std::fs::write(&script, b"#!/usr/bin/env python3.11\n").unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("python3.11".to_string())
        );
    }

    #[test]
    fn detect_interpreter_long_prog_rejected_falls_back() {
        // Anything past 64 chars falls back. No legitimate
        // interpreter name approaches this length.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cli.js");
        let long = "a".repeat(128);
        let shebang = format!("#!/usr/bin/env {long}\nbody\n");
        std::fs::write(&script, shebang.as_bytes()).unwrap();
        assert_eq!(
            detect_bin_launch(&script),
            BinLaunch::Interpreter("node".to_string())
        );
    }

    // ---------------------------------------------------------------
    // Production safety net. Even if a future caller hands an unsafe
    // string straight to a shim generator without going through
    // `detect_bin_launch`, `safe_prog` must substitute a harmless
    // default rather than splice attacker bytes into the template.
    // Runs in both debug and release, unlike `debug_assert!`.
    // ---------------------------------------------------------------

    #[test]
    fn current_format_cmd_shims_decode_like_legacy_ones() {
        let direct = format!(
            "{CMD_SHIM_PROLOGUE}@SETLOCAL\r\n@CALL :find_dp0\r\n@SET NODE_PATH=%dp0%..\r\n@\"%dp0%\\..\\pkg\\tool.exe\" %*\r\n"
        );
        assert_eq!(
            normalize_cmd_shim(&direct),
            "@SETLOCAL\r\n@SET NODE_PATH=%~dp0..\r\n@\"%~dp0\\..\\pkg\\tool.exe\" %*\r\n"
        );
        assert_eq!(
            parse_direct_cmd_shim_target(&normalize_cmd_shim(&direct)).as_deref(),
            Some("..\\pkg\\tool.exe")
        );
        let interp = format!(
            "{CMD_SHIM_PROLOGUE}@SETLOCAL\r\n@CALL :find_dp0\r\n@IF EXIST \"%dp0%\\node.exe\" (\r\n  \"%dp0%\\node.exe\" \"%dp0%\\..\\p\\t.js\" %*\r\n) ELSE (\r\n  @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n  node \"%dp0%\\..\\p\\t.js\" %*\r\n)\r\n"
        );
        assert_eq!(
            parse_cmd_shim_target(&normalize_cmd_shim(&interp)),
            Some("..\\p\\t.js")
        );
        let legacy = "@SETLOCAL\r\n@\"%~dp0\\t.exe\" %*\r\n";
        assert_eq!(normalize_cmd_shim(legacy), legacy);
    }

    #[test]
    fn escaped_percent_in_a_direct_target_survives_normalization() {
        let direct = format!(
            "{CMD_SHIM_PROLOGUE}@SETLOCAL\r\n@CALL :find_dp0\r\n@\"%dp0%\\..\\100%%dp0%%\\tool.exe\" %*\r\n"
        );
        assert_eq!(
            normalize_cmd_shim(&direct),
            "@SETLOCAL\r\n@\"%~dp0\\..\\100%%dp0%%\\tool.exe\" %*\r\n"
        );
        assert_eq!(
            parse_direct_cmd_shim_target(&normalize_cmd_shim(&direct)).as_deref(),
            Some("..\\100%dp0%\\tool.exe")
        );
    }

    #[cfg(windows)]
    #[test]
    fn generated_direct_launcher_round_trips_a_percent_target() {
        let target = "..\\100%dp0%\\tool.exe";
        let shim = generate_cmd_shim(&BinLaunch::Direct, target, None);
        assert_eq!(
            parse_direct_cmd_shim_target(&normalize_cmd_shim(&shim)).as_deref(),
            Some(target)
        );
    }

    #[test]
    fn safe_prog_passes_through_valid() {
        assert_eq!(safe_prog("node"), "node");
        assert_eq!(safe_prog("python3.11"), "python3.11");
    }

    #[test]
    fn safe_prog_substitutes_on_unsafe() {
        // The core attack payload the shim templates would otherwise
        // interpolate verbatim. `safe_prog` must never return it.
        assert_eq!(safe_prog("node\"&calc&\""), "node");
        assert_eq!(safe_prog(""), "node");
        assert_eq!(safe_prog("a b"), "node");
        assert_eq!(safe_prog("node\0"), "node");
    }

    #[cfg(windows)]
    #[test]
    fn generate_cmd_shim_never_splices_unsafe_prog() {
        // Direct call bypassing `detect_bin_launch`. The generated
        // batch file must not contain the attacker's payload bytes.
        let shim = generate_cmd_shim(
            &BinLaunch::Interpreter("node\"&calc&\"".to_string()),
            "..\\pkg\\entry.js",
            None,
        );
        assert!(
            !shim.contains("&calc&"),
            "unsafe prog spliced into cmd shim:\n{shim}"
        );
        assert!(
            !shim.contains("\"&"),
            "stray quote-ampersand in cmd shim:\n{shim}"
        );
        // Substituted with the safe default.
        assert!(shim.contains("node.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_shim_runs_when_started_by_quoted_name_from_another_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("a&b").join("bin");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(bin.join("..\\target.cmd"), "@echo shim-target-ran %*\r\n").unwrap();
        std::fs::write(
            bin.join("demo.cmd"),
            generate_cmd_shim(&BinLaunch::Direct, "..\\target.cmd", None),
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/s", "/c"])
            .raw_arg("\"\"demo\" arg\"")
            .current_dir(&elsewhere)
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "shim-target-ran arg"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_direct_shims_execute_the_target_without_node() {
        let cmd = generate_cmd_shim(&BinLaunch::Direct, "..\\pkg\\native.exe", None);
        assert!(cmd.contains("@\"%dp0%\\..\\pkg\\native.exe\" %*"));
        assert!(!cmd.contains("node"));

        let ps1 = generate_ps1_shim(&BinLaunch::Direct, "../pkg/native.exe", None);
        assert!(ps1.contains("& \"$basedir/../pkg/native.exe\" $args"));
        assert!(!ps1.contains("node"));

        let sh = generate_sh_shim(&BinLaunch::Direct, "../pkg/native.exe", None);
        assert!(sh.contains("exec \"$basedir/../pkg/native.exe\" \"$@\""));
        assert!(!sh.contains("node"));
    }

    #[cfg(windows)]
    #[test]
    fn generate_ps1_shim_never_splices_unsafe_prog() {
        let shim = generate_ps1_shim(
            &BinLaunch::Interpreter("bash&rm".to_string()),
            "../pkg/entry.js",
            None,
        );
        assert!(
            !shim.contains("&rm"),
            "unsafe prog spliced into ps1 shim:\n{shim}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn generate_sh_shim_never_splices_unsafe_prog() {
        let shim = generate_sh_shim(
            &BinLaunch::Interpreter("sh;rm".to_string()),
            "../pkg/entry.js",
            None,
        );
        assert!(
            !shim.contains(";rm"),
            "unsafe prog spliced into sh shim:\n{shim}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn generate_posix_shim_never_splices_unsafe_prog() {
        let shim = generate_posix_shim(
            &BinLaunch::Interpreter("sh;rm".to_string()),
            "../pkg/entry.js",
            None,
        );
        assert!(
            !shim.contains(";rm"),
            "unsafe prog spliced into posix shim:\n{shim}"
        );
    }
}

#[cfg(all(test, unix))]
mod shim_integrity_tests {
    use super::*;

    #[test]
    fn a_canonical_path_holding_shell_syntax_is_not_intact() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let hidden = dir.path().join("hidden");
        let intact = |rel: &str| {
            let target = aube_util::path::normalize_lexical(&bin_dir.join(rel));
            let text = generate_posix_shim(&detect_bin_launch(&target), rel, None);
            std::fs::write(bin_dir.join("cmd"), text).unwrap();
            bin_shim_is_intact(&bin_dir, "cmd", &hidden, None)
        };
        assert!(intact("../pkg@1.0.0_(peer)/bin.js"));
        for rel in ["../$(touch PWN)/bin.js", "../`id`/bin.js", "../a\"b/bin.js"] {
            assert!(!intact(rel), "{rel}");
        }
    }
}
