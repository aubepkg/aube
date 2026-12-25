//! `aube diff`: what changed between two published versions of a package.
//!
//! Flags and output follow `npm diff`. Packages are downloaded, checked and
//! unpacked as in an install, but into a temporary store, so that looking at
//! a release never supplies files to a later install. Nothing in them is ever
//! run. Their contents are untrusted, so characters that a terminal
//! would act on or hide are spelled out, and anything left out of the diff is
//! named.

use super::{make_client, packument_full_cache_dir, resolve_version, split_name_spec};
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_registry::client::RegistryClient;
use aube_store::{PackageIndex, Store, StoredFile};
use aube_util::terminal::escape;
use clx::style;
use miette::{Context, IntoDiagnostic, miette};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Write as _;
use std::ops::Range;
use std::path::Path;

pub const AFTER_LONG_HELP: &str = "\
Examples:

  # What would change if the installed react moved to 19.0.0
  $ aube diff --diff=react@19.0.0

  # The newest react that package.json allows
  $ aube diff --diff=react

  # Any two published versions, installed or not
  $ aube diff --diff=react@18.3.0 --diff=react@18.3.1
  $ aube diff --diff=react@18.3.0 --diff=18.3.1

  # Only some files, or only their names
  $ aube diff --diff=react@19.0.0 package.json 'cjs/*.js'
  $ aube diff --diff=react@19.0.0 --diff-name-only
";

/// Files above this size are named instead of compared.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// So are files with more lines. The comparison keeps tens of bytes for each
/// line, which for a file of only newlines is far more than the file itself.
const MAX_FILE_LINES: usize = 1_000_000;
/// Longer lines are cut, which keeps minified bundles from flooding the output.
const MAX_LINE_CHARS: usize = 1000;
/// Steps the line comparison may take on one file. Two large files with
/// little in common would otherwise take minutes.
const MAX_COMPARE_STEPS: usize = 50_000_000;

#[derive(Debug, usage_rs::Args)]
pub struct DiffArgs {
    /// Files to show, as names, directories or globs.
    ///
    /// A glob that starts with `*` and has no slash matches in every
    /// directory. Shows all files by default.
    pub paths: Vec<String>,

    /// Published package version to compare.
    ///
    /// Give it twice to compare two versions; the second one can be a bare
    /// version. Given once, the installed version is compared with this one,
    /// and a bare name means the newest version that package.json and the
    /// `minimumReleaseAge` setting allow.
    #[usage(long, value_name = "SPEC")]
    pub diff: Vec<String>,

    /// Prefix for files of the second version
    #[usage(long, value_name = "PREFIX", default = "b/")]
    pub diff_dst_prefix: String,

    /// Ignore whitespace when comparing lines
    #[usage(long)]
    pub diff_ignore_all_space: bool,

    /// Print only the names of the changed files
    #[usage(long)]
    pub diff_name_only: bool,

    /// Leave out the `a/` and `b/` prefixes
    #[usage(long)]
    pub diff_no_prefix: bool,

    /// Prefix for files of the first version
    #[usage(long, value_name = "PREFIX", default = "a/")]
    pub diff_src_prefix: String,

    /// Show everything as text, including binary files, files over 16 MiB or
    /// 1,000,000 lines, and lines over 1,000 characters
    #[usage(long)]
    pub diff_text: bool,

    /// Lines of context around each change
    #[usage(long, value_name = "LINES", default_value_t = 3, default = "3")]
    pub diff_unified: usize,

    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

/// One published version. An installed one has the lockfile's integrity and no
/// `tarball_url`: a lockfile can name any host, so the registry is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    name: String,
    version: String,
    integrity: Option<String>,
    tarball_url: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Spec<'a> {
    Version(&'a str),
    Package(&'a str, Option<&'a str>),
}

pub async fn run(args: DiffArgs) -> miette::Result<()> {
    args.network.install_overrides();
    // A mistyped flag parses as a file name and would only match nothing.
    if let Some(flag) = args.paths.iter().find(|path| path.starts_with('-')) {
        return Err(invalid_argument(format!(
            "unknown option {flag:?}: for a file with that name, use {:?}",
            format!("./{flag}")
        )));
    }
    let cwd = crate::dirs::project_root_or_cwd()?;
    let specs = args
        .diff
        .iter()
        .map(|raw| parse_spec(raw))
        .collect::<miette::Result<Vec<_>>>()?;
    let client = make_client(&cwd);
    let Some((old, new)) = resolve_releases(&cwd, &client, &specs).await? else {
        return Ok(());
    };

    let temp_dir = tempfile::tempdir()
        .into_diagnostic()
        .wrap_err("failed to create a temporary directory")?;
    let downloads = Store::at(temp_dir.path().join("files"));
    // `join!`, not `try_join!`: an import still running after the other release
    // failed would write its files back once `temp_dir` is removed.
    let (old_index, new_index) = tokio::join!(
        load_files(&cwd, &client, &downloads, &old),
        load_files(&cwd, &client, &downloads, &new)
    );
    let (old_index, new_index) = (old_index?, new_index?);
    tokio::task::spawn_blocking(move || {
        // Holds the downloaded files until they are printed.
        let _temp_dir = temp_dir;
        print_diff(&args, &old, &new, &old_index, &new_index)
    })
    .await
    .into_diagnostic()?
}

fn invalid_argument(message: impl std::fmt::Display) -> miette::Report {
    miette!(
        code = aube_codes::errors::ERR_AUBE_DIFF_INVALID_ARGUMENT,
        "{message}"
    )
}

fn parse_spec(raw: &str) -> miette::Result<Spec<'_>> {
    if node_semver::Version::parse(raw).is_ok() {
        return Ok(Spec::Version(raw));
    }
    let (name, version) = split_name_spec(raw);
    if aube_store::validate_and_encode_name(name).is_none()
        || version.is_some_and(|v| v.contains([':', '/']))
    {
        return Err(invalid_argument(format!(
            "cannot compare {raw:?}: `{}` compares published packages, given as `name`, `name@version` or a version",
            aube_util::cmd("diff")
        )));
    }
    Ok(Spec::Package(name, version))
}

