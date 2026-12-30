//! Error codes (`ERR_AUBE_*`).
//!
//! Each constant's *value* matches its identifier. The `ALL` slice
//! is the registry — it gates the generated docs page
//! (`docs/error-codes.md`, produced by the
//! `generate-error-codes-docs` binary) and the self-tests in
//! `lib.rs`. New codes go in both places: define a `pub const`,
//! then add a [`crate::CodeMeta`] entry to `ALL` carrying the
//! category, one-line description, and (optional) bespoke exit
//! code.

use crate::CodeMeta;

// ── lockfile ─────────────────────────────────────────────────────────
pub const ERR_AUBE_NO_LOCKFILE: &str = "ERR_AUBE_NO_LOCKFILE";
pub const ERR_AUBE_LOCKFILE_PARSE: &str = "ERR_AUBE_LOCKFILE_PARSE";
pub const ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT: &str = "ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT";
pub const ERR_AUBE_RESOLUTION_SHAPE_MISMATCH: &str = "ERR_AUBE_RESOLUTION_SHAPE_MISMATCH";
pub const ERR_AUBE_LOCKFILE_CONFIG_MISMATCH: &str = "ERR_AUBE_LOCKFILE_CONFIG_MISMATCH";
pub const ERR_AUBE_UNSUPPORTED_NAMED_REGISTRY: &str = "ERR_AUBE_UNSUPPORTED_NAMED_REGISTRY";
#[rustfmt::skip] pub const ERR_AUBE_UNSUPPORTED_PNPM_LOCKFILE_VERSION: &str = "ERR_AUBE_UNSUPPORTED_PNPM_LOCKFILE_VERSION";
#[rustfmt::skip] pub const ERR_AUBE_PNPM_LOCKFILE_V13_NOT_REPRESENTABLE: &str = "ERR_AUBE_PNPM_LOCKFILE_V13_NOT_REPRESENTABLE";

// ── resolver ─────────────────────────────────────────────────────────
pub const ERR_AUBE_NO_MATCHING_VERSION: &str = "ERR_AUBE_NO_MATCHING_VERSION";
pub const ERR_AUBE_NO_MATURE_MATCHING_VERSION: &str = "ERR_AUBE_NO_MATURE_MATCHING_VERSION";
pub const ERR_AUBE_REGISTRY_ERROR: &str = "ERR_AUBE_REGISTRY_ERROR";
pub const ERR_AUBE_UNKNOWN_CATALOG: &str = "ERR_AUBE_UNKNOWN_CATALOG";
pub const ERR_AUBE_UNKNOWN_CATALOG_ENTRY: &str = "ERR_AUBE_UNKNOWN_CATALOG_ENTRY";
pub const ERR_AUBE_BLOCKED_EXOTIC_SUBDEP: &str = "ERR_AUBE_BLOCKED_EXOTIC_SUBDEP";
pub const ERR_AUBE_TRUST_DOWNGRADE: &str = "ERR_AUBE_TRUST_DOWNGRADE";
pub const ERR_AUBE_TRUST_MISSING_TIME: &str = "ERR_AUBE_TRUST_MISSING_TIME";
// `#[rustfmt::skip]` keeps the long names on a single visual line so the
// declaration list reads as a flat table — rustfmt would otherwise wrap
// to a `name: &str =\n    "name";` two-liner for any const past col 100.
#[rustfmt::skip] pub const ERR_AUBE_TRUST_EXCLUDE_INVALID_VERSION_UNION: &str = "ERR_AUBE_TRUST_EXCLUDE_INVALID_VERSION_UNION";
#[rustfmt::skip] pub const ERR_AUBE_TRUST_EXCLUDE_NAME_GLOB_WITH_VERSIONS: &str = "ERR_AUBE_TRUST_EXCLUDE_NAME_GLOB_WITH_VERSIONS";
#[rustfmt::skip] pub const ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_HAS_VERSION: &str = "ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_HAS_VERSION";
#[rustfmt::skip] pub const ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_INVALID_NAME: &str = "ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_INVALID_NAME";
pub const ERR_AUBE_PEER_CONTEXT_NOT_CONVERGED: &str = "ERR_AUBE_PEER_CONTEXT_NOT_CONVERGED";

// ── registry / network ──────────────────────────────────────────────
pub const ERR_AUBE_INVALID_CAFILE: &str = "ERR_AUBE_INVALID_CAFILE";
pub const ERR_AUBE_PACKAGE_NOT_FOUND: &str = "ERR_AUBE_PACKAGE_NOT_FOUND";
pub const ERR_AUBE_ACCESS_ENTITY_NOT_FOUND: &str = "ERR_AUBE_ACCESS_ENTITY_NOT_FOUND";
pub const ERR_AUBE_VERSION_NOT_FOUND: &str = "ERR_AUBE_VERSION_NOT_FOUND";
pub const ERR_AUBE_UNAUTHORIZED: &str = "ERR_AUBE_UNAUTHORIZED";
pub const ERR_AUBE_OFFLINE: &str = "ERR_AUBE_OFFLINE";
pub const ERR_AUBE_INVALID_PACKAGE_NAME: &str = "ERR_AUBE_INVALID_PACKAGE_NAME";
pub const ERR_AUBE_REGISTRY_WRITE_REJECTED: &str = "ERR_AUBE_REGISTRY_WRITE_REJECTED";
pub const ERR_AUBE_MALICIOUS_PACKAGE: &str = "ERR_AUBE_MALICIOUS_PACKAGE";
pub const ERR_AUBE_SIMILAR_PACKAGE_NAME: &str = "ERR_AUBE_SIMILAR_PACKAGE_NAME";
pub const ERR_AUBE_LOW_DOWNLOAD_PACKAGE: &str = "ERR_AUBE_LOW_DOWNLOAD_PACKAGE";
pub const ERR_AUBE_NEW_PACKAGE_NAME: &str = "ERR_AUBE_NEW_PACKAGE_NAME";
pub const ERR_AUBE_PACKAGE_AGE_CHECK_FAILED: &str = "ERR_AUBE_PACKAGE_AGE_CHECK_FAILED";
pub const ERR_AUBE_ADVISORY_CHECK_FAILED: &str = "ERR_AUBE_ADVISORY_CHECK_FAILED";
pub const ERR_AUBE_SECURITY_SCANNER_FATAL: &str = "ERR_AUBE_SECURITY_SCANNER_FATAL";
pub const ERR_AUBE_SECURITY_SCANNER_FAILED: &str = "ERR_AUBE_SECURITY_SCANNER_FAILED";
pub const ERR_AUBE_WEB_LOGIN_RESPONSE_TOO_LARGE: &str = "ERR_AUBE_WEB_LOGIN_RESPONSE_TOO_LARGE";

