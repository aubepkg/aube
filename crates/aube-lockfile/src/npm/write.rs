use crate::{DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::raw::{HAS_INSTALL_SCRIPT_KEY, RawNpmLockfile};

#[derive(Debug, Serialize)]
struct WriteNpmLockfile<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(rename = "lockfileVersion")]
    lockfile_version: u32,
    requires: bool,
    packages: BTreeMap<String, WriteNpmPackage<'a>>,
}

// Field order here doesn't reach the file: `write` re-sorts every object
// with `sort_keys_like_npm`, the same rule npm applies on its own writes.
#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct WriteNpmPackage<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_install_script: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    license: Option<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    dependencies: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bundle_dependencies: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    dev_dependencies: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    optional_dependencies: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    peer_dependencies: BTreeMap<&'a str, &'a str>,
    /// Paired with `peer_dependencies` above. Required for round-trip
    /// parity: the `optional: true` bit gates
    /// `hoist_auto_installed_peers` and `detect_unmet_peers` — dropping
    /// it on write-back would silently re-flag every optional peer as
    /// required on the next install. Only the `optional` key is
    /// meaningful; other fields npm may add elsewhere aren't modeled.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    peer_dependencies_meta: BTreeMap<&'a str, WriteNpmPeerDepMeta>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    bin: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    engines: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    os: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cpu: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    libc: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deprecated: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    funding: Option<serde_json::Value>,
    /// The root manifest's `workspaces` field, copied verbatim as npm
    /// does, so npm and aube rewrites don't flip it back and forth.
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces: Option<&'a aube_manifest::Workspaces>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    link: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    peer: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dev: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    optional: bool,
    /// npm v3 collapses the "reachable via dev *and* via optional,
    /// but never via production" case into a single `devOptional`
    /// flag. Emitting both `dev: true` and `optional: true` instead
    /// would trip `npm install --omit=dev` into dropping a package
    /// that should have stayed because it's still reachable via
    /// the optional chain (or vice versa with `--omit=optional`).
    #[serde(rename = "devOptional", skip_serializing_if = "std::ops::Not::not")]
    dev_optional: bool,
}

/// Serialized form of a `peerDependenciesMeta` entry. Mirrors the
/// reader's `RawNpmPeerDepMeta` so writer → reader → writer round
/// trips byte-identically for every meta variant we model today.
#[derive(Debug, Serialize, Default)]
struct WriteNpmPeerDepMeta {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    optional: bool,
}

/// Serialize a [`LockfileGraph`] as a `package-lock.json` v3 file.
///
/// The graph is flat (one entry per `name@version`, peer contexts
/// collapsed to a single `(name, version)` identity) and npm wants a
/// hoist + nest layout, so we rebuild it here. Algorithm:
///
/// 1. Place each root direct dep at `node_modules/<name>` — these are
///    the "hoisted" versions.
/// 2. BFS from each placed node: for every child dep, walk up the
///    ancestor chain looking for a matching entry. If an ancestor
///    already carries the right version, the child resolves through
///    nested-resolution and needs no entry of its own. Otherwise,
///    hoist to root if the root slot is free or already matches; if
///    the root is occupied by a different version, nest directly
///    under the current node.
/// 3. Continue until the queue drains. Cycles terminate because each
///    install_path is placed at most once.
///
/// Lossy areas (documented so callers know what to expect):
///  - Peer-contextualized variants of the same `name@version` collapse
///    to one entry. npm's layout can't represent per-context peers.
///  - Registry `resolved` tarball URLs are emitted when they were
///    present in the parsed graph. Graphs synthesized without
///    `tarball_url` fall back to npm's tolerated no-`resolved` form.
///  - `file:` directory deps are emitted as npm does: a `link: true`
///    entry at `node_modules/<name>` plus a target entry at the
///    directory's path. `file:` tarballs emit `resolved: file:<path>`.
///    `link:` deps are emitted the same way, without the target's own
///    dependencies, which aube doesn't install. Git and remote-tarball
///    sources emit their pinned `resolved:` URL.
///    Workspace `link:` packages are emitted as importer entries plus
///    a root `node_modules/<name>` link record.
pub fn write(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    write_with_project_root(
        path,
        path.parent().unwrap_or_else(|| Path::new(".")),
        graph,
        manifest,
    )
}

