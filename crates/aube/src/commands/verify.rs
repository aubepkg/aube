//! `aube verify` — check an installed `node_modules` against the committed
//! lockfile.
//!
//! The threat is an installed tree restored from a cache somebody else could
//! write to. Nothing under `node_modules/`, the store or the caches is
//! trusted: the references are the lockfile (`filesFingerprint`), the
//! manifests and the build policy, all of which are committed.
//!
//! The tree is walked the way Node resolves it, from each importer through
//! every dependency edge, so one walk covers the isolated, global-virtual-
//! store and hoisted layouts.

use aube_lockfile::dep_path_filename::dep_path_to_filename;
use aube_lockfile::{DepType, LocalSource, LockedPackage, LockfileGraph, LockfileKind};
use aube_registry::NetworkMode;
use aube_store::FileEntry;
use miette::{Context, IntoDiagnostic, miette};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, usage_rs::Args)]
pub struct VerifyArgs {
    /// Expect an install without devDependencies
    #[usage(long, short = 'P')]
    pub prod: bool,

    /// Expect an install without optionalDependencies
    #[usage(long)]
    pub no_optional: bool,

    /// Record missing fingerprints in aube-lock.yaml instead of verifying
    ///
    /// Downloads the tarball of every registry package that has none,
    /// checks it against `integrity`, and writes the lockfile.
    #[usage(long, conflicts = "--prod", conflicts = "--no-optional")]
    pub record: bool,

    #[usage(flatten)]
    pub lockfile: crate::cli_args::LockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

/// Which dependency sections the installed tree is expected to hold.
#[derive(Debug, Clone, Default)]
pub struct VerifyOptions {
    /// devDependencies were not installed.
    pub prod: bool,
    /// optionalDependencies were not installed.
    pub no_optional: bool,
    /// The Node executable the install bound command shims to
    /// ([`EmbedderRuntime::bind_bins_to`](crate::embed::EmbedderRuntime::bind_bins_to)).
    /// A shim bound to anything else is a failure.
    pub bins_node: Option<PathBuf>,
}

/// Why a package's files were not compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedReason {
    /// The lockfile records no `filesFingerprint` for it.
    NoFingerprint,
    /// It is allowed to run install scripts and its files differ.
    Built,
    /// `patchedDependencies` rewrites its files.
    Patched,
    /// A `file:`, `link:`, `git:` or other non-registry source.
    LocalSource,
}

impl std::fmt::Display for UnverifiedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoFingerprint => "no fingerprint in the lockfile",
            Self::Built => "ran install scripts",
            Self::Patched => "patched",
            Self::LocalSource => "not from a registry",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VerifyFailure {
    /// `name@version`, or the importer path for an entry no package owns.
    pub package: String,
    /// The file or link that is wrong.
    pub path: PathBuf,
    pub problem: String,
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    /// Packages whose installed files match their fingerprint.
    pub verified: BTreeSet<String>,
    /// Packages whose files could not be compared. Not failures.
    pub unverified: BTreeMap<String, UnverifiedReason>,
    pub failures: Vec<VerifyFailure>,
}

impl VerifyReport {
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }

    fn fail(&mut self, package: &str, path: &Path, problem: impl Into<String>) {
        self.failures.push(VerifyFailure {
            package: package.to_string(),
            path: path.to_path_buf(),
            problem: problem.into(),
        });
    }
}

pub async fn run(args: VerifyArgs) -> miette::Result<()> {
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    let root = crate::dirs::workspace_or_project_root()?;

    if args.record {
        let recorded = record_file_fingerprints(&root).await?;
        eprintln!(
            "Recorded {} in {}",
            pluralizer::pluralize("fingerprint", recorded as isize, true),
            aube_util::embedder().lockfile_basename
        );
        return Ok(());
    }

    let options = VerifyOptions {
        prod: args.prod,
        no_optional: args.no_optional,
        bins_node: None,
    };
    let report = blocking(move || verify(&root, options)).await??;
    for (package, reason) in &report.unverified {
        println!("not verified: {package} ({reason})");
    }
    for failure in &report.failures {
        println!(
            "FAILED: {}: {}: {}",
            failure.package,
            failure.path.display(),
            failure.problem
        );
    }
    println!(
        "{} verified, {} not verified, {} failed",
        report.verified.len(),
        report.unverified.len(),
        report.failures.len()
    );
    if report.is_ok() {
        return Ok(());
    }
    Err(miette!(
        code = aube_codes::errors::ERR_AUBE_VERIFY_FAILED,
        "node_modules does not match the lockfile"
    ))
}

/// Check the installed tree of the project (or workspace) at `root`.
///
/// Mismatches are reported in the returned [`VerifyReport`]; `Err` means the
/// check could not run.
pub fn verify(root: &Path, options: VerifyOptions) -> miette::Result<VerifyReport> {
    let root = canonical(root)?;
    let manifest = super::load_manifest_or_default(&root)?;
    let (graph, _) = read_lockfile(&root, &lockfile_location(&root, &manifest)?, &manifest)
        .map_err(miette::Report::new)
        .wrap_err("failed to read the lockfile")?;
    // Build approvals may come from any workspace member, as at install.
    let mut manifests = vec![manifest.clone()];
    for dir in aube_workspace::find_workspace_packages(&root)
        .map_err(miette::Report::new)
        .wrap_err("failed to find workspace packages")?
    {
        manifests.push(super::load_manifest(&dir.join("package.json"))?);
    }
    let (workspace, _) = aube_manifest::workspace::load_both(&root)
        .into_diagnostic()
        .wrap_err("failed to load workspace config")?;
    let layout = super::with_settings_ctx(&root, |ctx| {
        let (policy, _warnings) = super::install::build_policy_from_manifest_sources(
            &manifests,
            &workspace,
            aube_settings::resolved::dangerously_allow_all_builds(ctx),
            aube_settings::resolved::use_default_trusted_dependencies(ctx),
        );
        Ok::<_, miette::Report>(Layout {
            root: root.clone(),
            modules_dir: aube_settings::resolved::modules_dir(ctx),
            aube_dir: super::resolve_virtual_store_dir(ctx, &root),
            global_dir: super::global_virtual_store_dir_with_ctx(&root, ctx),
            max_length: super::resolve_virtual_store_dir_max_length(ctx),
            isolated: super::install::node_linker(ctx)? == aube_linker::NodeLinker::Isolated,
            policy,
            shamefully_hoist: aube_settings::resolved::shamefully_hoist(ctx),
            hoist: aube_settings::resolved::hoist(ctx),
            hoist_pattern: aube_settings::resolved::hoist_pattern(ctx),
            public_hoist: aube_settings::resolved::public_hoist_pattern(ctx),
        })
    })?;

    let mut walk = Walk {
        layout: &layout,
        graph: &graph,
        report: VerifyReport::default(),
        located: BTreeMap::new(),
        dependency_links: HashSet::new(),
        skipped_bin_dirs: BTreeSet::new(),
        project_dirs: BTreeSet::new(),
        linked_dirs: BTreeSet::new(),
        edge_targets: HashMap::new(),
    };
    walk.resolve_edges(&options)?;
    walk.check_files()?;
    walk.check_extra_entries()?;
    walk.check_bins(options.bins_node.as_deref())?;
    let mut report = walk.report;
    report
        .verified
        .retain(|package| !report.unverified.contains_key(package));
    report.failures.sort();
    report.failures.dedup();
    Ok(report)
}