/// The two versions to compare, or `None` when there is no update to show.
async fn resolve_releases(
    cwd: &Path,
    client: &RegistryClient,
    specs: &[Spec<'_>],
) -> miette::Result<Option<(Release, Release)>> {
    match *specs {
        [Spec::Version(old), Spec::Version(new)] => {
            let name = super::load_manifest_or_default(cwd)?.name.ok_or_else(|| {
                invalid_argument(format!(
                    "no package name to go with {old} and {new}: package.json has none, so use `--diff=<name>@{old}`"
                ))
            })?;
            Ok(Some(tokio::try_join!(
                fetch_release(client, &name, old),
                fetch_release(client, &name, new)
            )?))
        }
        [Spec::Version(old), Spec::Package(name, version)] => {
            let new = named_release(cwd, client, name, version).await?;
            Ok(Some((fetch_release(client, &new.name, old).await?, new)))
        }
        [Spec::Package(name, version), Spec::Version(new)] => {
            let old = named_release(cwd, client, name, version).await?;
            let new = fetch_release(client, &old.name, new).await?;
            Ok(Some((old, new)))
        }
        [
            Spec::Package(old, old_version),
            Spec::Package(new, new_version),
        ] => Ok(Some(tokio::try_join!(
            named_release(cwd, client, old, old_version),
            named_release(cwd, client, new, new_version)
        )?)),
        [Spec::Package(name, wanted)] => {
            let (graph, importer) = load_lockfile(cwd)?;
            let old = find_installed(&graph, &importer, name)?.ok_or_else(|| {
                invalid_argument(format!(
                    "{name} is not in the lockfile: give two versions to compare, e.g. `--diff={name}@1.0.0 --diff={name}@2.0.0`"
                ))
            })?;
            let new = match wanted {
                Some(version) => fetch_release(client, &old.name, version).await?,
                None => {
                    let declared = load_declared(cwd, name)?;
                    match updated_version(cwd, client, name, &old, &declared).await? {
                        Some(version) => fetch_release(client, &declared.name, &version).await?,
                        None => return Ok(None),
                    }
                }
            };
            Ok(Some((old, new)))
        }
        [Spec::Version(version)] => Err(invalid_argument(format!(
            "which package's {version}? Use `--diff=<name>@{version}`"
        ))),
        [] => Err(invalid_argument(format!(
            "nothing to compare: use `{} --diff=<name>@<version>`, once to compare with the installed version or twice for two versions",
            aube_util::cmd("diff")
        ))),
        _ => Err(invalid_argument("`--diff` can be given at most twice")),
    }
}

/// `name@version`, or for a bare name the installed version, falling back to
/// `latest` for a package that is not installed.
async fn named_release(
    cwd: &Path,
    client: &RegistryClient,
    name: &str,
    version: Option<&str>,
) -> miette::Result<Release> {
    if let Some(version) = version {
        return fetch_release(client, name, version).await;
    }
    if let Ok((graph, importer)) = load_lockfile(cwd)
        && let Some(installed) = find_installed(&graph, &importer, name)?
    {
        return Ok(installed);
    }
    fetch_release(client, name, "latest").await
}

/// The published version that `wanted` names. A full version is never read as a
/// dist-tag: a registry could give a tag that name and put another release in
/// place of the one asked for.
fn pick_version(packument: &serde_json::Value, wanted: &str) -> Option<String> {
    let Ok(exact) = node_semver::Version::parse(wanted) else {
        return resolve_version(packument, Some(wanted));
    };
    let versions = packument.get("versions")?.as_object()?;
    if versions.contains_key(wanted) {
        return Some(wanted.to_string());
    }
    versions
        .keys()
        .find(|version| node_semver::Version::parse(version).is_ok_and(|v| v == exact))
        .cloned()
}

async fn fetch_release(
    client: &RegistryClient,
    name: &str,
    version: &str,
) -> miette::Result<Release> {
    let packument = client
        .fetch_packument_full_cached(name, &packument_full_cache_dir())
        .await
        .map_err(|e| match e {
            aube_registry::Error::NotFound(name) => miette!(
                code = aube_codes::errors::ERR_AUBE_PACKAGE_NOT_FOUND,
                "package not found: {name}"
            ),
            other => miette::Report::new(other).wrap_err(format!("failed to fetch {name}")),
        })?;
    let version = pick_version(&packument, version).ok_or_else(|| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_NO_MATCHING_VERSION,
            "no matching version for {name}@{version}"
        )
    })?;
    let dist = packument
        .get("versions")
        .and_then(|versions| versions.get(&version))
        .and_then(|manifest| manifest.get("dist"));
    let field = |key: &str| {
        dist.and_then(|dist| dist.get(key))
            .and_then(|value| value.as_str())
    };
    Ok(Release {
        integrity: field("integrity")
            .map(String::from)
            .or_else(|| field("shasum").and_then(aube_store::shasum_to_sri)),
        tarball_url: field("tarball").map(String::from),
        name: name.to_string(),
        version,
    })
}

fn load_lockfile(cwd: &Path) -> miette::Result<(LockfileGraph, String)> {
    if let Some((root, graph)) = super::shared_workspace_graph(cwd)? {
        return Ok((graph, super::workspace_importer_path(&root, cwd)?));
    }
    let manifest = super::load_manifest_or_default(cwd)?;
    let graph = super::load_graph(
        cwd,
        &manifest,
        &format!(
            "No lockfile found. Run `{}` first, or give two versions to compare.",
            aube_util::cmd("install")
        ),
    )?;
    Ok((graph, ".".to_string()))
}

/// Look `name` up in the lockfile: a dependency of this project first, then
/// anything deeper in the tree, as long as only one version of it is there.
fn find_installed(
    graph: &LockfileGraph,
    importer: &str,
    name: &str,
) -> miette::Result<Option<Release>> {
    let direct = graph
        .importers
        .get(importer)
        .and_then(|deps| deps.iter().find(|dep| dep.name == name));
    if let Some(dep) = direct {
        let package = graph
            .get_package(&dep.dep_path)
            .filter(|package| package.local_source.is_none())
            .ok_or_else(|| {
                invalid_argument(format!(
                    "the installed {name} does not come from the registry, so there is no published version to compare"
                ))
            })?;
        return Ok(Some(locked_release(package)));
    }
    let transitive: BTreeMap<&str, &LockedPackage> = graph
        .packages
        .values()
        .filter(|package| package.registry_name() == name && package.local_source.is_none())
        .map(|package| (package.version.as_str(), package))
        .collect();
    if transitive.len() > 1 {
        let versions: Vec<_> = transitive.into_keys().collect();
        return Err(invalid_argument(format!(
            "several versions of {name} are installed ({}): give two to compare, e.g. `--diff={name}@{} --diff={name}@latest`",
            versions.join(", "),
            versions[0]
        )));
    }
    Ok(transitive.into_values().next().map(locked_release))
}

fn locked_release(package: &LockedPackage) -> Release {
    Release {
        name: package.registry_name().to_string(),
        version: package.version.clone(),
        integrity: package.integrity.clone(),
        tarball_url: None,
    }
}

/// What package.json asks for, which can differ from what is installed.
#[derive(Debug, PartialEq)]
struct Declared {
    /// Name in the registry, the real one for an alias.
    name: String,
    range: String,
}