/// Write a relocated lockfile without changing project-relative manifest and source paths.
pub fn write_with_project_root(
    path: &Path,
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    let (graph, plain_links) = links_as_directories(project_dir, graph);
    let graph = &*graph;
    // Key packages by `name@version` (ignore peer-context suffix) so
    // lookups from parent deps resolve to one canonical entry even if
    // the graph has several contextualized variants.
    let mut canonical = crate::build_canonical_map(graph);
    for pkg in graph.packages.values().filter(|pkg| {
        matches!(
            pkg.local_source,
            Some(
                LocalSource::Git(_)
                    | LocalSource::RemoteTarball(_)
                    | LocalSource::Directory(_)
                    | LocalSource::Tarball(_)
            )
        )
    }) {
        canonical
            .entry(super::canonical_key_from_dep_path(&pkg.dep_path))
            .or_insert(pkg);
    }

    // Compute reachability for dev/optional flags. A package is
    // `dev: true` iff it's only reachable from dev roots; `optional:
    // true` iff it's only reachable from optional roots. Production
    // wins the tie: if a package is reachable from any prod root, it
    // gets neither flag.
    let roots = graph.importers.get(".").cloned().unwrap_or_default();
    let all_roots: Vec<DirectDep> = graph
        .importers
        .values()
        .flat_map(|deps| deps.iter().cloned())
        .collect();
    let non_peer_reach = non_peer_reachable(&canonical, &all_roots);
    let prod_reach = reachable_from(&canonical, &all_roots, DepType::Production, true);
    let dev_reach = reachable_from(&canonical, &all_roots, DepType::Dev, false);
    let dev_required_reach = reachable_from(&canonical, &all_roots, DepType::Dev, true);
    let opt_reach = optional_reach(&canonical, &all_roots, &prod_reach);

    // Build a hoist/nest tree keyed by a sequence of "node_modules"
    // path segments — e.g. `["foo"]` for `node_modules/foo`,
    // `["foo", "bar"]` for `node_modules/foo/node_modules/bar`. Shared
    // with bun (which renders the same segment list as `foo/bar`).
    let root_tree_roots = non_link_roots(graph, &roots);
    let preferred_placements = preferred_placements(path, &canonical);
    let tree = super::build_hoist_tree(
        &canonical,
        &root_tree_roots,
        Some(&preferred_placements),
        &BTreeSet::new(),
    );
    // For the npm writer, re-key the tree by install_path strings.
    let mut placed: BTreeMap<String, String> = tree
        .into_iter()
        .map(|(segs, key)| (super::segments_to_install_path(&segs), key))
        .collect();

    // Build the JSON structure.
    let root_key = ""; // npm's root importer install path.

    let mut packages: BTreeMap<String, WriteNpmPackage> = BTreeMap::new();
    let libc_for = PriorLibc::read(path, manifest).decider();

    // Root importer entry — mirrors the manifest's dep fields.
    packages.insert(
        root_key.to_string(),
        WriteNpmPackage {
            name: manifest.name.as_deref(),
            version: manifest.version.as_deref(),
            dependencies: borrow_map(&manifest.dependencies),
            dev_dependencies: borrow_map(&manifest.dev_dependencies),
            optional_dependencies: borrow_map(&manifest.optional_dependencies),
            peer_dependencies: borrow_map(&manifest.peer_dependencies),
            engines: borrow_map(&manifest.engines),
            workspaces: manifest.workspaces.as_ref(),
            funding: manifest_funding(manifest),
            ..Default::default()
        },
    );

    // A freshly resolved graph has no `link:` package for a member that
    // nothing depends on, so read the members' own package.json, as the
    // bun writer does. It also says whether a member has a version, which
    // a `link:` package read from npm's lockfile records as `0.0.0`.
    let member_manifests: BTreeMap<&str, aube_manifest::PackageJson> = graph
        .importers
        .keys()
        .filter(|importer| *importer != ".")
        .filter_map(|importer| {
            let manifest_path = project_dir.join(importer).join("package.json");
            let manifest = aube_manifest::PackageJson::from_path(&manifest_path).ok()?;
            Some((importer.as_str(), manifest))
        })
        .collect();

    for (importer_path, importer_roots) in graph.importers.iter().filter(|(path, _)| *path != ".") {
        let (name, version, peer_dependencies, peer_dependencies_meta, declared) =
            if let Some(pkg) = workspace_package_for_importer(graph, importer_path) {
                (
                    pkg.name.as_str(),
                    member_manifests
                        .get(importer_path.as_str())
                        .map_or(Some(pkg.version.as_str()), |manifest| {
                            manifest.version.as_deref()
                        }),
                    &pkg.peer_dependencies,
                    optional_peers_meta(
                        pkg.peer_dependencies_meta
                            .iter()
                            .filter(|(_, meta)| meta.optional)
                            .map(|(name, _)| name.as_str()),
                    ),
                    &pkg.declared_dependencies,
                )
            } else if let Some(manifest) = member_manifests.get(importer_path.as_str()) {
                let Some(name) = member_link_name(manifest, importer_path) else {
                    continue;
                };
                (
                    name,
                    manifest.version.as_deref(),
                    &manifest.peer_dependencies,
                    optional_peers_meta(
                        manifest
                            .extra
                            .get("peerDependenciesMeta")
                            .and_then(serde_json::Value::as_object)
                            .into_iter()
                            .flat_map(|meta| meta.keys())
                            .map(String::as_str)
                            .filter(|peer| manifest.peer_dependency_is_optional(peer)),
                    ),
                    &manifest.dependencies,
                )
            } else {
                continue;
            };
        let (mut dependencies, dev_dependencies, optional_dependencies) =
            dep_sections_from_direct_deps(importer_roots);
        // Required importer peers become production direct deps (both on
        // resolve under autoInstallPeers and on npm read), but npm keeps
        // a peer-only declaration in `peerDependencies` alone. A matching
        // peer spec marks the peer-derived entry, unless the workspace's
        // declared dependencies show it also owns that name.
        dependencies.retain(|name, spec| {
            declared.get(*name).map(String::as_str) == Some(*spec)
                || peer_dependencies.get(*name).map(String::as_str) != Some(*spec)
        });
        let workspace_pkg = workspace_package_for_importer(graph, importer_path);
        let importer_has_install_script = workspace_pkg.is_some_and(has_install_script);
        // npm copies the member's own `funding` verbatim, so a loaded
        // manifest is authoritative (no `funding` there means none). The
        // lockfile's value only stands in when the manifest is missing.
        let funding = member_manifests
            .get(importer_path.as_str())
            .map_or_else(|| workspace_pkg.and_then(npm_funding), manifest_funding);
        // npm copies the member's own `os` / `cpu` as written, like `funding`.
        let (os, cpu) = member_manifests.get(importer_path.as_str()).map_or_else(
            || {
                workspace_pkg
                    .map_or_else(Default::default, |pkg| (pkg.os.to_vec(), pkg.cpu.to_vec()))
            },
            |manifest| {
                (
                    manifest_platform(manifest, "os"),
                    manifest_platform(manifest, "cpu"),
                )
            },
        );
        packages.insert(
            importer_path.clone(),
            WriteNpmPackage {
                // npm names a member only when it differs from its folder.
                name: (importer_path.rsplit('/').next() != Some(name)).then_some(name),
                version,
                has_install_script: importer_has_install_script,
                os,
                cpu,
                engines: member_manifests.get(importer_path.as_str()).map_or_else(
                    || {
                        workspace_pkg
                            .map(|pkg| borrow_map(&pkg.engines))
                            .unwrap_or_default()
                    },
                    |manifest| borrow_map(&manifest.engines),
                ),
                funding,
                dependencies,
                dev_dependencies,
                optional_dependencies,
                peer_dependencies: borrow_map(peer_dependencies),
                peer_dependencies_meta,
                ..Default::default()
            },
        );
        packages.insert(
            format!("node_modules/{name}"),
            WriteNpmPackage {
                resolved: Some(importer_path.clone()),
                link: true,
                ..Default::default()
            },
        );

        let workspace_tree_roots = non_link_roots(graph, importer_roots);
        let workspace_tree =
            super::build_hoist_tree(&canonical, &workspace_tree_roots, None, &BTreeSet::new());
        // Skip subtrees whose top-level segment is already hoisted to
        // `node_modules/<name>` at the same canonical version: Node's
        // upward `node_modules` walk from `<importer>/...` resolves to
        // the root copy, so the workspace-nested entries are dead
        // weight. npm's writer omits them, and emitting them produces
        // round-trip diffs vs npm-generated lockfiles.
        let redundant_tops: BTreeSet<String> = workspace_tree
            .iter()
            .filter(|(segs, key)| {
                segs.len() == 1
                    && placed
                        .get(&format!("node_modules/{}", segs[0]))
                        .is_some_and(|root_key| root_key == *key)
            })
            .map(|(segs, _)| segs[0].clone())
            .collect();
        for (segs, canonical_key) in workspace_tree {
            if redundant_tops.contains(&segs[0]) {
                continue;
            }
            let install_path =
                format!("{importer_path}/{}", super::segments_to_install_path(&segs));
            placed.entry(install_path).or_insert(canonical_key);
        }
    }

    // A directory link resolves children from its source, which can be outside
    // the importing member's ancestor chain. Give that source its own tree.
    let mut directory_queue: Vec<String> = placed.values().cloned().collect();
    let mut visited_directories = BTreeSet::new();
    let enclosing_dirs: Vec<String> = graph
        .importers
        .keys()
        .filter(|importer| *importer != ".")
        .cloned()
        .chain(
            canonical
                .values()
                .filter_map(|pkg| match &pkg.local_source {
                    Some(LocalSource::Directory(dir)) => Some(directory_target(project_dir, dir)),
                    _ => None,
                }),
        )
        .collect();
    while let Some(key) = directory_queue.pop() {
        let Some(pkg) = canonical.get(&key) else {
            continue;
        };
        let Some(LocalSource::Directory(dir)) = &pkg.local_source else {
            continue;
        };
        if !visited_directories.insert(key) {
            continue;
        }
        let roots: Vec<DirectDep> = pkg
            .dependencies
            .iter()
            .map(|(name, value)| DirectDep {
                name: name.clone(),
                dep_path: super::child_canonical_key(name, value),
                dep_type: DepType::Production,
                specifier: pkg.declared_dependencies.get(name).cloned(),
            })
            .collect();
        let tree = super::build_hoist_tree(&canonical, &roots, None, &BTreeSet::new());
        // Only the root copy is a shortcut when no other linked directory or
        // member encloses this one; an enclosing directory's own
        // `node_modules` is searched first and may hold another version.
        let target = directory_target(project_dir, dir);
        let enclosed = enclosing_dirs
            .iter()
            .any(|outer| target.starts_with(&format!("{outer}/")));
        let redundant_tops: BTreeSet<_> = tree
            .iter()
            .filter(|(segments, child_key)| {
                !enclosed
                    && !dir.is_absolute()
                    && !dir.starts_with("..")
                    && segments.len() == 1
                    && placed.get(&format!("node_modules/{}", segments[0])) == Some(*child_key)
            })
            .map(|(segments, _)| segments[0].clone())
            .collect();
        for (segments, child_key) in tree {
            if redundant_tops.contains(&segments[0]) {
                continue;
            }
            let install_path = format!(
                "{}/{}",
                directory_target(project_dir, dir),
                super::segments_to_install_path(&segments)
            );
            if placed.insert(install_path, child_key.clone()).is_none() {
                directory_queue.push(child_key);
            }
        }
    }

    // npm links a `file:` directory to its target, so the link's nested
    // `node_modules` live under the target path, where the reader looks.
    let placed: BTreeMap<String, String> = placed
        .iter()
        .map(|(install_path, key)| {
            let remapped = install_path
                .match_indices("/node_modules/")
                .find_map(|(idx, _)| {
                    let pkg = canonical.get(placed.get(&install_path[..idx])?)?;
                    let Some(LocalSource::Directory(dir)) = &pkg.local_source else {
                        return None;
                    };
                    Some(format!(
                        "{}{}",
                        directory_target(project_dir, dir),
                        &install_path[idx..]
                    ))
                })
                .unwrap_or_else(|| install_path.clone());
            (remapped, key.clone())
        })
        .collect();

    for (install_path, canonical_key) in &placed {
        let Some(pkg) = canonical.get(canonical_key).copied() else {
            continue;
        };
        // Re-serialize pkg.dependencies as `name → version` (strip
        // peer suffixes so npm's parser sees plain version ranges).
        // npm's format wants semver ranges here in theory, but since
        // we only have exact resolved versions, emit those — real
        // npm does the same thing for nested packages.
        //
        // Filter out deps whose canonical key isn't in the map.
        // These are typically platform-filtered optional deps or
        // ignoredOptionalDependencies — the resolver has already
        // dropped them from `canonical`, so emitting them here
        // would produce a `dependencies` entry referencing a
        // package with no matching `packages` record. `npm ci`
        // treats that as a corrupt lockfile, and `npm install`
        // would refetch the dropped package. Matches the bun and
        // yarn writers, which filter the same way.
        let mut optional_deps: BTreeMap<&str, &str> = pkg
            .optional_dependencies
            .iter()
            .filter(|(n, value)| {
                is_declared_dependency(pkg, n)
                    && canonical.contains_key(&super::child_canonical_key(n, value))
            })
            .map(|(n, value)| {
                // Prefer the declared range from the package's own
                // manifest (what npm itself writes) over the resolved
                // pin. Falls back to the pin for entries where the
                // source lockfile didn't carry declared ranges (e.g.
                // pnpm → npm conversion).
                let rendered = pkg
                    .declared_dependencies
                    .get(n)
                    .map(String::as_str)
                    .unwrap_or_else(|| super::dep_value_as_version(n, value));
                (n.as_str(), rendered)
            })
            .collect();
        let mut deps: BTreeMap<&str, &str> = pkg
            .dependencies
            .iter()
            .filter(|(n, value)| {
                is_declared_dependency(pkg, n)
                    && !pkg.optional_dependencies.contains_key(*n)
                    && canonical.contains_key(&super::child_canonical_key(n, value))
            })
            .map(|(n, value)| {
                let rendered = pkg
                    .declared_dependencies
                    .get(n)
                    .map(String::as_str)
                    .unwrap_or_else(|| super::dep_value_as_version(n, value));
                (n.as_str(), rendered)
            })
            .collect();

        // Bundled dependencies have declarations but no separately resolved edges.
        for name in &pkg.bundled_dependencies {
            if let Some(spec) = pkg.declared_dependencies.get(name) {
                if pkg
                    .extra_meta
                    .get(super::raw::BUNDLED_OPTIONAL_KEY)
                    .and_then(|optional| optional.get(name))
                    .is_some()
                {
                    optional_deps.insert(name, spec);
                } else {
                    deps.insert(name, spec);
                }
            }
        }

        // npm v3 flag semantics:
        //   prod-reachable     → neither flag
        //   dev only           → `dev: true`
        //   optional only      → `optional: true`
        //   dev + optional     → `devOptional: true` (single flag)
        // Emitting both `dev` and `optional` for the both-reachable
        // case is *wrong*: `npm install --omit=dev` drops anything
        // with `dev: true` and `--omit=optional` drops anything with
        // `optional: true`, so a package reachable through both
        // chains would get removed under either omit even though the
        // other chain still needs it.
        let is_prod = prod_reach.contains(canonical_key);
        let dev_required = dev_required_reach.contains(canonical_key);
        let optional_from_non_dev = opt_reach.contains(canonical_key);
        let dev_any = dev_reach.contains(canonical_key);
        let (dev, optional, dev_optional) = if is_prod {
            (false, false, false)
        } else if optional_from_non_dev {
            // Kept by a non-dev optional chain: never `dev`. A required
            // dev path on top makes it `devOptional`.
            (false, !dev_required, dev_required)
        } else if dev_any {
            // Reached only through dev roots; an optional edge on
            // every path (esbuild's `@esbuild/*`) also makes it optional.
            (true, !dev_required, false)
        } else {
            (false, false, false)
        };

        let ordinary = non_peer_reach.contains(canonical_key);
        let peer = !ordinary;

        // Aliased deps (`"h3-v2": "npm:h3@..."` in package.json)
        // round-trip as `node_modules/h3-v2` with an explicit
        // `name: "h3"`, and every registry package gets a
        // `resolved:` line — what npm itself writes. JSR packages
        // are just the degenerate case where the URL can't be
        // reconstructed from name+version alone. The URL is
        // populated on the LockedPackage by the resolver (from the
        // packument's `dist.tarball`) or carried through from a
        // prior parse of the same npm lockfile.
        let alias_name = pkg.alias_of.as_deref();
        let resolved = super::source::npm_resolved_field(pkg);

        // Round-trip `peerDependencies` so a subsequent read of the
        // rewritten lockfile still feeds the peer-context pass. Values
        // are the declared peer ranges; they never carry the peer
        // suffix the snapshot side uses, so no re-encoding is needed.
        let peer_deps: BTreeMap<&str, &str> = pkg
            .peer_dependencies
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        // Paired `peerDependenciesMeta` round-trip. The `optional: true`
        // bit is what `hoist_auto_installed_peers` and
        // `detect_unmet_peers` key off to distinguish "user opted
        // out" from "peer missing and required" — dropping this
        // on write-back silently re-flags every optional peer as
        // required on the next install.
        let peer_deps_meta: BTreeMap<&str, WriteNpmPeerDepMeta> = pkg
            .peer_dependencies_meta
            .iter()
            .map(|(n, m)| {
                (
                    n.as_str(),
                    WriteNpmPeerDepMeta {
                        optional: m.optional,
                    },
                )
            })
            .collect();

        if let Some(LocalSource::Directory(dir)) = &pkg.local_source {
            let target = directory_target(project_dir, dir);
            packages.insert(
                install_path.clone(),
                WriteNpmPackage {
                    resolved: Some(target.clone()),
                    link: true,
                    dev,
                    optional,
                    dev_optional,
                    ..Default::default()
                },
            );
            // A `link:` dependency records none of the target's own, so
            // it must not replace an entry that does: a workspace member's,
            // or a `file:` caller's.
            if plain_links.contains(&pkg.dep_path) && packages.contains_key(&target) {
                continue;
            }
            packages.insert(
                target,
                WriteNpmPackage {
                    name: Some(pkg.name.as_str()),
                    version: Some(pkg.version.as_str()),
                    dependencies: deps,
                    bundle_dependencies: pkg.bundled_dependencies.clone(),
                    optional_dependencies: optional_deps,
                    peer_dependencies: peer_deps,
                    peer_dependencies_meta: peer_deps_meta,
                    bin: pkg
                        .bin
                        .iter()
                        .filter(|(k, _)| !k.is_empty())
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect(),
                    engines: pkg
                        .engines
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect(),
                    has_install_script: has_install_script(pkg),
                    license: pkg.license.as_deref(),
                    os: pkg.os.to_vec(),
                    cpu: pkg.cpu.to_vec(),
                    libc: libc_for(pkg),
                    deprecated: deprecated(pkg),
                    funding: npm_funding(pkg),
                    dev,
                    optional,
                    dev_optional,
                    ..Default::default()
                },
            );
            continue;
        }

        packages.insert(
            install_path.clone(),
            WriteNpmPackage {
                name: alias_name,
                peer,
                version: Some(pkg.version.as_str()),
                resolved,
                integrity: pkg.integrity.as_deref(),
                has_install_script: has_install_script(pkg),
                license: pkg.license.as_deref(),
                dependencies: deps,
                bundle_dependencies: pkg.bundled_dependencies.clone(),
                optional_dependencies: optional_deps,
                peer_dependencies: peer_deps,
                peer_dependencies_meta: peer_deps_meta,
                bin: pkg
                    .bin
                    .iter()
                    .filter(|(k, _)| !k.is_empty())
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect(),
                engines: pkg
                    .engines
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect(),
                os: pkg.os.to_vec(),
                cpu: pkg.cpu.to_vec(),
                libc: libc_for(pkg),
                deprecated: deprecated(pkg),
                funding: npm_funding(pkg),
                dev,
                optional,
                dev_optional,
                ..Default::default()
            },
        );
    }

    let doc = WriteNpmLockfile {
        name: manifest.name.as_deref(),
        version: manifest.version.as_deref(),
        lockfile_version: 3,
        requires: true,
        packages,
    };

    let mut value = serde_json::to_value(&doc).map_err(|e| Error::parse(path, e.to_string()))?;
    for (importer, manifest) in std::iter::once(("", manifest)).chain(
        member_manifests
            .iter()
            .map(|(path, manifest)| (*path, manifest)),
    ) {
        if let Some(engines) = manifest.extra.get("engines")
            && value["packages"].get(importer).is_some()
        {
            value["packages"][importer]["engines"] = engines.clone();
        }
    }
    for (install_path, canonical_key) in &placed {
        if let Some(entries) = canonical
            .get(canonical_key)
            .and_then(|pkg| pkg.extra_meta.get(super::raw::BUNDLED_ENTRIES_KEY))
            .and_then(serde_json::Value::as_object)
        {
            let owner = &value["packages"][install_path];
            for (suffix, entry) in bundled_entries(owner, entries) {
                value["packages"][format!("{install_path}{suffix}")] = entry;
            }
        }
    }
    // Preserve only imported orphans whose owner and dependency identities
    // survive unchanged. Newly resolved placements remain authoritative.
    let mut retained_paths = BTreeSet::new();
    for pkg in canonical.values() {
        let Some(entries) = pkg
            .extra_meta
            .get(super::raw::RETAINED_ENTRIES_KEY)
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        for (install_path, retained) in entries {
            let Some(owner) = retained["owner"].as_str() else {
                continue;
            };
            if placed.get(owner) != Some(&super::canonical_key_from_dep_path(&pkg.dep_path)) {
                continue;
            }
            let Some(guards) = retained["guards"].as_object() else {
                continue;
            };
            if !guards.iter().all(|(key, signature)| {
                canonical
                    .get(key)
                    .is_some_and(|pkg| super::layout::dependency_signature(pkg) == *signature)
            }) {
                continue;
            }
            let Some(key) = retained["key"].as_str() else {
                continue;
            };
            if canonical.get(key).is_some_and(|pkg| {
                super::layout::dependency_signature(pkg) != retained["signature"]
            }) {
                continue;
            }
            if let serde_json::map::Entry::Vacant(entry) = value["packages"]
                .as_object_mut()
                .expect("serialized packages is an object")
                .entry(install_path.clone())
            {
                entry.insert(retained["entry"].clone());
                retained_paths.insert(install_path.clone());
            }
        }
    }
    while !retained_paths.is_empty() {
        // Placement changes can make an imported orphan capture a live edge.
        let reached = super::layout::reachable_placements(&value["packages"], true);
        let shadowing: Vec<_> = retained_paths.intersection(&reached).cloned().collect();
        if shadowing.is_empty() {
            break;
        }
        for path in shadowing {
            value["packages"]
                .as_object_mut()
                .expect("serialized packages is an object")
                .remove(&path);
            retained_paths.remove(&path);
        }
    }
    let ordinary = super::layout::non_peer_placements(&value["packages"]);
    for (install_path, canonical_key) in &placed {
        let Some(pkg) = canonical.get(canonical_key) else {
            continue;
        };
        if let Some(workspaces) = pkg.extra_meta.get(super::raw::WORKSPACES_KEY) {
            value["packages"][install_path]["workspaces"] = workspaces.clone();
        }
        let is_ordinary = ordinary.contains(install_path);
        // A placement with no imported metadata (new or moved) takes the
        // per-path result rather than the name-and-version-wide flag.
        let peer = match pkg
            .extra_meta
            .get(super::raw::ENTRY_METADATA_KEY)
            .and_then(|entries| entries.get(install_path))
        {
            Some(metadata) if metadata["nonPeer"].as_bool() == Some(is_ordinary) => {
                metadata["peer"] == true
            }
            _ => !is_ordinary,
        };
        let entry = value["packages"][install_path]
            .as_object_mut()
            .expect("placed package was serialized as an object");
        if peer {
            entry.insert("peer".into(), true.into());
        } else {
            entry.remove("peer");
        }
    }
    sort_keys_like_npm(&mut value);
    let mut body =
        serde_json::to_string_pretty(&value).map_err(|e| Error::parse(path, e.to_string()))?;
    // npm writes a trailing newline; match it so diffs stay clean.
    body.push('\n');
    crate::atomic_write_lockfile(path, body.as_bytes())?;
    Ok(())
}

