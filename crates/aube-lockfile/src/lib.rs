pub mod bun;
pub mod dep_path_filename;
mod drift;
pub mod graph_hash;
mod io;
pub mod merge;
pub mod npm;
mod override_match;
pub mod package_files;
pub mod pnpm;
mod source;
pub mod yarn;

pub use drift::DriftStatus;
pub use io::{
    Error, LockfileKind, ParseOptions, active_lockfile_has_conflict_markers,
    active_lockfile_has_conflict_markers_selecting, active_lockfile_path_selecting,
    aube_lock_filename, build_canonical_map, detect_existing_lockfile_kind,
    detect_existing_lockfile_kind_selecting, fill_local_package_versions, parse_for_import,
    parse_json, parse_lockfile, parse_lockfile_selecting, parse_lockfile_with_kind,
    parse_lockfile_with_kind_and_options, parse_lockfile_with_kind_and_options_selecting,
    parse_lockfile_with_kind_selecting, parse_lockfile_with_project_root, pnpm_lock_filename,
    read_lockfile, write_lockfile, write_lockfile_as, write_lockfile_as_with_project_root,
    write_lockfile_preserving_existing,
};
pub(crate) use io::{atomic_write_lockfile, current_git_branch};
pub use merge::{MergeReport, merge_branch_lockfiles};
pub use override_match::{importer_relative_override, target_package_name};
pub(crate) use source::normalize_git_fragment;
pub use source::{
    GitSource, HostedGit, HostedGitHost, LocalSource, RemoteTarballSource, dep_edge_key,
    file_dep_path, git_commits_match, parse_git_spec, parse_hosted_git, resolve_dep_edge,
    shared_local_dep_path,
};

pub(crate) const EXTRA_PRESERVE_TARBALL_URL: &str = "__aube_preserve_tarball_url";
/// Internal `extra_meta` key holding a yarn v1 block's verbatim `resolved`
/// string (tarball URL plus `#sha1` fragment) so a rewrite keeps it.
pub(crate) const EXTRA_YARN_RESOLVED: &str = "__aube_yarn_resolved";
/// Set on a yarn classic entry whose every spec names a direct source (a
/// tarball URL, git, or a local path or generator) rather than a registry
/// range. Yarn classic records such a dependency with no `local_source`.
pub(crate) const EXTRA_YARN_DIRECT_SOURCE: &str = "__aube_yarn_direct_source";
/// The registry package a yarn classic registry block locks, when that block
/// shares its name and version with a direct-source block read first, whose
/// fields the entry keeps.
pub(crate) const EXTRA_YARN_REGISTRY_NAME: &str = "__aube_yarn_registry_name";
/// Internal `extra_meta` key holding the registry's hex `dist.shasum`, which
/// the yarn v1 writer appends to a new entry's `resolved` URL as `#<sha1>`.
pub const EXTRA_REGISTRY_SHASUM: &str = "__aube_registry_shasum";
/// Internal `extra_meta` marker on a `link:` package read from a lockfile,
/// whose `version` is a `0.0.0` placeholder because the lockfile does not
/// record the target manifest's version. Writers never emit it.
pub const EXTRA_UNKNOWN_VERSION: &str = "__aube_unknown_version";
/// Internal `extra_meta` marker behind
/// [`LockedPackage::declared_dependencies_known`]. Writers never emit it.
pub(crate) const EXTRA_DECLARED_DEPENDENCIES_KNOWN: &str = "__aube_declared_dependencies_known";
/// Internal `extra_meta` key holding a package-lock.json entry's `funding`
/// value verbatim (`type` keys and arrays included), so the npm writer
/// re-emits it instead of the URL-only form `funding_url` models.
pub(crate) const EXTRA_NPM_FUNDING: &str = "__aube_npm_funding";

/// `LockedPackage::extra_meta` key holding yarn berry blocks the parser
/// skipped but the writer must re-emit verbatim (the `builtin<compat/…>`
/// patch entries yarn adds for `typescript`, `resolve` and `fsevents`).
pub(crate) const EXTRA_YARN_BERRY_METADATA: &str = "__aube_yarn_berry_metadata";

/// `LockedPackage::extra_meta` key holding a berry block's `conditions:`
/// value (`os=darwin & cpu=arm64`), written back verbatim.
pub(crate) const EXTRA_YARN_BERRY_CONDITIONS: &str = "__aube_yarn_berry_conditions";

pub(crate) const EXTRA_YARN_BERRY_PRESERVED_BLOCKS: &str = "__aube_yarn_berry_preserved_blocks";

use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet};

/// Most npm packages declare zero or one entry in `os`, `cpu`,
/// `libc`. Two inline `SmallVec` slots cover empty on construction
/// (zero heap alloc) and one-entry push (still zero heap) for ~99%
/// of lockfile entries.
pub type PlatformList = SmallVec<[String; 2]>;

