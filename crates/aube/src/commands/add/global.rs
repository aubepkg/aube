use super::spec::{arg_for_manifest_entry, comma_is_part_of_spec};
use super::{AddArgs, run};
use miette::{Context, IntoDiagnostic};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) struct GlobalAddOptions {
    pub(super) allow_build: Vec<String>,
    pub(super) allow_low_downloads: bool,
    pub(super) dangerously_allow_all_builds: bool,
    pub(super) deny_build: Vec<String>,
    pub(super) lockfile: crate::cli_args::LockfileArgs,
    pub(super) network: crate::cli_args::NetworkArgs,
    pub(super) virtual_store: crate::cli_args::VirtualStoreArgs,
}

/// `aube add -g <pkg>...` — install into isolated global install dirs
/// and symlink the resulting binaries into the global bin dir.
///
/// Matches pnpm: each space-separated argument gets its own install, and
/// comma-separated packages (`a,b`) share one, so they are replaced and
/// removed together. Arguments are installed in order; a failure stops
/// the command and leaves the earlier installs in place.
pub(super) async fn run_global(
    packages: &[String],
    options: GlobalAddOptions,
) -> miette::Result<()> {
    use crate::commands::global;

    let groups = split_install_groups(packages)?;
    let mut layout = global::GlobalLayout::resolve()?;
    let mut outcome = Outcome::default();
    let mut result = Ok(());
    for group in &groups {
        result = install_group(group, options.clone(), &mut layout, &mut outcome).await;
        if result.is_err() {
            break;
        }
    }

    // Reported after the loop, even when a later group failed: whatever
    // was replaced before the failure is already gone.
    if !outcome.dropped.is_empty() {
        let names: Vec<&str> = outcome.dropped.keys().map(String::as_str).collect();
        let specs: Vec<String> = outcome
            .dropped
            .iter()
            .map(|(alias, spec)| quote_if_needed(arg_for_manifest_entry(alias, spec)))
            .collect();
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_GLOBAL_GROUP_MEMBERS_REMOVED,
            "removed global {}, which shared an install with a package you re-added. \
             To reinstall, run `{} {}`",
            names.join(", "),
            aube_util::cmd("add -g"),
            specs.join(" ")
        );
    }
    if outcome.linked > 0 {
        eprintln!(
            "Linked {} into {}",
            pluralizer::pluralize("bin", outcome.linked as isize, true),
            layout.bin_dir.display()
        );
        // Linking a bin into a directory that isn't on `$PATH` produces a
        // successful install whose command is not found — the symptom the
        // user reports is "aube add -g did nothing". Say so here instead.
        global::warn_if_bin_dir_not_on_path(&layout.bin_dir);
    }
    result
}

/// Quote an argument for a command the user is told to copy, leaving
/// ordinary `name@version` arguments bare.
fn quote_if_needed(arg: String) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "@/:._+-".contains(c))
    {
        arg
    } else {
        aube_scripts::shell_quote_arg(&arg)
    }
}

#[derive(Default)]
struct Outcome {
    /// Number of bins linked across every group.
    linked: usize,
    /// Alias -> specifier for packages that were removed along with a
    /// replaced install and that this command did not install again.
    dropped: BTreeMap<String, String>,
}

/// Turn the `add -g` arguments into install groups: one per argument,
/// with commas bundling several packages into the same group. Once a
/// comma belongs to a path, URL, or git ref, the rest of the argument is
/// that one spec.
fn split_install_groups(packages: &[String]) -> miette::Result<Vec<Vec<String>>> {
    packages
        .iter()
        .map(|arg| {
            let mut parts = Vec::new();
            let mut rest = arg.trim_start();
            while !comma_is_part_of_spec(rest)
                && let Some((head, tail)) = rest.split_once(',')
            {
                parts.push(head);
                rest = tail.trim_start();
            }
            parts.push(rest);
            let group: Vec<String> = parts
                .into_iter()
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect();
            if group.is_empty() {
                return Err(miette::miette!(
                    code = aube_codes::errors::ERR_AUBE_INVALID_PACKAGE_NAME,
                    "no package name in `{arg}`"
                ));
            }
            if let Some(flag) = group.iter().find(|part| part.starts_with('-')) {
                return Err(miette::miette!(
                    code = aube_codes::errors::ERR_AUBE_INVALID_PACKAGE_NAME,
                    "`{flag}` in `{arg}` is not a package name"
                ));
            }
            Ok(group)
        })
        .collect()
}