struct Layout {
    root: PathBuf,
    modules_dir: String,
    aube_dir: PathBuf,
    global_dir: PathBuf,
    max_length: usize,
    isolated: bool,
    policy: aube_scripts::BuildPolicy,
    shamefully_hoist: bool,
    public_hoist: Vec<String>,
    hoist: bool,
    hoist_pattern: Vec<String>,
}

struct Walk<'a> {
    layout: &'a Layout,
    graph: &'a LockfileGraph,
    report: VerifyReport,
    /// Canonical package directory → dep_paths resolved to it.
    located: BTreeMap<PathBuf, BTreeSet<String>>,
    /// The entries dependency edges resolved through.
    dependency_links: HashSet<PathBuf>,
    /// `node_modules` directories inside packages whose `.bin` the file
    /// check leaves to the command check.
    skipped_bin_dirs: BTreeSet<PathBuf>,
    /// Importers, workspace packages and `link:` targets: project source.
    project_dirs: BTreeSet<PathBuf>,
    /// The `link:` targets among `project_dirs` that are not importers.
    /// They may live outside the checkout, so their `package.json` is not
    /// trusted.
    linked_dirs: BTreeSet<PathBuf>,
    /// Canonical directory → the packages its dependency edges resolved to.
    edge_targets: HashMap<PathBuf, BTreeSet<PathBuf>>,
}

struct Edge {
    from: PathBuf,
    owner: String,
    name: String,
    dep_path: String,
    optional: bool,
}