// ── tarball / store ─────────────────────────────────────────────────
pub const ERR_AUBE_TARBALL_INTEGRITY: &str = "ERR_AUBE_TARBALL_INTEGRITY";
pub const ERR_AUBE_TARBALL_EXTRACT: &str = "ERR_AUBE_TARBALL_EXTRACT";
pub const ERR_AUBE_PKG_CONTENT_MISMATCH: &str = "ERR_AUBE_PKG_CONTENT_MISMATCH";
pub const ERR_AUBE_TARBALL_URL_MISMATCH: &str = "ERR_AUBE_TARBALL_URL_MISMATCH";
pub const ERR_AUBE_TARBALL_STALLED: &str = "ERR_AUBE_TARBALL_STALLED";
pub const ERR_AUBE_NO_HOME: &str = "ERR_AUBE_NO_HOME";
pub const ERR_AUBE_GIT_ERROR: &str = "ERR_AUBE_GIT_ERROR";
pub const ERR_AUBE_STORE_INDEX_SCAN_FAILED: &str = "ERR_AUBE_STORE_INDEX_SCAN_FAILED";
pub const ERR_AUBE_GVS_PRUNE_FAILED: &str = "ERR_AUBE_GVS_PRUNE_FAILED";
pub const ERR_AUBE_STORE_PRUNE_LOCK_FAILED: &str = "ERR_AUBE_STORE_PRUNE_LOCK_FAILED";
pub const ERR_AUBE_STORE_PRUNE_FAILED: &str = "ERR_AUBE_STORE_PRUNE_FAILED";
#[rustfmt::skip] pub const ERR_AUBE_FILES_FINGERPRINT_MISMATCH: &str = "ERR_AUBE_FILES_FINGERPRINT_MISMATCH";
pub const ERR_AUBE_VERIFY_FAILED: &str = "ERR_AUBE_VERIFY_FAILED";

// ── linker ──────────────────────────────────────────────────────────
pub const ERR_AUBE_LINK_FAILED: &str = "ERR_AUBE_LINK_FAILED";
pub const ERR_AUBE_PATCH_FAILED: &str = "ERR_AUBE_PATCH_FAILED";
pub const ERR_AUBE_MISSING_PACKAGE_INDEX: &str = "ERR_AUBE_MISSING_PACKAGE_INDEX";
pub const ERR_AUBE_UNSAFE_INDEX_KEY: &str = "ERR_AUBE_UNSAFE_INDEX_KEY";
pub const ERR_AUBE_UNSAFE_PACKAGE_NAME: &str = "ERR_AUBE_UNSAFE_PACKAGE_NAME";
pub const ERR_AUBE_MISSING_STORE_FILE: &str = "ERR_AUBE_MISSING_STORE_FILE";
pub const ERR_AUBE_UNSAFE_MODULES_DIR: &str = "ERR_AUBE_UNSAFE_MODULES_DIR";

// ── scripts ─────────────────────────────────────────────────────────
pub const ERR_AUBE_SCRIPT_SPAWN: &str = "ERR_AUBE_SCRIPT_SPAWN";
pub const ERR_AUBE_SCRIPT_NON_ZERO_EXIT: &str = "ERR_AUBE_SCRIPT_NON_ZERO_EXIT";
#[rustfmt::skip] pub const ERR_AUBE_BUILD_POLICY_UNSUPPORTED_VALUE: &str = "ERR_AUBE_BUILD_POLICY_UNSUPPORTED_VALUE";
#[rustfmt::skip] pub const ERR_AUBE_BUILD_POLICY_INVALID_VERSION_UNION: &str = "ERR_AUBE_BUILD_POLICY_INVALID_VERSION_UNION";
#[rustfmt::skip] pub const ERR_AUBE_BUILD_POLICY_WILDCARD_WITH_VERSION: &str = "ERR_AUBE_BUILD_POLICY_WILDCARD_WITH_VERSION";

// ── workspace / filter ──────────────────────────────────────────────
pub const ERR_AUBE_WORKSPACE_PARSE: &str = "ERR_AUBE_WORKSPACE_PARSE";
pub const ERR_AUBE_FILTER_EMPTY: &str = "ERR_AUBE_FILTER_EMPTY";
pub const ERR_AUBE_FILTER_GIT_IO: &str = "ERR_AUBE_FILTER_GIT_IO";
pub const ERR_AUBE_FILTER_GIT_FAILED: &str = "ERR_AUBE_FILTER_GIT_FAILED";

