//! `aube list` / `ls` — print the resolved dependency tree.
//!
//! Reads `package.json` and the lockfile, walks the resolved graph, and
//! prints the root importer's direct deps (and optionally their transitive
//! subtrees) grouped by dependency type. Mirrors `pnpm list` / `npm ls`
//! closely enough that existing tooling regexes keep working.
//!
//! No state changes — this is a pure read. Doesn't touch `node_modules/`,
//! doesn't hit the network, doesn't take the project lock.

use super::package_dirs::PackageDirs;
use aube_lockfile::{
    DepType, DirectDep, EXTRA_UNKNOWN_VERSION, LocalSource, LockedPackage, LockfileGraph,
};
use miette::{Context, IntoDiagnostic, miette};
use std::collections::{BTreeMap, BTreeSet};

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube list
  my-app@1.0.0 /home/user/project

  dependencies:
  ├── express 4.19.2
  ├── lodash 4.17.21
  └── zod 3.23.8

  devDependencies:
  ├── typescript 5.4.5
  └── vitest 1.6.0

  # Show the full transitive tree
  $ aube list --depth Infinity
  my-app@1.0.0 /home/user/project

  dependencies:
  ├─┬ express 4.19.2
  │ ├── accepts 1.3.8
  │ ├── body-parser 1.20.2
  │ └── ...

  # Only direct production deps
  $ aube list --prod

  # Machine-readable: one path per line (real store locations)
  $ aube list --parseable
  /home/user/project
  /home/user/project/node_modules/.aube/express@4.19.2/node_modules/express
  /home/user/project/node_modules/.aube/lodash@4.17.21/node_modules/lodash

  # Filter to a single package
  $ aube list express
";

#[derive(Debug, usage_rs::Args)]
pub struct ListArgs {
    /// Optional package name (or glob-like prefix match) to filter the output
    pub pattern: Option<String>,

    /// Show only devDependencies
    #[usage(short = 'D', long, conflicts = "--prod")]
    pub dev: bool,

    /// List globally-installed packages instead of the project's dependency tree
    #[usage(short = 'g', long)]
    pub global: bool,

    /// Show only production dependencies (skip devDependencies)
    #[usage(short = 'P', long, long = "production", conflicts = "--dev")]
    pub prod: bool,

    /// How deep to render the transitive tree.
    ///
    /// `0` (default) shows only the top-level direct deps. Pass
    /// `9999` (or any large number) for the full graph;
    /// `--depth=Infinity` is accepted for pnpm/npm compat.
    /// `--depth=-1` (pnpm spelling) lists project headers only —
    /// no direct or transitive deps.
    #[usage(long, default = "0")]
    pub depth: Depth,

    /// Output format: one of `default`, `json`, or `parseable`
    #[usage(long, value_enum, default_value_t = ListFormat::Default, default = "default")]
    pub format: ListFormat,

    /// Shortcut for `--format json`.
    ///
    /// Emit a JSON array of package entries.
    #[usage(long, conflicts = "--format")]
    pub json: bool,

    // Compatibility flag: aube already reads exclusively from the canonical lockfile.
    /// List packages from the lockfile only, without checking node_modules.
    #[usage(long)]
    pub lockfile_only: bool,

    /// Show version and path for each entry.
    ///
    /// Default output is already name + version; `--long` adds the
    /// store path for debugging.
    #[usage(long)]
    pub long: bool,

    /// Shortcut for `--format parseable`.
    ///
    /// Emit one tab-separated line per package.
    #[usage(long, conflicts("--format", "--json"))]
    pub parseable: bool,
}

#[derive(Debug, usage_rs::Args)]
pub struct LaArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

#[derive(Debug, usage_rs::Args)]
pub struct LlArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

/// Parsed `--depth` value. `include_direct=false` is the pnpm
/// `--depth=-1` shape: list project headers only, no deps. The `max`
/// field caps transitive expansion (0 = direct only, `usize::MAX` for
/// `--depth=Infinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    pub include_direct: bool,
    pub max: usize,
}

impl Depth {
    /// Whether to recurse past the direct-deps layer.
    fn includes_transitive(self) -> bool {
        self.include_direct && self.max >= 1
    }
}

/// `--depth=Infinity` is what pnpm/npm accept for "all the way down".
/// Map it to a very large number so we never actually stop walking.
/// `-1` is pnpm's spelling for "no deps at all" and disables even the
/// direct-deps layer (project header only) — distinct from `0`, which
/// shows direct deps and stops there.
fn parse_depth(s: &str) -> Result<Depth, String> {
    if s.eq_ignore_ascii_case("infinity") || s == "inf" {
        return Ok(Depth {
            include_direct: true,
            max: usize::MAX,
        });
    }
    if s == "-1" {
        return Ok(Depth {
            include_direct: false,
            max: 0,
        });
    }
    let max = s
        .parse::<usize>()
        .map_err(|e| format!("invalid depth {s:?}: {e}"))?;
    Ok(Depth {
        include_direct: true,
        max,
    })
}

