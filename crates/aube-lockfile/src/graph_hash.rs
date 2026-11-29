//! Content-addressed virtual store path computation.
//!
//! Ports pnpm's `calcGraphNodeHash` from `/tmp/pnpm/deps/graph-hasher/` —
//! the mechanism that lets pnpm's global virtual store safely share
//! built packages across projects. The core idea:
//!
//! 1. Each lockfile node gets a **dep-graph hash** derived from its own
//!    identity (the integrity hash / fullPkgId) plus the recursively
//!    hashed dep-graph subtree. Two projects whose resolution produces
//!    the same `(foo, [same children, same versions, same identities])`
//!    end up with the same hash, so they share a virtual-store entry.
//! 2. For packages that **transitively depend on anything allowed to
//!    run build scripts**, the hash also folds in an engine string
//!    (os/arch/node-version). Building a native module against node 20
//!    produces a different hash than building it against node 22, so
//!    the two artifacts live at different paths and never collide.
//! 3. Everything else (pure-JS packages whose subtree contains nothing
//!    that builds) has a hash of `engine=null` — stable across
//!    architectures, so pure-JS trees are still shared globally.
//!
//! Unlike pnpm, we use BLAKE3 over a canonical JSON serialization —
//! aube's virtual store is internal to aube (the CAS under
//! `$XDG_DATA_HOME/aube/store/v1/files` is ours alone), so we don't
//! need bit-for-bit compatibility with pnpm's `object-hash`.
//! Determinism is all that matters, and `serde_json` plus `BTreeMap`
//! gives us alphabetized keys for free. BLAKE3 is the project default
//! for non-crypto-verifying hashes (3-5x faster than SHA-256).

use crate::{LockedPackage, LockfileGraph};
use serde::Serialize;
use std::collections::BTreeMap;

/// Resolve a child dependency's recorded `(alias, tail)` to the graph
/// key the target package is stored under.
///
/// Registry deps record their version verbatim, so `alias@tail` is the
/// key. Git / remote-tarball deps record their *resolved URL* as the
/// tail while the package is keyed under the hashed
/// `alias@git+<hash>` / `alias@url+<hash>` form; [`shared_local_dep_path`]
/// performs that translation. Falling back to the raw `alias@tail`
/// keeps the common case allocation-light and behaves identically to
/// the pre-canonicalization lookup for everything that isn't a
/// content-pinned source.
///
/// Keeping this in lockstep with the linker's sibling-symlink keying
/// (which calls the same helper) is load-bearing: if the hasher skipped
/// a URL-shaped git child, the parent's GVS hash would omit that child's
/// content fingerprint and build/engine taint, and two materially
/// different trees would collide on one virtual-store path.
fn child_dep_path(graph: &LockfileGraph, alias: &str, tail: &str) -> String {
    crate::resolve_dep_edge(alias, tail, |key| graph.packages.contains_key(key))
        .unwrap_or_else(|| crate::dep_edge_key(alias, tail))
}

use aube_util::collections::FxMap as FxHashMap;
use aube_util::collections::FxSet as FxHashSet;

/// A callback the caller provides to tell the hasher which
/// `(name, version)` combinations are allowed to run lifecycle
/// scripts. Implemented by `aube-scripts::BuildPolicy` in practice,
/// but the hasher stays oblivious to the policy crate so the lockfile
/// crate doesn't depend on it.
pub type AllowBuildFn<'a> = &'a dyn Fn(&LockedPackage) -> bool;

/// Engine fingerprint folded into a node's hash when any of its
/// transitive deps are allowed to build. Callers compute this once
/// per install; see [`engine_name_default`] for the standard format.
#[derive(Debug, Clone)]
pub struct EngineName(pub String);

/// `<os>-<arch>-node<major>` — e.g. `linux-x64-node20`. Enough to
/// distinguish builds across the axes that actually break native
/// modules. The arch string is translated from Rust's naming
/// (`x86_64`, `aarch64`) to Node's (`x64`, `arm64`) so the virtual
/// store directories look familiar next to `process.arch` output.
/// Libc detection is a known gap (TODO: musl vs glibc).
pub fn engine_name_default(node_version: &str) -> EngineName {
    let os = std::env::consts::OS;
    let arch = node_arch(std::env::consts::ARCH);
    let major = node_version
        .trim_start_matches('v')
        .split('.')
        .next()
        .unwrap_or("");
    EngineName(format!("{os}-{arch}-node{major}"))
}

/// Map Rust `std::env::consts::ARCH` values to Node's `process.arch`
/// convention. Unknown inputs pass through unchanged — better to leak
/// a Rust-flavored name into a debug path than to silently collapse
/// two distinct architectures onto the same bucket.
fn node_arch(rust_arch: &str) -> &str {
    match rust_arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "powerpc64" => "ppc64",
        "powerpc" => "ppc",
        other => other,
    }
}

/// Result of a full hashing pass over a `LockfileGraph`.
#[derive(Debug, Default, Clone)]
pub struct GraphHashes {
    /// Per-dep_path final hash used as the virtual-store subdir suffix.
    pub node_hash: BTreeMap<String, String>,
}

impl GraphHashes {
    /// Look up a hashed subdir name for `dep_path`, falling back to the
    /// raw dep_path when the hash is unknown. Callers threading this
    /// through the linker can use it as a drop-in for the bare
    /// dep_path when constructing virtual-store paths.
    pub fn hashed_dep_path(&self, dep_path: &str) -> String {
        match self.node_hash.get(dep_path) {
            Some(hex) => append_hex_to_leaf(dep_path, hex),
            None => dep_path.to_string(),
        }
    }
}

