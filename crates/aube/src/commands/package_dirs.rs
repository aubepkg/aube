//! Where each locked package lives on disk, for read-only commands
//! (`licenses`, `list --json`) that report or open installed packages.

use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use std::path::{Path, PathBuf};

/// The installed layout of the project rooted at `root`.
pub(super) struct PackageDirs {
    root: PathBuf,
    aube_dir: PathBuf,
    layout: Option<crate::state::InstallLayoutState>,
    virtual_store_dir_max_length: usize,
    placements: Option<aube_linker::HoistedPlacements>,
    /// `modulesDir` of the importers' hoisted copies.
    modules_dir_name: String,
}

pub(super) struct PackageDir {
    pub path: PathBuf,
    /// The directory is a `link:` target rather than a materialized copy.
    pub linked: bool,
}

impl PackageDirs {
    pub(super) fn load(cwd: &Path, graph: &LockfileGraph) -> jdx_err::Result<Self> {
        let aube_dir = super::resolve_virtual_store_dir_for_cwd(cwd);
        // Prefer the recorded layout over current config: the install may have
        // used a one-shot `--node-linker=hoisted` override.
        let layout = crate::state::read_state_layout(cwd)
            .or_else(|| crate::state::read_default_state_layout(cwd));
        let virtual_store_dir_max_length = layout
            .as_ref()
            .and_then(|layout| layout.virtual_store_dir_max_length)
            .unwrap_or_else(|| super::resolve_virtual_store_dir_max_length_for_cwd(cwd));
        let installed_hoisted = layout
            .as_ref()
            .map(|layout| matches!(layout.linker, crate::state::InstallLayoutMode::Hoisted))
            .unwrap_or_else(|| {
                super::with_settings_ctx(cwd, |ctx| {
                    matches!(
                        aube_settings::resolved::node_linker(ctx),
                        aube_settings::resolved::NodeLinker::Hoisted
                    )
                })
            });
        // What the install used: recorded, or inferred from older state.
        let installed_modules_dir_name = layout
            .as_ref()
            .map(|layout| layout.modules_dir_name.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                layout
                    .as_ref()
                    .and_then(|layout| infer_legacy_modules_dir_name(cwd, layout, graph))
            });
        // Older state may give nothing to infer from; the current setting is
        // right unless it changed since the install.
        let modules_dir_name = installed_modules_dir_name
            .unwrap_or_else(|| super::resolve_modules_dir_name_for_cwd(cwd));
        let hoisted_placements = if installed_hoisted {
            let recorded_hoisting_limits = layout
                .as_ref()
                .and_then(|layout| layout.hoisting_limits)
                .map(|limits| match limits {
                    crate::state::InstallHoistingLimits::None => aube_linker::HoistingLimits::None,
                    crate::state::InstallHoistingLimits::Workspaces => {
                        aube_linker::HoistingLimits::Workspaces
                    }
                    crate::state::InstallHoistingLimits::Dependencies => {
                        aube_linker::HoistingLimits::Dependencies
                    }
                });
            // Prefer the exact linker-produced map. Replanning the full graph can
            // change which conflicting version owns a root placement after a
            // filtered install.
            Some(match crate::state::read_hoisted_placements(cwd) {
                Some(placements) => placements,
                None if layout.is_none() => {
                    not_yet_installed_placements(cwd, graph).map_err(jdx_err::Report::diagnostic)?
                }
                None => match recorded_hoisting_limits {
                    Some(limits) => aube_linker::HoistedPlacements::from_graph(
                        cwd,
                        graph,
                        &modules_dir_name,
                        limits,
                    )
                    .map_err(jdx_err::Report::diagnostic)?,
                    None => legacy_hoisted_placements(cwd, graph, &modules_dir_name)
                        .map_err(jdx_err::Report::diagnostic)?,
                },
            })
        } else {
            None
        };