/// Represents a resolved dependency graph from any lockfile format.
#[derive(Debug, Clone, Default)]
pub struct LockfileGraph {
    /// Direct dependencies of the root project (and workspace packages).
    /// Key: importer path (e.g., "." for root), Value: list of (name, version) pairs.
    pub importers: BTreeMap<String, Vec<DirectDep>>,
    /// All resolved packages.
    pub packages: BTreeMap<String, LockedPackage>,
    /// Per-graph settings that round-trip through the lockfile header
    /// (pnpm v9's `settings:` block). Don't affect graph structure;
    /// stamped into the YAML when writing and read back when parsing,
    /// so subsequent installs see the same resolution-mode state.
    pub settings: LockfileSettings,
    /// Dependency overrides recorded in pnpm-lock.yaml's top-level
    /// `overrides:` block. Map of raw selector key → version specifier
    /// (or `npm:` alias). Keys are the user's verbatim selector
    /// strings — bare name, `foo>bar`, `foo@<2`, `**/foo`, or any
    /// combination. Round-tripped so subsequent installs can detect
    /// override drift on a string-compare of the key+value without
    /// re-running the resolver. The resolver parses these into
    /// `override_rule::OverrideRule`s at the start of each resolve
    /// pass.
    pub overrides: BTreeMap<String, String>,
    /// pnpm's top-level `packageExtensionsChecksum:` — a `sha256-`
    /// prefixed `object-hash` of the effective `packageExtensions`
    /// config. Lets pnpm detect that the extensions changed (and the
    /// graph must be re-resolved) without re-reading every manifest.
    /// `None` when there are no package extensions (pnpm omits the
    /// field). Only the pnpm reader/writer touches this; other formats
    /// leave it `None`. Computed via
    /// [`pnpm::package_extensions_checksum`].
    pub package_extensions_checksum: Option<String>,
    /// pnpm's top-level `pnpmfileChecksum:` — a `sha256-` prefixed hash
    /// of the local pnpmfile contents (CRLF-normalized). Lets pnpm
    /// detect that a `.pnpmfile.cjs`/`.mjs` hook changed without
    /// re-running it. `None` when no local pnpmfile participates (pnpm
    /// omits the field). pnpm-only, like `package_extensions_checksum`.
    /// Computed via [`pnpm::pnpmfile_checksum`].
    pub pnpmfile_checksum: Option<String>,
    /// Names listed in the root manifest's `pnpm.ignoredOptionalDependencies`.
    /// The resolver drops entries in this set from every `optionalDependencies`
    /// map before enqueueing, matching pnpm's read-package hook. Round-tripped
    /// through pnpm-lock.yaml's top-level `ignoredOptionalDependencies:` list
    /// so drift detection can notice when the user edits the field.
    pub ignored_optional_dependencies: BTreeSet<String>,
    /// Per-package publish timestamps, keyed by canonical `name@version`
    /// (no peer suffix). Round-trips through pnpm-lock.yaml's top-level
    /// `time:` block so `--resolution-mode=time-based` can compute a
    /// `publishedBy` cutoff from packages already in the lockfile
    /// without re-fetching packuments.
    pub times: BTreeMap<String, String>,
    /// Optional dependencies the resolver intentionally skipped on the
    /// platform that wrote this lockfile (either filtered by
    /// `os`/`cpu`/`libc`, or named in
    /// `pnpm.ignoredOptionalDependencies`). Keyed by importer path,
    /// inner map is name → specifier captured from `package.json` at
    /// resolve time.
    ///
    /// Drift detection uses this to distinguish "user just added a new
    /// optional dep" (which is real drift) from "this optional was
    /// already considered and consciously dropped on this platform"
    /// (which is *not* drift). Without it, every `--frozen-lockfile`
    /// install on a platform that skipped a fixture would hard-fail.
    pub skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>>,
    /// Resolved catalog entries, mirroring pnpm v9's top-level
    /// `catalogs:` block. Outer key is the catalog name (`default` for
    /// the unnamed `catalog:` field in `pnpm-workspace.yaml`); inner key
    /// is the package name. Each entry pairs the original specifier
    /// from the workspace catalog with the version the resolver chose
    /// for it. Round-tripped through the lockfile so drift detection
    /// can fire when a catalog spec changes without re-resolving.
    pub catalogs: BTreeMap<String, BTreeMap<String, CatalogEntry>>,
    /// bun's top-level `configVersion` — a second format counter bun
    /// added alongside `lockfileVersion` to track its own config-
    /// schema changes. Only the bun parser/writer ever touches this;
    /// other formats leave it `None`. Round-tripping the parsed
    /// value keeps the writer from silently downgrading the field
    /// (e.g. from `2` back to `1`) when bun bumps it in a future
    /// release.
    pub bun_config_version: Option<u32>,
    /// Top-level `patchedDependencies:` block mirrored by bun 1.1+ and
    /// pnpm 9+. Key: selector (`lodash@4.17.21`); value is the relative
    /// patch path for bun/fresh resolution or pnpm's patch-content hash
    /// when parsed from a pnpm lockfile. The pnpm writer resolves paths
    /// to hashes before serializing.
    pub patched_dependencies: BTreeMap<String, String>,
    /// Top-level `trustedDependencies:` block (bun) — a package-name
    /// allowlist for lifecycle script execution. Preserved so
    /// re-emitting a bun.lock doesn't strip the allowlist and cause
    /// subsequent installs to skip scripts the user explicitly
    /// approved.
    ///
    /// Kept as a `Vec` (not a set) so bun's original order round-trips
    /// byte-identically; bun emits the list in insertion order. The
    /// parser is responsible for deduping if the source lockfile
    /// carried a duplicate.
    pub trusted_dependencies: Vec<String>,
    /// Pinned runtimes (pnpm 10.14+ `devEngines.runtime` recording),
    /// keyed by runtime name (`node`). pnpm models a pinned runtime as
    /// a synthetic importer dep whose specifier/version carry a
    /// `runtime:` prefix plus a `packages:` entry keyed
    /// `<name>@runtime:<version>` holding a `variations` resolution
    /// with one downloadable artifact per platform. aube lifts that
    /// encoding into this typed map on parse and re-emits the pnpm
    /// shape on write (aube-lock.yaml and pnpm-lock.yaml share the
    /// writer). Foreign formats (npm/yarn/bun) have no runtime shape:
    /// their parsers leave this empty and their writers skip it.
    pub runtimes: BTreeMap<String, RuntimePin>,
    /// Top-level lockfile fields that aren't explicitly modeled on
    /// `LockfileGraph`. Populated by per-format parsers on best-effort
    /// basis so the writer can re-emit blocks a future lockfile
    /// version might add (or ones we haven't promoted to typed fields
    /// yet) without silently stripping them on round-trip. Each
    /// parser/writer is responsible for emitting values in its
    /// format's native serialization.
    pub extra_fields: BTreeMap<String, serde_json::Value>,
    /// Per-workspace-importer extras keyed by importer path (`""` for
    /// root in bun, `"."` for others). Stores anything in the
    /// workspace entry the typed model doesn't capture so a parse/
    /// write cycle doesn't drop fields the user (or bun) wrote there.
    pub workspace_extra_fields: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// One entry in a lockfile catalog: the workspace-declared range and the
/// resolved version. Mirrors pnpm v9's `catalogs:` block exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub specifier: String,
    pub version: String,
}

/// A pinned runtime (Node.js) recorded in the lockfile. Mirrors pnpm
/// 10.14+'s `devEngines.runtime` encoding: the manifest's requested
/// range plus the exact resolved version, and one downloadable
/// artifact per supported platform so any machine reading the
/// lockfile can fetch the same release without re-resolving.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimePin {
    /// The requested range from `devEngines.runtime.version`, without
    /// the `runtime:` prefix pnpm adds in the importer entry
    /// (`"^24.4.0"`).
    pub specifier: String,
    /// Exact resolved version (`"24.4.1"`).
    pub version: String,
    /// Whether the importer entry sits under `devDependencies`
    /// (devEngines-sourced pins do; pnpm only emits this form today).
    pub dev: bool,
    /// `hasBin` flag on the packages entry — always true for real
    /// runtime pins; round-tripped for byte fidelity.
    pub has_bin: bool,
    /// Per-platform artifacts from the `variations` resolution.
    pub variants: Vec<RuntimeVariant>,
}

impl RuntimePin {
    /// The variant whose target list matches `(os, cpu, libc)`. `libc`
    /// follows pnpm's convention: `Some("musl")` matches only
    /// musl-tagged targets; `None` matches targets without a libc tag.
    pub fn variant_for(&self, os: &str, cpu: &str, libc: Option<&str>) -> Option<&RuntimeVariant> {
        self.variants.iter().find(|v| {
            v.targets
                .iter()
                .any(|t| t.os == os && t.cpu == cpu && t.libc.as_deref() == libc)
        })
    }
}

/// One platform-specific artifact inside a runtime pin's `variations`
/// resolution. Field set mirrors pnpm's `BinaryResolution` +
/// `PlatformAssetResolution` pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeVariant {
    /// Platforms this artifact serves (usually exactly one).
    pub targets: Vec<RuntimeTarget>,
    /// `"tarball"` or `"zip"`.
    pub archive: String,
    /// Download URL for the artifact.
    pub url: String,
    /// SRI integrity (`sha256-<base64>` — Node publishes SHA-256
    /// checksums for release artifacts).
    pub integrity: String,
    /// Executable map. pnpm writes either a bare string (`bin/node`,
    /// meaning the `node` bin) or a `name → path` map; both parse into
    /// this struct and the original shape round-trips via
    /// [`Self::bin_is_bare_string`].
    pub bin: BTreeMap<String, String>,
    /// True when the source lockfile wrote `bin:` as a bare string;
    /// preserved so a parse/write cycle stays byte-identical.
    pub bin_is_bare_string: bool,
    /// Top-level directory to strip when extracting (pnpm sets this on
    /// zip archives, whose entries are rooted at
    /// `node-v<V>-win-<arch>/`).
    pub prefix: Option<String>,
}

