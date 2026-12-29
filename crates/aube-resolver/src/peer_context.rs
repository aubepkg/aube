//! Peer-dependency post-processing over an already-resolved graph.
//!
//! Two user-visible passes live here:
//!
//! * [`hoist_auto_installed_peers`] — promotes peers declared by direct
//!   dependencies up to importer direct deps, matching pnpm's
//!   `auto-install-peers=true` behavior. Idempotent on graphs that already
//!   ship with those hoists (npm v7+ output, lockfile-driven installs).
//! * [`apply_peer_contexts`] — computes pnpm-style `(peer@ver)` suffixes
//!   on contextualized `dep_path`s. Drives the sibling-symlink wiring in
//!   `aube-linker` so each subtree that pins different peer versions gets
//!   its own virtual-store entry.
//!
//! [`detect_unmet_peers`] reports what the two passes above couldn't wire
//! up, so the CLI can surface warnings.
//!
//! Call order from `Resolver::resolve`: `hoist_auto_installed_peers`
//! (fresh resolves only) → `apply_peer_contexts` → `detect_unmet_peers`.

use crate::version_satisfies;
use crate::{FxHashMap, FxHashSet};
use aube_lockfile::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph};
use std::collections::{BTreeMap, BTreeSet};

/// A peer dependency whose declared range doesn't match the version the
/// tree actually ends up providing. Emitted as a warning by `aube install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmetPeer {
    /// dep_path of the package that declared the peer.
    pub from_dep_path: String,
    /// Human-friendly package name (pre-context) for display.
    pub from_name: String,
    /// The declaring package's own version (its manifest version, which a
    /// local `file:`/`link:` dep_path does not encode).
    pub from_version: String,
    /// Name of the peer being declared (e.g. `"react"`).
    pub peer_name: String,
    /// The declared peer range from the package's packument
    /// (e.g. `"^16.8.0 || ^17.0.0 || ^18.0.0"`).
    pub declared: String,
    /// What the tree actually provides, if anything. `None` means the
    /// peer is completely missing — rare in practice because the BFS
    /// auto-install path usually drags *some* version in, but it can
    /// happen for corner cases.
    pub found: Option<String>,
}

/// pnpm retries a rejected prerelease provider as its base release, so
/// `19.0.0-rc.1` satisfies `^19.0.0` for peer checks and provider selection.
pub(crate) fn peer_version_satisfies(version: &str, range: &str) -> bool {
    version_satisfies(version, range)
        || version
            .split_once(['-', '+'])
            .is_some_and(|(base, _)| version_satisfies(base, range))
}

/// The manifest version of a local or URL package, unless the lockfile it
/// was read from didn't record one: the reader then leaves a placeholder
/// (marked, or a `file:`/URL specifier).
fn known_local_version(pkg: &LockedPackage) -> Option<&str> {
    let unknown = pkg
        .extra_meta
        .contains_key(aube_lockfile::EXTRA_UNKNOWN_VERSION)
        || aube_util::semver::Version::parse(&pkg.version).is_err();
    (!unknown).then_some(pkg.version.as_str())
}

/// Scan the resolved graph and return every declared required peer whose
/// resolved version doesn't satisfy its declared range. Optional peers
/// (`peerDependenciesMeta.optional = true`) are skipped — pnpm treats
/// those as "warn suppressed" with `auto-install-peers=true`. The result
/// is purely informational; aube never fails an install on unmet peers,
/// matching pnpm.
///
/// The "found" version for each package comes from its own
/// `dependencies` map — the peer-context pass writes the resolved peer
/// tail there, so we don't have to re-walk ancestors. Any peer suffix on
/// the stored tail is stripped before the semver check so `18.2.0(foo@1)`
/// is treated as `18.2.0`.
pub fn detect_unmet_peers(graph: &LockfileGraph) -> Vec<UnmetPeer> {
    let mut unmet = Vec::new();
    for pkg in graph.packages.values() {
        for (peer_name, declared_range) in &pkg.peer_dependencies {
            let optional = pkg
                .peer_dependencies_meta
                .get(peer_name)
                .map(|m| m.optional)
                .unwrap_or(false);
            if optional {
                continue;
            }

            let found_tail = pkg.dependencies.get(peer_name);
            // A local or URL provider's tail is a specifier or a
            // content-addressed key (`file+<hash>`), not a version; its
            // version is on the package. When that version is not known,
            // the provider can't be called mismatched.
            let local_provider = found_tail.and_then(|tail| {
                aube_lockfile::resolve_dep_edge(peer_name, tail, |key| {
                    graph.packages.contains_key(key)
                })
                .and_then(|key| graph.packages.get(&key))
                .filter(|p| p.local_source.is_some())
            });
            let found_version = match local_provider {
                Some(local) => Some(local.version.clone()),
                None => found_tail.map(|t| canonical_tail(t).to_string()),
            };

            let satisfied = match &found_version {
                Some(_) if local_provider.is_some_and(|p| known_local_version(p).is_none()) => true,
                Some(v) => peer_version_satisfies(v, declared_range),
                None => false,
            };
            if satisfied {
                continue;
            }

            unmet.push(UnmetPeer {
                from_dep_path: pkg.dep_path.clone(),
                from_name: pkg.name.clone(),
                from_version: pkg.version.clone(),
                peer_name: peer_name.clone(),
                declared: declared_range.clone(),
                found: found_version,
            });
        }
    }
    // Stable order for deterministic test output and readable warnings.
    unmet.sort_by(|a, b| {
        (a.from_dep_path.as_str(), a.peer_name.as_str())
            .cmp(&(b.from_dep_path.as_str(), b.peer_name.as_str()))
    });
    unmet
}

