//! Trust-policy enforcement.
//!
//! Mirrors pnpm's `failIfTrustDowngraded`
//! (resolving/npm-resolver/src/trustChecks.ts), verified against pnpm's
//! own test suite. Three trust-evidence sources, ranked
//! `StagedPublish (3) > TrustedPublisher (2) > Provenance (1)`. aube
//! only accepts the structured metadata shapes npm emits after
//! server-side checks: `_npmUser.approver` must be present, `_npmUser.trustedPublisher`
//! must name a publisher id, and `dist.attestations.provenance` must
//! name an SLSA provenance predicate. This is metadata-shape validation,
//! not install-time cryptographic verification of the attestation bundle.
//! The check runs immediately after a version is picked from a packument:
//! if any strictly older version of the same package had stronger trust
//! evidence, the install fails. Pre-2010 packuments without per-version
//! `time` entries error when the picked version isn't excluded — same as
//! pnpm.

use aube_registry::{NpmUser, Packument, VersionMetadata};
use std::time::{SystemTime, UNIX_EPOCH};

/// Trust-evidence ranks. Higher is stronger. Variants intentionally do
/// not derive `Ord` — the variant declaration order does not match the
/// rank order, so callers must go through [`Self::rank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustEvidence {
    StagedPublish,
    TrustedPublisher,
    Provenance,
}

impl TrustEvidence {
    pub fn rank(self) -> u8 {
        match self {
            Self::StagedPublish => 3,
            Self::TrustedPublisher => 2,
            Self::Provenance => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::StagedPublish => "staged publish approval",
            Self::TrustedPublisher => "trusted publisher",
            Self::Provenance => "provenance attestation",
        }
    }
}

/// Strongest trust evidence carried by a single version's metadata.
/// `_npmUser.approver` outranks `_npmUser.trustedPublisher`, which
/// outranks `dist.attestations.provenance`. A trusted publisher only
/// counts alongside provenance, matching pnpm: without the attestation
/// the publisher flag is just metadata.
pub fn evidence_for(meta: &VersionMetadata) -> Option<TrustEvidence> {
    classify(
        meta.npm_user.as_ref(),
        meta.dist
            .as_ref()
            .and_then(|d| d.attestations.as_ref())
            .and_then(|a| a.provenance.as_ref()),
    )
}

fn compact_evidence_for(meta: &aube_registry::VersionTrustMetadata) -> Option<TrustEvidence> {
    classify(
        meta.npm_user.as_ref(),
        meta.dist
            .as_ref()
            .and_then(|dist| dist.attestations.as_ref())
            .and_then(|attestations| attestations.provenance.as_ref()),
    )
}

fn classify(
    npm_user: Option<&NpmUser>,
    provenance: Option<&serde_json::Value>,
) -> Option<TrustEvidence> {
    if npm_user
        .and_then(|u| u.approver.as_ref())
        .is_some_and(is_approver)
    {
        return Some(TrustEvidence::StagedPublish);
    }
    let has_provenance = provenance.is_some_and(is_provenance);
    if has_provenance
        && npm_user
            .and_then(|u| u.trusted_publisher.as_ref())
            .is_some_and(is_trusted_publisher)
    {
        return Some(TrustEvidence::TrustedPublisher);
    }
    has_provenance.then_some(TrustEvidence::Provenance)
}

fn is_approver(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => a.iter().any(is_approver),
        serde_json::Value::Object(o) => o.values().any(is_approver),
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => {
            n.as_i64().is_some_and(|i| i != 0)
                || n.as_u64().is_some_and(|u| u != 0)
                || n.as_f64().is_some_and(|f| f != 0.0)
        }
    }
}

fn is_trusted_publisher(v: &serde_json::Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("id"))
        .and_then(|id| id.as_str())
        .is_some_and(|id| !id.is_empty())
}

fn is_provenance(v: &serde_json::Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("predicateType"))
        .and_then(|predicate| predicate.as_str())
        .is_some_and(|predicate| {
            predicate
                .strip_prefix("https://slsa.dev/provenance/v")
                .and_then(|suffix| suffix.chars().next())
                .is_some_and(|c| c.is_ascii_digit())
        })
}

#[derive(Debug)]
pub enum TrustCheckError {
    Downgrade(TrustDowngradeDetails),
    MissingTime(MissingTimeDetails),
}

#[derive(Debug)]
pub struct TrustDowngradeDetails {
    pub name: String,
    pub picked_version: String,
    pub current_evidence: Option<TrustEvidence>,
    pub prior_evidence: TrustEvidence,
    pub prior_version: String,
}

#[derive(Debug)]
pub struct MissingTimeDetails {
    pub name: String,
    pub version: String,
}

/// For each trust rank, the earliest release of a package's whole history
/// that carried it. The metadata primer's seeds keep only the newest
/// releases; these stand in for the rest. The strongest rank whose anchor
/// was published before a pick is the strongest evidence among every
/// release before it, so the check stays exact.
#[derive(Debug, Clone, Default)]
pub(crate) struct TrustAnchors {
    /// Indexed by rank minus one, over every release.
    pub(crate) all: [Option<TrustAnchor>; 3],
    /// The same over stable releases, which is what a stable pick compares.
    pub(crate) stable: [Option<TrustAnchor>; 3],
}

#[derive(Debug, Clone)]
pub(crate) struct TrustAnchor {
    pub(crate) version: String,
    pub(crate) published_at: String,
}

impl TrustAnchors {
    /// The strongest anchor published before `picked_time`.
    fn strongest_before(
        &self,
        picked_version: &str,
        picked_time: &str,
        stable_pick: bool,
    ) -> Option<PriorTrustEvidence> {
        let ranks = if stable_pick { &self.stable } else { &self.all };
        let evidence = [
            TrustEvidence::Provenance,
            TrustEvidence::TrustedPublisher,
            TrustEvidence::StagedPublish,
        ];
        ranks
            .iter()
            .zip(evidence)
            .rev()
            .find_map(|(anchor, evidence)| {
                let anchor = anchor.as_ref()?;
                (anchor.version != picked_version && anchor.published_at.as_str() < picked_time)
                    .then(|| PriorTrustEvidence {
                        version: anchor.version.clone(),
                        evidence,
                    })
            })
    }
}

/// The strongest trust evidence carried by a version published before the
/// selected release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorTrustEvidence {
    pub version: String,
    pub evidence: TrustEvidence,
}

/// Find the strongest trust evidence on a release published before
/// `picked_version`.
///
/// Stable releases ignore evidence from prereleases, matching
/// [`check_no_downgrade`]. Returns `None` when the selected version has no
/// publish time or no earlier release carries trust evidence.
pub fn strongest_prior_evidence(
    packument: &Packument,
    picked_version: &str,
) -> Option<PriorTrustEvidence> {
    let picked_time = packument.time.get(picked_version)?;
    let exclude_prereleases = aube_util::semver::Version::parse(picked_version)
        .map(|v| v.pre_release.is_empty())
        .unwrap_or(false);

    let mut best: Option<PriorTrustEvidence> = None;
    for (other_ver, other_meta) in &packument.versions {
        if other_ver == picked_version {
            continue;
        }
        let Some(other_time) = packument.time.get(other_ver) else {
            continue;
        };
        if other_time.as_str() >= picked_time.as_str() {
            continue;
        }
        if exclude_prereleases
            && let Ok(parsed) = aube_util::semver::Version::parse(other_ver)
            && !parsed.pre_release.is_empty()
        {
            continue;
        }
        let Some(evidence) = evidence_for(other_meta) else {
            continue;
        };
        match best {
            None => {
                best = Some(PriorTrustEvidence {
                    version: other_ver.clone(),
                    evidence,
                });
            }
            Some(ref current) if evidence.rank() > current.evidence.rank() => {
                best = Some(PriorTrustEvidence {
                    version: other_ver.clone(),
                    evidence,
                });
            }
            _ => {}
        }
        if matches!(
            best,
            Some(PriorTrustEvidence {
                evidence: TrustEvidence::StagedPublish,
                ..
            })
        ) {
            break;
        }
    }
    best
}

/// Whether `current` is weaker than `prior` enough to count as a downgrade.
///
/// Staged publish needs a human to approve each release, so a maintainer
/// who automates releases has to move to trusted publishing. Staged publish
/// followed by a trusted publisher with provenance is therefore accepted,
/// a deliberate divergence from pnpm. Dropping to provenance alone, to no
/// evidence, or going from trusted publisher to a weaker source still fails.
fn is_downgrade(current: Option<TrustEvidence>, prior: TrustEvidence) -> bool {
    if prior == TrustEvidence::StagedPublish && current == Some(TrustEvidence::TrustedPublisher) {
        return false;
    }
    current.map_or(0, TrustEvidence::rank) < prior.rank()
}