/// One `(os, cpu, libc)` triple a runtime variant targets. Values use
/// Node's `process.platform` / `process.arch` vocabulary (`win32`,
/// `darwin`, `linux`; `x64`, `arm64`), with `libc: Some("musl")` only
/// on musl builds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeTarget {
    pub os: String,
    pub cpu: String,
    pub libc: Option<String>,
}

/// A `pnpm-lock.yaml` format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PnpmLockfileFormat {
    /// `lockfileVersion: '9.0'`, the format of pnpm 9 and newer.
    V9,
    /// `lockfileVersion: '13.0'`, pnpm's experimental format
    /// (`lockfile.format: v13` in `pnpm-workspace.yaml`).
    V13,
}

/// Per-graph settings that mirror pnpm v9's `settings:` header.
/// Extend as more knobs become round-trip-aware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockfileSettings {
    /// pnpm's `auto-install-peers` — when false the resolver leaves
    /// unmet peers alone (just warns) instead of dragging them in.
    pub auto_install_peers: bool,
    /// pnpm's `exclude-links-from-lockfile` — not yet honored by aube
    /// but round-tripped for lockfile compatibility.
    pub exclude_links_from_lockfile: bool,
    /// pnpm's `lockfile-include-tarball-url` — when true the writer
    /// emits the full registry tarball URL in each package's
    /// `resolution.tarball:` field alongside `integrity:`. Makes the
    /// lockfile self-contained so air-gapped installs don't need to
    /// derive the URL from `.npmrc`. Round-tripped through the
    /// `settings:` header so it survives parse/write cycles without
    /// re-reading `.npmrc`.
    pub lockfile_include_tarball_url: bool,
    /// The format to write a `pnpm-lock.yaml` in: pnpm's `lockfile.format`
    /// setting, or the format the graph was read from. `None` keeps the
    /// format of the file being replaced, and writes a new file at v9.
    /// Not recorded in the lockfile, and ignored for `aube-lock.yaml`,
    /// which is always v9.
    pub pnpm_lockfile_format: Option<PnpmLockfileFormat>,
    /// Every other `settings:` entry (`dedupePeers`,
    /// `injectWorkspacePackages`, `peersSuffixMaxLength`, …). Fresh
    /// resolves fill this from the current configuration; a parsed
    /// pnpm lockfile carries whatever the file recorded.
    pub extra: BTreeMap<String, serde_json::Value>,
    /// Set on settings derived from configuration when the resolution
    /// snapshot in `extra` is there only because `lockfile.format` is
    /// `v13`, not because `lockfile.includeResolutionSettings` asked for
    /// it. Drift checking then leaves a v9 lockfile alone, as the format
    /// applies when the lockfile is written.
    pub resolution_snapshot_implicit: bool,
}

impl Default for LockfileSettings {
    fn default() -> Self {
        Self {
            auto_install_peers: true,
            exclude_links_from_lockfile: false,
            lockfile_include_tarball_url: false,
            pnpm_lockfile_format: None,
            extra: BTreeMap::new(),
            resolution_snapshot_implicit: false,
        }
    }
}

/// `settings:` keys aube derives from the current configuration on every
/// resolve. The pnpm writer never copies these from the lockfile being
/// replaced, so a config change (or reset to default) is reflected.
pub const DERIVED_PNPM_SETTING_KEYS: &[&str] = &[
    "addMissingPeerTypes",
    "autoDedupe",
    "dedupeInjectedDeps",
    "dedupePeerDependents",
    "dedupePeers",
    "injectWorkspacePackages",
    "linkWorkspacePackages",
    "peersSuffixMaxLength",
];

/// A direct dependency of a workspace importer.
#[derive(Debug, Clone)]
pub struct DirectDep {
    pub name: String,
    /// The dep_path key in the lockfile (e.g., "is-odd@3.0.1")
    pub dep_path: String,
    pub dep_type: DepType,
    /// The specifier as written in package.json at the time the lockfile was
    /// generated (e.g., `"^4.17.0"`). Used by drift detection to compare against
    /// the current manifest. Populated by formats that record it
    /// (pnpm importers and npm root/workspace package entries).
    pub specifier: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepType {
    Production,
    Dev,
    Optional,
}

/// Render a `DepType` as the matching `package.json` field name
/// (`dependencies` / `devDependencies` / `optionalDependencies`).
/// Single source of truth so drift diagnostics, install summaries,
/// the `outdated` / `why` / `deprecations` renderers, and the
/// `outdated --json` shape all agree on the spelling.
pub fn dep_type_label(dt: DepType) -> &'static str {
    match dt {
        DepType::Production => "dependencies",
        DepType::Dev => "devDependencies",
        DepType::Optional => "optionalDependencies",
    }
}