/// Promote direct dependencies' unmet peers to importer direct deps.
///
/// Walks each importer's direct dependencies and hoists any peer they
/// declare that isn't already a direct dep of the importer into a synthetic
/// importer entry. Aube uses that entry to create the top-level
/// `node_modules/<peer>` symlink required by its isolated linker. The
/// synthetic entry inherits the requiring package's dependency kind so
/// section-filtered installs retain it only when they retain the package
/// that needs it. Peers declared by transitive dependencies stay in the
/// resolved graph for peer-context sibling wiring, but they are not surfaced
/// as top-level entries.
///
/// Public so lockfile-driven installs that need to re-derive peer
/// wiring (npm/yarn/bun formats, which don't record peer contexts)
/// can run this before [`apply_peer_contexts`] to match fresh-resolve
/// behavior. Idempotent in the npm case: npm v7+ already hoists
/// auto-installed peers into root's `dependencies`, so they arrive
/// pre-`satisfied` and no additions are emitted.
///
/// Algorithm:
///   1. For each importer, collect the set of names already in its
///      direct deps. Those are "satisfied" and need no hoist.
///   2. Visit only those direct dependency packages and examine their
///      `peer_dependencies` declarations. For each declared peer not
///      already satisfied by the importer, find a resolved version somewhere
///      in the graph and synthesize one `DirectDep` entry. If another direct
///      dependency needs the same peer, promote the synthetic entry to the
///      strongest section classification required by either package.
///   3. Stable: we walk in-order and take the first declared peer range
///      encountered per name as the specifier. Conflicting ranges across
///      the tree are not reconciled — first one wins. This matches pnpm
///      for the simple case; the complex case is deferred.
///
/// Leaves everything else about the graph untouched — no packages are
/// added or removed, only importer entries grow.
pub fn hoist_auto_installed_peers(mut graph: LockfileGraph) -> LockfileGraph {
    let importer_paths: Vec<String> = graph.importers.keys().cloned().collect();
    for importer_path in importer_paths {
        let Some(direct_deps) = graph.importers.get(&importer_path) else {
            continue;
        };
        let satisfied: FxHashSet<String> = direct_deps.iter().map(|d| d.name.clone()).collect();

        // Additions are gathered into a separate vec so we don't mutate
        // the importer's direct-dep list while still borrowing from it.
        let mut additions: Vec<DirectDep> = Vec::new();
        let mut additions_by_name: FxHashMap<String, usize> =
            FxHashMap::with_capacity_and_hasher(direct_deps.len(), Default::default());

        for direct_dep in direct_deps {
            let Some(pkg) = graph.packages.get(&direct_dep.dep_path) else {
                continue;
            };

            // Collect unmet peer declarations from this package.
            for (peer_name, peer_range) in &pkg.peer_dependencies {
                if satisfied.contains(peer_name) {
                    continue;
                }
                // Optional peers (`peerDependenciesMeta.optional = true`)
                // are opt-in integrations — pnpm's `auto-install-peers`
                // only fills in *required* peers and never promotes an
                // optional one to the importer, even when another
                // dependency already pulled a matching version into the
                // graph. Mirrors the enqueue-side skip in
                // `resolve/driver.rs`. Skipped before the dep_type
                // reconciliation below so an optional declaration can't
                // reclassify an entry hoisted for a required peer.
                let optional = pkg
                    .peer_dependencies_meta
                    .get(peer_name)
                    .map(|m| m.optional)
                    .unwrap_or(false);
                if optional {
                    continue;
                }
                if let Some(&idx) = additions_by_name.get(peer_name) {
                    let current = additions[idx].dep_type;
                    // A peer needed by roots from different sections cannot
                    // safely inherit either narrower classification: the
                    // other section's filter could then drop it while keeping
                    // a requirer. Normalize mixed classifications to
                    // Production, which survives both --production and
                    // --no-optional. Matching classifications stay unchanged.
                    additions[idx].dep_type = match (current, direct_dep.dep_type) {
                        (left, right) if left == right => left,
                        _ => DepType::Production,
                    };
                    continue;
                }
                // Find any resolved version in the graph for this peer.
                // Prefer the one the package already wired via its own
                // dependencies map (the BFS auto-install result), and
                // fall back to scanning `graph.packages` for a name
                // match. If nothing matches, we quietly drop the peer —
                // that's the only path where aube stays stricter than
                // pnpm today; a future PR will emit an unmet warning.
                //
                // Fallback takes the semver-max version rather than
                // whatever `BTreeMap` iteration order surfaces first —
                // otherwise two resolved `react` entries like `18.0.0`
                // and `18.3.1` would pick the lexicographically-earlier
                // (older) one.
                let resolved_version = pkg.dependencies.get(peer_name).cloned().or_else(|| {
                    // Filter to parseable semver versions *before* the
                    // max_by — returning `Equal` on parse failure makes
                    // the comparator non-transitive, so an unparseable
                    // entry sitting between two valid ones would cause
                    // `max_by` to pick an iteration-order-dependent
                    // result instead of the true maximum.
                    graph
                        .packages
                        .values()
                        .filter(|p| p.name == *peer_name)
                        .filter_map(|p| {
                            aube_util::semver::Version::parse(&p.version)
                                .ok()
                                .map(|v| (v, p.version.clone()))
                        })
                        .max_by(|a, b| a.0.cmp(&b.0))
                        .map(|(_, s)| s)
                });
                let Some(version) = resolved_version else {
                    continue;
                };
                let canonical_version = canonical_tail(&version).to_string();
                let synth_dep_path = format!("{peer_name}@{canonical_version}");
                if !graph.packages.contains_key(&synth_dep_path) {
                    // The peer version the package wired didn't match an
                    // actual package entry — bail out for this peer
                    // rather than writing a dangling DirectDep.
                    continue;
                }
                additions_by_name.insert(peer_name.clone(), additions.len());
                additions.push(DirectDep {
                    name: peer_name.clone(),
                    dep_path: synth_dep_path,
                    dep_type: direct_dep.dep_type,
                    specifier: Some(peer_range.clone()),
                });
            }
        }

        if !additions.is_empty() {
            tracing::debug!(
                "hoisted {} auto-installed peer(s) into importer {}",
                additions.len(),
                importer_path
            );
            if let Some(deps) = graph.importers.get_mut(&importer_path) {
                deps.extend(additions);
                deps.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }
    graph
}

/// Walk the resolved graph top-down from each importer and compute a
/// peer-dependency context for every package, producing a new graph whose
/// dep_paths carry pnpm-style `(peer@ver)` suffixes.
///
/// The goal is parity with pnpm's v9 lockfile output: the same
/// `name@version` can appear multiple times — once per distinct set of peer
/// resolutions — so different subtrees that pin incompatible peers get
/// isolated virtual-store entries and truly different sibling-symlink
/// neighborhoods.
///
/// Algorithm per visited package P, reached at some point in a DFS from an
/// importer with `ancestor_scope: name -> peer provider`:
///
///  1. For each peer name declared by P, look it up in `ancestor_scope`
///     (nearest-ancestor-wins, since the scope is rebuilt per recursion).
///     If missing, fall back to P's own entry in `dependencies` — the BFS
///     enqueue above auto-installed it as a transitive, which matches
///     pnpm's `auto-install-peers=true` default.
///  2. Sort the (peer_name, resolution) pairs and serialize as
///     `(n1@v1)(n2@v2)…` for the suffix.
///  3. Produce a contextualized dep_path `name@version{suffix}`. If that
///     key is already in `out_packages` (or currently on the DFS stack via
///     `visiting`), short-circuit — we've already emitted this variant.
///  4. Build a new scope for P's children by merging the ancestor scope
///     with P's own `dependencies` (rewritten to point at contextualized
///     children) and the resolved peer map. Recurse.
///  5. Emit the contextualized LockedPackage.
///
/// Cycles: protected by `visiting` — if a package is re-entered via a
/// dependency cycle, we return the already-computed dep_path without
/// recursing again. The peer context is fixed at first visit; any cycle
/// traversal uses whatever context was live at that first visit.
///
/// Nested peer suffixes: pnpm writes `(react-dom@18.2.0(react@18.2.0))`
/// when a declared peer has its own resolved peers. A single top-down
/// DFS pass can't produce that form, because when a parent P records
/// a peer version in its children's scope, it only knows the canonical
/// tail — the peer's OWN suffix is computed later when the peer itself
/// gets visited. We solve this by running `apply_peer_contexts_once` in
/// a fixed-point loop: the second iteration's input has Pass 1's
/// contextualized tails in every `pkg.dependencies` map, so when a
/// descendant looks a peer up in ancestor scope it sees the full
/// nested tail and serializes it as such. Most peer chains converge in
/// 2–3 iterations. The safety limit scales with the number of peer-bearing
/// packages so deeper finite chains can converge, with a hard ceiling to
/// bound work for pathological graphs.
///
/// Limitations (documented as follow-ups in the README):
///   - No per-peer range satisfaction — we take whatever the ancestor has,
///     even if it technically doesn't match P's declared peer range.
///
/// Knobs controlling the peer-context pass. Plumbed from four
/// pnpm-compatible settings (`dedupe-peer-dependents`, `dedupe-peers`,
/// `resolve-peers-from-workspace-root`, `peers-suffix-max-length`)
/// through the `Resolver`'s `with_*` setters.
#[derive(Debug, Clone)]
pub struct PeerContextOptions {
    /// When true, run the cross-subtree peer-variant collapse pass
    /// after every iteration of the fixed-point loop. Matches pnpm's
    /// default.
    pub dedupe_peer_dependents: bool,
    /// When true, emit suffixes as `(version)` instead of
    /// `(name@version)`. Affects both the package key, the reference
    /// tails stored in `dependencies`, and the cycle-break form of
    /// `contains_canonical_back_ref`.
    pub dedupe_peers: bool,
    /// When true, unresolved peers can be satisfied by a dep declared
    /// at the root importer (`"."`) even if no ancestor scope carries
    /// the peer. Runs between own-deps and graph-wide scan in the
    /// peer-context visitor — see `visit_peer_context` in this
    /// module for the owning implementation (intentionally crate-
    /// private; the public API here is the option flag itself).
    pub resolve_from_workspace_root: bool,
    /// Byte cap on the peer-ID suffix body after which the entire
    /// suffix is replaced by a parenthesized short hash `(<short-hash>)`
    /// (pnpm's `createPeerDepGraphHash`). pnpm's default is 1000.
    pub peers_suffix_max_length: usize,
    /// Workspace member name → importer path (relative to the workspace
    /// root). A member a `workspace:` dependency resolved to has no
    /// `packages:` entry, so without this a registry package peering on
    /// it could only record the peer in its suffix and never wire it. With
    /// it, the peer pass adds a `LocalSource::Link` package for the member
    /// and the consumer links to it, as it already does for `link:`.
    pub workspace_links: BTreeMap<String, String>,
}

impl Default for PeerContextOptions {
    fn default() -> Self {
        Self {
            dedupe_peer_dependents: true,
            dedupe_peers: false,
            resolve_from_workspace_root: true,
            peers_suffix_max_length: 1000,
            workspace_links: BTreeMap::new(),
        }
    }
}

/// Compute peer-context suffixes over an already-resolved graph.
///
/// Takes a *canonical* graph — one `LockedPackage` per `(name,
/// version)` with `peer_dependencies` populated — and produces a
/// *contextualized* graph whose keys and transitive references carry
/// `(peer@ver)` suffixes when packages resolve peers differently in
/// different subtrees. Drives the sibling-symlink wiring in
/// `aube-linker` for peers, so every fetch/materialize site sees a
/// per-context identity for any package whose peers disambiguate.
///
/// Public so lockfile-driven installs can run the pass over graphs
/// parsed from npm/yarn/bun lockfiles (which emit canonical form —
/// no peer suffixes — and would otherwise leave peer-dependent
/// packages without their peers as `.aube/<pkg>/node_modules/<peer>`
/// siblings). Fresh resolves call it internally from
/// `Resolver::resolve`.
pub fn apply_peer_contexts(
    canonical: LockfileGraph,
    options: &PeerContextOptions,
) -> Result<LockfileGraph, crate::Error> {
    const MIN_ITERATIONS: usize = 16;
    const MAX_ITERATIONS: usize = 256;
    // Each pass can propagate one more nested peer suffix through a chain.
    // Allow one pass per peer-bearing package plus a final unchanged pass to
    // confirm convergence. Keep the legacy 16-pass floor for small cyclic
    // graphs, while retaining a hard ceiling for adversarial input.
    let peer_package_count = canonical
        .packages
        .values()
        .filter(|pkg| !pkg.peer_dependencies.is_empty())
        .count();
    let iteration_limit = peer_package_count
        .saturating_add(1)
        .clamp(MIN_ITERATIONS, MAX_ITERATIONS);
    let mut current = canonical;
    add_workspace_link_packages(&mut current, &options.workspace_links);
    let mut converged = false;
    // Hash both keys and dependency tails. A peer-context iteration can
    // rewrite a dependency value to point at an existing key without
    // adding a new key, so a key-only convergence test ships partially
    // rewritten tails. Linker reads tails directly to locate sibling
    // symlink targets, stale tails produce broken `node_modules`.
    let graph_hash = |g: &LockfileGraph| -> u64 {
        let total_deps: usize = g.packages.values().map(|p| p.dependencies.len()).sum();
        let mut tokens: Vec<&str> = Vec::with_capacity(g.packages.len() * 3 + total_deps * 2);
        for (k, pkg) in &g.packages {
            tokens.push(k.as_str());
            tokens.push("\x1f");
            for (name, tail) in &pkg.dependencies {
                tokens.push(name.as_str());
                tokens.push(tail.as_str());
            }
            tokens.push("\x1e");
        }
        aube_util::hash::ordered_seq_hash(tokens.iter().copied())
    };
    // Carry the post-iteration hash forward as the next iteration's
    // pre-hash. Saves one full graph walk per iteration (each `graph_hash`
    // allocates a Vec<&str> sized
    // to `pkgs * 3 + deps * 2` tokens — ~25k entries on a 1000-pkg
    // graph). One hash per iter instead of two.
    let mut before = graph_hash(&current);
    // `dedupe-peer-dependents` collapses variants onto the smallest key,
    // and hashed keys (`peersSuffixMaxLength`) are renamed whenever a
    // tail they embed changes. On dense peer webs the two can undo each
    // other forever, so a graph seen twice means the dedupe is
    // ping-ponging. Stop deduping and let the plain contextualization
    // settle; an undeduped graph is valid, just less compact.
    let mut dedupe = options.dedupe_peer_dependents;
    let mut seen_hashes: FxHashSet<u64> = FxHashSet::default();
    // Remembers what each `(<short-hash>)` suffix stands for so the
    // cycle breaker can still see through it on later iterations.
    let mut hashed_suffixes = HashedSuffixes::default();
    for i in 0..iteration_limit {
        let after_once = apply_peer_contexts_once(current, options, &mut hashed_suffixes);
        let next = if dedupe {
            dedupe_peer_variants(after_once)
        } else {
            after_once
        };
        let after = graph_hash(&next);
        if before == after {
            tracing::debug!("peer-context pass converged after {i} iteration(s)");
            current = next;
            converged = true;
            break;
        }
        if dedupe && !seen_hashes.insert(after) {
            tracing::debug!(
                "peer-context variant dedupe oscillated at iteration {i}; continuing without it"
            );
            dedupe = false;
        }
        current = next;
        before = after;
    }
    if !converged {
        // Iteration cap hit. Returning the partial graph would ship
        // broken node_modules. Now fatal.
        tracing::error!(
            code = aube_codes::errors::ERR_AUBE_PEER_CONTEXT_NOT_CONVERGED,
            max_iterations = iteration_limit,
            "peer-context hit iteration limit={iteration_limit} without convergence"
        );
        return Err(crate::Error::PeerContextDivergence(iteration_limit));
    }
    // Propagate each package's peer-suffix segments up through its
    // non-peer-declaring ancestors so a parent that pulls in a peer-
    // bearing descendant carries the same `(peer@version)` suffix on
    // its own dep_path. Matches pnpm's lockfile shape — pnpm 9 emits
    // every peer-bearing package's resolved peer set on every
    // ancestor in the chain (importer rows included), even when the
    // ancestor itself doesn't declare those peers. Without the
    // propagation aube would tag the suffix only on the package that
    // declares peers, which differs from pnpm-lock.yaml in the
    // `importers:` section any time a non-peer-declaring middle node
    // sits between an importer and its peer-bearing descendant.
    //
    // Runs after the fixed-point loop converges so all self-suffixes
    // are stable, and before `dedupe_peer_suffixes` so the latter's
    // `(name@version)` → `(version)` collapse acts on the propagated
    // form too.
    let current = propagate_peer_suffixes_to_ancestors(current, options);
    // `dedupe-peers=true` rewrites the parenthesized peer suffix to
    // drop the `name@` prefix. Done as a post-pass rather than inline
    // so cycle detection during the fixed-point loop keeps the full
    // `name@version` form (otherwise unrelated same-version packages
    // would false-positive as back-references).
    let result = if options.dedupe_peers {
        dedupe_peer_suffixes(current)
    } else {
        current
    };
    Ok(result)
}

/// pnpm's `dedupe-peer-dependents` also folds a variant's *optional*
/// peers together with those of every other variant of the same package
/// that does not disagree with it: a variant resolved with `jiti` and one
/// resolved with `yaml` both end up as `(jiti@…)(yaml@…)`. Required peers
/// already converge through the graph-wide scan, so only optional peers
/// need this. Each variant, in key order, takes the optional peers it
/// declares but lacks from every other variant whose already-resolved
/// peers all match its own (variants with more resolved dependencies
/// first). The next fixed-point pass reads the added
/// entries back through `pkg.dependencies` and renames the key.
fn absorb_compatible_optional_peers(graph: &mut LockfileGraph, keys: &[String]) {
    let original: BTreeMap<&String, BTreeMap<String, String>> = keys
        .iter()
        .map(|k| (k, graph.packages[k].dependencies.clone()))
        .collect();
    for key in keys {
        let mut absorbed: Vec<(String, String)> = Vec::new();
        let mut current = graph.packages[key].dependencies.clone();
        let optional_peers: Vec<String> = graph.packages[key]
            .peer_dependencies_meta
            .iter()
            .filter(|(name, meta)| {
                meta.optional && graph.packages[key].peer_dependencies.contains_key(*name)
            })
            .map(|(name, _)| name.clone())
            .collect();
        if optional_peers.is_empty() {
            continue;
        }
        let mut others: Vec<&String> = keys.iter().filter(|k| *k != key).collect();
        // Richer variants first: `(jiti@2)(yaml@2)` outranks `(jiti@1)`.
        others.sort_by_key(|k| std::cmp::Reverse(original[*k].len()));
        for other_key in others {
            let other = &graph.packages[other_key];
            let other_deps = &original[other_key];
            let peer_names = || {
                graph.packages[key]
                    .peer_dependencies
                    .keys()
                    .chain(other.peer_dependencies.keys())
            };
            let conflicts = peer_names().any(|name| {
                matches!(
                    (current.get(name), other_deps.get(name)),
                    (Some(a), Some(b)) if canonical_tail(a) != canonical_tail(b)
                )
            });
            if conflicts {
                continue;
            }
            for name in &optional_peers {
                if current.contains_key(name) {
                    continue;
                }
                if let Some(tail) = other_deps.get(name) {
                    current.insert(name.clone(), tail.clone());
                    absorbed.push((name.clone(), tail.clone()));
                }
            }
        }
        if let Some(pkg) = graph.packages.get_mut(key) {
            pkg.optional_dependencies.extend(absorbed.iter().cloned());
            pkg.dependencies.extend(absorbed);
        }
    }
}

/// Cross-subtree peer-variant dedupe. When `dedupe-peer-dependents` is
/// on, packages that landed at different contextualized dep_paths but
/// resolved every declared peer to the *same* version (ignoring the
/// nested peer suffix on each peer tail) collapse into a single
/// canonical variant — chosen as the lexicographically smallest key in
/// the equivalence class. References in every surviving
/// `LockedPackage.dependencies` map and every `importers[*]` direct
/// dep get rewritten through the old→canonical map, and the
/// non-canonical entries are dropped from `packages`.
///
/// Packages whose `peer_dependencies` map is empty — i.e. the canonical
/// base already has only one variant — are skipped.
pub(crate) fn dedupe_peer_variants(mut graph: LockfileGraph) -> LockfileGraph {
    let canonical_base = |key: &str| -> String { canonical_tail(key).to_string() };
    // Only the peer-bearing part of the resolved peer tail is
    // comparable across subtrees — the nested suffix could differ even
    // for peer-equivalent variants on mid-iterations of the outer
    // fixed-point loop.
    let peer_base = |tail: &str| -> String { canonical_tail(tail).to_string() };

    // Group dep_paths by their peer-free base name.
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in graph.packages.keys() {
        groups
            .entry(canonical_base(key))
            .or_default()
            .push(key.clone());
    }

    let mut rewrite: BTreeMap<String, String> = BTreeMap::new();
    for (_base, mut keys) in groups {
        if keys.len() < 2 {
            continue;
        }
        // Deterministic order for canonical selection + stable hashing.
        keys.sort();
        absorb_compatible_optional_peers(&mut graph, &keys);
        // Union-find over equivalence classes. Two variants are
        // equivalent when each declared peer name resolves to the same
        // peer base in both (or is missing from both).
        let mut parent: Vec<usize> = (0..keys.len()).collect();
        fn find(parent: &mut [usize], i: usize) -> usize {
            if parent[i] == i {
                i
            } else {
                let r = find(parent, parent[i]);
                parent[i] = r;
                r
            }
        }
        for i in 0..keys.len() {
            for j in (i + 1)..keys.len() {
                let pa = &graph.packages[&keys[i]];
                let pb = &graph.packages[&keys[j]];
                // Same canonical version is required — packages with
                // different versions but the same name would share no
                // canonical_base only if the name-without-version
                // collided, which doesn't happen (version is in the
                // base). Still, belt-and-suspenders.
                if pa.version != pb.version {
                    continue;
                }
                let peer_names: BTreeSet<&String> = pa
                    .peer_dependencies
                    .keys()
                    .chain(pb.peer_dependencies.keys())
                    .collect();
                let equivalent = peer_names.iter().all(|name| {
                    match (
                        pa.dependencies.get(name.as_str()),
                        pb.dependencies.get(name.as_str()),
                    ) {
                        (Some(va), Some(vb)) => peer_base(va) == peer_base(vb),
                        (None, None) => true,
                        _ => false,
                    }
                });
                if equivalent {
                    let ri = find(&mut parent, i);
                    let rj = find(&mut parent, j);
                    if ri != rj {
                        parent[ri] = rj;
                    }
                }
            }
        }
        // Build class → canonical (smallest key) mapping. Using
        // index-based iteration here because `find` takes a mutable
        // reference into `parent`, so holding an immutable borrow
        // from `keys.iter()` at the same time would double-borrow.
        #[allow(clippy::needless_range_loop)]
        {
            let mut class_rep: BTreeMap<usize, String> = BTreeMap::new();
            for i in 0..keys.len() {
                let root = find(&mut parent, i);
                class_rep
                    .entry(root)
                    .and_modify(|cur| {
                        if keys[i] < *cur {
                            *cur = keys[i].clone();
                        }
                    })
                    .or_insert_with(|| keys[i].clone());
            }
            for i in 0..keys.len() {
                let root = find(&mut parent, i);
                let canonical = class_rep[&root].clone();
                if keys[i] != canonical {
                    rewrite.insert(keys[i].clone(), canonical);
                }
            }
        }
    }

    if rewrite.is_empty() {
        return graph;
    }

    // Rewrite package dependency tails and keep only canonicals.
    let LockfileGraph {
        importers,
        packages,
        settings,
        overrides,
        package_extensions_checksum,
        pnpmfile_checksum,
        ignored_optional_dependencies,
        times,
        skipped_optional_dependencies,
        catalogs,
        bun_config_version,
        patched_dependencies,
        trusted_dependencies,
        runtimes,
        extra_fields,
        workspace_extra_fields,
    } = graph;

    let mut new_packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for (key, mut pkg) in packages {
        if rewrite.contains_key(&key) {
            continue;
        }
        for (dep_name, dep_tail) in pkg.dependencies.iter_mut() {
            let dep_key = format!("{dep_name}@{dep_tail}");
            if let Some(canonical) = rewrite.get(&dep_key) {
                let new_tail = canonical
                    .strip_prefix(&format!("{dep_name}@"))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| canonical.clone());
                *dep_tail = new_tail;
            }
        }
        new_packages.insert(key, pkg);
    }

    let mut new_importers: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
    for (importer_path, deps) in importers {
        let mut new_deps = Vec::with_capacity(deps.len());
        for mut dep in deps {
            if let Some(canonical) = rewrite.get(&dep.dep_path) {
                dep.dep_path = canonical.clone();
            }
            new_deps.push(dep);
        }
        new_importers.insert(importer_path, new_deps);
    }

    LockfileGraph {
        importers: new_importers,
        packages: new_packages,
        settings,
        overrides,
        package_extensions_checksum,
        pnpmfile_checksum,
        ignored_optional_dependencies,
        times,
        skipped_optional_dependencies,
        catalogs,
        bun_config_version,
        patched_dependencies,
        trusted_dependencies,
        runtimes,
        extra_fields,
        workspace_extra_fields,
    }
}

/// Single pass of the peer-context computation. See `apply_peer_contexts`
/// for the wrapping fixed-point loop.
///
/// Algorithm per visited package P, reached at some point in a DFS from an
/// importer with `ancestor_scope: name -> peer provider`:
///
///  1. For each peer name declared by P, look it up in `ancestor_scope`
///     (nearest-ancestor-wins, since the scope is rebuilt per recursion).
///     If missing, fall back to P's own entry in `dependencies` — the BFS
///     enqueue auto-installed it as a transitive, matching pnpm's
///     `auto-install-peers=true` default.
///  2. Sort the (peer_name, resolution) pairs and serialize as
///     `(n1@v1)(n2@v2)…` for the suffix.
///  3. Produce a contextualized dep_path `name@version{suffix}`. If that
///     key is already in `out_packages` (or currently on the DFS stack via
///     `visiting`), short-circuit — we've already emitted this variant.
///  4. Build a new scope for P's children by merging the ancestor scope
///     with P's own `dependencies` and the resolved peer map. Recurse.
///  5. Emit the contextualized LockedPackage.
///
/// Cycles: protected by `visiting` — if a package is re-entered via a
/// dependency cycle, we return the already-computed dep_path without
/// recursing again. The peer context is fixed at first visit; any cycle
/// traversal uses whatever context was live at that first visit.
fn apply_peer_contexts_once(
    canonical: LockfileGraph,
    options: &PeerContextOptions,
    hashed_suffixes: &mut HashedSuffixes,
) -> LockfileGraph {
    let mut out_packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    let mut new_importers: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();

    // Name-indexed view of the canonical graph, shared across
    // every `visit_peer_context` call in this pass. Peer-resolution
    // scan-by-name is the resolver's hottest inner loop. Without
    // this, each peer runs `O(|graph|)` per package per fixed-point
    // iter. Prebuilt index drops the scan to O(1) average.
    //
    // Pre-size to the package count: most graphs have one entry per
    // name and only a handful of multi-version names, so capacity
    // headroom is small and the upper bound saves 8+ rehashes on
    // medium graphs (default 16 → 2048 covers ~1200 pkgs).
    let mut name_index: FxHashMap<&str, Vec<&LockedPackage>> =
        FxHashMap::with_capacity_and_hasher(canonical.packages.len(), Default::default());
    for pkg in canonical.packages.values() {
        name_index.entry(pkg.name.as_str()).or_default().push(pkg);
    }

    let independent_packages = IndependentPackages::new(&canonical);
    let cyclic_peer_identities = cyclic_peer_identities(&canonical);

    // Root-importer scope used by `resolve-peers-from-workspace-root`.
    // Computed once from the canonical input so it reflects the
    // contextualized state of every root dep on fixed-point iterations
    // 2+ — same logic as per-importer `importer_scope` below.
    let root_scope: FxHashMap<String, PeerProvider> = canonical
        .importers
        .get(".")
        .map(|deps| scope_map_from_deps(&canonical, &options.workspace_links, deps))
        .unwrap_or_default();

    for (importer_path, direct_deps) in &canonical.importers {
        // An importer's own direct deps are in scope for its children's
        // peer resolution — this is how pnpm's "auto-install at the root"
        // path gets peer links that point at root-level packages.
        //
        // Use the *full contextualized tail* off each DirectDep rather
        // than the package's plain version. On Pass 1 of the fixed-point
        // loop the tail is canonical and equal to `p.version`; on Pass 2+
        // it's already contextualized, and passing the plain version
        // would make descendants look up keys that don't exist in the
        // (now-nested) graph.
        let importer_scope = scope_map_from_deps(&canonical, &options.workspace_links, direct_deps);

        let mut new_deps = Vec::with_capacity(direct_deps.len());
        for dep in direct_deps {
            // `visiting` is the DFS stack guard for this particular descent
            // — reset per direct dep so we don't incorrectly flag a package
            // as a cycle when it's reached again from a sibling subtree.
            // The shared `out_packages` still dedupes across siblings since
            // the second visit hits the `contains_key` short-circuit below.
            //
            // Invariant (see `visit_peer_context` for the detailed handling):
            // a dep_path returned from the cycle-break branch may not yet
            // be present in `out_packages` at the moment of return, because
            // the package is still being assembled up the call stack. The
            // parent that records the returned tail will complete its own
            // insertion before the recursion unwinds, so by the time
            // anything reads the graph, every referenced dep_path exists.
            let mut visiting: FxHashSet<String> = FxHashSet::default();
            let new_dep_path = visit_peer_context(
                &dep.dep_path,
                &canonical,
                &name_index,
                &independent_packages,
                &PeerScope::Importer(&importer_scope),
                &root_scope,
                &mut out_packages,
                &mut visiting,
                options,
                hashed_suffixes,
                &cyclic_peer_identities,
            )
            .unwrap_or_else(|| dep.dep_path.clone());
            new_deps.push(DirectDep {
                name: dep.name.clone(),
                dep_path: new_dep_path,
                dep_type: dep.dep_type,
                specifier: dep.specifier.clone(),
            });
        }
        new_importers.insert(importer_path.clone(), new_deps);
    }

    // Any canonical package that was never reached by the DFS (orphaned
    // from every importer) is dropped — that matches the filter_deps
    // semantics and avoids emitting dead entries into the lockfile.

    LockfileGraph {
        importers: new_importers,
        packages: out_packages,
        // The post-pass is pure — settings + overrides carry through
        // from the input graph untouched.
        settings: canonical.settings,
        overrides: canonical.overrides,
        package_extensions_checksum: canonical.package_extensions_checksum,
        pnpmfile_checksum: canonical.pnpmfile_checksum,
        ignored_optional_dependencies: canonical.ignored_optional_dependencies,
        runtimes: canonical.runtimes,
        times: canonical.times,
        skipped_optional_dependencies: canonical.skipped_optional_dependencies,
        catalogs: canonical.catalogs,
        bun_config_version: canonical.bun_config_version,
        patched_dependencies: canonical.patched_dependencies,
        trusted_dependencies: canonical.trusted_dependencies,
        extra_fields: canonical.extra_fields,
        workspace_extra_fields: canonical.workspace_extra_fields,
    }
}

/// DFS helper for `apply_peer_contexts`. Returns the peer-contextualized
/// dep_path of the visited package, or `None` if the canonical package is
/// missing (shouldn't happen in practice but we degrade gracefully).
/// Does `value` contain a peer-suffix reference to `canonical` as a
/// proper name@version boundary (i.e. preceded by `(` and followed by
/// `(` / `)` / end-of-string)? Used by the peer-context pass to detect
/// when a nested tail loops back to the current package so it can
/// short-circuit the chain instead of growing the suffix forever.
/// Everything before the first `(` — i.e. the canonical `name@version`
/// part of a dep-path with the peer-context suffix stripped. Returns
/// the original string when no `(` is present. Borrowed; callers that
/// need owned bump with `.to_string()`.
fn canonical_tail(s: &str) -> &str {
    s.split('(').next().unwrap_or(s)
}

/// A peer provider's graph target and semver identity.
///
/// Those are normally the same tail. For linked directories, the target
/// remains the content-addressed local dep path while peer matching and
/// suffixes use the target manifest's version. Tarball, git, and exec
/// providers keep that dep path in suffixes and match on the manifest
/// version.
#[derive(Debug, Clone)]
struct PeerProvider {
    /// Tail used to find and link the package in the graph.
    target_tail: String,
    /// Registry name used in the consumer's peer suffix; differs from the
    /// alias a package is installed under.
    context_name: String,
    /// Tail used for the consumer's peer suffix, and for semver checks
    /// unless `local_version` is set.
    context_tail: String,
    /// Manifest version of a local or URL provider, for semver checks.
    local_version: Option<String>,
}

/// The peer providers visible to a package during the peer-context walk:
/// its importer's direct deps, overlaid by each ancestor's own
/// dependencies and resolved peers, nearest first.
///
/// Each level borrows its package's data instead of copying the whole
/// scope into a fresh map, which made the walk quadratic in tree depth
/// (every visited package cloned and then dropped every ancestor's
/// entries).
enum PeerScope<'s> {
    Importer(&'s FxHashMap<String, PeerProvider>),
    Package {
        /// The package's resolved peers, sorted by name. They take
        /// precedence over its dependencies of the same name.
        peers: &'s [(String, PeerProvider)],
        dependencies: &'s BTreeMap<String, String>,
        parent: &'s PeerScope<'s>,
    },
}

impl PeerScope<'_> {
    fn get(&self, graph: &LockfileGraph, name: &str) -> Option<PeerProvider> {
        let mut scope = self;
        loop {
            match scope {
                PeerScope::Importer(map) => return map.get(name).cloned(),
                PeerScope::Package {
                    peers,
                    dependencies,
                    parent,
                } => {
                    if let Ok(i) = peers.binary_search_by(|(n, _)| n.as_str().cmp(name)) {
                        return Some(peers[i].1.clone());
                    }
                    if let Some(tail) = dependencies.get(name) {
                        return Some(peer_provider(graph, name, tail));
                    }
                    scope = parent;
                }
            }
        }
    }
}

