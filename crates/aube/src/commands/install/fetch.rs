use super::critical_path::is_likely_native_build;
use super::git_prepare::{prepare_scratch_copy, run_git_dep_prepare};
#[cfg(test)]
use super::index_remap::remap_indices_to_contextualized;
use super::index_remap::strip_peer_context_suffix;
use super::lifecycle::run_import_on_blocking;
use super::settings::{
    default_lockfile_network_concurrency, resolve_network_concurrency,
    resolve_strict_store_integrity, resolve_strict_store_pkg_content_check,
    resolve_verify_store_integrity,
};
use crate::commands::{
    packument_cache_dir, resolve_virtual_store_dir, resolve_virtual_store_dir_max_length,
};
use crate::progress::InstallProgress;
use aube_lockfile::dep_path_filename::dep_path_to_filename;
use miette::{Context, IntoDiagnostic, miette};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};

/// A streaming store-index lookup can be deferred to the original serial
/// path, or completed (including a miss) by the batch verifier.
pub(super) enum StreamingIndex {
    Unchecked,
    Checked(Option<aube_store::PackageIndex>),
}

pub(super) struct StreamingFetchQueue {
    rx: tokio::sync::mpsc::Receiver<aube_resolver::ResolvedPackage>,
    ready: std::vec::IntoIter<(aube_resolver::ResolvedPackage, StreamingIndex)>,
}

impl StreamingFetchQueue {
    pub(super) fn new(rx: tokio::sync::mpsc::Receiver<aube_resolver::ResolvedPackage>) -> Self {
        Self {
            rx,
            ready: Vec::new().into_iter(),
        }
    }