/// Keys npm's `json-stringify-nice` call places first, in this order.
const NPM_PREFERRED_KEYS: [&str; 8] = [
    "name",
    "version",
    "lockfileVersion",
    "resolved",
    "integrity",
    "requires",
    "packages",
    "dependencies",
];

/// Reorder every object the way npm serializes package-lock.json: in each
/// object, scalar and array values come before object values; within each
/// group the [`NPM_PREFERRED_KEYS`] lead in their listed order and the
/// rest follow in `localeCompare(_, 'en')` order. npm re-sorts on every
/// write, so this reproduces npm's bytes for an entry it wrote, and puts
/// a new entry where npm would.
pub(super) fn sort_keys_like_npm(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, serde_json::Value)> = std::mem::take(map)
                .into_iter()
                .map(|(key, mut child)| {
                    sort_keys_like_npm(&mut child);
                    (key, child)
                })
                .collect();
            // npm builds the sorted object in JavaScript, which always
            // lists array-index keys (`"2"`, `"10"`) first in numeric
            // order, whatever order they were inserted in.
            entries.sort_by(
                |(ak, av), (bk, bv)| match (array_index(ak), array_index(bk)) {
                    (Some(a), Some(b)) => a.cmp(&b),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => av
                        .is_object()
                        .cmp(&bv.is_object())
                        .then_with(|| compare_npm_keys(ak, bk)),
                },
            );
            map.extend(entries);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(sort_keys_like_npm),
        _ => {}
    }
}