/// Read the declaration of a direct dependency from the current package.json,
/// with overrides and catalogs applied as an install does.
fn load_declared(cwd: &Path, name: &str) -> miette::Result<Declared> {
    let manifest = super::load_manifest_or_default(cwd)?;
    let specifier = manifest.direct_dependency_range(name).ok_or_else(|| {
        invalid_argument(format!(
            "{name} is not a dependency in package.json, so no range says which version comes next: name one, e.g. `--diff={name}@latest`"
        ))
    })?;
    let root = crate::dirs::find_workspace_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let root_manifest = super::load_manifest_or_default(&root)?;
    let overrides = super::with_settings_ctx(&root, |ctx| {
        super::install::resolve_overrides(&root_manifest, ctx)
    });
    let catalogs = super::load_workspace_catalogs(cwd)?;
    declared(name, specifier, &overrides, &catalogs)
}

fn declared(
    name: &str,
    specifier: &str,
    overrides: &BTreeMap<String, String>,
    catalogs: &super::CatalogMap,
) -> miette::Result<Declared> {
    let expand_catalog = |specifier: &str| -> miette::Result<String> {
        let Some(catalog) = specifier.strip_prefix("catalog:") else {
            return Ok(specifier.to_string());
        };
        let catalog = if catalog.is_empty() {
            "default"
        } else {
            catalog
        };
        catalogs
            .get(catalog)
            .and_then(|entries| entries.get(name))
            .cloned()
            .ok_or_else(|| invalid_argument(format!("{name} is not in the {catalog:?} catalog")))
    };
    let rules = aube_resolver::override_rule::compile(overrides);
    let mut target = expand_catalog(specifier)?;
    let mut registry_name = Some(name.to_string());
    let mut range = target.clone();
    let mut is_overridden = false;
    // As in an install, a second pass lets one override lead to another, and
    // an override is matched against the text `catalog:`, not what it stands for.
    for _ in 0..2 {
        let matched = if !is_overridden && specifier.starts_with("catalog:") {
            specifier
        } else {
            &range
        };
        if let Some(spec) = aube_resolver::pick_override_spec(&rules, name, matched, &[]) {
            target = expand_catalog(&spec)?;
            registry_name = Some(name.to_string());
            range = target.clone();
            is_overridden = true;
        }
        if range == "-" {
            break;
        }
        if let Some(alias) = range.strip_prefix("npm:") {
            let (real, real_range) = split_name_spec(alias);
            registry_name = Some(real.to_string());
            range = real_range.unwrap_or("latest").to_string();
        } else if let Some(jsr) = range.strip_prefix("jsr:") {
            let (jsr_name, jsr_range) = if jsr.starts_with('@') {
                let (jsr_name, jsr_range) = split_name_spec(jsr);
                (jsr_name, jsr_range.unwrap_or("latest"))
            } else {
                (name, jsr)
            };
            registry_name = aube_registry::jsr::jsr_to_npm_name(jsr_name);
            range = jsr_range.to_string();
        }
    }
    // Paths, URLs, git and workspace specifiers all have one of these; ranges
    // and tags never do. `-` is an override that removes the dependency.
    match registry_name {
        Some(name) if !range.contains([':', '/']) && range != "-" => Ok(Declared { name, range }),
        _ => Err(invalid_argument(format!(
            "{name} is declared as {target:?}, which names no published version: give one, e.g. `--diff={name}@latest`"
        ))),
    }
}

/// The newest version that `declared` allows. Says so and returns `None` when
/// that is the one installed.
async fn updated_version(
    cwd: &Path,
    client: &RegistryClient,
    name: &str,
    installed: &Release,
    declared: &Declared,
) -> miette::Result<Option<String>> {
    let (minimum_release_age, registry_supports_time) =
        super::with_root_yaml_settings_ctx(cwd, &[], |ctx| {
            (
                super::install::resolve_minimum_release_age(ctx, None),
                aube_settings::resolved::registry_supports_time_field(ctx),
            )
        });
    let packument = if minimum_release_age.is_some() && !registry_supports_time {
        client
            .fetch_packument_with_time_cached(
                &declared.name,
                &super::packument_full_cache_dir_for_cwd(cwd),
            )
            .await
    } else {
        client
            .fetch_packument_cached(&declared.name, &super::packument_cache_dir_for_cwd(cwd))
            .await
    }
    .map_err(miette::Report::new)
    .wrap_err_with(|| format!("failed to fetch {}", declared.name))?;
    // An installed version that still fits is never swapped for an older one.
    let still_fits = installed.name == declared.name
        && match (
            node_semver::Range::parse(&declared.range),
            node_semver::Version::parse(&installed.version),
        ) {
            (Ok(range), Ok(version)) => version.satisfies(&range),
            _ => true,
        };
    let policy = super::policy_version_info(
        &packument,
        &declared.name,
        &declared.range,
        minimum_release_age.as_ref(),
        still_fits.then_some(installed.version.as_str()),
    );
    if let Some(blocked) = &policy.blocked {
        eprintln!("note: {name}@{blocked} is newer, but too recent for minimumReleaseAge");
    }
    let selected = policy.selected.ok_or_else(|| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_NO_MATCHING_VERSION,
            "no version that can be installed now matches {name}@{}",
            declared.range
        )
    })?;
    if still_fits && selected == installed.version {
        eprintln!(
            "note: {name}@{selected} is already the newest version that {:?} and `minimumReleaseAge` allow; `--diff={name}@latest` compares it with the latest release",
            declared.range
        );
        return Ok(None);
    }
    Ok(Some(selected))
}

/// The files of a release, downloaded, checked as in an install and unpacked
/// into `downloads`. The store that installs use is not a source: it does not
/// say whether a package was checked when it was added.
async fn load_files(
    cwd: &Path,
    client: &RegistryClient,
    downloads: &Store,
    release: &Release,
) -> miette::Result<PackageIndex> {
    let mut release = release.clone();
    if release.tarball_url.is_none() {
        let published = fetch_release(client, &release.name, &release.version).await?;
        release.tarball_url = published.tarball_url;
        // Some lockfiles have no integrity to go by.
        release.integrity = release.integrity.or(published.integrity);
    }
    let url = release
        .tarball_url
        .clone()
        .unwrap_or_else(|| client.tarball_url(&release.name, &release.version));
    let bytes = client
        .fetch_tarball_bytes(&url, false)
        .await
        .map_err(miette::Report::new)
        .wrap_err_with(|| format!("failed to fetch {}@{}", release.name, release.version))?;
    let (verify, strict, check_content) = super::with_settings_ctx(cwd, |ctx| {
        (
            super::install::resolve_verify_store_integrity(ctx),
            super::install::resolve_strict_store_integrity(ctx),
            super::install::resolve_strict_store_pkg_content_check(ctx),
        )
    });
    let downloads = downloads.clone();
    tokio::task::spawn_blocking(move || {
        super::install::import_verified_tarball(
            &downloads,
            &bytes,
            &release.name,
            &release.name,
            &release.version,
            release.integrity.as_deref(),
            verify,
            strict,
            check_content,
            false,
            None,
        )
    })
    .await
    .into_diagnostic()?
}