/// Add a `LocalSource::Link` package for each workspace member a direct
/// dependency resolved to without a `packages:` entry, keyed like the
/// `link:` dependency on the same directory. The importer keeps its own
/// `name@version` entry; only peer wiring points at the link package.
fn add_workspace_link_packages(graph: &mut LockfileGraph, links: &BTreeMap<String, String>) {
    if links.is_empty() {
        return;
    }
    let mut added = Vec::new();
    for dep in graph.importers.values().flatten() {
        let Some(path) = links.get(&dep.name) else {
            continue;
        };
        if graph.packages.contains_key(&dep.dep_path) {
            continue;
        }
        let local = LocalSource::Link(path.into());
        let dep_path = local.dep_path(&dep.name);
        let version = dep
            .dep_path
            .strip_prefix(&format!("{}@", dep.name))
            .unwrap_or("0.0.0");
        added.push(LockedPackage {
            name: dep.name.clone(),
            version: version.to_string(),
            dep_path,
            local_source: Some(local),
            ..Default::default()
        });
    }
    for pkg in added {
        graph.packages.entry(pkg.dep_path.clone()).or_insert(pkg);
    }
}

/// The provider for a workspace member with no `packages:` entry: wired
/// through its link package, while the suffix keeps the member's version.
fn workspace_link_provider(
    graph: &LockfileGraph,
    links: &BTreeMap<String, String>,
    name: &str,
    version: &str,
) -> Option<PeerProvider> {
    let local = LocalSource::Link(links.get(name)?.into());
    let dep_path = local.dep_path(name);
    let target_tail = dep_path.strip_prefix(&format!("{name}@"))?.to_string();
    graph
        .packages
        .contains_key(&dep_path)
        .then(|| PeerProvider {
            target_tail,
            context_name: name.to_string(),
            context_tail: version.to_string(),
            local_version: None,
        })
}

/// The part of `dep_path` after `name@`, if `dep_path` starts with it.
fn dep_path_tail<'a>(dep_path: &'a str, name: &str) -> Option<&'a str> {
    dep_path.strip_prefix(name)?.strip_prefix('@')
}

fn peer_provider(graph: &LockfileGraph, name: &str, target_tail: &str) -> PeerProvider {
    let package =
        aube_lockfile::resolve_dep_edge(name, target_tail, |key| graph.packages.contains_key(key))
            .and_then(|key| graph.packages.get(&key));
    let context_tail = package
        .filter(|pkg| {
            matches!(
                pkg.local_source,
                Some(LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_))
            )
        })
        .map(|pkg| pkg.version.clone())
        .unwrap_or_else(|| target_tail.to_string());
    PeerProvider {
        target_tail: target_tail.to_string(),
        context_name: package
            .map_or(name, LockedPackage::registry_name)
            .to_string(),
        context_tail,
        local_version: package
            .filter(|pkg| pkg.local_source.is_some())
            .and_then(known_local_version)
            .map(str::to_string),
    }
}

/// Build a `name → provider` map from a direct-dependency slice.
///
/// Used for the workspace root and for each importer's own scope inside
/// `apply_peer_contexts_once`.
fn scope_map_from_deps(
    graph: &LockfileGraph,
    links: &BTreeMap<String, String>,
    deps: &[DirectDep],
) -> FxHashMap<String, PeerProvider> {
    let mut out = FxHashMap::with_capacity_and_hasher(deps.len(), Default::default());
    for d in deps {
        let prefix_len = d.name.len() + 1;
        let tail = if d.dep_path.len() > prefix_len
            && d.dep_path.as_bytes().get(d.name.len()) == Some(&b'@')
            && d.dep_path.as_bytes().starts_with(d.name.as_bytes())
        {
            d.dep_path[prefix_len..].to_string()
        } else {
            d.dep_path.clone()
        };
        let provider = if graph.packages.contains_key(&d.dep_path) {
            None
        } else {
            workspace_link_provider(graph, links, &d.name, &tail)
        };
        out.insert(
            d.name.clone(),
            provider.unwrap_or_else(|| peer_provider(graph, &d.name, &tail)),
        );
    }
    out
}

/// True when `s` is a single hashed peer suffix `(<32 lowercase hex>)`
/// as emitted by [`effective_peer_suffix`] once a suffix exceeds
/// `peersSuffixMaxLength`. The hashed form discards the textual peer
/// set, so the propagation pass recognizes such keys and leaves them
/// untouched (their per-peer contribution can't be recovered). A real
/// peer segment always contains `@`, so the all-hex check can't
/// false-positive on a `(name@version)` group.
pub(crate) fn is_hashed_peer_suffix(s: &str) -> bool {
    let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else {
        return false;
    };
    inner.len() == 32
        && inner
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// pnpm's `createShortHash`: the lowercase SHA-256 hex digest of
/// `input`, truncated to its first 32 characters (16 bytes).
fn short_peer_hash(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Final peer-context tail for an already-built `(name@version)…`
/// `suffix`, mirroring pnpm's `createPeerDepGraphHash`. pnpm derives
/// `dirName` by joining the sorted peer ids with `)(` — i.e. the suffix
/// without its outer parens — hashes it with `createShortHash` when it
/// exceeds `peersSuffixMaxLength`, and always re-wraps the result in a
/// single `(...)`. Keeping that shape means a capped suffix aube writes
/// into `pnpm-lock.yaml` is `(<short-hash>)` — byte-compatible with
/// pnpm — never a bare `_<hex>` marker.
pub(crate) fn effective_peer_suffix(suffix: &str, max_length: usize) -> String {
    // `dir_name` == pnpm's `dirName`: the suffix without the outer `(`
    // and `)` that wrap the first and last peer segment. `suffix` is
    // always a concatenation of `(…)` groups here, so stripping one
    // byte off each end is safe; an empty suffix degrades to empty.
    let dir_name = suffix
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(suffix);
    if dir_name.len() > max_length {
        format!("({})", short_peer_hash(dir_name))
    } else {
        suffix.to_string()
    }
}

pub(crate) fn contains_canonical_back_ref(value: &str, canonical: &str) -> bool {
    let bytes = value.as_bytes();
    let target = canonical.as_bytes();
    if target.is_empty() || target.len() > bytes.len() {
        return false;
    }
    let mut i = 0;
    while i + target.len() <= bytes.len() {
        if &bytes[i..i + target.len()] == target {
            let before = if i == 0 { b'\0' } else { bytes[i - 1] };
            let after = bytes.get(i + target.len()).copied().unwrap_or(b'\0');
            let before_ok = before == b'(';
            let after_ok = after == b'(' || after == b')' || after == b'\0';
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Hashed peer suffix (`(<short-hash>)`) -> the `(name@version)…` suffix
/// it was computed from.
type HashedSuffixes = FxHashMap<String, String>;

/// [`contains_canonical_back_ref`], also following `(<short-hash>)`
/// segments recorded in `hashed`. Once a suffix crosses
/// `peersSuffixMaxLength` its text is replaced by a hash, so a mutual
/// peer cycle routed through a hashed tail would otherwise never be
/// recognized and every pass would wrap the previous pass's hash in a
/// new one.
fn refers_back_through_hashes(value: &str, canonical: &str, hashed: &HashedSuffixes) -> bool {
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    let mut pending = vec![value];
    while let Some(text) = pending.pop() {
        if contains_canonical_back_ref(text, canonical) {
            return true;
        }
        if hashed.is_empty() {
            continue;
        }
        for (open, _) in text.match_indices('(') {
            // `(` + 32 hex digits + `)`
            let Some(segment) = text.get(open..open + 34) else {
                continue;
            };
            if let Some((key, expanded)) = hashed.get_key_value(segment)
                && seen.insert(key.as_str())
            {
                pending.push(expanded);
            }
        }
    }
    false
}

/// Split a dep_path tail's peer suffix into outer-level paren segments
/// (each ending in a balanced `)`). Returns each segment with its parens
/// included — `react-dom@18.2.0(react@18.2.0)(scheduler@1.0.0)` yields
/// `["(react@18.2.0)", "(scheduler@1.0.0)"]`; nested forms like
/// `consumer@1.0.0(react-dom@18.2.0(react@18.2.0))` yield the single
/// segment `["(react-dom@18.2.0(react@18.2.0))"]` with the inner
/// `(react@18.2.0)` preserved verbatim inside it.
///
/// Used by `propagate_peer_suffixes_to_ancestors` to lift a child's
/// peer segments onto its non-peer-declaring ancestors.
fn outer_paren_segments(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut segments = Vec::new();
    let mut i = 0;
    // Skip canonical `name@version` head — anything up to the first `(`.
    while i < bytes.len() && bytes[i] != b'(' {
        i += 1;
    }
    while i < bytes.len() {
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let start = i;
        let mut depth: i32 = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        segments.push(&s[start..i]);
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            // Unbalanced — bail out of further segmenting. Shouldn't
            // happen on output of `apply_peer_contexts_once`, where every
            // suffix segment is balanced by construction.
            break;
        }
    }
    segments
}

/// Extract the peer name from a paren segment like `(@scope/name@1.2.3)`
/// or `(name@1.2.3(nested@9.9.9))`. The peer name is everything between
/// the opening `(` and the LAST `@` that occurs before any nested `(`.
/// Scoped packages contain two `@`s (`@scope/name@version`) and we want
/// the rightmost outer one.
///
/// Returns `None` if the segment doesn't start with `(` or has no
/// usable `@` separator.
fn peer_name_from_segment(seg: &str) -> Option<&str> {
    let inner = seg.strip_prefix('(')?;
    // Scan for the last `@` that occurs before any `(` (the version-or-
    // nested boundary). For a flat segment `name@version` everything
    // between `(` and the last `@` is the name; for a nested segment
    // `name@version(inner)` the last `@` BEFORE the first inner `(` is
    // the boundary. We search up to the first `(` (or end-of-string).
    let scan_end = inner.find('(').unwrap_or(inner.len());
    let head = &inner[..scan_end];
    head.rfind('@').map(|idx| &head[..idx])
}

/// Point each `(key)` group in `suffix` at the key's final form. A group
/// `replace` names is swapped for its replacement as a whole, and a group it
/// says to keep is copied as is, nested groups included, so a replacement is
/// never rewritten a second time. Any other group is scanned for nested keys.
fn rewrite_nested_keys<'a>(suffix: &str, replace: impl Fn(&str) -> NestedKey<'a>) -> String {
    let bytes = suffix.as_bytes();
    let mut close = vec![None; bytes.len()];
    let mut open = Vec::new();
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' => open.push(i),
            b')' => {
                if let Some(start) = open.pop() {
                    close[start] = Some(i);
                }
            }
            _ => {}
        }
    }
    let mut out = String::with_capacity(suffix.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let Some(end) = close[i] else {
            i += 1;
            continue;
        };
        let replacement = match replace(&suffix[i + 1..end]) {
            NestedKey::Scan => {
                i += 1;
                continue;
            }
            NestedKey::Keep => None,
            NestedKey::Replace(new) => Some(new),
        };
        if let Some(new) = replacement {
            out.push_str(&suffix[copied..i]);
            out.push('(');
            out.push_str(new);
            out.push(')');
            copied = end + 1;
        }
        i = end + 1;
    }
    out.push_str(&suffix[copied..]);
    out
}

enum NestedKey<'a> {
    /// Not a key with a known final form: look for keys inside it.
    Scan,
    /// Leave the group, and everything nested in it, as it is.
    Keep,
    /// Write this key in place of the group.
    Replace(&'a str),
}

/// For each of `keys`, the id of the cycle it sits on when keys embed each
/// other in a cycle through their propagated suffixes, and `None` otherwise.
/// A key embeds another when the other key appears as a `(key)` group,
/// at any depth, in the suffix `cumulative` gives it.
fn embedded_key_cycles(
    keys: &[String],
    cumulative: &BTreeMap<String, BTreeMap<String, String>>,
) -> Vec<Option<usize>> {
    let index_of: FxHashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| (key.as_str(), i))
        .collect();
    let edges: Vec<Vec<usize>> = keys
        .iter()
        .map(|key| {
            let mut embedded = Vec::new();
            for segment in cumulative.get(key).into_iter().flat_map(|s| s.values()) {
                let mut open = Vec::new();
                for (i, byte) in segment.bytes().enumerate() {
                    match byte {
                        b'(' => open.push(i),
                        b')' => {
                            if let Some(start) = open.pop()
                                && let Some(&target) = index_of.get(&segment[start + 1..i])
                            {
                                embedded.push(target);
                            }
                        }
                        _ => {}
                    }
                }
            }
            embedded.sort_unstable();
            embedded.dedup();
            embedded
        })
        .collect();
    cyclic_components(&edges)
}