/// A single resolved package in the lockfile.
///
/// The `dependencies` map keys are dep names and values are the dependency's
/// dep_path *tail* — i.e. the string that follows `<name>@`. For a plain
/// package this is just the version (`"4.17.21"`); for a package with its
/// own peer context it includes the suffix (`"18.2.0(prop-types@15.8.1)"`).
/// Combining the key with its value reproduces the full dep_path (which is
/// also the key in `LockfileGraph.packages`).
#[derive(Debug, Clone, Default)]
pub struct LockedPackage {
    /// Package name (e.g., "lodash")
    pub name: String,
    /// Exact resolved version (e.g., "4.17.21")
    pub version: String,
    /// Integrity hash (e.g., "sha512-...")
    pub integrity: Option<String>,
    /// Fingerprint of the extracted file tree, committed only in
    /// `aube-lock.yaml`. See [`package_files`].
    pub files: Option<package_files::PackageFiles>,
    /// Dependencies of this package (name -> dep_path tail, see struct docs)
    pub dependencies: BTreeMap<String, String>,
    /// Optional dependency edges for this package. Active optional edges are
    /// also mirrored in `dependencies` so graph walks and the linker continue
    /// to see them; this separate map lets platform filtering prune optional
    /// edges without touching regular dependencies.
    pub optional_dependencies: BTreeMap<String, String>,
    /// Peer dependency ranges as *declared* by the package (from its
    /// package.json / packument). These are the constraints; the resolved
    /// versions live in `dependencies` after the peer-context pass runs.
    pub peer_dependencies: BTreeMap<String, String>,
    /// `peerDependenciesMeta` entries, keyed by peer name.
    pub peer_dependencies_meta: BTreeMap<String, PeerDepMeta>,
    /// The dep_path key used in the lockfile. For packages with resolved
    /// peer contexts this includes the suffix, e.g.
    /// `"styled-components@6.1.0(react@18.2.0)"`.
    pub dep_path: String,
    /// Set for non-registry packages (those installed via `file:` or
    /// `link:` specifiers). `None` for the common case of a package
    /// resolved from an npm registry, where `integrity` is the full
    /// record of where the bits came from.
    pub local_source: Option<LocalSource>,
    /// `os` / `cpu` / `libc` arrays from the package's manifest. Used
    /// by the resolver to filter optional deps that can't run on the
    /// current (or user-overridden) platform. Empty arrays mean no
    /// constraint.
    pub os: PlatformList,
    pub cpu: PlatformList,
    pub libc: PlatformList,
    /// Names declared in the package's own `bundledDependencies`. These
    /// ship inside the parent tarball's `node_modules/`, so the resolver
    /// neither fetches nor recurses into them, and the linker avoids
    /// creating sibling symlinks that would shadow the bundled tree.
    /// An empty Vec means "no bundled deps"; `None` is kept as a
    /// distinct value only inside the resolver and collapsed to empty
    /// here because the lockfile round-trip doesn't need to preserve
    /// the "unset" vs "empty list" distinction.
    pub bundled_dependencies: Vec<String>,
    /// Full registry tarball URL for registry-sourced packages. Only
    /// populated when `LockfileSettings::lockfile_include_tarball_url`
    /// is active on this graph; otherwise `None` and the lockfile
    /// writer derives the URL at fetch time from the configured
    /// registry. `local_source`-backed packages (file:, link:, git:,
    /// remote tarball) already carry their own URL via `LocalSource`
    /// and don't populate this field.
    pub tarball_url: Option<String>,
    /// pnpm `resolution.gitHosted` for registry-keyed packages. Remote
    /// tarball sources carry the same flag on `RemoteTarballSource`,
    /// but registry entries keep `local_source: None`, so this field
    /// preserves third-party pnpm lockfiles that mark registry-shaped
    /// tarballs as hosted git.
    pub registry_git_hosted: bool,
    /// For npm-alias deps (`"h3-v2": "npm:h3@2.0.1-rc.20"`): the real
    /// package name on the registry (`"h3"`). `None` means the entry
    /// is not aliased and `name` already holds the registry name.
    ///
    /// Install semantics when `Some(real)`:
    /// - `name` is the *alias* — that's the folder under `node_modules/`,
    ///   the symlink name for transitive deps, and the key every package
    ///   that declares this dep refers to.
    /// - `alias_of` is the real package name used for tarball URL lookup,
    ///   store index keying, and packument fetches.
    /// - `version` is the real resolved version.
    ///
    /// `registry_name()` returns the right name for registry IO; every
    /// call site that talks to the registry or the CAS uses that helper.
    pub alias_of: Option<String>,
    /// Yarn berry's `checksum:` field, preserved verbatim when parsing a
    /// yarn 2+ lockfile (e.g. `"10c0/<blake2b-hex>"`). The format is
    /// yarn-specific — it uses a yarn-chosen hash family prefixed with
    /// the `cacheKey` that produced it — and doesn't share a hash
    /// algorithm with `integrity` (sha-512). When re-emitting a yarn
    /// berry lockfile we write this field back as-is; packages that
    /// didn't come through a berry parse (e.g. freshly-resolved entries
    /// in a new install) leave this `None` and the writer omits the
    /// `checksum:` field, which berry tolerates at the default
    /// `checksumBehavior: throw` when the cache is fresh.
    pub yarn_checksum: Option<String>,
    /// `engines:` from the package's manifest, round-tripped through
    /// the lockfile so pnpm-style writers can emit the same flow-form
    /// `engines: {node: '>=8'}` line pnpm writes. Empty map means
    /// "no engines declared" — the writer skips the field entirely.
    pub engines: BTreeMap<String, String>,
    /// `bin:` map from the package's manifest, normalized to
    /// `name → path`. An empty map means "no bins declared".
    ///
    /// pnpm-style writers derive `hasBin: true` from
    /// `!bin.is_empty()` (they don't preserve the names/paths); bun's
    /// format emits the full map on the package's meta block. Keeping
    /// the map here lets both writers render byte-identical output
    /// without an extra tarball-level re-parse.
    pub bin: BTreeMap<String, String>,
    /// Dependency ranges as declared in this package's own
    /// `package.json` — keyed by dep name, values are the raw
    /// specifiers (`"^4.1.0"`, `"~1.1.4"`, `"workspace:*"`, …).
    ///
    /// Distinct from [`Self::dependencies`], which stores the
    /// *resolved* dep_path tail (`"4.3.0"`). npm / yarn / bun
    /// lockfiles preserve the declared ranges on every nested
    /// package entry — rewriting them to the resolved pins is the
    /// biggest source of round-trip churn against those formats. This
    /// map lets writers emit the declared range when available and
    /// fall back to the resolved pin otherwise (e.g. when the source
    /// lockfile was pnpm, whose `snapshots:` only carries pins).
    ///
    /// Writers fall back to pins for a name missing here; whether a
    /// missing name is known not to be declared is
    /// [`Self::declared_dependencies_known`].
    /// Covers production *and* optional dependencies in one map since
    /// a package can't declare the same name twice across those
    /// sections.
    pub declared_dependencies: BTreeMap<String, String>,
    /// Package's `license` field, collapsed to the simple string
    /// form. Round-tripped so npm's lockfile keeps its per-entry
    /// `"license": "MIT"` line; pnpm / yarn / bun don't record
    /// licenses and leave this `None` on parse.
    pub license: Option<String>,
    /// Package's funding URL, extracted from whatever shape the
    /// manifest's `funding:` field took (string / object / array).
    /// Round-tripped so npm's lockfile keeps its per-entry
    /// `"funding": {"url": "…"}` block.
    pub funding_url: Option<String>,
    /// pnpm `snapshots:` `optional: true` flag, marking a package
    /// reachable only through optional edges (typically platform-
    /// specific binaries like `@reflink/reflink-darwin-arm64`). pnpm
    /// uses this on the next install to decide whether the entry
    /// should be skipped on a non-matching platform; dropping it on
    /// round-trip would let pnpm treat the package as required.
    /// Always `false` outside the pnpm parse/write path.
    pub optional: bool,
    /// pnpm `snapshots:` `transitivePeerDependencies:` list — peer
    /// names that bubble up transitively through this package. pnpm
    /// reads it during hoisting and as a resolver staleness signal
    /// (`resolveDependencies.ts`'s non-zero-length check); a missing
    /// list looks like a graph change and triggers needless re-
    /// resolution on the next pnpm install. Empty outside the pnpm
    /// parse/write path. Fresh resolves leave this empty too — pnpm
    /// recomputes it from the graph during `resolvePeers` when needed.
    pub transitive_peer_dependencies: Vec<String>,
    /// Per-package-meta extras preserved verbatim from the source
    /// lockfile. Captures fields the typed model doesn't yet cover
    /// (`deprecated`, `hasInstallScript`, bun's `optionalPeers`, and
    /// anything a future lockfile bump adds) so a parse/write cycle
    /// doesn't drop them. Each format's writer re-emits what makes
    /// sense there — bun inlines the extras back on the package-entry
    /// meta object, pnpm / yarn / npm currently ignore them. Also
    /// holds aube's internal `__aube_*` markers, which writers skip.
    pub extra_meta: BTreeMap<String, serde_json::Value>,
}

impl LockedPackage {
    /// True only when the source recorded every `dependencies` and
    /// `optionalDependencies` name in [`Self::declared_dependencies`],
    /// so a name missing from it is known not to be declared. False
    /// by default, which keeps writers conservative.
    pub fn declared_dependencies_known(&self) -> bool {
        self.extra_meta
            .contains_key(EXTRA_DECLARED_DEPENDENCIES_KNOWN)
    }