/// The value of a JavaScript array-index key: the canonical decimal form
/// (no sign, no leading zero) of an integer below 2^32 - 1.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

fn compare_npm_keys(a: &str, b: &str) -> std::cmp::Ordering {
    let rank = |key: &str| NPM_PREFERRED_KEYS.iter().position(|k| *k == key);
    match (rank(a), rank(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => locale_compare_en(a, b),
    }
}

/// ASCII punctuation, symbols and digits in ICU's root collation order,
/// which `String.prototype.localeCompare(_, 'en')` uses. Letters follow,
/// compared case-insensitively.
const ICU_ASCII_ORDER: &[u8] = b"_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789";

/// Approximates `a.localeCompare(b, 'en')` for the ASCII keys lockfiles
/// carry: compare primary weights (ICU punctuation order, digits, then
/// letters ignoring case), then prefer lowercase at the first case
/// difference. Anything outside ASCII sorts after it by code point.
fn locale_compare_en(a: &str, b: &str) -> std::cmp::Ordering {
    fn primary(c: char) -> u32 {
        if c.is_ascii_alphabetic() {
            return 100 + u32::from(c.to_ascii_lowercase());
        }
        let byte = u8::try_from(c).ok();
        match byte.and_then(|b| ICU_ASCII_ORDER.iter().position(|o| *o == b)) {
            // At most ICU_ASCII_ORDER.len() (43), so the cast can't truncate.
            Some(idx) => idx as u32,
            None => 1000 + u32::from(c),
        }
    }
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| {
            a.chars()
                .map(|c| c.is_ascii_uppercase())
                .cmp(b.chars().map(|c| c.is_ascii_uppercase()))
        })
        .then_with(|| a.cmp(b))
}