fn print_diff(
    args: &DiffArgs,
    old: &Release,
    new: &Release,
    old_index: &PackageIndex,
    new_index: &PackageIndex,
) -> miette::Result<()> {
    let filter = PathFilter::new(&args.paths);
    let paths: BTreeSet<&String> = old_index
        .keys()
        .chain(new_index.keys())
        .filter(|path| filter.matches(path))
        .collect();
    if paths.is_empty() && !args.paths.is_empty() {
        eprintln!("note: no files match {}", args.paths.join(" "));
        return Ok(());
    }

    let mut stdout = std::io::stdout().lock();
    let mut omitted = Omitted::default();
    let mut changed = false;
    for path in paths {
        let (before, after) = (old_index.get(path), new_index.get(path));
        if let (Some(before), Some(after)) = (before, after)
            && before.hex_hash == after.hex_hash
            && before.executable == after.executable
        {
            continue;
        }
        let output = if args.diff_name_only {
            format!("{}\n", quote_path(path))
        } else {
            let versions = (old.version.as_str(), new.version.as_str());
            render_file(args, path, versions, before, after, &mut omitted)?
        };
        changed |= !output.is_empty();
        match stdout.write_all(output.as_bytes()) {
            // The reader, such as `head`, has seen enough.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            result => result.into_diagnostic()?,
        }
    }
    if !changed {
        eprintln!(
            "note: no differences between {}@{} and {}@{}",
            old.name,
            escape(&old.version),
            new.name,
            escape(&new.version)
        );
    }
    omitted.report();
    Ok(())
}

/// Picks files the way `npm diff` does: by glob, by exact name or by
/// directory.
struct PathFilter {
    patterns: Vec<(String, Option<glob::Pattern>)>,
}

impl PathFilter {
    fn new(paths: &[String]) -> Self {
        let patterns = paths
            .iter()
            .map(|path| {
                let path = path.replace('\\', "/");
                let path = path
                    .trim_start_matches("./")
                    .trim_end_matches('/')
                    .to_string();
                // Not a valid glob: it can still name a file, like `[id].js`.
                let glob = glob::Pattern::new(&path).ok();
                (path, glob)
            })
            .collect();
        Self { patterns }
    }

    fn matches(&self, file: &str) -> bool {
        const OPTIONS: glob::MatchOptions = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: false,
        };
        self.patterns.is_empty()
            || self.patterns.iter().any(|(path, glob)| {
                let basename = file.rsplit('/').next().unwrap_or(file);
                path.is_empty()
                    || path == "."
                    || file
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    || glob.as_ref().is_some_and(|glob| {
                        glob.matches_with(file, OPTIONS)
                            || path.starts_with('*')
                                && !path.contains('/')
                                && glob.matches_with(basename, OPTIONS)
                    })
            })
    }
}

/// What the diff left out or changed, for the summary after it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Omitted {
    binary: usize,
    large: usize,
    cut_lines: usize,
    /// Printed, but with characters spelled out.
    escaped_lines: usize,
}

impl Omitted {
    fn report(&self) {
        let parts: Vec<_> = [
            (self.binary, "binary file(s)"),
            (self.large, "file(s) over 16 MiB or 1,000,000 lines"),
            (self.cut_lines, "line(s) cut at 1,000 characters"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
        if !parts.is_empty() {
            eprintln!(
                "note: not shown in full: {}. Use --diff-text to see everything.",
                parts.join(", ")
            );
        }
        if self.escaped_lines > 0 {
            eprintln!(
                "note: control or invisible characters are written out, as in `\\r` or `\\u{{200b}}`, on {} line(s). The `@@` lines say which. A backslash on those lines is written as `\\\\`.",
                self.escaped_lines
            );
        }
    }
}

fn file_mode(file: &StoredFile) -> &'static str {
    if file.executable { "100755" } else { "100644" }
}

fn file_size(file: &StoredFile) -> miette::Result<u64> {
    match file.size {
        Some(size) => Ok(size),
        None => Ok(std::fs::metadata(&file.store_path).into_diagnostic()?.len()),
    }
}

/// One file's part of the patch, or nothing when the only changes are ones
/// the options ignore.
fn render_file(
    args: &DiffArgs,
    path: &str,
    (old_version, new_version): (&str, &str),
    before: Option<&StoredFile>,
    after: Option<&StoredFile>,
    omitted: &mut Omitted,
) -> miette::Result<String> {
    let (src, dst) = if args.diff_no_prefix {
        ("", "")
    } else {
        (args.diff_src_prefix.as_str(), args.diff_dst_prefix.as_str())
    };
    let old_name = quote_path(&format!("{src}{path}"));
    let new_name = quote_path(&format!("{dst}{path}"));

    let mut header = vec![format!("diff --git {old_name} {new_name}")];
    let mut index = format!("index v{}..v{}", escape(old_version), escape(new_version));
    match (before.map(file_mode), after.map(file_mode)) {
        (Some(old), Some(new)) if old == new => index.push_str(&format!(" {new}")),
        (Some(old), Some(new)) => {
            header.push(format!("old mode {old}"));
            header.push(format!("new mode {new}"));
        }
        (Some(old), None) => header.push(format!("deleted file mode {old}")),
        (None, Some(new)) => header.push(format!("new file mode {new}")),
        (None, None) => {}
    }

    let mut out = String::new();
    let same_content = matches!((before, after), (Some(a), Some(b)) if a.hex_hash == b.hex_hash);
    if same_content {
        write_header(&mut out, &header);
        return Ok(out);
    }
    header.push(index);

    let mut sizes = [0; 2];
    for (size, file) in sizes.iter_mut().zip([before, after]) {
        *size = file.map_or(Ok(0), file_size)?;
    }
    let [old_size, new_size] = sizes;
    let differ = |kind: &str| {
        format!("{kind} files {old_name} and {new_name} differ ({old_size} and {new_size} bytes)\n")
    };
    if !args.diff_text && old_size.max(new_size) > MAX_FILE_BYTES {
        omitted.large += 1;
        write_header(&mut out, &header);
        out.push_str(&differ("Large"));
        return Ok(out);
    }

    let read = |file: Option<&StoredFile>| match file {
        Some(file) => std::fs::read(&file.store_path)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to read {} from the store", escape(path))),
        None => Ok(Vec::new()),
    };
    let (old_bytes, new_bytes) = (read(before)?, read(after)?);
    if !args.diff_text && (is_binary(&old_bytes) || is_binary(&new_bytes)) {
        omitted.binary += 1;
        write_header(&mut out, &header);
        out.push_str(&differ("Binary"));
        return Ok(out);
    }
    if !args.diff_text && (has_too_many_lines(&old_bytes) || has_too_many_lines(&new_bytes)) {
        omitted.large += 1;
        write_header(&mut out, &header);
        out.push_str(&differ("Large"));
        return Ok(out);
    }

    let (old_lines, new_lines) = (split_lines(&old_bytes), split_lines(&new_bytes));
    let hunks = compare_lines(
        &old_lines,
        &new_lines,
        args.diff_unified,
        args.diff_ignore_all_space,
        MAX_COMPARE_STEPS,
    );
    let mode_changed = before.map(|f| f.executable) != after.map(|f| f.executable);
    if hunks.is_empty() && !mode_changed {
        return Ok(out);
    }
    if !hunks.is_empty() {
        for (sign, name) in [
            ("---", before.map(|_| &old_name)),
            ("+++", after.map(|_| &new_name)),
        ] {
            let name = name.map_or("/dev/null", String::as_str);
            // As in Git, a tab marks the end of a name with spaces for `patch`.
            let end = if name.contains(' ') { "\t" } else { "" };
            header.push(format!("{sign} {name}{end}"));
        }
    }
    write_header(&mut out, &header);
    let max_chars = if args.diff_text {
        usize::MAX
    } else {
        MAX_LINE_CHARS
    };
    for hunk in &hunks {
        write_hunk(&mut out, hunk, &old_lines, &new_lines, max_chars, omitted);
    }
    Ok(out)
}

/// A file name as Git writes it in a patch: in quotes, with its bytes spelled
/// out, when it holds characters that would break the line or be hidden.
fn quote_path(path: &str) -> String {
    let is_plain = |ch: char| {
        !matches!(ch, '"' | '\\' | '\t')
            && escape(ch.encode_utf8(&mut [0; 4])).len() == ch.len_utf8()
    };
    if path.chars().all(is_plain) {
        return path.to_string();
    }
    let mut quoted = String::from("\"");
    for ch in path.chars() {
        match ch {
            '"' | '\\' => quoted.extend(['\\', ch]),
            '\t' => quoted.push_str("\\t"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            _ if is_plain(ch) => quoted.push(ch),
            _ => {
                for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                    let _ = write!(quoted, "\\{byte:03o}");
                }
            }
        }
    }
    quoted.push('"');
    quoted
}

fn write_header(out: &mut String, lines: &[String]) {
    for line in lines {
        let _ = writeln!(out, "{}", style::nstyle(line).bold());
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn has_too_many_lines(bytes: &[u8]) -> bool {
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    let last_line_is_open = bytes.last().is_some_and(|byte| *byte != b'\n');
    newlines + usize::from(last_line_is_open) > MAX_FILE_LINES
}

/// Lines as bytes, so that two of them are only equal when the files agree.
fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|byte| *byte == b'\n').collect()
}

/// The first `max_chars` characters of a line as text, and how many more there
/// are. Bytes that are not UTF-8 are written as `\xNN`. The rest of the line is
/// only counted, because a line can be as long as the largest file.
fn decode(bytes: &[u8], max_chars: usize, double_backslashes: bool) -> (String, usize) {
    let mut shown = String::new();
    let mut count = 0;
    let mut push = |ch: char| {
        if count < max_chars {
            shown.push(ch);
        }
        count += 1;
    };
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            push(ch);
            if ch == '\\' && double_backslashes {
                push(ch);
            }
        }
        for byte in chunk.invalid() {
            push('\\');
            push('x');
            for digit in [byte >> 4, byte & 0xf] {
                push(char::from(b"0123456789abcdef"[usize::from(digit)]));
            }
        }
    }
    (shown, count.saturating_sub(max_chars))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Context,
    Delete,
    Insert,
}

