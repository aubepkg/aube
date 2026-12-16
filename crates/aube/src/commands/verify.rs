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

    let report = verify(
        &root,
        VerifyOptions {
            prod: args.prod,
            no_optional: args.no_optional,
            bins_node: None,
        },
    )?;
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
    let manifest = super::load_manifest(&root.join("package.json"))?;
    let graph = super::parse_lockfile(&root, &manifest)
        .map_err(miette::Report::new)
        .wrap_err("failed to read the lockfile")?;
    let (workspace, _) = aube_manifest::workspace::load_both(&root)
        .into_diagnostic()
        .wrap_err("failed to load workspace config")?;
    let layout = super::with_settings_ctx(&root, |ctx| {
        let (policy, _warnings) = super::install::build_policy_from_sources(
            &manifest,
            &workspace,
            false,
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
        })
    })?;

    let mut walk = Walk {
        layout: &layout,
        graph: &graph,
        report: VerifyReport::default(),
        located: BTreeMap::new(),
        dependency_links: HashSet::new(),
        project_dirs: BTreeSet::new(),
    };
    walk.resolve_edges(&options)?;
    walk.check_files()?;
    walk.check_extra_entries();
    walk.check_bins(options.bins_node.as_deref());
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
}

struct Walk<'a> {
    layout: &'a Layout,
    graph: &'a LockfileGraph,
    report: VerifyReport,
    /// Canonical package directory → dep_paths resolved to it.
    located: BTreeMap<PathBuf, BTreeSet<String>>,
    /// The entries dependency edges resolved through.
    dependency_links: HashSet<PathBuf>,
    /// Importers, workspace packages and `link:` targets: project source.
    project_dirs: BTreeSet<PathBuf>,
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
                }
                continue;
            };
            if let Some(LocalSource::Link(target)) = &pkg.local_source {
                let expected = std::fs::canonicalize(self.layout.root.join(target));
                if expected.is_ok_and(|expected| expected == dir) {
                    self.project_dirs.insert(dir);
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
            self.located
                .entry(dir.clone())
                .or_default()
                .insert(edge.dep_path.clone());
            if !seen.insert((dir.clone(), edge.dep_path.clone())) {
                continue;
            }
            for (name, tail) in &pkg.dependencies {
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
        let mut store = None;
        let located: Vec<(PathBuf, String)> = self
            .located
            .iter()
            .flat_map(|(dir, dep_paths)| dep_paths.iter().map(move |d| (dir.clone(), d.clone())))
            .collect();
        let mut checked = HashSet::new();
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
            let patched = self.graph.patched_dependencies.contains_key(&name);
            let Some(expected) = &pkg.files else {
                self.report
                    .unverified
                    .insert(name, UnverifiedReason::NoFingerprint);
                continue;
            };

            let mut entries = Vec::new();
            let mut links = Vec::new();
            self.read_tree(&dir, &dir, &mut entries, &mut links)?;
            if cfg!(not(unix)) {
                restore_executable_bits(&mut entries, pkg, &mut store, &self.layout.root)?;
            }
            let actual = aube_store::files_fingerprint(&entries, |path| {
                let bytes = std::fs::read(dir.join(path)).ok()?;
                serde_json::from_slice(&bytes).ok()
            });
            if links.is_empty() && actual == expected.fingerprint {
                self.report.verified.insert(name);
                continue;
            }
            if expected.has_install_script
                && super::install::package_build_is_allowed(&self.layout.policy, pkg)
            {
                self.report.unverified.insert(name, UnverifiedReason::Built);
                continue;
            }
            if patched {
                self.report
                    .unverified
                    .insert(name, UnverifiedReason::Patched);
                continue;
            }
            for link in links {
                self.report.fail(&name, &link, "unexpected symlink");
            }
            if actual != expected.fingerprint {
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
            if aube_store::is_bin_link_path(&format!("{relative}/")) {
                continue;
            }
            if kind.is_dir() {
                if !self.located.contains_key(&path) {
                    self.read_tree(base, &path, entries, links)?;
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
        if let Ok(global) = std::fs::canonicalize(&self.layout.global_dir)
            && self.located.keys().any(|dir| dir.starts_with(&global))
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
    fn check_extra_entries(&mut self) {
        let store = std::fs::canonicalize(&self.layout.aube_dir).ok();
        for modules in self.modules_dirs() {
            // A package's own `node_modules` holds only what the hoisted
            // layout nests there; anything else is an unexpected file and
            // was reported with the package's contents.
            if modules
                .parent()
                .is_some_and(|p| self.located.contains_key(p))
                && !self.located.keys().any(|dir| dir.starts_with(&modules))
            {
                continue;
            }
            for (name, path) in package_entries(&modules) {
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
                if !known {
                    let owner = modules.display().to_string();
                    self.report
                        .fail(&owner, &path, "package the lockfile does not put here");
                }
            }
        }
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

    /// Every command in a `.bin` must run a declared bin of a checked package.
    fn check_bins(&mut self, bins_node: Option<&Path>) {
        // Command name → the files it may run.
        let mut allowed: HashMap<String, HashSet<PathBuf>> = HashMap::new();
        let mut package_dirs: Vec<PathBuf> = self
            .located
            .keys()
            .chain(&self.project_dirs)
            .cloned()
            .collect();
        for (dir, dep_paths) in &self.located {
            for pkg in dep_paths.iter().filter_map(|d| self.graph.packages.get(d)) {
                package_dirs.extend(
                    pkg.bundled_dependencies
                        .iter()
                        .map(|name| dir.join("node_modules").join(name)),
                );
            }
        }
        for dir in &package_dirs {
            let Some(manifest) = read_manifest(dir) else {
                continue;
            };
            let files = bin_dir_files(dir, &manifest);
            for (command, path) in
                aube_store::declared_bins(&manifest, files.iter().map(String::as_str))
            {
                let target = dir.join(path);
                let target = std::fs::canonicalize(&target).unwrap_or(target);
                allowed.entry(command).or_default().insert(target);
            }
        }

        let mut modules_dirs = self.modules_dirs();
        modules_dirs.extend(self.located.keys().map(|dir| dir.join("node_modules")));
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
            for (command, path) in command_entries(&bin_dir) {
                let problem = check_command(&views, &command, &path, &hidden, &allowed, bins_node);
                if let Some(problem) = problem {
                    let owner = modules.display().to_string();
                    self.report.fail(&owner, &path, problem);
                }
            }
        }
    }
}

/// Files under the manifest's `directories.bin`, relative to `dir`.
fn bin_dir_files(dir: &Path, manifest: &serde_json::Value) -> Vec<String> {
    let Some(bin_dir) = manifest
        .pointer("/directories/bin")
        .and_then(|v| v.as_str())
    else {
        return Vec::new();
    };
    let bin_dir = bin_dir.trim_start_matches("./").trim_end_matches('/');
    let Ok(read) = std::fs::read_dir(dir.join(bin_dir)) else {
        return Vec::new();
    };
    read.flatten()
        .map(|e| format!("{bin_dir}/{}", e.file_name().to_string_lossy()))
        .collect()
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
        return std::fs::read_dir(path).is_ok_and(|entries| {
            entries
                .flatten()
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
fn package_entries(modules: &Path) -> Vec<(String, PathBuf)> {
    let list = |dir: &Path| -> Vec<(String, PathBuf)> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect()
    };
    let mut out = Vec::new();
    for (name, path) in list(modules) {
        if name.starts_with('@') && path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            out.extend(
                list(&path)
                    .into_iter()
                    .map(|(inner, path)| (format!("{name}/{inner}"), path)),
            );
        } else {
            out.push((name, path));
        }
    }
    out
}

/// `(command, path)` of each entry of a `.bin`, including `@scope/` ones.
fn command_entries(bin_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut pending = vec![(String::new(), bin_dir.to_path_buf())];
    while let Some((prefix, dir)) = pending.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push((format!("{name}/"), entry.path()));
            } else {
                out.push((name, entry.path()));
            }
        }
    }
    out
}

/// What is wrong with the `.bin` entry at `path`, if anything. `views` are
/// the paths its directory is reached by, the real one first.
fn check_command(
    views: &[PathBuf],
    command: &str,
    path: &Path,
    hidden_modules: &Path,
    allowed: &HashMap<String, HashSet<PathBuf>>,
    bins_node: Option<&Path>,
) -> Option<String> {
    let bin_dir = views.first()?;
    let relative = path.strip_prefix(bin_dir).ok()?;
    // A target that doesn't exist runs nothing; one that does must be a
    // declared bin, however its path is read.
    let undeclared = |command: &str, targets: &[PathBuf]| -> Option<PathBuf> {
        targets
            .iter()
            .filter_map(|target| std::fs::canonicalize(target).ok())
            .find(|target| !allowed.get(command).is_some_and(|a| a.contains(target)))
    };
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        let target = path.parent()?.join(std::fs::read_link(path).ok()?);
        return undeclared(command, &[target])
            .map(|target| format!("command links to {}", target.display()));
    }
    // Windows writes `<name>`, `<name>.cmd` and `<name>.ps1`.
    let (base, shim_file) = if cfg!(windows) {
        let base = command
            .strip_suffix(".cmd")
            .or_else(|| command.strip_suffix(".ps1"))
            .unwrap_or(command);
        (
            base,
            relative.with_file_name(format!("{}.cmd", base.rsplit('/').next()?)),
        )
    } else {
        (command, relative.to_path_buf())
    };
    let mut targets = Vec::new();
    let mut intact = false;
    for view in views {
        let Ok(Some(shim)) = aube_linker::sys::resolve_bin_shim(&view.join(&shim_file)) else {
            return Some("file that is not a command shim".to_string());
        };
        targets.push(aube_util::path::normalize_lexical(&shim.target));
        targets.push(shim.target);
        intact |= aube_linker::sys::bin_shim_is_intact(view, base, hidden_modules, bins_node);
    }
    if let Some(target) = undeclared(base, &targets) {
        return Some(format!("command runs {}", target.display()));
    }
    (!intact).then(|| "command shim was modified".to_string())
}

/// Windows has no executable bit on disk; take the tarball's from the store.
/// A wrong value only makes the fingerprint disagree.
fn restore_executable_bits(
    entries: &mut [FileEntry],
    pkg: &LockedPackage,
    store: &mut Option<aube_store::Store>,
    root: &Path,
) -> miette::Result<()> {
    let store = match store {
        Some(store) => store,
        None => store.insert(super::open_store(root)?),
    };
    let Some(index) = store.load_index(pkg.registry_name(), &pkg.version, pkg.integrity.as_deref())
    else {
        return Ok(());
    };
    for entry in entries {
        entry.executable = index.get(&entry.path).is_some_and(|f| f.executable);
    }
    Ok(())
}

/// Add the missing `filesFingerprint` of every registry package to the
/// `aube-lock.yaml` at `root`, downloading each tarball and checking it
/// against `integrity`. The store is not consulted. Returns how many
/// lockfile packages gained one.
pub async fn record_file_fingerprints(root: &Path) -> miette::Result<usize> {
    let _lock = super::take_project_lock(root)?;
    record_missing(root, root, NetworkMode::Online).await
}

/// After an install that may have written the lockfile: record what is
/// missing, when `lockfileFileFingerprints` asks for it.
pub(crate) async fn record_after_install(root: &Path, network: NetworkMode) -> miette::Result<()> {
    if !super::with_settings_ctx(root, aube_settings::resolved::lockfile_file_fingerprints) {
        return Ok(());
    }
    let manifest = super::load_manifest(&root.join("package.json"))?;
    let lockfile_dir = super::with_settings_ctx(root, |ctx| {
        super::install::resolve_active_lockfile_dir(root, &manifest, ctx)
    })?;
    match super::parse_lockfile_with_kind(&lockfile_dir, &manifest) {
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
    record_missing(root, &lockfile_dir, network).await?;
    Ok(())
}

async fn record_missing(
    root: &Path,
    lockfile_dir: &Path,
    network: NetworkMode,
) -> miette::Result<usize> {
    let manifest = super::load_manifest(&root.join("package.json"))?;
    let (mut graph, kind) = super::parse_lockfile_with_kind(lockfile_dir, &manifest)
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
                    },
                ))
            })
            .await
            .into_diagnostic()?
        });
    }
    let mut recorded = HashMap::new();
    while let Some(result) = tasks.join_next().await {
        let (integrity, files) = result.into_diagnostic()??;
        recorded.insert(integrity, files);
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
    aube_lockfile::write_lockfile_as(lockfile_dir, &graph, &manifest, LockfileKind::Aube)
        .map_err(miette::Report::new)
        .wrap_err("failed to write lockfile")?;
    Ok(count)
}