    /// Mark [`Self::declared_dependencies`] as the package's full
    /// declared set (see [`Self::declared_dependencies_known`]).
    pub fn with_declared_dependencies_known(mut self) -> Self {
        self.extra_meta.insert(
            EXTRA_DECLARED_DEPENDENCIES_KNOWN.to_string(),
            serde_json::Value::Bool(true),
        );
        self
    }

    /// The package name to use for registry / store operations — the real
    /// name behind an npm-alias when aliased, otherwise just `name`. Used
    /// at every site that derives a tarball URL, a packument URL, or an
    /// aube-store cache key so aliased entries hit the actual package
    /// instead of the alias-qualified name.
    pub fn registry_name(&self) -> &str {
        self.alias_of.as_deref().unwrap_or(&self.name)
    }

    /// The registry package whose release `version` this entry locks, or
    /// `None` for a git, tarball, directory or generated dependency that only
    /// shares a name and version with a registry release. Most lockfiles
    /// record those sources in `local_source`; yarn classic does not, so its
    /// reader marks an entry whose specs all name a direct source. A registry
    /// tarball URL in an unusual layout (GitHub Packages, say) is still a
    /// registry release.
    pub fn locked_registry_name(&self) -> Option<&str> {
        if self.local_source.is_some() {
            return None;
        }
        if let Some(name) = self
            .extra_meta
            .get(EXTRA_YARN_REGISTRY_NAME)
            .and_then(|v| v.as_str())
        {
            return Some(name);
        }
        (!self.extra_meta.contains_key(EXTRA_YARN_DIRECT_SOURCE)).then(|| self.registry_name())
    }

    /// Canonical `"name@version"` key used as a handle in patches,
    /// approve-builds prompts, lockfile canonical maps, and display
    /// paths. Not the dep-path — that includes peer-context suffixes.
    pub fn spec_key(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }

    /// Peer-free package identity, retaining the registry target of a colliding alias.
    pub fn canonical_dep_path(&self) -> String {
        if self.alias_of.is_some() && self.dep_path.starts_with(&format!("{}@npm:", self.name)) {
            self.dep_path
                .split('(')
                .next()
                .unwrap_or(&self.dep_path)
                .to_string()
        } else {
            self.spec_key()
        }
    }

    /// Resolve a patch entry for this package from a `name@version`-keyed
    /// map, returning the matched key alongside the value.
    ///
    /// Tries the alias-qualified [`Self::spec_key`] first, then falls
    /// back to the registry identity (`registry_name()@version`).
    /// `patchedDependencies` are declared against the *real* package
    /// name, so an npm-aliased entry (`"odd-alias": "npm:is-odd@3.0.1"`)
    /// carries `name = "odd-alias"` while the patch is keyed
    /// `is-odd@3.0.1`; the fallback is what lets the patch reach the
    /// aliased install. Mirrors pnpm, which resolves patches on the
    /// resolved manifest name and keeps no separate alias node.
    pub fn lookup_patch<'a, V>(&self, map: &'a BTreeMap<String, V>) -> Option<(String, &'a V)> {
        let spec_key = self.spec_key();
        if let Some(value) = map.get(&spec_key) {
            return Some((spec_key, value));
        }
        let registry_key = format!("{}@{}", self.registry_name(), self.version);
        if registry_key != spec_key
            && let Some(value) = map.get(&registry_key)
        {
            return Some((registry_key, value));
        }
        None
    }

    /// Exact approval key for non-registry package sources.
    ///
    /// Name-wide build approvals are only trustworthy for packages
    /// fetched from a registry. Source-backed entries need to be
    /// approved by their source identity as pnpm records it in
    /// lockfile keys / `allowBuilds` placeholders.
    pub fn source_approval_key(&self) -> Option<String> {
        self.local_source
            .as_ref()
            .map(|source| format!("{}@{}", self.registry_name(), source.specifier()))
    }

    /// Repository-wide approval key for a Git-backed package source.
    ///
    /// Unlike [`Self::source_approval_key`], this deliberately omits the
    /// resolved commit. It is only used for an explicit `allowBuilds`
    /// `git+<repository>` rule, never for package-name approval.
    pub fn git_repository_approval_key(&self) -> Option<String> {
        let LocalSource::Git(git) = self.local_source.as_ref()? else {
            return None;
        };
        Some(format!(
            "{}@git+{}",
            self.registry_name(),
            git.url.strip_prefix("git+").unwrap_or(&git.url)
        ))
    }

    /// Declared peer ranges with pnpm's meta-only peers folded in as `*`.
    ///
    /// pnpm records a `peerDependencies: { x: '*' }` entry for every
    /// `peerDependenciesMeta` key a package ships without an explicit
    /// range (debug's optional `supports-color`, typescript-eslint's
    /// optional `typescript`, …). This returns `peer_dependencies` with
    /// those meta-only keys added as `*` — both what the pnpm writer emits
    /// in `packages:` and the "declared peers" set the transitive-peer
    /// pass subtracts resolved deps from. Centralizing the rule keeps the
    /// writer and the resolver's transitive-peer pass from drifting.
    pub fn peer_dependencies_with_meta_defaults(&self) -> BTreeMap<String, String> {
        let mut deps = self.peer_dependencies.clone();
        for name in self.peer_dependencies_meta.keys() {
            deps.entry(name.clone()).or_insert_with(|| "*".to_string());
        }
        deps
    }
}

#[cfg(test)]
mod locked_package_tests {
    use super::*;
    use std::path::PathBuf;

    fn pkg() -> LockedPackage {
        LockedPackage {
            files: None,
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-abc".to_string()),
            dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            dep_path: "pkg@1.0.0".to_string(),
            local_source: None,
            os: PlatformList::default(),
            cpu: PlatformList::default(),
            libc: PlatformList::default(),
            bundled_dependencies: Vec::new(),
            tarball_url: None,
            registry_git_hosted: false,
            alias_of: None,
            yarn_checksum: None,
            engines: BTreeMap::new(),
            bin: BTreeMap::new(),
            declared_dependencies: BTreeMap::new(),
            license: None,
            funding_url: None,
            optional: false,
            transitive_peer_dependencies: Vec::new(),
            extra_meta: BTreeMap::new(),
        }
    }

    #[test]
    fn overlay_metadata_does_not_carry_declared_dependencies_known() {
        let mut prior = LockfileGraph::default();
        prior.packages.insert(
            "pkg@1.0.0".to_string(),
            pkg().with_declared_dependencies_known(),
        );
        let mut graph = LockfileGraph::default();
        graph.packages.insert("pkg@1.0.0".to_string(), pkg());

        graph.overlay_metadata_from(&prior);

        assert!(!graph.packages["pkg@1.0.0"].declared_dependencies_known());
    }

    #[test]
    fn source_approval_key_ignores_registry_git_hosted_packages() {
        let mut pkg = pkg();
        pkg.registry_git_hosted = true;

        assert_eq!(pkg.source_approval_key(), None);
    }

    #[test]
    fn lookup_patch_matches_plain_spec_key() {
        let pkg = pkg();
        let map = BTreeMap::from([("pkg@1.0.0".to_string(), "patch".to_string())]);
        assert_eq!(
            pkg.lookup_patch(&map),
            Some(("pkg@1.0.0".to_string(), &"patch".to_string()))
        );
    }