/// Run the trust-downgrade check. Returns `Ok(())` when the picked
/// version is acceptable (excluded, missing-evidence-everywhere, older
/// than `ignore_after_minutes`, or carrying evidence at least as strong
/// as the strongest prior version's). Errors otherwise.
///
/// Step ordering matters: exclude check runs *before* the time lookup
/// so an excluded `name@version` does not surface a `MissingTime` error
/// when the registry omits the `time` field. Verified against pnpm's
/// `does not fail with ERR_PNPM_MISSING_TIME when ... excluded` tests.
pub fn check_no_downgrade(
    packument: &Packument,
    picked_version: &str,
    picked_meta: &VersionMetadata,
    exclude: &TrustExcludeRules,
    ignore_after_minutes: Option<u64>,
) -> Result<(), TrustCheckError> {
    let picked_parsed = aube_util::semver::Version::parse(picked_version).ok();

    if let Some(ref pv) = picked_parsed {
        if exclude.matches(&packument.name, pv) {
            return Ok(());
        }
    } else if exclude.matches_name_only(&packument.name) {
        return Ok(());
    }

    // Registry doesn't publish `time` at all — local Verdaccio fixtures,
    // some private mirrors, ancient registry forks. Without per-version
    // publish times we can't compare evidence chronologically, so skip
    // the check rather than fail every install. This degrades the
    // protection but preserves install behavior against compliant
    // registries (npmjs.org, JSR, modern Verdaccio). Diverges from
    // pnpm's strict-throw behavior because trustPolicy is default-on
    // in aube — strict-throw against the long tail of registries that
    // omit `time` would make aube unusable on first install.
    if packument.time.is_empty() {
        return Ok(());
    }

    let Some(picked_time) = packument.time.get(picked_version) else {
        return Err(TrustCheckError::MissingTime(MissingTimeDetails {
            name: packument.name.clone(),
            version: picked_version.to_string(),
        }));
    };

    if let Some(minutes) = ignore_after_minutes
        && minutes > 0
        && let Some(cutoff) = cutoff_iso8601(minutes)
        && picked_time.as_str() < cutoff.as_str()
    {
        return Ok(());
    }

    let Some(prior) = strongest_prior_evidence(packument, picked_version) else {
        return Ok(());
    };

    let current = evidence_for(picked_meta);
    if is_downgrade(current, prior.evidence) {
        return Err(TrustCheckError::Downgrade(TrustDowngradeDetails {
            name: packument.name.clone(),
            picked_version: picked_version.to_string(),
            current_evidence: current,
            prior_evidence: prior.evidence,
            prior_version: prior.version,
        }));
    }
    Ok(())
}

/// Trust-policy check using the compact history fetched for an exact
/// dependency. The selected release remains full [`VersionMetadata`]; only
/// historical releases use the evidence-only representation.
#[cfg(test)]
fn check_no_downgrade_compact(
    packument: &Packument,
    picked_version: &str,
    picked_meta: &VersionMetadata,
    history: &std::collections::BTreeMap<String, aube_registry::VersionTrustMetadata>,
    exclude: &TrustExcludeRules,
    ignore_after_minutes: Option<u64>,
) -> Result<(), TrustCheckError> {
    check_no_downgrade_over_history(
        &packument.name,
        &packument.time,
        picked_version,
        evidence_for(picked_meta),
        history,
        None,
        exclude,
        ignore_after_minutes,
    )
}

/// Trust-policy check over a standalone compact trust history — no full
/// [`Packument`] or [`VersionMetadata`] in hand. Used by the lockfile
/// validator, which fetches [`aube_registry::PackumentTrustHistory`]
/// per name; `history.versions` here *includes* the picked version
/// (the shared loop skips it when ranking prior evidence).
pub fn check_no_downgrade_history(
    name: &str,
    history: &aube_registry::PackumentTrustHistory,
    picked_version: &str,
    picked_meta: &aube_registry::VersionTrustMetadata,
    exclude: &TrustExcludeRules,
    ignore_after_minutes: Option<u64>,
) -> Result<(), TrustCheckError> {
    check_no_downgrade_over_history(
        name,
        &history.time,
        picked_version,
        compact_evidence_for(picked_meta),
        &history.versions,
        None,
        exclude,
        ignore_after_minutes,
    )
}

/// Enforce the same policy over deferred metadata or a newer exact history.
/// `anchors` covers releases a primer seed leaves out; pass it only while
/// `packument` is that seed.
pub(crate) fn check_no_downgrade_resolution(
    packument: &aube_registry::ResolutionPackument,
    picked: &VersionMetadata,
    exact_history: Option<&std::collections::BTreeMap<String, aube_registry::VersionTrustMetadata>>,
    anchors: Option<&TrustAnchors>,
    exclude: &TrustExcludeRules,
    ignore_after_minutes: Option<u64>,
) -> Result<(), TrustCheckError> {
    if let Some(history) = exact_history {
        return check_no_downgrade_over_history(
            &packument.name,
            &packument.time,
            &picked.version,
            evidence_for(picked),
            history,
            anchors,
            exclude,
            ignore_after_minutes,
        );
    }
    check_no_downgrade_over_history(
        &packument.name,
        &packument.time,
        &picked.version,
        evidence_for(picked),
        packument
            .versions
            .iter()
            .map(|(version, metadata)| (version, metadata.trust_metadata())),
        anchors,
        exclude,
        ignore_after_minutes,
    )
}

/// Shared core for the compact-history trust checks: rank the strongest
/// prior evidence in `history` and reject a picked version that weakens
/// it. `history` may or may not contain `picked_version` itself — the
/// ranking loop always skips it.
#[allow(clippy::too_many_arguments)]
fn check_no_downgrade_over_history<'a>(
    name: &str,
    time: &std::collections::BTreeMap<String, String>,
    picked_version: &str,
    picked_evidence: Option<TrustEvidence>,
    history: impl IntoIterator<Item = (&'a String, &'a aube_registry::VersionTrustMetadata)>,
    anchors: Option<&TrustAnchors>,
    exclude: &TrustExcludeRules,
    ignore_after_minutes: Option<u64>,
) -> Result<(), TrustCheckError> {
    let picked_parsed = aube_util::semver::Version::parse(picked_version).ok();
    if let Some(ref version) = picked_parsed {
        if exclude.matches(name, version) {
            return Ok(());
        }
    } else if exclude.matches_name_only(name) {
        return Ok(());
    }
    if time.is_empty() {
        return Ok(());
    }
    let Some(picked_time) = time.get(picked_version) else {
        return Err(TrustCheckError::MissingTime(MissingTimeDetails {
            name: name.to_string(),
            version: picked_version.to_string(),
        }));
    };
    if let Some(minutes) = ignore_after_minutes
        && minutes > 0
        && let Some(cutoff) = cutoff_iso8601(minutes)
        && picked_time.as_str() < cutoff.as_str()
    {
        return Ok(());
    }

    let exclude_prereleases = picked_parsed
        .as_ref()
        .map(|version| version.pre_release.is_empty())
        .unwrap_or(false);
    let mut strongest: Option<PriorTrustEvidence> = None;
    for (version, meta) in history {
        if version == picked_version {
            continue;
        }
        let Some(published_at) = time.get(version) else {
            continue;
        };
        if published_at >= picked_time {
            continue;
        }
        if exclude_prereleases
            && let Ok(parsed) = aube_util::semver::Version::parse(version)
            && !parsed.pre_release.is_empty()
        {
            continue;
        }
        let Some(evidence) = compact_evidence_for(meta) else {
            continue;
        };
        if strongest
            .as_ref()
            .is_none_or(|current| evidence.rank() > current.evidence.rank())
        {
            strongest = Some(PriorTrustEvidence {
                version: version.clone(),
                evidence,
            });
        }
        if strongest
            .as_ref()
            .is_some_and(|prior| prior.evidence == TrustEvidence::StagedPublish)
        {
            break;
        }
    }
    if let Some(anchored) = anchors.and_then(|anchors| {
        anchors.strongest_before(picked_version, picked_time, exclude_prereleases)
    }) && strongest
        .as_ref()
        .is_none_or(|current| anchored.evidence.rank() > current.evidence.rank())
    {
        strongest = Some(anchored);
    }
    let Some(prior) = strongest else {
        return Ok(());
    };
    if is_downgrade(picked_evidence, prior.evidence) {
        return Err(TrustCheckError::Downgrade(TrustDowngradeDetails {
            name: name.to_string(),
            picked_version: picked_version.to_string(),
            current_evidence: picked_evidence,
            prior_evidence: prior.evidence,
            prior_version: prior.version,
        }));
    }
    Ok(())
}

pub(crate) fn cutoff_iso8601(minutes_ago: u64) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let cutoff_secs = now.saturating_sub(minutes_ago * 60);
    Some(crate::types::format_iso8601_utc(cutoff_secs))
}