impl std::str::FromStr for Depth {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_depth(value)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum, strum::Display, strum::EnumString,
)]
#[strum(serialize_all = "kebab-case")]
pub enum ListFormat {
    Default,
    Json,
    Parseable,
}

pub async fn run(
    args: ListArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    let _ = args.lockfile_only;

    if args.global {
        return run_global(&args);
    }

    // Workspace root wins over the nearest project root so `aube list`
    // run from inside `packages/foo/` reads the lockfile + manifest at
    // the workspace root instead of the subpackage (which has no
    // lockfile of its own). Plain single-project trees fall back to
    // the project root for free.
    let cwd = crate::dirs::workspace_or_project_root()?;

    // When a workspace filter is set, resolve workspace + selectors
    // first so a no-match case takes the warn-and-exit-0 path before
    // we try to read the lockfile. pnpm prints "No projects matched
    // the filters in <root>" on stdout and exits 0 by default;
    // `--fail-if-no-match` promotes it to an error. In `--parseable`
    // mode no message is printed — machine consumers expect empty
    // stdout when nothing matches. The result is threaded into
    // `run_filtered` so we don't re-walk the workspace on the match
    // path.
    // Resolve the effective output format up front so the no-match
    // suppression below honors `--format parseable` / `--format json`
    // as well as the `--parseable` / `--json` shortcut flags. Without
    // this, `--format parseable --filter=nonexistent` would print the
    // human "No projects matched…" message and corrupt machine-parseable
    // stdout.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    let selected = if !filter.is_empty() {
        let workspace_pkgs = aube_workspace::find_workspace_packages(&cwd)
            .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
        let selected =
            aube_workspace::selector::select_workspace_packages(&cwd, &workspace_pkgs, &filter)
                .map_err(|e| miette!("invalid --filter selector: {e}"))?;
        if selected.is_empty() {
            if filter.fail_if_no_match {
                let shown: Vec<&str> = filter
                    .filters
                    .iter()
                    .chain(filter.filter_prods.iter())
                    .map(String::as_str)
                    .collect();
                return Err(miette!(
                    "{}: filter {shown:?} did not match any workspace package",
                    aube_util::cmd("list")
                ));
            }
            if format == ListFormat::Default {
                println!("No projects matched the filters in {}", cwd.display());
            }
            return Ok(());
        }
        Some(selected)
    } else {
        None
    };

    // Read manifest (needed even for `list` — we print the project name/version
    // at the top, and the lockfile parser needs it for non-pnpm formats).
    // Pure-coordinator workspaces (pnpm-workspace.yaml at the root, no root
    // package.json) read as a default manifest so the lockfile parser still
    // gets the same shape it expects.
    let manifest = super::load_manifest_or_default(&cwd)?;

    // Lockfile may be absent in a brand-new project — treat that as "nothing
    // installed yet" rather than a hard error, and print an empty tree.
    let graph = match crate::commands::parse_lockfile(&cwd, &manifest) {
        Ok(g) => g,
        Err(aube_lockfile::Error::NotFound(_)) => {
            eprintln!(
                "No lockfile found. Run `{}` to populate node_modules.",
                aube_util::cmd("install")
            );
            return Ok(());
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
        }
    };

    let dep_filter = DepFilter::from_flags(args.prod, args.dev);

    // Resolve `virtualStoreDirMaxLength` once so `--long` mode prints
    // the same `.aube/<name>` filename the linker actually wrote.
    // Passing the default would mis-report long dep_paths on projects
    // that customize the cap via `.npmrc`. `cwd` is the workspace root
    // when one exists, so subpackages inherit the root's settings
    // instead of falling back to defaults.
    let vstore_max_len = super::resolve_virtual_store_dir_max_length_for_cwd(&cwd);
    // Inside a workspace member, list that member as pnpm does: the
    // lockfile is the workspace root's, the importer is the member's.
    // Discovery only anchors on an ancestor root for real members, so a
    // nearest project other than `cwd` is one. `--filter` picks its own.
    let member = match &selected {
        Some(_) => None,
        None => crate::dirs::find_project_root(&crate::dirs::cwd()?).filter(|dir| *dir != cwd),
    };
    let member = member
        .map(|dir| {
            let manifest = super::load_manifest(&dir.join("package.json"))?;
            let importer = super::workspace_importer_path(&cwd, &dir)?;
            Ok::<_, miette::Report>((dir, manifest, importer))
        })
        .transpose()?
        // Some formats (Yarn) record only the root importer; keep listing
        // the root there rather than show the member as having no deps.
        .filter(|(_, _, importer)| graph.importers.contains_key(importer));
    let (listed_dir, listed_manifest, importer) = match &member {
        Some((dir, manifest, importer)) => (dir.as_path(), manifest, importer.as_str()),
        None => (cwd.as_path(), &manifest, "."),
    };

    // Resolve `virtualStoreDir` too — without this, `--long` would
    // always print `./node_modules/.aube/...` even when the user has
    // relocated the virtual store (e.g. `virtualStoreDir=node_modules/vstore`
    // or an out-of-tree absolute path), pointing at a path that
    // doesn't exist.
    let vstore_prefix = super::format_virtual_store_display_prefix(
        &super::resolve_virtual_store_dir_for_cwd(&cwd),
        listed_dir,
    );
    let local_dirs = if args.long && format == ListFormat::Default {
        local_dep_dirs(&cwd, listed_dir, &graph)
    } else {
        BTreeMap::new()
    };

    if let Some(selected) = selected {
        return run_filtered(
            &cwd,
            &manifest,
            &graph,
            &args,
            dep_filter,
            &selected,
            vstore_max_len,
            &vstore_prefix,
            &local_dirs,
        );
    }

    match format {
        ListFormat::Default => render_default_for_importer(
            listed_dir,
            listed_manifest,
            &graph,
            &args,
            dep_filter,
            importer,
            vstore_max_len,
            &vstore_prefix,
            &local_dirs,
        )?,
        ListFormat::Json => {
            let tree = JsonTree::load(&cwd, &graph, &args, dep_filter)?;
            render_json(listed_dir, listed_manifest, &tree, importer)?;
        }
        ListFormat::Parseable => {
            render_parseable_for_importer(&graph, &args, dep_filter, importer)?
        }
    }

    Ok(())
}