/// Append `-<hex>` to the final slash-separated component of `dep_path`.
/// For scoped packages like `@scope/name@ver` this preserves the scope
/// prefix and only decorates the leaf, so the existing 2-component
/// directory layout carries through unchanged except for a longer leaf
/// name.
fn append_hex_to_leaf(dep_path: &str, hex: &str) -> String {
    // 16 chars of sha256 hex = 64 bits, more than enough to avoid
    // collisions inside one project's lockfile (which typically has a
    // few thousand nodes at most). Using the full 64 would just make
    // paths awkward to stare at in `ls`.
    let short = &hex[..hex.len().min(16)];
    match dep_path.rfind('/') {
        Some(i) => format!("{}/{}-{}", &dep_path[..i], &dep_path[i + 1..], short),
        None => format!("{dep_path}-{short}"),
    }
}

/// Per-`(name, version)` patch fingerprint. Folded into `full_pkg_id`
/// so a patched node hashes differently from the unpatched one — and
/// because the recursive `calc_deps_hash` mixes child hashes into
/// every ancestor, every dep that transitively pulls in the patched
/// package also lands at a fresh virtual-store path.
pub type PatchHashFn<'a> = &'a dyn Fn(&str, &str) -> Option<String>;

/// Per-`dep_path` materialized-content fingerprint. Folded into
/// `full_pkg_id` so a source-backed dependency (git / remote tarball)
/// whose lockfile coordinate is identical to another's but whose
/// on-disk bytes differ hashes to a distinct value.
///
/// The motivating case is a git dep installed once normally (its
/// `prepare` built `dist/`) and once under `--ignore-scripts` (raw
/// checkout): same `<url>#<commit>` coordinate, no integrity in the
/// lockfile, but different trees. Keying the global virtual store by
/// coordinate alone would let the first project's built tree leak into
/// the second's scripts-free install; folding the content fingerprint
/// in keeps them at separate paths. Returns `None` for packages whose
/// content the caller doesn't fingerprint (registry packages already
/// carry an integrity, so they need no extra disambiguation).
pub type ContentHashFn<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Compute final hashes for every package in `graph`. When
/// `engine` is `Some`, packages whose transitive subtree contains a
/// build-allowed package fold the engine name into their hash; when
/// `None` or when no package in the subtree is allowed to build, the
/// hash is engine-agnostic.
pub fn compute_graph_hashes(
    graph: &LockfileGraph,
    allow_build: AllowBuildFn<'_>,
    engine: Option<&EngineName>,
) -> GraphHashes {
    compute_graph_hashes_with_patches(graph, allow_build, engine, &|_, _| None)
}

/// Variant of [`compute_graph_hashes`] that also folds per-package
/// patch fingerprints into the hash, so patched packages live at
/// distinct virtual-store paths.
pub fn compute_graph_hashes_with_patches(
    graph: &LockfileGraph,
    allow_build: AllowBuildFn<'_>,
    engine: Option<&EngineName>,
    patch_hash: PatchHashFn<'_>,
) -> GraphHashes {
    compute_graph_hashes_full(graph, allow_build, engine, patch_hash, &|_| None)
}

/// Variant of [`compute_graph_hashes_with_patches`] that additionally
/// folds a per-`dep_path` materialized-content fingerprint into each
/// node's identity. See [`ContentHashFn`] for why this is needed for
/// source-backed (git / remote-tarball) dependencies under the global
/// virtual store.
pub fn compute_graph_hashes_full(
    graph: &LockfileGraph,
    allow_build: AllowBuildFn<'_>,
    engine: Option<&EngineName>,
    patch_hash: PatchHashFn<'_>,
    content_hash: ContentHashFn<'_>,
) -> GraphHashes {
    use rayon::prelude::*;
    // Nodes are addressed by their position in `graph.packages` (BTree
    // order), so the passes below index plain vectors instead of
    // hashing and cloning dep_path strings at every edge. Every walk
    // visits nodes and edges in the same order as a walk keyed by
    // dep_path, so cycle breaking, and with it every hash, is unchanged.
    let dep_paths: Vec<&String> = graph.packages.keys().collect();
    let packages: Vec<&LockedPackage> = graph.packages.values().collect();
    let index: FxHashMap<&str, usize> = dep_paths
        .iter()
        .enumerate()
        .map(|(i, dep_path)| (dep_path.as_str(), i))
        .collect();
    // Each package's dependency edges, resolved once for both walks:
    // `(alias, child)` in `dependencies` order, with `None` for a
    // dangling reference to a package the graph doesn't hold.
    let edges: Vec<Vec<(&str, Option<usize>)>> = packages
        .par_iter()
        .map(|pkg| {
            pkg.dependencies
                .iter()
                .map(|(alias, tail)| {
                    let child = child_dep_path(graph, alias, tail);
                    (alias.as_str(), index.get(child.as_str()).copied())
                })
                .collect()
        })
        .collect();

    // Pass 1: identify every dep_path whose `(name, version)` is
    // allowed to run its scripts. This is the "builds" set.
    let builds: Vec<bool> = packages.iter().map(|pkg| allow_build(pkg)).collect();

    // Pass 2: per-package dep-graph hash (recursive, memoized).
    let ids: Vec<String> = dep_paths
        .iter()
        .zip(&packages)
        .map(|(dep_path, pkg)| full_pkg_id(pkg, patch_hash, content_hash(dep_path).as_deref()))
        .collect();
    let mut deps_hashes: Vec<Option<String>> = vec![None; packages.len()];
    let mut on_stack = vec![false; packages.len()];
    for node in 0..packages.len() {
        calc_deps_hash(node, &edges, &ids, &mut deps_hashes, &mut on_stack);
    }

    // Pass 3: per-package "does the subtree transitively need engine
    // tainting?" cache.
    let mut requires_build: Vec<Option<bool>> = vec![None; packages.len()];
    for node in 0..packages.len() {
        transitively_requires_build(node, &builds, &edges, &mut requires_build, &mut on_stack);
    }

    // Pass 4: final `node_hash(engine?, deps)` per package.
    let node_hash: BTreeMap<String, String> = (0..packages.len())
        .into_par_iter()
        .map(|node| {
            let engine_str = engine
                .filter(|_| requires_build[node].unwrap_or(false))
                .map(|engine| engine.0.as_str());
            let hex = hash_canonical(&NodeHashInput {
                engine: engine_str,
                deps: deps_hashes[node].as_deref().unwrap_or_default(),
            });
            (dep_paths[node].clone(), hex)
        })
        .collect();

    GraphHashes { node_hash }
}