    pub(super) async fn next(
        &mut self,
        store: &std::sync::Arc<aube_store::Store>,
        supported: &aube_resolver::SupportedArchitectures,
        allow_lookahead: bool,
    ) -> miette::Result<Option<(aube_resolver::ResolvedPackage, StreamingIndex)>> {
        const MAX_BATCH: usize = 32;

        if let Some(ready) = self.ready.next() {
            return Ok(Some(ready));
        }
        let Some(first) = self.rx.recv().await else {
            return Ok(None);
        };
        // Do not read ahead of a host's provenance verifier. Without one,
        // check the store only for packages already available from the resolver;
        // never wait for a batch to fill before starting network misses.
        if !allow_lookahead {
            return Ok(Some((first, StreamingIndex::Unchecked)));
        }
        let Ok(second) = self.rx.try_recv() else {
            return Ok(Some((first, StreamingIndex::Unchecked)));
        };
        let mut batch = Vec::with_capacity(MAX_BATCH);
        batch.extend([first, second]);
        while batch.len() < MAX_BATCH {
            let Ok(pkg) = self.rx.try_recv() else { break };
            batch.push(pkg);
        }
        self.ready = if batch.iter().any(|pkg| pkg.local_source.is_some()) {
            // Keep local-source imports and their potentially shared store
            // writes ordered with respect to registry cache checks.
            batch
                .into_iter()
                .map(|pkg| (pkg, StreamingIndex::Unchecked))
                .collect::<Vec<_>>()
        } else {
            let store = std::sync::Arc::clone(store);
            let supported = supported.clone();
            tokio::task::spawn_blocking(move || {
                batch
                    .into_par_iter()
                    .map(|pkg| {
                        let index = if aube_resolver::is_supported(
                            &pkg.os, &pkg.cpu, &pkg.libc, &supported,
                        ) {
                            StreamingIndex::Checked(store.load_index_verified(
                                pkg.registry_name(),
                                &pkg.version,
                                pkg.integrity.as_deref(),
                            ))
                        } else {
                            StreamingIndex::Unchecked
                        };
                        (pkg, index)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .into_diagnostic()?
        }
        .into_iter();
        Ok(self.ready.next())
    }
}

/// Materialize a local-source package into the store.
///
/// `Directory` walks the target and hash-imports every file; `Tarball`
/// opens the `.tgz` and reuses the normal tarball importer. `Link`
/// returns `None` because link deps never have a store-backed index —
/// the linker symlinks directly to the target in step 2. `Portal`
/// imports the target package like a directory so its dependency graph
/// is linked, and `Exec` runs the generator into a temp build dir.
#[allow(clippy::too_many_arguments)]
pub(super) async fn import_local_source(
    store: &std::sync::Arc<aube_store::Store>,
    project_root: &std::path::Path,
    local: &aube_lockfile::LocalSource,
    client: Option<&std::sync::Arc<aube_registry::client::RegistryClient>>,
    ignore_scripts: bool,
    git_prepare_depth: u32,
    inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    add_gate: Option<&crate::commands::add_supply_chain::AddGateVerdict>,
    git_shallow_hosts: &[String],
    pkg_name: &str,
    pkg_version: &str,
) -> miette::Result<Option<aube_store::PackageIndex>> {
    // `chain` is appended to per-error messages below so users see
    // *why* a `file:` / `link:` / git / remote-tarball dep was pulled
    // in. Empty when the package isn't in the resolved chain index
    // (e.g. when the install pipeline hasn't seeded one yet for an
    // out-of-band caller).
    let chain = crate::dep_chain::format_chain_for(pkg_name, pkg_version);
    use aube_lockfile::LocalSource;
    match local {
        LocalSource::Link(_) => Ok(None),
        LocalSource::Directory(rel) | LocalSource::Portal(rel) => {
            let abs = project_root.join(rel);
            if !abs.is_dir() {
                return Err(miette!(
                    "local dependency {}: {} is not a directory{chain}",
                    local.specifier(),
                    abs.display()
                ));
            }
            let index = store
                .import_directory(&abs)
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
        LocalSource::Exec(_) => {
            if ignore_scripts {
                return Err(miette!(
                    "{} requires executing its generator, but scripts are disabled{chain}",
                    local.specifier()
                ));
            }
            // The generator is project code a refusal could not take back.
            if let Some(gate) = add_gate {
                gate.wait_cleared().await?;
            }
            let script = aube_resolver::resolve_exec_script_path(local, project_root)
                .map_err(|e| miette!("exec dependency {}: {e}{chain}", local.specifier()))?;
            let temp = tempfile::Builder::new()
                .prefix("aube-exec-")
                .tempdir()
                .into_diagnostic()
                .wrap_err_with(|| format!("create temp dir for {}{chain}", local.specifier()))?;
            let build_dir = temp.path().join("build");
            let temp_dir = temp.path().join("temp");
            std::fs::create_dir_all(&build_dir)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("create exec build dir for {}{chain}", local.specifier())
                })?;
            std::fs::create_dir_all(&temp_dir)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("create exec temp dir for {}{chain}", local.specifier())
                })?;
            let env = serde_json::json!({
                "tempDir": temp_dir,
                "buildDir": build_dir,
                "locator": format!("{pkg_name}@{}", local.specifier()),
            });
            let status = tokio::process::Command::new(crate::runtime::internal_node_program())
                .arg("-e")
                .arg(aube_resolver::YARN_EXEC_WRAPPER)
                .arg(&script)
                .env("AUBE_YARN_EXEC_ENV", env.to_string())
                .current_dir(project_root)
                .status()
                .await
                .map_err(|e| {
                    miette!(
                        "execute {} with Node.js from PATH: {e}{chain}",
                        local.specifier()
                    )
                })?;
            if !status.success() {
                return Err(miette!(
                    "exec dependency {} failed with status {status}{chain}",
                    local.specifier()
                ));
            }
            let index = store.import_directory(&build_dir).map_err(|e| {
                miette!(
                    "failed to import generated {}: {e}{chain}",
                    local.specifier()
                )
            })?;
            Ok(Some(index))
        }
        LocalSource::Tarball(rel) => {
            let abs = project_root.join(rel);
            let bytes = std::fs::read(&abs)
                .into_diagnostic()
                .wrap_err_with(|| format!("read {}{chain}", abs.display()))?;
            let index = store
                .import_tarball(&bytes)
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
        LocalSource::Git(g) => {
            // Materialize the git dep into a commit-keyed cache
            // directory and hardlink-import into the store exactly
            // like a `file:` directory. The resolver already pinned
            // `g.resolved` to a full commit SHA, so we route through
            // the same hosted-tarball-then-clone fallback npm and
            // pnpm use:
            //
            //   1. github / gitlab / bitbucket public reads → a flat
            //      HTTPS tarball over codeload (no `git` binary, no
            //      SSH key required).
            //   2. Anything else, plus codeload errors → shallow
            //      `git clone` over HTTPS (rewritten from the stored
            //      lockfile URL when the host is hosted, so an
            //      `git+ssh://git@github.com/…` lockfile still works
            //      on a host with no SSH key).
            //   3. Non-hosted hosts → unchanged: clone whatever URL
            //      the lockfile recorded, preserving SSH-only setups.
            //
            // Both the codeload extract and the clone share the
            // `(url, commit)` cache so the resolver's earlier call
            // for the same dep doesn't pay the network round-trip
            // twice.
            let url = g.url.clone();
            let resolved = g.resolved.clone();
            let spec = local.specifier();
            let hosted = aube_lockfile::parse_hosted_git(&url);
            let runtime_url = hosted
                .as_ref()
                .map(|h| h.https_url())
                .unwrap_or_else(|| url.clone());
            let codeload_url = hosted.as_ref().and_then(|h| h.tarball_url(&resolved));

            // Cache hit fast path: skip the HTTPS round-trip when the
            // resolver already populated the codeload cache for this
            // (url, commit) pair earlier in the install. Mirrors
            // `git_shallow_clone`'s top-of-function reuse check.
            let mut clone_dir: Option<std::path::PathBuf> =
                if codeload_url.is_some() && g.integrity.is_some() {
                    aube_store::codeload_cache_lookup(&url, &resolved, g.integrity.as_deref())
                        .map(|(dir, _)| dir)
                } else {
                    None
                };
            if clone_dir.is_none()
                && let (Some(c), Some(url_to_fetch)) = (client, codeload_url.as_deref())
            {
                match c.fetch_tarball_bytes(url_to_fetch, false).await {
                    Ok(bytes) => {
                        let bytes_vec = bytes.to_vec();
                        if let Some(pinned) = &g.integrity {
                            aube_store::verify_integrity(&bytes_vec, pinned)
                                .map_err(|e| miette!("{spec}: {e}{chain}"))?;
                        }
                        let integrity = g
                            .integrity
                            .clone()
                            .unwrap_or_else(|| aube_store::sha512_integrity(&bytes_vec));
                        let url_for_extract = url.clone();
                        let resolved_for_extract = resolved.clone();
                        let integrity_for_extract = integrity.clone();
                        match tokio::task::spawn_blocking(move || {
                            aube_store::extract_codeload_tarball(
                                &bytes_vec,
                                &url_for_extract,
                                &resolved_for_extract,
                                Some(&integrity_for_extract),
                            )
                        })
                        .await
                        .map_err(|e| miette!("codeload extract task panicked: {e}"))?
                        {
                            Ok((dir, _sha)) => clone_dir = Some(dir),
                            Err(e) => {
                                tracing::debug!(
                                    %spec,
                                    "codeload extract failed, falling back to git clone: {e}",
                                );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            %spec,
                            url = %aube_util::url::redact_url(url_to_fetch),
                            "codeload fetch failed, falling back to git clone: {e}",
                        );
                    }
                }
            }

            let clone_dir = if let Some(dir) = clone_dir {
                dir
            } else {
                let shallow = aube_store::git_host_in_list(&runtime_url, git_shallow_hosts);
                let url_for_clone = runtime_url.clone();
                let resolved_for_clone = resolved.clone();
                let (dir, _head_sha) = tokio::task::spawn_blocking(move || {
                    aube_store::git_shallow_clone(&url_for_clone, &resolved_for_clone, shallow)
                })
                .await
                .map_err(|e| miette!("git clone task panicked: {e}{chain}"))?
                .map_err(|e| miette!("failed to clone {spec}: {e}{chain}"))?;
                dir
            };

            // `&path:/<sub>` narrows the package root to a
            // subdirectory of the cloned repo (pnpm-compatible).
            // Everything below this line — manifest read, prepare
            // scratch copy, archive build, plain directory import —
            // operates on the subdir rather than the whole clone.
            //
            // Defense in depth against a `..`-laden subpath: the
            // parser already rejects them, but we also canonicalize
            // and assert the result stays under `clone_dir` so a
            // future code path that fills `subpath` from a different
            // source can't bypass the check.
            let pkg_root = match &g.subpath {
                Some(sub) => clone_dir.join(sub),
                None => clone_dir.clone(),
            };
            if !pkg_root.is_dir() {
                return Err(miette!(
                    "git dep {spec}: subpath {} not found in clone{chain}",
                    pkg_root.display()
                ));
            }
            if g.subpath.is_some() {
                let canonical_clone = clone_dir
                    .canonicalize()
                    .into_diagnostic()
                    .wrap_err_with(|| format!("canonicalize clone dir for {spec}{chain}"))?;
                let canonical_pkg = pkg_root
                    .canonicalize()
                    .into_diagnostic()
                    .wrap_err_with(|| format!("canonicalize subpath for {spec}{chain}"))?;
                if !canonical_pkg.starts_with(&canonical_clone) {
                    return Err(miette!(
                        "git dep {spec}: subpath {} escapes clone root {}{chain}",
                        canonical_pkg.display(),
                        canonical_clone.display()
                    ));
                }
            }

            if let Some(index) = prepare_git_checkout(
                store,
                &pkg_root,
                &spec,
                ignore_scripts,
                git_prepare_depth,
                inherited_build_policy,
                add_gate,
                &chain,
            )
            .await?
            {
                return Ok(Some(index));
            }

            let index = store
                .import_directory(&pkg_root)
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
        LocalSource::RemoteTarball(t) => {
            // Remote tarball URL: download once, verify the
            // resolver-pinned integrity, and import like any other
            // .tgz. Reuses the normal tarball importer so the
            // linker sees a plain PackageIndex. No store-level
            // index cache lookup — the canonical key would need to
            // be `(url, integrity)` rather than `(name, version)`
            // and remote tarball deps are rare enough that the
            // redundant walk isn't worth a new cache namespace.
            let client = client.ok_or_else(|| {
                miette!(
                    "internal: import_local_source called without a registry client for {}{chain}",
                    local.specifier()
                )
            })?;
            let bytes = client
                .fetch_tarball_bytes(&t.url, false)
                .await
                .map_err(|e| miette!("failed to fetch {}: {e}{chain}", t.url))?;
            if t.integrity.is_empty() {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_MISSING_INTEGRITY,
                    url = %aube_util::url::redact_url(&t.url),
                    "remote tarball lockfile entry has no integrity field; importing fetched bytes without verification (run `{} --no-frozen-lockfile` to refresh the lockfile)",
                    aube_util::cmd("install"),
                );
            } else {
                aube_store::verify_integrity(&bytes, &t.integrity)
                    .map_err(|e| miette!("{}: {e}{chain}", aube_util::url::redact_url(&t.url)))?;
            }
            // A GitHub / GitLab / Bitbucket commit tarball is a source
            // checkout, so it gets the same `prepare` treatment as a
            // `git` resolution: pnpm and npm build such deps before
            // packing them.
            if t.git_hosted
                && !ignore_scripts
                && let Some(sha) = git_hosted_tarball_commit(&t.url)
            {
                let (url, sha, integrity) = (t.url.clone(), sha, t.integrity.clone());
                let bytes_for_extract = bytes.clone();
                let (checkout, _) = tokio::task::spawn_blocking(move || {
                    aube_store::extract_codeload_tarball(
                        &bytes_for_extract,
                        &url,
                        &sha,
                        (!integrity.is_empty()).then_some(integrity.as_str()),
                    )
                })
                .await
                .map_err(|e| miette!("codeload extract task panicked: {e}{chain}"))?
                .map_err(|e| {
                    miette!(
                        code = aube_codes::errors::ERR_AUBE_TARBALL_EXTRACT,
                        "failed to extract {}: {e}{chain}",
                        local.specifier()
                    )
                })?;
                if let Some(index) = prepare_git_checkout(
                    store,
                    &checkout,
                    &local.specifier(),
                    ignore_scripts,
                    git_prepare_depth,
                    inherited_build_policy,
                    add_gate,
                    &chain,
                )
                .await?
                {
                    return Ok(Some(index));
                }
            }
            let index = store
                .import_tarball(&bytes)
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
    }
}

/// If the cloned repo defines a `prepare` script, treat
/// it as a source checkout that needs to be built before
/// we snapshot it. Matches npm/pnpm: a TypeScript repo
/// installed from git has devDependencies + a `prepare`
/// that compiles `src/` into `dist/`, and consumers
/// expect the built output. We run a nested `aube
/// install` inside the clone, which installs its deps
/// and runs its own root lifecycle hooks (including
/// `prepare`), then `aube pack`'s file-selection logic
/// snapshots exactly what would be published (honors
/// `files`, `.npmignore`, and skips `node_modules`).
///
/// `--ignore-scripts` short-circuits the whole branch:
/// the only reason we'd pay the cost of a nested install
/// is to run `prepare`, so with scripts disabled we fall
/// through to the plain directory import. Matches pnpm,
/// which skips `prepare` for git deps under
/// `--ignore-scripts` as well.
///
/// Returns `None` when there is nothing to prepare (no `prepare`
/// script, or `--ignore-scripts`), so the caller falls back to a plain
/// import of the checkout.
#[allow(clippy::too_many_arguments)]
async fn prepare_git_checkout(
    store: &std::sync::Arc<aube_store::Store>,
    pkg_root: &std::path::Path,
    spec: &str,
    ignore_scripts: bool,
    git_prepare_depth: u32,
    inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    add_gate: Option<&crate::commands::add_supply_chain::AddGateVerdict>,
    chain: &str,
) -> miette::Result<Option<aube_store::PackageIndex>> {
    let needs_prepare = !ignore_scripts
        && aube_manifest::PackageJson::from_path(&pkg_root.join("package.json"))
            .ok()
            .is_some_and(|pj| pj.scripts.contains_key("prepare"));
    if !needs_prepare {
        return Ok(None);
    }
    // `prepare` runs a nested install with lifecycle scripts, which a
    // refusal could not take back, so it waits for `aube add`'s name
    // gate.
    if let Some(gate) = add_gate {
        gate.wait_cleared().await?;
    }
    // Run `prepare` on a private copy of the checkout, not on the
    // shared cache directory. The cache is keyed by (url, commit) and
    // reused across installs; mutating it in place would leave
    // `node_modules/`, `aube-lock.yaml`, and any generated `dist/`
    // behind, so a later `aube install --ignore-scripts` would
    // silently pull those build artifacts into the store. Copying also
    // isolates concurrent installs of the same dep. `ScratchDir`
    // removes the copy on drop, including on the error path.
    let scratch = {
        let (root, spec) = (pkg_root.to_path_buf(), spec.to_string());
        tokio::task::spawn_blocking(move || prepare_scratch_copy(&root, &spec))
            .await
            .map_err(|e| miette!("prepare scratch copy task panicked: {e}{chain}"))??
    };
    run_git_dep_prepare(
        scratch.path(),
        spec,
        ignore_scripts,
        git_prepare_depth,
        inherited_build_policy,
    )
    .await?;
    let index = {
        let (root, store, spec_owned, chain_owned) = (
            scratch.path().to_path_buf(),
            std::sync::Arc::clone(store),
            spec.to_string(),
            chain.to_string(),
        );
        tokio::task::spawn_blocking(move || -> miette::Result<aube_store::PackageIndex> {
            let archive = crate::commands::pack::build_archive(&root).wrap_err_with(|| {
                format!("failed to pack prepared git dep {spec_owned}{chain_owned}")
            })?;
            store
                .import_tarball(&archive.tarball)
                .map_err(|e| miette!("failed to import prepared {spec_owned}: {e}{chain_owned}"))
        })
        .await
        .map_err(|e| miette!("pack and import task panicked: {e}{chain}"))??
    };
    Ok(Some(index))
}

/// The commit a git-hosted tarball URL pins: the whole last segment for
/// GitHub (`.../tar.gz/<sha>`), `<sha>.tar.gz` for Bitbucket, and
/// `<repo>-<sha>.tar.gz` for GitLab.
fn git_hosted_tarball_commit(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let segment = path.rsplit('/').next()?;
    let segment = segment.strip_suffix(".tar.gz").unwrap_or(segment);
    let start = segment.len().checked_sub(40)?;
    let sha = segment.get(start..)?;
    let boundary = start == 0 || segment[..start].ends_with('-');
    (boundary && sha.chars().all(|c| c.is_ascii_hexdigit())).then(|| sha.to_string())
}

/// Fetch tarballs for resolved packages, checking the index cache first.
/// Used by the lockfile path where all packages are known upfront.
/// Exposed to sibling commands so `aube fetch` can reuse the same
/// parallel-download + integrity-check + index-cache pipeline.
pub(in crate::commands) async fn fetch_packages(
    packages: &BTreeMap<String, aube_lockfile::LockedPackage>,
    store: &std::sync::Arc<aube_store::Store>,
    client: std::sync::Arc<aube_registry::client::RegistryClient>,
    progress: Option<&InstallProgress>,
    ignore_scripts: bool,
    git_prepare_depth: u32,
    git_shallow_hosts: Vec<String>,
) -> miette::Result<(BTreeMap<String, aube_store::PackageIndex>, usize, usize)> {
    // Eager-client caller (`aube fetch`): the command only exists to
    // download tarballs, so there's no point deferring construction.
    // No already-linked shortcut because `aube fetch`'s entire job is
    // to verify/populate the global store — it must not be
    // short-circuited by a stale `node_modules/.aube/<dep>` from a
    // prior install, which could leave the store empty on a setup
    // that wipes the global aube store but not `node_modules/` (e.g.
    // Docker layer caching, where the store lives in one cached
    // layer and `node_modules` in another).
    let cwd = crate::dirs::project_root_or_cwd()?;
    // `aube fetch` is a thin wrapper whose only job is populating
    // the store, so resolve `networkConcurrency` and
    // `verifyStoreIntegrity` from the project context here and hand
    // them down. Doing the resolve in the wrapper (instead of in
    // `aube fetch`'s own entry point) keeps the two call paths
    // honest: the lockfile install path and the standalone fetch
    // path share the same hardcoded fallback behavior when no
    // setting is configured.
    let files = crate::commands::FileSources::load(&cwd);
    let raw_workspace = aube_manifest::workspace::load_both(&cwd)
        .map(|(_, raw)| raw)
        .unwrap_or_default();
    let env = &aube_settings::values::invocation_env();
    let ctx = files.ctx(&raw_workspace, env, &[]);
    let network_concurrency = resolve_network_concurrency(&ctx);
    let verify_integrity = resolve_verify_store_integrity(&ctx);
    let strict_integrity = resolve_strict_store_integrity(&ctx);
    let strict_pkg_content_check = resolve_strict_store_pkg_content_check(&ctx);
    let virtual_store_dir_max_length = resolve_virtual_store_dir_max_length(&ctx);
    let aube_dir = resolve_virtual_store_dir(&ctx, &cwd);
    let (indices, cached, fetched, _) = fetch_packages_with_root(
        packages,
        store,
        || client,
        progress,
        &cwd,
        &aube_dir,
        &packument_cache_dir(),
        /*materialize_tx=*/ None,
        /*already_linked_shortcut=*/ None,
        /*force_index_dep_paths=*/ &std::collections::BTreeSet::new(),
        virtual_store_dir_max_length,
        ignore_scripts,
        network_concurrency,
        verify_integrity,
        strict_integrity,
        strict_pkg_content_check,
        git_prepare_depth,
        None,
        None,
        git_shallow_hosts,
    )
    .await?;
    Ok((indices, cached, fetched))
}

// `network_concurrency`: override for the tarball-fetch semaphore.
//   `None` uses the built-in default (128). Surfaced so the
//   `networkConcurrency` setting, resolved once at the install-run
//   entry point, can cap parallel downloads.
// `verify_integrity`: whether to verify each tarball's SHA-512 against
//   its lockfile integrity before importing into the store. `false`
//   skips the check entirely; corresponds to `verifyStoreIntegrity=false`.
// `strict_pkg_content_check`: whether to validate that the imported
//   tarball's `package.json` advertises the same (name, version) the
//   resolver requested. `true` (pnpm default) rejects mismatches before
//   linking; corresponds to `strictStorePkgContentCheck=true`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_packages_with_root<F>(
    packages: &BTreeMap<String, aube_lockfile::LockedPackage>,
    store: &std::sync::Arc<aube_store::Store>,
    client: F,
    progress: Option<&InstallProgress>,
    project_root: &std::path::Path,
    aube_dir: &std::path::Path,
    packument_cache_dir: &std::path::Path,
    // Some streams every successful (dep_path, index) so a concurrent
    // GVS-prewarm materializer can start reflinks before the full
    // batch finishes. None keeps batch-then-return for `aube fetch`.
    // Sender drops on function exit so consumer sees channel close.
    materialize_tx: Option<tokio::sync::mpsc::Sender<(String, aube_store::PackageIndex)>>,
    // The virtual-store layout the linker will produce, when the
    // already-linked shortcut is in play. `Some` lets a package whose
    // `.aube/<dep>` entry already matches what the linker expects skip
    // the store index entirely; `None` disables the shortcut, so every
    // package classifies as `Cached` or `NeedsFetch` through
    // `store.load_index_verified` regardless of what is on disk.
    //
    // Callers pass `None` when either:
    //
    //   - the install pins an explicit store directory (`--store-dir` or
    //     an embedder override); or
    //   - the caller needs the verified index load to actually run as
    //     its store verification step (`aube fetch`, which treats the
    //     act of walking the store-file existence check as the
    //     operation's primary side effect).
    already_linked_shortcut: Option<&super::materialize::VirtualStorePlan>,
    // Packages selected for project-local compatibility materialization
    // need an index even when their prior GVS entry still exists.
    force_index_dep_paths: &std::collections::BTreeSet<String>,
    virtual_store_dir_max_length: usize,
    ignore_scripts: bool,
    network_concurrency: Option<usize>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
    git_prepare_depth: u32,
    inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    // `aube add`'s name gate while it may still be running; a git dep's
    // `prepare` waits for it.
    add_gate: Option<&crate::commands::add_supply_chain::AddGateVerdict>,
    git_shallow_hosts: Vec<String>,
) -> miette::Result<(
    BTreeMap<String, aube_store::PackageIndex>,
    usize,
    usize,
    BTreeMap<String, String>,
)>
where
    F: FnOnce() -> std::sync::Arc<aube_registry::client::RegistryClient>,
{
    let packument_cache_dir = packument_cache_dir.to_path_buf();
    // Let an embedding host verify provenance before any tarball is
    // downloaded. Local, git and remote-tarball sources are not subjects.
    // A host that verified an attestation against the pinned digest relies on
    // the byte check below, so `verifyStoreIntegrity=false` is overridden
    // while a verifier is registered.
    let provenance_subjects: Vec<_> = packages
        .values()
        .filter(|p| p.local_source.is_none())
        .map(|p| {
            super::control::InstallProvenanceSubject::registry(
                p.registry_name(),
                &p.version,
                p.integrity.as_deref(),
            )
        })
        .collect();
    let verify_integrity = verify_integrity || super::control::current().has_provenance_verifier();
    super::control::verify_provenance(provenance_subjects).await?;
    // No-op fast path: for every package whose per-project
    // `node_modules/.aube/<dep_path>` entry is already the one the
    // linker will accept, skip the package-index load entirely. The
    // linker's only consumer of a `PackageIndex` is
    // `materialize_into` — if the package is already materialized
    // (either as a real directory here in per-project mode, or as a
    // symlink into the global virtual store that itself exists),
    // there's nothing to materialize and the 13–15 KB JSON on disk at
    // `<store>/v1/index/<name>@<ver>.json` would be read for
    // nothing. A fresh no-op install against the 1.4k-package medium
    // fixture drops from ~38 ms of parallel index reads to a handful
    // of `stat(2)`s.
    //
    // "The one the linker will accept" is what
    // `VirtualStorePlan::entry_is_current` decides, and it is stricter
    // than mere resolvability. Under the global virtual store the
    // local `.aube/<dep_path>` name is keyed by dep_path alone while
    // the shared subdir folds in graph hashes (`aube_dir_entry_name`
    // vs `virtual_store_subdir`), so a build-state change moves the
    // expected target while the entry keeps resolving to the old one.
    // A shortcut keyed on resolvability alone would classify that
    // package `AlreadyLinked`; `classify_entry_state` would then report
    // `Stale`, the linker would need an index it was never handed, and
    // its fallback is the *unverified* `store.load_index` — which
    // happily returns a stale index whose CAS shards are gone, failing
    // the link instead of re-fetching. Comparing against the expected
    // subdir keeps that case self-healing: it misses the shortcut,
    // takes the verified index load below, and a stale index drops to
    // `NeedsFetch` so the tarball is re-downloaded while the network is
    // still available. The linker has no such option — only fetch can
    // re-download, which is why the check belongs here.
    //
    // The linker re-derives the entry name through
    // `aube_dir_entry_name(dep_path)`, which is just
    // `dep_path_to_filename(dep_path, max_length)` — we take the max
    // length as a parameter (instead of reaching for
    // `DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH`) so the fast path checks
    // the exact same filename the linker will write. The install
    // driver (and the `aube fetch` wrapper) both resolve this through
    // `super::resolve_virtual_store_dir_max_length(&ctx)` so user
    // overrides of `virtualStoreDirMaxLength` flow to both sites and
    // we can't produce "the fast path saw `.aube/<X>` but the linker
    // expected `.aube/<Y>`" bugs on dep_paths long enough to trigger
    // the truncate-and-hash fallback inside `dep_path_to_filename`.
    // `aube_dir` is threaded in from
    // `commands::resolve_virtual_store_dir` so custom `virtualStoreDir`
    // values land on the same path the linker will write to.

    enum CheckResult {
        /// Already linked into `node_modules/.aube/<dep_path>`. The
        /// linker won't need the package index for this dep at all.
        AlreadyLinked,
        /// Store has the index; linker will reuse it to (re)create any
        /// missing symlinks.
        Cached(aube_store::PackageIndex),
        /// Missing from the store — falls through to the tarball fetch.
        NeedsFetch,
    }

    let packages_refs: Vec<(&String, &aube_lockfile::LockedPackage)> = packages.iter().collect();

    // Verify each distinct store entry once, before the per-dep_path
    // check. Peer placements re-enter the same (registry name, version,
    // integrity) once per dep_path, and every verified load stats one
    // file per index entry; grouping the loads means the stat-per-file
    // verification runs a single time no matter how many placements
    // share the package. Packages that will take the already-linked
    // shortcut never needed a load, so they are excluded here to keep
    // the shortcut's zero-read behavior.
    // One `stat` per package; spread over the pool, since a deep path
    // lookup on an overlay or network filesystem is not free.
    let needs_check: Vec<bool> = packages_refs
        .par_iter()
        .map(|&(dep_path, pkg)| {
            if pkg.local_source.is_some() {
                return false;
            }
            match already_linked_shortcut {
                Some(plan) if !force_index_dep_paths.contains(dep_path) => {
                    let entry_name = dep_path_to_filename(dep_path, virtual_store_dir_max_length);
                    let entry = aube_dir.join(&entry_name);
                    !plan.entry_is_current(
                        &entry,
                        dep_path,
                        &pkg.name,
                        virtual_store_dir_max_length,
                        // An explicit lockfile URL still needs the normal
                        // verified-index or registry metadata path when this
                        // project has no current local entry.
                        pkg.tarball_url.is_none(),
                    )
                }
                _ => true,
            }
        })
        .collect();
    let mut store_keys: Vec<(&str, &str, Option<&str>)> = Vec::new();
    let mut seen_keys: std::collections::HashSet<(&str, &str, Option<&str>)> =
        std::collections::HashSet::new();
    for ((_, pkg), needs) in packages.iter().zip(&needs_check) {
        if !needs {
            continue;
        }
        let key = (
            pkg.registry_name(),
            pkg.version.as_str(),
            pkg.integrity.as_deref(),
        );
        if seen_keys.insert(key) {
            store_keys.push(key);
        }
    }
    let verified: HashMap<(&str, &str, Option<&str>), Option<aube_store::PackageIndex>> =
        store_keys
            .par_iter()
            .map(|key| (*key, store.load_index_verified(key.0, key.1, key.2)))
            .collect();

    // Parallel index check (rayon). Local sources are imported
    // separately below, so they stay filtered out like before; the
    // remaining packages either take the already-linked shortcut
    // (needs_check is false) or read their group's verified snapshot.
    let check_results: Vec<_> = packages_refs
        .par_iter()
        .enumerate()
        .filter(|(_, (_, pkg))| pkg.local_source.is_none())
        .map(|(i, (dep_path, pkg))| {
            if !needs_check[i] {
                return (dep_path.to_string(), pkg, CheckResult::AlreadyLinked);
            }
            // Keyed by registry name so two npm-aliases of the same
            // real package share one store index entry instead of
            // wastefully double-fetching under the alias. Integrity
            // is part of the cache key so a different tarball served
            // under the same (name, version) — e.g. a github codeload
            // archive vs. the npm-published bytes — can't return the
            // wrong file list.
            //
            // `_verified` because the index cache and the CAS shards
            // live in separate paths until the v1/index/ migration
            // completes on disk, and external systems can drift them
            // apart even after (Docker BuildKit cache mounts that
            // only cover one path, foreign sync tools, partial wipes
            // mid-install). Stat-per-file is paid only on a cache hit;
            // a stale index drops here and falls through to `NeedsFetch`,
            // which re-fetches the tarball cleanly — the alternative is
            // the materializer dying mid-link with `ERR_AUBE_MISSING_STORE_FILE`,
            // forcing the user to retry the whole install. The grouped
            // verification above keeps the staleness window the same
            // size as a single pass: every dep_path of one store entry
            // now sees the same verified snapshot.
            let key = (
                pkg.registry_name(),
                pkg.version.as_str(),
                pkg.integrity.as_deref(),
            );
            match verified.get(&key).cloned().flatten() {
                Some(index) => (dep_path.to_string(), pkg, CheckResult::Cached(index)),
                None => (dep_path.to_string(), pkg, CheckResult::NeedsFetch),
            }
        })
        .collect();

    let mut indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();

    // Remote tarball deps need a registry client to download the
    // bits during `import_local_source`. Build it eagerly when any
    // package has a RemoteTarball source so the local-import loop
    // can share a single reqwest client with the fetch branch
    // below. Projects without URL tarballs still get the lazy
    // construction path in the `to_fetch` branch.
    let has_remote_tarball = packages.values().any(|p| {
        matches!(
            p.local_source,
            Some(aube_lockfile::LocalSource::RemoteTarball(_))
        )
    });
    let mut client_slot: Option<std::sync::Arc<aube_registry::client::RegistryClient>> = None;
    let mut client_builder = Some(client);
    if has_remote_tarball {
        client_slot = Some((client_builder.take().unwrap())());
    }

    // Local (`file:` / `link:`) packages: import directories or
    // tarballs straight into the store so the linker has a
    // PackageIndex to walk. Link-only deps don't get an index.
    for (dep_path, pkg) in packages {
        let Some(ref local) = pkg.local_source else {
            continue;
        };
        // Credit every local dep against the overall progress total —
        // the total was seeded with `graph.packages.len()`, which
        // includes `link:` packages even though they have no
        // store-backed index. Skipping the `inc` for `None` would
        // stall the bar below 100% for any project with a link dep.
        if let Some(index) = import_local_source(
            store,
            project_root,
            local,
            client_slot.as_ref(),
            ignore_scripts,
            git_prepare_depth,
            inherited_build_policy.clone(),
            add_gate,
            &git_shallow_hosts,
            &pkg.name,
            &pkg.version,
        )
        .await?
        {
            indices.insert(dep_path.clone(), index);
        }
        if let Some(p) = progress {
            p.inc_reused(1);
        }
    }

    // Cap by check_results upper bound. Worst case fits in one alloc.
    let mut to_fetch = Vec::with_capacity(check_results.len());
    let mut cached_count = 0usize;

    for (dep_path, pkg, result) in check_results {
        match result {
            CheckResult::AlreadyLinked => {
                // No `indices` entry: the linker takes the
                // already-materialized fast path and never touches the
                // index map for this dep_path.
                cached_count += 1;
            }
            CheckResult::Cached(index) => {
                // Don't stream Cached items through the materializer.
                // The link phase fast-paths them via pkg_nm_dir.exists()
                // anyway, so the per-pkg spawn pair was pure overhead
                // on warm-cache installs (1400-pkg fixture saw +66%
                // wall time before the skip).
                indices.insert(dep_path, index);
                cached_count += 1;
            }
            CheckResult::NeedsFetch => {
                // `registry_name` is the real package name on the
                // registry — equal to `name` for the common case, and
                // the aliased-real-name for npm-alias entries. The
                // tarball URL override is only present for aliased
                // entries where `client.tarball_url(&name, ...)` would
                // 404 the alias-qualified name; the lockfile reader
                // populated it from `resolved:` at parse time.
                to_fetch.push((
                    dep_path,
                    pkg.name.clone(),
                    pkg.registry_name().to_string(),
                    pkg.version.clone(),
                    pkg.tarball_url.clone(),
                    pkg.integrity.clone(),
                ));
            }
        }
    }

    // Credit cached packages against the overall counter immediately — only
    // the to_fetch set produces visible child rows.
    if let Some(p) = progress {
        p.inc_reused(cached_count);
    }
    let mut computed_integrities: BTreeMap<String, String> = BTreeMap::new();

    // Critical-path fetch order: float likely-native-build packages
    // (sharp, esbuild, @swc/*, sqlite3, lmdb, bcrypt, etc) to the
    // front of the queue. These packages run prebuild/node-gyp at
    // install time, and starting their fetch first lets the build
    // step pipeline with subsequent fetches instead of blocking on
    // the tail. `sort_by_key` is stable so non-native packages keep
    // their lockfile-discovery order; only the natives jump ahead.
    // `AUBE_DISABLE_CRITICAL_PATH=1` reverts to the previous order
    // for byte-identity comparison runs.
    if aube_util::env::embedder_env("DISABLE_CRITICAL_PATH").is_none() {
        to_fetch
            .sort_by_key(|(_, _, registry_name, _, _, _)| !is_likely_native_build(registry_name));
    }
    let fetch_count = to_fetch.len();

    let mut lockfile_persist_handle: Option<(
        std::sync::Arc<aube_util::adaptive::PersistentState>,
        std::sync::Arc<aube_util::adaptive::AdaptiveLimit>,
    )> = None;

    if !to_fetch.is_empty() {
        // Only build the reqwest+TLS client now that we know we
        // actually need to fetch tarballs. On a warm no-op install
        // everything classifies as `AlreadyLinked` / `Cached` and this
        // closure is never called — the previous eager construction
        // cost ~22 ms on Linux just to create a client that never
        // sent a single request.
        let client = match client_slot.take() {
            Some(c) => c,
            None => (client_builder.take().unwrap())(),
        };
        /*
         * Adaptive concurrency on the lockfile driven fetch path
         * (frozen / fetch / ci / matched lockfile). Same gradient
         * controller as the streaming resolver fetch path.
         * `networkConcurrency` setting acts as the seed when set.
         * Cross run persisted under `tarball:default` so this path
         * shares its converged operating point with the streaming
         * tarball path.
         */
        let sem_seed = network_concurrency.unwrap_or_else(default_lockfile_network_concurrency);
        let sem_max = sem_seed.max(aube_registry::client::TARBALL_MAX_CONCURRENCY);
        let lockfile_persistent = aube_util::adaptive::global_persistent_state();
        let semaphore = match lockfile_persistent.as_ref() {
            Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
                state,
                "tarball:default",
                sem_seed.clamp(64, 128),
                4,
                sem_max,
            ),
            None => aube_util::adaptive::AdaptiveLimit::new(sem_seed.clamp(64, 128), 4, sem_max),
        };
        if let Some(state) = lockfile_persistent.clone() {
            lockfile_persist_handle = Some((state, std::sync::Arc::clone(&semaphore)));
        }
        // Hedged tarball requests take their permits from the same
        // limiter, so duplicates never push past its current limit.
        client.set_hedge_limiter(
            aube_registry::client::HedgeKind::Tarball,
            Some(std::sync::Arc::clone(&semaphore)),
        );
        // Hoist env-driven flags out of the per-tarball closure so
        // the libc lock fires once instead of N times on a 1000-pkg
        // install.
        let streaming_sha512_enabled =
            aube_util::env::embedder_env("DISABLE_STREAMING_SHA512").is_none();
        let tarball_stream_enabled =
            aube_util::env::embedder_env("DISABLE_TARBALL_STREAM").is_none();
        // JoinSet so a first-error path aborts the sibling fetches
        // instead of detaching them into the background. Detached
        // tasks keep writing to the CAS after the install command
        // has already errored out.
        let mut handles: tokio::task::JoinSet<
            miette::Result<(String, aube_store::PackageIndex, Option<String>)>,
        > = tokio::task::JoinSet::new();

        for (dep_path, display_name, registry_name, version, tarball_url_override, integrity) in
            to_fetch
        {
            let sem = semaphore.clone();
            let store = store.clone();
            let client = client.clone();
            let packument_cache_dir = packument_cache_dir.clone();
            let row = progress.map(|p| p.start_fetch(&display_name, &version));
            let bytes_progress = progress.cloned();

            handles.spawn(crate::dep_chain::scope_current(async move {
                let _row = row;
                let task_start = std::time::Instant::now();
                let permit = sem.acquire().await;
                let wait_time = task_start.elapsed();
                // Aliased entries (`"h3-v2": "npm:h3@..."`) carry the
                // resolved tarball URL verbatim from the lockfile so
                // we skip re-deriving it from `registry_name` — the
                // lockfile captured the exact URL at write time
                // against whatever registry was active then.
                let url = tarball_url_override
                    .clone()
                    .unwrap_or_else(|| client.tarball_url(&registry_name, &version));
                if let Some(lockfile_url) = tarball_url_override.as_deref() {
                    verify_lockfile_tarball_url(
                        &client,
                        &registry_name,
                        &version,
                        lockfile_url,
                        &packument_cache_dir,
                    )
                    .await?;
                }

                let dl_start = std::time::Instant::now();

                // Stream when env enabled and SRI is SHA-512 (or
                // absent). Streaming verify can't re-hash with
                // another algo, so non-SHA-512 takes the buffered
                // path below.
                let stream_eligible = tarball_stream_enabled
                    && integrity
                        .as_deref()
                        .is_none_or(|s| s.starts_with("sha512-"));
                // Set when a stream that timed out is recovered by the buffered
                // fetch, so the shared download limit still sees the timeout.
                let mut stream_throttled = false;
                // Set when the stream broke and the buffered fetch below replaces it.
                let mut refetch = false;
                if stream_eligible {
                    let streamed = crate::commands::install::lifecycle::fetch_and_import_tarball_streaming(
                        &client,
                        &store,
                        &url,
                        &display_name,
                        &registry_name,
                        &version,
                        integrity.as_deref(),
                        verify_integrity,
                        strict_integrity,
                        strict_pkg_content_check,
                    )
                    .await;
                    match streamed {
                        Ok((index, bytes_len, computed_integrity)) => {
                            permit.record_success();
                            let dl_time = dl_start.elapsed();
                            if let Some(p) = bytes_progress.as_ref() {
                                p.inc_downloaded_bytes(bytes_len);
                            }
                            tracing::trace!(
                                "fetch (stream) {display_name}@{version}: wait={:.0?} total={:.0?} ({} bytes)",
                                wait_time,
                                dl_time,
                                bytes_len
                            );
                            return Ok::<_, miette::Report>((dep_path, index, computed_integrity));
                        }
                        // A body that broke mid-stream is refetched whole by
                        // the buffered path below, which retries with backoff.
                        Err(e)
                            if crate::commands::install::lifecycle::retry_stream_via_buffered_fetch(
                                &client,
                                &e,
                                &display_name,
                                &version,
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

                // Buffered SHA-512 path. Streaming SHA-512 hashes
                // chunks during the read loop, so import_verified
                // skips its hash pass and compares directly.
                // AUBE_DISABLE_STREAMING_SHA512=1 reverts to the
                // buffered-then-hash path.
                let fetch_outcome = if streaming_sha512_enabled {
                    client
                        .fetch_tarball_bytes_streaming_sha512(&url, refetch)
                        .await
                        .map(|(b, d)| (b, Some(d)))
                        .map_err(|e| {
                            let throttled = e.is_throttle();
                            (
                                miette!(
                                    "failed to fetch {display_name}@{version}: {e}{}",
                                    crate::dep_chain::format_chain_for(&display_name, &version)
                                ),
                                throttled,
                            )
                        })
                } else {
                    client.fetch_tarball_bytes(&url, refetch).await.map(|b| (b, None)).map_err(|e| {
                        let throttled = e.is_throttle();
                        (
                            miette!(
                                "failed to fetch {display_name}@{version}: {e}{}",
                                crate::dep_chain::format_chain_for(&display_name, &version)
                            ),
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
                let dl_time = dl_start.elapsed();

                if let Some(p) = bytes_progress.as_ref() {
                    p.inc_downloaded_bytes(bytes.len() as u64);
                }
                let computed_integrity = integrity
                    .is_none()
                    .then(|| match streamed_digest.as_ref() {
                        Some(digest) => aube_store::sha512_integrity_from_digest(digest),
                        None => aube_store::sha512_integrity(&bytes),
                    });

                // Keep the semaphore permit through import, not just
                // download. `import_tarball` fans out into gzip/tar
                // decode, SHA-512, CAS writes, and index writes; on
                // macOS/APFS, letting hundreds of completed downloads
                // pile into Tokio's large blocking pool turns the
                // cold-cache path into metadata contention. The
                // semaphore is therefore the install-wide "download +
                // import" pressure valve: enough concurrency to keep
                // the network busy, but not enough to swamp the
                // filesystem.
                //
                // Move CPU/blocking work (SHA-512 verify, tar extract,
                // file writes, index cache write) onto the blocking
                // thread pool so it doesn't starve the async runtime
                // workers used for concurrent network I/O.
                let bytes_len = bytes.len();
                let (index, import_time) = run_import_on_blocking(
                    store.clone(),
                    bytes,
                    streamed_digest,
                    display_name.clone(),
                    registry_name.clone(),
                    version.clone(),
                    integrity.clone(),
                    verify_integrity,
                    strict_integrity,
                    strict_pkg_content_check,
                )
                .await?;
                if let Some(integrity) = computed_integrity.as_deref()
                    && let Err(e) =
                        store.save_index(&registry_name, &version, Some(integrity), &index)
                {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
                        "Failed to cache index for {display_name}@{version} with computed integrity: {e}"
                    );
                }

                tracing::trace!(
                    "fetch {display_name}@{version}: wait={:.0?} dl={:.0?} ({} bytes) import={:.0?}",
                    wait_time,
                    dl_time,
                    bytes_len,
                    import_time
                );

                Ok::<_, miette::Report>((dep_path, index, computed_integrity))
            }));
        }

        while let Some(joined) = handles.join_next().await {
            let (dep_path, index, computed_integrity) = joined.into_diagnostic()??;
            if let Some(tx) = materialize_tx.as_ref() {
                // Time channel send so back-pressure events show up in
                // the trace. The materialize channel is bounded; if the
                // consumer falls behind, `send().await` blocks until a
                // permit frees, which is otherwise invisible in
                // `fetch.tarball` totals.
                let send_t0 = aube_util::diag::enabled().then(std::time::Instant::now);
                tx.send((dep_path.clone(), index.clone()))
                    .await
                    .map_err(|_| {
                        miette!("materializer task exited before fetch_packages finished")
                    })?;
                if let Some(t0) = send_t0 {
                    let elapsed = t0.elapsed();
                    if elapsed.as_millis() >= 1 {
                        aube_util::diag::event(
                            aube_util::diag::Category::Channel,
                            "materialize_send_wait",
                            elapsed,
                            None,
                        );
                    }
                }
            }
            if let Some(integrity) = computed_integrity {
                computed_integrities
                    .insert(strip_peer_context_suffix(&dep_path).to_owned(), integrity);
            }
            indices.insert(dep_path, index);
        }
    }

    // Without explicit drop, consumer's rx.recv() loop hangs.
    drop(materialize_tx);

    if let Some((state, sem)) = lockfile_persist_handle {
        sem.persist(&state, "tarball:default");
    }

    Ok((indices, cached_count, fetch_count, computed_integrities))
}

async fn verify_lockfile_tarball_url(
    client: &aube_registry::client::RegistryClient,
    registry_name: &str,
    version: &str,
    lockfile_url: &str,
    packument_cache_dir: &std::path::Path,
) -> miette::Result<()> {
    let metadata_error = |e: aube_registry::Error| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: failed to fetch registry metadata to verify lockfile tarball URL: {}",
            registry_name,
            version,
            e
        )
    };
    let mut packument = client
        .fetch_packument_cached(registry_name, packument_cache_dir)
        .await
        .map_err(metadata_error)?;
    // A cached packument can predate the version the lockfile pins (and
    // `--prefer-offline` serves it at any age), so ask the registry once
    // before calling the pin unverifiable.
    if !packument.versions.contains_key(version)
        && client.network_mode() != aube_registry::NetworkMode::Offline
    {
        packument = client
            .fetch_packument(registry_name)
            .await
            .map_err(metadata_error)?;
    }
    let Some(meta) = packument.versions.get(version) else {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: registry metadata did not include this version while lockfile pinned {}",
            registry_name,
            version,
            aube_util::url::redact_url(lockfile_url)
        ));
    };
    let Some(expected_url) = meta.dist.as_ref().map(|dist| dist.tarball.as_str()) else {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: registry metadata did not include dist.tarball while lockfile pinned {}",
            registry_name,
            version,
            aube_util::url::redact_url(lockfile_url)
        ));
    };
    if !lockfile_tarball_url_matches_metadata(lockfile_url, expected_url) {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: lockfile tarball URL {} does not match registry metadata {}",
            registry_name,
            version,
            aube_util::url::redact_url(lockfile_url),
            aube_util::url::redact_url(expected_url)
        ));
    }
    Ok(())
}