/// Install one group into a fresh dir under `<pkg_dir>/<pid>-<ts>`: write
/// a minimal `package.json` so the normal install pipeline has something
/// to resolve against, chdir into it, and re-enter `run` with the local
/// flow. After the install lands, link each bin into `<bin_dir>`.
///
/// The freshly-created install dir is cleaned up if *any* step after
/// creation fails — inner install, manifest re-read, hash pointer, or
/// bin linking. Without this guard every failed `add -g` would leak a
/// subdir that `scan_packages` ignores (no hash symlink) but disk space
/// keeps.
async fn install_group(
    packages: &[String],
    options: GlobalAddOptions,
    layout: &mut crate::commands::global::GlobalLayout,
    outcome: &mut Outcome,
) -> miette::Result<()> {
    use crate::commands::global;

    let install_dir_raw = global::create_install_dir(&layout.pkg_dir)?;

    // Canonicalize both the install dir and the layout's pkg dir so the
    // comparisons downstream (`find_package`, `remove_package`) see the
    // same form regardless of filesystem-level symlinks. On macOS the
    // default temp dir `/var/folders/...` is itself a symlink to
    // `/private/var/folders/...`, and `scan_packages` always canonicalizes
    // the hash-symlink targets — so without normalizing our side the
    // `!=` / `starts_with` checks all come out wrong and we either leak
    // orphan install dirs or leave duplicate hash pointers behind.
    // Use `dirs::canonicalize` (not `std::fs::canonicalize`) so the
    // result on Windows is a plain drive path, not the `\\?\C:\…`
    // verbatim form. `link_bin_entries` later concatenates this dir
    // into the relative bin-shim target via `%~dp0\{rel}`; a verbatim
    // prefix in `{rel}` produces a path neither `cmd.exe` nor Node can
    // resolve and surfaces as `Cannot find module '<bin>\?\<target>'`.
    let install_dir = crate::dirs::canonicalize(&install_dir_raw)
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "failed to canonicalize install dir {}",
                install_dir_raw.display()
            )
        })?;
    if let Ok(canon) = crate::dirs::canonicalize(&layout.pkg_dir) {
        layout.pkg_dir = canon;
    }

    // Everything from here until the final `Ok(())` must run under a
    // cleanup guard so a mid-flight failure doesn't leave an orphan dir
    // or a dangling hash pointer under the global pkg dir. We snapshot
    // the pkg dir's existing hash pointers before running, then on
    // error remove any new pointers that appeared plus the install dir.
    let before: std::collections::HashSet<std::path::PathBuf> = std::fs::read_dir(&layout.pkg_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_symlink()).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    let result = run_global_inner(packages, options, layout, outcome, &install_dir).await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&install_dir);
        if let Ok(entries) = std::fs::read_dir(&layout.pkg_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if before.contains(&path) {
                    continue;
                }
                // Only unlink pointers that resolved to our install dir —
                // don't touch pointers for other live global installs.
                // Use `dirs::canonicalize` so the equality check against
                // `install_dir` (also stripped of any Windows `\\?\`
                // verbatim prefix) actually matches.
                if let Ok(target) = crate::dirs::canonicalize(&path)
                    && target == install_dir
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    result
}