    #[test]
    fn lookup_patch_falls_back_to_registry_name_for_alias() {
        // `"odd-alias": "npm:is-odd@3.0.1"` records name = alias,
        // alias_of = registry name. The patch is declared against the
        // registry identity, so the aliased entry must resolve it via
        // the fallback (this is the discussion #1082 bug).
        let mut pkg = pkg();
        pkg.name = "odd-alias".to_string();
        pkg.version = "3.0.1".to_string();
        pkg.alias_of = Some("is-odd".to_string());

        let map = BTreeMap::from([("is-odd@3.0.1".to_string(), "patch".to_string())]);
        assert_eq!(
            pkg.lookup_patch(&map),
            Some(("is-odd@3.0.1".to_string(), &"patch".to_string()))
        );
    }

    #[test]
    fn lookup_patch_prefers_alias_qualified_key_over_registry_key() {
        // A patch declared against the alias identity wins over one
        // declared against the registry identity — spec_key is tried
        // first.
        let mut pkg = pkg();
        pkg.name = "odd-alias".to_string();
        pkg.version = "3.0.1".to_string();
        pkg.alias_of = Some("is-odd".to_string());

        let map = BTreeMap::from([
            ("odd-alias@3.0.1".to_string(), "alias-patch".to_string()),
            ("is-odd@3.0.1".to_string(), "registry-patch".to_string()),
        ]);
        assert_eq!(
            pkg.lookup_patch(&map),
            Some(("odd-alias@3.0.1".to_string(), &"alias-patch".to_string()))
        );
    }

    #[test]
    fn lookup_patch_returns_none_when_unpatched() {
        let pkg = pkg();
        let map = BTreeMap::from([("other@2.0.0".to_string(), "patch".to_string())]);
        assert_eq!(pkg.lookup_patch(&map), None);
    }

    #[test]
    fn source_approval_key_uses_source_spec_for_local_sources() {
        let mut pkg = pkg();
        pkg.dep_path = "pkg@file+abc(peer@1.0.0)".to_string();
        pkg.local_source = Some(LocalSource::Directory(PathBuf::from("vendor/pkg")));

        assert_eq!(
            pkg.source_approval_key(),
            Some("pkg@file:vendor/pkg".to_string())
        );
    }

    #[test]
    fn source_approval_key_uses_raw_remote_tarball_url() {
        let mut pkg = pkg();
        pkg.dep_path = "pkg@url+abc123".to_string();
        pkg.local_source = Some(LocalSource::RemoteTarball(RemoteTarballSource {
            url: "https://example.com/pkg.tgz".to_string(),
            integrity: "sha512-tarball".to_string(),
            git_hosted: false,
        }));

        assert_eq!(
            pkg.source_approval_key(),
            Some("pkg@https://example.com/pkg.tgz".to_string())
        );
    }

    #[test]
    fn git_repository_approval_key_omits_resolved_commit() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::Git(GitSource {
            url: "https://github.com/acme/pkg.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "0123456789012345678901234567890123456789".to_string(),
            integrity: None,
            subpath: None,
        }));

        assert_eq!(
            pkg.git_repository_approval_key(),
            Some("pkg@git+https://github.com/acme/pkg.git".to_string())
        );
    }

    #[test]
    fn git_repository_approval_key_normalizes_an_existing_git_prefix() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::Git(GitSource {
            url: "git+ssh://git@github.com/acme/pkg.git".to_string(),
            committish: None,
            resolved: "0123456789012345678901234567890123456789".to_string(),
            integrity: None,
            subpath: None,
        }));

        assert_eq!(
            pkg.git_repository_approval_key(),
            Some("pkg@git+ssh://git@github.com/acme/pkg.git".to_string())
        );
    }

    #[test]
    fn rebase_local_sources_rekeys_the_package_and_its_references() {
        let old = LocalSource::Directory(PathBuf::from("../vendor/dep"));
        let new = LocalSource::Directory(PathBuf::from("vendor/dep"));
        let old_key = format!("{}(peer@1.0.0)", old.dep_path("dep"));
        let new_key = format!("{}(peer@1.0.0)", new.dep_path("dep"));
        let old_tail = old_key.strip_prefix("dep@").unwrap().to_string();

        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "dep".to_string(),
                dep_path: old_key.clone(),
                dep_type: DepType::Production,
                specifier: Some("file:./vendor/dep".to_string()),
            }],
        );
        let mut dep = pkg();
        dep.name = "dep".to_string();
        dep.dep_path = old_key.clone();
        dep.local_source = Some(old.clone());
        graph.packages.insert(old_key.clone(), dep);
        let mut tail_ref = pkg();
        tail_ref.dependencies.insert("dep".to_string(), old_tail);
        graph.packages.insert("pkg@1.0.0".to_string(), tail_ref);
        let mut full_ref = pkg();
        full_ref.name = "other".to_string();
        full_ref.dep_path = "other@1.0.0".to_string();
        full_ref
            .optional_dependencies
            .insert("dep".to_string(), old_key.clone());
        graph.packages.insert("other@1.0.0".to_string(), full_ref);
        let mut spec_ref = pkg();
        spec_ref
            .dependencies
            .insert("dep".to_string(), "file:../vendor/dep(peer@1.0.0)".into());
        graph.packages.insert("spec@1.0.0".to_string(), spec_ref);

        graph.rebase_local_sources(|_, source| (*source == old).then(|| new.clone()));

        let rebased = &graph.packages[&new_key];
        assert_eq!(rebased.dep_path, new_key);
        assert_eq!(rebased.local_source, Some(new));
        assert!(!graph.packages.contains_key(&old_key));
        assert_eq!(graph.root_deps()[0].dep_path, new_key);
        assert_eq!(
            format!("dep@{}", graph.packages["pkg@1.0.0"].dependencies["dep"]),
            new_key
        );
        assert_eq!(
            graph.packages["other@1.0.0"].optional_dependencies["dep"],
            new_key
        );
        assert_eq!(
            graph.packages["spec@1.0.0"].dependencies["dep"],
            "file:vendor/dep(peer@1.0.0)"
        );
    }
}

/// Metadata about a single declared peer dependency. Matches the shape of
/// `peerDependenciesMeta` in package.json.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerDepMeta {
    /// When true, an unmet peer is silently allowed rather than warned about.
    pub optional: bool,
}