// ── manifest ────────────────────────────────────────────────────────
pub const ERR_AUBE_MANIFEST_PARSE: &str = "ERR_AUBE_MANIFEST_PARSE";
pub const ERR_AUBE_MANIFEST_YAML_PARSE: &str = "ERR_AUBE_MANIFEST_YAML_PARSE";
pub const ERR_AUBE_INVALID_PACKAGE_EXTENSION: &str = "ERR_AUBE_INVALID_PACKAGE_EXTENSION";

// ── engine / cli ────────────────────────────────────────────────────
pub const ERR_AUBE_UNSUPPORTED_ENGINE: &str = "ERR_AUBE_UNSUPPORTED_ENGINE";
pub const ERR_AUBE_RECURSIVE_NOT_SUPPORTED: &str = "ERR_AUBE_RECURSIVE_NOT_SUPPORTED";
pub const ERR_AUBE_DLX_AMBIGUOUS_BIN: &str = "ERR_AUBE_DLX_AMBIGUOUS_BIN";
pub const ERR_AUBE_DLX_NO_BIN: &str = "ERR_AUBE_DLX_NO_BIN";
pub const ERR_AUBE_UNKNOWN_COMMAND: &str = "ERR_AUBE_UNKNOWN_COMMAND";
pub const ERR_AUBE_NPM_ONLY_COMMAND: &str = "ERR_AUBE_NPM_ONLY_COMMAND";
pub const ERR_AUBE_COMPLETION_FAILED: &str = "ERR_AUBE_COMPLETION_FAILED";
pub const ERR_AUBE_USAGE_SPEC_WRITE_FAILED: &str = "ERR_AUBE_USAGE_SPEC_WRITE_FAILED";
pub const ERR_AUBE_REMOVE_PRIOR_INSTALL_DIR: &str = "ERR_AUBE_REMOVE_PRIOR_INSTALL_DIR";
pub const ERR_AUBE_CONFIG_NESTED_AUBE_KEY: &str = "ERR_AUBE_CONFIG_NESTED_AUBE_KEY";
pub const ERR_AUBE_CONFLICTING_BUILD_FLAGS: &str = "ERR_AUBE_CONFLICTING_BUILD_FLAGS";
pub const ERR_AUBE_ACCESS_INVALID_ARGUMENT: &str = "ERR_AUBE_ACCESS_INVALID_ARGUMENT";
pub const ERR_AUBE_DIFF_INVALID_ARGUMENT: &str = "ERR_AUBE_DIFF_INVALID_ARGUMENT";
pub const ERR_AUBE_PUBLISH_SOURCE_NOT_FOUND: &str = "ERR_AUBE_PUBLISH_SOURCE_NOT_FOUND";
pub const ERR_AUBE_SHIM_CREATE_FAILED: &str = "ERR_AUBE_SHIM_CREATE_FAILED";
pub const ERR_AUBE_SHIM_EXEC_FAILED: &str = "ERR_AUBE_SHIM_EXEC_FAILED";

// ── node runtime (devEngines.runtime / .node-version / .nvmrc) ──────
#[rustfmt::skip] pub const ERR_AUBE_RUNTIME_VERSION_UNSATISFIED: &str = "ERR_AUBE_RUNTIME_VERSION_UNSATISFIED";
#[rustfmt::skip] pub const ERR_AUBE_RUNTIME_NO_MATCHING_VERSION: &str = "ERR_AUBE_RUNTIME_NO_MATCHING_VERSION";
pub const ERR_AUBE_RUNTIME_DOWNLOAD_FAILED: &str = "ERR_AUBE_RUNTIME_DOWNLOAD_FAILED";
#[rustfmt::skip] pub const ERR_AUBE_RUNTIME_CHECKSUM_MISMATCH: &str = "ERR_AUBE_RUNTIME_CHECKSUM_MISMATCH";
pub const ERR_AUBE_RUNTIME_EXTRACT_FAILED: &str = "ERR_AUBE_RUNTIME_EXTRACT_FAILED";
#[rustfmt::skip] pub const ERR_AUBE_RUNTIME_MISE_INSTALL_FAILED: &str = "ERR_AUBE_RUNTIME_MISE_INSTALL_FAILED";
#[rustfmt::skip] pub const ERR_AUBE_RUNTIME_UNSUPPORTED_PLATFORM: &str = "ERR_AUBE_RUNTIME_UNSUPPORTED_PLATFORM";
pub const ERR_AUBE_RUNTIME_IO: &str = "ERR_AUBE_RUNTIME_IO";
#[rustfmt::skip] pub const ERR_AUBE_SELF_UPDATE_UNSUPPORTED_PLATFORM: &str = "ERR_AUBE_SELF_UPDATE_UNSUPPORTED_PLATFORM";

// ── misc / safety ──────────────────────────────────────────────────
pub const ERR_AUBE_INSTALL_CANCELLED: &str = "ERR_AUBE_INSTALL_CANCELLED";
pub const ERR_AUBE_PATCHES_TRACKING_WRITE: &str = "ERR_AUBE_PATCHES_TRACKING_WRITE";
pub const ERR_AUBE_UNSAFE_SHEBANG_INTERPRETER: &str = "ERR_AUBE_UNSAFE_SHEBANG_INTERPRETER";
pub const ERR_AUBE_EMBED_INVALID_PROJECT: &str = "ERR_AUBE_EMBED_INVALID_PROJECT";
pub const ERR_AUBE_EMBED_INSTALL_FAILED: &str = "ERR_AUBE_EMBED_INSTALL_FAILED";
pub const ERR_AUBE_EMBED_INVALID_SETTING: &str = "ERR_AUBE_EMBED_INVALID_SETTING";
pub const ERR_AUBE_EMBED_ALREADY_INITIALIZED: &str = "ERR_AUBE_EMBED_ALREADY_INITIALIZED";
pub const ERR_AUBE_FFI_INVALID_ARGUMENT: &str = "ERR_AUBE_FFI_INVALID_ARGUMENT";
pub const ERR_AUBE_FFI_UNKNOWN_HANDLE: &str = "ERR_AUBE_FFI_UNKNOWN_HANDLE";
pub const ERR_AUBE_FFI_RUNTIME: &str = "ERR_AUBE_FFI_RUNTIME";
pub const ERR_AUBE_FFI_PANIC: &str = "ERR_AUBE_FFI_PANIC";