/// Parsed `trustPolicyExclude` rules. Mirrors pnpm's
/// `createPackageVersionPolicy` (config/version-policy/src/index.ts).
/// Each rule is `<name>` (matches all versions, supports `*` glob in
/// the name) or `<name>@<semver-range>[ || <semver-range>]…` (no name
/// globs combined with versions).
pub const DEFAULT_TRUST_POLICY_EXCLUDES: &[&str] = &[
    // @octokit maintains several major-version lines in parallel and backports
    // fixes to older lines without provenance attestation. A backport (e.g.
    // @octokit/endpoint@9.0.6) is published after an attested newer major
    // (10.1.0), so the no-downgrade check flags the legitimate older release.
    "@octokit/endpoint",
    // @hono/node-server@1.19.15 (2026-07-24) was hand-published without
    // attestation after the trusted 2.0.10 release (2026-07-15). Trusted
    // publishing resumed with 1.19.17, so keep the exception version-scoped.
    "@hono/node-server@1.19.15",
    // webpack-dev-middleware@7.4.6 (2026-09-03) is a hand-published backport
    // on the 7.x maintenance line, released after the trusted 8.0.0 by the
    // same maintainer who published every earlier 7.x release. It is what
    // webpack-dev-server@5's `^7.4.2` range selects, so keep it version-scoped.
    "webpack-dev-middleware@7.4.6",
    // markdown-it@14.4.0 (2026-12-23) is a hand-published security backport on
    // the v14 line, released after the trusted 15.1.1 by the maintainer who
    // published every earlier 14.x release. Trusted publishing only covers the
    // 15.x line, and typedoc's `^14.3.0` range selects this version.
    "markdown-it@14.4.0",
    // @yarnpkg/libzip@3.2.2 (2025-09-18) was published by hand by Yarn's lead
    // maintainer after the release's CI publish broke, so it lacks the
    // provenance 3.2.1 has. Every `@yarnpkg/core` since 4.5.0 requires
    // `^3.2.2`, so no attested version satisfies it.
    // https://github.com/aubepkg/aube/issues/2135
    "@yarnpkg/libzip@3.2.2",
    // why-is-node-running@3.2.2 (2025-01-08) was published by the same npm
    // account as the attested 3.2.0 release, but without provenance metadata.
    // Keep the exception version-scoped so later releases remain protected.
    "why-is-node-running@3.2.2",
    // vercel moved CLI development to a private repository at 58.5.1. It still
    // publishes through npm Trusted Publishing, but npm cannot attach SLSA
    // provenance for a private source repo. Trusted-publisher metadata only
    // counts alongside provenance, so every later release looks like a
    // downgrade even though the full packument still says
    // `_npmUser.trustedPublisher.id = github`. The same cutoff applies to the
    // CLI's own dependencies: exempting `vercel` alone still fails the install
    // on the first of these. Each range starts at the first stable release
    // after which no later stable release restored provenance, checked against
    // the vercel@65.14.0 tree. Releases before the cutoff stay checked.
    "vercel@>=58.5.1",
    "@vercel/backends@>=0.8.32",
    "@vercel/build-utils@>=14.0.1",
    "@vercel/cervel@>=0.1.40",
    "@vercel/cli-auth@>=0.3.2",
    "@vercel/cli-config@>=0.2.2",
    "@vercel/cli-exec@>=1.0.1",
    "@vercel/container@>=0.1.1",
    "@vercel/detect-agent@>=1.2.4",
    "@vercel/elysia@>=0.1.109",
    "@vercel/error-utils@>=2.2.1",
    "@vercel/express@>=0.1.123",
    "@vercel/fastify@>=0.1.112",
    "@vercel/gatsby-plugin-vercel-analytics@>=1.0.12",
    "@vercel/gatsby-plugin-vercel-builder@>=2.2.35",
    "@vercel/go@>=3.10.4",
    "@vercel/h3@>=0.1.118",
    "@vercel/hono@>=0.2.112",
    "@vercel/hydrogen@>=1.4.1",
    "@vercel/koa@>=0.1.92",
    "@vercel/nestjs@>=0.2.113",
    "@vercel/next@>=4.21.1",
    "@vercel/node@>=5.9.5",
    "@vercel/oidc@>=3.8.2",
    "@vercel/python@>=6.55.1",
    "@vercel/python-analysis@>=0.13.1",
    "@vercel/redwood@>=2.5.1",
    "@vercel/remix-builder@>=5.9.2",
    "@vercel/ruby@>=3.0.0",
    "@vercel/rust@>=1.4.1",
    "@vercel/static-build@>=2.12.1",
    "@vercel/static-config@>=3.4.1",
    "@vercel/vc-native-darwin-arm64@>=58.7.0",
    "@vercel/vc-native-darwin-x64@>=58.7.0",
    "@vercel/vc-native-linux-arm64@>=58.7.0",
    "@vercel/vc-native-linux-x64@>=58.7.0",
    "@vercel/vc-native-win32-x64@>=59.19.1",
    "chokidar",
    "eslint-config-prettier",
    "eslint-import-resolver-typescript",
    "react-redux",
    "reselect",
    "semver",
    "ua-parser-js",
    "undici",
    "undici-types",
    "vite",
];

/// Built-in exemptions for every version at or above a floor, prereleases
/// included, as `(name, floor)`.
///
/// A `name@>=x.y.z-0` entry above cannot say this: semver only lets a
/// prerelease satisfy a range that has a prerelease bound with the same
/// `major.minor.patch`.
const DEFAULT_TRUST_POLICY_EXCLUDE_FLOORS: &[(&str, &str)] = &[
    // chromium-bidi moved from GitHub into the Chromium source tree. Releases
    // from 157.0.8080-0 on are published by a Google npm account with neither
    // trusted publishing nor provenance, all as prereleases of a new
    // `major.minor.patch`. Releases before the move stay checked.
    ("chromium-bidi", "157.0.8080-0"),
];

/// A parsed package-version policy: a set of `<name>[@<semver-range>…]`
/// rules with `*` name globs. pnpm backs both `trustPolicyExclude` and
/// `minimumReleaseAgeExclude` with the same `createPackageVersionPolicy`
/// engine, so we do too — `TrustExcludeRules` is the neutral
/// [`PackageVersionPolicy`] type seeded with the trust defaults, while
/// `minimumReleaseAgeExclude` builds an empty one from user rules only.
///
/// # Warning
///
/// Because this is an alias for [`TrustExcludeRules`],
/// `PackageVersionPolicy::default()` runs that type's [`Default`] impl,
/// which seeds [`DEFAULT_TRUST_POLICY_EXCLUDES`] (40+ well-known
/// packages). For the age gate that is wrong — it would silently exempt
/// those packages from `minimumReleaseAge`. Age-gate call sites must use
/// [`TrustExcludeRules::empty`]; never `default()`, `#[derive(Default)]`
/// on a containing struct, or `unwrap_or_default()`.
pub type PackageVersionPolicy = TrustExcludeRules;

#[derive(Debug, Clone)]
pub struct TrustExcludeRules {
    rules: Vec<TrustExcludeRule>,
}

impl Default for TrustExcludeRules {
    fn default() -> Self {
        // Parse the entries rather than assuming each is a bare name, so a
        // future `name@range` default actually works. The previous
        // `from_name_excludes` hardcoded `version_ranges: None`, which would
        // have compiled such an entry into a name matcher for the literal
        // string `"name@range"` — silently matching nothing and dropping the
        // exemption rather than erroring. Every current entry is a bare name,
        // for which this is behavior-identical. The list is a compile-time
        // constant, so a malformed entry is an authoring bug;
        // `default_excludes_known_provenance_churn_packages` asserts each one
        // parses.
        let mut defaults = Self::parse(DEFAULT_TRUST_POLICY_EXCLUDES)
            .expect("DEFAULT_TRUST_POLICY_EXCLUDES must be valid exclude patterns");
        defaults.rules.extend(
            DEFAULT_TRUST_POLICY_EXCLUDE_FLOORS
                .iter()
                .map(|&(name, floor)| TrustExcludeRule {
                    name_matcher: NameMatcher::compile(name),
                    versions: VersionSelector::AtLeast(
                        aube_util::semver::Version::parse(floor)
                            .expect("DEFAULT_TRUST_POLICY_EXCLUDE_FLOORS must be valid versions"),
                    ),
                }),
        );
        defaults
    }
}

#[derive(Debug, Clone)]
struct TrustExcludeRule {
    name_matcher: NameMatcher,
    versions: VersionSelector,
}

#[derive(Debug, Clone)]
enum VersionSelector {
    /// Every version of any name match.
    Any,
    /// Versions satisfying one of the ranges.
    Ranges(Vec<aube_util::semver::Range>),
    /// Versions ordered at or after the floor, prereleases included. Only
    /// built-in defaults use this; no user pattern parses into it.
    AtLeast(aube_util::semver::Version),
}

#[derive(Debug, Clone)]
enum NameMatcher {
    Exact(String),
    Glob(GlobMatcher),
    Any,
}

#[derive(Debug, Clone)]
struct GlobMatcher {
    parts: Vec<String>,
    leading_wildcard: bool,
    trailing_wildcard: bool,
}

// Shared by both `trustPolicyExclude` and `minimumReleaseAgeExclude`, so
// the message text stays setting-neutral — the caller's log line names
// the specific setting the bad entry came from.
#[derive(Debug, thiserror::Error, jdx_err::Diagnostic)]
pub enum TrustExcludeParseError {
    #[error("invalid exclude pattern `{pattern}`: version selectors must be valid semver ranges")]
    #[diagnostic(code(ERR_AUBE_TRUST_EXCLUDE_INVALID_VERSION_UNION))]
    InvalidVersionUnion { pattern: String },
    #[error(
        "invalid exclude pattern `{pattern}`: name patterns (`*`) cannot be combined with version unions"
    )]
    #[diagnostic(code(ERR_AUBE_TRUST_EXCLUDE_NAME_GLOB_WITH_VERSIONS))]
    NameGlobWithVersions { pattern: String },
}