/// Keep npm's existing placements when their resolved identities still exist.
fn preferred_placements(
    path: &Path,
    canonical: &BTreeMap<String, &LockedPackage>,
) -> BTreeMap<Vec<String>, String> {
    let Ok(content) = crate::read_lockfile(path) else {
        return BTreeMap::new();
    };
    let Ok(raw) = crate::parse_json::<RawNpmLockfile>(path, content) else {
        return BTreeMap::new();
    };
    let mut preferred = BTreeMap::new();
    for (install_path, entry) in raw.packages {
        if entry.link {
            continue;
        }
        let Some(rest) = install_path.strip_prefix("node_modules/") else {
            continue;
        };
        let Some(name) = super::layout::package_name_from_install_path(&install_path) else {
            continue;
        };
        let Some(version) = entry.version else {
            continue;
        };
        let key = format!("{name}@{version}");
        if canonical.contains_key(&key) {
            preferred.insert(
                rest.split("/node_modules/").map(str::to_owned).collect(),
                key,
            );
        }
    }
    preferred
}

/// What the lockfile being replaced says about `libc`. npm only started
/// writing it in 11.11.0 and older npm strips it on the next write, so a
/// newly added entry gets it only when the project's npm would too.
struct PriorLibc {
    known: BTreeSet<String>,
    with_libc: BTreeSet<String>,
    write_new: bool,
}