impl LockfileGraph {
    /// Get all direct dependencies of the root project.
    pub fn root_deps(&self) -> &[DirectDep] {
        self.importers.get(".").map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// Get a package by its dep_path key.
    pub fn get_package(&self, dep_path: &str) -> Option<&LockedPackage> {
        self.packages.get(dep_path)
    }

    /// The version a direct dep resolved to. A workspace dep has no
    /// package entry, only a `name@version` dep_path naming the member's
    /// version, so fall back to that.
    pub fn direct_dep_version<'a>(&'a self, dep: &'a DirectDep) -> Option<&'a str> {
        match self.get_package(&dep.dep_path) {
            Some(pkg) => Some(pkg.version.as_str()),
            None => dep
                .dep_path
                .strip_prefix(dep.name.as_str())
                .and_then(|rest| rest.strip_prefix('@'))
                .filter(|version| !version.is_empty()),
        }
    }

    /// Replace the `local_source` of every package for which `rebase`
    /// (given the package's dep_path and source) returns a new one. A
    /// package keyed by the dep_path its old source hashes to is re-keyed
    /// under the new source's dep_path, keeping any peer suffix, and the
    /// importer and dependency references to it follow. Used when a
    /// lockfile's local paths are relative to another directory than the
    /// one the install resolves them against.
    pub fn rebase_local_sources(
        &mut self,
        mut rebase: impl FnMut(&str, &LocalSource) -> Option<LocalSource>,
    ) {
        let mut renamed = BTreeMap::new();
        let mut respecified = BTreeMap::new();
        for (key, mut pkg) in std::mem::take(&mut self.packages) {
            let mut new_key = key.clone();
            if let Some(old) = pkg.local_source.as_ref()
                && let Some(new) = rebase(&key, old)
            {
                let base_end = key.find('(').unwrap_or(key.len());
                if let Some((name, _)) = key[..base_end].rsplit_once('@')
                    && old.dep_path(name) == key[..base_end]
                {
                    new_key = format!("{}{}", new.dep_path(name), &key[base_end..]);
                    if pkg.dep_path == key {
                        pkg.dep_path = new_key.clone();
                    }
                    respecified.insert(key.clone(), new.specifier());
                }
                pkg.local_source = Some(new);
            }
            if new_key != key {
                renamed.insert(key, new_key.clone());
            }
            self.packages.entry(new_key).or_insert(pkg);
        }
        if renamed.is_empty() {
            return;
        }
        for dep in self.importers.values_mut().flatten() {
            if let Some(new_key) = renamed.get(&dep.dep_path) {
                dep.dep_path = new_key.clone();
            }
        }
        for pkg in self.packages.values_mut() {
            for (name, tail) in pkg
                .dependencies
                .iter_mut()
                .chain(pkg.optional_dependencies.iter_mut())
            {
                // A value holds either the whole key or, as the pnpm
                // reader stores it, the part after `name@`.
                // A lockfile read back holds a `file:` child's edge
                // as the spec itself, which names the path too. It
                // stays a spec, to compare equal with the same edge
                // in a graph that needed no rebasing.
                if tail.starts_with("file:")
                    && let Some(old_key) =
                        resolve_dep_edge(name, tail, |k| respecified.contains_key(k))
                {
                    let peers = tail.find('(').map_or("", |i| &tail[i..]);
                    *tail = format!("{}{peers}", respecified[&old_key]);
                } else if let Some(new_key) = renamed.get(tail.as_str()) {
                    *tail = new_key.clone();
                } else if let Some(new_key) = renamed.get(&format!("{name}@{tail}"))
                    && let Some(new_tail) = new_key.strip_prefix(&format!("{name}@"))
                {
                    *tail = new_tail.to_string();
                }
            }
        }
    }

    /// BFS the transitive closure of `roots` through `self.packages`,
    /// returning every reachable dep_path (roots included). Missing
    /// roots are skipped silently — a root without a matching package
    /// is treated as a leaf, which matches what `filter_deps` /
    /// `subset_to_importer` need when a retained importer points at a
    /// package that was never fully installed (e.g. optional deps
    /// filtered out on this platform).
    ///
    /// `LockedPackage.dependencies` maps `child_name → dep_path tail`,
    /// which [`resolve_dep_edge`] turns into the child's key, so rekeyed
    /// git, tarball and `file:` children stay reachable.
    fn transitive_closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> std::collections::HashSet<String> {
        let mut reachable: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        for root in roots {
            if reachable.insert(root.to_string()) {
                queue.push_back(root.to_string());
            }
        }
        while let Some(dep_path) = queue.pop_front() {
            let Some(pkg) = self.packages.get(&dep_path) else {
                continue;
            };
            for (child_name, child_version) in &pkg.dependencies {
                let child_key =
                    resolve_dep_edge(child_name, child_version, |k| self.packages.contains_key(k))
                        .unwrap_or_else(|| format!("{child_name}@{child_version}"));
                if reachable.insert(child_key.clone()) {
                    queue.push_back(child_key);
                }
            }
        }
        reachable
    }

    /// Clone only the `packages` entries whose keys are in `reachable`.
    /// Paired with `transitive_closure` to produce the pruned
    /// `LockfileGraph.packages` for `filter_deps` / `subset_to_importer`.
    fn packages_restricted_to(
        &self,
        reachable: &std::collections::HashSet<String>,
    ) -> BTreeMap<String, LockedPackage> {
        self.packages
            .iter()
            .filter(|(dep_path, _)| reachable.contains(*dep_path))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Produce a new `LockfileGraph` containing only the direct deps that match
    /// `keep` and the transitive deps reachable from them.
    ///
    /// Used by `install --prod` to drop `DepType::Dev` roots and everything
    /// only reachable through them, and by `install --no-optional` for optional
    /// deps. The filter runs over every importer's direct-dep list, so workspace
    /// projects behave correctly.
    ///
    /// Packages that are reachable from a retained root through a transitive
    /// chain are kept even if a pruned dev dep also happened to depend on them —
    /// the check is "is this package reachable from any retained root?", not
    /// "was this package introduced by a retained root?".
    pub fn filter_deps<F>(&self, keep: F) -> LockfileGraph
    where
        F: Fn(&DirectDep) -> bool,
    {
        self.filter_importer_deps(|_, dep| keep(dep))
    }

    /// [`Self::filter_deps`] with the importer path passed to `keep`, so a
    /// caller can drop roots from one workspace project while every other
    /// importer keeps its direct deps — and whatever they reach — even when
    /// they share a name with the dropped ones.
    pub fn filter_importer_deps<F>(&self, keep: F) -> LockfileGraph
    where
        F: Fn(&str, &DirectDep) -> bool,
    {
        // Filter each importer's DirectDep list.
        let importers: BTreeMap<String, Vec<DirectDep>> = self
            .importers
            .iter()
            .map(|(path, deps)| {
                let filtered: Vec<DirectDep> =
                    deps.iter().filter(|d| keep(path, d)).cloned().collect();
                (path.clone(), filtered)
            })
            .collect();

        // BFS from every retained root across every importer.
        let reachable = self.transitive_closure(
            importers
                .values()
                .flat_map(|deps| deps.iter().map(|d| d.dep_path.as_str())),
        );
        let packages = self.packages_restricted_to(&reachable);

        LockfileGraph {
            importers,
            packages,
            // Preserve the source graph's settings — filter is a
            // structural operation, not a resolution-mode reset.
            // Writing the filtered graph (e.g. from `aube prune`) must
            // emit the same `settings:` header the user chose.
            settings: self.settings.clone(),
            // Overrides are part of the user's resolution intent and
            // should survive structural filters like `aube prune`.
            overrides: self.overrides.clone(),
            // Config checksums describe the inputs that produced the
            // graph, not its shape — a structural filter must carry
            // them through unchanged.
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            // Times follow the same round-trip invariant as settings:
            // filter doesn't change what versions are locked, so the
            // per-package publish timestamps carry through unchanged.
            times: self.times.clone(),
            skipped_optional_dependencies: self.skipped_optional_dependencies.clone(),
            catalogs: self.catalogs.clone(),
            bun_config_version: self.bun_config_version,
            patched_dependencies: self.patched_dependencies.clone(),
            trusted_dependencies: self.trusted_dependencies.clone(),
            // Runtime pins are graph-wide resolution intent, same as
            // overrides/catalogs — structural filters carry them.
            runtimes: self.runtimes.clone(),
            extra_fields: self.extra_fields.clone(),
            workspace_extra_fields: self.workspace_extra_fields.clone(),
        }
    }

    /// Produce a new `LockfileGraph` rooted at the importer at
    /// `importer_path`, with its transitive closure preserved and every
    /// other importer dropped. The retained importer is remapped to
    /// `"."` because the consumer installs the result as a standalone
    /// project.
    ///
    /// Used by `aube deploy`: reading the source workspace lockfile
    /// and subsetting it to the deployed package lets a frozen install
    /// in the target reproduce the workspace's exact versions without
    /// re-resolving against the registry. `keep` filters the importer's
    /// direct deps the same way `filter_deps` does, so `--prod` /
    /// `--dev` / `--no-optional` deploys drop the matching roots.
    ///
    /// Returns `None` if `importer_path` is not present in
    /// `self.importers`. Graph-wide metadata (`settings`, `overrides`,
    /// `times`, `catalogs`, `ignored_optional_dependencies`) is copied
    /// verbatim — structural pruning, not a resolution-mode reset.
    /// Callers targeting a non-workspace install may want to clear
    /// workspace-scope fields that would otherwise trigger drift
    /// detection against a rewritten target manifest.
    pub fn subset_to_importer<F>(&self, importer_path: &str, keep: F) -> Option<LockfileGraph>
    where
        F: Fn(&DirectDep) -> bool,
    {
        let src_deps = self.importers.get(importer_path)?;
        let kept: Vec<DirectDep> = src_deps.iter().filter(|d| keep(d)).cloned().collect();

        // BFS the transitive closure from retained roots, scoped to
        // just this importer's kept direct deps.
        let reachable = self.transitive_closure(kept.iter().map(|d| d.dep_path.as_str()));
        let packages = self.packages_restricted_to(&reachable);

        // Per-importer metadata: keep only the retained importer's
        // entry, rekeyed to `.`. The source workspace's other
        // importers are meaningless in a target that has exactly one.
        let mut skipped_optional_dependencies = BTreeMap::new();
        if let Some(skipped) = self.skipped_optional_dependencies.get(importer_path) {
            skipped_optional_dependencies.insert(".".to_string(), skipped.clone());
        }

        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), kept);

        Some(LockfileGraph {
            importers,
            packages,
            settings: self.settings.clone(),
            overrides: self.overrides.clone(),
            // The deployed subset inherits the source workspace's
            // config checksums: the same `packageExtensions`/pnpmfile
            // governed the resolution being subsetted.
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            times: self.times.clone(),
            skipped_optional_dependencies,
            catalogs: self.catalogs.clone(),
            bun_config_version: self.bun_config_version,
            patched_dependencies: self.patched_dependencies.clone(),
            trusted_dependencies: self.trusted_dependencies.clone(),
            runtimes: self.runtimes.clone(),
            extra_fields: self.extra_fields.clone(),
            workspace_extra_fields: self.workspace_extra_fields.clone(),
        })
    }