impl TrustExcludeRules {
    /// A policy that matches nothing. Used as the
    /// `minimumReleaseAgeExclude` default — unlike [`Default`], which
    /// seeds the trust-specific exclude list, the age gate must start
    /// with no exemptions.
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Adds `other`'s rules after this policy's own.
    pub fn extend(&mut self, other: Self) {
        self.rules.extend(other.rules);
    }

    /// Return whether this policy excludes `name@version`.
    pub fn excludes(&self, name: &str, version: &str) -> bool {
        match aube_util::semver::Version::parse(version) {
            Ok(version) => self.matches(name, &version),
            Err(_) => self.matches_name_only(name),
        }
    }

    pub fn with_defaults_and_user_rules(user_rules: Self) -> Self {
        let mut rules = Self::default();
        rules.rules.extend(user_rules.rules);
        rules
    }

    pub fn parse<I, S>(patterns: I) -> Result<Self, TrustExcludeParseError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            rules.push(parse_one(pattern)?);
        }
        Ok(Self { rules })
    }

    /// Parse a list of patterns, keeping every rule that succeeds and
    /// returning the per-pattern errors for everything that didn't.
    /// Lets the caller log malformed entries individually without
    /// dropping the rules that did parse — a strict batch `parse` would
    /// turn one typo into a silent security regression where every
    /// exclude vanishes.
    pub fn parse_lossy<I, S>(patterns: I) -> (Self, Vec<TrustExcludeParseError>)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        let mut errors = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            match parse_one(pattern) {
                Ok(rule) => rules.push(rule),
                Err(err) => errors.push(err),
            }
        }
        (Self { rules }, errors)
    }

    /// Whether a rule exempts `name@version`.
    pub fn matches(&self, name: &str, version: &aube_util::semver::Version) -> bool {
        for rule in &self.rules {
            if !rule.name_matcher.matches(name) {
                continue;
            }
            let matched = match &rule.versions {
                VersionSelector::Any => true,
                VersionSelector::Ranges(ranges) => ranges.iter().any(|r| version.satisfies(r)),
                VersionSelector::AtLeast(floor) => version >= floor,
            };
            if matched {
                return true;
            }
        }
        false
    }

    /// Whether a rule without a version selector names `name`, exempting
    /// every release of the package. Also used when the picked version
    /// string fails semver parse — only a no-version rule can match in that
    /// case (pnpm behavior: `evaluateVersionPolicy` returns `true` for
    /// name-only rules before the version array branch is taken).
    pub fn matches_name_only(&self, name: &str) -> bool {
        self.rules
            .iter()
            .any(|r| matches!(r.versions, VersionSelector::Any) && r.name_matcher.matches(name))
    }

    /// Whether any rule, name-only or version-specific, names `name`.
    pub(crate) fn names_package(&self, name: &str) -> bool {
        self.rules.iter().any(|r| r.name_matcher.matches(name))
    }
}

/// Package names exempt from the `blockExoticSubdeps` gate.
///
/// Deliberately *not* a [`PackageVersionPolicy`]: that type matches
/// `name@<semver-range>`, and an exotic dependency is identified by a URL
/// or a path rather than a registry version, so a range has nothing to
/// test against. Accepting `xlsx@^0.20` here would compile to a rule that
/// never fires, silently dropping the exemption the user asked for — the
/// same failure mode [`TrustExcludeRules::default`] documents. So the
/// parser rejects version selectors instead.
#[derive(Debug, Clone, Default)]
pub struct ExoticSubdepAllowlist {
    matchers: Vec<NameMatcher>,
}

#[derive(Debug, thiserror::Error, jdx_err::Diagnostic)]
pub enum ExoticSubdepAllowlistParseError {
    #[error(
        "invalid blockExoticSubdepsExclude entry `{pattern}`: expected a package name or `*` glob, not a version selector — an exotic dependency is identified by its URL or path, so there is no version to match"
    )]
    #[diagnostic(code(ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_HAS_VERSION))]
    HasVersionSelector { pattern: String },
    #[error(
        "invalid blockExoticSubdepsExclude entry `{pattern}`: not a package name — a scoped name needs both parts (`@scope/name`, or `@scope/*` to match the scope)"
    )]
    #[diagnostic(code(ERR_AUBE_EXOTIC_SUBDEP_EXCLUDE_INVALID_NAME))]
    InvalidPackageName { pattern: String },
}

/// Reject entries [`NameMatcher::compile`] would turn into a matcher that
/// cannot match any real package name — `@scope` with no second half,
/// `foo/bar` unscoped, `@scope/pkg/extra`. Each compiles to a matcher for a
/// string no dependency can be called, so the entry silently exempts
/// nothing; warning makes the mistake visible instead of leaving a dead
/// exemption in place.
///
/// This checks *shape* — where slashes may appear — and deliberately stops
/// there rather than reimplementing npm's name grammar. Over-rejecting is
/// the worse error here: it breaks an allowlist that works, whereas an
/// entry that merely fails to match leaves the install blocked with the
/// original error, which is visible. Notably, uppercase is invalid for new
/// npm packages but plenty of real ones predate that rule (`JSONStream`),
/// so case is not policed.
fn exotic_name_is_well_formed(name: &str) -> bool {
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return false;
    }
    match name.strip_prefix('@') {
        // Scoped: exactly one `/`, with both halves non-empty. Either half
        // may be a glob (`@myorg/*`, `@*/pkg`).
        Some(rest) => match rest.split_once('/') {
            Some((scope, package)) => {
                !scope.is_empty() && !package.is_empty() && !package.contains('/')
            }
            None => false,
        },
        // Unscoped names cannot contain a path separator at all.
        None => !name.contains('/'),
    }
}

impl ExoticSubdepAllowlist {
    /// An allowlist that matches nothing — the default, so the gate stays
    /// whole until someone names a package.
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.matchers.len()
    }

    /// Whether `name` may be resolved from a non-registry source.
    pub fn allows(&self, name: &str) -> bool {
        self.matchers.iter().any(|m| m.matches(name))
    }

    /// Parse a list of patterns, keeping every entry that succeeds and
    /// returning the per-entry errors for the rest. Same reasoning as
    /// [`TrustExcludeRules::parse_lossy`]: one typo must not drop the
    /// entries that did parse, because here that would fail an install
    /// the user had already approved rather than fail open.
    pub fn parse_lossy<I, S>(patterns: I) -> (Self, Vec<ExoticSubdepAllowlistParseError>)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut matchers = Vec::new();
        let mut errors = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            match split_name_and_versions(pattern) {
                (_, Some(_)) => errors.push(ExoticSubdepAllowlistParseError::HasVersionSelector {
                    pattern: pattern.to_string(),
                }),
                (name, None) if !exotic_name_is_well_formed(name) => {
                    errors.push(ExoticSubdepAllowlistParseError::InvalidPackageName {
                        pattern: pattern.to_string(),
                    })
                }
                (name, None) => matchers.push(NameMatcher::compile(name)),
            }
        }
        (Self { matchers }, errors)
    }
}

/// Split `<name>[@<versions>]` on the separator that isn't a scope marker,
/// so a scoped name's leading `@` isn't mistaken for a version selector.
fn split_name_and_versions(pattern: &str) -> (&str, Option<&str>) {
    let at_index = match pattern.strip_prefix('@') {
        // Scoped name: the leading `@` is the scope marker, so the version
        // separator is the next `@`, offset back past the one we stripped.
        Some(rest) => rest.find('@').map(|i| i + 1),
        None => pattern.find('@'),
    };
    match at_index {
        Some(i) => (&pattern[..i], Some(&pattern[i + 1..])),
        None => (pattern, None),
    }
}

fn parse_one(pattern: &str) -> Result<TrustExcludeRule, TrustExcludeParseError> {
    let (name_part, versions_part) = split_name_and_versions(pattern);

    let versions = match versions_part {
        None => VersionSelector::Any,
        Some(versions_str) => {
            if name_part.contains('*') {
                return Err(TrustExcludeParseError::NameGlobWithVersions {
                    pattern: pattern.to_string(),
                });
            }
            let mut parsed = Vec::new();
            for chunk in versions_str.split("||") {
                let trimmed = chunk.trim();
                if trimmed.is_empty() {
                    return Err(TrustExcludeParseError::InvalidVersionUnion {
                        pattern: pattern.to_string(),
                    });
                }
                let r = aube_util::semver::Range::parse(trimmed).map_err(|_| {
                    TrustExcludeParseError::InvalidVersionUnion {
                        pattern: pattern.to_string(),
                    }
                })?;
                parsed.push(r);
            }
            VersionSelector::Ranges(parsed)
        }
    };

    Ok(TrustExcludeRule {
        name_matcher: NameMatcher::compile(name_part),
        versions,
    })
}

impl NameMatcher {
    fn compile(pattern: &str) -> Self {
        if pattern == "*" {
            return Self::Any;
        }
        if !pattern.contains('*') {
            return Self::Exact(pattern.to_string());
        }
        let parts: Vec<String> = pattern.split('*').map(str::to_string).collect();
        Self::Glob(GlobMatcher {
            leading_wildcard: parts.first().is_some_and(String::is_empty),
            trailing_wildcard: parts.last().is_some_and(String::is_empty),
            parts: parts.into_iter().filter(|s| !s.is_empty()).collect(),
        })
    }

    fn matches(&self, input: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(s) => s == input,
            Self::Glob(g) => g.matches(input),
        }
    }
}