fn lockfile_tarball_url_matches_metadata(lockfile_url: &str, expected_url: &str) -> bool {
    lockfile_url == expected_url
        || (is_public_npm_registry_tarball(lockfile_url)
            && tarball_url_path(lockfile_url)
                .zip(tarball_url_path(expected_url))
                .is_some_and(|(lockfile_path, expected_path)| lockfile_path == expected_path))
}

fn is_public_npm_registry_tarball(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .as_deref()
        == Some("registry.npmjs.org")
}

fn tarball_url_path(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let path = url.path();
    path.contains("/-/")
        .then_some(path.trim_start_matches('/').to_string())
}

/// Pull the canonical version off a dep_path for display purposes. The
/// dep_path looks like `name@1.2.3(peer@x)` — we strip the `name@` prefix
/// and any peer suffix so the warning shows `1.2.3` not `1.2.3(peer@x)`.
pub(super) fn version_from_dep_path(dep_path: &str, name: &str) -> String {
    let tail = dep_path
        .strip_prefix(&format!("{name}@"))
        .unwrap_or(dep_path);
    tail.split('(').next().unwrap_or(tail).to_string()
}

#[cfg(test)]
mod tests {
    fn resolved_registry_package(name: &str) -> aube_resolver::ResolvedPackage {
        aube_resolver::ResolvedPackage {
            dep_path: format!("{name}@1.0.0"),
            name: name.into(),
            version: "1.0.0".into(),
            integrity: None,
            tarball_url: None,
            alias_of: None,
            local_source: None,
            os: Default::default(),
            cpu: Default::default(),
            libc: Default::default(),
            deprecated: None,
            unpacked_size: None,
            pending: 0,
        }
    }

