use jdx_err::{Context, err};

#[derive(Debug, usage_rs::Args)]
pub struct ImportArgs {
    /// Overwrite an existing aube-lock.yaml
    #[usage(long)]
    pub force: bool,
    /// Skip lifecycle scripts when the follow-up install runs.
    ///
    /// Accepted for compatibility — `aube import` today only writes the
    /// lockfile and does not chain into install, so this is a
    /// no-op, kept so wrappers that already pass it keep working.
    #[usage(long, hide)]
    pub ignore_scripts: bool,
    /// Write only the converted lockfile and skip linking
    /// `node_modules` afterwards.
    ///
    /// `aube import` already exits without touching `node_modules`
    /// today, so this flag is a no-op kept for compatibility — CI
    /// scripts that pass `--lockfile-only` keep working without
    /// complaint.
    #[usage(long)]
    pub lockfile_only: bool,
}

/// Convert an existing supported lockfile into aube-lock.yaml.
///
/// Detects `pnpm-lock.yaml`, `bun.lock`, `yarn.lock`,
/// `npm-shrinkwrap.json`, or `package-lock.json` in the current project
/// and writes an equivalent `aube-lock.yaml`. Normal `aube install`
/// already reads and updates supported existing lockfiles in place, so
/// `import` is only needed when a project intentionally wants to switch
/// to `aube-lock.yaml`.
pub async fn run(args: ImportArgs) -> jdx_err::Result<()> {
    let _ = args.ignore_scripts; // parity no-op: import doesn't chain into install yet
    let _ = args.lockfile_only; // parity no-op: import already only writes the lockfile
    let cwd = crate::dirs::project_root()?;
    let _lock = crate::commands::take_project_lock(&cwd)?;

    let manifest = super::load_manifest(&cwd.join("package.json"))?;

    // Honor `gitBranchLockfile`: the destination is whichever aube
    // lockfile this branch would actually write through, so the
    // existence check matches what `write_lockfile` will produce.
    let aube_lock_name = aube_lockfile::aube_lock_filename(&cwd);
    let aube_lock = cwd.join(&aube_lock_name);
    if aube_lock.exists() && !args.force {
        return Err(err!(
            "{aube_lock_name} already exists\n\
             Remove it first, or pass --force to overwrite"
        ));
    }

    let (mut graph, kind) = match aube_lockfile::parse_for_import(&cwd, &manifest) {
        Ok(pair) => pair,
        Err(aube_lockfile::Error::NotFound(_)) => {
            return Err(err!(
                "no source lockfile found\n\
                 Expected one of: pnpm-lock.yaml, bun.lock, yarn.lock, npm-shrinkwrap.json, package-lock.json"
            ));
        }
        Err(e) => {
            return Err(jdx_err::Report::diagnostic(e)).wrap_err("failed to parse source lockfile");
        }
    };

    // npm and bun lockfiles record which packages declare peers but not
    // which copy satisfies each one. Without the peer-context pass the
    // written aube-lock.yaml links no peers at all: a package like
    // `vitepress-plugin-mermaid` gets no `mermaid` next to it and fails
    // to resolve its import at runtime.
    //
    // Install also runs `hoist_auto_installed_peers` first, but only to
    // link `node_modules/<peer>` for the current install. Written to the
    // lockfile, those synthetic importer rows read as dependencies the
    // manifest removed, so `--frozen-lockfile` would reject the import.
    if crate::commands::install::lockfile_needs_peer_pass(kind) {
        let peer_options = super::with_settings_ctx(
            &cwd,
            crate::commands::install::lockfile_peer_context_options,
        );
        graph = aube_resolver::apply_peer_contexts(graph, &peer_options)
            .map_err(|e| err!("peer-context pass failed: {e}"))?;
    }

    let pkg_count = graph.packages.len();
    aube_lockfile::write_lockfile(&cwd, &graph, &manifest)
        .map_err(jdx_err::Report::diagnostic)
        .wrap_err_with(|| format!("failed to write {aube_lock_name}"))?;

    eprintln!(
        "Imported {pkg_count} packages from {} to {aube_lock_name}",
        kind.filename()
    );

    Ok(())
}