impl PriorLibc {
    fn read(path: &Path, manifest: &aube_manifest::PackageJson) -> Self {
        let mut prior = Self {
            known: BTreeSet::new(),
            with_libc: BTreeSet::new(),
            write_new: false,
        };
        if let Ok(content) = crate::read_lockfile(path)
            && let Ok(raw) = crate::parse_json::<RawNpmLockfile>(path, content)
        {
            for (install_path, entry) in raw.packages {
                let Some(version) = entry.version else {
                    continue;
                };
                // The reader names a package by its install path, so an alias
                // matches `LockedPackage::name` only through that name.
                let Some(name) =
                    super::layout::package_name_from_install_path(&install_path).or(entry.name)
                else {
                    continue;
                };
                let key = format!("{name}@{version}");
                if !entry.libc.is_empty() {
                    prior.with_libc.insert(key.clone());
                }
                prior.known.insert(key);
            }
        }
        prior.write_new = !prior.with_libc.is_empty() || npm_writes_libc(manifest);
        prior
    }

    fn decider(self) -> impl Fn(&LockedPackage) -> Vec<String> {
        move |pkg| {
            let key = format!("{}@{}", pkg.name, pkg.version);
            let keep = if self.known.contains(&key) {
                self.with_libc.contains(&key)
            } else {
                self.write_new
            };
            if keep { pkg.libc.to_vec() } else { Vec::new() }
        }
    }
}

/// Whether the root `packageManager` pins npm 11.11.0 or later.
fn npm_writes_libc(manifest: &aube_manifest::PackageJson) -> bool {
    let Some(pin) = manifest
        .extra
        .get("packageManager")
        .and_then(|v| v.as_str())
    else {
        return false;
    };
    let Some(version) = pin.strip_prefix("npm@") else {
        return false;
    };
    let version = version.split('+').next().unwrap_or(version);
    let (Ok(version), Ok(floor)) = (
        aube_util::semver::Version::parse(version),
        aube_util::semver::Version::parse("11.11.0"),
    ) else {
        return false;
    };
    version >= floor
}