/// Walk the resolved graph from each node and accumulate the union of
/// peer-suffix segments contributed by self + every reachable
/// descendant, then rewrite each node's dep_path to embed that union.
///
/// Why: pnpm's lockfile shape tags non-peer-declaring intermediaries
/// with the same `(peer@version)` suffix their peer-declaring
/// descendants produced — so a parent that pulls in a peer-bearing
/// child carries the resolved peer set on its own dep_path. aube's
/// `apply_peer_contexts_once` only emits the suffix on the package
/// that *declares* the peer; without this post-pass an importer row
/// for `parent → leaf(peer)` would render `parent: 1.0.0` (no
/// suffix) where pnpm renders `parent: 1.0.0(peer@v)`.
///
/// A package that declares its own peers still absorbs the peers its
/// descendants resolved from above it (pnpm 11): e.g.
/// `@testing-library/react@14.0.0(@types/react@…)(react@…)(react-dom@…)`
/// carries `@types/react`, which only its child `@types/react-dom` needs.
///
/// Algorithm:
///  1. Build a forward dep map: `pkg_key → [child_key]` from each
///     LockedPackage's `dependencies`.
///  2. Memoized DFS. For each node, compute
///     `cumulative_segments = outer_paren_segments(node.key)` and union
///     in `⋃ cumulative(child)`.
///  3. Cycles short-circuit via a `visiting` guard — cycle members
///     can't add new peers from each other beyond what reaches them
///     through non-cycle paths, so returning the empty set on
///     re-entry is safe (the non-cycle entry path computes the full
///     set).
///  4. Dedupe by peer name. Suppressed names: every peer name reachable
///     transitively in self-segments (so `(helper@1(core@1))` covers
///     `core` and a flat `(core@1)` from descendants is dropped) plus
///     the package's own canonical name (mutual-peer cycle break).
///  5. Build a rewrite map `old_key → new_key` and apply to package
///     keys, dep edges (each dep's stored tail), and importer
///     dep_paths.
fn propagate_peer_suffixes_to_ancestors(
    mut graph: LockfileGraph,
    options: &PeerContextOptions,
) -> LockfileGraph {
    // Names carried over from an older lockfile may no longer apply; this
    // pass re-derives the inherited peers from the current graph.
    for pkg in graph.packages.values_mut() {
        pkg.transitive_peer_dependencies.clear();
    }
    // Forward dep map. Edges that don't resolve to a present package
    // (e.g. an unresolved peer that `detect_unmet_peers` will warn
    // about) are dropped — they can't contribute cumulative peers.
    let mut forward: FxHashMap<&str, Vec<&str>> =
        FxHashMap::with_capacity_and_hasher(graph.packages.len(), Default::default());
    // Per-package set of dependency names a package supplies itself
    // (regular or optional). A peer a descendant needs is *resolved* at
    // the nearest ancestor that supplies it, so the `(peer@version)`
    // suffix must stop there — that supplier, and everything above it,
    // stays bare. pnpm leaves e.g. `tinyglobby@0.2.17` bare because it
    // lists `picomatch` in its own `dependencies` (resolving `fdir`'s
    // optional peer); only `fdir` keeps the suffix. Without this gate the
    // suffix leaks onto every ancestor up to the importer.
    let mut provides: FxHashMap<&str, BTreeSet<String>> =
        FxHashMap::with_capacity_and_hasher(graph.packages.len(), Default::default());
    // One buffer for the `name@tail` keys looked up per edge, instead of
    // allocating a key for every edge.
    let mut buf = String::new();
    let mut child_key = |name: &str, tail: &str| -> Option<&str> {
        buf.clear();
        buf.push_str(name);
        buf.push('@');
        buf.push_str(tail);
        graph
            .packages
            .get_key_value(buf.as_str())
            .map(|(key, _)| key.as_str())
    };
    for (key, pkg) in &graph.packages {
        // Edges to the package's own declared peers are mirrored deps,
        // not subtrees it owns: pnpm doesn't bubble the peer's own
        // peers through them.
        let children: Vec<&str> = pkg
            .dependencies
            .iter()
            .filter(|(n, _)| {
                !pkg.peer_dependencies.contains_key(*n)
                    && !pkg.peer_dependencies_meta.contains_key(*n)
            })
            .filter_map(|(n, t)| child_key(n, t))
            .collect();
        forward.insert(key.as_str(), children);
        // Peer suffix segments name the registry package, so an aliased
        // supplier is also recorded by its `registry-name@version`
        // identity. Matching the version keeps an unrelated provider of the
        // same registry package (another version) from being suppressed.
        let mut supplied: BTreeSet<String> = pkg
            .dependencies
            .iter()
            .chain(pkg.optional_dependencies.iter())
            .flat_map(|(name, tail)| {
                let identity = child_key(name, tail)
                    .and_then(|key| graph.packages.get(key))
                    .filter(|dep| dep.alias_of.is_some())
                    .map(|dep| format!("{}@{}", dep.registry_name(), dep.version));
                std::iter::once(name.clone()).chain(identity)
            })
            .collect();
        if pkg.alias_of.is_some() {
            supplied.insert(format!("{}@{}", pkg.registry_name(), pkg.version));
        }
        provides.insert(key.as_str(), supplied);
    }

    // Memoized DFS. `cumulative` stores the by-name segment map per
    // package key; `visiting` is the cycle-break stack.
    let mut cumulative: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut visiting: BTreeSet<String> = BTreeSet::new();

    // Fills `cumulative[key]`. A key left out of `cumulative` (a cycle
    // member reached while it is still being visited) contributes nothing.
    fn collect(
        key: &str,
        forward: &FxHashMap<&str, Vec<&str>>,
        provides: &FxHashMap<&str, BTreeSet<String>>,
        cumulative: &mut BTreeMap<String, BTreeMap<String, String>>,
        visiting: &mut BTreeSet<String>,
    ) {
        if cumulative.contains_key(key) {
            return;
        }
        if !visiting.insert(key.to_string()) {
            // Cycle: contribute nothing. Whichever cycle member is
            // first reached from outside the cycle will compute the
            // full set; the visit guard cap on the others prevents
            // infinite recursion. Edge case: a fully-isolated cycle
            // never gets a non-cycle entry, in which case all members
            // compute empty cumulatives — that's identical to their
            // canonical state, so they get no rewrite. Acceptable.
            return;
        }

        // Self-suffix segments. Each segment becomes one (name → segment)
        // entry. Nested segments like `(react-dom@18.2.0(react@18.2.0))`
        // are preserved as a single segment with the nested form intact.
        let self_segments = outer_paren_segments(key);
        let mut acc: BTreeMap<String, String> = BTreeMap::new();
        for seg in &self_segments {
            if let Some(name) = peer_name_from_segment(seg) {
                acc.entry(name.to_string())
                    .or_insert_with(|| seg.to_string());
            }
        }

        // Names suppressed when merging child contributions:
        //   1. Every peer name already listed at the top level of the
        //      self segments, so a descendant doesn't flat-list it twice.
        //      Names only nested inside another segment, like `zod` in
        //      `(ai@7(zod@4))`, are still listed flat, as pnpm does.
        //   2. The package's own canonical name — for mutual-peer
        //      cycles `a` peers on `b` and `b` peers on `a`, the
        //      descendant set lifts `(a@…)` back up onto `a` itself,
        //      which would write `a@1.0.0(a@…)(b@…)`. Self-listing
        //      isn't valid pnpm shape; suppress it.
        let canonical_name = canonical_tail(key)
            .rsplit_once('@')
            .map(|(name, _ver)| name.to_string())
            .unwrap_or_default();
        let mut suppressed: BTreeSet<String> = acc.keys().cloned().collect();
        if !canonical_name.is_empty() {
            suppressed.insert(canonical_name);
        }

        // A peer this package supplies itself is resolved here, so it must
        // neither decorate this package's dep_path nor propagate above it
        // (pnpm stops the suffix at the supplier). This is what keeps a
        // supplier like `tinyglobby` (and its non-peer ancestors) bare
        // while `fdir`, which only *declares* the peer, keeps its suffix.
        if let Some(supplied) = provides.get(key) {
            suppressed.extend(supplied.iter().cloned());
        }

        // Child contributions.
        if let Some(children) = forward.get(key) {
            for child in children {
                collect(child, forward, provides, cumulative, visiting);
                let Some(child_peers) = cumulative.get(*child) else {
                    continue;
                };
                for (name, seg) in child_peers {
                    if acc.contains_key(name) || suppressed.contains(name) {
                        continue;
                    }
                    let identity = seg
                        .strip_prefix('(')
                        .and_then(|inner| inner.split(['(', ')']).next());
                    if identity.is_some_and(|identity| suppressed.contains(identity)) {
                        continue;
                    }
                    acc.insert(name.clone(), seg.clone());
                }
            }
        }
        visiting.remove(key);
        cumulative.insert(key.to_string(), acc);
    }

    // Compute cumulative for every package + every importer DirectDep
    // root. Done in stable order so the lex-smaller old-key tiebreaker
    // below is deterministic.
    let pkg_keys: Vec<String> = graph.packages.keys().cloned().collect();
    for key in &pkg_keys {
        collect(key, &forward, &provides, &mut cumulative, &mut visiting);
    }
    for deps in graph.importers.values() {
        for dep in deps {
            collect(
                &dep.dep_path,
                &forward,
                &provides,
                &mut cumulative,
                &mut visiting,
            );
        }
    }

    // Build rewrite map. A package's new key is its canonical_base
    // (`name@version`) plus the cumulative segments concatenated in
    // full-segment lex order — same order `apply_peer_contexts_once`
    // already produces for self segments, so when a package's
    // cumulative is identical to its self set the rewrite is a no-op
    // and we skip it.
    //
    // Hashed-suffix keys (`name@version(<short-hash>)`, produced when a
    // package's own peer suffix exceeded `peersSuffixMaxLength`) are
    // left untouched. The hash form discards the textual peer set
    // by design — `outer_paren_segments` can't recover its
    // contribution, so any rewrite we built for it would either drop
    // the hash entirely (losing identity) or merge an incomplete
    // descendant set with the hashed self. Preserving the original
    // form is the conservative choice; pnpm's parity gap in that
    // regime is bounded by the hash collision space anyway.
    //
    // If the propagated suffix itself exceeds the cap, hash it the
    // same way `visit_peer_context` does for self suffixes — keeps
    // dep_path keys bounded across the whole graph.
    // Peer names a package absorbed from its descendants (not its own
    // suffix names). They end up in `transitivePeerDependencies`, and are
    // recorded here because `dedupe_peers` later strips names from keys.
    let mut inherited_peers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // A key can embed another package's key in its suffix (and so can
    // every ancestor that absorbs it), so the final form of a key depends
    // on the final forms of the keys nested in it. Re-derive every key
    // against the previous pass's rewrites until they stop changing.
    //
    // Keys can embed each other in a cycle through peers they inherit:
    // `eslint-plugin-import` absorbs `eslint-import-resolver-webpack`
    // (an optional peer of its dependency `eslint-module-utils`), which
    // peers on `eslint-plugin-import`. Substituting final forms around
    // such a cycle nests one level deeper every pass and never settles,
    // so the loop used to run to its pass cap, once per package, and
    // wrote a key whose depth depended on the package count. Inside a
    // cycle, a member keeps naming another member by the key it had before
    // propagation, so every key's final form depends only on keys outside
    // its cycle and the passes converge. That key still carries the
    // member's own peers, so the same cycle resolved against different
    // peers (two importers on different `eslint` versions) keeps distinct
    // keys instead of merging into one package with one dependency map.
    let cycle_of = embedded_key_cycles(&pkg_keys, &cumulative);
    let cycle_index: FxHashMap<&str, usize> = pkg_keys
        .iter()
        .zip(&cycle_of)
        .filter_map(|(key, cycle)| cycle.map(|cycle| (key.as_str(), cycle)))
        .collect();
    let mut rewrite: BTreeMap<String, String> = BTreeMap::new();
    for _ in 0..=pkg_keys.len() {
        // Ancestors often inherit identical suffixes. Their rewrites are shared
        // within this pass; the next pass has a different replacement table.
        // The key's cycle is part of the cache key, since it decides which
        // nested keys are left as they were.
        let mut suffix_cache = FxHashMap::default();
        let mut next: BTreeMap<String, String> = BTreeMap::new();
        for (key, &key_cycle) in pkg_keys.iter().zip(&cycle_of) {
            let Some(segments) = cumulative.get(key) else {
                continue;
            };
            // Git / remote-tarball (globally-shareable) packages keep a bare
            // dep_path keyed solely by their content-pinned URL — pnpm never
            // appends a `(peer@ver)` suffix to a non-registry depPath. Every
            // git/tarball key in a real pnpm-lock.yaml is bare even when its
            // subtree resolves peers: e.g. `<pkg>@<url>` sits bare above a
            // registry descendant like `<child>@6.5.1(@types/node@…)`.
            // Absorbing a descendant's `(@types/node@…)` here would (a) diverge
            // from the lockfile and (b) give the same content-identical tarball
            // a different dep_path per consuming subtree, splitting the single
            // shared global-virtual-store entry into duplicates (so one
            // content-pinned singleton would load twice → "Cannot find
            // module"). The descendant peers still propagate onto this node's
            // *registry* ancestors through `cumulative`, so a registry parent
            // keeps its own `(@types/node@…)` suffix; only the git/tarball node
            // itself stays bare.
            if graph
                .packages
                .get(key)
                .and_then(|p| p.local_source.as_ref())
                .is_some_and(|s| s.is_globally_shareable())
            {
                continue;
            }
            // Recorded before the hashed-key skip below: a key that can't be
            // rewritten still inherits the peers its dependencies resolved.
            let pkg = graph.packages.get(key);
            let inherited: Vec<String> = segments
                .keys()
                .filter(|n| {
                    !pkg.is_some_and(|p| {
                        p.peer_dependencies.contains_key(n.as_str())
                            || p.peer_dependencies_meta.contains_key(n.as_str())
                    })
                })
                .cloned()
                .collect();
            if !inherited.is_empty() {
                inherited_peers.insert(key.clone(), inherited);
            }
            let canonical = canonical_tail(key);
            if is_hashed_peer_suffix(&key[canonical.len()..]) {
                // Original key already carries the hashed suffix `(…)` — see
                // comment above. Its textual peer set is irrecoverable, so
                // leave the key untouched.
                continue;
            }
            let mut parts: Vec<&str> = segments.values().map(String::as_str).collect();
            parts.sort_unstable();
            // A package this key embeds in its suffix, e.g.
            // `consumer@1(parent@1(react@19))`, may itself have gained peers
            // (`parent@1(react@19)(zod@4)`). Point at its final key before the
            // length cap is applied to the whole suffix.
            let effective_suffix = suffix_cache
                .entry((key_cycle, parts.concat()))
                .or_insert_with_key(|(key_cycle, suffix)| {
                    let rewritten = rewrite_nested_keys(suffix, |nested| {
                        let nested_cycle = cycle_index.get(nested).copied();
                        if nested_cycle.is_some() && nested_cycle == *key_cycle {
                            return NestedKey::Keep;
                        }
                        match rewrite.get(nested) {
                            Some(new) => NestedKey::Replace(new),
                            None if nested_cycle.is_some() => NestedKey::Keep,
                            None => NestedKey::Scan,
                        }
                    });
                    effective_peer_suffix(&rewritten, options.peers_suffix_max_length)
                });
            let new_key = format!("{canonical}{effective_suffix}");
            if new_key != *key {
                next.insert(key.clone(), new_key);
            }
        }
        if next == rewrite {
            break;
        }
        rewrite = next;
    }

    if rewrite.is_empty() {
        return graph;
    }

    // Helper: rewrite a `dependencies` tail (the part after `name@`).
    // Reconstruct the target's old full key, look up its rewrite, and
    // strip the `name@` prefix off the result to recover the new tail.
    // Targets without a rewrite keep the original tail.
    let rewrite_tail = |child_name: &str, tail: &str| -> String {
        let old_key = format!("{child_name}@{tail}");
        match rewrite.get(&old_key) {
            Some(new_key) => new_key
                .strip_prefix(&format!("{child_name}@"))
                .map(|s| s.to_string())
                .unwrap_or_else(|| tail.to_string()),
            None => tail.to_string(),
        }
    };

    let LockfileGraph {
        importers,
        packages,
        settings,
        overrides,
        package_extensions_checksum,
        pnpmfile_checksum,
        ignored_optional_dependencies,
        times,
        skipped_optional_dependencies,
        catalogs,
        bun_config_version,
        patched_dependencies,
        trusted_dependencies,
        runtimes,
        extra_fields,
        workspace_extra_fields,
    } = graph;

    let mut new_packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for (old_key, mut pkg) in packages {
        if let Some(names) = inherited_peers.remove(&old_key) {
            pkg.transitive_peer_dependencies.extend(names);
            pkg.transitive_peer_dependencies.sort();
            pkg.transitive_peer_dependencies.dedup();
        }
        let new_key = rewrite.get(&old_key).cloned().unwrap_or(old_key);
        for (name, tail) in pkg.dependencies.iter_mut() {
            *tail = rewrite_tail(name, tail);
        }
        for (name, tail) in pkg.optional_dependencies.iter_mut() {
            *tail = rewrite_tail(name, tail);
        }
        pkg.dep_path = new_key.clone();
        // Two old keys mapping to one new key: the lex-smaller old key
        // wins. Because `packages` is a `BTreeMap` we iterate
        // `(old_key, pkg)` pairs in lex order — the first insertion
        // for any given `new_key` is therefore the one whose old_key
        // sorts lowest, and `or_insert` makes every subsequent
        // collision a no-op. Bodies are equal in the common case
        // anyway (same canonical_base + same cumulative ⇒ same dep
        // tree), so this is effectively cosmetic determinism.
        new_packages.entry(new_key).or_insert(pkg);
    }

    let new_importers: BTreeMap<String, Vec<DirectDep>> = importers
        .into_iter()
        .map(|(path, deps)| {
            let rewritten = deps
                .into_iter()
                .map(|d| {
                    let new_dep_path = rewrite.get(&d.dep_path).cloned().unwrap_or(d.dep_path);
                    DirectDep {
                        name: d.name,
                        dep_path: new_dep_path,
                        dep_type: d.dep_type,
                        specifier: d.specifier,
                    }
                })
                .collect();
            (path, rewritten)
        })
        .collect();

    LockfileGraph {
        importers: new_importers,
        packages: new_packages,
        settings,
        overrides,
        package_extensions_checksum,
        pnpmfile_checksum,
        ignored_optional_dependencies,
        times,
        skipped_optional_dependencies,
        catalogs,
        bun_config_version,
        patched_dependencies,
        trusted_dependencies,
        runtimes,
        extra_fields,
        workspace_extra_fields,
    }
}