fn canonical(path: &Path) -> miette::Result<PathBuf> {
    std::fs::canonicalize(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to resolve {}", path.display()))
}

fn label(pkg: &LockedPackage) -> String {
    pkg.spec_key()
}

fn read_manifest(dir: &Path) -> Option<serde_json::Value> {
    let bytes = std::fs::read(dir.join("package.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

impl Walk<'_> {
    fn resolve_edges(&mut self, options: &VerifyOptions) -> miette::Result<()> {
        let mut queue = VecDeque::new();
        for (importer, deps) in &self.graph.importers {
            let dir = canonical(&self.layout.root.join(importer))?;
            self.project_dirs.insert(dir.clone());
            for dep in deps {
                if (options.prod && dep.dep_type == DepType::Dev)
                    || (options.no_optional && dep.dep_type == DepType::Optional)
                {
                    continue;
                }
                queue.push_back(Edge {
                    from: dir.clone(),
                    owner: importer.clone(),
                    name: dep.name.clone(),
                    dep_path: dep.dep_path.clone(),
                    optional: dep.dep_type == DepType::Optional,
                });
            }
        }

        let mut seen = HashSet::new();
        while let Some(edge) = queue.pop_front() {
            let pkg = self.graph.packages.get(&edge.dep_path);
            let found = self.node_resolve(&edge.from, &edge.name);
            let Some(entry) = found else {
                // A platform-incompatible optional dependency is not
                // installed, and a runtime pin may come from the host.
                if !edge.optional && !self.graph.runtimes.contains_key(&edge.name) {
                    self.report.fail(
                        &edge.owner,
                        &edge.from.join(&self.layout.modules_dir).join(&edge.name),
                        format!("dependency {} is not installed", edge.name),
                    );
                }
                continue;
            };
            let Ok(dir) = std::fs::canonicalize(&entry) else {
                // The linker leaves links to other platforms' optional
                // packages in place; they load nothing.
                if !edge.optional {
                    self.report
                        .fail(&edge.owner, &entry, "dangling dependency link");
                }
                continue;
            };
            let Some(pkg) = pkg else {
                if self.graph.runtimes.contains_key(&edge.name) {
                    continue;
                }
                // A workspace dependency: it must be a workspace package.
                if !self.graph.importers.keys().any(|importer| {
                    std::fs::canonicalize(self.layout.root.join(importer))
                        .is_ok_and(|expected| expected == dir)
                }) {
                    self.report.fail(
                        &edge.owner,
                        &entry,
                        format!("link does not point at workspace package {}", edge.name),
                    );
                } else {
                    self.dependency_links.insert(entry);
                    self.edge_targets.entry(edge.from).or_default().insert(dir);
                }
                continue;
            };
            if let Some(LocalSource::Link(target)) = &pkg.local_source {
                let expected = std::fs::canonicalize(self.layout.root.join(target));
                if expected.is_ok_and(|expected| expected == dir) {
                    // Importers are all in `project_dirs` by now.
                    if self.project_dirs.insert(dir.clone()) {
                        self.linked_dirs.insert(dir.clone());
                    }
                    self.edge_targets.entry(edge.from).or_default().insert(dir);
                    self.dependency_links.insert(entry);
                    self.report
                        .unverified
                        .insert(label(pkg), UnverifiedReason::LocalSource);
                } else {
                    self.report.fail(
                        &edge.owner,
                        &entry,
                        format!("link does not point at {}", target.display()),
                    );
                }
                continue;
            }
            if self.layout.isolated && !self.is_virtual_store_entry(&dir, pkg, &edge.dep_path) {
                self.report.fail(
                    &edge.owner,
                    &entry,
                    format!(
                        "link points to {}, not the virtual store entry of {}",
                        dir.display(),
                        label(pkg)
                    ),
                );
                continue;
            }
            if !self.layout.isolated && !dir.starts_with(&self.layout.root) {
                self.report.fail(
                    &edge.owner,
                    &entry,
                    format!("link points outside the project, to {}", dir.display()),
                );
                continue;
            }
            self.dependency_links.insert(entry.clone());
            self.edge_targets
                .entry(edge.from.clone())
                .or_default()
                .insert(dir.clone());
            self.located
                .entry(dir.clone())
                .or_default()
                .insert(edge.dep_path.clone());
            if !seen.insert((dir.clone(), edge.dep_path.clone())) {
                continue;
            }
            // Yarn records optional edges only in `optional_dependencies`.
            let edges = pkg.dependencies.iter().chain(
                pkg.optional_dependencies
                    .iter()
                    .filter(|(name, _)| !pkg.dependencies.contains_key(*name)),
            );
            for (name, tail) in edges {
                let optional = pkg.optional_dependencies.contains_key(name);
                if (optional && options.no_optional) || pkg.bundled_dependencies.contains(name) {
                    continue;
                }
                queue.push_back(Edge {
                    from: dir.clone(),
                    owner: label(pkg),
                    name: name.clone(),
                    dep_path: format!("{name}@{tail}"),
                    optional,
                });
            }
        }
        Ok(())
    }

    /// The directory entry Node would load for `name` required from `from`.
    fn node_resolve(&self, from: &Path, name: &str) -> Option<PathBuf> {
        let modules_dirs = ["node_modules", self.layout.modules_dir.as_str()];
        from.ancestors()
            // As Node does: never `node_modules/node_modules`.
            .filter(|dir| dir.file_name().is_none_or(|n| n != "node_modules"))
            .flat_map(|dir| modules_dirs.iter().map(move |m| dir.join(m).join(name)))
            .find(|candidate| candidate.symlink_metadata().is_ok())
    }

    /// Whether `dir` is where the virtual store keeps `dep_path`.
    fn is_virtual_store_entry(&self, dir: &Path, pkg: &LockedPackage, dep_path: &str) -> bool {
        let expected = self
            .layout
            .aube_dir
            .join(dep_path_to_filename(dep_path, self.layout.max_length))
            .join("node_modules")
            .join(&pkg.name);
        let inside = |root: &Path| std::fs::canonicalize(root).is_ok_and(|r| dir.starts_with(r));
        std::fs::canonicalize(expected).is_ok_and(|expected| expected == dir)
            && (inside(&self.layout.aube_dir) || inside(&self.layout.global_dir))
    }

    fn check_files(&mut self) -> miette::Result<()> {
        let located: Vec<(PathBuf, String)> = self
            .located
            .iter()
            .flat_map(|(dir, dep_paths)| dep_paths.iter().map(move |d| (dir.clone(), d.clone())))
            .collect();
        let mut checked = HashSet::new();
        let mut mismatched = Vec::new();
        // The content of every file a verified package has executable. The
        // store file holding that content may carry the bit to equal files
        // of other packages: hardlinks share it, and copies and reflinks
        // take their mode from it.
        let mut executable_contents = HashSet::new();
        for (dir, dep_path) in located {
            let Some(pkg) = self.graph.packages.get(&dep_path) else {
                continue;
            };
            let name = label(pkg);
            if !checked.insert((dir.clone(), name.clone())) {
                continue;
            }
            if pkg.local_source.is_some() {
                self.report
                    .unverified
                    .insert(name, UnverifiedReason::LocalSource);
                continue;
            }
            let Some(expected) = &pkg.files else {
                self.report
                    .unverified
                    .insert(name, UnverifiedReason::NoFingerprint);
                continue;
            };

            let mut entries = Vec::new();
            let mut links = Vec::new();
            let mut skipped = Vec::new();
            self.read_tree(&dir, &dir, &mut entries, &mut links, &mut skipped)?;
            self.skipped_bin_dirs.extend(skipped);
            // Windows has no executable bit on disk; the lockfile says which
            // files had one.
            if cfg!(not(unix)) {
                for entry in &mut entries {
                    entry.executable = expected.executable_files.binary_search(&entry.path).is_ok();
                }
            }
            if links.is_empty() && fingerprint_of(&dir, &entries) == expected.fingerprint {
                executable_contents.extend(executable_hashes(&entries));
                self.report.verified.insert(name);
                continue;
            }
            mismatched.push(Mismatch {
                dir,
                pkg,
                name,
                entries,
                links,
                verified: false,
            });
        }

        // Retry packages that may differ only in inherited executable bits,
        // until no more verify, so the order they were read in can't matter.
        let mut command_inodes = None;
        loop {
            let mut progressed = false;
            for mismatch in &mut mismatched {
                let Some(expected) = &mismatch.pkg.files else {
                    continue;
                };
                if mismatch.verified
                    || !mismatch.links.is_empty()
                    || !mismatch.entries.iter().any(|e| e.executable)
                {
                    continue;
                }
                let commands = match &command_inodes {
                    Some(commands) => commands,
                    None => command_inodes.insert(self.command_inodes()?),
                };
                let mut unshared = mismatch.entries.clone();
                drop_inherited_modes(&mut unshared, &expected.executable_files, |entry| {
                    executable_contents.contains(&entry.hex_hash)
                        || file_id(&mismatch.dir.join(&entry.path))
                            .is_some_and(|id| commands.contains(&id))
                });
                if fingerprint_of(&mismatch.dir, &unshared) == expected.fingerprint {
                    executable_contents.extend(executable_hashes(&unshared));
                    self.report.verified.insert(mismatch.name.clone());
                    mismatch.verified = true;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }

        let mut store = None;
        for Mismatch {
            dir,
            pkg,
            name,
            entries,
            links,
            verified,
        } in mismatched
        {
            let Some(expected) = &pkg.files else {
                continue;
            };
            if verified {
                continue;
            }
            if expected.has_install_script
                && super::install::package_build_is_allowed(&self.layout.policy, pkg)
            {
                self.report.unverified.insert(name, UnverifiedReason::Built);
                continue;
            }
            if self.graph.patched_dependencies.contains_key(&name) {
                self.report
                    .unverified
                    .insert(name, UnverifiedReason::Patched);
                continue;
            }
            for link in links {
                self.report.fail(&name, &link, "unexpected symlink");
            }
            if fingerprint_of(&dir, &entries) != expected.fingerprint {
                self.name_changed_files(&dir, pkg, &entries, &expected.fingerprint, &mut store)?;
            }
        }
        Ok(())
    }

    /// Every file under `current`, leaving out other packages' directories
    /// and command links, which are checked on their own.
    fn read_tree(
        &self,
        base: &Path,
        current: &Path,
        entries: &mut Vec<FileEntry>,
        links: &mut Vec<PathBuf>,
        skipped_bin_dirs: &mut Vec<PathBuf>,
    ) -> miette::Result<()> {
        let read = std::fs::read_dir(current)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to read {}", current.display()))?;
        for entry in read {
            let entry = entry.into_diagnostic()?;
            let path = entry.path();
            let kind = entry.file_type().into_diagnostic()?;
            let Ok(relative) = path.strip_prefix(base) else {
                continue;
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            if kind.is_dir() && aube_store::is_bin_link_path(&format!("{relative}/")) {
                skipped_bin_dirs.push(current.to_path_buf());
                continue;
            }
            if kind.is_dir() {
                if !self.located.contains_key(&path) {
                    self.read_tree(base, &path, entries, links, skipped_bin_dirs)?;
                }
                continue;
            }
            if !kind.is_file() {
                if !self.dependency_links.contains(&path) {
                    links.push(path);
                }
                continue;
            }
            let content = std::fs::read(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read {}", path.display()))?;
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                entry.metadata().into_diagnostic()?.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            entries.push(FileEntry {
                path: relative,
                hex_hash: blake3::hash(&content).to_hex().to_string(),
                executable,
            });
        }
        Ok(())
    }

    /// Name the files that differ. A single digest can't, but the store's
    /// index can once its own fingerprint matches the committed one.
    fn name_changed_files(
        &mut self,
        dir: &Path,
        pkg: &LockedPackage,
        entries: &[FileEntry],
        fingerprint: &str,
        store: &mut Option<aube_store::Store>,
    ) -> miette::Result<()> {
        let name = label(pkg);
        let store = match store {
            Some(store) => store,
            None => store.insert(super::open_store(&self.layout.root)?),
        };
        let index = store
            .load_index(pkg.registry_name(), &pkg.version, pkg.integrity.as_deref())
            .filter(|index| {
                aube_store::index_files(index).is_ok_and(|f| f.fingerprint == fingerprint)
            });
        let before = self.report.failures.len();
        if let Some(index) = index {
            let installed: HashMap<&str, &FileEntry> =
                entries.iter().map(|e| (e.path.as_str(), e)).collect();
            for (path, entry) in &installed {
                match index.get(*path) {
                    None => self.report.fail(&name, &dir.join(path), "unexpected file"),
                    Some(stored) if stored.hex_hash != entry.hex_hash => {
                        self.report.fail(&name, &dir.join(path), "content changed")
                    }
                    Some(stored) if stored.executable && !entry.executable => {
                        self.report
                            .fail(&name, &dir.join(path), "executable bit changed")
                    }
                    Some(_) => {}
                }
            }
            for path in index.keys() {
                if !installed.contains_key(path.as_str()) && !aube_store::is_bin_link_path(path) {
                    self.report.fail(&name, &dir.join(path), "file is missing");
                }
            }
        }
        if self.report.failures.len() == before {
            self.report.fail(
                &name,
                dir,
                "files do not match the lockfile fingerprint (the store has no intact copy to name the file)",
            );
        }
        Ok(())
    }

    /// Every `node_modules` directory packages are loaded from.
    fn modules_dirs(&self) -> BTreeSet<PathBuf> {
        let mut dirs = BTreeSet::new();
        for dir in &self.project_dirs {
            dirs.insert(dir.join(&self.layout.modules_dir));
        }
        for (dir, dep_paths) in &self.located {
            let scoped = dep_paths.iter().any(|dep_path| {
                self.graph
                    .packages
                    .get(dep_path)
                    .is_some_and(|p| p.name.starts_with('@'))
            });
            let parent = if scoped {
                dir.parent().and_then(Path::parent)
            } else {
                dir.parent()
            };
            dirs.extend(parent.map(Path::to_path_buf));
            dirs.insert(dir.join("node_modules"));
        }
        if let Ok(hidden) = std::fs::canonicalize(self.layout.aube_dir.join("node_modules")) {
            dirs.insert(hidden);
        }
        if self.uses_global_store()
            && let Ok(global) = std::fs::canonicalize(&self.layout.global_dir)
        {
            dirs.insert(global.join("node_modules"));
        }
        dirs
    }

    /// Canonical `node_modules` directory → the `.aube/` paths leading to
    /// it.
    fn virtual_store_aliases(&self) -> HashMap<PathBuf, BTreeSet<PathBuf>> {
        let mut aliases: HashMap<PathBuf, BTreeSet<PathBuf>> = HashMap::new();
        for (dep_path, pkg) in &self.graph.packages {
            let modules = self
                .layout
                .aube_dir
                .join(dep_path_to_filename(dep_path, self.layout.max_length))
                .join("node_modules");
            for alias in [
                modules.clone(),
                modules.join(&pkg.name).join("node_modules"),
            ] {
                if let Ok(real) = std::fs::canonicalize(&alias) {
                    aliases.entry(real).or_default().insert(alias);
                }
            }
        }
        aliases
    }

    /// Anything Node could load that no dependency edge accounts for.
    fn check_extra_entries(&mut self) -> miette::Result<()> {
        let store = std::fs::canonicalize(&self.layout.aube_dir).ok();
        let occupied: HashSet<PathBuf> = self
            .located
            .keys()
            .flat_map(|dir| dir.ancestors().skip(1).map(Path::to_path_buf))
            .collect();
        for modules in self.modules_dirs() {
            // A package's own `node_modules` holds only what the hoisted
            // layout nests there; anything else is an unexpected file and
            // was reported with the package's contents.
            if modules
                .parent()
                .is_some_and(|p| self.located.contains_key(p))
                && !occupied.contains(&modules)
            {
                continue;
            }
            for (name, path) in package_entries(&modules)? {
                if is_metadata(&name, &path) || store.as_ref().is_some_and(|s| is_only(&path, s)) {
                    continue;
                }
                if name == ".prisma" && self.holds_built_prisma_client(&modules) {
                    self.report
                        .unverified
                        .insert(path.display().to_string(), UnverifiedReason::Built);
                    continue;
                }
                let Ok(dir) = std::fs::canonicalize(&path) else {
                    // Loads nothing.
                    continue;
                };
                let known = self.project_dirs.contains(&dir)
                    || self.graph.runtimes.contains_key(&name)
                    || self.located.get(&dir).is_some_and(|dep_paths| {
                        dep_paths.iter().any(|dep_path| {
                            self.graph
                                .packages
                                .get(dep_path)
                                .is_some_and(|p| p.name == name || p.registry_name() == name)
                        })
                    });
                // A link to a package the lockfile has is only expected
                // where a dependency or a hoisting setting puts it.
                let placed = !path.symlink_metadata().is_ok_and(|m| m.is_symlink())
                    || self.dependency_links.contains(&path)
                    || self.is_hoisted(&modules, &name);
                if !known || !placed {
                    let owner = modules.display().to_string();
                    self.report
                        .fail(&owner, &path, "package the lockfile does not put here");
                }
            }
        }
        Ok(())
    }

    /// Whether `modules/<name>` may link to `dir` with no dependency edge.
    fn is_hoisted(&self, modules: &Path, name: &str) -> bool {
        let is = |path: PathBuf| std::fs::canonicalize(path).is_ok_and(|path| path == modules);
        if self.graph.runtimes.contains_key(name) {
            return true;
        }
        // The hidden hoist directory, unless packages of other projects can
        // reach it: the linker removes a hoist inside the global virtual
        // store to keep projects apart.
        if is(self.layout.aube_dir.join("node_modules")) {
            return self.layout.hoist
                && aube_linker::public_hoist_matches(&self.layout.hoist_pattern, name)
                && (!self.uses_global_store()
                    || !std::fs::canonicalize(&self.layout.global_dir).is_ok_and(|global| {
                        std::fs::canonicalize(&self.layout.aube_dir)
                            .is_ok_and(|aube| global.starts_with(aube))
                    }));
        }
        // Workspace packages are never hoisted: each one is linked only
        // where a dependency edge puts it.
        is(self.layout.root.join(&self.layout.modules_dir))
            && (self.layout.shamefully_hoist
                || aube_linker::public_hoist_matches(&self.layout.public_hoist, name))
    }

    /// Whether packages are linked from the global virtual store.
    fn uses_global_store(&self) -> bool {
        std::fs::canonicalize(&self.layout.global_dir)
            .is_ok_and(|global| self.located.keys().any(|dir| dir.starts_with(&global)))
    }

    /// The directory of every package that may declare commands, with why
    /// its `package.json` can't be trusted, if it can't.
    fn command_packages(&self) -> Vec<(PathBuf, Option<UnverifiedReason>)> {
        let mut out: Vec<(PathBuf, Option<UnverifiedReason>)> = self
            .project_dirs
            .iter()
            .map(|dir| {
                let distrust = self
                    .linked_dirs
                    .contains(dir)
                    .then_some(UnverifiedReason::LocalSource);
                (dir.clone(), distrust)
            })
            .collect();
        for (dir, dep_paths) in &self.located {
            let packages: Vec<&LockedPackage> = dep_paths
                .iter()
                .filter_map(|d| self.graph.packages.get(d))
                .collect();
            let distrust = packages
                .iter()
                .find_map(|pkg| self.report.unverified.get(&label(pkg)).cloned());
            out.push((dir.clone(), distrust));
            for pkg in packages {
                out.extend(
                    pkg.bundled_dependencies
                        .iter()
                        .map(|name| (dir.join("node_modules").join(name), distrust)),
                );
            }
        }
        out
    }

    /// `(command, target, distrust)` of every declared command.
    fn declared_commands(&self) -> miette::Result<Vec<Declaration>> {
        let mut out = Vec::new();
        for (dir, distrust) in self.command_packages() {
            let Some(manifest) = read_manifest(&dir) else {
                continue;
            };
            let files = bin_dir_files(&dir, &manifest)?;
            let package = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            for (command, path) in
                aube_store::declared_bins(&manifest, files.iter().map(String::as_str))
            {
                let target = dir.join(path);
                let target = std::fs::canonicalize(&target).unwrap_or(target);
                out.push(Declaration {
                    command,
                    contained: target.starts_with(&package),
                    package: package.clone(),
                    target,
                    distrust,
                });
            }
        }
        Ok(out)
    }

    /// The files a hardlink can have inherited an executable bit from: the
    /// ones packages run as their own commands.
    ///
    /// Only an actual hardlink counts, and only to a file inside the package
    /// declaring it, so a doctored `package.json` can't excuse a mode change
    /// in another package.
    fn command_inodes(&self) -> miette::Result<HashSet<(u64, u64)>> {
        Ok(self
            .declared_commands()?
            .into_iter()
            .filter(|declared| declared.contained)
            .filter_map(|declared| file_id(&declared.target))
            .collect())
    }

    /// `@prisma/client`'s install script generates `.prisma/` beside it, which
    /// is build output rather than a package.
    fn holds_built_prisma_client(&self, modules: &Path) -> bool {
        let client = modules.join("@prisma").join("client");
        let Ok(client) = std::fs::canonicalize(client) else {
            return false;
        };
        self.located.get(&client).is_some_and(|dep_paths| {
            dep_paths
                .iter()
                .filter_map(|d| self.graph.packages.get(d))
                .any(|pkg| {
                    pkg.files.as_ref().is_some_and(|f| f.has_install_script)
                        && super::install::package_build_is_allowed(&self.layout.policy, pkg)
                })
        })
    }

    /// Every command in a `.bin` must run a declared bin of a package that
    /// directory exposes: one in it, one its owner depends on, or the owner.
    fn check_bins(&mut self, bins_node: Option<&Path>) -> miette::Result<()> {
        let declarations = self.declared_commands()?;

        let mut modules_dirs = self.modules_dirs();
        modules_dirs.extend(self.located.keys().map(|dir| dir.join("node_modules")));
        modules_dirs.extend(self.skipped_bin_dirs.iter().cloned());
        let hidden = self.layout.aube_dir.join("node_modules");
        let aliases = self.virtual_store_aliases();
        for modules in modules_dirs {
            let bin_dir = modules.join(".bin");
            // Shims are written relative to the `.aube/` path of the
            // directory, which under the global virtual store differs from
            // where it really is.
            let mut views = vec![bin_dir.clone()];
            views.extend(
                aliases
                    .get(&modules)
                    .into_iter()
                    .flatten()
                    .map(|alias| alias.join(".bin")),
            );
            let commands = command_entries(&bin_dir)?;
            if commands.is_empty() {
                continue;
            }
            // The packages whose commands this directory may expose. Its
            // entries are placement-checked on their own.
            let mut sources: HashSet<PathBuf> = package_entries(&modules)?
                .into_iter()
                .filter_map(|(_, path)| std::fs::canonicalize(path).ok())
                .collect();
            if let Some(owner) = modules.parent() {
                sources.insert(owner.to_path_buf());
                sources.extend(self.edge_targets.get(owner).into_iter().flatten().cloned());
            }
            // A package's bundled dependencies expose their commands with it.
            let bundled: Vec<PathBuf> = sources
                .iter()
                .filter_map(|dir| Some((dir, self.located.get(dir)?)))
                .flat_map(|(dir, dep_paths)| {
                    dep_paths
                        .iter()
                        .filter_map(|d| self.graph.packages.get(d))
                        .flat_map(|pkg| pkg.bundled_dependencies.iter())
                        .filter_map(|name| {
                            std::fs::canonicalize(dir.join("node_modules").join(name)).ok()
                        })
                })
                .collect();
            sources.extend(bundled);
            // Command name → the files it may run, and why that declaration
            // is not to be trusted. A trusted declaration wins.
            let mut allowed: Allowed = HashMap::new();
            for declared in declarations.iter().filter(|d| sources.contains(&d.package)) {
                let slot = allowed
                    .entry(declared.command.clone())
                    .or_default()
                    .entry(declared.target.clone())
                    .or_insert(declared.distrust);
                if declared.distrust.is_none() {
                    *slot = None;
                }
            }
            for (command, path) in commands {
                match check_command(&views, &command, &path, &hidden, &allowed, bins_node) {
                    Command::Declared => {}
                    Command::Unverified(reason) => {
                        self.report
                            .unverified
                            .insert(path.display().to_string(), reason);
                    }
                    Command::Wrong(problem) => {
                        let owner = modules.display().to_string();
                        self.report.fail(&owner, &path, problem);
                    }
                }
            }
        }
        Ok(())
    }
}

type Allowed = HashMap<String, HashMap<PathBuf, Option<UnverifiedReason>>>;

enum Command {
    Declared,
    Unverified(UnverifiedReason),
    Wrong(String),
}

/// The entries of `dir`, none when it isn't a directory. Any other failure is
/// an error: a directory that can't be listed can't be vouched for.
fn entries_of(dir: &Path) -> miette::Result<Vec<std::fs::DirEntry>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok(Vec::new()),
        Err(e) => {
            return Err(e)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read {}", dir.display()));
        }
    };
    read.map(|entry| {
        entry
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to read {}", dir.display()))
    })
    .collect()
}

/// Files under the manifest's `directories.bin`, relative to `dir`.
fn bin_dir_files(dir: &Path, manifest: &serde_json::Value) -> miette::Result<Vec<String>> {
    let Some(bin_dir) = manifest
        .pointer("/directories/bin")
        .and_then(|v| v.as_str())
    else {
        return Ok(Vec::new());
    };
    let bin_dir = bin_dir.trim_start_matches("./").trim_end_matches('/');
    Ok(entries_of(&dir.join(bin_dir))?
        .iter()
        .map(|e| format!("{bin_dir}/{}", e.file_name().to_string_lossy()))
        .collect())
}

/// Whether the entry is something a package manager keeps in a
/// `node_modules`. Anything else, dot directories included, must be a package
/// the lockfile puts there.
fn is_metadata(name: &str, path: &Path) -> bool {
    let embedder = aube_util::embedder();
    let Some(hidden) = name.strip_prefix('.') else {
        return false;
    };
    if hidden == "bin"
        || hidden
            .strip_prefix(embedder.name)
            .is_some_and(|suffix| suffix == "-state")
    {
        return true;
    }
    // An install with another `virtualStoreDir` can leave package
    // directories here. Without a file of its own it cannot be required.
    if hidden == embedder.name {
        return entries_of(path).is_ok_and(|entries| {
            entries
                .iter()
                .all(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        });
    }
    path.is_file()
        && (matches!(
            hidden,
            "DS_Store" | "modules.yaml" | "package-lock.json" | "yarn-integrity"
        ) || hidden == embedder.lockfile_basename
            || hidden
                .strip_prefix(embedder.name)
                .is_some_and(|suffix| suffix == "-applied-patches.json")
            // The side-effects cache marker keeps this name for embedders too.
            || hidden.starts_with("aube-side-effects-cache-"))
}

/// Whether `path` is the virtual store, or a directory holding nothing but the
/// way to it.
fn is_only(path: &Path, store: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
    if real == store {
        return true;
    }
    if !store.starts_with(&real) {
        return false;
    }
    let children: Vec<_> = std::fs::read_dir(&real)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    matches!(children.as_slice(), [child] if is_only(&child.path(), store))
}

/// `(name, path)` of each entry of a `node_modules`, scopes expanded.
fn package_entries(modules: &Path) -> miette::Result<Vec<(String, PathBuf)>> {
    let list = |dir: &Path| -> miette::Result<Vec<(String, PathBuf)>> {
        Ok(entries_of(dir)?
            .into_iter()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect())
    };
    let mut out = Vec::new();
    for (name, path) in list(modules)? {
        if name.starts_with('@') && path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            out.extend(
                list(&path)?
                    .into_iter()
                    .map(|(inner, path)| (format!("{name}/{inner}"), path)),
            );
        } else {
            out.push((name, path));
        }
    }
    Ok(out)
}

/// `(command, path)` of each entry of a `.bin`, including `@scope/` ones.
fn command_entries(bin_dir: &Path) -> miette::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut pending = vec![(String::new(), bin_dir.to_path_buf())];
    while let Some((prefix, dir)) = pending.pop() {
        for entry in entries_of(&dir)? {
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().into_diagnostic()?.is_dir() {
                pending.push((format!("{name}/"), entry.path()));
            } else {
                out.push((name, entry.path()));
            }
        }
    }
    Ok(out)
}

/// Judge the `.bin` entry at `path`. `views` are the paths its directory is
/// reached by, the real one first.
fn check_command(
    views: &[PathBuf],
    command: &str,
    path: &Path,
    hidden_modules: &Path,
    allowed: &Allowed,
    bins_node: Option<&Path>,
) -> Command {
    let wrong = |problem: &str| Command::Wrong(problem.to_string());
    let Some(relative) = views.first().and_then(|dir| path.strip_prefix(dir).ok()) else {
        return wrong("command outside its directory");
    };
    // A target that doesn't exist runs nothing; one that does must be a
    // declared bin, however its path is read.
    let undeclared = |command: &str, targets: &[PathBuf]| -> Option<PathBuf> {
        targets
            .iter()
            .filter_map(|target| std::fs::canonicalize(target).ok())
            .find(|target| !allowed.get(command).is_some_and(|a| a.contains_key(target)))
    };
    let verdict = |command: &str, targets: &[PathBuf]| {
        targets
            .iter()
            .filter_map(|target| std::fs::canonicalize(target).ok())
            .find_map(|target| *allowed.get(command)?.get(&target)?)
            .map_or(Command::Declared, Command::Unverified)
    };
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        let (Some(parent), Ok(link)) = (path.parent(), std::fs::read_link(path)) else {
            return wrong("unreadable command link");
        };
        let targets = [parent.join(link)];
        return match undeclared(command, &targets) {
            Some(target) => Command::Wrong(format!("command links to {}", target.display())),
            None => verdict(command, &targets),
        };
    }
    // Windows writes `<name>`, `<name>.cmd` and `<name>.ps1`.
    let (base, shim_file) = if cfg!(windows) {
        let base = command
            .strip_suffix(".cmd")
            .or_else(|| command.strip_suffix(".ps1"))
            .unwrap_or(command);
        let file = base.rsplit('/').next().unwrap_or(base);
        (base, relative.with_file_name(format!("{file}.cmd")))
    } else {
        (command, relative.to_path_buf())
    };
    let mut targets = Vec::new();
    let mut intact = false;
    for view in views {
        let path = view.join(&shim_file);
        let target = if let Ok(Some(shim)) = aube_linker::sys::resolve_bin_shim(&path) {
            intact |= aube_linker::sys::bin_shim_is_intact(view, base, hidden_modules, bins_node);
            shim.target
        } else if cfg!(windows)
            && let Ok(Some(target)) = aube_linker::sys::resolve_direct_bin_shim(&path)
        {
            // A native executable's launcher holds nothing but its target.
            intact = true;
            target
        } else {
            return wrong("file that is not a command shim");
        };
        targets.push(aube_util::path::normalize_lexical(&target));
        targets.push(target);
    }
    if let Some(target) = undeclared(base, &targets) {
        return Command::Wrong(format!("command runs {}", target.display()));
    }
    if !intact {
        return wrong("command shim was modified");
    }
    verdict(base, &targets)
}

/// A package whose files did not match its fingerprint on the first read.
struct Mismatch<'a> {
    dir: PathBuf,
    pkg: &'a LockedPackage,
    name: String,
    entries: Vec<FileEntry>,
    links: Vec<PathBuf>,
    verified: bool,
}

fn fingerprint_of(dir: &Path, entries: &[FileEntry]) -> String {
    aube_store::files_fingerprint(entries, |path| {
        let bytes = std::fs::read(dir.join(path)).ok()?;
        serde_json::from_slice(&bytes).ok()
    })
}

fn executable_hashes(entries: &[FileEntry]) -> impl Iterator<Item = String> + '_ {
    entries
        .iter()
        .filter(|entry| entry.executable)
        .map(|entry| entry.hex_hash.clone())
}

/// A command a package's `package.json` declares.
struct Declaration {
    command: String,
    target: PathBuf,
    /// Why that `package.json` can't be trusted, if it can't.
    distrust: Option<UnverifiedReason>,
    /// Whether `target` is inside the declaring package.
    contained: bool,
    /// The declaring package's canonical directory.
    package: PathBuf,
}

/// Identifies a file on disk, so that hardlinks compare equal. `None` where
/// executable bits don't exist anyway.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A file sharing a hardlink with a command picked up its executable bit.
/// Drop the bit where the lockfile does not record one; a bit that is missing
/// on disk stays missing.
fn drop_inherited_modes(
    entries: &mut [FileEntry],
    recorded: &[String],
    inherited: impl Fn(&FileEntry) -> bool,
) {
    for entry in entries {
        if inherited(entry) {
            entry.executable &= recorded.binary_search(&entry.path).is_ok();
        }
    }
}

/// The lockfile directory and this project's importer key in it, honoring
/// `lockfileDir` as install does.
fn lockfile_location(
    root: &Path,
    manifest: &aube_manifest::PackageJson,
) -> miette::Result<(PathBuf, String)> {
    super::with_settings_ctx(root, |ctx| {
        super::install::resolve_lockfile_location(root, manifest, ctx)
    })
}

fn read_lockfile(
    root: &Path,
    (dir, importer_key): &(PathBuf, String),
    manifest: &aube_manifest::PackageJson,
) -> Result<(LockfileGraph, LockfileKind), aube_lockfile::Error> {
    let (options, selected) = super::with_settings_ctx(root, |ctx| {
        (
            aube_lockfile::ParseOptions {
                strict_store_integrity: aube_settings::resolved::strict_store_integrity(ctx),
            },
            super::selected_lockfile_kind_with_ctx(ctx).ok().flatten(),
        )
    });
    super::install::parse_lockfile_dir_remapped_with_kind_and_options(
        dir,
        importer_key,
        manifest,
        options,
        selected,
    )
}

/// `spawn_blocking` that keeps the environment an embedder scoped to this
/// task, which settings are resolved from.
async fn blocking<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> miette::Result<R> {
    let env = aube_util::env::scoped();
    tokio::task::spawn_blocking(move || match env {
        Some(env) => aube_util::env::sync_scope(env, f),
        None => f(),
    })
    .await
    .into_diagnostic()
}

/// [`read_lockfile`] off the async worker.
async fn read_lockfile_blocking(
    root: &Path,
    location: &(PathBuf, String),
    manifest: &aube_manifest::PackageJson,
) -> miette::Result<Result<(LockfileGraph, LockfileKind), aube_lockfile::Error>> {
    let (root, location, manifest) = (root.to_path_buf(), location.clone(), manifest.clone());
    blocking(move || read_lockfile(&root, &location, &manifest)).await
}

/// Add the missing `filesFingerprint` of every registry package to the
/// project's `aube-lock.yaml`, downloading each tarball and checking it
/// against `integrity`. The store is not consulted. Returns how many
/// lockfile packages gained one.
pub async fn record_file_fingerprints(root: &Path) -> miette::Result<usize> {
    let lock = super::take_project_lock(root)?;
    let manifest = super::load_manifest_or_default(root)?;
    let location = lockfile_location(root, &manifest)?;
    record_missing(root, &location, NetworkMode::Online, None, Some(lock)).await
}

/// Where an install wants fingerprints recorded once it is done.
pub(crate) struct RecordPlan {
    location: (PathBuf, String),
}

/// `None` unless `lockfileFileFingerprints` asks for recording and the
/// install uses a lockfile at all.
pub(crate) fn plan_recording(
    ctx: &aube_settings::ResolveCtx<'_>,
    lockfile_dir: &Path,
    importer_key: &str,
) -> Option<RecordPlan> {
    (aube_settings::resolved::lockfile_file_fingerprints(ctx)
        && aube_settings::resolved::lockfile(ctx))
    .then(|| RecordPlan {
        location: (lockfile_dir.to_path_buf(), importer_key.to_string()),
    })
}

/// After an install that may have written the lockfile: record what is
/// missing.
pub(crate) async fn record_after_install(
    root: &Path,
    plan: &RecordPlan,
    network: NetworkMode,
    control: &super::install::InstallControl,
) -> miette::Result<()> {
    let manifest = super::load_manifest_or_default(root)?;
    match read_lockfile_blocking(root, &plan.location, &manifest).await? {
        Ok((_, LockfileKind::Aube)) => {}
        // Nothing to record into.
        Ok(_) | Err(aube_lockfile::Error::NotFound(_)) => return Ok(()),
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to read the lockfile");
        }
    }
    if aube_store::store_rewrites_content() {
        return Ok(());
    }
    // The install holds the project lock for as long as it runs.
    record_missing(root, &plan.location, network, Some(control), None).await?;
    Ok(())
}