async fn run_global_inner(
    packages: &[String],
    options: GlobalAddOptions,
    layout: &crate::commands::global::GlobalLayout,
    outcome: &mut Outcome,
    install_dir: &std::path::Path,
) -> miette::Result<()> {
    use crate::commands::global;
    let GlobalAddOptions {
        allow_build,
        allow_low_downloads,
        dangerously_allow_all_builds,
        deny_build,
        lockfile,
        network,
        virtual_store,
    } = options;

    // Seed a minimal package.json so the resolver has a project to work
    // against. We never persist metadata beyond this; the install dir is
    // throwaway and lives only to host `node_modules/`.
    let seed = serde_json::json!({
        "name": "aube-global",
        "version": "0.0.0",
        "private": true,
    });
    let seed_str = serde_json::to_string_pretty(&seed)
        .into_diagnostic()
        .wrap_err("failed to serialize seed package.json")?;
    aube_util::fs_atomic::atomic_write(
        &install_dir.join("package.json"),
        format!("{seed_str}\n").as_bytes(),
    )
    .into_diagnostic()
    .wrap_err("failed to write seed package.json")?;

    // Retarget both the process and logical cwd so the whole install
    // pipeline targets the fresh directory.
    crate::commands::retarget_cwd(install_dir)?;

    // Build registry map before the inner `run` takes its own view of
    // the config — we need it for the cache key hash.
    let npm_config = aube_registry::config::NpmConfig::load(install_dir);
    let mut registries: BTreeMap<String, String> = BTreeMap::new();
    registries.insert("default".to_string(), npm_config.registry.clone());
    for (scope, url) in &npm_config.scoped_registries {
        registries.insert(scope.clone(), url.clone());
    }

    // Re-enter the local add path inside the throwaway project. Global
    // installs pin the exact resolved version — matches pnpm's
    // `pnpm add -g` behavior (no `^` in the synthetic manifest) and
    // keeps the cache key stable across re-adds.
    let inner = AddArgs {
        packages: packages.to_vec(),
        save_dev: false,
        save_exact: true,
        global: false,
        save_optional: false,
        ignore_scripts: false,
        no_save: false,
        save_peer: false,
        save_workspace_protocol: false,
        no_save_workspace_protocol: false,
        // The throwaway install dir is never a workspace root, but
        // `run_global_inner` is the one place in aube that chdirs
        // after startup — if a future refactor reads `dirs::cwd()`
        // before command dispatch the synthetic `AddArgs` could end
        // up being evaluated against the *caller's* cwd. Opting out
        // of the check here keeps `aube add -g` robust against that
        // regression without relying on the chdir-ordering invariant.
        ignore_workspace_root_check: true,
        workspace: false,
        save_catalog: false,
        save_catalog_name: None,
        // Forward `--allow-build=<pkg>` flags from the outer invocation:
        // the inner `run()` writes them to the throwaway install dir's
        // `package.json#aube.allowBuilds` (no workspace yaml exists
        // there) before lifecycle scripts run, matching pnpm's
        // `pnpm add -g --allow-build=<pkg>` behavior. Without this the
        // outer flag is silently dropped — under `strictDepBuilds=true`
        // the install then errors with "must be reviewed before
        // install" even when the user explicitly approved the dep
        // (see Discussion #617).
        allow_build,
        dangerously_allow_all_builds,
        // Same contract as `allow_build`, but force-denies matching
        // packages so global installs can satisfy `strictDepBuilds=true`
        // while keeping selected lifecycle scripts skipped.
        deny_build,
        // The synthetic inner `run()` is the one that actually fires
        // the supply-chain gate (`add` only checks once, in the main
        // path). Forward the outer caller's `--allow-low-downloads`
        // through so `aube add -g --allow-low-downloads <pkg>` skips
        // the prompt as expected.
        allow_low_downloads,
        // Propagate the outer caller's flag groups through so the inner
        // run()'s `install_overrides()` calls reset the global slots to the
        // same values rather than wiping them — `set_registry_override`
        // backs an RwLock that always overwrites, unlike the OnceLock
        // siblings, so a `Default` here would silently drop `--registry`.
        lockfile,
        network,
        virtual_store,
    };
    Box::pin(run(
        inner,
        aube_workspace::selector::EffectiveFilter::default(),
    ))
    .await?;

    // Re-read the install dir's package.json to get the resolved alias
    // list. Anything in `dependencies` at this point was added by the
    // inner run; we stamp a hash pointer on that set.
    let manifest_raw = std::fs::read_to_string(install_dir.join("package.json"))
        .into_diagnostic()
        .wrap_err("failed to re-read install dir package.json")?;
    let manifest_json: serde_json::Value = serde_json::from_str(&manifest_raw)
        .into_diagnostic()
        .wrap_err("failed to parse install dir package.json")?;
    let aliases: Vec<String> = manifest_json
        .get("dependencies")
        .and_then(|d| d.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    // Commit the new install *before* tearing down any prior ones. If
    // the hash pointer or bin-link step fails, the outer cleanup guard
    // still wipes the new install dir, but the user's previous global
    // install is untouched — they're never left without a working copy.
    // Capture every prior install whose pointer (or aliases) overlaps
    // the new one *before* we touch the filesystem. We can't scan for
    // priors after the new pointer lands, because the overwrite loses
    // the previous target — `find_package` would return our fresh
    // install instead. Two kinds of prior matter:
    //
    // 1. The install a same-hash pointer used to point at (the caller
    //    re-ran `add -g` with the exact same alias set).
    // 2. Installs that own one of the new aliases under a *different*
    //    hash (alias set grew/shrank).
    let hash = global::cache_key(&aliases, &registries);
    let hash_ptr = global::hash_link(&layout.pkg_dir, &hash);
    let mut priors: Vec<global::GlobalPackageInfo> = Vec::new();
    // `dirs::canonicalize` for the same Windows-prefix reason as above —
    // we compare against `install_dir`, which is itself stripped.
    if let Ok(existing_target) = crate::dirs::canonicalize(&hash_ptr)
        && existing_target != install_dir
    {
        priors.extend(
            global::scan_packages(&layout.pkg_dir)
                .into_iter()
                .filter(|p| p.install_dir == existing_target),
        );
    }
    for alias in &aliases {
        if let Some(existing) = global::find_package(&layout.pkg_dir, alias)
            && existing.install_dir != install_dir
            && existing.hash != hash
            && !priors.iter().any(|p| p.hash == existing.hash)
        {
            priors.push(existing);
        }
    }

    // Commit the new install *before* tearing down the priors. If the
    // hash pointer or bin-link step fails, the outer cleanup guard
    // wipes the new install dir but the priors survive — users never
    // end up with no working copy.
    global::symlink_force(install_dir, &hash_ptr)?;
    // Honor extendNodePath / preferSymlinkedExecutables for global bins too —
    // settings resolved from the user's `.npmrc` via the normal cwd-walking
    // chain starting at the throwaway install dir, which lives under
    // `~/.aube/global/` and will still pick up the user-level `.npmrc`.
    // `hidden_modules_dir = None`: the global install lays packages out
    // at `<install>/node_modules/<name>` (hoisted shape, no `.aube/`
    // store), so the bin's `$basedir/..` already lands the resolver on
    // every transitive — no second NODE_PATH entry needed.
    let shim_opts =
        crate::commands::with_settings_ctx(install_dir, |ctx| aube_linker::BinShimOptions {
            extend_node_path: aube_settings::resolved::extend_node_path(ctx),
            prefer_symlinked_executables: aube_settings::resolved::prefer_symlinked_executables(
                ctx,
            ),
            hidden_modules_dir: None,
        });
    let linked = global::link_bins(install_dir, &layout.bin_dir, &aliases, shim_opts)?;

    // Record what the replaced installs held beyond this group, so the
    // caller can say what disappeared.
    for prior in &priors {
        outcome.dropped.extend(
            global::dependency_specs(&prior.install_dir)
                .into_iter()
                .filter(|(alias, _)| !aliases.contains(alias)),
        );
    }
    for alias in &aliases {
        outcome.dropped.remove(alias);
    }

    // Now safe to drop priors. Errors here are non-fatal — the new
    // install is already live — but we still surface them so the user
    // knows they have leftover state.
    //
    // If a prior shares the new hash, its pointer is already pointing
    // at the *new* install dir (we overwrote it a few lines up). Deleting
    // the pointer in that case would break the live install, so we only
    // wipe the prior's physical dir + bins.
    for prior in &priors {
        let res = if prior.hash == hash {
            let bins = global::bin_names_for(&prior.install_dir, &prior.aliases);
            global::unlink_bins(&prior.install_dir, &layout.bin_dir, &bins);
            std::fs::remove_dir_all(&prior.install_dir)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| {
                    miette::miette!(
                        code = aube_codes::errors::ERR_AUBE_REMOVE_PRIOR_INSTALL_DIR,
                        "failed to remove prior install dir: {e}"
                    )
                })
        } else {
            global::remove_package(prior, layout)
        };
        if let Err(e) = res {
            eprintln!("warning: failed to remove prior global install: {e}");
        }
    }

    outcome.linked += linked.len();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_install_groups;

    fn groups(args: &[&str]) -> Vec<Vec<String>> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        split_install_groups(&args).unwrap()
    }

    #[test]
    fn space_separated_packages_get_their_own_groups() {
        assert_eq!(groups(&["semver", "which"]), [["semver"], ["which"]]);
    }

    #[test]
    fn comma_separated_packages_share_a_group() {
        assert_eq!(
            groups(&["eslint@9,@scope/cli@^1", "semver"]),
            [vec!["eslint@9", "@scope/cli@^1"], vec!["semver"]]
        );
    }

    #[test]
    fn paths_urls_and_git_refs_keep_their_commas() {
        for arg in [
            "./a,b",
            "/tmp/a,b",
            "file:../a,b",
            "alias@file:../a,b",
            "https://example.test/pkg.tgz?x=1,2",
            "tool@/tmp/tool,copy",
            "@scope/tool@./tool,copy",
            "owner/repo#release,hotfix",
            "github:owner/repo#release,a",
            "alias@github:owner/repo#release,a",
            "git@github.com:owner/repo.git#release,a",
        ] {
            assert_eq!(groups(&[arg]), [[arg]]);
        }
    }

    #[test]
    fn git_and_path_specs_can_follow_the_comma() {
        assert_eq!(groups(&["owner/repo,semver"]), [["owner/repo", "semver"]]);
        assert_eq!(groups(&["semver,./local"]), [["semver", "./local"]]);
        assert_eq!(
            groups(&["semver,https://example.test/pkg.tgz?x=1,2"]),
            [["semver", "https://example.test/pkg.tgz?x=1,2"]]
        );
        assert_eq!(
            groups(&["semver, ./local,copy"]),
            [["semver", "./local,copy"]]
        );
        assert_eq!(
            groups(&["semver,which,owner/repo#release,hotfix"]),
            [["semver", "which", "owner/repo#release,hotfix"]]
        );
    }

    #[test]
    fn argument_without_a_package_name_is_rejected() {
        assert!(split_install_groups(&[",".to_string()]).is_err());
        assert!(split_install_groups(&["semver,--foo".to_string()]).is_err());
    }
}