fn directory_target(project_dir: &Path, dir: &Path) -> String {
    // npm keys linked targets relative to the lockfile, even for absolute specs.
    let relative = dir
        .is_absolute()
        .then(|| {
            let project_dir =
                std::path::absolute(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
            pathdiff::diff_paths(dir, aube_util::path::normalize_lexical(&project_dir))
        })
        .flatten();
    aube_util::path::normalize_lexical(relative.as_deref().unwrap_or(dir))
        .to_string_lossy()
        .replace('\\', "/")
}

/// The `funding` value to write: the verbatim value read from an existing
/// package-lock.json wins, since a freshly resolved entry only knows the URL.
fn npm_funding(pkg: &LockedPackage) -> Option<serde_json::Value> {
    pkg.extra_meta
        .get(crate::EXTRA_NPM_FUNDING)
        .cloned()
        .or_else(|| {
            pkg.funding_url
                .as_deref()
                .map(|url| serde_json::json!({ "url": url }))
        })
}

/// A project manifest's `funding`, verbatim, skipped the way npm's
/// `metaFieldFromPkg` skips it: falsy values and empty objects or arrays.
/// A manifest's `os` or `cpu`, which may be a string or an array.
fn manifest_platform(manifest: &aube_manifest::PackageJson, key: &str) -> Vec<String> {
    match manifest.extra.get(key) {
        Some(serde_json::Value::String(value)) => vec![value.clone()],
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn manifest_funding(manifest: &aube_manifest::PackageJson) -> Option<serde_json::Value> {
    use serde_json::Value;
    manifest
        .extra
        .get("funding")
        .filter(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::Bool(true) => true,
        })
        .cloned()
}

fn deprecated(pkg: &LockedPackage) -> Option<&str> {
    pkg.extra_meta
        .get("deprecated")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.is_empty())
}

fn has_install_script(pkg: &LockedPackage) -> bool {
    pkg.extra_meta
        .get(HAS_INSTALL_SCRIPT_KEY)
        .is_some_and(|v| v.as_bool() == Some(true))
}

fn workspace_package_for_importer<'a>(
    graph: &'a LockfileGraph,
    importer_path: &str,
) -> Option<&'a LockedPackage> {
    graph.packages.values().find(|pkg| {
        matches!(
            &pkg.local_source,
            Some(LocalSource::Link(path)) if path == Path::new(importer_path)
        )
    })
}

/// Treat each `link:` package as a `file:` directory without dependencies,
/// so it gets a `link: true` entry. Without one the lockfile drops the
/// dependency. A workspace member linked under its own name is left alone,
/// as it's written with its own entries. Also returns the dep_paths of the
/// converted packages.
fn links_as_directories<'a>(
    project_dir: &Path,
    graph: &'a LockfileGraph,
) -> (Cow<'a, LockfileGraph>, BTreeSet<String>) {
    let is_plain_link = |pkg: &LockedPackage| {
        let Some(LocalSource::Link(path)) = &pkg.local_source else {
            return false;
        };
        // `link:./app` and the importer `app` are the same directory.
        let target = directory_target(project_dir, path);
        !graph.importers.contains_key(&target)
            || aube_manifest::PackageJson::from_path(
                &project_dir.join(&target).join("package.json"),
            )
            .is_ok_and(|manifest| {
                member_link_name(&manifest, &target).is_some_and(|name| name != pkg.name)
            })
    };
    let plain_links: BTreeSet<String> = graph
        .packages
        .iter()
        .filter(|(_, pkg)| is_plain_link(pkg))
        .map(|(dep_path, _)| dep_path.clone())
        .collect();
    if plain_links.is_empty() {
        return (Cow::Borrowed(graph), plain_links);
    }
    let mut graph_with_directories = graph.clone();
    for dep_path in &plain_links {
        if let Some(pkg) = graph_with_directories.packages.get_mut(dep_path)
            && let Some(LocalSource::Link(path)) = pkg.local_source.take()
        {
            pkg.local_source = Some(LocalSource::Directory(path));
            pkg.dependencies.clear();
            pkg.optional_dependencies.clear();
            pkg.peer_dependencies.clear();
            pkg.peer_dependencies_meta.clear();
        }
    }
    (Cow::Owned(graph_with_directories), plain_links)
}

/// The name npm links a workspace member under: its own, or its folder's
/// when it has none.
fn member_link_name<'a>(
    manifest: &'a aube_manifest::PackageJson,
    importer_path: &'a str,
) -> Option<&'a str> {
    manifest.name.as_deref().or_else(|| {
        importer_path
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty() && *segment != "..")
    })
}

fn non_link_roots(graph: &LockfileGraph, roots: &[DirectDep]) -> Vec<DirectDep> {
    roots
        .iter()
        .filter(|dep| {
            !graph
                .packages
                .get(&dep.dep_path)
                .is_some_and(|pkg| matches!(pkg.local_source, Some(LocalSource::Link(_))))
        })
        .cloned()
        .collect()
}

type DepSections<'a> = (
    BTreeMap<&'a str, &'a str>,
    BTreeMap<&'a str, &'a str>,
    BTreeMap<&'a str, &'a str>,
);

fn dep_sections_from_direct_deps(deps: &[DirectDep]) -> DepSections<'_> {
    let mut dependencies = BTreeMap::new();
    let mut dev_dependencies = BTreeMap::new();
    let mut optional_dependencies = BTreeMap::new();

    for dep in deps {
        let rendered = dep.specifier.as_deref().unwrap_or_else(|| {
            super::dep_value_as_version(&dep.name, super::dep_path_tail(&dep.name, &dep.dep_path))
        });
        match dep.dep_type {
            DepType::Production => {
                dependencies.insert(dep.name.as_str(), rendered);
            }
            DepType::Dev => {
                dev_dependencies.insert(dep.name.as_str(), rendered);
            }
            DepType::Optional => {
                optional_dependencies.insert(dep.name.as_str(), rendered);
            }
        }
    }

    (dependencies, dev_dependencies, optional_dependencies)
}
/// Compute the set of canonical keys (`name@version`) reachable from
/// the root importer's direct deps of a given type. Traversal follows
/// `LockedPackage.dependencies`, dropping peer suffixes so the visited
/// keys match the canonical map built at the top of [`write`].
fn reachable_from(
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
    dep_type: DepType,
    required_edges_only: bool,
) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for dep in roots {
        if dep.dep_type != dep_type {
            continue;
        }
        let key = super::canonical_key_from_dep_path(&dep.dep_path);
        if canonical.contains_key(&key) && out.insert(key.clone()) {
            queue.push_back(key);
        }
    }
    while let Some(key) = queue.pop_front() {
        let Some(pkg) = canonical.get(&key).copied() else {
            continue;
        };
        for (child_name, child_value) in &pkg.dependencies {
            if required_edges_only && is_optional_edge(pkg, child_name) {
                continue;
            }
            let child_key = super::child_canonical_key(child_name, child_value);
            if canonical.contains_key(&child_key) && out.insert(child_key.clone()) {
                queue.push_back(child_key);
            }
        }
    }
    out
}