/// Compute the recursive dep-graph hash for one package. Uses the
/// node's `full_pkg_id` (its integrity when present, else a stringified
/// fallback) plus a sorted map of `child_alias -> child_deps_hash`.
///
/// Cycle-safe: packages already on the current DFS stack return an
/// empty string, matching pnpm's behavior (the hash loses a small bit
/// of information for cyclic peer-dep contexts, but it stays stable
/// and deterministic).
fn calc_deps_hash(
    node: usize,
    edges: &[Vec<(&str, Option<usize>)>],
    ids: &[String],
    cache: &mut [Option<String>],
    on_stack: &mut [bool],
) -> String {
    if let Some(cached) = &cache[node] {
        return cached.clone();
    }
    if on_stack[node] {
        // Cycle: contribute an empty hash to break the recursion.
        // (Pnpm's version of this fans out from `fullPkgId` → `deps:{}`
        // when a node is already a parent; empty string here does the
        // same job via the canonical serializer.)
        return String::new();
    }
    on_stack[node] = true;
    let mut deps: BTreeMap<&str, String> = BTreeMap::new();
    for &(alias, child) in &edges[node] {
        // The child might not be in the graph if the lockfile has a
        // dangling reference (e.g. after manual edits); skip rather
        // than panic.
        let Some(child) = child else {
            continue;
        };
        let child_hash = calc_deps_hash(child, edges, ids, cache, on_stack);
        deps.insert(alias, child_hash);
    }
    let hash = hash_canonical(&DepsHashInput {
        id: &ids[node],
        deps: &deps,
    });
    on_stack[node] = false;
    cache[node] = Some(hash.clone());
    hash
}

/// Returns `true` if `node` is allowed to build, or if any of its
/// transitive children are. Mirrors pnpm's `transitivelyRequiresBuild`.
fn transitively_requires_build(
    node: usize,
    builds: &[bool],
    edges: &[Vec<(&str, Option<usize>)>],
    cache: &mut [Option<bool>],
    on_stack: &mut [bool],
) -> bool {
    if let Some(cached) = cache[node] {
        return cached;
    }
    if builds[node] {
        cache[node] = Some(true);
        return true;
    }
    if on_stack[node] {
        return false;
    }
    on_stack[node] = true;
    // A dangling child isn't in the graph, so it can't build.
    let result = edges[node].iter().any(|&(_, child)| {
        child
            .is_some_and(|child| transitively_requires_build(child, builds, edges, cache, on_stack))
    });
    on_stack[node] = false;
    cache[node] = Some(result);
    result
}

/// The set of dep_paths whose final graph hash folds in a content
/// fingerprint: every globally-shareable source dependency (git /
/// remote tarball — see [`LocalSource::is_globally_shareable`]) plus
/// every package that transitively depends on one.
///
/// This exists to keep the GVS-prewarm materializer honest. Prewarm
/// runs *concurrently with fetch*, so it can't fingerprint source trees
/// that haven't been imported yet — it hashes with [`ContentHashFn`]
/// returning `None` for everything. The link phase runs after fetch and
/// folds the real fingerprints in via [`compute_graph_hashes_full`]. For
/// any package in this set the two passes compute *different* hashes, so
/// a node the prewarm materializes lands at a content-less path the link
/// phase never references — stranding a duplicate cohort in the global
/// store. Worse, prewarm skips the shareable-source *leaves* themselves
/// (it can't materialize an un-fetched tree), so that stranded cohort's
/// sibling symlinks dangle and Node's module walk silently resolves a
/// second copy of the package higher up the tree (a duplicate-singleton
/// "Cannot find module" class of bug). Prewarm must skip exactly this set
/// and defer it to the link phase, which materializes every node at its
/// final content-ful path.
///
/// Computed by reverse reachability from the shareable-source seeds so
/// it's order- and cycle-independent: a source-backed subtree can sit
/// inside a self-referential peer-dependency cycle, which a forward DFS
/// memo would mis-handle depending on traversal entry point.
///
/// [`LocalSource::is_globally_shareable`]: crate::LocalSource::is_globally_shareable
pub fn content_affected_dep_paths(graph: &LockfileGraph) -> FxHashSet<String> {
    let mut stack: Vec<&str> = graph
        .packages
        .iter()
        .filter(|(_, pkg)| {
            pkg.local_source
                .as_ref()
                .is_some_and(|source| source.is_globally_shareable())
        })
        .map(|(dep_path, _)| dep_path.as_str())
        .collect();
    // Registry-only graphs have no source fingerprint to propagate.
    // Don't resolve their edges or allocate a reverse graph.
    if stack.is_empty() {
        return FxHashSet::default();
    }

    let mut parents_of: FxHashMap<String, Vec<&str>> = FxHashMap::default();
    for (dep_path, pkg) in &graph.packages {
        for (alias, child_tail) in &pkg.dependencies {
            let child = child_dep_path(graph, alias, child_tail);
            if graph.packages.contains_key(&child) {
                parents_of.entry(child).or_default().push(dep_path);
            }
        }
    }
    let mut affected: FxHashSet<&str> = FxHashSet::default();
    while let Some(dep_path) = stack.pop() {
        if !affected.insert(dep_path) {
            continue;
        }
        if let Some(parents) = parents_of.get(dep_path) {
            stack.extend(parents);
        }
    }
    affected.into_iter().map(str::to_owned).collect()
}