async fn record_missing(
    root: &Path,
    location: &(PathBuf, String),
    network: NetworkMode,
    control: Option<&super::install::InstallControl>,
    lock: Option<super::ProjectLock>,
) -> miette::Result<usize> {
    let manifest = super::load_manifest_or_default(root)?;
    let (mut graph, kind) = read_lockfile_blocking(root, location, &manifest)
        .await?
        .map_err(miette::Report::new)
        .wrap_err("failed to read the lockfile")?;
    if kind != LockfileKind::Aube {
        return Err(miette!(
            "fingerprints are only recorded in {}, and this project uses {}",
            aube_util::embedder().lockfile_basename,
            kind.filename()
        ));
    }
    if aube_store::store_rewrites_content() {
        return Err(miette!(
            "fingerprints cannot be recorded while store compression is enabled"
        ));
    }

    // One download per tarball, however many peer contexts share it.
    let mut wanted: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for pkg in graph.packages.values() {
        if pkg.local_source.is_none()
            && pkg.files.is_none()
            && let Some(integrity) = &pkg.integrity
        {
            wanted.insert(integrity.clone(), pkg.clone());
        }
    }
    if wanted.is_empty() {
        return Ok(0);
    }
    if network == NetworkMode::Offline {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_FILES_FINGERPRINT_SKIPPED,
            "offline: {} package(s) have no filesFingerprint; run `{}` with network access",
            wanted.len(),
            aube_util::cmd("verify --record")
        );
        return Ok(0);
    }

    let scratch = tempfile::tempdir().into_diagnostic()?;
    let store =
        Arc::new(aube_store::Store::with_root(scratch.path().join("files")).into_diagnostic()?);
    let client = Arc::new(super::make_client(root).with_network_mode(network));
    let permits = Arc::new(tokio::sync::Semaphore::new(16));
    let mut tasks = tokio::task::JoinSet::new();
    for (integrity, pkg) in wanted {
        let (store, client, permits) = (store.clone(), client.clone(), permits.clone());
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.into_diagnostic()?;
            let name = label(&pkg);
            let url = pkg
                .tarball_url
                .clone()
                .unwrap_or_else(|| client.tarball_url(pkg.registry_name(), &pkg.version));
            let bytes = client
                .fetch_tarball_bytes(&url, false)
                .await
                .map_err(|e| miette!("failed to fetch {name}: {e}"))?;
            tokio::task::spawn_blocking(move || {
                aube_store::verify_integrity(&bytes, &integrity)
                    .map_err(|e| miette!("{name}: {e}"))?;
                let index = store
                    .import_tarball(&bytes)
                    .map_err(|e| miette!("failed to read {name}: {e}"))?;
                let files = aube_store::index_files(&index)
                    .map_err(|e| miette!("failed to fingerprint {name}: {e}"))?;
                Ok::<_, miette::Report>((
                    integrity,
                    aube_lockfile::package_files::PackageFiles {
                        fingerprint: files.fingerprint,
                        has_install_script: files.has_install_script,
                        executable_files: files.executable_files,
                    },
                ))
            })
            .await
            .into_diagnostic()?
        });
    }
    let mut recorded = HashMap::new();
    loop {
        let next = match control {
            Some(control) => tokio::select! {
                next = tasks.join_next() => next,
                // Dropping the set aborts the downloads.
                () = control.cancelled() => return control.check_cancelled().map(|()| 0),
            },
            None => tasks.join_next().await,
        };
        let Some(result) = next else {
            break;
        };
        let (integrity, files) = result.into_diagnostic()??;
        recorded.insert(integrity, files);
    }
    if let Some(control) = control {
        control.check_cancelled()?;
    }

    let mut count = 0;
    for pkg in graph.packages.values_mut() {
        if pkg.local_source.is_none()
            && pkg.files.is_none()
            && let Some(files) = pkg.integrity.as_ref().and_then(|i| recorded.get(i))
        {
            pkg.files = Some(files.clone());
            count += 1;
        }
    }
    let (lockfile_dir, importer_key) = location.clone();
    blocking(move || {
        // The write outlives a caller that stops waiting for it, so it
        // keeps the project lock until the file is replaced.
        let _lock = lock;
        super::install::write_lockfile_dir_remapped(
            &lockfile_dir,
            &importer_key,
            &graph,
            &manifest,
            LockfileKind::Aube,
        )
    })
    .await?
    .map_err(miette::Report::new)
    .wrap_err("failed to write lockfile")?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    #[test]
    fn inherited_modes_are_dropped_and_missing_ones_stay_missing() {
        let entry = |path: &str, executable| aube_store::FileEntry {
            path: path.to_string(),
            hex_hash: "same".to_string(),
            executable,
        };
        // `lost` should be executable and isn't; `twin` shouldn't be and is.
        let mut entries = [
            entry("kept", true),
            entry("lost", false),
            entry("twin", true),
        ];
        super::drop_inherited_modes(
            &mut entries,
            &["kept".to_string(), "lost".to_string()],
            |_| true,
        );
        assert_eq!(entries.map(|e| e.executable), [true, false, false]);
    }

    #[tokio::test]
    async fn blocking_work_sees_the_scoped_environment() {
        let env = vec![("AUBE_VERIFY_SCOPE_TEST".to_string(), "scoped".to_string())];
        let seen = aube_util::env::scope(env.into(), async {
            super::blocking(|| aube_util::env::var("AUBE_VERIFY_SCOPE_TEST")).await
        })
        .await
        .unwrap();
        assert_eq!(seen.as_deref(), Some("scoped"));
    }
}