impl GlobMatcher {
    fn matches(&self, input: &str) -> bool {
        if self.parts.is_empty() {
            return true;
        }
        let mut cursor = 0usize;
        for (i, segment) in self.parts.iter().enumerate() {
            let search_window = &input[cursor..];
            let is_first = i == 0;
            let is_last = i == self.parts.len() - 1;
            if is_first && !self.leading_wildcard {
                if !search_window.starts_with(segment.as_str()) {
                    return false;
                }
                cursor += segment.len();
            } else if is_last && !self.trailing_wildcard {
                if !search_window.ends_with(segment.as_str()) {
                    return false;
                }
                if search_window.len() < segment.len() {
                    return false;
                }
                cursor = input.len();
            } else {
                let Some(idx) = search_window.find(segment.as_str()) else {
                    return false;
                };
                cursor += idx + segment.len();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_registry::{Attestations, Dist, NpmUser};
    use std::collections::BTreeMap;

    fn version(name: &str, ver: &str) -> VersionMetadata {
        VersionMetadata {
            name: name.to_string(),
            version: ver.to_string(),
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            bundled_dependencies: None,
            dist: Some(Dist {
                tarball: format!("https://r/{name}/-/{name}-{ver}.tgz"),
                integrity: None,
                shasum: None,
                unpacked_size: None,
                attestations: None,
            }),
            os: vec![],
            cpu: vec![],
            libc: vec![],
            engines: BTreeMap::new(),
            license: None,
            funding_url: None,
            bin: BTreeMap::new(),
            has_install_script: false,
            deprecated: None,
            npm_user: None,
        }
    }

    fn with_provenance(mut v: VersionMetadata) -> VersionMetadata {
        let dist = v.dist.as_mut().unwrap();
        dist.attestations = Some(Attestations {
            provenance: Some(serde_json::json!({
                "predicateType": "https://slsa.dev/provenance/v1"
            })),
        });
        v
    }

    fn with_trusted_publisher(mut v: VersionMetadata) -> VersionMetadata {
        v.npm_user = Some(NpmUser {
            approver: None,
            trusted_publisher: Some(serde_json::json!({"id": "gh"})),
        });
        v
    }

    fn with_staged_publish(mut v: VersionMetadata) -> VersionMetadata {
        v.npm_user.get_or_insert_with(NpmUser::default).approver =
            Some(serde_json::json!({"name": "release-manager"}));
        v
    }

    fn packument(name: &str, versions: Vec<(&str, &str, VersionMetadata)>) -> Packument {
        let mut p = Packument {
            name: name.to_string(),
            modified: None,
            versions: BTreeMap::new(),
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        for (ver, time, meta) in versions {
            p.versions.insert(ver.to_string(), meta);
            p.time.insert(ver.to_string(), time.to_string());
        }
        p
    }

    #[test]
    fn evidence_trusted_publisher_outranks_provenance() {
        let v = with_trusted_publisher(with_provenance(version("foo", "1.0.0")));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::TrustedPublisher));
    }

    #[test]
    fn evidence_staged_publish_outranks_trusted_publisher() {
        let v = with_staged_publish(with_trusted_publisher(with_provenance(version(
            "foo", "1.0.0",
        ))));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::StagedPublish));
    }