/// Where `--long` points a direct dep that has no virtual-store entry,
/// keyed by dep_path: a `link:` dep's target, or the member's own
/// directory for a workspace dep with no package entry.
fn local_dep_dirs(
    root: &std::path::Path,
    listed_dir: &std::path::Path,
    graph: &LockfileGraph,
) -> BTreeMap<String, String> {
    let display = |dir: &std::path::Path| {
        let dir = aube_util::path::normalize_lexical(&root.join(dir));
        let display = super::format_virtual_store_display_prefix(&dir, listed_dir);
        display.trim_end_matches('/').to_string()
    };
    let members: BTreeMap<String, String> = graph
        .importers
        .keys()
        .filter_map(|importer| {
            let dir = root.join(importer);
            let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json")).ok()?;
            Some((manifest.name?, display(std::path::Path::new(importer))))
        })
        .collect();
    let mut dirs = BTreeMap::new();
    for dep in graph.importers.values().flatten() {
        let dir = match graph.get_package(&dep.dep_path) {
            Some(pkg) => match &pkg.local_source {
                Some(aube_lockfile::LocalSource::Link(target)) => Some(display(target)),
                _ => None,
            },
            None => members.get(&dep.name).cloned(),
        };
        if let Some(dir) = dir {
            dirs.insert(dep.dep_path.clone(), dir);
        }
    }
    dirs
}

use super::DepFilter;

#[allow(clippy::too_many_arguments)]
fn run_filtered(
    root: &std::path::Path,
    root_manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    dep_filter: DepFilter,
    selected: &[aube_workspace::selector::SelectedPackage],
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
) -> miette::Result<()> {
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let tree = JsonTree::load(root, graph, args, dep_filter)?;
            let mut values = Vec::new();
            for pkg in selected {
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                values.push(json_importer_value(
                    &pkg.dir,
                    &pkg.manifest,
                    &tree,
                    &importer,
                ));
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Array(values))
                    .into_diagnostic()
                    .wrap_err("failed to serialize list output")?
            );
        }
        ListFormat::Default => {
            for (idx, pkg) in selected.iter().enumerate() {
                if idx > 0 {
                    println!();
                }
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                render_default_for_importer(
                    &pkg.dir,
                    &pkg.manifest,
                    graph,
                    args,
                    dep_filter,
                    &importer,
                    vstore_max_len,
                    vstore_prefix,
                    local_dirs,
                )?;
            }
        }
        ListFormat::Parseable => {
            for pkg in selected {
                // Lead with the package's directory so consumers can
                // find each filtered project on its own line — this is
                // the pnpm `list --filter … --parseable` shape, and
                // works correctly with `--depth=-1` when no deps are
                // listed. The unfiltered `render_parseable` path keeps
                // the legacy deps-only format that other tools depend
                // on (test/list.bats asserts 3-field tab-separated
                // lines).
                println!("{}", pkg.dir.display());
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                render_parseable_for_importer(graph, args, dep_filter, &importer)?;
            }
        }
    }

    // Keep root_manifest intentionally referenced so future refactors do not
    // accidentally move the root lockfile parse below selection.
    let _ = root_manifest;
    Ok(())
}