    #[tokio::test]
    async fn streaming_index_batch_keeps_order_and_rejects_stale_files() {
        use super::{StreamingFetchQueue, StreamingIndex};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(aube_store::Store::at(temp.path().join("store/files")));
        let src = temp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("index.js"), "healthy").unwrap();
        let healthy_index = store.import_directory(&src).unwrap();
        store
            .save_index("real", "1.0.0", None, &healthy_index)
            .unwrap();
        let mut stale_index = healthy_index;
        stale_index.get_mut("index.js").unwrap().store_path = temp.path().join("missing");
        store
            .save_index("stale", "1.0.0", None, &stale_index)
            .unwrap();

        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut alias = resolved_registry_package("alias");
        alias.alias_of = Some("real".into());
        tx.send(alias).await.unwrap();
        tx.send(resolved_registry_package("stale")).await.unwrap();
        tx.send(resolved_registry_package("uncached"))
            .await
            .unwrap();
        drop(tx);

        let mut queue = StreamingFetchQueue::new(rx);
        for (name, hit) in [("alias", true), ("stale", false), ("uncached", false)] {
            let (pkg, checked) = queue
                .next(&store, &Default::default(), true)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pkg.name, name);
            assert!(matches!(checked, StreamingIndex::Checked(index) if index.is_some() == hit));
        }
        assert!(
            queue
                .next(&store, &Default::default(), true)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn streaming_index_batch_leaves_provenance_and_local_source_paths_serial() {
        use super::{StreamingFetchQueue, StreamingIndex};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(aube_store::Store::at(temp.path().join("store/files")));
        for allow_lookahead in [false, true] {
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            tx.send(resolved_registry_package("registry"))
                .await
                .unwrap();
            let mut second = resolved_registry_package("second");
            if allow_lookahead {
                // A local import's store writes must stay ordered.
                second.local_source = Some(aube_lockfile::LocalSource::Link("local".into()));
            }
            tx.send(second).await.unwrap();
            let mut queue = StreamingFetchQueue::new(rx);
            for name in ["registry", "second"] {
                let (pkg, checked) = queue
                    .next(&store, &Default::default(), allow_lookahead)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pkg.name, name);
                assert!(matches!(checked, StreamingIndex::Unchecked));
            }
        }
    }

    #[test]
    fn git_hosted_tarball_commit_reads_each_provider_url() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for url in [
            format!("https://codeload.github.com/o/r/tar.gz/{sha}"),
            format!("https://gitlab.com/o/r/-/archive/{sha}/r-{sha}.tar.gz"),
            format!("https://bitbucket.org/o/r/get/{sha}.tar.gz"),
            format!("https://codeload.github.com/o/r/tar.gz/{sha}?download=1"),
            format!("https://bitbucket.org/o/r/get/{sha}.tar.gz#frag"),
        ] {
            assert_eq!(
                git_hosted_tarball_commit(&url).as_deref(),
                Some(sha),
                "{url}"
            );
        }
        assert_eq!(
            git_hosted_tarball_commit("https://x.test/pkg-1.0.0.tgz"),
            None
        );
        assert_eq!(
            git_hosted_tarball_commit("https://x.test/r/tar.gz/abc123"),
            None
        );
    }

    use super::{git_hosted_tarball_commit, lockfile_tarball_url_matches_metadata};

    #[test]
    fn tarball_url_match_accepts_exact_url() {
        let url = "https://private.example.com/is-odd/-/is-odd-3.0.1.tgz";

        assert!(lockfile_tarball_url_matches_metadata(url, url));
    }

    #[test]
    fn tarball_url_match_accepts_public_npm_lockfile_against_mirror() {
        assert!(lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_accepts_scoped_public_npm_lockfile_against_mirror() {
        assert!(lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/@isaacs/fs-minipass/-/fs-minipass-4.0.1.tgz",
            "http://localhost:4873/@isaacs/fs-minipass/-/fs-minipass-4.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_rejects_tampered_path() {
        assert!(!lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/not-is-odd/-/not-is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_rejects_mirror_match_from_arbitrary_host() {
        assert!(!lockfile_tarball_url_matches_metadata(
            "https://example.com/is-odd/-/is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn strip_peer_context_suffix_recovers_canonical_base() {
        use super::strip_peer_context_suffix;
        // Plain parenthesized peer suffix.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(react@18.0.0)"),
            "a@git+abc1234567890123"
        );
        // Multiple / nested peer segments.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(b@1.0.0)(c@2.0.0)"),
            "a@git+abc1234567890123"
        );
        // Hashed suffix `(<short-hash>)` emitted past the length cap.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(0123456789abcdef0123456789abcdef)"),
            "a@git+abc1234567890123"
        );
        // Scoped name keeps its leading `@scope/` intact.
        assert_eq!(
            strip_peer_context_suffix("@scope/a@git+abc1234567890123(b@1)"),
            "@scope/a@git+abc1234567890123"
        );
        // No suffix → unchanged.
        assert_eq!(strip_peer_context_suffix("a@1.0.0"), "a@1.0.0");
        // A bare `_<hex>` tail belongs to the source coordinate, not a
        // peer marker — only parenthesized suffixes are stripped, so it
        // is preserved (the old bare-marker stripper would have wrongly
        // truncated it).
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123_0123456789"),
            "a@git+abc1234567890123_0123456789"
        );
    }

    fn one_file_index() -> aube_store::PackageIndex {
        let mut index = aube_store::PackageIndex::default();
        index.insert(
            "package.json".to_string(),
            aube_store::StoredFile {
                hex_hash: "deadbeef".to_string(),
                store_path: std::path::PathBuf::from("/store/de/adbeef"),
                executable: false,
                size: Some(2),
            },
        );
        index
    }

    fn git_pkg(dep_path: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: "left-pad".to_string(),
            version: "5.0.0".to_string(),
            dep_path: dep_path.to_string(),
            local_source: Some(aube_lockfile::LocalSource::Git(aube_lockfile::GitSource {
                url: "git+https://github.com/x/left-pad.git".to_string(),
                committish: None,
                resolved: "3c803342e33ad8281122334455667788".to_string(),
                integrity: None,
                subpath: None,
            })),
            ..Default::default()
        }
    }

    // Regression: a git dep that the peer-context pass tags with a
    // `(peer@ver)` suffix must still resolve its streamed canonical
    // index. Before the fix the contextualized dep_path missed both
    // lookups (`dep_path` carries the suffix; `spec_key()` is the
    // semver, not the git coordinate), so the linker's global-virtual-
    // store pass tripped `ERR_AUBE_MISSING_PACKAGE_INDEX`.
    #[test]
    fn remap_recovers_git_dep_index_through_peer_suffix() {
        let canonical = "left-pad@git+3c803342e33ad828";
        let contextualized = format!("{canonical}(ramda@0.30.1)");

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(contextualized.clone(), git_pkg(&contextualized));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(
            out.contains_key(&contextualized),
            "git dep with peer suffix should recover its canonical index; got {:?}",
            out.keys().collect::<Vec<_>>()
        );
    }

    // Same recovery for the hashed-suffix form the peer-context pass
    // emits when the suffix body exceeds the length cap: a single
    // parenthesized short hash `(<short-hash>)`.
    #[test]
    fn remap_recovers_git_dep_index_through_hashed_peer_suffix() {
        let canonical = "left-pad@git+3c803342e33ad828";
        let contextualized = format!("{canonical}(0123456789abcdef0123456789abcdef)");

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(contextualized.clone(), git_pkg(&contextualized));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(
            out.contains_key(&contextualized),
            "git dep with hashed peer suffix should recover its canonical index; got {:?}",
            out.keys().collect::<Vec<_>>()
        );
    }

    // A suffix-less git dep keyed identically in both maps still maps
    // straight through (guards against the strip changing the happy path).
    #[test]
    fn remap_maps_suffixless_git_dep_directly() {
        let canonical = "left-pad@git+3c803342e33ad828";

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(canonical.to_string(), git_pkg(canonical));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(out.contains_key(canonical));
    }
}