/// Packages reached through an optional edge from the non-dev side: an
/// `optionalDependencies` root, or an optional edge out of a package in
/// `prod_reach`. This is what puts `optional: true` on `esbuild`'s
/// `@esbuild/*` platform packages.
fn optional_reach(
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
    prod_reach: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut enqueue = |key: String, queue: &mut VecDeque<String>| {
        if canonical.contains_key(&key) && seen.insert(key.clone()) {
            queue.push_back(key);
        }
    };
    for dep in roots {
        if dep.dep_type == DepType::Optional {
            enqueue(
                super::canonical_key_from_dep_path(&dep.dep_path),
                &mut queue,
            );
        }
    }
    let mut required_seen: BTreeSet<String> = BTreeSet::new();
    let mut required_queue: VecDeque<String> = VecDeque::new();
    for key in prod_reach.iter().cloned() {
        if canonical.contains_key(&key) && required_seen.insert(key.clone()) {
            required_queue.push_back(key);
        }
    }
    while let Some(key) = required_queue.pop_front() {
        let Some(pkg) = canonical.get(&key).copied() else {
            continue;
        };
        for (child_name, child_value) in &pkg.dependencies {
            let child_key = super::child_canonical_key(child_name, child_value);
            if is_optional_edge(pkg, child_name) {
                enqueue(child_key, &mut queue);
            } else if canonical.contains_key(&child_key) && required_seen.insert(child_key.clone())
            {
                required_queue.push_back(child_key);
            }
        }
    }
    while let Some(key) = queue.pop_front() {
        let Some(pkg) = canonical.get(&key).copied() else {
            continue;
        };
        for (child_name, child_value) in &pkg.dependencies {
            enqueue(
                super::child_canonical_key(child_name, child_value),
                &mut queue,
            );
        }
    }
    seen
}
/// `peerDependenciesMeta` for a workspace member's optional peers. Without
/// it, rereading the lockfile turns those peers into required ones.
fn optional_peers_meta<'a>(
    optional_peers: impl Iterator<Item = &'a str>,
) -> BTreeMap<&'a str, WriteNpmPeerDepMeta> {
    optional_peers
        .map(|peer| (peer, WriteNpmPeerDepMeta { optional: true }))
        .collect()
}

fn borrow_map(m: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

fn non_peer_reachable(
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    let mut queue: VecDeque<String> = roots
        .iter()
        .map(|dep| super::canonical_key_from_dep_path(&dep.dep_path))
        .collect();
    while let Some(key) = queue.pop_front() {
        if !reached.insert(key.clone()) {
            continue;
        }
        if let Some(pkg) = canonical.get(&key) {
            for (name, value) in &pkg.dependencies {
                if is_declared_dependency(pkg, name) {
                    queue.push_back(super::child_canonical_key(name, value));
                }
            }
        }
    }
    reached
}

// Resolved peers are runtime edges, but npm serializes only declared deps.
fn is_declared_dependency(pkg: &LockedPackage, name: &str) -> bool {
    if pkg.declared_dependencies_known() {
        pkg.declared_dependencies.contains_key(name)
    } else {
        !pkg.peer_dependencies.contains_key(name) || pkg.declared_dependencies.contains_key(name)
    }
}

fn is_optional_edge(pkg: &LockedPackage, name: &str) -> bool {
    pkg.optional_dependencies.contains_key(name)
        || !is_declared_dependency(pkg, name)
            && pkg
                .peer_dependencies_meta
                .get(name)
                .is_some_and(|meta| meta.optional)
}

// Bundled children share their owner's incoming paths, but their own optional
// edges still matter when an owner moves between dependency sections.
fn bundled_entries(
    owner: &serde_json::Value,
    entries: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let flag = |entry: &serde_json::Value, key: &str| entry[key].as_bool() == Some(true);
    let mut queue = VecDeque::new();
    if flag(owner, "devOptional") {
        queue.push_back((String::new(), 1u8));
        queue.push_back((String::new(), 2u8));
    } else {
        queue.push_back((
            String::new(),
            u8::from(flag(owner, "dev")) | (u8::from(flag(owner, "optional")) << 1),
        ));
    }
    let mut reached: BTreeMap<String, BTreeSet<u8>> = BTreeMap::new();
    while let Some((path, state)) = queue.pop_front() {
        if !reached.entry(path.clone()).or_default().insert(state) {
            continue;
        }
        let entry = if path.is_empty() {
            owner
        } else {
            &entries[&path]
        };
        for section in ["dependencies", "optionalDependencies", "peerDependencies"] {
            let Some(deps) = entry[section].as_object() else {
                continue;
            };
            for name in deps.keys() {
                let optional = section == "optionalDependencies"
                    || entry["optionalDependencies"].get(name).is_some()
                    || section == "peerDependencies"
                        && entry["dependencies"].get(name).is_none()
                        && entry["peerDependenciesMeta"][name]["optional"].as_bool() == Some(true);
                let child_state = state | if optional { 2 } else { 0 };
                let mut base = path.as_str();
                loop {
                    let candidate = format!("{base}/node_modules/{name}");
                    if entries.contains_key(&candidate) {
                        queue.push_back((candidate, child_state));
                        break;
                    }
                    let Some((parent, _)) = base.rsplit_once("/node_modules/") else {
                        break;
                    };
                    base = parent;
                }
            }
        }
    }
    entries
        .iter()
        .map(|(path, entry)| {
            let mut entry = entry.clone();
            if let Some(states) = reached.get(path) {
                let dev = states.iter().all(|state| state & 1 != 0);
                let optional = states.iter().all(|state| state & 2 != 0);
                let dev_optional = !dev && !optional && !states.contains(&0);
                if let Some(object) = entry.as_object_mut() {
                    for (name, enabled) in [
                        ("dev", dev),
                        ("optional", optional),
                        ("devOptional", dev_optional),
                    ] {
                        object.remove(name);
                        if enabled {
                            object.insert(name.into(), true.into());
                        }
                    }
                }
            }
            (path.clone(), entry)
        })
        .collect()
}