    /// Overlay per-package metadata fields from `prior` onto `self`
    /// for every `(name, version)` that survives in both graphs.
    /// Carries forward only fields the abbreviated packument (npm
    /// corgi) doesn't ship — `license`, `funding_url`, and the
    /// bun-format `configVersion` — so a fresh re-resolve against
    /// the same spec set doesn't lose them.
    ///
    /// Keyed by canonical `name@version`, so a peer-context rewrite
    /// between the old and new graph still lines up. `self`'s own
    /// values win when set (fresh registry data is authoritative);
    /// `prior`'s fill in only the `None` / empty slots. Safe to call
    /// on any pair of graphs — parsing the old lockfile is the
    /// caller's concern.
    pub fn overlay_metadata_from(&mut self, prior: &LockfileGraph) {
        // Build a canonical `name@version → prior pkg` lookup once so
        // repeated peer-context variants in `self.packages` all hit
        // the same prior entry.
        let prior_index = build_canonical_map(prior);
        for pkg in self.packages.values_mut() {
            let key = pkg.canonical_dep_path();
            let Some(prior_pkg) = prior_index.get(&key) else {
                continue;
            };
            if pkg.license.is_none() && prior_pkg.license.is_some() {
                pkg.license = prior_pkg.license.clone();
            }
            if pkg.funding_url.is_none() && prior_pkg.funding_url.is_some() {
                pkg.funding_url = prior_pkg.funding_url.clone();
            }
            // Per-entry extras (`deprecated`, `optionalPeers`,
            // format-specific fields bun/npm/yarn wrote into the
            // meta block) can't be recovered from a fresh resolve,
            // so carry them forward when the newer graph doesn't
            // already carry its own. `self`-side keys always win.
            // The declared-set marker describes the prior entry's
            // `declared_dependencies`, which isn't carried over.
            for (k, v) in &prior_pkg.extra_meta {
                if k == EXTRA_DECLARED_DEPENDENCIES_KNOWN {
                    continue;
                }
                pkg.extra_meta.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        if self.bun_config_version.is_none() {
            self.bun_config_version = prior.bun_config_version;
        }
        // A fresh resolve does not know the format of the lockfile it
        // replaces, which per-project and deploy lockfiles keep.
        if self.settings.pnpm_lockfile_format.is_none() {
            self.settings.pnpm_lockfile_format = prior.settings.pnpm_lockfile_format;
        }
        if self.patched_dependencies.is_empty() {
            self.patched_dependencies = prior.patched_dependencies.clone();
        }
        if self.trusted_dependencies.is_empty() {
            self.trusted_dependencies = prior.trusted_dependencies.clone();
        }
        // Runtime pins can't be recovered from a fresh package resolve
        // (they come from devEngines resolution, a separate pass), so a
        // re-resolved graph that hasn't re-pinned yet inherits the
        // prior pin. The install driver overwrites it when the
        // devEngines range drifted.
        if self.runtimes.is_empty() {
            self.runtimes = prior.runtimes.clone();
        }
        if self.extra_fields.is_empty() {
            self.extra_fields = prior.extra_fields.clone();
        }
        if self.workspace_extra_fields.is_empty() {
            self.workspace_extra_fields = prior.workspace_extra_fields.clone();
        }
    }
}

#[cfg(test)]
mod direct_dep_version_tests {
    use super::*;

    fn direct(name: &str, dep_path: &str) -> DirectDep {
        DirectDep {
            name: name.to_string(),
            dep_path: dep_path.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }
    }

    #[test]
    fn direct_dep_version_reads_the_package_or_a_workspace_dep_path() {
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "@scope/pkg@2.0.0(peer@1.0.0)".to_string(),
            LockedPackage {
                name: "@scope/pkg".to_string(),
                version: "2.0.0".to_string(),
                dep_path: "@scope/pkg@2.0.0(peer@1.0.0)".to_string(),
                ..Default::default()
            },
        );

        let registry = direct("@scope/pkg", "@scope/pkg@2.0.0(peer@1.0.0)");
        assert_eq!(graph.direct_dep_version(&registry), Some("2.0.0"));
        let workspace = direct("@scope/lib", "@scope/lib@1.4.0");
        assert_eq!(graph.direct_dep_version(&workspace), Some("1.4.0"));
        let malformed = direct("lib", "other@1.0.0");
        assert_eq!(graph.direct_dep_version(&malformed), None);
    }
}