    #[test]
    fn evidence_provenance_only() {
        let v = with_provenance(version("foo", "1.0.0"));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::Provenance));
    }

    #[test]
    fn evidence_npm_user_without_trusted_publisher_is_none() {
        let mut v = version("foo", "1.0.0");
        v.npm_user = Some(NpmUser {
            approver: None,
            trusted_publisher: None,
        });
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn evidence_malformed_trusted_publisher_is_none() {
        let mut v = with_provenance(version("foo", "1.0.0"));
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(0.0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"id": ""}),
        ] {
            v.npm_user = Some(NpmUser {
                approver: None,
                trusted_publisher: Some(malformed.clone()),
            });
            assert_eq!(
                evidence_for(&v),
                Some(TrustEvidence::Provenance),
                "{malformed:?} should not count as trusted-publisher evidence"
            );
        }
    }

    #[test]
    fn evidence_empty_approver_is_none() {
        let mut v = version("foo", "1.0.0");
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(0.0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!([null]),
            serde_json::json!([false]),
            serde_json::json!([""]),
            serde_json::json!([[], {}]),
            serde_json::json!({}),
            serde_json::json!({"name": null}),
            serde_json::json!({"name": null, "email": null}),
            serde_json::json!({"name": ""}),
            serde_json::json!({"nested": {}}),
        ] {
            v.npm_user = Some(NpmUser {
                approver: Some(malformed.clone()),
                trusted_publisher: None,
            });
            assert_eq!(
                evidence_for(&v),
                None,
                "{malformed:?} should not count as staged-publish evidence"
            );
        }
    }

    #[test]
    fn evidence_truthy_scalar_approver_counts() {
        let mut v = version("foo", "1.0.0");
        for approver in [
            serde_json::Value::Bool(true),
            serde_json::json!(1),
            serde_json::json!("release-manager"),
            serde_json::json!(["release-manager"]),
            serde_json::json!({"name": "release-manager"}),
        ] {
            v.npm_user = Some(NpmUser {
                approver: Some(approver.clone()),
                trusted_publisher: None,
            });
            assert_eq!(
                evidence_for(&v),
                Some(TrustEvidence::StagedPublish),
                "{approver:?} should count as staged-publish evidence"
            );
        }
    }

    #[test]
    fn evidence_malformed_provenance_is_none() {
        let mut v = version("foo", "1.0.0");
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"predicateType": ""}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/"}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/v"}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/latest"}),
            serde_json::json!({"predicateType": "https://example.com/provenance/v1"}),
        ] {
            v.dist.as_mut().unwrap().attestations = Some(Attestations {
                provenance: Some(malformed.clone()),
            });
            assert_eq!(
                evidence_for(&v),
                None,
                "{malformed:?} should not count as provenance evidence"
            );
        }
    }

    #[test]
    fn evidence_structured_trusted_publisher_counts() {
        let mut v = with_provenance(version("foo", "1.0.0"));
        v.npm_user = Some(NpmUser {
            approver: None,
            trusted_publisher: Some(serde_json::json!({
                "id": "github",
                "oidcConfigId": "oidc:example"
            })),
        });
        assert_eq!(evidence_for(&v), Some(TrustEvidence::TrustedPublisher));
    }

    #[test]
    fn evidence_trusted_publisher_without_provenance_is_none() {
        let v = with_trusted_publisher(version("foo", "1.0.0"));
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn evidence_top_level_approver_is_ignored() {
        let v: VersionMetadata = serde_json::from_value(serde_json::json!({
            "name": "foo",
            "version": "1.0.0",
            "approver": {"name": "release-manager"}
        }))
        .unwrap();
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn evidence_npm_user_approver_from_packument_is_staged_publish() {
        let v: VersionMetadata = serde_json::from_value(serde_json::json!({
            "name": "foo",
            "version": "1.0.0",
            "_npmUser": {"name": "bot", "approver": {"name": "release-manager"}}
        }))
        .unwrap();
        assert_eq!(evidence_for(&v), Some(TrustEvidence::StagedPublish));
    }

    #[test]
    fn evidence_none_when_neither() {
        let v = version("foo", "1.0.0");
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn no_evidence_anywhere_passes() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                ("2.0.0", "2025-02-01T00:00:00.000Z", version("foo", "2.0.0")),
            ],
        );
        let picked = p.versions.get("2.0.0").unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(result.is_ok());
    }

    #[test]
    fn first_attested_version_passes() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("1.0.0").unwrap();
        let result = check_no_downgrade(&p, "1.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(
            result.is_ok(),
            "version 1.0.0 was published first; it has nothing prior to compare against"
        );
    }

    #[test]
    fn downgrade_provenance_to_none_fails() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None)
            .expect_err("3.0.0 should fail: prior version had provenance, this one has none");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::Provenance);
                assert_eq!(d.prior_version, "2.0.0");
                assert_eq!(d.current_evidence, None);
            }
            _ => panic!("expected Downgrade"),
        }
    }

    fn anchor(version: &str, published_at: &str) -> Option<TrustAnchor> {
        Some(TrustAnchor {
            version: version.to_string(),
            published_at: published_at.to_string(),
        })
    }

    fn check_with_anchors(
        p: &Packument,
        picked: &str,
        anchors: Option<&TrustAnchors>,
    ) -> Result<(), TrustCheckError> {
        let resolution = aube_registry::ResolutionPackument::from(p.clone());
        check_no_downgrade_resolution(
            &resolution,
            &p.versions[picked],
            None,
            anchors,
            &TrustExcludeRules::default(),
            None,
        )
    }

    #[test]
    fn primer_anchor_catches_evidence_the_seed_left_out() {
        // The seed kept only 3.0.0; 1.0.0, which had provenance, fell out.
        let p = packument(
            "foo",
            vec![("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0"))],
        );
        let anchors = TrustAnchors {
            all: [anchor("1.0.0", "2025-01-01T00:00:00.000Z"), None, None],
            stable: [anchor("1.0.0", "2025-01-01T00:00:00.000Z"), None, None],
        };
        assert!(check_with_anchors(&p, "3.0.0", None).is_ok());
        let Err(TrustCheckError::Downgrade(details)) =
            check_with_anchors(&p, "3.0.0", Some(&anchors))
        else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.prior_version, "1.0.0");
        assert_eq!(details.prior_evidence, TrustEvidence::Provenance);
    }

    #[test]
    fn primer_anchor_published_after_the_pick_is_not_prior() {
        let p = packument(
            "foo",
            vec![("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0"))],
        );
        let later = anchor("4.0.0", "2025-04-01T00:00:00.000Z");
        let anchors = TrustAnchors {
            all: [later.clone(), later.clone(), None],
            stable: [later.clone(), later, None],
        };
        assert!(check_with_anchors(&p, "3.0.0", Some(&anchors)).is_ok());
    }

    #[test]
    fn primer_anchors_follow_the_prerelease_rule() {
        // A trusted-publisher prerelease came first; the first stable release
        // with evidence had provenance only.
        let p = packument(
            "foo",
            vec![
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_provenance(version("foo", "3.0.0")),
                ),
                (
                    "3.1.0-rc.1",
                    "2025-03-02T00:00:00.000Z",
                    with_provenance(version("foo", "3.1.0-rc.1")),
                ),
            ],
        );
        let anchors = TrustAnchors {
            all: [
                anchor("1.0.0", "2025-01-01T00:00:00.000Z"),
                anchor("2.0.0-beta.1", "2025-02-01T00:00:00.000Z"),
                None,
            ],
            stable: [anchor("1.0.0", "2025-01-01T00:00:00.000Z"), None, None],
        };
        assert!(check_with_anchors(&p, "3.0.0", Some(&anchors)).is_ok());
        let Err(TrustCheckError::Downgrade(details)) =
            check_with_anchors(&p, "3.1.0-rc.1", Some(&anchors))
        else {
            panic!("a prerelease pick compares prerelease history");
        };
        assert_eq!(details.prior_version, "2.0.0-beta.1");
        assert_eq!(details.prior_evidence, TrustEvidence::TrustedPublisher);
    }

    #[test]
    fn primer_anchor_outranks_weaker_kept_history() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_provenance(version("foo", "3.0.0")),
                ),
            ],
        );
        let anchors = TrustAnchors {
            all: [
                anchor("1.0.0", "2025-01-01T00:00:00.000Z"),
                anchor("1.5.0", "2025-01-15T00:00:00.000Z"),
                None,
            ],
            stable: [
                anchor("1.0.0", "2025-01-01T00:00:00.000Z"),
                anchor("1.5.0", "2025-01-15T00:00:00.000Z"),
                None,
            ],
        };
        assert!(check_with_anchors(&p, "3.0.0", None).is_ok());
        let Err(TrustCheckError::Downgrade(details)) =
            check_with_anchors(&p, "3.0.0", Some(&anchors))
        else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.prior_version, "1.5.0");
        assert_eq!(details.prior_evidence, TrustEvidence::TrustedPublisher);
    }

    #[test]
    fn compact_history_preserves_downgrade_detection() {
        let p = packument(
            "foo",
            vec![("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0"))],
        );
        let history = BTreeMap::from([
            (
                "2.0.0".to_string(),
                aube_registry::VersionTrustMetadata {
                    npm_user: None,
                    dist: Some(aube_registry::VersionTrustDist {
                        attestations: Some(Attestations {
                            provenance: Some(serde_json::json!({
                                "predicateType": "https://slsa.dev/provenance/v1"
                            })),
                        }),
                    }),
                },
            ),
            (
                "3.0.0".to_string(),
                aube_registry::VersionTrustMetadata {
                    npm_user: None,
                    dist: None,
                },
            ),
        ]);
        let mut p = p;
        p.time
            .insert("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string());
        let picked = &p.versions["3.0.0"];

        let err = check_no_downgrade_compact(
            &p,
            "3.0.0",
            picked,
            &history,
            &TrustExcludeRules::default(),
            None,
        )
        .expect_err("compact prior provenance must still block a downgrade");
        let TrustCheckError::Downgrade(details) = err else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.prior_version, "2.0.0");
        assert_eq!(details.prior_evidence, TrustEvidence::Provenance);
    }

    #[test]
    fn history_allows_staged_publish_to_trusted_publisher_but_not_provenance_only() {
        let provenance = || aube_registry::VersionTrustDist {
            attestations: Some(Attestations {
                provenance: Some(serde_json::json!({
                    "predicateType": "https://slsa.dev/provenance/v1"
                })),
            }),
        };
        let staged = aube_registry::VersionTrustMetadata {
            npm_user: Some(NpmUser {
                approver: Some(serde_json::json!({"name": "maintainer"})),
                trusted_publisher: None,
            }),
            dist: None,
        };
        let trusted = aube_registry::VersionTrustMetadata {
            npm_user: Some(NpmUser {
                approver: None,
                trusted_publisher: Some(serde_json::json!({"id": "github"})),
            }),
            dist: Some(provenance()),
        };
        let provenance_only = aube_registry::VersionTrustMetadata {
            npm_user: None,
            dist: Some(provenance()),
        };
        let history =
            |latest: &aube_registry::VersionTrustMetadata| aube_registry::PackumentTrustHistory {
                time: BTreeMap::from([
                    ("1.0.0".to_string(), "2025-01-01T00:00:00.000Z".to_string()),
                    ("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string()),
                ]),
                versions: BTreeMap::from([
                    ("1.0.0".to_string(), staged.clone()),
                    ("2.0.0".to_string(), latest.clone()),
                ]),
            };
        let check = |latest: &aube_registry::VersionTrustMetadata| {
            check_no_downgrade_history(
                "foo",
                &history(latest),
                "2.0.0",
                latest,
                &TrustExcludeRules::default(),
                None,
            )
        };

        check(&trusted).expect("staged publish → trusted publisher is not a downgrade");
        assert!(matches!(
            check(&provenance_only),
            Err(TrustCheckError::Downgrade(_))
        ));
    }

    #[test]
    fn standalone_history_detects_downgrade_and_skips_picked_version() {
        let trust_meta =
            |dist: Option<aube_registry::VersionTrustDist>| aube_registry::VersionTrustMetadata {
                npm_user: None,
                dist,
            };
        let provenance_dist = aube_registry::VersionTrustDist {
            attestations: Some(Attestations {
                provenance: Some(serde_json::json!({
                    "predicateType": "https://slsa.dev/provenance/v1"
                })),
            }),
        };
        // Unlike the compact map, the standalone history includes the
        // picked version itself — the ranking loop must skip it even
        // when it carries evidence.
        let history = aube_registry::PackumentTrustHistory {
            time: BTreeMap::from([
                ("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string()),
                ("3.0.0".to_string(), "2025-03-01T00:00:00.000Z".to_string()),
            ]),
            versions: BTreeMap::from([
                ("2.0.0".to_string(), trust_meta(Some(provenance_dist))),
                ("3.0.0".to_string(), trust_meta(None)),
            ]),
        };

        let picked = &history.versions["3.0.0"];
        let err = check_no_downgrade_history(
            "foo",
            &history,
            "3.0.0",
            picked,
            &TrustExcludeRules::default(),
            None,
        )
        .expect_err("prior provenance must block a downgrade");
        let TrustCheckError::Downgrade(details) = err else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.name, "foo");
        assert_eq!(details.prior_version, "2.0.0");
        assert_eq!(details.prior_evidence, TrustEvidence::Provenance);
        assert_eq!(details.current_evidence, None);

        // Same history, but picking the version that carries the
        // evidence: no prior outranks it, so the check passes.
        let picked = &history.versions["2.0.0"];
        check_no_downgrade_history(
            "foo",
            &history,
            "2.0.0",
            picked,
            &TrustExcludeRules::default(),
            None,
        )
        .expect("strongest evidence so far must pass");
    }

    #[test]
    fn downgrade_trusted_publisher_to_provenance_fails() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_trusted_publisher(with_provenance(version("foo", "2.0.0"))),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_provenance(version("foo", "3.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None)
            .expect_err("trustedPublisher → provenance is a downgrade");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::TrustedPublisher);
                assert_eq!(d.current_evidence, Some(TrustEvidence::Provenance));
            }
            _ => panic!("expected Downgrade"),
        }
    }

    #[test]
    fn staged_publish_to_trusted_publisher_with_provenance_passes() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_staged_publish(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_trusted_publisher(with_provenance(version("foo", "3.0.0"))),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None)
            .expect("staged publish → trusted publisher is not a downgrade");
    }

    #[test]
    fn downgrade_staged_publish_to_provenance_only_fails() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_staged_publish(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_provenance(version("foo", "3.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None)
            .expect_err("staged publish → provenance only is a downgrade");
        assert!(matches!(err, TrustCheckError::Downgrade(_)));
    }

    #[test]
    fn staged_publish_after_trusted_publisher_passes() {
        let p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_trusted_publisher(with_provenance(version("foo", "1.0.0"))),
                ),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_staged_publish(version("foo", "2.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("2.0.0").unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(result.is_ok());
    }

    #[test]
    fn same_trust_level_passes() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_trusted_publisher(with_provenance(version("foo", "2.0.0"))),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_trusted_publisher(with_provenance(version("foo", "3.0.0"))),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(result.is_ok());
    }

    #[test]
    fn prior_prerelease_ignored_when_picking_stable() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0-0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0-0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(
            result.is_ok(),
            "trusted prerelease shouldn't block a stable that omits attestation"
        );
    }

    #[test]
    fn prior_prerelease_counts_when_picking_prerelease() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0-0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0-0")),
                ),
                (
                    "3.0.0-0",
                    "2025-03-01T00:00:00.000Z",
                    version("foo", "3.0.0-0"),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0-0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0-0", picked, &TrustExcludeRules::default(), None);
        assert!(
            result.is_err(),
            "prerelease pick should compare against prior prereleases"
        );
    }

    /// Registries that don't publish `time` at all (Verdaccio without
    /// the `--store-info` middleware, private mirrors that strip it,
    /// old registry forks) must not break every install. Verified by
    /// constructing a packument with versions but no `time` map.
    #[test]
    fn empty_time_map_skips_check() {
        let p = Packument {
            name: "foo".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert(
                    "1.0.0".to_string(),
                    with_provenance(version("foo", "1.0.0")),
                );
                m.insert("2.0.0".to_string(), version("foo", "2.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(), // Empty — registry doesn't ship time at all.
        };
        let picked = p.versions.get("2.0.0").unwrap();
        // Would normally be a downgrade (2.0.0 lost provenance), but
        // without `time` we can't establish chronology and degrade safely.
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustExcludeRules::default(), None);
        assert!(result.is_ok(), "empty time map should skip the check");
    }

    #[test]
    fn missing_time_for_picked_version_errors() {
        let mut p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_provenance(version("foo", "1.0.0")),
                ),
                ("2.0.0", "2025-02-01T00:00:00.000Z", version("foo", "2.0.0")),
            ],
        );
        // Drop the time entry for 2.0.0.
        p.time.remove("2.0.0");
        let picked = p.versions.get("2.0.0").unwrap();
        let err = check_no_downgrade(&p, "2.0.0", picked, &TrustExcludeRules::default(), None)
            .expect_err("missing time should error");
        assert!(matches!(err, TrustCheckError::MissingTime(_)));
    }

    #[test]
    fn exclude_name_at_version_bypasses_missing_time() {
        // No time field anywhere — would normally error.
        let p = Packument {
            name: "baz".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert("1.0.0".to_string(), version("baz", "1.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        let picked = p.versions.get("1.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["baz@1.0.0"]).unwrap();
        let result = check_no_downgrade(&p, "1.0.0", picked, &exclude, None);
        assert!(result.is_ok(), "excluded version must skip the time lookup");
    }

    #[test]
    fn exclude_name_only_bypasses_missing_time() {
        let p = Packument {
            name: "qux".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert("2.0.0".to_string(), version("qux", "2.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        let picked = p.versions.get("2.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["qux"]).unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &exclude, None);
        assert!(result.is_ok());
    }

    #[test]
    fn exclude_blocks_downgrade_failure() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["foo@3.0.0"]).unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &exclude, None);
        assert!(result.is_ok(), "exclude should bypass the downgrade");
    }

    #[test]
    fn ignore_after_skips_old_versions() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        // 1 minute cutoff — both versions are way older, should skip.
        let result =
            check_no_downgrade(&p, "3.0.0", picked, &TrustExcludeRules::default(), Some(1));
        assert!(result.is_ok());
    }

    // ---------- TrustExcludeRules parsing ----------

    #[test]
    fn exclude_parses_name_only() {
        let r = TrustExcludeRules::parse(["foo"]).unwrap();
        assert!(r.matches("foo", &aube_util::semver::Version::parse("1.0.0").unwrap()));
        assert!(r.matches("foo", &aube_util::semver::Version::parse("99.0.0").unwrap()));
        assert!(!r.matches("bar", &aube_util::semver::Version::parse("1.0.0").unwrap()));
    }

    #[test]
    fn names_package_counts_version_specific_rules() {
        let r = TrustExcludeRules::parse(["foo@1.2.0", "bar"]).unwrap();
        assert!(r.names_package("foo"));
        assert!(!r.matches_name_only("foo"));
        assert!(r.names_package("bar"));
        assert!(!r.names_package("baz"));
    }

    #[test]
    fn default_excludes_known_provenance_churn_packages() {
        let r = TrustExcludeRules::default();
        // Every entry parses into exactly one rule — a malformed default
        // would otherwise silently drop protection or panic at first use.
        assert_eq!(
            r.len(),
            DEFAULT_TRUST_POLICY_EXCLUDES.len() + DEFAULT_TRUST_POLICY_EXCLUDE_FLOORS.len()
        );
        for package in DEFAULT_TRUST_POLICY_EXCLUDES {
            let (name, versions) = split_name_and_versions(package);
            // Bare-name entries exempt every version. Version-scoped entries
            // deliberately do not, so they get their own targeted tests.
            if versions.is_some() {
                continue;
            }
            assert!(
                r.matches(name, &aube_util::semver::Version::parse("1.0.0").unwrap()),
                "{name} should be globally excluded"
            );
        }
        assert!(!r.matches(
            "left-pad",
            &aube_util::semver::Version::parse("1.0.0").unwrap()
        ));
    }

    #[test]
    fn default_excludes_scoped_octokit_endpoint_backport() {
        // Regression: @octokit backports fixes to older major lines without
        // provenance, so a legitimate older release (e.g. 9.0.6) published
        // after an attested newer major (10.1.0) tripped no-downgrade. The
        // scoped name must match every version, and the leading `@` must not
        // be misparsed as a version separator.
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "@octokit/endpoint",
            &aube_util::semver::Version::parse("9.0.6").unwrap()
        ));
        assert!(r.matches(
            "@octokit/endpoint",
            &aube_util::semver::Version::parse("10.1.0").unwrap()
        ));
        assert!(!r.matches(
            "@octokit/core",
            &aube_util::semver::Version::parse("9.0.6").unwrap()
        ));
    }

    #[test]
    fn default_excludes_scoped_hono_node_server_backport() {
        // Regression: 1.19.15 was published without provenance after the
        // attested 2.0.10 release. Trusted publishing resumed with 1.19.17,
        // so the default must not disable protection for future releases.
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "@hono/node-server",
            &aube_util::semver::Version::parse("1.19.15").unwrap()
        ));
        assert!(!r.matches(
            "@hono/node-server",
            &aube_util::semver::Version::parse("1.19.17").unwrap()
        ));
        assert!(!r.matches(
            "@hono/node-server",
            &aube_util::semver::Version::parse("2.0.10").unwrap()
        ));
        assert!(!r.matches(
            "hono",
            &aube_util::semver::Version::parse("1.19.15").unwrap()
        ));
    }

    #[test]
    fn default_excludes_webpack_dev_middleware_backport() {
        // Regression: 7.4.6 was hand-published on the 7.x line after the
        // attested 8.0.0 release; later releases stay protected.
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "webpack-dev-middleware",
            &aube_util::semver::Version::parse("7.4.6").unwrap()
        ));
        assert!(!r.matches(
            "webpack-dev-middleware",
            &aube_util::semver::Version::parse("7.4.7").unwrap()
        ));
        assert!(!r.matches(
            "webpack-dev-middleware",
            &aube_util::semver::Version::parse("8.3.0").unwrap()
        ));
    }

    #[test]
    fn default_excludes_markdown_it_14_4_0_only() {
        // Regression: 14.4.0 is a hand-published v14 backport released after
        // the trusted 15.1.1, and typedoc's `^14.3.0` range selects it.
        let r = TrustExcludeRules::default();
        assert!(r.excludes("markdown-it", "14.4.0"));
        for version in ["14.3.4", "14.4.1", "15.1.1", "15.2.1"] {
            assert!(!r.excludes("markdown-it", version), "{version}");
        }
    }

    #[test]
    fn default_excludes_yarnpkg_libzip_3_2_2_only() {
        // Regression: 3.2.2 was hand-published while Yarn's CI publish was
        // broken, and `@yarnpkg/core` requires `^3.2.2`.
        let r = TrustExcludeRules::default();
        assert!(r.excludes("@yarnpkg/libzip", "3.2.2"));
        for version in ["3.2.0", "3.2.1", "3.2.3", "4.0.0"] {
            assert!(!r.excludes("@yarnpkg/libzip", version), "{version}");
        }
        assert!(!r.excludes("@yarnpkg/core", "3.2.2"));
    }

    #[test]
    fn default_excludes_chromium_bidi_releases_cut_from_chromium() {
        // Regression: releases from the Chromium tree are prereleases of
        // ever-changing `major.minor.patch` versions with no provenance.
        // Releases from the GitHub era stay protected.
        let r = TrustExcludeRules::default();
        for version in [
            "157.0.8080-0",
            "158.0.8127-123",
            "160.0.8195-40",
            "161.0.8216-0",
            "162.0.0",
        ] {
            assert!(r.excludes("chromium-bidi", version), "{version}");
        }
        for version in ["10.4.0", "17.0.2", "157.0.8079-0", "not-a-version"] {
            assert!(!r.excludes("chromium-bidi", version), "{version}");
        }
        assert!(!r.excludes("chromium", "160.0.8195-40"));
    }

    #[test]
    fn default_excludes_vercel_private_repo_releases() {
        // Regression: vercel publishes via Trusted Publishing from a private
        // repo since 58.5.1, so releases carry no provenance. Earlier
        // releases stay protected.
        let r = TrustExcludeRules::default();
        for v in ["58.5.1", "65.11.0"] {
            assert!(r.matches("vercel", &aube_util::semver::Version::parse(v).unwrap()));
        }
        for v in ["58.5.0", "58.4.4"] {
            assert!(!r.matches("vercel", &aube_util::semver::Version::parse(v).unwrap()));
        }
    }

    #[test]
    fn default_excludes_vercel_cli_dependencies() {
        // Exempting `vercel` alone does not install the CLI: its private-repo
        // dependencies fail the same check. The current release is covered;
        // the version just below each cutoff is not.
        let r = TrustExcludeRules::default();
        let covered = [
            ("@vercel/backends", "25.0.0", "0.8.32", "0.8.31"),
            ("@vercel/build-utils", "15.3.0", "14.0.1", "14.0.0"),
            ("@vercel/cervel", "0.1.93", "0.1.40", "0.1.39"),
            ("@vercel/cli-auth", "0.4.1", "0.3.2", "0.3.1"),
            ("@vercel/cli-config", "0.3.8", "0.2.2", "0.2.1"),
            ("@vercel/cli-exec", "1.0.1", "1.0.1", "1.0.0"),
            ("@vercel/container", "25.0.2", "0.1.1", "0.1.0"),
            ("@vercel/detect-agent", "1.2.7", "1.2.4", "1.2.3"),
            ("@vercel/elysia", "25.0.0", "0.1.109", "0.1.108"),
            ("@vercel/error-utils", "2.2.1", "2.2.1", "2.2.0"),
            ("@vercel/express", "25.0.0", "0.1.123", "0.1.122"),
            ("@vercel/fastify", "25.0.0", "0.1.112", "0.1.111"),
            (
                "@vercel/gatsby-plugin-vercel-analytics",
                "1.0.12",
                "1.0.12",
                "1.0.11",
            ),
            (
                "@vercel/gatsby-plugin-vercel-builder",
                "2.2.85",
                "2.2.35",
                "2.2.34",
            ),
            ("@vercel/go", "28.0.1", "3.10.4", "3.10.3"),
            ("@vercel/h3", "25.0.0", "0.1.118", "0.1.117"),
            ("@vercel/hono", "25.0.0", "0.2.112", "0.2.111"),
            ("@vercel/hydrogen", "26.0.0", "1.4.1", "1.4.0"),
            ("@vercel/koa", "25.0.0", "0.1.92", "0.1.91"),
            ("@vercel/nestjs", "25.0.0", "0.2.113", "0.2.112"),
            ("@vercel/next", "29.0.0", "4.21.1", "4.21.0"),
            ("@vercel/node", "30.0.0", "5.9.5", "5.9.4"),
            ("@vercel/oidc", "4.0.0", "3.8.2", "3.8.1"),
            ("@vercel/python", "31.0.1", "6.55.1", "6.55.0"),
            ("@vercel/python-analysis", "0.15.3", "0.13.1", "0.13.0"),
            ("@vercel/redwood", "27.0.0", "2.5.1", "2.5.0"),
            ("@vercel/remix-builder", "30.0.0", "5.9.2", "5.9.1"),
            ("@vercel/ruby", "27.0.0", "3.0.0", "2.9.9"),
            ("@vercel/rust", "26.0.1", "1.4.1", "1.4.0"),
            ("@vercel/static-build", "27.0.0", "2.12.1", "2.12.0"),
            ("@vercel/static-config", "3.4.4", "3.4.1", "3.4.0"),
            (
                "@vercel/vc-native-darwin-arm64",
                "65.14.0",
                "58.7.0",
                "58.6.9",
            ),
            (
                "@vercel/vc-native-darwin-x64",
                "65.14.0",
                "58.7.0",
                "58.6.9",
            ),
            (
                "@vercel/vc-native-linux-arm64",
                "65.14.0",
                "58.7.0",
                "58.6.9",
            ),
            ("@vercel/vc-native-linux-x64", "65.14.0", "58.7.0", "58.6.9"),
            (
                "@vercel/vc-native-win32-x64",
                "65.14.0",
                "59.19.1",
                "59.19.0",
            ),
        ];
        for (name, current, cutoff, before) in covered {
            assert!(
                r.matches(name, &aube_util::semver::Version::parse(current).unwrap()),
                "{name}@{current}"
            );
            assert!(
                r.matches(name, &aube_util::semver::Version::parse(cutoff).unwrap()),
                "{name}@{cutoff}"
            );
            assert!(
                !r.matches(name, &aube_util::semver::Version::parse(before).unwrap()),
                "{name}@{before} should stay checked"
            );
        }
    }

    #[test]
    fn default_excludes_why_is_node_running_3_2_2_only() {
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "why-is-node-running",
            &aube_util::semver::Version::parse("3.2.2").unwrap()
        ));
        assert!(!r.matches(
            "why-is-node-running",
            &aube_util::semver::Version::parse("3.2.3").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_name_at_version() {
        let r = TrustExcludeRules::parse(["foo@1.0.0"]).unwrap();
        assert!(r.matches("foo", &aube_util::semver::Version::parse("1.0.0").unwrap()));
        assert!(!r.matches("foo", &aube_util::semver::Version::parse("1.0.1").unwrap()));
    }

    #[test]
    fn exclude_parses_version_union() {
        let r = TrustExcludeRules::parse(["foo@1.0.0 || 2.0.0 || 3.0.0"]).unwrap();
        assert!(r.matches("foo", &aube_util::semver::Version::parse("1.0.0").unwrap()));
        assert!(r.matches("foo", &aube_util::semver::Version::parse("2.0.0").unwrap()));
        assert!(r.matches("foo", &aube_util::semver::Version::parse("3.0.0").unwrap()));
        assert!(!r.matches("foo", &aube_util::semver::Version::parse("4.0.0").unwrap()));
    }

    #[test]
    fn exclude_parses_scoped_name() {
        let r = TrustExcludeRules::parse(["@babel/core@7.20.0"]).unwrap();
        assert!(r.matches(
            "@babel/core",
            &aube_util::semver::Version::parse("7.20.0").unwrap()
        ));
        assert!(!r.matches(
            "@babel/core",
            &aube_util::semver::Version::parse("7.20.1").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_scoped_name_only() {
        let r = TrustExcludeRules::parse(["@babel/core"]).unwrap();
        assert!(r.matches(
            "@babel/core",
            &aube_util::semver::Version::parse("9.9.9").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_glob() {
        let r = TrustExcludeRules::parse(["is-*"]).unwrap();
        assert!(r.matches(
            "is-odd",
            &aube_util::semver::Version::parse("1.0.0").unwrap()
        ));
        assert!(r.matches(
            "is-even",
            &aube_util::semver::Version::parse("1.0.0").unwrap()
        ));
        assert!(!r.matches(
            "lodash",
            &aube_util::semver::Version::parse("1.0.0").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_star_matches_all() {
        let r = TrustExcludeRules::parse(["*"]).unwrap();
        assert!(r.matches(
            "anything",
            &aube_util::semver::Version::parse("0.0.1").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_version_ranges() {
        let r = TrustExcludeRules::parse(["foo@^1.0.0 || ~2.1.0 || >=3.0.0 <4.0.0"]).unwrap();
        assert!(r.matches("foo", &aube_util::semver::Version::parse("1.2.3").unwrap()));
        assert!(r.matches("foo", &aube_util::semver::Version::parse("2.1.9").unwrap()));
        assert!(r.matches("foo", &aube_util::semver::Version::parse("3.5.0").unwrap()));
        assert!(!r.matches("foo", &aube_util::semver::Version::parse("2.2.0").unwrap()));
        assert!(!r.matches("foo", &aube_util::semver::Version::parse("4.0.0").unwrap()));
    }

    #[test]
    fn exclude_rejects_invalid_version_ranges() {
        let err = TrustExcludeRules::parse(["foo@definitely-not-a-range"]).expect_err("bad range");
        assert!(matches!(
            err,
            TrustExcludeParseError::InvalidVersionUnion { .. }
        ));
    }

    #[test]
    fn exclude_rejects_glob_with_version() {
        let err = TrustExcludeRules::parse(["is-*@1.0.0"]).expect_err("glob+version");
        assert!(matches!(
            err,
            TrustExcludeParseError::NameGlobWithVersions { .. }
        ));
    }

    #[test]
    fn parse_lossy_keeps_valid_drops_invalid() {
        let (rules, errors) = TrustExcludeRules::parse_lossy([
            "good",
            "bad@definitely-not-a-range",
            "@scope/also-good@1.0.0",
            "is-*@nope",
        ]);
        // Two valid rules survive; two invalid surface as separate errors.
        assert!(rules.matches("good", &aube_util::semver::Version::parse("1.0.0").unwrap()));
        assert!(rules.matches(
            "@scope/also-good",
            &aube_util::semver::Version::parse("1.0.0").unwrap()
        ));
        assert_eq!(errors.len(), 2, "two malformed entries reported");
    }

    #[test]
    fn exclude_skips_empty_patterns() {
        // npm config arrays sometimes include empty entries; ignore them.
        let r = TrustExcludeRules::parse(["", "foo", ""]).unwrap();
        assert!(r.matches("foo", &aube_util::semver::Version::parse("1.0.0").unwrap()));
    }
}