/// `full_pkg_id` — pnpm uses `${pkgIdWithPatchHash}:${resolution}`; we
/// use `${name}@${version}[:patch:<hex>]:${source?}[:content:<hex>]:${integrity}`.
/// Source-backed packages fold in their stable specifier so two local
/// or git dependencies with the same manifest version don't collapse
/// onto the same graph hash when they point at different bytes.
///
/// `content` is the materialized-content fingerprint (see
/// [`ContentHashFn`]). It disambiguates source-backed deps that share a
/// coordinate but not bytes — e.g. a git dep whose `prepare` ran versus
/// the same commit installed under `--ignore-scripts`.
fn full_pkg_id(pkg: &LockedPackage, patch_hash: PatchHashFn<'_>, content: Option<&str>) -> String {
    let integrity = pkg.integrity.as_deref().unwrap_or("<no-integrity>");
    let source = pkg
        .local_source
        .as_ref()
        .map(|source| format!(":source:{}", source.specifier()))
        .unwrap_or_default();
    let content = content
        .map(|hex| format!(":content:{hex}"))
        .unwrap_or_default();
    // Resolve the patch fingerprint with the SAME precedence as
    // `LockedPackage::lookup_patch` — alias-qualified `name@version`
    // first, then `registry_name()@version` — so the virtual-store hash
    // always reflects the exact patch the apply sites write to disk. An
    // npm-aliased entry (`name` = alias) declares its patch against the
    // registry identity in the common case, but a patch keyed by the
    // alias must win here too; otherwise the patched node would share a
    // dep_path with the unpatched one. The identity string keeps
    // `pkg.name` so the alias retains its own node.
    let patch = patch_hash(&pkg.name, &pkg.version).or_else(|| {
        let registry_name = pkg.registry_name();
        (registry_name != pkg.name)
            .then(|| patch_hash(registry_name, &pkg.version))
            .flatten()
    });
    match patch {
        Some(hex) => format!(
            "{}@{}:patch:{hex}{source}{content}:{integrity}",
            pkg.name, pkg.version
        ),
        None => format!("{}@{}{source}{content}:{integrity}", pkg.name, pkg.version),
    }
}

/// BLAKE3 over a canonical JSON serialization. `serde_json` plus
/// `BTreeMap` gives alphabetized keys; primitives serialize
/// deterministically. Return the full hex digest so callers can pick
/// whatever prefix length they want.
fn hash_canonical<T: Serialize>(value: &T) -> String {
    let json = serde_json::to_vec(value).expect("graph hash input must serialize");
    blake3::hash(&json).to_hex().to_string()
}

#[derive(Serialize)]
struct NodeHashInput<'a> {
    engine: Option<&'a str>,
    deps: &'a str,
}