        Ok(Self {
            modules_dir_name,
            root: cwd.to_path_buf(),
            aube_dir,
            layout,
            virtual_store_dir_max_length,
            placements: hoisted_placements,
        })
    }

    /// The hoisted copy of `dep_path` that `requester` would load as `name`,
    /// for a package placed more than once. `None` outside a hoisted layout.
    pub(super) fn visible_from(
        &self,
        dep_path: &str,
        name: &str,
        requester: &Path,
    ) -> Option<PathBuf> {
        let dirs = self.placements.as_ref()?.all_package_dirs(dep_path);
        nearest_visible(dirs, name, &self.modules_dir_name, requester).map(Path::to_path_buf)
    }

    /// The directory of `pkg`, keyed `dep_path` in the graph. Computed from
    /// the layout, so it need not exist (e.g. before an install).
    pub(super) fn resolve(&self, dep_path: &str, pkg: &LockedPackage) -> PackageDir {
        let recorded_link_dir = self
            .layout
            .as_ref()
            .and_then(|layout| layout.packages.get(dep_path))
            .filter(|package| package.link)
            .and_then(|package| {
                self.root
                    .join(&package.package_json_path)
                    .parent()
                    .map(Path::to_path_buf)
            });
        let linked = recorded_link_dir.is_some()
            || matches!(pkg.local_source.as_ref(), Some(LocalSource::Link(_)));
        let path = match (pkg.local_source.as_ref(), recorded_link_dir) {
            (Some(LocalSource::Link(path)), _) => self.root.join(path),
            (None, Some(path)) => path,
            _ => self
                .placements
                .as_ref()
                .and_then(|placements| placements.package_dir(dep_path))
                .map(Path::to_path_buf)
                .unwrap_or_else(|| {
                    virtual_store_pkg_dir(
                        &self.aube_dir,
                        dep_path,
                        &pkg.name,
                        self.virtual_store_dir_max_length,
                    )
                }),
        };
        PackageDir { path, linked }
    }
}

/// With no install on record, find the packages on disk and, if there are
/// none, predict where the current settings would put them.
fn not_yet_installed_placements(
    cwd: &Path,
    graph: &LockfileGraph,
) -> Result<aube_linker::HoistedPlacements, aube_linker::Error> {
    let modules_dir_name = super::resolve_modules_dir_name_for_cwd(cwd);
    let found = legacy_hoisted_placements(cwd, graph, &modules_dir_name)?;
    if found.iter().next().is_some() {
        return Ok(found);
    }
    let limits = super::with_settings_ctx(cwd, aube_settings::resolved::hoisting_limits);
    aube_linker::HoistedPlacements::planned(
        cwd,
        graph,
        &modules_dir_name,
        super::settings_hoisting_limits_to_linker(limits),
    )
}

/// Infer `modulesDir` from the root importer's recorded direct entries in
/// state written before the field was persisted explicitly.
fn infer_legacy_modules_dir_name(
    root: &Path,
    layout: &crate::state::InstallLayoutState,
    graph: &LockfileGraph,
) -> Option<String> {
    let entries = layout.direct_entries.get(".")?;
    let deps = graph.importers.get(".")?;
    modules_dir_of_entries(root, entries, deps.iter().map(|dep| dep.name.as_str()))
}

/// The directory holding the recorded `<modules dir>/<name>` entries. Entries
/// are matched by name, not position: the lockfile may have gained or
/// reordered dependencies since the install that recorded them.
fn modules_dir_of_entries<'a>(
    root: &Path,
    entries: &[String],
    names: impl Iterator<Item = &'a str> + Clone,
) -> Option<String> {
    entries.iter().find_map(|entry| {
        let entry = Path::new(entry);
        // The longest match, so `node` does not claim `@types/node`.
        let depth = names
            .clone()
            .filter(|name| entry.ends_with(name))
            .map(|name| Path::new(name).components().count())
            .max()?;
        let dir = entry.ancestors().nth(depth)?;
        // `…/@x/<name>` is either `modulesDir` ending in `@x`, or a package
        // `@x/<name>` that is no longer listed. Only the installed package
        // itself can say which.
        let parent = dir.file_name()?.to_string_lossy();
        if parent.starts_with('@') {
            let manifest = root.join(entry).join("package.json");
            let installed = aube_manifest::PackageJson::from_path(&manifest).ok()?;
            if installed.name?.starts_with(&format!("{parent}/")) {
                return None;
            }
        }
        Some(dir.to_string_lossy().into_owned())
    })
}

/// Legacy layout state did not record `hoistingLimits`. Reconstruct every
/// possible plan and choose the one that matches the most package directories
/// on disk, instead of consulting mutable current settings.
fn legacy_hoisted_placements(
    cwd: &Path,
    graph: &LockfileGraph,
    modules_dir_name: &str,
) -> Result<aube_linker::HoistedPlacements, aube_linker::Error> {
    let mut best = None;
    for limits in [
        aube_linker::HoistingLimits::None,
        aube_linker::HoistingLimits::Workspaces,
        aube_linker::HoistingLimits::Dependencies,
    ] {
        let placements =
            aube_linker::HoistedPlacements::from_graph(cwd, graph, modules_dir_name, limits)?;
        let matches = graph
            .packages
            .keys()
            .filter(|dep_path| placements.package_dir(dep_path).is_some())
            .count();
        if best
            .as_ref()
            .is_none_or(|(best_matches, _)| matches > *best_matches)
        {
            best = Some((matches, placements));
        }
    }
    Ok(best.map_or_else(
        aube_linker::HoistedPlacements::default,
        |(_, placements)| placements,
    ))
}