/// `aube list -g` — enumerate globally-installed packages. Works entirely
/// off the global directory; no project, no lockfile, no network.
fn run_global(args: &ListArgs) -> miette::Result<()> {
    let layout = super::global::GlobalLayout::resolve()?;
    let mut packages = super::global::scan_packages(&layout.pkg_dir);
    packages.sort_by(|a, b| a.aliases.first().cmp(&b.aliases.first()));

    // For each alias, read its installed version from the install dir's
    // node_modules/<alias>/package.json. Honor the positional name filter
    // the same way the local path does — prefix match, via
    // `matches_pattern` — so `aube list -g semver` shows only that entry.
    let pattern = args.pattern.as_deref();
    let mut rows: Vec<(String, String, std::path::PathBuf)> = Vec::new();
    for pkg in &packages {
        for alias in &pkg.aliases {
            if !matches_pattern(pattern, alias) {
                continue;
            }
            // Match what `global::link_bins` wrote: each per-package
            // install dir honors the user's `modulesDir` setting, so
            // reading back from `node_modules/` hardcoded would miss
            // everything `aube add -g` put in a custom outer dir.
            let manifest = super::project_modules_dir(&pkg.install_dir)
                .join(alias)
                .join("package.json");
            let version = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| {
                    v.get("version")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "?".to_string());
            rows.push((alias.clone(), version, pkg.install_dir.clone()));
        }
    }

    // Resolve format the same way the local path does so `--format json`
    // / `--format parseable` work in addition to the `--json`/`--parseable`
    // shortcut flags.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let entries: Vec<serde_json::Value> = rows
                .iter()
                .map(|(name, version, path)| {
                    serde_json::json!({
                        "name": name,
                        "version": version,
                        "path": path.to_string_lossy(),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&entries)
                    .into_diagnostic()
                    .wrap_err("failed to serialize JSON output")?
            );
        }
        ListFormat::Parseable => {
            for (name, version, path) in &rows {
                println!("{}\t{name}\t{version}", path.display());
            }
        }
        ListFormat::Default => {
            if rows.is_empty() {
                eprintln!("(no global packages installed)");
                return Ok(());
            }
            println!("{}", layout.pkg_dir.display());
            let last_idx = rows.len().saturating_sub(1);
            for (i, (name, version, path)) in rows.iter().enumerate() {
                let name = aube_util::terminal::sanitize_inline(name);
                let version = aube_util::terminal::sanitize_inline(version);
                let connector = if i == last_idx {
                    "└── "
                } else {
                    "├── "
                };
                if args.long {
                    println!("{connector}{name} {version} ({})", path.display());
                } else {
                    println!("{connector}{name} {version}");
                }
            }
        }
    }
    Ok(())
}

/// Match the user-supplied name filter (prefix match — mirrors pnpm's
/// loose matching without pulling in a glob dependency).
fn matches_pattern(pat: Option<&str>, name: &str) -> bool {
    match pat {
        None => true,
        // starts_with covers the exact-match case; an empty pattern matches
        // everything, which is the same as passing no pattern at all.
        Some(p) => name.starts_with(p),
    }
}

/// Default tree output, pnpm-style.
#[allow(clippy::too_many_arguments)]
fn render_default_for_importer(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
) -> miette::Result<()> {
    let project_name = manifest.name.as_deref().unwrap_or("(unnamed)");
    let project_version = manifest.version.as_deref().unwrap_or("");
    let project_name = aube_util::terminal::sanitize_inline(project_name);
    let project_version = aube_util::terminal::sanitize_inline(project_version);
    let project_path = cwd.display();
    println!("{project_name}@{project_version} {project_path}");
    println!();

    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely. Pnpm's spelling for this case is to suppress everything
    // beyond the project line.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, args.pattern.as_deref());
    let sanitize_tree = graph_needs_terminal_sanitization(graph);
    if grouped.prod.is_empty() && grouped.dev.is_empty() && grouped.optional.is_empty() {
        println!("(no dependencies)");
        return Ok(());
    }

    if !grouped.prod.is_empty() {
        println!("dependencies:");
        render_section(
            graph,
            &grouped.prod,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }
    if !grouped.optional.is_empty() {
        if !grouped.prod.is_empty() {
            println!();
        }
        println!("optionalDependencies:");
        render_section(
            graph,
            &grouped.optional,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }
    if !grouped.dev.is_empty() {
        if !grouped.prod.is_empty() || !grouped.optional.is_empty() {
            println!();
        }
        println!("devDependencies:");
        render_section(
            graph,
            &grouped.dev,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }

    Ok(())
}

struct GroupedRoots<'g> {
    prod: Vec<&'g DirectDep>,
    dev: Vec<&'g DirectDep>,
    optional: Vec<&'g DirectDep>,
}

fn group_roots<'g>(
    graph: &'g LockfileGraph,
    importer: &str,
    filter: DepFilter,
    pattern: Option<&str>,
) -> GroupedRoots<'g> {
    let mut prod = Vec::new();
    let mut dev = Vec::new();
    let mut optional = Vec::new();
    for dep in graph
        .importers
        .get(importer)
        .map(|v| v.as_slice())
        .unwrap_or(&[])
    {
        if !filter.keeps(dep.dep_type) {
            continue;
        }
        if !matches_pattern(pattern, &dep.name) {
            continue;
        }
        match dep.dep_type {
            DepType::Production => prod.push(dep),
            DepType::Dev => dev.push(dep),
            DepType::Optional => optional.push(dep),
        }
    }
    prod.sort_by(|a, b| a.name.cmp(&b.name));
    dev.sort_by(|a, b| a.name.cmp(&b.name));
    optional.sort_by(|a, b| a.name.cmp(&b.name));
    GroupedRoots {
        prod,
        dev,
        optional,
    }
}