/// Dedupe-peers post-pass: strip the `name@` prefix from every
/// parenthesized peer segment in every dep_path key and reference,
/// turning `react-dom@18.2.0(react@18.2.0)` into
/// `react-dom@18.2.0(18.2.0)`. Nested segments get the same treatment
/// so `a@1(b@2(c@3))` becomes `a@1(2(3))`.
///
/// Running this as a final post-pass (instead of inline during suffix
/// assembly in `visit_peer_context`) keeps cycle detection correct:
/// the detection path works against the full `name@version` form
/// throughout the fixed-point loop, and only the serialized output
/// gets the shorter form. A version-only inline approach would
/// false-positive on unrelated packages that coincidentally share a
/// version with the current package's canonical base.
///
/// Pure: no-op when `dedupe_peers` is off (caller gates the call);
/// otherwise rewrites every package key, every `LockedPackage.dep_path`
/// and `LockedPackage.dependencies` value, and every `importers[*]`
/// DirectDep `dep_path` through the same `apply_dedupe_peers_to_tail`
/// helper. Package bodies (integrity, metadata, etc.) are cloned
/// verbatim.
pub(crate) fn dedupe_peer_suffixes(graph: LockfileGraph) -> LockfileGraph {
    // Pass 1: compute the intended deduped key for each package and
    // tally how many distinct full-form keys map to it. Stripping
    // `name@` from suffix segments is lossy — two variants whose peer
    // *names* differ but whose peer *versions* coincide would collapse
    // onto the same deduped key (e.g. `consumer@1.0.0(foo@1.0.0)` and
    // `consumer@1.0.0(bar@1.0.0)` both → `consumer@1.0.0(1.0.0)`).
    // `dedupe_peer_variants` already merged the peer-equivalent
    // duplicates, so any remaining collision here represents genuinely
    // distinct variants — losing one would silently drop its
    // dependency wiring. We detect those collisions and keep both
    // sides in full form.
    let mut target_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut intended: BTreeMap<String, String> = BTreeMap::new();
    for key in graph.packages.keys() {
        let new_key = apply_dedupe_peers_to_key(key);
        *target_counts.entry(new_key.clone()).or_insert(0) += 1;
        intended.insert(key.clone(), new_key);
    }
    let rewrite: BTreeMap<String, String> = intended
        .into_iter()
        .map(|(old, new)| {
            if target_counts.get(&new).copied().unwrap_or(0) > 1 {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_PEER_DEDUPE_COLLISION,
                    "dedupe-peers: collision on {new} — keeping {old} in full form to avoid \
                     dropping a distinct peer-variant"
                );
                (old.clone(), old)
            } else {
                (old, new)
            }
        })
        .collect();

    // Rewrite a `(child_name, tail)` reference by reconstructing the
    // target's full-form key, looking up its effective rewrite, and
    // stripping `child_name@` off the result to recover the tail.
    // Tails always follow their target package's rewrite decision,
    // so references stay consistent when a collision forces a target
    // back to full form.
    let rewrite_tail = |child_name: &str, tail: &str| -> String {
        let old_key = format!("{child_name}@{tail}");
        match rewrite.get(&old_key) {
            Some(new_key) => new_key
                .strip_prefix(&format!("{child_name}@"))
                .map(|s| s.to_string())
                .unwrap_or_else(|| tail.to_string()),
            None => apply_dedupe_peers_to_tail(tail),
        }
    };

    let mut new_packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for (old_key, pkg) in graph.packages {
        let new_key = rewrite
            .get(&old_key)
            .cloned()
            .unwrap_or_else(|| old_key.clone());
        let new_dependencies: BTreeMap<String, String> = pkg
            .dependencies
            .into_iter()
            .map(|(n, v)| {
                let new_v = rewrite_tail(&n, &v);
                (n, new_v)
            })
            .collect();
        let new_optional_dependencies: BTreeMap<String, String> = pkg
            .optional_dependencies
            .into_iter()
            .map(|(n, v)| {
                let new_v = rewrite_tail(&n, &v);
                (n, new_v)
            })
            .collect();
        new_packages.insert(
            new_key.clone(),
            LockedPackage {
                files: pkg.files,
                name: pkg.name,
                version: pkg.version,
                integrity: pkg.integrity,
                dependencies: new_dependencies,
                optional_dependencies: new_optional_dependencies,
                peer_dependencies: pkg.peer_dependencies,
                peer_dependencies_meta: pkg.peer_dependencies_meta,
                dep_path: new_key,
                local_source: pkg.local_source,
                os: pkg.os,
                cpu: pkg.cpu,
                libc: pkg.libc,
                bundled_dependencies: pkg.bundled_dependencies,
                optional: pkg.optional,
                transitive_peer_dependencies: pkg.transitive_peer_dependencies,
                tarball_url: pkg.tarball_url,
                registry_git_hosted: pkg.registry_git_hosted,
                alias_of: pkg.alias_of,
                yarn_checksum: pkg.yarn_checksum,
                engines: pkg.engines,
                bin: pkg.bin,
                declared_dependencies: pkg.declared_dependencies,
                license: pkg.license,
                funding_url: pkg.funding_url,
                extra_meta: pkg.extra_meta,
            },
        );
    }

    let new_importers: BTreeMap<String, Vec<DirectDep>> = graph
        .importers
        .into_iter()
        .map(|(path, deps)| {
            let rewritten = deps
                .into_iter()
                .map(|d| {
                    let new_dep_path = rewrite
                        .get(&d.dep_path)
                        .cloned()
                        .unwrap_or_else(|| apply_dedupe_peers_to_key(&d.dep_path));
                    DirectDep {
                        name: d.name,
                        dep_path: new_dep_path,
                        dep_type: d.dep_type,
                        specifier: d.specifier,
                    }
                })
                .collect();
            (path, rewritten)
        })
        .collect();

    LockfileGraph {
        importers: new_importers,
        packages: new_packages,
        settings: graph.settings,
        overrides: graph.overrides,
        package_extensions_checksum: graph.package_extensions_checksum,
        pnpmfile_checksum: graph.pnpmfile_checksum,
        ignored_optional_dependencies: graph.ignored_optional_dependencies,
        runtimes: graph.runtimes,
        times: graph.times,
        skipped_optional_dependencies: graph.skipped_optional_dependencies,
        catalogs: graph.catalogs,
        bun_config_version: graph.bun_config_version,
        patched_dependencies: graph.patched_dependencies,
        trusted_dependencies: graph.trusted_dependencies,
        extra_fields: graph.extra_fields,
        workspace_extra_fields: graph.workspace_extra_fields,
    }
}

/// Strip `name@` from inside every parenthesized segment of a full
/// dep_path key (e.g. `react-dom@18.2.0(react@18.2.0)` →
/// `react-dom@18.2.0(18.2.0)`). The first `name@version` outside any
/// parens is preserved verbatim — that's the canonical head of the
/// dep_path and `dedupe-peers` only affects the peer suffix.
pub(crate) fn apply_dedupe_peers_to_key(key: &str) -> String {
    let mut parts = key.split('(');
    let Some(first) = parts.next() else {
        return key.to_string();
    };
    let mut out = String::with_capacity(key.len());
    out.push_str(first);
    for part in parts {
        out.push('(');
        // In a well-formed key, `part` looks like `name@version)` /
        // `name@version` / `version)` / ... We strip everything up to
        // and including the LAST `@` (scoped packages like
        // `@types/react@18.2.0` contain two `@`s; the separator is the
        // rightmost one). We only strip if that `@` comes before the
        // first `)` or `(` (i.e. the segment actually starts with
        // `name@`, not the outer parens closing with no name inside).
        if let Some(at_idx) = part.rfind('@') {
            let close_idx = part.find([')', '(']).unwrap_or(usize::MAX);
            if at_idx < close_idx {
                out.push_str(&part[at_idx + 1..]);
                continue;
            }
        }
        out.push_str(part);
    }
    out
}

/// Same as [`apply_dedupe_peers_to_key`] but for dep-tail values
/// stored in `LockedPackage.dependencies` (e.g. `18.2.0(react@18.2.0)`
/// → `18.2.0(18.2.0)`). Tails differ from keys only by lacking the
/// leading `name@` prefix — both use the same parens-based suffix
/// shape, so the algorithm is identical.
fn apply_dedupe_peers_to_tail(tail: &str) -> String {
    apply_dedupe_peers_to_key(tail)
}

/// Graph keys that sit on a cycle of declared peer dependencies (`a` peers
/// on `b` and `b` on `a`). pnpm writes such a provider as a bare
/// `name@version` in a consumer's suffix, since its own suffix would embed
/// the consumer chain again. Membership is per graph key, peer context
/// included: a cycle through one `host@1` context says nothing about
/// another `host@1` context or about `host@2`.
/// Reach the graph through real declarations, excluding remembered optional-peer
/// bindings so those bindings cannot establish their own independent providers.
/// [`independently_reachable_packages`], computed on first use. Only
/// optional-only peer edges consult it, and most graphs have none, so the
/// walk over the whole graph is skipped on every pass that doesn't need it.
struct IndependentPackages<'g> {
    graph: &'g LockfileGraph,
    set: std::cell::OnceCell<FxHashSet<&'g str>>,
}

impl<'g> IndependentPackages<'g> {
    fn new(graph: &'g LockfileGraph) -> Self {
        Self {
            graph,
            set: std::cell::OnceCell::new(),
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.set
            .get_or_init(|| independently_reachable_packages(self.graph))
            .contains(key)
    }
}

pub(crate) fn independently_reachable_packages(graph: &LockfileGraph) -> FxHashSet<&str> {
    // Borrow keys from the graph and reuse one buffer for the common
    // `name@tail` lookup: this runs once per peer pass over every edge,
    // and allocating a key per edge was most of its cost.
    let mut buf = String::new();
    let mut lookup = |name: &str, tail: &str| -> Option<&str> {
        if let Some((key, _)) = graph.packages.get_key_value(tail) {
            return Some(key.as_str());
        }
        buf.clear();
        buf.push_str(name);
        buf.push('@');
        buf.push_str(tail);
        if let Some((key, _)) = graph.packages.get_key_value(buf.as_str()) {
            return Some(key.as_str());
        }
        let key =
            aube_lockfile::resolve_dep_edge(name, tail, |key| graph.packages.contains_key(key))?;
        graph
            .packages
            .get_key_value(&key)
            .map(|(key, _)| key.as_str())
    };
    let mut pending: Vec<&str> = Vec::new();
    for dep in graph.importers.values().flatten() {
        if let Some((key, _)) = graph.packages.get_key_value(&dep.dep_path) {
            pending.push(key);
        } else if let Some(tail) = dep_path_tail(&dep.dep_path, &dep.name)
            && let Some(key) = lookup(&dep.name, tail)
        {
            pending.push(key);
        }
    }
    let mut reached = FxHashSet::default();
    while let Some(key) = pending.pop() {
        if !reached.insert(key) {
            continue;
        }
        let Some(pkg) = graph.packages.get(key) else {
            continue;
        };
        for (name, tail) in &pkg.dependencies {
            if pkg
                .peer_dependencies_meta
                .get(name)
                .is_some_and(|meta| meta.optional)
                && !pkg.declared_dependencies.contains_key(name)
            {
                continue;
            }
            if let Some(child) = lookup(name, tail)
                && !reached.contains(child)
            {
                pending.push(child);
            }
        }
    }
    reached
}

fn cyclic_peer_identities(graph: &LockfileGraph) -> FxHashSet<String> {
    let nodes: Vec<&LockedPackage> = graph.packages.values().collect();
    let index_of: FxHashMap<&str, usize> = graph
        .packages
        .keys()
        .enumerate()
        .map(|(i, key)| (key.as_str(), i))
        .collect();
    // Edges follow the providers a package is actually wired to for its
    // declared peers (auto-installed on the first pass, resolved by the
    // peer-context pass afterwards), so unrelated installed versions of a
    // peer never join a cycle.
    let edges: Vec<Vec<usize>> = nodes
        .iter()
        .map(|pkg| {
            pkg.peer_dependencies
                .keys()
                .filter_map(|peer| {
                    let tail = pkg.dependencies.get(peer)?;
                    let key = aube_lockfile::resolve_dep_edge(peer, tail, |key| {
                        graph.packages.contains_key(key)
                    })?;
                    index_of.get(key.as_str()).copied()
                })
                .collect()
        })
        .collect();

    cyclic_components(&edges)
        .into_iter()
        .enumerate()
        .filter(|(_, component)| component.is_some())
        .map(|(i, _)| nodes[i].dep_path.clone())
        .collect()
}

/// For each node of a directed graph, the id of the strongly connected
/// component it belongs to when that component is a cycle (two or more
/// nodes, or one node with an edge to itself), and `None` otherwise.
fn cyclic_components(edges: &[Vec<usize>]) -> Vec<Option<usize>> {
    struct Tarjan<'a> {
        edges: &'a [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        stack: Vec<usize>,
        on_stack: Vec<bool>,
        next: usize,
        component_of: Vec<Option<usize>>,
        components: usize,
    }

    impl Tarjan<'_> {
        fn visit(&mut self, node: usize) {
            self.index[node] = Some(self.next);
            self.low[node] = self.next;
            self.next += 1;
            self.stack.push(node);
            self.on_stack[node] = true;
            for &next in &self.edges[node] {
                match self.index[next] {
                    None => {
                        self.visit(next);
                        self.low[node] = self.low[node].min(self.low[next]);
                    }
                    Some(order) if self.on_stack[next] => {
                        self.low[node] = self.low[node].min(order);
                    }
                    Some(_) => {}
                }
            }
            if Some(self.low[node]) != self.index[node] {
                return;
            }
            let mut component = Vec::new();
            while let Some(member) = self.stack.pop() {
                self.on_stack[member] = false;
                component.push(member);
                if member == node {
                    break;
                }
            }
            if component.len() > 1 || self.edges[node].contains(&node) {
                for member in component {
                    self.component_of[member] = Some(self.components);
                }
                self.components += 1;
            }
        }
    }

    let mut tarjan = Tarjan {
        edges,
        index: vec![None; edges.len()],
        low: vec![0; edges.len()],
        stack: Vec::new(),
        on_stack: vec![false; edges.len()],
        next: 0,
        component_of: vec![None; edges.len()],
        components: 0,
    };
    for node in 0..edges.len() {
        if tarjan.index[node].is_none() {
            tarjan.visit(node);
        }
    }
    tarjan.component_of
}