#[derive(Serialize)]
struct DepsHashInput<'a> {
    id: &'a str,
    deps: &'a BTreeMap<&'a str, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DirectDep, LocalSource, LockedPackage, LockfileGraph, shared_local_dep_path};
    use std::path::PathBuf;

    fn mk_pkg(name: &str, ver: &str, integrity: Option<&str>) -> LockedPackage {
        LockedPackage {
            name: name.into(),
            version: ver.into(),
            integrity: integrity.map(str::to_string),
            dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            dep_path: format!("{name}@{ver}"),
            ..Default::default()
        }
    }

    fn empty_graph() -> LockfileGraph {
        let mut importers = BTreeMap::new();
        importers.insert(".".into(), Vec::<DirectDep>::new());
        LockfileGraph {
            importers,
            packages: BTreeMap::new(),
            ..Default::default()
        }
    }

    #[test]
    fn hash_is_deterministic_across_runs() {
        let mut g = empty_graph();
        g.packages.insert(
            "foo@1.0.0".into(),
            mk_pkg("foo", "1.0.0", Some("sha512-ABC")),
        );
        let h1 = compute_graph_hashes(&g, &|_| false, None);
        let h2 = compute_graph_hashes(&g, &|_| false, None);
        assert_eq!(h1.node_hash, h2.node_hash);
    }

    #[test]
    fn different_integrity_produces_different_hash() {
        let mut g1 = empty_graph();
        g1.packages
            .insert("foo@1.0.0".into(), mk_pkg("foo", "1.0.0", Some("sha512-A")));
        let mut g2 = empty_graph();
        g2.packages
            .insert("foo@1.0.0".into(), mk_pkg("foo", "1.0.0", Some("sha512-B")));
        let h1 = compute_graph_hashes(&g1, &|_| false, None);
        let h2 = compute_graph_hashes(&g2, &|_| false, None);
        assert_ne!(h1.node_hash["foo@1.0.0"], h2.node_hash["foo@1.0.0"]);
    }

    #[test]
    fn child_change_cascades_to_parent() {
        let mut g1 = empty_graph();
        g1.packages
            .insert("foo@1.0.0".into(), mk_pkg("foo", "1.0.0", Some("sha512-F")));
        let mut foo = mk_pkg("foo", "1.0.0", Some("sha512-F"));
        foo.dependencies.insert("bar".into(), "1.0.0".into());
        g1.packages.insert("foo@1.0.0".into(), foo);
        g1.packages.insert(
            "bar@1.0.0".into(),
            mk_pkg("bar", "1.0.0", Some("sha512-B1")),
        );

        let mut g2 = g1.clone();
        g2.packages.insert(
            "bar@1.0.0".into(),
            mk_pkg("bar", "1.0.0", Some("sha512-B2")),
        );

        let h1 = compute_graph_hashes(&g1, &|_| false, None);
        let h2 = compute_graph_hashes(&g2, &|_| false, None);
        assert_ne!(h1.node_hash["foo@1.0.0"], h2.node_hash["foo@1.0.0"]);
        assert_ne!(h1.node_hash["bar@1.0.0"], h2.node_hash["bar@1.0.0"]);
    }

    #[test]
    fn source_change_cascades_to_parent() {
        let mut g1 = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent
            .dependencies
            .insert("child".into(), "file+aaa".into());
        g1.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("child", "1.0.0", None);
        child.dep_path = "child@file+aaa".into();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("vendor/a")));
        g1.packages.insert("child@file+aaa".into(), child);

        let mut g2 = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent
            .dependencies
            .insert("child".into(), "file+bbb".into());
        g2.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("child", "1.0.0", None);
        child.dep_path = "child@file+bbb".into();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("vendor/b")));
        g2.packages.insert("child@file+bbb".into(), child);

        let h1 = compute_graph_hashes(&g1, &|_| false, None);
        let h2 = compute_graph_hashes(&g2, &|_| false, None);

        assert_ne!(
            h1.node_hash["child@file+aaa"],
            h2.node_hash["child@file+bbb"]
        );
        assert_ne!(h1.node_hash["parent@1.0.0"], h2.node_hash["parent@1.0.0"]);
    }

    #[test]
    fn engine_only_affects_packages_transitively_requiring_build() {
        let mut g = empty_graph();
        g.packages.insert(
            "pure@1.0.0".into(),
            mk_pkg("pure", "1.0.0", Some("sha512-P")),
        );
        g.packages.insert(
            "native@1.0.0".into(),
            mk_pkg("native", "1.0.0", Some("sha512-N")),
        );
        let mut consumer = mk_pkg("consumer", "1.0.0", Some("sha512-C"));
        consumer
            .dependencies
            .insert("native".into(), "1.0.0".into());
        g.packages.insert("consumer@1.0.0".into(), consumer);

        let allow_native = |pkg: &LockedPackage| pkg.registry_name() == "native";
        let engine_a = EngineName("linux-x64-node20".into());
        let engine_b = EngineName("linux-x64-node22".into());

        let h_a = compute_graph_hashes(&g, &allow_native, Some(&engine_a));
        let h_b = compute_graph_hashes(&g, &allow_native, Some(&engine_b));

        // `native` builds → engine-sensitive → different per engine
        assert_ne!(h_a.node_hash["native@1.0.0"], h_b.node_hash["native@1.0.0"]);
        // `consumer` depends on native → engine-sensitive
        assert_ne!(
            h_a.node_hash["consumer@1.0.0"],
            h_b.node_hash["consumer@1.0.0"]
        );
        // `pure` has no build in its subtree → engine-agnostic → stable
        assert_eq!(h_a.node_hash["pure@1.0.0"], h_b.node_hash["pure@1.0.0"]);
    }

    #[test]
    fn content_hash_disambiguates_same_coordinate() {
        // A git dep with no integrity: two installs share the same
        // `(name, version, source)` coordinate but materialize
        // different trees (prepare ran vs `--ignore-scripts`). Folding
        // the content fingerprint in must split them onto distinct
        // hashes; an absent fingerprint must leave the hash unchanged.
        let mut g = empty_graph();
        let mut pkg = mk_pkg("gitdep", "1.0.0", None);
        pkg.dep_path = "gitdep@git+abc".into();
        pkg.local_source = Some(LocalSource::Directory(PathBuf::from("clone")));
        g.packages.insert("gitdep@git+abc".into(), pkg);

        let none = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|_| None);
        let prepared = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == "gitdep@git+abc").then(|| "prepared".to_string())
        });
        let raw = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == "gitdep@git+abc").then(|| "raw".to_string())
        });

        assert_ne!(
            prepared.node_hash["gitdep@git+abc"], raw.node_hash["gitdep@git+abc"],
            "different content fingerprints must produce different hashes"
        );
        assert_ne!(
            none.node_hash["gitdep@git+abc"], prepared.node_hash["gitdep@git+abc"],
            "folding in a fingerprint must change the hash vs none"
        );
        // A no-op content fn reproduces the with-patches result exactly,
        // so existing GVS paths for the common case stay stable.
        let with_patches = compute_graph_hashes_with_patches(&g, &|_| false, None, &|_, _| None);
        assert_eq!(none.node_hash, with_patches.node_hash);
    }

    #[test]
    fn content_hash_cascades_to_parent() {
        // A parent that depends on the fingerprinted git dep must also
        // get a fresh hash, so its sibling symlink lands on the dep's
        // content-disambiguated path rather than dangling.
        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent
            .dependencies
            .insert("gitdep".into(), "git+abc".into());
        g.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("gitdep", "1.0.0", None);
        child.dep_path = "gitdep@git+abc".into();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("clone")));
        g.packages.insert("gitdep@git+abc".into(), child);

        let a = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == "gitdep@git+abc").then(|| "prepared".to_string())
        });
        let b = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == "gitdep@git+abc").then(|| "raw".to_string())
        });
        assert_ne!(a.node_hash["parent@1.0.0"], b.node_hash["parent@1.0.0"]);
    }

    const URL_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn url_shaped_git_child_content_cascades_to_parent() {
        // Real pnpm lockfiles record a git dependency by its *resolved
        // URL* in the parent's `dependencies:` map, while the package is
        // keyed under the hashed `name@git+<hash>` form. The hasher must
        // canonicalize that URL-shaped value — a raw `name@<url>` lookup
        // misses the child, so its content fingerprint never reaches the
        // parent and two materially different trees collide on one GVS
        // path. (Distinct from `content_hash_cascades_to_parent`, which
        // feeds the already-canonical synthetic `git+abc` value.)
        let url = format!("https://github.com/request/request.git#{URL_SHA}");
        let child_key = shared_local_dep_path("request", &url).expect("git url is shareable");
        assert!(
            child_key.starts_with("request@git+"),
            "unexpected: {child_key}"
        );

        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent.dependencies.insert("request".into(), url);
        g.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("request", "2.88.0", None);
        child.dep_path = child_key.clone();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("clone")));
        g.packages.insert(child_key.clone(), child);

        let prepared = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == child_key.as_str()).then(|| "prepared".to_string())
        });
        let raw = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == child_key.as_str()).then(|| "raw".to_string())
        });
        assert_ne!(
            prepared.node_hash["parent@1.0.0"], raw.node_hash["parent@1.0.0"],
            "URL-shaped git child fingerprint must cascade into the parent hash"
        );
    }

    #[test]
    fn url_shaped_tarball_child_content_cascades_to_parent() {
        // The codeload-archive form pnpm records for a `github:` dep that
        // resolves to a tarball. Keyed under `name@url+<hash>`; the raw
        // `name@<url>` lookup would skip it just like the git case.
        let url = format!("https://codeload.github.com/request/request/tar.gz/{URL_SHA}");
        let child_key = shared_local_dep_path("request", &url).expect("tarball url is shareable");
        assert!(
            child_key.starts_with("request@url+"),
            "unexpected: {child_key}"
        );

        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent.dependencies.insert("request".into(), url);
        g.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("request", "2.88.0", None);
        child.dep_path = child_key.clone();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("clone")));
        g.packages.insert(child_key.clone(), child);

        let prepared = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == child_key.as_str()).then(|| "prepared".to_string())
        });
        let raw = compute_graph_hashes_full(&g, &|_| false, None, &|_, _| None, &|dp| {
            (dp == child_key.as_str()).then(|| "raw".to_string())
        });
        assert_ne!(
            prepared.node_hash["parent@1.0.0"], raw.node_hash["parent@1.0.0"],
            "URL-shaped tarball child fingerprint must cascade into the parent hash"
        );
    }

    #[test]
    fn url_shaped_git_child_engine_taint_cascades_to_parent() {
        // An allowlisted (building) git child recorded by URL must make
        // the parent engine-sensitive too; otherwise a parent installed
        // under a different engine reuses a GVS path built for the wrong
        // ABI. Requires the same canonical child lookup in
        // `transitively_requires_build`.
        let url = format!("https://github.com/request/request.git#{URL_SHA}");
        let child_key = shared_local_dep_path("request", &url).expect("git url is shareable");

        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent.dependencies.insert("request".into(), url);
        g.packages.insert("parent@1.0.0".into(), parent);
        let mut child = mk_pkg("request", "2.88.0", None);
        child.dep_path = child_key.clone();
        child.local_source = Some(LocalSource::Directory(PathBuf::from("clone")));
        g.packages.insert(child_key, child);

        let allow_request = |pkg: &LockedPackage| pkg.registry_name() == "request";
        let engine_a = EngineName("linux-x64-node20".into());
        let engine_b = EngineName("linux-x64-node22".into());
        let h_a = compute_graph_hashes(&g, &allow_request, Some(&engine_a));
        let h_b = compute_graph_hashes(&g, &allow_request, Some(&engine_b));
        assert_ne!(
            h_a.node_hash["parent@1.0.0"], h_b.node_hash["parent@1.0.0"],
            "URL-shaped building git child must make the parent engine-sensitive"
        );
    }

    #[test]
    fn cycles_do_not_panic() {
        let mut g = empty_graph();
        let mut a = mk_pkg("a", "1.0.0", Some("sha512-A"));
        a.dependencies.insert("b".into(), "1.0.0".into());
        let mut b = mk_pkg("b", "1.0.0", Some("sha512-B"));
        b.dependencies.insert("a".into(), "1.0.0".into());
        g.packages.insert("a@1.0.0".into(), a);
        g.packages.insert("b@1.0.0".into(), b);

        let h = compute_graph_hashes(&g, &|_| false, None);
        assert!(h.node_hash.contains_key("a@1.0.0"));
        assert!(h.node_hash.contains_key("b@1.0.0"));
    }

    fn shareable_source() -> LocalSource {
        LocalSource::RemoteTarball(crate::RemoteTarballSource {
            url: "https://example.com/dep.tgz".into(),
            integrity: "sha512-Z".into(),
            git_hosted: false,
        })
    }

    #[test]
    fn content_affected_is_empty_for_registry_only_graph() {
        let mut g = empty_graph();
        let mut root = mk_pkg("root", "1.0.0", Some("sha512-R"));
        root.dependencies.insert("leaf".into(), "1.0.0".into());
        g.packages.insert(root.dep_path.clone(), root);
        let leaf = mk_pkg("leaf", "1.0.0", Some("sha512-L"));
        g.packages.insert(leaf.dep_path.clone(), leaf);

        assert!(content_affected_dep_paths(&g).is_empty());
    }

    #[test]
    fn content_affected_covers_shareable_source_and_all_ancestors() {
        // parent -> midware -> tarball(shareable); `pure` is an unrelated
        // sibling whose subtree contains no source dep.
        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent.dependencies.insert("midware".into(), "1.0.0".into());
        g.packages.insert("parent@1.0.0".into(), parent);

        let mut midware = mk_pkg("midware", "1.0.0", Some("sha512-M"));
        midware
            .dependencies
            .insert("tardep".into(), "url+aaa".into());
        g.packages.insert("midware@1.0.0".into(), midware);

        let mut tardep = mk_pkg("tardep", "1.0.0", None);
        tardep.dep_path = "tardep@url+aaa".into();
        tardep.local_source = Some(shareable_source());
        g.packages.insert("tardep@url+aaa".into(), tardep);

        g.packages.insert(
            "pure@1.0.0".into(),
            mk_pkg("pure", "1.0.0", Some("sha512-X")),
        );

        let affected = content_affected_dep_paths(&g);
        assert!(
            affected.contains("tardep@url+aaa"),
            "the source leaf itself"
        );
        assert!(affected.contains("midware@1.0.0"), "direct ancestor");
        assert!(affected.contains("parent@1.0.0"), "transitive ancestor");
        assert!(
            !affected.contains("pure@1.0.0"),
            "a source-free subtree must stay prewarm-eligible"
        );
    }

    #[test]
    fn content_affected_handles_self_referential_cycle() {
        // host <-> srcdep(shareable) cycle, mirroring a real-world
        // self-referential peer cycle. Both nodes must be flagged
        // regardless of the back-edge; reverse reachability from the
        // source seed makes this order-independent.
        let mut g = empty_graph();
        let mut host = mk_pkg("host", "2.0.0", Some("sha512-L"));
        host.dependencies.insert("srcdep".into(), "url+bbb".into());
        g.packages.insert("host@2.0.0".into(), host);

        let mut srcdep = mk_pkg("srcdep", "2.0.0", None);
        srcdep.dep_path = "srcdep@url+bbb".into();
        srcdep.local_source = Some(shareable_source());
        srcdep.dependencies.insert("host".into(), "2.0.0".into());
        g.packages.insert("srcdep@url+bbb".into(), srcdep);

        let affected = content_affected_dep_paths(&g);
        assert!(affected.contains("srcdep@url+bbb"));
        assert!(
            affected.contains("host@2.0.0"),
            "ancestor inside a cycle with the source must still be flagged"
        );
    }

    #[test]
    fn content_affected_ignores_non_shareable_local_sources() {
        // A `file:` directory dep is not globally shareable: it gets no
        // content fingerprint, so its hash is identical across prewarm
        // and link and prewarm may safely materialize its ancestors.
        let mut g = empty_graph();
        let mut parent = mk_pkg("parent", "1.0.0", Some("sha512-P"));
        parent.dependencies.insert("dir".into(), "file+ccc".into());
        g.packages.insert("parent@1.0.0".into(), parent);

        let mut dir = mk_pkg("dir", "1.0.0", None);
        dir.dep_path = "dir@file+ccc".into();
        dir.local_source = Some(LocalSource::Directory(PathBuf::from("vendor/dir")));
        g.packages.insert("dir@file+ccc".into(), dir);

        let affected = content_affected_dep_paths(&g);
        assert!(affected.is_empty(), "got: {affected:?}");
    }

    #[test]
    fn hashed_dep_path_appends_to_leaf() {
        let mut h = GraphHashes::default();
        h.node_hash.insert("foo@1.0.0".into(), "a".repeat(64));
        assert!(h.hashed_dep_path("foo@1.0.0").starts_with("foo@1.0.0-aa"));
    }

    #[test]
    fn hashed_dep_path_preserves_scope() {
        let mut h = GraphHashes::default();
        h.node_hash.insert("@swc/core@1.3.0".into(), "b".repeat(64));
        let got = h.hashed_dep_path("@swc/core@1.3.0");
        assert!(got.starts_with("@swc/core@1.3.0-bb"), "got: {got}");
        // Scope prefix survives unchanged so the existing directory
        // layout (`virtual_store/@scope/<leaf>`) still resolves.
        assert!(got.starts_with("@swc/"));
    }

    #[test]
    fn hashed_dep_path_falls_back_to_raw_when_absent() {
        let h = GraphHashes::default();
        assert_eq!(h.hashed_dep_path("foo@1.0.0"), "foo@1.0.0");
    }

    #[test]
    fn engine_name_parses_node_version() {
        let e = engine_name_default("v20.10.0");
        assert!(e.0.ends_with("-node20"));
        let e = engine_name_default("22.0.0");
        assert!(e.0.ends_with("-node22"));
    }

    #[test]
    fn node_arch_maps_to_node_conventions() {
        assert_eq!(node_arch("x86_64"), "x64");
        assert_eq!(node_arch("aarch64"), "arm64");
        assert_eq!(node_arch("x86"), "ia32");
        // Unknown architectures pass through rather than getting
        // silently remapped onto an adjacent bucket.
        assert_eq!(node_arch("riscv64"), "riscv64");
    }

    #[test]
    fn aliased_patch_hash_resolves_by_registry_identity() {
        // `"odd-alias": "npm:is-odd@3.0.1"` with a patch declared against
        // the registry identity `is-odd@3.0.1`. The graph hash must fold
        // that patch in even though the node's `name` is the alias, so
        // the patched node lands on a distinct dep_path from an unpatched
        // one. Mirrors what `LockedPackage::lookup_patch` does at the
        // apply sites.
        let mut g = empty_graph();
        let mut pkg = mk_pkg("odd-alias", "3.0.1", Some("sha512-A"));
        pkg.alias_of = Some("is-odd".into());
        g.packages.insert("odd-alias@3.0.1".into(), pkg);

        let unpatched = compute_graph_hashes_with_patches(&g, &|_| false, None, &|_, _| None);
        let patched = compute_graph_hashes_with_patches(&g, &|_| false, None, &|name, ver| {
            (name == "is-odd" && ver == "3.0.1").then(|| "deadbeef".to_string())
        });
        assert_ne!(
            unpatched.node_hash["odd-alias@3.0.1"], patched.node_hash["odd-alias@3.0.1"],
            "a registry-name patch must change the aliased node's graph hash"
        );
    }

    #[test]
    fn aliased_patch_hash_prefers_alias_key_over_registry_key() {
        // A patch declared against the alias identity must win over one
        // declared against the registry identity — the same precedence
        // `LockedPackage::lookup_patch` uses (`spec_key()` first). If the
        // graph hash resolved registry-first, the on-disk bytes (patched
        // via the alias key) and the dep_path would disagree.
        let mut g = empty_graph();
        let mut pkg = mk_pkg("odd-alias", "3.0.1", Some("sha512-A"));
        pkg.alias_of = Some("is-odd".into());
        g.packages.insert("odd-alias@3.0.1".into(), pkg);

        let alias_keyed =
            compute_graph_hashes_with_patches(
                &g,
                &|_| false,
                None,
                &|name, ver| match (name, ver) {
                    ("odd-alias", "3.0.1") => Some("alias-patch".to_string()),
                    ("is-odd", "3.0.1") => Some("registry-patch".to_string()),
                    _ => None,
                },
            );
        let alias_only = compute_graph_hashes_with_patches(&g, &|_| false, None, &|name, ver| {
            (name == "odd-alias" && ver == "3.0.1").then(|| "alias-patch".to_string())
        });
        assert_eq!(
            alias_keyed.node_hash["odd-alias@3.0.1"], alias_only.node_hash["odd-alias@3.0.1"],
            "alias-keyed patch must take precedence over the registry-keyed one"
        );
    }

    /// Hashes recorded from the string-keyed implementation this module
    /// used before nodes were indexed. Each one names a shared store
    /// entry, so a change here makes every existing install rebuild
    /// those entries instead of reusing them.
    #[test]
    fn hashes_match_recorded_values() {
        let mut g = empty_graph();
        // A diamond (app -> left, right -> shared), a two-node cycle
        // reached from app, a build-allowed leaf, a patched package and
        // a dangling reference.
        let mut app = mk_pkg("app", "1.0.0", Some("sha512-APP"));
        for (alias, ver) in [
            ("left", "1.0.0"),
            ("right", "2.0.0"),
            ("cyc-a", "1.0.0"),
            ("missing", "9.9.9"),
        ] {
            app.dependencies.insert(alias.into(), ver.into());
        }
        let mut left = mk_pkg("left", "1.0.0", Some("sha512-L"));
        left.dependencies.insert("shared".into(), "3.0.0".into());
        let mut right = mk_pkg("right", "2.0.0", Some("sha512-R"));
        right.dependencies.insert("shared".into(), "3.0.0".into());
        right.dependencies.insert("native".into(), "1.0.0".into());
        let shared = mk_pkg("shared", "3.0.0", Some("sha512-S"));
        let native = mk_pkg("native", "1.0.0", Some("sha512-N"));
        let mut cyc_a = mk_pkg("cyc-a", "1.0.0", Some("sha512-CA"));
        cyc_a.dependencies.insert("cyc-b".into(), "1.0.0".into());
        let mut cyc_b = mk_pkg("cyc-b", "1.0.0", Some("sha512-CB"));
        cyc_b.dependencies.insert("cyc-a".into(), "1.0.0".into());
        cyc_b.dependencies.insert("shared".into(), "3.0.0".into());
        for pkg in [app, left, right, shared, native, cyc_a, cyc_b] {
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }

        let allow_native = |pkg: &LockedPackage| pkg.registry_name() == "native";
        let engine = EngineName("linux-x64-node22".into());
        let patch = |name: &str, version: &str| {
            (name == "left" && version == "1.0.0").then(|| "patchhash".to_string())
        };
        let content =
            |dep_path: &str| (dep_path == "shared@3.0.0").then(|| "contenthash".to_string());

        let plain = compute_graph_hashes(&g, &|_| false, None);
        let full = compute_graph_hashes_full(&g, &allow_native, Some(&engine), &patch, &content);
        let expected_plain: &[(&str, &str)] = &[
            (
                "app@1.0.0",
                "10eb86618bb0e9b85e536376bd098fa531fc2252b9f5f7d4b818416536775cb0",
            ),
            (
                "cyc-a@1.0.0",
                "5ebdd77847bf1b9114791026f7c9efa45c9e756ad9d3c1211788ae11a09aa51c",
            ),
            (
                "cyc-b@1.0.0",
                "56d55261931004b9cd4f6e1f8abbd6697fb2294493940a0277a8aa297f787cc9",
            ),
            (
                "left@1.0.0",
                "3b105c8e74533b7a8f668602985f7664f7e31922deeffa68039095df7b256054",
            ),
            (
                "native@1.0.0",
                "c3822303dca7998e404101333b81c5e4f8d614d9be709b75dc6584af17542776",
            ),
            (
                "right@2.0.0",
                "75416dc8944876166dab678c28542309d24fc8b7b2f02bb61e8b1c2865455ac1",
            ),
            (
                "shared@3.0.0",
                "ee203a7d712ab8ef0b442d72cc3bd75f7c08ff3f408c39e49e76fe947b22fd2d",
            ),
        ];
        assert_eq!(
            plain
                .node_hash
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            expected_plain
        );
        let expected_full: &[(&str, &str)] = &[
            (
                "app@1.0.0",
                "26fc867160cc4320a879fc65d7603f3d8b19c3d91005297db68d131cbdd9ab87",
            ),
            (
                "cyc-a@1.0.0",
                "981ef60b42037e25cf4803162368fc94c1cd03b4652737fdf9372a3e36972953",
            ),
            (
                "cyc-b@1.0.0",
                "c267891b08b2355e2394672d33d8a39687c3dd364177a7b1f65135c9735ca72b",
            ),
            (
                "left@1.0.0",
                "5cd7dcb85213aafff2a2e372a5aa7d4ab447283cd40cd56d1416730929995215",
            ),
            (
                "native@1.0.0",
                "46336315fe273c1deb974d2826cb5d9d5349300212132152fa61f19a266420f5",
            ),
            (
                "right@2.0.0",
                "c53db24f65d6c251b7a6ab53c3e3616f120c446dba34cdc1a6da6efeb28a2265",
            ),
            (
                "shared@3.0.0",
                "59e17026c8521fe48664eba96fb99e747ee0902edc527557ce30546e9d507252",
            ),
        ];
        assert_eq!(
            full.node_hash
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            expected_full
        );
    }
}