/// Stable category labels that group codes in the generated docs and
/// in `EXIT_TABLE`'s 10-wide allocation ranges. Public so the docs
/// generator can iterate them in a deterministic order.
pub mod category {
    pub const LOCKFILE: &str = "Lockfile";
    pub const RESOLVER: &str = "Resolver";
    pub const TARBALL_STORE: &str = "Tarball / store";
    pub const REGISTRY_NETWORK: &str = "Registry / network";
    pub const SCRIPTS: &str = "Scripts / build";
    pub const LINKER: &str = "Linker";
    pub const MANIFEST_WORKSPACE: &str = "Manifest / workspace";
    pub const ENGINE_CLI: &str = "Engine / CLI";
    pub const MISC_SAFETY: &str = "Misc / safety";
    /// Add-time / install-time supply-chain policy errors. Paired
    /// with [`crate::warnings::category::SUPPLY_CHAIN`].
    pub const SUPPLY_CHAIN: &str = "Supply chain (add-time)";
}

/// Registry of every error code with its category, description, and
/// (optional) bespoke exit code. Walked by the
/// `generate-error-codes-docs` binary and by the self-tests in
/// `lib.rs` and `exit.rs`. New codes must be added here.
pub const ALL: &[CodeMeta] = &[
    // Lockfile
    CodeMeta {
        name: ERR_AUBE_NO_LOCKFILE,
        category: category::LOCKFILE,
        description: "An operation that required a lockfile (`--frozen-lockfile`, `aube fetch`, etc.) found none in the project.",
        exit_code: Some(10),
    },
    CodeMeta {
        name: ERR_AUBE_LOCKFILE_PARSE,
        category: category::LOCKFILE,
        description: "Lockfile is structurally invalid — version guard failed, YAML shape is wrong, or the contents couldn't be parsed.",
        exit_code: Some(11),
    },
    CodeMeta {
        name: ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT,
        category: category::LOCKFILE,
        description: "Lockfile filename was recognized but its format isn't supported on this aube version.",
        exit_code: Some(12),
    },
    CodeMeta {
        name: ERR_AUBE_RESOLUTION_SHAPE_MISMATCH,
        category: category::LOCKFILE,
        description: "A registry-style lockfile dependency path is backed by a git, local directory, or direct tarball resolution.",
        exit_code: Some(13),
    },
    CodeMeta {
        name: ERR_AUBE_LOCKFILE_CONFIG_MISMATCH,
        category: category::LOCKFILE,
        description: "A frozen install found configuration, such as patch-file content, that no longer matches the lockfile.",
        exit_code: Some(14),
    },
    CodeMeta {
        name: ERR_AUBE_UNSUPPORTED_NAMED_REGISTRY,
        category: category::LOCKFILE,
        description: "A pnpm lockfile contains registry-qualified package identities that aube cannot safely resolve yet.",
        exit_code: Some(15),
    },
    CodeMeta {
        name: ERR_AUBE_UNSUPPORTED_PNPM_LOCKFILE_VERSION,
        category: category::LOCKFILE,
        description: "A pnpm lockfile aube cannot read: a `lockfileVersion` older than 9 (the pnpm 8.x and earlier formats), a version newer than 9 other than pnpm's experimental 13, a malformed version, or a v9 header over a pre-v9 body.",
        exit_code: Some(16),
    },
    CodeMeta {
        name: ERR_AUBE_PNPM_LOCKFILE_V13_NOT_REPRESENTABLE,
        category: category::LOCKFILE,
        description: "aube could not write a pnpm lockfile in pnpm's experimental version 13 format (`lockfile.format: v13`) because the file would not read back to the resolved dependency graph. aube refuses rather than write a lockfile that loses information.",
        exit_code: Some(17),
    },
    // Resolver
    CodeMeta {
        name: ERR_AUBE_NO_MATCHING_VERSION,
        category: category::RESOLVER,
        description: "No published version of the named package satisfies the requested range.",
        exit_code: Some(20),
    },
    CodeMeta {
        name: ERR_AUBE_NO_MATURE_MATCHING_VERSION,
        category: category::RESOLVER,
        description: "A version satisfying the range exists but every candidate was younger than `minimumReleaseAge` and `minimumReleaseAgeStrict=true`.",
        exit_code: Some(21),
    },
    CodeMeta {
        name: ERR_AUBE_BLOCKED_EXOTIC_SUBDEP,
        category: category::RESOLVER,
        description: "Transitive dep used a `git:` / `file:` / `tarball` specifier and `blockExoticSubdeps=true`.",
        exit_code: Some(22),
    },
    CodeMeta {
        name: ERR_AUBE_TRUST_DOWNGRADE,
        category: category::RESOLVER,
        description: "Picked version dropped trust evidence the prior version had (`trustPolicy=no-downgrade`).",
        exit_code: Some(23),
    },
    CodeMeta {
        name: ERR_AUBE_TRUST_MISSING_TIME,
        category: category::RESOLVER,
        description: "Registry's packument has no `time` entry for the picked version (`trustPolicy=no-downgrade`).",
        exit_code: Some(24),
    },
    CodeMeta {
        name: ERR_AUBE_UNKNOWN_CATALOG,
        category: category::RESOLVER,
        description: "A `catalog:<name>` reference was used but the catalog isn't defined.",
        exit_code: Some(25),
    },
    CodeMeta {
        name: ERR_AUBE_UNKNOWN_CATALOG_ENTRY,
        category: category::RESOLVER,
        description: "The catalog exists but has no entry for the requested package.",
        exit_code: Some(26),
    },
    CodeMeta {
        name: ERR_AUBE_PEER_CONTEXT_NOT_CONVERGED,
        category: category::RESOLVER,
        description: "Peer-dependency resolution didn't converge after 16 passes — usually mutually-recursive peers.",
        exit_code: Some(27),
    },
    CodeMeta {
        name: ERR_AUBE_REGISTRY_ERROR,
        category: category::RESOLVER,
        description: "Generic registry error from inside the resolver.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_TRUST_EXCLUDE_INVALID_VERSION_UNION,
        category: category::RESOLVER,
        description: "A `trustPolicyExclude` pattern had an invalid semver range.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_TRUST_EXCLUDE_NAME_GLOB_WITH_VERSIONS,
        category: category::RESOLVER,
        description: "A `trustPolicyExclude` pattern combined a name glob with versions.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_HAS_VERSION,
        category: category::RESOLVER,
        description: "A `blockExoticSubdepsExclude` entry carried a version selector, which cannot match an exotic dependency.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_INVALID_NAME,
        category: category::RESOLVER,
        description: "A `blockExoticSubdepsExclude` entry was not a package name, so it could never match.",
        exit_code: None,
    },
    // Tarball / store
    CodeMeta {
        name: ERR_AUBE_TARBALL_INTEGRITY,
        category: category::TARBALL_STORE,
        description: "Downloaded tarball's hash didn't match the lockfile's / packument's `dist.integrity`.",
        exit_code: Some(30),
    },
    CodeMeta {
        name: ERR_AUBE_TARBALL_EXTRACT,
        category: category::TARBALL_STORE,
        description: "Tarball couldn't be extracted (corrupt gzip, unexpected entry shape, etc.).",
        exit_code: Some(31),
    },
    CodeMeta {
        name: ERR_AUBE_PKG_CONTENT_MISMATCH,
        category: category::TARBALL_STORE,
        description: "Tarball's `package.json` declared a different `(name, version)` than the resolver expected (`strictStorePkgContentCheck=true`).",
        exit_code: Some(32),
    },
    CodeMeta {
        name: ERR_AUBE_GIT_ERROR,
        category: category::TARBALL_STORE,
        description: "Git operation failed during a `git:` dep prepare or checkout.",
        exit_code: Some(33),
    },
    CodeMeta {
        name: ERR_AUBE_TARBALL_URL_MISMATCH,
        category: category::TARBALL_STORE,
        description: "A registry lockfile entry's explicit tarball URL didn't match the registry metadata for that `(name, version)`.",
        exit_code: Some(34),
    },
    CodeMeta {
        name: ERR_AUBE_TARBALL_STALLED,
        category: category::TARBALL_STORE,
        description: "A tarball download stopped receiving data partway through. aube drops the connection and downloads the tarball again while retries remain.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FILES_FINGERPRINT_MISMATCH,
        category: category::TARBALL_STORE,
        description: "A tarball matched its `integrity`, but its extracted files don't match the `filesFingerprint` committed in `aube-lock.yaml`.",
        exit_code: Some(35),
    },
    CodeMeta {
        name: ERR_AUBE_VERIFY_FAILED,
        category: category::TARBALL_STORE,
        description: "`aube verify` found an installed file, dependency link or command link that doesn't match the lockfile.",
        exit_code: Some(36),
    },
    CodeMeta {
        name: ERR_AUBE_NO_HOME,
        category: category::TARBALL_STORE,
        description: "`HOME` (or platform equivalent) is unset, so aube can't locate its store.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_STORE_INDEX_SCAN_FAILED,
        category: category::TARBALL_STORE,
        description: "A store maintenance command couldn't completely read or parse the cached package indexes.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_GVS_PRUNE_FAILED,
        category: category::TARBALL_STORE,
        description: "The global virtual store project registry or prune walk failed.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_STORE_PRUNE_LOCK_FAILED,
        category: category::TARBALL_STORE,
        description: "aube couldn't acquire the store-wide maintenance lock for pruning.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_STORE_PRUNE_FAILED,
        category: category::TARBALL_STORE,
        description: "A planned content-store file couldn't be removed during pruning.",
        exit_code: None,
    },
    // Registry / network
    CodeMeta {
        name: ERR_AUBE_INVALID_CAFILE,
        category: category::REGISTRY_NETWORK,
        description: "A configured CA file is unreadable, empty, or not a usable PEM certificate bundle (reported by `aube doctor`).",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_PACKAGE_NOT_FOUND,
        category: category::REGISTRY_NETWORK,
        description: "Registry returned 404 for the package name.",
        exit_code: Some(40),
    },
    CodeMeta {
        name: ERR_AUBE_ACCESS_ENTITY_NOT_FOUND,
        category: category::REGISTRY_NETWORK,
        description: "Registry returned 404 for an access user, organization, or team.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_VERSION_NOT_FOUND,
        category: category::REGISTRY_NETWORK,
        description: "Package exists but the requested version doesn't.",
        exit_code: Some(41),
    },
    CodeMeta {
        name: ERR_AUBE_UNAUTHORIZED,
        category: category::REGISTRY_NETWORK,
        description: "Registry returned 401/403 — missing or invalid auth. Run `aube login`.",
        exit_code: Some(42),
    },
    CodeMeta {
        name: ERR_AUBE_WEB_LOGIN_RESPONSE_TOO_LARGE,
        category: category::REGISTRY_NETWORK,
        description: "The web-login token response exceeded the 64 KiB safety limit.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_OFFLINE,
        category: category::REGISTRY_NETWORK,
        description: "Offline mode and the requested resource isn't in the local cache.",
        exit_code: Some(43),
    },
    CodeMeta {
        name: ERR_AUBE_INVALID_PACKAGE_NAME,
        category: category::REGISTRY_NETWORK,
        description: "A name doesn't match npm's grammar — rejected before any I/O so a hostile manifest can't turn a package name into an arbitrary filesystem path.",
        exit_code: Some(44),
    },
    CodeMeta {
        name: ERR_AUBE_REGISTRY_WRITE_REJECTED,
        category: category::REGISTRY_NETWORK,
        description: "Registry rejected a publish/deprecate/owner write with a non-2xx response.",
        exit_code: Some(45),
    },
    CodeMeta {
        name: ERR_AUBE_MALICIOUS_PACKAGE,
        category: category::REGISTRY_NETWORK,
        description: "`aube add` or an install's OSV advisory check (`advisoryCheck`, `advisoryCheckOnInstall`, `advisoryBloomCheck`) refused a package because OSV reports it as malicious (`MAL-*` advisory). Hard block — confirmed-malicious advisories aren't a judgement call.",
        exit_code: Some(46),
    },
    CodeMeta {
        name: ERR_AUBE_SIMILAR_PACKAGE_NAME,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` refused a package whose name closely resembles a more popular npm package. This protects against typosquatting and slopsquatting.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
        category: category::REGISTRY_NETWORK,
        description: "`aube add` refused a package whose weekly downloads fall below `lowDownloadThreshold` in a non-interactive context (or when stdin is not a TTY). Pass `--allow-low-downloads` to bypass.",
        exit_code: Some(47),
    },
    CodeMeta {
        name: ERR_AUBE_NEW_PACKAGE_NAME,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` refused a package name first published within `minimumPackageAge`. This protects against newly registered slopsquatting names.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_PACKAGE_AGE_CHECK_FAILED,
        category: category::SUPPLY_CHAIN,
        description: "`aube add` couldn't verify a package name's registry creation time while `minimumPackageAge` was enabled, so the package-age gate failed closed.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_ADVISORY_CHECK_FAILED,
        category: category::REGISTRY_NETWORK,
        description: "An OSV advisory check couldn't complete — the live API was unreachable, or the local mirror / bloom filter couldn't refresh — and the governing setting (`advisoryCheck`, `advisoryCheckOnInstall`, or `advisoryBloomCheck`) is `required`. Distinct from `ERR_AUBE_MALICIOUS_PACKAGE` so CI tooling can tell a network outage from a confirmed malicious advisory.",
        exit_code: Some(49),
    },
    CodeMeta {
        name: ERR_AUBE_SECURITY_SCANNER_FATAL,
        category: category::SUPPLY_CHAIN,
        description: "User-configured `securityScanner` returned a `fatal`-level advisory against a package the user is trying to add. Bun-style pluggable scanner contract; the scanner itself decides what counts as fatal.",
        exit_code: Some(48),
    },
    CodeMeta {
        name: ERR_AUBE_SECURITY_SCANNER_FAILED,
        category: category::SUPPLY_CHAIN,
        description: "User-configured `securityScanner` couldn't be spawned, exited non-zero, timed out, or emitted unparseable JSON. Fail-closed by design: a configured scanner that can't run is treated as a refusal, not a free pass. Set `securityScanner = \"\"` to disable the integration when bootstrapping or recovering from a broken scanner.",
        exit_code: None,
    },
    // Scripts / build
    CodeMeta {
        name: ERR_AUBE_SCRIPT_NON_ZERO_EXIT,
        category: category::SCRIPTS,
        description: "A lifecycle script (`preinstall` / `install` / `postinstall` / a `package.json` script) exited non-zero.",
        exit_code: Some(50),
    },
    CodeMeta {
        name: ERR_AUBE_SCRIPT_SPAWN,
        category: category::SCRIPTS,
        description: "Couldn't spawn a script's interpreter (shell missing, jail setup failed, etc.).",
        exit_code: Some(51),
    },
    CodeMeta {
        name: ERR_AUBE_BUILD_POLICY_UNSUPPORTED_VALUE,
        category: category::SCRIPTS,
        description: "An entry in `allowBuilds` had a value that wasn't `true`/`false`.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_BUILD_POLICY_INVALID_VERSION_UNION,
        category: category::SCRIPTS,
        description: "An `allowBuilds` pattern's version union was unparseable.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_BUILD_POLICY_WILDCARD_WITH_VERSION,
        category: category::SCRIPTS,
        description: "An `allowBuilds` pattern combined a wildcard name with a version union.",
        exit_code: None,
    },
    // Linker
    CodeMeta {
        name: ERR_AUBE_PATCH_FAILED,
        category: category::LINKER,
        description: "Applying a `pnpm.patchedDependencies` patch failed.",
        exit_code: Some(60),
    },
    CodeMeta {
        name: ERR_AUBE_LINK_FAILED,
        category: category::LINKER,
        description: "Symlink / junction / hardlink couldn't be created — usually permissions or filesystem support.",
        exit_code: Some(61),
    },
    CodeMeta {
        name: ERR_AUBE_MISSING_PACKAGE_INDEX,
        category: category::LINKER,
        description: "A package could not be linked because its store index was unavailable and the package was not already materialized. Re-run the install; if it persists, report it at https://github.com/aubepkg/aube/discussions.",
        exit_code: Some(62),
    },
    CodeMeta {
        name: ERR_AUBE_MISSING_STORE_FILE,
        category: category::LINKER,
        description: "A package index references a CAS shard that doesn't exist on disk. Re-run install to re-fetch.",
        exit_code: Some(63),
    },
    CodeMeta {
        name: ERR_AUBE_UNSAFE_MODULES_DIR,
        category: category::LINKER,
        description: "The configured modules directory resolves to the project root or outside it, where linker cleanup could remove unrelated files.",
        exit_code: Some(64),
    },
    // Manifest / workspace
    CodeMeta {
        name: ERR_AUBE_MANIFEST_PARSE,
        category: category::MANIFEST_WORKSPACE,
        description: "A `package.json` had a syntax error. The diagnostic points at the offending byte.",
        exit_code: Some(70),
    },
    CodeMeta {
        name: ERR_AUBE_WORKSPACE_PARSE,
        category: category::MANIFEST_WORKSPACE,
        description: "An `aube-workspace.yaml` / `pnpm-workspace.yaml` was structurally invalid.",
        exit_code: Some(71),
    },
    CodeMeta {
        name: ERR_AUBE_MANIFEST_YAML_PARSE,
        category: category::MANIFEST_WORKSPACE,
        description: "A workspace YAML helper file was structurally invalid (no source pointer available).",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_INVALID_PACKAGE_EXTENSION,
        category: category::MANIFEST_WORKSPACE,
        description: "A `packageExtensions` entry had an invalid object shape or non-string dependency range.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FILTER_EMPTY,
        category: category::MANIFEST_WORKSPACE,
        description: "`--filter` was passed an empty selector.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FILTER_GIT_IO,
        category: category::MANIFEST_WORKSPACE,
        description: "A `--filter ...[ref]` selector failed to spawn `git`.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FILTER_GIT_FAILED,
        category: category::MANIFEST_WORKSPACE,
        description: "The git subprocess for a `--filter ...[ref]` selector exited non-zero.",
        exit_code: None,
    },
    // Engine / CLI
    CodeMeta {
        name: ERR_AUBE_UNSUPPORTED_ENGINE,
        category: category::ENGINE_CLI,
        description: "One or more packages declared an `engines` constraint incompatible with the running Node/aube and `engine-strict=true`.",
        exit_code: Some(80),
    },
    CodeMeta {
        name: ERR_AUBE_DLX_AMBIGUOUS_BIN,
        category: category::ENGINE_CLI,
        description: "`dlx` found multiple distinct executables and none matched the package name. Choose one with `aube dlx -p <package> <bin>`.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_DLX_NO_BIN,
        category: category::ENGINE_CLI,
        description: "`dlx` installed the package but found no executable to run. Name the package and its executable with `aube dlx -p <package> <bin>`, or the package and the command line with `aube dlx -p <package> -c '<command line>'`.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_UNKNOWN_COMMAND,
        category: category::ENGINE_CLI,
        description: "The named subcommand isn't a built-in aube command and isn't a script in the manifest.",
        exit_code: Some(81),
    },
    CodeMeta {
        name: ERR_AUBE_NPM_ONLY_COMMAND,
        category: category::ENGINE_CLI,
        description: "The user invoked an npm-only command (`whoami`, `token`, `owner`, `search`, `pkg`, `set-script`, `stage`) — aube doesn't implement these; run them with npm, or set `npmPath` to let aube delegate them.",
        exit_code: Some(82),
    },
    CodeMeta {
        name: ERR_AUBE_RECURSIVE_NOT_SUPPORTED,
        category: category::ENGINE_CLI,
        description: "A command was invoked under `--recursive` but doesn't support recursive execution.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_COMPLETION_FAILED,
        category: category::ENGINE_CLI,
        description: "`aube completion` couldn't invoke `usage` to render the shell completions.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_USAGE_SPEC_WRITE_FAILED,
        category: category::ENGINE_CLI,
        description: "`aube usage` couldn't write the CLI spec to stdout; the output would have been truncated.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_REMOVE_PRIOR_INSTALL_DIR,
        category: category::ENGINE_CLI,
        description: "Couldn't clean up a prior global install dir before re-installing.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_CONFIG_NESTED_AUBE_KEY,
        category: category::ENGINE_CLI,
        description: "`aube config set <prefix>.<sub> …` was used for a key whose prefix is an aube map setting (e.g. `allowBuilds.<pkg>`). Such nested writes would otherwise land in `.npmrc` where aube doesn't read them and npm warns/errors about the unknown key — set the map in workspace yaml or `package.json#aube.<prefix>` instead.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_CONFLICTING_BUILD_FLAGS,
        category: category::ENGINE_CLI,
        description: "`aube add` was passed the same package name in both `--allow-build` and `--deny-build`.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_ACCESS_INVALID_ARGUMENT,
        category: category::ENGINE_CLI,
        description: "`aube access` received an invalid access setting, permission level, team, or package argument.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_DIFF_INVALID_ARGUMENT,
        category: category::ENGINE_CLI,
        description: "`aube diff` was not given published package versions it can compare.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_PUBLISH_SOURCE_NOT_FOUND,
        category: category::ENGINE_CLI,
        description: "`aube publish` was given a package directory or tarball path that doesn't exist.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_SHIM_CREATE_FAILED,
        category: category::ENGINE_CLI,
        description: "`aube activate <shell>` couldn't create or refresh an executable shim in aube's shim directory.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_SHIM_EXEC_FAILED,
        category: category::ENGINE_CLI,
        description: "A runtime tool shim resolved its target but couldn't exec or spawn the selected tool.",
        exit_code: None,
    },
    // Node runtime (devEngines.runtime / .node-version / .nvmrc)
    CodeMeta {
        name: ERR_AUBE_RUNTIME_VERSION_UNSATISFIED,
        category: category::ENGINE_CLI,
        description: "The project requires a Node.js version that isn't available and policy forbids fetching it (`devEngines.runtime` with `onFail: \"error\"`, `runtimeOnFail=error`, or offline mode with nothing installed).",
        exit_code: Some(83),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_NO_MATCHING_VERSION,
        category: category::ENGINE_CLI,
        description: "No Node.js release in the dist index satisfies the requested version (bad range, unknown LTS codename, or no build for this platform).",
        exit_code: Some(84),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_DOWNLOAD_FAILED,
        category: category::ENGINE_CLI,
        description: "Fetching the Node.js dist index, checksum file, or release archive failed after retries.",
        exit_code: Some(85),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_CHECKSUM_MISMATCH,
        category: category::ENGINE_CLI,
        description: "A downloaded Node.js archive's SHA-256 didn't match the lockfile pin or `SHASUMS256.txt`. The archive is discarded and never retried automatically.",
        exit_code: Some(86),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_EXTRACT_FAILED,
        category: category::ENGINE_CLI,
        description: "A Node.js release archive was corrupt or contained unsafe entry paths.",
        exit_code: Some(87),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_MISE_INSTALL_FAILED,
        category: category::ENGINE_CLI,
        description: "Delegating a Node.js install to mise failed — `mise install node@<version>` exited non-zero or the install wasn't discoverable afterwards. Fatal only under `runtimeInstaller=mise`; `auto` falls back to aube's own download.",
        exit_code: Some(88),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_UNSUPPORTED_PLATFORM,
        category: category::ENGINE_CLI,
        description: "No official Node.js build exists for this OS/architecture/libc. Set `nodeDownloadMirrors` to a mirror that carries one, or install Node via mise/system.",
        exit_code: Some(89),
    },
    CodeMeta {
        name: ERR_AUBE_RUNTIME_IO,
        category: category::ENGINE_CLI,
        description: "A filesystem operation in the runtime store failed (lock acquisition, staging, or publishing an install). Not a download failure — the message names the failing path.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_SELF_UPDATE_UNSUPPORTED_PLATFORM,
        category: category::ENGINE_CLI,
        description: "`aube self-update` has no published aube release archive for this OS/architecture (e.g. FreeBSD, Intel macOS). Install aube via your system package manager or mise. Distinct from `ERR_AUBE_RUNTIME_UNSUPPORTED_PLATFORM`, which is about the Node.js download.",
        exit_code: None,
    },
    // Misc / safety
    CodeMeta {
        name: ERR_AUBE_INSTALL_CANCELLED,
        category: category::MISC_SAFETY,
        description: "An in-process install was cooperatively cancelled by its embedding host. Cancellation is observed at safe install boundaries so an in-flight filesystem phase is not abandoned mid-mutation.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_UNSAFE_INDEX_KEY,
        category: category::MISC_SAFETY,
        description: "A package index key tried to escape its directory (path traversal defense in depth).",
        exit_code: Some(90),
    },
    CodeMeta {
        name: ERR_AUBE_UNSAFE_SHEBANG_INTERPRETER,
        category: category::MISC_SAFETY,
        description: "A `#!` shebang named an unsafe interpreter when generating a shim — substituted with `node` instead. Reported as an error, but install continues.",
        exit_code: Some(91),
    },
    CodeMeta {
        name: ERR_AUBE_EMBED_INVALID_PROJECT,
        category: category::MISC_SAFETY,
        description: "An in-process embedder was given a project directory that could not be created, inspected, or resolved.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_EMBED_INSTALL_FAILED,
        category: category::MISC_SAFETY,
        description: "An in-process embedder could not initialize its host callback or received an install failure without a more specific stable code.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_EMBED_INVALID_SETTING,
        category: category::MISC_SAFETY,
        description: "An in-process embedder passed a setting default whose name is not a canonical aube setting.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_EMBED_ALREADY_INITIALIZED,
        category: category::MISC_SAFETY,
        description: "An in-process embedder tried to register setting defaults after the process already initialized its embedder profile.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FFI_INVALID_ARGUMENT,
        category: category::MISC_SAFETY,
        description: "A C ABI call received a null pointer, invalid UTF-8, malformed JSON, or an unsupported option value.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FFI_UNKNOWN_HANDLE,
        category: category::MISC_SAFETY,
        description: "A C ABI wait or cancellation call referenced an unknown or already-consumed operation handle.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FFI_RUNTIME,
        category: category::MISC_SAFETY,
        description: "The C ABI could not initialize or use its internal asynchronous runtime.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_FFI_PANIC,
        category: category::MISC_SAFETY,
        description: "A panic was caught at the C ABI boundary before it could cross into the host process.",
        exit_code: None,
    },
    CodeMeta {
        name: ERR_AUBE_UNSAFE_PACKAGE_NAME,
        category: category::MISC_SAFETY,
        description: "A package/dependency alias would escape its `node_modules` slot if linked.",
        exit_code: Some(92),
    },
    CodeMeta {
        name: ERR_AUBE_PATCHES_TRACKING_WRITE,
        category: category::MISC_SAFETY,
        description: "Couldn't write `.aube-applied-patches.json` after applying patches. Non-fatal; next install may miss stale patched entries.",
        exit_code: None,
    },
];