/// Resolve the on-disk virtual-store directory for a single package.
///
/// Mirrors the linker's naming rules: every dep_path (including
/// scoped ones) is run through `dep_path_to_filename` to produce a
/// single flat entry name under the per-project virtual store, then
/// we walk into its `node_modules/<name>` for the materialized
/// package. Scoped names survive as `@scope+name@version` in the
/// entry name and still as `@scope/name` inside that entry's nested
/// `node_modules/`.
///
/// `aube_dir` is the resolved `virtualStoreDir` — the caller threads
/// it in via `commands::resolve_virtual_store_dir_for_cwd` so a
/// custom override lands on the same path the linker wrote to.
fn virtual_store_pkg_dir(
    aube_dir: &Path,
    dep_path: &str,
    name: &str,
    virtual_store_dir_max_length: usize,
) -> PathBuf {
    use aube_lockfile::dep_path_filename::dep_path_to_filename;
    aube_dir
        .join(dep_path_to_filename(dep_path, virtual_store_dir_max_length))
        .join("node_modules")
        .join(name)
}

/// Of the `<owner>/<modules dir>/<name>` copies, the one Node finds first
/// walking up from `requester`: the deepest `owner` that contains it. An
/// importer's copies sit under `modules_dir`, which may span several
/// components; copies nested inside a package sit under `node_modules`.
fn nearest_visible<'a>(
    dirs: &'a [PathBuf],
    name: &str,
    modules_dir: &str,
    requester: &Path,
) -> Option<&'a Path> {
    let name_depth = Path::new(name).components().count();
    let owner = |dir: &'a Path| {
        let modules = dir.ancestors().nth(name_depth)?;
        let depth = if modules.ends_with(modules_dir) {
            Path::new(modules_dir).components().count()
        } else {
            1
        };
        modules.ancestors().nth(depth)
    };
    dirs.iter()
        .filter_map(|dir| Some((owner(dir)?, dir)))
        .filter(|(owner, _)| requester.starts_with(owner))
        .max_by_key(|(owner, _)| owner.components().count())
        .map(|(_, dir)| dir.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_visible_picks_the_copy_the_requester_would_load() {
        let dirs = [
            PathBuf::from("/ws/node_modules/@s/dep"),
            PathBuf::from("/ws/packages/app/node_modules/@s/dep"),
        ];
        let pick = |from: &str| nearest_visible(&dirs, "@s/dep", "node_modules", Path::new(from));
        assert_eq!(pick("/ws/packages/app"), Some(dirs[1].as_path()));
        assert_eq!(pick("/ws/packages/lib"), Some(dirs[0].as_path()));
        assert_eq!(pick("/ws/node_modules/other"), Some(dirs[0].as_path()));
    }

    #[test]
    fn nearest_visible_handles_a_nested_modules_dir() {
        let dirs = [
            PathBuf::from("/ws/packages/app/vendor/modules/dep"),
            PathBuf::from("/ws/packages/lib/vendor/modules/dep"),
            PathBuf::from("/ws/packages/lib/vendor/modules/a/node_modules/dep"),
        ];
        let pick = |from: &str| nearest_visible(&dirs, "dep", "vendor/modules", Path::new(from));
        assert_eq!(pick("/ws/packages/lib"), Some(dirs[1].as_path()));
        assert_eq!(
            pick("/ws/packages/lib/vendor/modules/a"),
            Some(dirs[2].as_path())
        );
    }

    #[test]
    fn modules_dir_is_read_from_the_entry_of_the_same_name() {
        let root = tempfile::tempdir().unwrap();
        let install = |entry: &str, name: &str| {
            let dir = root.path().join(entry);
            std::fs::create_dir_all(&dir).unwrap();
            let manifest = format!(r#"{{"name":"{name}","version":"1.0.0"}}"#);
            std::fs::write(dir.join("package.json"), manifest).unwrap();
            vec![entry.to_string()]
        };
        let infer = |entries: &[String], names: &[&str]| {
            modules_dir_of_entries(root.path(), entries, names.iter().copied())
        };

        let plain = install("vendor/modules/is-odd", "is-odd");
        let found = infer(&plain, &["@types/node", "is-odd"]);
        assert_eq!(found.as_deref(), Some("vendor/modules"));
        assert_eq!(infer(&plain, &["@types/node"]), None);

        let scoped = install("node_modules/@types/node", "@types/node");
        let found = infer(&scoped, &["node", "@types/node"]);
        assert_eq!(found.as_deref(), Some("node_modules"));
        // Unlisted since the install: the scope is not a modules directory.
        assert_eq!(infer(&scoped, &["node"]), None);

        for modules_dir in ["@vendor", "vendor/@modules"] {
            let entries = install(&format!("{modules_dir}/is-odd"), "is-odd");
            assert_eq!(infer(&entries, &["is-odd"]).as_deref(), Some(modules_dir));
        }
    }
}