/// Print one section (dependencies / devDependencies / optionalDependencies)
/// as a tree, honoring `--depth` for transitive expansion.
fn render_section(
    graph: &LockfileGraph,
    roots: &[&DirectDep],
    args: &ListArgs,
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
    sanitize_tree: bool,
) -> miette::Result<()> {
    let last_idx = roots.len().saturating_sub(1);
    for (i, dep) in roots.iter().enumerate() {
        let is_last = i == last_idx;
        let connector = if is_last { "└── " } else { "├── " };
        let pkg = graph.get_package(&dep.dep_path);
        let version = pkg.map(|p| p.version.as_str()).unwrap_or("?");
        let name = if sanitize_tree {
            aube_util::terminal::sanitize_inline(&dep.name)
        } else {
            std::borrow::Cow::Borrowed(dep.name.as_str())
        };
        let version = if sanitize_tree {
            aube_util::terminal::sanitize_inline(version)
        } else {
            std::borrow::Cow::Borrowed(version)
        };
        let extra = if !args.long {
            String::new()
        } else if let Some(dir) = local_dirs.get(&dep.dep_path) {
            // A `link:` or workspace dep points at its own directory, not
            // at a virtual-store entry.
            format!("  ({})", aube_util::terminal::sanitize_inline(dir))
        } else {
            let filename = aube_lockfile::dep_path_filename::dep_path_to_filename(
                &dep.dep_path,
                vstore_max_len,
            );
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                std::borrow::Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        };
        println!("{connector}{name} {version}{extra}");

        if args.depth.includes_transitive()
            && let Some(pkg) = pkg
        {
            let child_prefix = if is_last { "    " } else { "│   " };
            let mut visited: BTreeSet<String> = BTreeSet::new();
            // Pre-seed with the root's own dep_path so a root→root cycle is
            // caught on the first re-encounter, not one level too late.
            visited.insert(dep.dep_path.clone());
            render_subtree(
                graph,
                pkg,
                child_prefix,
                args,
                1,
                &mut visited,
                vstore_max_len,
                vstore_prefix,
                sanitize_tree,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_subtree(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    prefix: &str,
    args: &ListArgs,
    current_depth: usize,
    visited: &mut BTreeSet<String>,
    vstore_max_len: usize,
    vstore_prefix: &str,
    sanitize_tree: bool,
) {
    if current_depth > args.depth.max {
        return;
    }
    let children: Vec<(&String, &String)> = pkg.dependencies.iter().collect();
    let last = children.len().saturating_sub(1);
    for (i, (name, version)) in children.iter().enumerate() {
        let is_last = i == last;
        let connector = if is_last { "└── " } else { "├── " };
        let dep_path = format!("{name}@{version}");
        let (display_name, display_version) = if sanitize_tree {
            (
                aube_util::terminal::sanitize_inline(name),
                aube_util::terminal::sanitize_inline(version),
            )
        } else {
            (
                std::borrow::Cow::Borrowed(name.as_str()),
                std::borrow::Cow::Borrowed(version.as_str()),
            )
        };
        let extra = if args.long {
            let filename =
                aube_lockfile::dep_path_filename::dep_path_to_filename(&dep_path, vstore_max_len);
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                std::borrow::Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        } else {
            String::new()
        };
        // Cycle guard: if we've already printed this dep_path in the current
        // walk, mark it as deduped instead of recursing forever.
        let cycle_marker = if visited.contains(&dep_path) {
            " (cycle)"
        } else {
            ""
        };
        println!("{prefix}{connector}{display_name} {display_version}{extra}{cycle_marker}");

        if cycle_marker.is_empty() {
            visited.insert(dep_path.clone());
            if let Some(child) = graph.get_package(&dep_path) {
                let nested_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
                render_subtree(
                    graph,
                    child,
                    &nested_prefix,
                    args,
                    current_depth + 1,
                    visited,
                    vstore_max_len,
                    vstore_prefix,
                    sanitize_tree,
                );
            }
            visited.remove(&dep_path);
        }
    }
}

fn graph_needs_terminal_sanitization(graph: &LockfileGraph) -> bool {
    graph.importers.values().flatten().any(|dep| {
        aube_util::terminal::needs_inline_sanitization(&dep.name)
            || aube_util::terminal::needs_inline_sanitization(&dep.dep_path)
    }) || graph.packages.values().any(|pkg| {
        aube_util::terminal::needs_inline_sanitization(&pkg.version)
            || pkg.dependencies.iter().any(|(name, version)| {
                aube_util::terminal::needs_inline_sanitization(name)
                    || aube_util::terminal::needs_inline_sanitization(version)
            })
    })
}

/// JSON output: a single array with one entry per root importer (matching
/// `pnpm list --json`). Each entry contains `name`, `version`, `path`,
/// and nested `dependencies` / `devDependencies` / `optionalDependencies`
/// maps keyed by name.
fn render_json(
    dir: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    tree: &JsonTree<'_>,
    importer: &str,
) -> miette::Result<()> {
    let output = serde_json::Value::Array(vec![json_importer_value(dir, manifest, tree, importer)]);
    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .into_diagnostic()
            .wrap_err("failed to serialize list output")?
    );
    Ok(())
}

fn json_importer_value(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    tree: &JsonTree<'_>,
    importer_path: &str,
) -> serde_json::Value {
    let args = tree.args;
    let grouped = group_roots(
        tree.graph,
        importer_path,
        tree.filter,
        args.pattern.as_deref(),
    );

    let mut importer = serde_json::Map::new();
    importer.insert(
        "name".to_string(),
        serde_json::Value::String(
            manifest
                .name
                .clone()
                .unwrap_or_else(|| "(unnamed)".to_string()),
        ),
    );
    if let Some(v) = manifest.version.clone() {
        importer.insert("version".to_string(), serde_json::Value::String(v));
    }
    importer.insert(
        "path".to_string(),
        serde_json::Value::String(cwd.display().to_string()),
    );

    // `--depth=-1` lists project headers only — emit just name/version/path
    // and skip the dep maps. Pnpm's JSON output mirrors this shape.
    if !args.depth.include_direct {
        return serde_json::Value::Object(importer);
    }

    if !grouped.prod.is_empty() {
        importer.insert(
            "dependencies".to_string(),
            serde_json::Value::Object(tree.section(cwd, importer_path, &grouped.prod)),
        );
    }
    if !grouped.dev.is_empty() {
        importer.insert(
            "devDependencies".to_string(),
            serde_json::Value::Object(tree.section(cwd, importer_path, &grouped.dev)),
        );
    }
    if !grouped.optional.is_empty() {
        importer.insert(
            "optionalDependencies".to_string(),
            serde_json::Value::Object(tree.section(cwd, importer_path, &grouped.optional)),
        );
    }

    serde_json::Value::Object(importer)
}

/// Builds the dependency nodes of `list --json`. Each node carries the
/// `from` / `version` / `path` triple pnpm emits, which tools such as
/// electron-builder use to find the packages to ship.
struct JsonTree<'a> {
    root: &'a std::path::Path,
    graph: &'a LockfileGraph,
    args: &'a ListArgs,
    filter: DepFilter,
    dirs: PackageDirs,
    /// Importer path → `name` in its manifest, for workspace members.
    members: BTreeMap<String, String>,
}

impl<'a> JsonTree<'a> {
    fn load(
        root: &'a std::path::Path,
        graph: &'a LockfileGraph,
        args: &'a ListArgs,
        filter: DepFilter,
    ) -> miette::Result<Self> {
        let members = graph
            .importers
            .keys()
            .filter_map(|importer| {
                let manifest = root.join(importer).join("package.json");
                let name = aube_manifest::PackageJson::from_path(&manifest)
                    .ok()?
                    .name?;
                Some((importer.clone(), name))
            })
            .collect();
        Ok(Self {
            root,
            graph,
            args,
            filter,
            dirs: PackageDirs::load(root, graph)?,
            members,
        })
    }

    /// One top-level section of the importer at `importer_dir`.
    fn section(
        &self,
        importer_dir: &std::path::Path,
        importer: &str,
        roots: &[&DirectDep],
    ) -> serde_json::Map<String, serde_json::Value> {
        // Pre-seed with the listed importer so a workspace cycle back to it
        // is tagged on the first re-encounter.
        let mut visited = BTreeSet::from([importer_key(importer)]);
        roots
            .iter()
            .map(|dep| {
                let node = self.node(
                    importer_dir,
                    importer_dir,
                    &dep.name,
                    &dep.dep_path,
                    0,
                    &mut visited,
                );
                (dep.name.clone(), node)
            })
            .collect()
    }

    /// The node for the dependency `name` resolved to `dep_path`, `depth`
    /// levels below the direct deps. `importer_dir` is the listed project,
    /// which `link:` versions are relative to; `requester` is the directory
    /// of the package that depends on it.
    fn node(
        &self,
        importer_dir: &std::path::Path,
        requester: &std::path::Path,
        name: &str,
        dep_path: &str,
        depth: usize,
        visited: &mut BTreeSet<String>,
    ) -> serde_json::Value {
        let pkg = self.graph.get_package(dep_path);
        let link = match pkg {
            Some(pkg) => match &pkg.local_source {
                Some(LocalSource::Link(target)) => Some(target.clone()),
                _ => None,
            },
            // Some lockfile formats list a workspace dep as a direct dep
            // with no package entry.
            None => self
                .members
                .iter()
                .find(|(_, member)| *member == name)
                .map(|(importer, _)| std::path::PathBuf::from(importer)),
        };

        let (from, version, path, key) = if let Some(target) = &link {
            let mut dir = aube_util::path::normalize_lexical(&self.root.join(target));
            // An absolute target may spell the workspace through a symlink
            // (`/var` on macOS), so re-anchor it on the root's spelling.
            if target.is_absolute()
                && let Some(anchored) = reanchor(self.root, &dir)
            {
                dir = anchored;
            }
            let from = aube_manifest::PackageJson::from_path(&dir.join("package.json"))
                .ok()
                .and_then(|manifest| manifest.name)
                .unwrap_or_else(|| name.to_string());
            let base = aube_util::path::normalize_lexical(importer_dir);
            let relative = pathdiff::diff_paths(&dir, &base).unwrap_or_else(|| dir.clone());
            let version = format!("link:{}", relative.to_string_lossy().replace('\\', "/"));
            // A target may be absolute; importer keys are root-relative.
            let root = aube_util::path::normalize_lexical(self.root);
            let importer = pathdiff::diff_paths(&dir, &root).unwrap_or_else(|| dir.clone());
            let key = importer_key(&importer.to_string_lossy().replace('\\', "/"));
            (from, version, Some(dir), key)
        } else if let Some(pkg) = pkg {
            // A `file:` entry parsed from a lockfile has no real version;
            // report its source, as pnpm does.
            let version = match &pkg.local_source {
                Some(source) if pkg.extra_meta.contains_key(EXTRA_UNKNOWN_VERSION) => {
                    source.specifier()
                }
                _ => pkg.version.clone(),
            };
            let path = self
                .dirs
                .visible_from(dep_path, name, requester)
                .unwrap_or_else(|| self.dirs.resolve(dep_path, pkg).path);
            (
                pkg.registry_name().to_string(),
                version,
                Some(path),
                dep_path.to_string(),
            )
        } else {
            let tail = dep_path
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('@'))
                .unwrap_or(dep_path);
            let version = tail.split('(').next().unwrap_or(tail).to_string();
            (name.to_string(), version, None, dep_path.to_string())
        };

        let mut entry = serde_json::Map::new();
        entry.insert("from".to_string(), from.into());
        entry.insert("version".to_string(), version.into());
        // Children resolve from this package's own directory.
        let own_dir = path.clone().unwrap_or_else(|| requester.to_path_buf());
        if let Some(path) = path {
            entry.insert(
                "path".to_string(),
                path.to_string_lossy().into_owned().into(),
            );
        }

        if visited.contains(&key) {
            entry.insert("cycle".to_string(), true.into());
        } else if depth < self.args.depth.max {
            visited.insert(key.clone());
            let mut children = serde_json::Map::new();
            if link.is_some() {
                // A linked workspace member's deps live under its importer,
                // not on a package entry.
                let importer = key.strip_prefix(IMPORTER_KEY).unwrap_or(&key);
                let mut deps: Vec<&DirectDep> = self
                    .graph
                    .importers
                    .get(importer)
                    .into_iter()
                    .flatten()
                    .filter(|dep| self.filter.keeps(dep.dep_type))
                    .collect();
                deps.sort_by(|a, b| a.name.cmp(&b.name));
                for dep in deps {
                    let node = self.node(
                        importer_dir,
                        &own_dir,
                        &dep.name,
                        &dep.dep_path,
                        depth + 1,
                        visited,
                    );
                    children.insert(dep.name.clone(), node);
                }
            } else if let Some(pkg) = pkg {
                for (child, tail) in &pkg.dependencies {
                    // `file:`, git and tarball children are keyed by a
                    // hash, not by the spec their parent records.
                    let child_path = aube_lockfile::resolve_dep_edge(child, tail, |key| {
                        self.graph.get_package(key).is_some()
                    })
                    .unwrap_or_else(|| format!("{child}@{tail}"));
                    let node = self.node(
                        importer_dir,
                        &own_dir,
                        child,
                        &child_path,
                        depth + 1,
                        visited,
                    );
                    children.insert(child.clone(), node);
                }
            }
            visited.remove(&key);
            if !children.is_empty() {
                entry.insert("dependencies".to_string(), children.into());
            }
        }
        entry.into()
    }
}

/// Respell `dir` under `root` if it lies inside it by another name. Symlinks
/// below the root are kept: the lockfile names members by those paths.
fn reanchor(root: &std::path::Path, dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let real_root = root.canonicalize().ok()?;
    let inside = match dir
        .ancestors()
        .find(|ancestor| ancestor.canonicalize().is_ok_and(|real| real == real_root))
    {
        Some(alias) => dir.strip_prefix(alias).ok()?.to_path_buf(),
        // A symlink from outside the workspace into it.
        None => dir
            .canonicalize()
            .ok()?
            .strip_prefix(&real_root)
            .ok()?
            .to_path_buf(),
    };
    Some(aube_util::path::normalize_lexical(&root.join(inside)))
}

/// Marks a cycle-guard key as a workspace importer rather than a dep_path.
const IMPORTER_KEY: &str = "importer:";

fn importer_key(importer: &str) -> String {
    let importer = if importer.is_empty() { "." } else { importer };
    format!("{IMPORTER_KEY}{importer}")
}

/// Parseable output: one line per package, tab-separated
/// `<dep_path>\t<name>\t<version>`. Matches `pnpm list --parseable` closely
/// enough for shell pipelines; depth-limited walk, no tree characters.
fn render_parseable_for_importer(
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
) -> miette::Result<()> {
    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely so the only thing on stdout is the importer dir line
    // emitted by the caller. Without this guard, projects with deps
    // would still print dep records that pnpm suppresses.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, args.pattern.as_deref());

    // Collect roots + transitives (respecting --depth) into a BTreeMap so
    // output is stable and deduplicated.
    let mut out: BTreeMap<String, (String, String)> = BTreeMap::new();
    for dep in grouped
        .prod
        .iter()
        .chain(grouped.optional.iter())
        .chain(grouped.dev.iter())
    {
        if let Some(pkg) = graph.get_package(&dep.dep_path) {
            out.insert(
                dep.dep_path.clone(),
                (pkg.name.clone(), pkg.version.clone()),
            );
            if args.depth.includes_transitive() {
                collect_transitive(graph, pkg, args.depth.max, 1, &mut out);
            }
        }
    }

    for (dep_path, (name, version)) in &out {
        println!("{dep_path}\t{name}\t{version}");
    }
    Ok(())
}

fn collect_transitive(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    max_depth: usize,
    current_depth: usize,
    out: &mut BTreeMap<String, (String, String)>,
) {
    if current_depth > max_depth {
        return;
    }
    for (name, version) in &pkg.dependencies {
        let dep_path = format!("{name}@{version}");
        if out.contains_key(&dep_path) {
            continue;
        }
        if let Some(child) = graph.get_package(&dep_path) {
            out.insert(
                dep_path.clone(),
                (child.name.clone(), child.version.clone()),
            );
            collect_transitive(graph, child, max_depth, current_depth + 1, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{LockedPackage, LockfileGraph};

    fn mk_pkg(name: &str, version: &str, deps: &[(&str, &str)]) -> LockedPackage {
        let mut dependencies = BTreeMap::new();
        for (n, v) in deps {
            dependencies.insert((*n).to_string(), (*v).to_string());
        }
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            integrity: None,
            dependencies,
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        }
    }

    // Regression guard for greptile feedback on PR #36: a root→root cycle
    // (a@1.0.0 → b@1.0.0 → a@1.0.0) must be tagged on the first re-encounter
    // of the root. That requires pre-seeding `visited` with the root's own
    // dep_path before descending.
    #[test]
    fn json_tree_tags_root_cycle_on_first_reencounter() {
        let a = mk_pkg("a", "1.0.0", &[("b", "1.0.0")]);
        let b = mk_pkg("b", "1.0.0", &[("a", "1.0.0")]);
        let mut packages = BTreeMap::new();
        packages.insert("a@1.0.0".to_string(), a.clone());
        packages.insert("b@1.0.0".to_string(), b);
        let graph = LockfileGraph {
            importers: BTreeMap::new(),
            packages,
            ..Default::default()
        };

        let args = ListArgs {
            pattern: None,
            dev: false,
            prod: false,
            global: false,
            depth: Depth {
                include_direct: true,
                max: usize::MAX,
            },
            format: ListFormat::Json,
            json: true,
            long: false,
            lockfile_only: false,
            parseable: false,
        };

        let root = std::path::Path::new("/nonexistent");
        let tree = JsonTree {
            root,
            graph: &graph,
            args: &args,
            filter: DepFilter::from_flags(false, false),
            dirs: PackageDirs::load(root, &graph).unwrap(),
            members: BTreeMap::new(),
        };
        let dep = DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        };
        let section = tree.section(root, ".", &[&dep]);
        let children = section["a"]["dependencies"].as_object().unwrap();

        let b_entry = children.get("b").expect("b missing");
        let b_obj = b_entry.as_object().unwrap();
        assert!(b_obj.get("cycle").is_none(), "b should not be a cycle");
        let b_deps = b_obj
            .get("dependencies")
            .and_then(|v| v.as_object())
            .expect("b.dependencies missing");
        let a_entry = b_deps.get("a").expect("a missing under b");
        let a_obj = a_entry.as_object().unwrap();
        assert_eq!(a_obj.get("cycle"), Some(&serde_json::Value::Bool(true)));
        assert!(
            a_obj.get("dependencies").is_none(),
            "cycled node should not recurse further"
        );
    }

    #[test]
    fn tree_sanitization_scan_detects_formatting_in_dependency_labels() {
        let safe = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("child", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(!graph_needs_terminal_sanitization(&safe));

        let unsafe_path_graph = LockfileGraph {
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "child".to_string(),
                    dep_path: "child@2.0.0\u{202E}".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("2.0.0".to_string()),
                }],
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_path_graph));

        let unsafe_graph = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("chi\u{202E}ld", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_graph));
    }
}