/// A run of changes with its context, as line numbers from 0.
#[derive(Debug, PartialEq, Eq)]
struct Hunk {
    old: Range<usize>,
    new: Range<usize>,
    changes: Vec<Change>,
}

fn compare_lines<'a>(
    old: &[&'a [u8]],
    new: &[&'a [u8]],
    context: usize,
    ignore_whitespace: bool,
    max_steps: usize,
) -> Vec<Hunk> {
    let keys = |lines: &[&'a [u8]]| -> Vec<Cow<'a, [u8]>> {
        lines
            .iter()
            .map(|line| {
                if ignore_whitespace {
                    let mut key = Vec::with_capacity(line.len());
                    for chunk in line.utf8_chunks() {
                        for word in chunk.valid().split_whitespace() {
                            key.extend_from_slice(word.as_bytes());
                        }
                        key.extend_from_slice(chunk.invalid());
                    }
                    key.push(b'\n');
                    Cow::Owned(key)
                } else {
                    Cow::Borrowed(*line)
                }
            })
            .collect()
    };
    let (old_keys, new_keys) = (keys(old), keys(new));

    let prefix = old_keys
        .iter()
        .zip(&new_keys)
        .take_while(|(a, b)| a == b)
        .count();
    if prefix == old.len() && prefix == new.len() {
        return Vec::new();
    }
    let suffix = old_keys[prefix..]
        .iter()
        .rev()
        .zip(new_keys[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_middle = prefix..old.len() - suffix;
    let new_middle = prefix..new.len() - suffix;
    if !is_cheap_to_compare(
        &old_keys[old_middle.clone()],
        &new_keys[new_middle.clone()],
        max_steps,
    ) {
        // Show the part that differs as replaced, without looking for lines
        // in it that stayed the same.
        let before = context.min(prefix);
        let after = context.min(suffix);
        let mut changes = vec![Change::Context; before];
        changes.extend(old_middle.clone().map(|_| Change::Delete));
        changes.extend(new_middle.clone().map(|_| Change::Insert));
        changes.extend((0..after).map(|_| Change::Context));
        return vec![Hunk {
            old: prefix - before..old_middle.end + after,
            new: prefix - before..new_middle.end + after,
            changes,
        }];
    }

    let (old_text, new_text) = (old_keys.concat(), new_keys.concat());
    let patch = diffy::DiffOptions::new()
        .set_context_len(context)
        .create_patch_bytes(&old_text, &new_text);
    // Ranges count lines from 1, except that an empty one holds the number
    // of lines before it.
    let range = |range: diffy::HunkRange| {
        let start = range.start() - usize::from(!range.is_empty());
        start..start + range.len()
    };
    let mut hunks: Vec<Hunk> = Vec::new();
    for hunk in patch.hunks() {
        let (old, new) = (range(hunk.old_range()), range(hunk.new_range()));
        let changes = hunk.lines().iter().map(|line| match line {
            diffy::Line::Context(_) => Change::Context,
            diffy::Line::Delete(_) => Change::Delete,
            diffy::Line::Insert(_) => Change::Insert,
        });
        match hunks.last_mut() {
            // `diffy` splits hunks that touch, which git and npm join.
            Some(last) if last.old.end == old.start && last.new.end == new.start => {
                last.old.end = old.end;
                last.new.end = new.end;
                last.changes.extend(changes);
            }
            _ => hunks.push(Hunk {
                old,
                new,
                changes: changes.collect(),
            }),
        }
    }
    hunks
}

/// Whether Myers' algorithm, which `diffy` has no limit for, finds an edit
/// script within `max_steps`. Runs its greedy form and counts.
fn is_cheap_to_compare(old: &[Cow<[u8]>], new: &[Cow<[u8]>], max_steps: usize) -> bool {
    let mut ids: HashMap<&[u8], usize> = HashMap::new();
    let mut number = |line| {
        let next = ids.len();
        *ids.entry(line).or_insert(next)
    };
    let old: Vec<usize> = old.iter().map(|line| number(line)).collect();
    let new: Vec<usize> = new.iter().map(|line| number(line)).collect();

    // `reach[k]` is how far into `old` the best path on diagonal `k` gets,
    // where `k` is the old position minus the new one, shifted to stay
    // positive.
    let mut steps = 0;
    let mut reach: Vec<usize> = Vec::new();
    for edits in 0..=old.len() + new.len() {
        // Every path is one edit longer than the best one on a neighbouring
        // diagonal: an insert keeps the old position, a delete advances it.
        reach = (0..=edits)
            .map(|i| {
                let insert = reach.get(i).copied();
                let delete = i.checked_sub(1).and_then(|i| reach.get(i)).map(|x| x + 1);
                insert.max(delete).unwrap_or(0)
            })
            .collect();
        steps += edits + 1;
        for (i, x) in reach.iter_mut().enumerate() {
            // Diagonal `2 * i - edits`, so new position = old - diagonal.
            let mut y = *x + edits - 2 * i;
            while *x < old.len() && y < new.len() && old[*x] == new[y] {
                *x += 1;
                y += 1;
                steps += 1;
            }
            if *x >= old.len() && y >= new.len() {
                return true;
            }
        }
        if steps > max_steps {
            return false;
        }
    }
    true
}

/// Writes one hunk. Text after the second `@@`, which tools that apply patches
/// skip, names the lines with characters written out: a file can also hold the
/// text `\u{200b}` itself, on the other side of the change too. On the named
/// lines that text starts with `\\`, so different lines never look the same.
fn write_hunk(
    out: &mut String,
    hunk: &Hunk,
    old: &[&[u8]],
    new: &[&[u8]],
    max_chars: usize,
    omitted: &mut Omitted,
) {
    let position = |range: &Range<usize>| {
        let start = range.start + usize::from(!range.is_empty());
        match range.len() {
            1 => start.to_string(),
            len => format!("{start},{len}"),
        }
    };

    let mut body = String::new();
    let mut escaped: Vec<(char, Range<usize>)> = Vec::new();
    let (mut old_line, mut new_line) = (hunk.old.start, hunk.new.start);
    for change in &hunk.changes {
        let (sign, side, at, line) = match change {
            Change::Delete => ('-', '-', old_line, old[old_line]),
            Change::Insert => ('+', '+', new_line, new[new_line]),
            Change::Context => (' ', '+', new_line, new[new_line]),
        };
        old_line += usize::from(*change != Change::Insert);
        new_line += usize::from(*change != Change::Delete);

        let bytes = line.strip_suffix(b"\n").unwrap_or(line);
        let (mut shown, mut hidden) = decode(bytes, max_chars, false);
        if std::str::from_utf8(bytes).is_err() || matches!(escape(&shown), Cow::Owned(_)) {
            if bytes.contains(&b'\\') {
                (shown, hidden) = decode(bytes, max_chars, true);
            }
            omitted.escaped_lines += 1;
            match escaped.last_mut() {
                Some((last, range)) if *last == side && range.end == at => range.end += 1,
                _ => escaped.push((side, at..at + 1)),
            }
        }
        let mut text = format!("{sign}{}", escape(&shown));
        if hidden > 0 {
            omitted.cut_lines += 1;
            let _ = write!(text, " [{hidden} more characters not shown]");
        }
        let _ = match change {
            Change::Delete => writeln!(body, "{}", style::nstyle(text).red()),
            Change::Insert => writeln!(body, "{}", style::nstyle(text).green()),
            Change::Context => writeln!(body, "{text}"),
        };
        if !line.ends_with(b"\n") {
            body.push_str("\\ No newline at end of file\n");
        }
    }

    let mut title = format!("@@ -{} +{} @@", position(&hunk.old), position(&hunk.new));
    if !escaped.is_empty() {
        title.push_str(" characters written out:");
        for (side, range) in &escaped {
            let _ = write!(title, " {side}{}", position(range));
        }
    }
    let _ = writeln!(out, "{}", style::nstyle(title).cyan());
    out.push_str(&body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::DirectDep;

    fn patch(old: &str, new: &str, ignore_whitespace: bool, max_steps: usize) -> String {
        patch_with_notes(old, new, ignore_whitespace, max_steps).0
    }

    fn patch_with_notes(
        old: impl AsRef<[u8]>,
        new: impl AsRef<[u8]>,
        ignore_whitespace: bool,
        max_steps: usize,
    ) -> (String, Omitted) {
        let (old, new) = (split_lines(old.as_ref()), split_lines(new.as_ref()));
        let mut out = String::new();
        let mut omitted = Omitted::default();
        for hunk in compare_lines(&old, &new, 1, ignore_whitespace, max_steps) {
            write_hunk(&mut out, &hunk, &old, &new, 20, &mut omitted);
        }
        let out = aube_util::terminal::strip_formatting(&out).into_owned();
        (out, omitted)
    }

    #[test]
    fn specs_are_published_versions() {
        assert_eq!(parse_spec("1.2.3").unwrap(), Spec::Version("1.2.3"));
        assert_eq!(
            parse_spec("@scope/a@^2").unwrap(),
            Spec::Package("@scope/a", Some("^2"))
        );
        assert_eq!(parse_spec("a").unwrap(), Spec::Package("a", None));
        for raw in [
            "",
            ".",
            "./a",
            "../a",
            "/a",
            "file:a",
            "user/repo",
            "a@file:../a",
            "a@npm:b@1",
            "https://example.com/a.tgz",
        ] {
            assert!(parse_spec(raw).is_err(), "{raw:?} was accepted");
        }
    }

    #[test]
    fn hunks_have_git_style_positions() {
        assert_eq!(
            patch("a\nb\nc\nd\n", "a\nB\nc\nd\n", false, 1000),
            "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
        );
        assert_eq!(patch("", "a\n", false, 1000), "@@ -0,0 +1 @@\n+a\n");
        assert_eq!(patch("a\n", "", false, 1000), "@@ -1 +0,0 @@\n-a\n");
        assert_eq!(patch("a\n", "a\n", false, 1000), "");
    }

    #[test]
    fn touching_hunks_are_joined() {
        assert_eq!(
            patch("a\n1\n2\nb\n", "A\n1\n2\nB\n", false, 1000),
            "@@ -1,4 +1,4 @@\n-a\n+A\n 1\n 2\n-b\n+B\n"
        );
        assert_eq!(
            patch("a\n1\n2\n3\nb\n", "A\n1\n2\n3\nB\n", false, 1000),
            "@@ -1,2 +1,2 @@\n-a\n+A\n 1\n@@ -4,2 +4,2 @@\n 3\n-b\n+B\n"
        );
    }

    #[test]
    fn missing_final_newline_is_marked() {
        assert_eq!(
            patch("a\nb", "a\nb\n", false, 1000),
            "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b\n"
        );
    }

    #[test]
    fn whitespace_can_be_ignored() {
        assert_eq!(patch("a b\nc", "  ab\nc\n", true, 1000), "");
        // The context comes from the new version, as written there.
        assert_eq!(
            patch("a\nb\n", "\ta\nc\n", true, 1000),
            "@@ -1,2 +1,2 @@\n \ta\n-b\n+c\n"
        );
    }

    #[test]
    fn costly_comparison_falls_back_to_one_replacement() {
        let old = "same\na\nkept\nb\nend\n";
        let new = "same\nx\nkept\ny\nend\n";
        assert_eq!(
            patch(old, new, false, 2),
            "@@ -1,5 +1,5 @@\n same\n-a\n-kept\n-b\n+x\n+kept\n+y\n end\n"
        );
    }

    #[test]
    fn comparison_cost_is_bounded() {
        let number = |range: Range<usize>| {
            range
                .map(|n| Cow::from(n.to_string().into_bytes()))
                .collect::<Vec<_>>()
        };
        let (old, new) = (number(0..20_000), number(20_000..40_000));
        assert!(!is_cheap_to_compare(&old, &new, 100_000));
        assert!(is_cheap_to_compare(&old, &old, 100_000));
        assert!(is_cheap_to_compare(&old, &old[10..], 100_000));
        assert!(is_cheap_to_compare(&old[..5], &new[..5], 1000));
        assert!(is_cheap_to_compare(&[], &new[..5], 1000));
    }

    #[test]
    fn hidden_characters_are_spelled_out() {
        assert_eq!(
            patch("a\n", "\u{1b}[31m\u{202e}\r\n", false, 1000),
            "@@ -1 +1 @@ characters written out: +1\n-a\n+\\u{1b}[31m\\u{202e}\\r\n"
        );
    }

    #[test]
    fn full_versions_are_not_read_as_dist_tags() {
        let packument = serde_json::json!({
            "dist-tags": { "latest": "2.0.0", "1.0.0": "2.0.0", "1.5.0": "2.0.0" },
            "versions": { "1.0.0": {}, "2.0.0": {} },
        });
        let pick = |wanted| pick_version(&packument, wanted);
        assert_eq!(pick("1.0.0").as_deref(), Some("1.0.0"));
        assert_eq!(pick("v1.0.0").as_deref(), Some("1.0.0"));
        assert_eq!(pick("1.5.0"), None);
        assert_eq!(pick("latest").as_deref(), Some("2.0.0"));
        assert_eq!(pick("1").as_deref(), Some("1.0.0"));
    }

    #[tokio::test]
    async fn registry_errors_keep_their_code() {
        let client = RegistryClient::new("http://127.0.0.1:9")
            .with_network_mode(aube_registry::NetworkMode::Offline);
        let error = fetch_release(&client, "aube-diff-not-in-any-cache", "1.0.0")
            .await
            .unwrap_err();
        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(aube_codes::errors::ERR_AUBE_OFFLINE)
        );
    }

    #[test]
    fn spelled_out_characters_differ_from_the_same_text() {
        let (hidden, spelled) = ("same\n\u{202e}\n", "same\n\\u{202e}\n");
        let changed = " same\n-\\u{202e}\n+\\u{202e}\n";
        for (old, new, side) in [(hidden, spelled, "-2"), (spelled, hidden, "+2")] {
            let (text, omitted) = patch_with_notes(old, new, false, 1000);
            assert_eq!(
                text,
                format!("@@ -1,2 +1,2 @@ characters written out: {side}\n{changed}")
            );
            assert_eq!(omitted.escaped_lines, 1);
        }
        // Neighbouring lines share an entry, in the notation of the hunk.
        let (text, omitted) = patch_with_notes("a\r\nb\n", "a\r\nc\r\nd\ne\r\n", false, 1000);
        assert!(
            text.starts_with("@@ -1,2 +1,4 @@ characters written out: +1,2 +4\n"),
            "{text}"
        );
        assert_eq!(omitted.escaped_lines, 3);
    }

    #[test]
    fn invalid_bytes_differ_from_their_notation() {
        for ignore_whitespace in [false, true] {
            assert_eq!(
                patch_with_notes(b"a \xff\n", b"a \\xff\n", ignore_whitespace, 1000).0,
                "@@ -1 +1 @@ characters written out: -1\n-a \\xff\n+a \\xff\n"
            );
            assert_eq!(
                patch_with_notes(b"\xfe\n", b"\xff\n", ignore_whitespace, 1000).0,
                "@@ -1 +1 @@ characters written out: -1 +1\n-\\xfe\n+\\xff\n"
            );
        }
    }

    #[test]
    fn hidden_characters_differ_from_their_notation_on_one_line() {
        assert_eq!(
            patch_with_notes(b"\xff\\xff\n", b"\\xff\xff\n", false, 1000).0,
            "@@ -1 +1 @@ characters written out: -1 +1\n-\\xff\\\\xff\n+\\\\xff\\xff\n"
        );
        // Only lines with something written out are changed.
        assert_eq!(
            patch("\\d\n", "\\d\r\n", false, 1000),
            "@@ -1 +1 @@ characters written out: +1\n-\\d\n+\\\\d\\r\n"
        );
    }

    #[test]
    fn files_with_too_many_lines_are_not_compared() {
        let mut bytes = vec![b'\n'; MAX_FILE_LINES];
        assert!(!has_too_many_lines(&bytes));
        // A last line without a line ending counts too.
        bytes.push(b'x');
        assert!(has_too_many_lines(&bytes));
        assert!(has_too_many_lines(&vec![b'\n'; MAX_FILE_LINES + 1]));
    }

    #[test]
    fn long_lines_are_cut_visibly() {
        let long = "x".repeat(25);
        assert_eq!(
            patch("", &long, false, 1000),
            format!(
                "@@ -0,0 +1 @@\n+{} [5 more characters not shown]\n\\ No newline at end of file\n",
                "x".repeat(20)
            )
        );
    }

    #[test]
    fn cut_lines_keep_only_what_is_shown() {
        let line = [b"\r".as_slice(), &[b'\\'; 1 << 20]].concat();
        let (shown, hidden) = decode(&line, 20, true);
        assert_eq!(shown, format!("\r{}", "\\".repeat(19)));
        assert!(shown.capacity() < 100, "{}", shown.capacity());
        assert_eq!(hidden, (1 << 21) - 19);
    }

    #[test]
    fn invalid_utf8_is_binary_and_decodes_visibly() {
        assert!(is_binary(b"a\0b"));
        assert!(is_binary(b"\xff\xfe"));
        assert!(!is_binary("h\u{e9}llo\r\n".as_bytes()));
        assert_eq!(
            decode(b"a\xffb", usize::MAX, false),
            ("a\\xffb".to_string(), 0)
        );
    }

    #[test]
    fn paths_match_like_npm_diff() {
        let matches =
            |pattern: &str, file: &str| PathFilter::new(&[pattern.to_string()]).matches(file);
        for (pattern, file) in [
            ("package.json", "package.json"),
            ("./lib/", "lib/a/b.js"),
            ("lib", "lib/a.js"),
            ("*.js", "lib/a/b.js"),
            ("lib/*.js", "lib/a.js"),
            ("**/*.js", "a.js"),
            ("[id].js", "[id].js"),
            ("lib\\a.js", "lib/a.js"),
            (".", "a.js"),
        ] {
            assert!(matches(pattern, file), "{pattern} should match {file}");
        }
        for (pattern, file) in [
            ("package.json", "lib/package.json"),
            ("lib", "library.js"),
            ("lib/*.js", "lib/a/b.js"),
            ("*.js", "a.json"),
        ] {
            assert!(!matches(pattern, file), "{pattern} should not match {file}");
        }
        assert!(PathFilter::new(&[]).matches("anything"));
    }

    fn graph() -> LockfileGraph {
        let package = |name: &str, version: &str, alias_of: Option<&str>| LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            alias_of: alias_of.map(String::from),
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        };
        let dep = |name: &str, version: &str, specifier: &str| DirectDep {
            name: name.to_string(),
            dep_path: format!("{name}@{version}"),
            dep_type: aube_lockfile::DepType::Production,
            specifier: Some(specifier.to_string()),
        };
        let mut graph = LockfileGraph::default();
        for package in [
            package("direct", "1.0.0", None),
            package("alias", "2.0.0", Some("real")),
            package("deep", "3.0.0", None),
            package("twice", "1.0.0", None),
            package("twice", "2.0.0", None),
        ] {
            graph.packages.insert(package.dep_path.clone(), package);
        }
        graph.importers.insert(
            ".".to_string(),
            vec![
                dep("direct", "1.0.0", "^1.0.0"),
                dep("alias", "2.0.0", "npm:real@~2.0.0"),
            ],
        );
        graph
    }

    #[test]
    fn installed_version_comes_from_the_lockfile() {
        let graph = graph();
        let find = |name: &str| {
            find_installed(&graph, ".", name)
                .map(|installed| installed.map(|release| (release.name, release.version)))
        };
        let entry = |name: &str, version: &str| Some((name.to_string(), version.to_string()));
        assert_eq!(find("direct").unwrap(), entry("direct", "1.0.0"));
        assert_eq!(find("alias").unwrap(), entry("real", "2.0.0"));
        assert_eq!(find("deep").unwrap(), entry("deep", "3.0.0"));
        assert_eq!(find("missing").unwrap(), None);
        assert!(
            find("twice")
                .unwrap_err()
                .to_string()
                .contains("1.0.0, 2.0.0")
        );
    }

    #[test]
    fn declared_range_follows_overrides_catalogs_and_aliases() {
        let map = |entries: &[(&str, &str)]| -> BTreeMap<String, String> {
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let overrides = map(&[
            ("pinned", "1.2.3"),
            ("parent>nested", "9.0.0"),
            ("gone", "-"),
            ("to-catalog", "catalog:old"),
            ("chain@^1", "2.0.0"),
            ("chain@2.0.0", "3.0.0"),
            ("shared@^4", "4.9.9"),
            ("swapped@^1", "npm:real@2.0.0"),
            ("swapped@2.0.0", "npm:other@5.0.0"),
        ]);
        let catalogs = BTreeMap::from([
            ("default".to_string(), map(&[("shared", "^4.0.0")])),
            ("old".to_string(), map(&[("to-catalog", "~3.0.0")])),
        ]);
        let resolve = |name: &str, specifier: &str| {
            declared(name, specifier, &overrides, &catalogs).map(|d| (d.name, d.range))
        };
        for (name, specifier, registry_name, range) in [
            ("plain", "^1.0.0", "plain", "^1.0.0"),
            ("plain", "next", "plain", "next"),
            ("pinned", "^1.0.0", "pinned", "1.2.3"),
            ("nested", "^1.0.0", "nested", "^1.0.0"),
            ("shared", "catalog:", "shared", "^4.0.0"),
            ("to-catalog", "^1.0.0", "to-catalog", "~3.0.0"),
            ("chain", "^1.0.0", "chain", "3.0.0"),
            ("swapped", "^1.0.0", "other", "5.0.0"),
            ("pinned", "npm:real@^1.0.0", "pinned", "1.2.3"),
            ("alias", "npm:@scope/real@~2.0.0", "@scope/real", "~2.0.0"),
            ("alias", "npm:real", "real", "latest"),
            ("@std/fs", "jsr:^1", "@jsr/std__fs", "^1"),
            ("fs", "jsr:@std/fs@^1", "@jsr/std__fs", "^1"),
        ] {
            assert_eq!(
                resolve(name, specifier).unwrap(),
                (registry_name.to_string(), range.to_string()),
                "{name}: {specifier}"
            );
        }
        for (name, specifier) in [
            ("gone", "^1.0.0"),
            ("plain", "catalog:"),
            ("plain", "workspace:*"),
            ("plain", "file:../plain"),
            ("plain", "github:user/repo"),
            ("plain", "user/repo"),
        ] {
            assert!(resolve(name, specifier).is_err(), "{name}: {specifier}");
        }
    }

    #[test]
    fn unusual_file_names_are_quoted_as_git_does() {
        for (path, quoted) in [
            ("a/lib/index.js", "a/lib/index.js"),
            ("a/my file é.js", "a/my file é.js"),
            ("a/x\ty", r#""a/x\ty""#),
            ("a/x\n+++ y", r#""a/x\n+++ y""#),
            ("a/\"q\"\\", r#""a/\"q\"\\""#),
            ("a/\u{1b}[31m", r#""a/\033[31m""#),
            ("a/\u{202e}js", r#""a/\342\200\256js""#),
        ] {
            assert_eq!(quote_path(path), quoted);
        }
    }
}