#[allow(clippy::too_many_arguments)]
fn visit_peer_context<'g>(
    input_dep_path: &str,
    graph: &'g LockfileGraph,
    name_index: &FxHashMap<&'g str, Vec<&'g LockedPackage>>,
    independent_packages: &IndependentPackages<'_>,
    ancestor_scope: &PeerScope<'_>,
    root_scope: &FxHashMap<String, PeerProvider>,
    out_packages: &mut BTreeMap<String, LockedPackage>,
    visiting: &mut FxHashSet<String>,
    options: &PeerContextOptions,
    hashed_suffixes: &mut HashedSuffixes,
    cyclic_peer_identities: &FxHashSet<String>,
) -> Option<String> {
    let pkg = graph.packages.get(input_dep_path)?;

    // The input key may already carry a peer suffix (fixed-point loop
    // Pass 2+). Drop it before we build a new one — otherwise we'd
    // append the new suffix on top of the old and grow unboundedly
    // across iterations (classic mutual-peer-cycle blow-up).
    //
    // Both suffix forms are parenthesized — the normal nested
    // `(name@version)(…)` and the capped `(<short-hash>)` that
    // `effective_peer_suffix` emits past `peersSuffixMaxLength` — so
    // splitting on the first `(` strips either one. Otherwise each
    // pass would re-hash the already-hashed key and grow it (covered
    // by the `peer_suffix_is_hashed_when_exceeding_cap` unit test).
    let canonical_base = canonical_tail(input_dep_path).to_string();
    // Suffixes name aliased packages by registry name, so a cycle back to
    // this package appears under that name.
    let registry_base = pkg
        .alias_of
        .as_deref()
        .zip(canonical_base.strip_prefix(pkg.name.as_str()))
        .map(|(registry_name, rest)| format!("{registry_name}{rest}"));

    // Compute peer context: walk declared peers, resolve from ancestors
    // (nearest wins — the scope is rebuilt as we recurse) or from the
    // package's own dependency map as the auto-install fallback. Both
    // sides may produce nested tails on the second and later iterations
    // of the fixed-point loop.
    // Resolution source priority for each declared peer:
    //   1. Ancestor scope — if the ancestor's version actually
    //      satisfies the declared peer range. Different subtrees
    //      naturally see different ancestors (lib-a in subtree-A
    //      and lib-b in subtree-B keep their own peer pins), so
    //      preferring the closest ancestor here doesn't conflate
    //      cross-subtree variants.
    //   2. The current package's own `pkg.dependencies` entry — the
    //      BFS peer-walk enqueued this peer with the declared range,
    //      so whatever got picked there is guaranteed to satisfy.
    //      Captures the case where a single subtree holds two
    //      consumers with conflicting peer ranges (lib-a@^17 next to
    //      a parent that pins react@18): the BFS auto-installs the
    //      satisfying version into lib-a's own deps, which beats the
    //      ancestor's incompatible version.
    //   3. Ancestor scope — even when the version doesn't satisfy
    //      the declared range. This mirrors what Node's module
    //      resolution would surface (`require('peer')` from the
    //      package would walk up node_modules and find the parent's
    //      version). pnpm and bun do the same and emit an unmet-peer
    //      warning rather than picking a more-distant matching
    //      version. `detect_unmet_peers` flags the mismatch after
    //      the pass.
    //   4. The current package's own `pkg.dependencies` entry,
    //      ignoring range satisfaction — symmetric to (3) for the
    //      BFS-installed case.
    //   5. Workspace root scope (compatible) — `resolve-peers-from-
    //      workspace-root` fallback for monorepos that pin shared
    //      peers at the root.
    //   6. A graph-wide scan: any package whose name matches and
    //      whose version satisfies the declared range. Last resort
    //      for nested-context callers when nothing closer has it.
    //   7. Workspace root scope, ignoring range satisfaction.
    //
    // If nothing in the graph holds a version of this peer at all,
    // it's left out of the context entirely — `detect_unmet_peers`
    // will surface it as a warning after the pass.
    //
    // Only peers the package actually *declares* in `peerDependencies`
    // build a dep_path suffix here. A name present solely in
    // `peerDependenciesMeta` (a meta-only optional peer — the way
    // `follow-redirects` declares `debug`, for instance) is deliberately
    // NOT folded in: pnpm treats such a peer as resolvable but then
    // collapses the binding back out via `dedupe-peer-dependents`
    // whenever a peer-free path exists, so the realistic lockfile leaves
    // the whole chain bare even when a distant ancestor carries that peer
    // as a plain dependency. Eagerly binding the meta-only peer from that
    // ancestor scope produced `(peer@ver)`-suffixed variants that aube's
    // dedupe pass (which only collapses *declared*-peer variants) never
    // merged, so the same subtree hashed differently per install scope
    // (whole-workspace vs single-member), splitting a shared
    // global-virtual-store singleton in two and surfacing at runtime as a
    // duplicate-instance "Cannot find module". Matching pnpm's *deduped*
    // output — bare — keeps the singleton intact.
    let mut peer_context: Vec<(String, PeerProvider)> = Vec::new();
    for (peer_name, declared_range) in &pkg.peer_dependencies {
        let satisfies_declared = |provider: &PeerProvider| -> bool {
            // The tail may carry a nested peer suffix on fixed-point
            // iterations 2+; strip it before checking the semver.
            let version = provider
                .local_version
                .as_deref()
                .unwrap_or_else(|| canonical_tail(&provider.context_tail));
            peer_version_satisfies(version, declared_range)
        };

        let from_ancestor_incompatible = ancestor_scope.get(graph, peer_name);
        let from_ancestor = from_ancestor_incompatible
            .as_ref()
            .filter(|provider| satisfies_declared(provider))
            .cloned();

        let from_pkg_deps = pkg
            .dependencies
            .get(peer_name)
            .map(|tail| peer_provider(graph, peer_name, tail))
            .filter(|provider| satisfies_declared(provider));
        let from_pkg_deps_incompatible = pkg
            .dependencies
            .get(peer_name)
            .map(|tail| peer_provider(graph, peer_name, tail));

        // `resolve-peers-from-workspace-root`: fall back to the root
        // importer's direct deps before the graph-wide scan. Common in
        // monorepos where the workspace root pins shared peers (e.g.
        // `react`) that leaf packages peer on without declaring them
        // in their own subtree. Skipped when the setting is off —
        // matches pnpm's `resolve-peers-from-workspace-root=false`.
        let from_root = if options.resolve_from_workspace_root {
            root_scope
                .get(peer_name)
                .filter(|provider| satisfies_declared(provider))
                .cloned()
        } else {
            None
        };
        let from_root_incompatible = if options.resolve_from_workspace_root {
            root_scope.get(peer_name).cloned()
        } else {
            None
        };

        // Return the full dep_path TAIL (the part after `name@`), not
        // just `p.version`. On fixed-point iteration 2+, the input
        // graph's keys are contextualized — e.g. `react-dom` lives at
        // `react-dom@18.2.0(react@18.2.0)`. Downstream code
        // reconstructs the child lookup key with
        // `format!("{child_name}@{tail}")` and needs the tail to
        // match whatever the graph has keyed it under, otherwise the
        // lookup returns None and the peer gets silently dropped
        // from `new_dependencies`. The semver check is against the
        // package's canonical `version` field, not the tail, because
        // the tail may carry a peer suffix that isn't valid semver.
        let from_graph_scan = |independent_only: bool| {
            name_index
                .get(peer_name.as_str())
                .into_iter()
                .flat_map(|bucket| bucket.iter().copied())
                .filter(|p| !independent_only || independent_packages.contains(&p.dep_path))
                // A workspace member's link package exists to wire the
                // importers that depend on it; it must not satisfy a peer
                // of an importer that doesn't.
                .filter(|p| {
                    !(options.workspace_links.contains_key(&p.name)
                        && matches!(p.local_source, Some(LocalSource::Link(_))))
                })
                .filter(|p| peer_version_satisfies(&p.version, declared_range))
                .filter_map(|p| {
                    let tail = dep_path_tail(&p.dep_path, &p.name)
                        .map_or_else(|| p.version.clone(), str::to_string);
                    aube_util::semver::Version::parse(&p.version)
                        .ok()
                        .map(|ver| {
                            let provider = peer_provider(graph, peer_name, &tail);
                            (ver, provider)
                        })
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, provider)| provider)
        };

        // pnpm 11 resolves an *optional* peer (one flagged
        // `peerDependenciesMeta.optional`) from the nearest ancestor, the
        // package's own auto-installed deps, or the workspace root, and
        // otherwise from any version already resolved elsewhere in the
        // graph that satisfies the range (even in an unrelated importer's
        // subtree). A peer that is provided is linked even when its
        // version is out of range, like a required peer; only the
        // graph-wide scan is range-gated. That graph-wide lookup is part of
        // pnpm's `dedupe-peer-dependents` pass, so it is off with the
        // setting off. A package nothing in the graph
        // satisfies (debug's `supports-color` when no `chalk@4` is
        // installed) stays unresolved and surfaces under
        // `transitivePeerDependencies`.
        let is_optional = pkg
            .peer_dependencies_meta
            .get(peer_name)
            .is_some_and(|m| m.optional);
        // A retained pure optional-peer edge is a fallback for the current
        // ancestor scope, including an incompatible newly provided version.
        // A declared dependency still takes precedence over incompatible peers.
        let optional_only = is_optional && !pkg.declared_dependencies.contains_key(peer_name);
        let from_optional_ancestor = optional_only
            .then(|| from_ancestor_incompatible.clone())
            .flatten();
        // pnpm replaces an optional-only lockfile provider with a compatible
        // real dependency from any importer, even with peer deduplication
        // off. An independently reachable old provider keeps its binding.
        let from_retained_replacement = if optional_only
            && pkg.dependencies.get(peer_name).is_some_and(|tail| {
                aube_lockfile::resolve_dep_edge(peer_name, tail, |key| {
                    graph.packages.contains_key(key)
                })
                .is_some_and(|key| !independent_packages.contains(&key))
            }) {
            from_graph_scan(true)
        } else {
            None
        };
        let resolved = if is_optional {
            from_optional_ancestor
                .or(from_retained_replacement)
                .or(from_ancestor)
                .or(from_pkg_deps)
                .or(from_ancestor_incompatible)
                .or(from_pkg_deps_incompatible)
                .or(from_root)
                .or(from_root_incompatible)
                .or_else(|| {
                    options
                        .dedupe_peer_dependents
                        .then(|| from_graph_scan(false))
                        .flatten()
                })
        } else {
            from_ancestor
                .or(from_pkg_deps)
                .or(from_ancestor_incompatible)
                .or(from_pkg_deps_incompatible)
                .or(from_root)
                .or_else(|| from_graph_scan(false))
                .or(from_root_incompatible)
        };
        if let Some(provider) = resolved {
            peer_context.push((peer_name.clone(), provider));
        }
    }
    peer_context.sort_by(|a, b| a.0.cmp(&b.0));

    // For the SUFFIX we build a cycle-broken copy: any peer value that
    // nests a reference back to the current package's canonical base
    // gets stripped to its plain version. Without this, mutual peer
    // cycles (a peers on b, b peers on a) grow the suffix one level
    // per iteration of the fixed-point loop and never converge.
    //
    // The non-cycle paths are untouched, so a regular nested chain
    // like `(react-dom@18.2.0(react@18.2.0))` still serializes fully.
    // We deliberately keep the full nested tails in `peer_context` for
    // downstream scope propagation and child lookups — suffix cycle-
    // breaking is cosmetic and should not change what packages exist
    // or which snapshot entries reference each other.
    //
    // Cycle detection is always done against the full `name@version`
    // canonical base — even when `dedupe-peers=true` is on, because
    // the version-only form is ambiguous (two unrelated packages at
    // the same version would false-positive). `dedupe-peers` is
    // applied as a post-pass over the final graph in
    // `dedupe_peer_suffixes` after cycle detection is done.
    let mut suffix_parts: Vec<String> = peer_context
        .iter()
        .map(|(n, provider)| {
            let cycles_back = refers_back_through_hashes(
                &provider.context_tail,
                &canonical_base,
                hashed_suffixes,
            ) || registry_base.as_deref().is_some_and(|base| {
                refers_back_through_hashes(&provider.context_tail, base, hashed_suffixes)
            });
            let in_peer_cycle = !cyclic_peer_identities.is_empty()
                && aube_lockfile::resolve_dep_edge(n, &provider.target_tail, |key| {
                    graph.packages.contains_key(key)
                })
                .is_some_and(|key| cyclic_peer_identities.contains(&key));
            let display_v = if cycles_back || in_peer_cycle {
                canonical_tail(&provider.context_tail).to_string()
            } else {
                provider.context_tail.clone()
            };
            format!("({}@{display_v})", provider.context_name)
        })
        .collect();
    // pnpm orders the suffix by the full `name@version(...)` string, not by
    // peer name alone, so `react-dom@19(react@19)` sorts before `react@19`
    // ('-' < '@'). Scope propagation keeps the name-sorted `peer_context`.
    suffix_parts.sort_unstable();
    let suffix = suffix_parts.concat();
    // pnpm's `peersSuffixMaxLength`: when the suffix body exceeds the
    // cap, `effective_peer_suffix` replaces the whole suffix with a
    // parenthesized short hash `(<hash>)` so the lockfile key stays
    // bounded and byte-compatible with pnpm's `createPeerDepGraphHash`.
    let effective_suffix = effective_peer_suffix(&suffix, options.peers_suffix_max_length);
    if effective_suffix != suffix {
        hashed_suffixes.insert(effective_suffix.clone(), suffix);
    }
    let contextualized = format!("{canonical_base}{effective_suffix}");

    if out_packages.contains_key(&contextualized) || visiting.contains(&contextualized) {
        return Some(contextualized);
    }
    visiting.insert(contextualized.clone());

    // Build the scope for P's children. This is ancestor_scope, overlaid
    // with P's own dependencies and its resolved peer map. Children see
    // their grandparents too — this mirrors pnpm's all-the-way-up peer
    // walk.
    //
    // We deliberately do NOT strip any existing peer-context suffix
    // off the tails we put into the scope. On the first pass the
    // values are plain (BFS output has no suffixes), so preserving
    // them is a no-op; on subsequent passes (see the fixed-point loop
    // in `apply_peer_contexts`) the input graph already carries
    // contextualized tails, and keeping them in scope is exactly how
    // nested peer suffixes propagate down to consumers — a package
    // that peers on `react-dom` and reaches it through a parent whose
    // `react-dom` entry is already `18.2.0(react@18.2.0)` will see
    // that nested tail in its own scope, and its own suffix will
    // serialize as `(react-dom@18.2.0(react@18.2.0))`. That's the
    // nested form pnpm writes.
    let child_scope = PeerScope::Package {
        peers: &peer_context,
        dependencies: &pkg.dependencies,
        parent: ancestor_scope,
    };

    // Recurse into each child, rewriting its dependency map entry to
    // point at the contextualized dep_path's tail. A child whose visit
    // fails (orphaned / missing) keeps its own tail.
    //
    // For declared peer names, the peer context (filled from the
    // ancestor scope) is authoritative — we override whatever the BFS
    // peer walk auto-installed. Otherwise the snapshot suffix and the
    // actual wired `dependencies[peer]` could disagree, which made the
    // sibling symlink target inconsistent with the peer-context claim.
    // When the ancestor's version doesn't satisfy the declared range,
    // `detect_unmet_peers` will flag it as a warning after the pass.
    let mut new_dependencies: BTreeMap<String, String> = BTreeMap::new();

    for (child_name, child_version_tail) in &pkg.dependencies {
        // If this child is a declared peer, its tail comes from the
        // peer context (which may be nested). Otherwise we use the
        // tail we already have — also possibly nested on a 2nd pass.
        let lookup_tail = match peer_context
            .binary_search_by(|(name, _)| name.as_str().cmp(child_name.as_str()))
        {
            Ok(i) => peer_context[i].1.target_tail.clone(),
            Err(_) => child_version_tail.clone(),
        };
        let child_canonical_dep_path = format!("{child_name}@{lookup_tail}");
        let child_new = visit_peer_context(
            &child_canonical_dep_path,
            graph,
            name_index,
            independent_packages,
            &child_scope,
            root_scope,
            out_packages,
            visiting,
            options,
            hashed_suffixes,
            cyclic_peer_identities,
        );
        let new_tail = match child_new {
            Some(new_dep_path) => {
                dep_path_tail(&new_dep_path, child_name).map_or(lookup_tail, str::to_string)
            }
            None => lookup_tail,
        };
        new_dependencies.insert(child_name.clone(), new_tail);
    }

    // Peers that were satisfied purely from the ancestor scope may not
    // have been in `pkg.dependencies` at all (no auto-install needed).
    // Wire them as deps now so the linker creates the sibling symlink
    // and the lockfile snapshot records them.
    for (peer_name, provider) in &peer_context {
        if pkg.dependencies.contains_key(peer_name) {
            continue;
        }
        let child_canonical_dep_path = format!("{peer_name}@{}", provider.target_tail);
        let child_new = visit_peer_context(
            &child_canonical_dep_path,
            graph,
            name_index,
            independent_packages,
            &child_scope,
            root_scope,
            out_packages,
            visiting,
            options,
            hashed_suffixes,
            cyclic_peer_identities,
        );
        // A peer provider with no `packages:` entry is a workspace
        // package (the resolver only records a `DirectDep` for those).
        // Keep the edge for per-project local packages so the linker can
        // point it at the workspace directory. Other packages may live in
        // the shared global virtual store, where that project-specific
        // link must not appear.
        let keeps_workspace_peer = child_new.is_some()
            || pkg
                .local_source
                .as_ref()
                .is_some_and(|local| !local.is_globally_shareable());
        if !keeps_workspace_peer {
            continue;
        }
        let new_tail = child_new
            .as_deref()
            .and_then(|new_dep_path| dep_path_tail(new_dep_path, peer_name))
            .map_or_else(|| provider.target_tail.clone(), str::to_string);
        new_dependencies.insert(peer_name.clone(), new_tail);
    }

    visiting.remove(&contextualized);
    // pnpm lists a resolved *optional* peer under the snapshot's
    // `optionalDependencies`, next to the package's real optional deps.
    // A name the package already lists as a plain dependency stays required.
    let new_optional_dependencies: BTreeMap<String, String> = pkg
        .optional_dependencies
        .keys()
        .chain(peer_context.iter().map(|(name, _)| name).filter(|name| {
            pkg.peer_dependencies_meta
                .get(*name)
                .is_some_and(|m| m.optional)
                && !pkg.dependencies.contains_key(*name)
        }))
        .filter_map(|name| {
            new_dependencies
                .get(name)
                .map(|tail| (name.clone(), tail.clone()))
        })
        .collect();

    out_packages.insert(
        contextualized.clone(),
        LockedPackage {
            files: pkg.files.clone(),
            name: pkg.name.clone(),
            version: pkg.version.clone(),
            integrity: pkg.integrity.clone(),
            dependencies: new_dependencies,
            optional_dependencies: new_optional_dependencies,
            peer_dependencies: pkg.peer_dependencies.clone(),
            peer_dependencies_meta: pkg.peer_dependencies_meta.clone(),
            dep_path: contextualized.clone(),
            local_source: pkg.local_source.clone(),
            os: pkg.os.clone(),
            cpu: pkg.cpu.clone(),
            libc: pkg.libc.clone(),
            bundled_dependencies: pkg.bundled_dependencies.clone(),
            optional: pkg.optional,
            transitive_peer_dependencies: pkg.transitive_peer_dependencies.clone(),
            tarball_url: pkg.tarball_url.clone(),
            registry_git_hosted: pkg.registry_git_hosted,
            alias_of: pkg.alias_of.clone(),
            yarn_checksum: pkg.yarn_checksum.clone(),
            engines: pkg.engines.clone(),
            bin: pkg.bin.clone(),
            declared_dependencies: pkg.declared_dependencies.clone(),
            license: pkg.license.clone(),
            funding_url: pkg.funding_url.clone(),
            extra_meta: pkg.extra_meta.clone(),
        },
    );
    Some(contextualized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, DirectDep, PeerDepMeta};

    fn locked(name: &str, deps: &[(&str, &str)]) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: format!("{name}@1.0.0"),
            dependencies: deps
                .iter()
                .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// `root -> app -> {plugin, sibling}` and `sibling -> theme`. `theme`
    /// is only ever a *cousin* of `plugin` (never an ancestor, the root,
    /// or one of plugin's own deps), so the single way to reach it from
    /// plugin's peer is the graph-wide scan.
    fn graph_with_cousin_peer() -> LockfileGraph {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "app".to_string(),
                dep_path: "app@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        for p in [
            locked("app", &[("plugin", "1.0.0"), ("sibling", "1.0.0")]),
            locked("plugin", &[]),
            locked("sibling", &[("theme", "1.0.0")]),
            locked("theme", &[]),
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }
        g
    }

    /// `plugin` absorbs its dependency `utils`'s optional peer `resolver`,
    /// and `resolver` peers on `plugin`, so the propagated keys of the two
    /// embed each other (the `eslint-plugin-import` /
    /// `eslint-import-resolver-webpack` shape). Inside the cycle each keeps
    /// naming the other by its key from before propagation, so the keys
    /// settle instead of nesting one level per pass up to the pass cap, and
    /// adding an unrelated package doesn't change them.
    #[test]
    fn inherited_peer_cycle_settles() {
        let graph = |extra: usize| {
            let mut g = LockfileGraph::default();
            let mut direct = vec!["host", "plugin", "resolver"];
            let fillers: Vec<String> = (0..extra).map(|i| format!("filler{i}")).collect();
            direct.extend(fillers.iter().map(String::as_str));
            g.importers.insert(
                ".".to_string(),
                direct
                    .iter()
                    .map(|name| DirectDep {
                        name: (*name).to_string(),
                        dep_path: format!("{name}@1.0.0"),
                        dep_type: DepType::Production,
                        specifier: Some("1.0.0".to_string()),
                    })
                    .collect(),
            );
            let mut plugin = locked("plugin", &[("utils", "1.0.0")]);
            plugin
                .peer_dependencies
                .insert("host".to_string(), "*".to_string());
            let mut utils = locked("utils", &[]);
            utils
                .peer_dependencies
                .insert("resolver".to_string(), "*".to_string());
            utils
                .peer_dependencies_meta
                .insert("resolver".to_string(), PeerDepMeta { optional: true });
            let mut resolver = locked("resolver", &[]);
            resolver
                .peer_dependencies
                .insert("plugin".to_string(), "*".to_string());
            for p in [plugin, utils, resolver, locked("host", &[])]
                .into_iter()
                .chain(fillers.iter().map(|name| locked(name, &[])))
            {
                g.packages.insert(p.dep_path.clone(), p);
            }
            apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass")
        };

        let keys = |g: LockfileGraph| -> Vec<String> {
            g.packages
                .into_keys()
                .filter(|key| !key.starts_with("filler"))
                .collect()
        };
        assert_eq!(
            keys(graph(0)),
            [
                "host@1.0.0",
                "plugin@1.0.0(host@1.0.0)(resolver@1.0.0(plugin@1.0.0(host@1.0.0)))",
                "resolver@1.0.0(plugin@1.0.0(host@1.0.0))",
                "utils@1.0.0(resolver@1.0.0(plugin@1.0.0(host@1.0.0)))",
            ]
        );
        assert_eq!(keys(graph(0)), keys(graph(1)));
    }

    /// The same cycle under two importers that pick different versions of
    /// `plugin`'s peer `host`. Each importer gets its own `resolver`, wired
    /// to the `plugin` that sees its `host`, instead of both sharing one
    /// `resolver` whose dependency map points at one importer's `plugin`.
    #[test]
    fn inherited_peer_cycle_keeps_peer_contexts_apart() {
        let mut g = LockfileGraph::default();
        for (importer, host) in [("a", "1.0.0"), ("b", "2.0.0")] {
            g.importers.insert(
                importer.to_string(),
                [("host", host), ("plugin", "1.0.0"), ("resolver", "1.0.0")]
                    .iter()
                    .map(|(name, version)| DirectDep {
                        name: (*name).to_string(),
                        dep_path: format!("{name}@{version}"),
                        dep_type: DepType::Production,
                        specifier: Some((*version).to_string()),
                    })
                    .collect(),
            );
        }
        let mut plugin = locked("plugin", &[("utils", "1.0.0")]);
        plugin
            .peer_dependencies
            .insert("host".to_string(), "*".to_string());
        let mut utils = locked("utils", &[]);
        utils
            .peer_dependencies
            .insert("resolver".to_string(), "*".to_string());
        utils
            .peer_dependencies_meta
            .insert("resolver".to_string(), PeerDepMeta { optional: true });
        let mut resolver = locked("resolver", &[]);
        resolver
            .peer_dependencies
            .insert("plugin".to_string(), "*".to_string());
        let mut host2 = locked("host", &[]);
        host2.version = "2.0.0".to_string();
        host2.dep_path = "host@2.0.0".to_string();
        for p in [plugin, utils, resolver, locked("host", &[]), host2] {
            g.packages.insert(p.dep_path.clone(), p);
        }
        let g = apply_peer_contexts(
            g,
            &PeerContextOptions {
                dedupe_peer_dependents: false,
                ..PeerContextOptions::default()
            },
        )
        .expect("peer pass");

        for (importer, host) in [("a", "host@1.0.0"), ("b", "host@2.0.0")] {
            let resolver = &g.importers[importer]
                .iter()
                .find(|dep| dep.name == "resolver")
                .expect("resolver")
                .dep_path;
            let plugin = format!("plugin@{}", g.packages[resolver].dependencies["plugin"]);
            assert!(
                plugin.starts_with(&format!("plugin@1.0.0({host})")),
                "{importer}: {resolver} uses {plugin}"
            );
        }
        let resolvers: Vec<&String> = g
            .packages
            .keys()
            .filter(|key| key.starts_with("resolver@"))
            .collect();
        assert_eq!(resolvers.len(), 2, "{resolvers:?}");
    }

    #[test]
    fn suffix_orders_peers_by_full_name_at_version_string() {
        let versioned = |name: &str, version: &str, deps: &[(&str, &str)]| LockedPackage {
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            ..locked(name, deps)
        };
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            ["editor", "monaco-editor", "react", "react-dom"]
                .iter()
                .map(|name| DirectDep {
                    name: (*name).to_string(),
                    dep_path: match *name {
                        "editor" => "editor@4.7.0".to_string(),
                        "monaco-editor" => "monaco-editor@0.57.0".to_string(),
                        _ => format!("{name}@19.3.0"),
                    },
                    dep_type: DepType::Production,
                    specifier: Some("*".to_string()),
                })
                .collect(),
        );
        let mut editor = versioned("editor", "4.7.0", &[]);
        let mut react_dom = versioned("react-dom", "19.3.0", &[]);
        for peer in ["monaco-editor", "react", "react-dom"] {
            editor
                .peer_dependencies
                .insert(peer.to_string(), "*".to_string());
        }
        react_dom
            .peer_dependencies
            .insert("react".to_string(), "*".to_string());
        for p in [
            editor,
            react_dom,
            versioned("monaco-editor", "0.57.0", &[]),
            versioned("react", "19.3.0", &[]),
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        // `react-dom@…` sorts before `react@…` because '-' < '@', matching
        // pnpm; a name-only sort would put `react` first.
        assert!(
            out.packages.contains_key(
                "editor@4.7.0(monaco-editor@0.57.0)(react-dom@19.3.0(react@19.3.0))(react@19.3.0)"
            ),
            "got keys: {:?}",
            out.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn optional_peer_binds_via_graph_scan_and_lists_under_optional_dependencies() {
        // pnpm 11 resolves an optional peer from any satisfying version
        // already in the graph (here `theme`, a cousin of `plugin`) and
        // records it under the snapshot's `optionalDependencies`.
        let mut g = graph_with_cousin_peer();
        let plugin = g.packages.get_mut("plugin@1.0.0").expect("plugin present");
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "*".to_string());
        plugin
            .peer_dependencies_meta
            .insert("theme".to_string(), PeerDepMeta { optional: true });

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        let plugin = out
            .packages
            .get("plugin@1.0.0(theme@1.0.0)")
            .expect("optional peer present in the graph takes a suffix");
        assert!(plugin.optional_dependencies.contains_key("theme"));
    }

    #[test]
    fn absorb_copies_compatible_optional_peers_and_keeps_conflicts_apart() {
        let peer_meta = PeerDepMeta { optional: true };
        let variant = |key: &str, deps: &[(&str, &str)]| {
            let mut p = LockedPackage {
                version: "1.0.0".to_string(),
                dep_path: key.to_string(),
                ..locked("vite", deps)
            };
            for peer in ["jiti", "yaml"] {
                p.peer_dependencies
                    .insert(peer.to_string(), "*".to_string());
                p.peer_dependencies_meta
                    .insert(peer.to_string(), peer_meta.clone());
            }
            p
        };
        let mut g = LockfileGraph::default();
        let keys = [
            "vite@1.0.0(jiti@1.0.0)",
            "vite@1.0.0(jiti@2.0.0)",
            "vite@1.0.0(yaml@1.0.0)",
        ];
        for (key, deps) in keys.iter().zip([
            vec![("jiti", "1.0.0")],
            vec![("jiti", "2.0.0")],
            vec![("yaml", "1.0.0")],
        ]) {
            g.packages.insert((*key).to_string(), variant(key, &deps));
        }
        let keys: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();

        absorb_compatible_optional_peers(&mut g, &keys);

        let deps = |key: &str| g.packages[key].dependencies.clone();
        let expect = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
                .collect()
        };
        assert_eq!(
            deps("vite@1.0.0(jiti@1.0.0)"),
            expect(&[("jiti", "1.0.0"), ("yaml", "1.0.0")])
        );
        assert_eq!(
            deps("vite@1.0.0(jiti@2.0.0)"),
            expect(&[("jiti", "2.0.0"), ("yaml", "1.0.0")])
        );
        // `yaml`-only absorbs the first compatible variant, never both.
        assert_eq!(
            deps("vite@1.0.0(yaml@1.0.0)"),
            expect(&[("jiti", "1.0.0"), ("yaml", "1.0.0")])
        );
        assert!(
            g.packages["vite@1.0.0(jiti@1.0.0)"]
                .optional_dependencies
                .contains_key("yaml")
        );
    }

    #[test]
    fn optional_peer_variants_absorb_each_others_compatible_peers() {
        // importer a resolves vite with `jiti`, importer b with `yaml`;
        // pnpm's dedupe-peer-dependents folds both into `(jiti)(yaml)`.
        let versioned = |name: &str| LockedPackage {
            version: "1.0.0".to_string(),
            ..locked(name, &[])
        };
        let mut vite = versioned("vite");
        for peer in ["jiti", "yaml"] {
            vite.peer_dependencies
                .insert(peer.to_string(), "*".to_string());
            vite.peer_dependencies_meta
                .insert(peer.to_string(), PeerDepMeta { optional: true });
        }
        let mut g = LockfileGraph::default();
        for (importer, peer) in [("a", "jiti"), ("b", "yaml")] {
            g.importers.insert(
                importer.to_string(),
                ["vite", peer]
                    .iter()
                    .map(|n| DirectDep {
                        name: (*n).to_string(),
                        dep_path: format!("{n}@1.0.0"),
                        dep_type: DepType::Production,
                        specifier: Some("*".to_string()),
                    })
                    .collect(),
            );
        }
        for p in [vite, versioned("jiti"), versioned("yaml")] {
            g.packages.insert(p.dep_path.clone(), p);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        let vites: Vec<&String> = out
            .packages
            .keys()
            .filter(|k| k.starts_with("vite@"))
            .collect();
        assert_eq!(vites, ["vite@1.0.0(jiti@1.0.0)(yaml@1.0.0)"]);
    }

    #[test]
    fn optional_peer_graph_scan_is_off_without_dedupe_peer_dependents() {
        let mut g = graph_with_cousin_peer();
        let plugin = g.packages.get_mut("plugin@1.0.0").expect("plugin present");
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "*".to_string());
        plugin
            .peer_dependencies_meta
            .insert("theme".to_string(), PeerDepMeta { optional: true });
        let options = PeerContextOptions {
            dedupe_peer_dependents: false,
            ..PeerContextOptions::default()
        };

        let out = apply_peer_contexts(g, &options).expect("peer pass");

        assert!(out.packages.contains_key("plugin@1.0.0"));
        assert!(!out.packages.contains_key("plugin@1.0.0(theme@1.0.0)"));
    }

    #[test]
    fn optional_peer_binds_to_provided_version_outside_declared_range() {
        // `ws` declares optional `utf-8-validate@^5`, but the root provides
        // 6.0.6. pnpm keeps the provided version in the suffix.
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            ["ws", "utf-8-validate"]
                .iter()
                .map(|name| DirectDep {
                    name: (*name).to_string(),
                    dep_path: format!("{name}@{}", if *name == "ws" { "7.5.11" } else { "6.0.6" }),
                    dep_type: DepType::Production,
                    specifier: Some("*".to_string()),
                })
                .collect(),
        );
        let mut ws = LockedPackage {
            version: "7.5.11".to_string(),
            dep_path: "ws@7.5.11".to_string(),
            ..locked("ws", &[])
        };
        ws.peer_dependencies
            .insert("utf-8-validate".to_string(), "^5.0.2".to_string());
        ws.peer_dependencies_meta
            .insert("utf-8-validate".to_string(), PeerDepMeta { optional: true });
        g.packages.insert(ws.dep_path.clone(), ws);
        let validate = LockedPackage {
            version: "6.0.6".to_string(),
            dep_path: "utf-8-validate@6.0.6".to_string(),
            ..locked("utf-8-validate", &[])
        };
        g.packages.insert(validate.dep_path.clone(), validate);

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        assert!(
            out.packages.contains_key("ws@7.5.11(utf-8-validate@6.0.6)"),
            "got keys: {:?}",
            out.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn aliased_peer_cycle_converges_with_registry_names() {
        let mut g = LockfileGraph::default();
        for (alias, real) in [("a", "real-a"), ("b", "real-b")] {
            let other = if alias == "a" { "b" } else { "a" };
            let mut pkg = LockedPackage {
                alias_of: Some(real.to_string()),
                ..locked(alias, &[])
            };
            pkg.peer_dependencies
                .insert(other.to_string(), "*".to_string());
            g.importers
                .entry(".".to_string())
                .or_default()
                .push(DirectDep {
                    name: alias.to_string(),
                    dep_path: pkg.dep_path.clone(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                });
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default())
            .expect("aliased peer cycle converges");

        assert!(out.packages.contains_key("a@1.0.0(real-b@1.0.0)"));
        assert!(out.packages.contains_key("b@1.0.0(real-a@1.0.0)"));
    }

    #[test]
    fn parent_supplying_an_aliased_peer_stays_bare() {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "parent".to_string(),
                dep_path: "parent@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let mut lib = locked("lib", &[]);
        lib.peer_dependencies
            .insert("typescript".to_string(), "*".to_string());
        let ts = LockedPackage {
            alias_of: Some("@tsc-rs/typescript".to_string()),
            ..locked("typescript", &[])
        };
        for p in [
            locked("parent", &[("lib", "1.0.0"), ("typescript", "1.0.0")]),
            lib,
            ts,
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        assert!(
            out.packages
                .contains_key("lib@1.0.0(@tsc-rs/typescript@1.0.0)")
        );
        assert!(out.packages.contains_key("parent@1.0.0"));
    }

    #[test]
    fn aliased_supplier_does_not_hide_another_version_of_its_registry_package() {
        // `compat` is `real@1`; the root provides `real@2` to `lib`, so the
        // child's `(real@2)` suffix must still reach `parent`.
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "parent".to_string(),
                    dep_path: "parent@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                },
                DirectDep {
                    name: "real".to_string(),
                    dep_path: "real@2.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("2.0.0".to_string()),
                },
            ],
        );
        let mut lib = locked("lib", &[]);
        lib.peer_dependencies
            .insert("real".to_string(), "*".to_string());
        let compat = LockedPackage {
            alias_of: Some("real".to_string()),
            ..locked("compat", &[])
        };
        let real2 = LockedPackage {
            version: "2.0.0".to_string(),
            dep_path: "real@2.0.0".to_string(),
            ..locked("real", &[])
        };
        for p in [
            locked("parent", &[("lib", "1.0.0"), ("compat", "1.0.0")]),
            lib,
            compat,
            real2,
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        assert!(
            out.packages.contains_key("parent@1.0.0(real@2.0.0)"),
            "got keys: {:?}",
            out.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn aliased_peer_suffix_uses_registry_name() {
        // `typescript` is installed as an alias of `@tsc-rs/typescript`;
        // pnpm names the registry package in the suffix, not the alias.
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            ["lib", "typescript"]
                .iter()
                .map(|name| DirectDep {
                    name: (*name).to_string(),
                    dep_path: format!("{name}@{}", if *name == "lib" { "2.1.0" } else { "0.8.0" }),
                    dep_type: DepType::Production,
                    specifier: Some("*".to_string()),
                })
                .collect(),
        );
        let mut lib = LockedPackage {
            version: "2.1.0".to_string(),
            dep_path: "lib@2.1.0".to_string(),
            ..locked("lib", &[])
        };
        lib.peer_dependencies
            .insert("typescript".to_string(), ">=4".to_string());
        g.packages.insert(lib.dep_path.clone(), lib);
        let ts = LockedPackage {
            version: "0.8.0".to_string(),
            dep_path: "typescript@0.8.0".to_string(),
            alias_of: Some("@tsc-rs/typescript".to_string()),
            ..locked("typescript", &[])
        };
        g.packages.insert(ts.dep_path.clone(), ts);

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        assert!(
            out.packages
                .contains_key("lib@2.1.0(@tsc-rs/typescript@0.8.0)"),
            "got keys: {:?}",
            out.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn peer_cycle_through_incompatible_required_peer_is_detected() {
        let mut g = LockfileGraph::default();
        // `plugin` requires `host@^2` but is still wired to `host@1`.
        let mut host = locked("host", &[("plugin", "1.0.0")]);
        host.peer_dependencies
            .insert("plugin".to_string(), "*".to_string());
        let mut plugin = locked("plugin", &[("host", "1.0.0")]);
        plugin
            .peer_dependencies
            .insert("host".to_string(), "^2".to_string());
        g.packages.insert(host.dep_path.clone(), host);
        g.packages.insert(plugin.dep_path.clone(), plugin);

        let identities = cyclic_peer_identities(&g);

        assert!(identities.contains("host@1.0.0"));
        assert!(identities.contains("plugin@1.0.0"));
    }

    #[test]
    fn peer_cycle_membership_is_per_peer_context() {
        let mut g = LockfileGraph::default();
        let host = |color: &str| {
            let dep_path = format!("host@1.0.0(color@{color})");
            let mut pkg = LockedPackage {
                dep_path,
                ..locked("host", &[])
            };
            pkg.peer_dependencies
                .insert("plugin".to_string(), "*".to_string());
            pkg
        };
        let mut plugin = locked("plugin", &[("host", "1.0.0(color@1.0.0)")]);
        plugin
            .peer_dependencies
            .insert("host".to_string(), "*".to_string());
        let mut host_one = host("1.0.0");
        host_one
            .dependencies
            .insert("plugin".to_string(), "1.0.0".to_string());
        for pkg in [host_one, host("2.0.0"), plugin] {
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }

        let identities = cyclic_peer_identities(&g);

        assert!(identities.contains("host@1.0.0(color@1.0.0)"));
        assert!(!identities.contains("host@1.0.0(color@2.0.0)"));
    }

    #[test]
    fn peer_cycle_bare_identity_applies_only_to_the_cyclic_version() {
        let mut g = LockfileGraph::default();
        let versioned = |name: &str, version: &str, peers: &[&str]| {
            let mut pkg = LockedPackage {
                version: version.to_string(),
                dep_path: format!("{name}@{version}"),
                dependencies: peers
                    .iter()
                    .map(|peer| ((*peer).to_string(), "1.0.0".to_string()))
                    .collect(),
                ..locked(name, &[])
            };
            pkg.peer_dependencies = peers
                .iter()
                .map(|peer| ((*peer).to_string(), "*".to_string()))
                .collect();
            pkg
        };
        // host@1 <-> plugin is a cycle; host@2 only peers on color and
        // plugin is never wired to it.
        let host2 = versioned("host", "2.0.0", &["color"]);
        let mut consumer = versioned("consumer", "1.0.0", &[]);
        consumer
            .dependencies
            .insert("host".to_string(), "2.0.0".to_string());
        for pkg in [
            versioned("host", "1.0.0", &["plugin"]),
            versioned("plugin", "1.0.0", &["host"]),
            host2,
            versioned("color", "1.0.0", &[]),
            consumer,
        ] {
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }
        g.importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "consumer".to_string(),
                    dep_path: "consumer@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                },
                DirectDep {
                    name: "color".to_string(),
                    dep_path: "color@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                },
            ],
        );

        let identities = cyclic_peer_identities(&g);

        assert!(identities.contains("host@1.0.0"));
        assert!(identities.contains("plugin@1.0.0"));
        assert!(!identities.contains("host@2.0.0"));
    }

    #[test]
    fn peer_cycle_providers_use_bare_identities_for_outside_consumers() {
        let mut g = LockfileGraph::default();
        for (name, peers) in [
            ("r2-host", vec!["r2-color", "r2-plugin"]),
            ("r2-plugin", vec!["r2-color", "r2-host"]),
            ("r2-consumer", vec!["r2-host"]),
            ("r2-color", vec![]),
        ] {
            let mut pkg = locked(name, &[]);
            pkg.peer_dependencies = peers
                .into_iter()
                .map(|name| (name.to_string(), "*".to_string()))
                .collect();
            g.importers
                .entry(".".to_string())
                .or_default()
                .push(DirectDep {
                    name: name.to_string(),
                    dep_path: pkg.dep_path.clone(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                });
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }
        let graph = g.clone();
        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");
        assert_eq!(
            out.packages.keys().cloned().collect::<Vec<_>>(),
            [
                "r2-color@1.0.0",
                "r2-consumer@1.0.0(r2-host@1.0.0)",
                "r2-host@1.0.0(r2-color@1.0.0)(r2-plugin@1.0.0)",
                "r2-plugin@1.0.0(r2-color@1.0.0)(r2-host@1.0.0)",
            ]
        );

        let hashed = apply_peer_contexts(
            graph,
            &PeerContextOptions {
                peers_suffix_max_length: 1,
                ..Default::default()
            },
        )
        .expect("hashed peer pass");
        // Hashes taken from pnpm 12.14.0 and 11.10.0 on the same shape.
        assert!(
            hashed
                .packages
                .contains_key("r2-consumer@1.0.0(113cafeb2fbd38e575aa85615239a287)"),
            "got keys: {:?}",
            hashed.packages.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn required_peer_still_binds_via_graph_scan() {
        // Same shape, but `theme` is a *required* peer (no meta entry):
        // the graph-wide scan still binds it, proving the narrowing above
        // is specific to optional peers and not a regression.
        let mut g = graph_with_cousin_peer();
        let plugin = g.packages.get_mut("plugin@1.0.0").expect("plugin present");
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "*".to_string());

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        assert!(
            out.packages.contains_key("plugin@1.0.0(theme@1.0.0)"),
            "a required peer should still resolve through the graph-wide scan"
        );
    }

    #[test]
    fn linked_workspace_root_peer_uses_manifest_version_and_local_target() {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "theme".to_string(),
                dep_path: "theme@link+0123456789abcdef".to_string(),
                dep_type: DepType::Production,
                specifier: Some("link:theme".to_string()),
            }],
        );
        g.importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "plugin".to_string(),
                dep_path: "plugin@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        g.packages.insert(
            "theme@link+0123456789abcdef".to_string(),
            LockedPackage {
                name: "theme".to_string(),
                version: "4.10.0".to_string(),
                dep_path: "theme@link+0123456789abcdef".to_string(),
                local_source: Some(LocalSource::Link("theme".into())),
                ..Default::default()
            },
        );
        let mut plugin = locked("plugin", &[]);
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "^4.0.0".to_string());
        plugin
            .peer_dependencies_meta
            .insert("theme".to_string(), PeerDepMeta { optional: true });
        g.packages.insert(plugin.dep_path.clone(), plugin);

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        let plugin = out
            .packages
            .get("plugin@1.0.0(theme@4.10.0)")
            .expect("linked root dependency should satisfy the peer at its manifest version");
        assert_eq!(
            plugin.dependencies.get("theme").map(String::as_str),
            Some("link+0123456789abcdef"),
            "the peer suffix uses the manifest version while the linker keeps the local target"
        );
    }

    #[test]
    fn workspace_package_peer_without_packages_entry_is_wired() {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            "apps/app".to_string(),
            vec![
                DirectDep {
                    name: "md".to_string(),
                    dep_path: "md@file+0123456789abcdef".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("file:./modules/md".to_string()),
                },
                DirectDep {
                    name: "shared".to_string(),
                    dep_path: "shared@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("workspace:*".to_string()),
                },
            ],
        );
        let mut md = locked("md", &[]);
        md.dep_path = "md@file+0123456789abcdef".to_string();
        md.local_source = Some(LocalSource::Directory("apps/app/modules/md".into()));
        md.peer_dependencies
            .insert("shared".to_string(), "*".to_string());
        g.packages.insert(md.dep_path.clone(), md);

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        let md = out
            .packages
            .get("md@file+0123456789abcdef(shared@1.0.0)")
            .expect("workspace peer should contextualize the local package");
        assert_eq!(
            md.dependencies.get("shared").map(String::as_str),
            Some("1.0.0"),
            "the edge must survive so the linker can point it at the workspace directory"
        );
    }

    #[test]
    fn registry_package_does_not_keep_workspace_peer_edge() {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            "apps/app".to_string(),
            vec![
                DirectDep {
                    name: "plugin".to_string(),
                    dep_path: "plugin@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                },
                DirectDep {
                    name: "shared".to_string(),
                    dep_path: "shared@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("workspace:*".to_string()),
                },
            ],
        );
        let mut plugin = locked("plugin", &[]);
        plugin
            .peer_dependencies
            .insert("shared".to_string(), "*".to_string());
        g.packages.insert(plugin.dep_path.clone(), plugin);

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).expect("peer pass");

        let plugin = out
            .packages
            .get("plugin@1.0.0(shared@1.0.0)")
            .expect("the peer still contextualizes the package");
        assert!(
            !plugin.dependencies.contains_key("shared"),
            "a package that may sit in the shared virtual store must not link a project-specific workspace directory"
        );
    }

    fn workspace_peer_graph() -> LockfileGraph {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            "packages/app".to_string(),
            vec![
                DirectDep {
                    name: "plugin".to_string(),
                    dep_path: "plugin@1.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                },
                DirectDep {
                    name: "react".to_string(),
                    dep_path: "react@18.2.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("workspace:*".to_string()),
                },
            ],
        );
        g.importers.insert("packages/react".to_string(), Vec::new());
        let mut plugin = locked("plugin", &[]);
        plugin
            .peer_dependencies
            .insert("react".to_string(), "^18.0.0".to_string());
        g.packages.insert(plugin.dep_path.clone(), plugin);
        g
    }

    fn workspace_links() -> PeerContextOptions {
        PeerContextOptions {
            workspace_links: BTreeMap::from([("react".to_string(), "packages/react".to_string())]),
            ..Default::default()
        }
    }

    #[test]
    fn registry_package_links_a_workspace_peer_provider() {
        let out =
            apply_peer_contexts(workspace_peer_graph(), &workspace_links()).expect("peer pass");

        let plugin = out
            .packages
            .get("plugin@1.0.0(react@18.2.0)")
            .expect("the suffix keeps the workspace package's version");
        let tail = plugin
            .dependencies
            .get("react")
            .expect("the peer edge must be wired to the workspace package");
        let link = out
            .packages
            .get(&format!("react@{tail}"))
            .expect("the edge names a package in the graph");
        assert_eq!(
            link.local_source,
            Some(LocalSource::Link("packages/react".into()))
        );
        assert_eq!(
            out.importers["packages/app"]
                .iter()
                .find(|d| d.name == "react")
                .map(|d| d.dep_path.as_str()),
            Some("react@18.2.0"),
            "the importer keeps its workspace entry"
        );
    }

    #[test]
    fn workspace_peer_link_is_stable_across_reruns() {
        let once =
            apply_peer_contexts(workspace_peer_graph(), &workspace_links()).expect("peer pass");
        let twice = apply_peer_contexts(once.clone(), &workspace_links()).expect("peer pass");

        assert_eq!(
            once.packages.keys().collect::<Vec<_>>(),
            twice.packages.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            once.packages["plugin@1.0.0(react@18.2.0)"].dependencies,
            twice.packages["plugin@1.0.0(react@18.2.0)"].dependencies
        );
    }

    #[test]
    fn workspace_link_package_does_not_satisfy_other_importers_peers() {
        let mut g = workspace_peer_graph();
        g.importers.insert(
            "packages/other".to_string(),
            vec![DirectDep {
                name: "plugin".to_string(),
                dep_path: "plugin@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let options = PeerContextOptions {
            dedupe_peer_dependents: true,
            resolve_from_workspace_root: false,
            ..workspace_links()
        };

        let out = apply_peer_contexts(g, &options).expect("peer pass");

        let unmet = detect_unmet_peers(&out);
        assert!(
            unmet.iter().any(|u| u.peer_name == "react"),
            "an importer that does not depend on the workspace package must still report the missing peer: {unmet:?}"
        );
    }

    #[test]
    fn unmet_peer_check_reads_a_linked_provider_by_version() {
        let mut g = LockfileGraph::default();
        let mut plugin = locked("plugin", &[("react", "link+0123456789abcdef")]);
        plugin
            .peer_dependencies
            .insert("react".to_string(), "^18.0.0".to_string());
        g.packages.insert(plugin.dep_path.clone(), plugin);
        let mut react = LockedPackage {
            name: "react".to_string(),
            version: "18.2.0".to_string(),
            dep_path: "react@link+0123456789abcdef".to_string(),
            local_source: Some(LocalSource::Link("packages/react".into())),
            ..Default::default()
        };
        g.packages.insert(react.dep_path.clone(), react.clone());
        assert!(detect_unmet_peers(&g).is_empty());

        react.version = "17.0.0".to_string();
        g.packages.insert(react.dep_path.clone(), react.clone());
        g.packages
            .get_mut("plugin@1.0.0")
            .expect("plugin")
            .peer_dependencies
            .insert("react".to_string(), "^18.0.0".to_string());
        let unmet = detect_unmet_peers(&g);
        assert_eq!(unmet.len(), 1);
        assert_eq!(unmet[0].found.as_deref(), Some("17.0.0"));

        react.version = "0.0.0".to_string();
        g.packages.insert(react.dep_path.clone(), react.clone());
        assert_eq!(
            detect_unmet_peers(&g).len(),
            1,
            "a manifest version of 0.0.0 is a real version and must be checked"
        );

        react.extra_meta.insert(
            aube_lockfile::EXTRA_UNKNOWN_VERSION.to_string(),
            serde_json::Value::Bool(true),
        );
        g.packages.insert(react.dep_path.clone(), react);
        assert!(
            detect_unmet_peers(&g).is_empty(),
            "a lockfile-read link has no known version, so it cannot be called a mismatch"
        );
    }

    #[test]
    fn unmet_peer_check_reads_a_tarball_provider_by_manifest_version() {
        let mut g = LockfileGraph::default();
        let mut plugin = locked("plugin", &[("react", "file+0123456789abcdef")]);
        plugin
            .peer_dependencies
            .insert("react".to_string(), "^18.0.0".to_string());
        g.packages.insert(plugin.dep_path.clone(), plugin);
        let mut react = LockedPackage {
            name: "react".to_string(),
            version: "18.3.1-custom.1".to_string(),
            dep_path: "react@file+0123456789abcdef".to_string(),
            local_source: Some(LocalSource::Tarball("react.tgz".into())),
            ..Default::default()
        };
        g.packages.insert(react.dep_path.clone(), react.clone());
        assert!(detect_unmet_peers(&g).is_empty());

        react.version = "17.0.0".to_string();
        g.packages.insert(react.dep_path.clone(), react.clone());
        let unmet = detect_unmet_peers(&g);
        assert_eq!(unmet.len(), 1);
        assert_eq!(unmet[0].found.as_deref(), Some("17.0.0"));

        // A lockfile that lists the package under its specifier and
        // records no version.
        react.version = "file:react.tgz".to_string();
        g.packages.insert(react.dep_path.clone(), react);
        assert!(detect_unmet_peers(&g).is_empty());
    }

    #[test]
    fn tarball_ancestor_satisfies_a_peer_over_the_packages_own_dependency() {
        let mut g = LockfileGraph::default();
        let tarball = LockedPackage {
            name: "react".to_string(),
            version: "18.3.1-custom.1".to_string(),
            dep_path: "react@file+0123456789abcdef".to_string(),
            local_source: Some(LocalSource::Tarball("react.tgz".into())),
            ..Default::default()
        };
        let mut plugin = locked("plugin", &[("react", "1.0.0")]);
        plugin
            .peer_dependencies
            .insert("react".to_string(), "^18.0.0 || ^1.0.0".to_string());
        g.importers.insert(
            ".".to_string(),
            [("plugin", "plugin@1.0.0"), ("react", &tarball.dep_path)]
                .map(|(name, dep_path)| DirectDep {
                    name: name.to_string(),
                    dep_path: dep_path.to_string(),
                    dep_type: DepType::Production,
                    specifier: None,
                })
                .to_vec(),
        );
        for pkg in [plugin, locked("react", &[]), tarball] {
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default()).unwrap();
        let plugin = &out.packages["plugin@1.0.0(react@file+0123456789abcdef)"];
        assert_eq!(plugin.dependencies["react"], "file+0123456789abcdef");
    }
}
