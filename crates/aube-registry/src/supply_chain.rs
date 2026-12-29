//! Supply-chain checks for `aube add`.
//!
//! Two probes against public APIs run before any new spec lands in
//! `package.json`:
//!
//! - [`fetch_malicious_advisories`] batch-queries `api.osv.dev` for
//!   `MAL-*` advisories. A hit is a confirmed-malicious package — the
//!   caller refuses the add with `ERR_AUBE_MALICIOUS_PACKAGE`.
//! - `fetch_weekly_downloads` looks up a package's `last-week`
//!   download count via `api.npmjs.org`. Typosquats and impersonations
//!   have near-zero downloads on day one regardless of how cleverly
//!   they're named, so a download floor catches the long tail of
//!   reported-after-the-fact malicious names.
//!
//! Both probes target public hosts and use their own reqwest client
//! rather than [`crate::client::RegistryClient`] — they don't need
//! the registry's auth/scoped-route logic, and isolating them keeps
//! the OSV failure mode (fail-open with a warning) from interacting
//! with packument fetch retries.

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// HTTP timeout applied to every supply-chain probe. Keep tight: these
/// are non-critical gates on the human-intent path of `aube add`, and
/// a slow OSV mirror shouldn't add minutes of perceived latency to an
/// otherwise local operation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// Public OSV API, home of the `/querybatch` and `/vulns` endpoints.
const OSV_API_BASE: &str = "https://api.osv.dev/v1";

/// The OSV API the live checks query. Debug builds read
/// `AUBE_TEST_OSV_API` first, so the bats suite can answer from a local
/// stub; release builds always use [`OSV_API_BASE`], so no setting can
/// point a shipped binary's malware check at another server.
fn osv_api_base() -> std::borrow::Cow<'static, str> {
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var("AUBE_TEST_OSV_API") {
        return base.trim_end_matches('/').to_owned().into();
    }
    OSV_API_BASE.into()
}

/// Max queries per OSV `/querybatch` request. OSV's documented
/// limit is 1000; staying well under that lets transitive-graph
/// checks (hundreds to low thousands of distinct names on a
/// large monorepo) chunk without truncating. Chunks share one client
/// so they can reuse its connection pool.
const OSV_BATCH_LIMIT: usize = 500;

/// Most `/querybatch` pages read for one batch before giving up. OSV
/// pages a query's advisories at about a thousand per page, so a real
/// package needs one or two; the cap only stops a server that never
/// stops returning `next_page_token`.
const OSV_MAX_PAGES: usize = 16;

/// Public host for npm's downloads API. The `point/last-week/{pkg}`
/// route returns one integer per request — cheap and rate-limit
/// friendly compared to the `range` endpoint.
const NPM_DOWNLOADS_BASE: &str = "https://api.npmjs.org/downloads/point/last-week";

/// One malicious-package advisory hit. We surface the OSV id and the
/// candidate package name; the caller composes a link of the form
/// `https://osv.dev/vulnerability/{id}`.
///
/// `version` is populated by the post-resolve probes
/// ([`fetch_malicious_advisories_versioned`] and
/// [`crate::osv_mirror::OsvMirror::lookup_advisories_versioned`])
/// where each name is paired with a resolved version. The pre-resolve
/// `aube add` name-gate leaves it `None` because no resolver has run
/// yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaliciousAdvisory {
    pub package: String,
    pub advisory_id: String,
    pub version: Option<String>,
}

/// Errors raised by the supply-chain probes. Distinct from
/// [`crate::Error`] so callers can react differently to fail-open vs
/// fail-closed paths without parsing the inner reqwest error chain.
#[derive(Debug, thiserror::Error)]
pub enum SupplyChainError {
    #[error("supply-chain probe HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("supply-chain probe JSON decode failed: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("supply-chain probe returned non-success status: {0}")]
    Status(reqwest::StatusCode),
    /// OSV's batch endpoint contract guarantees one `results[i]` per
    /// `queries[i]`. A short response means a trailing subset of
    /// candidate names was never actually checked — silently
    /// treating that as "no advisories" would let a known-malicious
    /// package slip through on a truncated reply. The caller
    /// surfaces this as a probe failure so the configured
    /// fail-open/fail-closed policy applies.
    #[error("OSV returned {got} results for {expected} queries — truncated response")]
    TruncatedOsvResponse { expected: usize, got: usize },
    /// OSV kept returning `next_page_token` past [`OSV_MAX_PAGES`]. The
    /// unread pages could hold a `MAL-*` advisory, so this is a probe
    /// failure rather than a clean result.
    #[error("OSV results for {pending} queries were still paginated after {pages} pages")]
    OsvPaginationLimit { pending: usize, pages: usize },
}

#[derive(Debug, Clone, serde::Serialize)]
struct OsvQuery<'a> {
    package: OsvPackage<'a>,
    /// Resolved version. Omitted (`None`) by the pre-resolve
    /// `aube add` name-gate; populated by the post-resolve
    /// transitive gate so OSV can filter advisories down to those
    /// that actually affect the version the resolver picked.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    /// `next_page_token` from the previous page of this query's results.
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
struct OsvPackage<'a> {
    name: &'a str,
    ecosystem: &'a str,
}

#[derive(Debug, serde::Serialize)]
struct OsvBatchRequest<'a> {
    queries: Vec<OsvQuery<'a>>,
}

#[derive(Debug, Deserialize, Default)]
struct OsvBatchResponse {
    #[serde(default)]
    results: Vec<OsvResult>,
}

#[derive(Debug, Deserialize, Default)]
struct OsvResult {
    #[serde(default)]
    vulns: Vec<OsvVuln>,
    /// Set when OSV split this query's advisories across pages.
    /// [`post_osv_batch`] follows it and merges the later pages in, so
    /// a result it returns has none; one that still did would never
    /// count as clean.
    #[serde(default)]
    next_page_token: Option<String>,
}

impl OsvResult {
    /// No `MAL-*` advisory, and no further page that could hold one.
    fn is_complete_and_clean(&self) -> bool {
        self.next_page_token.is_none() && !self.vulns.iter().any(|vuln| vuln.id.starts_with("MAL-"))
    }
}

#[derive(Debug, Deserialize)]
struct OsvVuln {
    id: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OsvVulnDetails {
    #[serde(default)]
    affected: Vec<OsvAffected>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OsvAffected {
    #[serde(default)]
    package: OsvAffectedPackage,
    #[serde(default)]
    versions: Vec<String>,
    #[serde(default)]
    ranges: Vec<OsvRange>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OsvRange {
    #[serde(default)]
    events: Vec<OsvRangeEvent>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OsvRangeEvent {
    #[serde(default)]
    introduced: Option<String>,
    #[serde(default)]
    fixed: Option<String>,
    #[serde(default)]
    last_affected: Option<String>,
    #[serde(default)]
    limit: Option<String>,
}

impl OsvRange {
    /// Whether the last interval never closes, so every release from
    /// some point on is affected, including ones published after the
    /// advisory. Events are ordered by version rather than trusted in
    /// file order, so `introduced A, fixed B, introduced C` counts as
    /// open. A finite `limit` caps the whole range; OSV defines
    /// `limit: "*"` as infinity, so that one caps nothing. Unparseable
    /// versions are treated as open so the gate stays fail-closed.
    fn is_open_ended(&self) -> bool {
        if self
            .events
            .iter()
            .any(|e| e.limit.as_deref().is_some_and(|limit| limit != "*"))
        {
            return false;
        }
        let mut last: Option<(aube_util::semver::Version, bool)> = None;
        for event in &self.events {
            let (raw, introduces) = match (&event.introduced, &event.fixed, &event.last_affected) {
                (Some(v), _, _) => (v, true),
                (None, Some(v), _) | (None, None, Some(v)) => (v, false),
                (None, None, None) => continue,
            };
            let version = if raw == "0" {
                aube_util::semver::Version::from((0, 0, 0))
            } else {
                match aube_util::semver::Version::parse(raw) {
                    Ok(version) => version,
                    Err(_) => return true,
                }
            };
            // At equal versions a closing event wins: `introduced X,
            // fixed X` is an empty interval, not an open one.
            let later = last.as_ref().is_none_or(|(prev, prev_introduces)| {
                version > *prev || (version == *prev && *prev_introduces && !introduces)
            });
            if later {
                last = Some((version, introduces));
            }
        }
        last.is_some_and(|(_, introduces)| introduces)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct OsvAffectedPackage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    ecosystem: String,
}

#[derive(Debug, Deserialize)]
struct NpmDownloadsResponse {
    /// `point/last-week/<pkg>` returns this field on success; the
    /// `error` branch (scoped packages, unknown names) omits it.
    #[serde(default)]
    downloads: Option<u64>,
    /// Present when the registry returns a soft error rather than a
    /// non-2xx — typically `"package @scope/name not found"` for
    /// scoped packages, which the downloads API doesn't support.
    #[serde(default)]
    error: Option<String>,
    /// Last day (`YYYY-MM-DD`) covered by the reported window. Used to
    /// detect a stalled stats pipeline that keeps serving an old window.
    #[serde(default)]
    end: Option<String>,
}

/// Build the shared probe `reqwest::Client`. Centralized so the OSV
/// and downloads probes use identical timeout / TLS settings and so
/// `aube add a b c` can reuse a single client + connection pool
/// across all per-package downloads requests.
pub fn build_probe_client() -> Result<reqwest::Client, SupplyChainError> {
    Ok(crate::client::probe_client_builder()
        .timeout(PROBE_TIMEOUT)
        .build()?)
}

/// Probe OSV for `MAL-*` advisories on every candidate against a
/// caller-supplied shared client. Versions are intentionally
/// omitted from the query: typosquats and impersonation packages
/// are usually malicious in every published version, and we
/// haven't run the resolver yet when this fires.
///
/// Use [`fetch_malicious_advisories_versioned`] for post-resolve
/// transitive checks where each name has a resolved version —
/// otherwise a version-specific compromise (e.g. the Sep 2025
/// shai-hulud worm that affected `ansi-regex@6.2.1` only) would
/// collapse into a name-level block of every published release.
///
/// Advisories that only enumerate specific compromised releases
/// (e.g. `axios` `MAL-2026-2307`: `0.30.4` and `1.14.1`) are dropped
/// here — a range like `axios@^1.20.0` must not be refused over them.
/// The post-resolve versioned gate still blocks if the resolver picks
/// one of those releases. See [`name_hit_covers_every_version`].
///
/// Returns the subset of input names that hit a `MAL-*` advisory.
/// An `Err` is a fetch / decode / truncated-response failure — the
/// caller decides whether to surface it (`advisoryCheck=required`)
/// or warn-and-continue (`advisoryCheck=on`).
///
/// Mirrors [`fetch_weekly_downloads_with`]: the gate caller builds
/// one [`build_probe_client`] up front and threads it through both
/// probes so the OSV → downloads sequence reuses the same connection
/// pool across all per-package requests.
pub async fn fetch_malicious_advisories(
    client: &reqwest::Client,
    names: &[String],
) -> Result<Vec<MaliciousAdvisory>, SupplyChainError> {
    Ok(scan_malicious_advisories(client, names).await?.hits)
}

/// Result of a name-only OSV query: the hits that block, plus the names
/// OSV listed no `MAL-*` advisory for at all.
#[derive(Debug, Default)]
pub struct NameAdvisoryScan {
    /// Confirmed hits, as [`fetch_malicious_advisories`] returns them.
    pub hits: Vec<MaliciousAdvisory>,
    /// Names with no `MAL-*` advisory against any version. A name-only
    /// query returns every advisory for the package, so a version-aware
    /// query for any of its versions would come back clean too. Names
    /// whose only advisories cover specific releases are not here: the
    /// detail filter drops those hits, but a later versioned check still
    /// has to look at them.
    pub clean_names: Vec<String>,
}

/// [`fetch_malicious_advisories`] that also reports which names came
/// back with no `MAL-*` advisory at all, so a later version-aware check
/// in the same command can skip them.
pub async fn scan_malicious_advisories(
    client: &reqwest::Client,
    names: &[String],
) -> Result<NameAdvisoryScan, SupplyChainError> {
    if names.is_empty() {
        return Ok(NameAdvisoryScan::default());
    }
    let mut hits = Vec::new();
    let mut clean_names = Vec::new();
    let mut unfinished = None;
    for chunk in names.chunks(OSV_BATCH_LIMIT) {
        let pages = fetch_malicious_advisories_chunk(client, chunk).await?;
        hits.extend(extract_malicious(chunk, &pages.response));
        clean_names.extend(extract_clean(chunk, &pages.response));
        unfinished = unfinished.or(pages.unfinished);
    }
    Ok(NameAdvisoryScan {
        hits: confirm_hits(client, hits, unfinished).await?,
        clean_names,
    })
}

/// Version-aware sibling of [`fetch_malicious_advisories`] for the
/// post-resolve transitive gate. Each pair becomes an OSV query that
/// includes both `package.name` and `version`, so a `MAL-*` advisory
/// only surfaces when it actually covers the resolved version.
///
/// Why this matters: the Sep 2025 shai-hulud worm compromised
/// specific versions of widely-used names (`ansi-regex@6.2.1`,
/// `strip-ansi@7.1.1`, etc.). The name-only query treats every
/// release of those packages as malicious, which transitively
/// breaks every install that pulls in an older, untouched version
/// of the same name. Including the version flips OSV's filter on
/// so only the actually-compromised pair fires.
pub async fn fetch_malicious_advisories_versioned(
    client: &reqwest::Client,
    pairs: &[(String, String)],
) -> Result<Vec<MaliciousAdvisory>, SupplyChainError> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    Ok(scan_malicious_advisories_versioned(client, pairs)
        .await?
        .hits)
}

/// Result of a version-aware OSV query: the hits that block, plus the
/// pairs OSV listed no `MAL-*` advisory for.
#[derive(Debug, Default)]
pub struct VersionedAdvisoryScan {
    /// Confirmed hits, as [`fetch_malicious_advisories_versioned`]
    /// returns them.
    pub hits: Vec<MaliciousAdvisory>,
    /// Pairs whose result lists no `MAL-*` advisory and was not cut
    /// short by pagination, so asking OSV about them again would come
    /// back clean too.
    pub clean_pairs: Vec<(String, String)>,
}

/// [`fetch_malicious_advisories_versioned`] that also reports which pairs
/// came back with no `MAL-*` advisory, so a later check in the same
/// command can skip them.
pub async fn scan_malicious_advisories_versioned(
    client: &reqwest::Client,
    pairs: &[(String, String)],
) -> Result<VersionedAdvisoryScan, SupplyChainError> {
    query_malicious_advisories_versioned(client, pairs, &AtomicBool::new(false))
        .await?
        .confirm(client)
        .await
}

/// OSV's batch answer to a version-aware query, before its candidate
/// hits are confirmed against the advisory details.
///
/// The two steps are separate so a caller can bound how long it waits
/// for the batch answer without ever cutting a confirmation short: once
/// the answer names a candidate, giving up would let a malicious package
/// through on the one run where the check matters.
#[derive(Debug, Default)]
pub struct VersionedAdvisoryCandidates {
    scan: VersionedAdvisoryScan,
    unfinished: Option<SupplyChainError>,
}

impl VersionedAdvisoryCandidates {
    /// Whether the batch answer names any `MAL-*` advisory, which
    /// [`Self::confirm`] then checks against the advisory details.
    pub fn has_candidates(&self) -> bool {
        !self.scan.hits.is_empty()
    }

    /// Confirm the candidate hits, as [`scan_malicious_advisories_versioned`]
    /// does after its batch answer.
    pub async fn confirm(
        self,
        client: &reqwest::Client,
    ) -> Result<VersionedAdvisoryScan, SupplyChainError> {
        Ok(VersionedAdvisoryScan {
            hits: confirm_hits(client, self.scan.hits, self.unfinished).await?,
            clean_pairs: self.scan.clean_pairs,
        })
    }
}

/// The batch step of [`scan_malicious_advisories_versioned`]: ask OSV
/// about every pair and collect the candidate hits without confirming
/// them.
///
/// `candidate_seen` is set as soon as any page OSV serves names a
/// `MAL-*` advisory, before the rest of the batches and pages arrive.
/// A caller that bounds its wait reads it to keep waiting once a
/// candidate is known rather than drop it with the unfinished query.
pub async fn query_malicious_advisories_versioned(
    client: &reqwest::Client,
    pairs: &[(String, String)],
    candidate_seen: &AtomicBool,
) -> Result<VersionedAdvisoryCandidates, SupplyChainError> {
    if pairs.is_empty() {
        return Ok(VersionedAdvisoryCandidates::default());
    }
    let chunks = fetch_versioned_chunks(pairs, |chunk| async move {
        Ok::<_, SupplyChainError>(
            fetch_malicious_advisories_versioned_chunk(client, chunk, candidate_seen).await,
        )
    })
    .await?;
    Ok(merge_versioned_chunks(chunks))
}

/// Merge each batch's answer. A batch that failed outright counts like a
/// batch whose later page failed: its pairs are neither hits nor clean,
/// and its error is kept as unfinished, so [`confirm_hits`] still blocks
/// on a `MAL-*` hit another batch found and fails the probe only when
/// nothing is confirmed.
fn merge_versioned_chunks(
    chunks: Vec<Result<(VersionedAdvisoryScan, Option<SupplyChainError>), SupplyChainError>>,
) -> VersionedAdvisoryCandidates {
    let mut candidates = VersionedAdvisoryCandidates::default();
    for chunk in chunks {
        let (scan, chunk_unfinished) = match chunk {
            Ok(done) => done,
            Err(e) => (VersionedAdvisoryScan::default(), Some(e)),
        };
        candidates.scan.hits.extend(scan.hits);
        candidates.scan.clean_pairs.extend(scan.clean_pairs);
        candidates.unfinished = candidates.unfinished.or(chunk_unfinished);
    }
    candidates
}

/// Confirm `hits` against the advisory details, then fail the probe for
/// an unfinished paging run only when nothing confirmed is left to
/// block. A `MAL-*` hit from the pages that did arrive must still block
/// even when a later page failed and `advisoryCheck = on` would let a
/// probe failure through.
async fn confirm_hits(
    client: &reqwest::Client,
    hits: Vec<MaliciousAdvisory>,
    unfinished: Option<SupplyChainError>,
) -> Result<Vec<MaliciousAdvisory>, SupplyChainError> {
    let hits = filter_malicious_hits(client, hits).await?;
    match unfinished {
        Some(err) if hits.is_empty() => Err(err),
        _ => Ok(hits),
    }
}

/// Run `fetch` over `pairs` in OSV-sized batches and return each batch's
/// output in input order.
async fn fetch_versioned_chunks<'a, F, T>(
    pairs: &'a [(String, String)],
    fetch: impl Fn(&'a [(String, String)]) -> F,
) -> Result<Vec<T>, SupplyChainError>
where
    F: Future<Output = Result<T, SupplyChainError>>,
{
    let mut out = Vec::new();
    let mut chunks = pairs.chunks(OSV_BATCH_LIMIT);
    while let Some(first) = chunks.next() {
        if let Some(second) = chunks.next() {
            // A large install waits for several independent batch requests.
            // Overlap only two at a time so one invocation cannot flood OSV.
            // Collect in original input order and return any batch error
            // instead of treating a partial response as a complete check.
            let (first_out, second_out) = tokio::try_join!(fetch(first), fetch(second))?;
            out.push(first_out);
            out.push(second_out);
        } else {
            out.push(fetch(first).await?);
        }
    }
    Ok(out)
}

async fn fetch_malicious_advisories_chunk(
    client: &reqwest::Client,
    names: &[String],
) -> Result<OsvPages, SupplyChainError> {
    let body = OsvBatchRequest {
        queries: names
            .iter()
            .map(|n| OsvQuery {
                package: OsvPackage {
                    name: n.as_str(),
                    ecosystem: "npm",
                },
                version: None,
                page_token: None,
            })
            .collect(),
    };
    post_osv_batch(client, body).await
}

async fn fetch_malicious_advisories_versioned_chunk(
    client: &reqwest::Client,
    pairs: &[(String, String)],
    candidate_seen: &AtomicBool,
) -> Result<(VersionedAdvisoryScan, Option<SupplyChainError>), SupplyChainError> {
    let body = OsvBatchRequest {
        queries: pairs
            .iter()
            .map(|(name, version)| OsvQuery {
                package: OsvPackage {
                    name: name.as_str(),
                    ecosystem: "npm",
                },
                version: Some(version.as_str()),
                page_token: None,
            })
            .collect(),
    };
    let pages = follow_osv_pages(body, |page| async move {
        let page = post_osv_page(client, page).await?;
        if page_names_malicious(&page) {
            candidate_seen.store(true, Ordering::Release);
        }
        Ok(page)
    })
    .await?;
    let scan = VersionedAdvisoryScan {
        hits: extract_malicious_versioned(pairs, &pages.response),
        clean_pairs: extract_clean(pairs, &pages.response),
    };
    Ok((scan, pages.unfinished))
}

/// Whether any result on `page` names a `MAL-*` advisory.
fn page_names_malicious(page: &OsvBatchResponse) -> bool {
    page.results
        .iter()
        .flat_map(|result| &result.vulns)
        .any(|vuln| vuln.id.starts_with("MAL-"))
}

/// Every page OSV served for one batch.
struct OsvPages {
    response: OsvBatchResponse,
    /// Why paging stopped before every result was complete. The results
    /// it cut short keep their `next_page_token`, so they never count as
    /// clean, while advisories already read still count as hits.
    unfinished: Option<SupplyChainError>,
}

/// Post `body` to OSV and follow every result's `next_page_token`, so
/// each returned result holds all of that query's advisories. A
/// `MAL-*` advisory can sit on any page, and reading only the first
/// would pass a package whose later page lists one. A failed first page
/// is an `Err`; a failure after it comes back in
/// [`OsvPages::unfinished`] with the pages read so far.
async fn post_osv_batch(
    client: &reqwest::Client,
    body: OsvBatchRequest<'_>,
) -> Result<OsvPages, SupplyChainError> {
    follow_osv_pages(body, |page| post_osv_page(client, page)).await
}

/// Paging loop behind [`post_osv_batch`], with the HTTP call passed in
/// so tests can serve pages without a network.
async fn follow_osv_pages<'a, F>(
    body: OsvBatchRequest<'a>,
    fetch: impl Fn(OsvBatchRequest<'a>) -> F,
) -> Result<OsvPages, SupplyChainError>
where
    F: Future<Output = Result<OsvBatchResponse, SupplyChainError>>,
{
    let queries = body.queries.clone();
    let mut merged = fetch(body).await?;
    for pages in 1.. {
        // Indexes into `queries` / `merged.results` still holding a token.
        let pending: Vec<usize> = merged
            .results
            .iter()
            .enumerate()
            .filter(|(_, result)| result.next_page_token.is_some())
            .map(|(i, _)| i)
            .collect();
        if pending.is_empty() {
            break;
        }
        if pages >= OSV_MAX_PAGES {
            return Ok(OsvPages {
                response: merged,
                unfinished: Some(SupplyChainError::OsvPaginationLimit {
                    pending: pending.len(),
                    pages,
                }),
            });
        }
        let next = OsvBatchRequest {
            queries: pending
                .iter()
                .map(|&i| OsvQuery {
                    page_token: merged.results[i].next_page_token.clone(),
                    ..queries[i].clone()
                })
                .collect(),
        };
        let page = match fetch(next).await {
            Ok(page) => page,
            Err(err) => {
                return Ok(OsvPages {
                    response: merged,
                    unfinished: Some(err),
                });
            }
        };
        for (&i, result) in pending.iter().zip(page.results) {
            let slot = &mut merged.results[i];
            slot.vulns.extend(result.vulns);
            slot.next_page_token = result.next_page_token;
        }
    }
    Ok(OsvPages {
        response: merged,
        unfinished: None,
    })
}

async fn post_osv_page(
    client: &reqwest::Client,
    body: OsvBatchRequest<'_>,
) -> Result<OsvBatchResponse, SupplyChainError> {
    let expected = body.queries.len();
    let resp = client
        .post(format!("{}/querybatch", osv_api_base()))
        .json(&body)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(SupplyChainError::Status(resp.status()));
    }
    let bytes = resp.bytes().await?;
    let parsed: OsvBatchResponse = serde_json::from_slice(&bytes)?;
    // Enforce the OSV `results[i] ↔ queries[i]` parity contract.
    // A short response is treated as a probe failure (not "no
    // advisories") so the trailing entries aren't silently skipped —
    // the `advisoryCheck` policy then decides whether to warn-and-
    // continue or fail closed. This holds for follow-up pages too,
    // which the paging loop zips against the queries it sent.
    if parsed.results.len() != expected {
        return Err(SupplyChainError::TruncatedOsvResponse {
            expected,
            got: parsed.results.len(),
        });
    }
    Ok(parsed)
}

fn extract_malicious(names: &[String], resp: &OsvBatchResponse) -> Vec<MaliciousAdvisory> {
    // Caller (`fetch_malicious_advisories`) has already validated
    // `names.len() == resp.results.len()` and bailed otherwise, so
    // the zip below is safe — every input name has a corresponding
    // result slot. Tests call this helper directly with hand-built
    // responses; those happen to pass matched-length slices, so no
    // runtime check is needed here.
    let mut hits = Vec::new();
    for (name, result) in names.iter().zip(resp.results.iter()) {
        for vuln in &result.vulns {
            if vuln.id.starts_with("MAL-") {
                hits.push(MaliciousAdvisory {
                    package: name.clone(),
                    advisory_id: vuln.id.clone(),
                    version: None,
                });
            }
        }
    }
    hits
}

/// Queries (names or name/version pairs) whose result lists no `MAL-*`
/// advisory and was not cut short by pagination. Same
/// `results[i] ↔ queries[i]` pairing as [`extract_malicious`].
fn extract_clean<Q: Clone>(queries: &[Q], resp: &OsvBatchResponse) -> Vec<Q> {
    queries
        .iter()
        .zip(resp.results.iter())
        .filter(|(_, result)| result.is_complete_and_clean())
        .map(|(query, _)| query.clone())
        .collect()
}

fn extract_malicious_versioned(
    pairs: &[(String, String)],
    resp: &OsvBatchResponse,
) -> Vec<MaliciousAdvisory> {
    let mut hits = Vec::new();
    for ((name, version), result) in pairs.iter().zip(resp.results.iter()) {
        for vuln in &result.vulns {
            if vuln.id.starts_with("MAL-") {
                hits.push(MaliciousAdvisory {
                    package: name.clone(),
                    advisory_id: vuln.id.clone(),
                    version: Some(version.clone()),
                });
            }
        }
    }
    hits
}

/// Confirm each querybatch hit against the advisory detail. A detail
/// fetch failure keeps the hit so the gate stays fail-closed.
async fn filter_malicious_hits(
    client: &reqwest::Client,
    hits: Vec<MaliciousAdvisory>,
) -> Result<Vec<MaliciousAdvisory>, SupplyChainError> {
    let mut details = HashMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    for hit in &hits {
        if details.contains_key(&hit.advisory_id) {
            continue;
        }
        details.insert(hit.advisory_id.clone(), None);
        let client = client.clone();
        let advisory_id = hit.advisory_id.clone();
        tasks.spawn(async move {
            let details = fetch_osv_vuln_details(&client, &advisory_id).await.ok();
            (advisory_id, details)
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Ok((advisory_id, fetched)) = joined {
            details.insert(advisory_id, fetched);
        }
    }

    let mut filtered = Vec::new();
    for hit in hits {
        let affects = details
            .get(&hit.advisory_id)
            .and_then(Option::as_ref)
            .is_none_or(|d| match hit.version.as_deref() {
                Some(version) => versioned_hit_affects_resolved_version(d, &hit.package, version),
                None => name_hit_covers_every_version(d, &hit.package),
            });
        if affects {
            filtered.push(hit);
        }
    }
    Ok(filtered)
}

async fn fetch_osv_vuln_details(
    client: &reqwest::Client,
    advisory_id: &str,
) -> Result<OsvVulnDetails, SupplyChainError> {
    let url = format!("{}/vulns/{advisory_id}", osv_api_base());
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(SupplyChainError::Status(resp.status()));
    }
    let bytes = resp.bytes().await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn versioned_hit_affects_resolved_version(
    details: &OsvVulnDetails,
    package: &str,
    version: &str,
) -> bool {
    let mut matched_package = false;
    for affected in &details.affected {
        if !affected.package.ecosystem.eq_ignore_ascii_case("npm")
            || affected.package.name != package
        {
            continue;
        }
        matched_package = true;
        if affected.versions.is_empty() || affected.versions.iter().any(|v| v == version) {
            return true;
        }
    }
    !matched_package
}

/// Whether a name-only hit should block before resolution: the
/// advisory has an open-ended range that also covers future releases
/// (typical for typosquats), or lists neither versions nor ranges.
/// Advisories naming only specific compromised releases defer to the
/// post-resolve versioned gate. An advisory with no npm entry for
/// `package` keeps blocking, matching
/// [`versioned_hit_affects_resolved_version`].
fn name_hit_covers_every_version(details: &OsvVulnDetails, package: &str) -> bool {
    let mut matched_package = false;
    for affected in &details.affected {
        if !affected.package.ecosystem.eq_ignore_ascii_case("npm")
            || affected.package.name != package
        {
            continue;
        }
        matched_package = true;
        // Without enumerated versions, closed ranges still bound the
        // advisory: OSV's versioned querybatch evaluates them after
        // resolution, so only a record with neither signal covers
        // every release.
        if affected.ranges.iter().any(OsvRange::is_open_ended)
            || (affected.versions.is_empty() && affected.ranges.is_empty())
        {
            return true;
        }
    }
    !matched_package
}

/// Lookup result for a single package on npm's downloads API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadCount {
    /// Weekly downloads reported by the API.
    Known(u64),
    /// The API doesn't have data for this name. Common cases: scoped
    /// packages (`@scope/name`), brand-new packages with no published
    /// version, registry mirrors that don't proxy `api.npmjs.org`.
    /// Callers should treat this as "no signal" — skip the gate
    /// rather than fail closed, since absence of data is not
    /// evidence of typosquat.
    Unknown,
}

/// Look up `name`'s weekly download count using a caller-supplied
/// shared client. The caller is expected to reuse one
/// [`build_probe_client`] across every probe in an invocation so
/// the reqwest connection pool stays warm — see
/// `crates/aube/src/commands/add_supply_chain.rs::downloads_gate`.
pub async fn fetch_weekly_downloads_with(
    client: &reqwest::Client,
    name: &str,
) -> Result<DownloadCount, SupplyChainError> {
    // Scoped names contain `/` which must be percent-encoded for the
    // path segment. We still fire the request — npm returns a 404
    // with a JSON `error` body that the parse step recognizes.
    let encoded = name.replace('/', "%2F");
    let url = format!("{NPM_DOWNLOADS_BASE}/{encoded}");
    let resp = client.get(&url).send().await?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(DownloadCount::Unknown);
    }
    if !status.is_success() {
        return Err(SupplyChainError::Status(status));
    }
    let bytes = resp.bytes().await?;
    let parsed: NpmDownloadsResponse = serde_json::from_slice(&bytes)?;
    Ok(parse_downloads(&parsed, today_epoch_days()))
}

/// How far behind `today` the reported window's `end` may be before the
/// stats are considered stale. A healthy `last-week` window ends within a
/// day or two of the request; a week leaves room for ordinary lag.
const MAX_STATS_AGE_DAYS: i64 = 7;

fn today_epoch_days() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs / 86_400).unwrap_or(0)
}

/// Days since 1970-01-01 for a zero-padded `YYYY-MM-DD` string, or
/// `None` if it is not a valid calendar date.
fn parse_epoch_days(date: &str) -> Option<i64> {
    let bytes = date.as_bytes();
    let digits_at = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = bytes.get(range)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| part.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let (year, month, day) = (digits_at(0..4)?, digits_at(5..7)?, digits_at(8..10)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    // Days-from-civil (proleptic Gregorian), shifting the year to start in March.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// `today_epoch_days` is injected so tests don't depend on the clock.
fn parse_downloads(resp: &NpmDownloadsResponse, today_epoch_days: i64) -> DownloadCount {
    if resp.error.is_some() {
        return DownloadCount::Unknown;
    }
    let Some(downloads) = resp.downloads else {
        return DownloadCount::Unknown;
    };
    // npm's stats pipeline can stall and keep serving an old window for
    // every package; any package created after that window then reads as
    // 0 downloads. Stale or unparseable windows carry no signal.
    if let Some(end) = resp.end.as_deref() {
        match parse_epoch_days(end) {
            Some(end_days) if today_epoch_days - end_days <= MAX_STATS_AGE_DAYS => {}
            _ => return DownloadCount::Unknown,
        }
    }
    DownloadCount::Known(downloads)
}

/// `https://osv.dev/vulnerability/<id>` — the user-facing URL for an
/// advisory id surfaced by [`fetch_malicious_advisories`]. Centralized
/// so the format stays consistent across the warn and error sites.
pub fn advisory_url(advisory_id: &str) -> String {
    format!("https://osv.dev/vulnerability/{advisory_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_malicious_filters_non_mal_ids() {
        // OSV returns GHSA-*/CVE-* alongside MAL-*; only MAL-* should
        // make it through this filter. Audit-class advisories belong
        // to `aube audit`, not the add-time block.
        let names = vec!["evil-pkg".to_string(), "fine-pkg".to_string()];
        let resp = OsvBatchResponse {
            results: vec![
                OsvResult {
                    vulns: vec![
                        OsvVuln {
                            id: "MAL-2026-3652".to_string(),
                        },
                        OsvVuln {
                            id: "GHSA-xxxx".to_string(),
                        },
                    ],
                    ..Default::default()
                },
                OsvResult {
                    vulns: vec![OsvVuln {
                        id: "CVE-2024-9999".to_string(),
                    }],
                    ..Default::default()
                },
            ],
        };
        let hits = extract_malicious(&names, &resp);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].package, "evil-pkg");
        assert_eq!(hits[0].advisory_id, "MAL-2026-3652");
        assert_eq!(hits[0].version, None);
    }

    #[test]
    fn extract_clean_skips_mal_and_paginated_results() {
        let names = vec![
            "evil-pkg".to_string(),
            "audited-pkg".to_string(),
            "quiet-pkg".to_string(),
            "paged-pkg".to_string(),
        ];
        let resp = OsvBatchResponse {
            results: vec![
                OsvResult {
                    vulns: vec![OsvVuln {
                        id: "MAL-2026-3652".to_string(),
                    }],
                    ..Default::default()
                },
                OsvResult {
                    vulns: vec![OsvVuln {
                        id: "GHSA-xxxx".to_string(),
                    }],
                    ..Default::default()
                },
                OsvResult::default(),
                OsvResult {
                    next_page_token: Some("next".to_string()),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            extract_clean(&names, &resp),
            vec!["audited-pkg".to_string(), "quiet-pkg".to_string()]
        );
        // A versioned result cut short by pagination is not clean either:
        // its `MAL-*` advisory could be on a later page.
        let pairs: Vec<_> = names
            .iter()
            .map(|name| (name.clone(), "1.0.0".to_string()))
            .collect();
        assert_eq!(
            extract_clean(&pairs, &resp),
            vec![
                ("audited-pkg".to_string(), "1.0.0".to_string()),
                ("quiet-pkg".to_string(), "1.0.0".to_string()),
            ]
        );
    }

    #[test]
    fn a_page_naming_a_mal_advisory_signals_a_candidate() {
        let page = |body: &str| serde_json::from_str::<OsvBatchResponse>(body).unwrap();
        assert!(page_names_malicious(&page(
            r#"{"results":[{},{"vulns":[{"id":"GHSA-1"},{"id":"MAL-2026-1"}]}]}"#
        )));
        assert!(!page_names_malicious(&page(
            r#"{"results":[{"vulns":[{"id":"GHSA-1"}],"next_page_token":"t"}]}"#
        )));
    }

    #[test]
    fn osv_result_reads_next_page_token() {
        let resp: OsvBatchResponse = serde_json::from_str(
            r#"{"results":[{"vulns":[{"id":"GHSA-1"}],"next_page_token":"abc"},{}]}"#,
        )
        .unwrap();
        assert_eq!(resp.results[0].next_page_token.as_deref(), Some("abc"));
        assert_eq!(resp.results[1].next_page_token, None);
    }

    #[test]
    fn extract_malicious_versioned_carries_resolved_version() {
        // The versioned path pairs each query with the resolved
        // version, so callers can show `name@version` in the refusal
        // message and reason about per-version compromise (e.g. the
        // ansi-regex@6.2.1-only shai-hulud advisory).
        let pairs = vec![("ansi-regex".to_string(), "6.2.1".to_string())];
        let resp = OsvBatchResponse {
            results: vec![OsvResult {
                vulns: vec![OsvVuln {
                    id: "MAL-2025-46966".to_string(),
                }],
                ..Default::default()
            }],
        };
        let hits = extract_malicious_versioned(&pairs, &resp);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].package, "ansi-regex");
        assert_eq!(hits[0].version.as_deref(), Some("6.2.1"));
        assert_eq!(hits[0].advisory_id, "MAL-2025-46966");
    }

    #[test]
    fn versioned_hit_prefers_explicit_affected_versions_over_broad_range() {
        let details = OsvVulnDetails {
            affected: vec![OsvAffected {
                package: OsvAffectedPackage {
                    name: "@mistralai/mistralai".to_string(),
                    ecosystem: "npm".to_string(),
                },
                versions: vec![
                    "2.2.4".to_string(),
                    "2.2.3".to_string(),
                    "2.2.2".to_string(),
                ],
                ..Default::default()
            }],
        };

        assert!(!versioned_hit_affects_resolved_version(
            &details,
            "@mistralai/mistralai",
            "2.2.1",
        ));
        assert!(versioned_hit_affects_resolved_version(
            &details,
            "@mistralai/mistralai",
            "2.2.2",
        ));
    }

    #[test]
    fn versioned_hit_without_explicit_versions_still_blocks() {
        let details = OsvVulnDetails {
            affected: vec![OsvAffected {
                package: OsvAffectedPackage {
                    name: "evil-pkg".to_string(),
                    ecosystem: "npm".to_string(),
                },
                versions: Vec::new(),
                ..Default::default()
            }],
        };

        assert!(versioned_hit_affects_resolved_version(
            &details, "evil-pkg", "1.0.0",
        ));
    }

    #[test]
    fn versioned_hit_without_matching_package_still_blocks() {
        let details = OsvVulnDetails {
            affected: vec![OsvAffected {
                package: OsvAffectedPackage {
                    name: "evil-pkg".to_string(),
                    ecosystem: "PyPI".to_string(),
                },
                versions: vec!["1.0.0".to_string()],
                ..Default::default()
            }],
        };

        assert!(versioned_hit_affects_resolved_version(
            &details, "evil-pkg", "1.0.0",
        ));
    }

    #[test]
    fn name_hit_defers_advisory_listing_only_specific_versions() {
        let details: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"axios","ecosystem":"npm"},
                "versions":["0.30.4","1.14.1"]}]}"#,
        )
        .unwrap();

        assert!(!name_hit_covers_every_version(&details, "axios"));
    }

    #[test]
    fn name_hit_blocks_open_ended_range() {
        let details: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"029testnpm","ecosystem":"npm"},
                "versions":["1.0.0"],
                "ranges":[{"type":"SEMVER","events":[{"introduced":"0"}]}]}]}"#,
        )
        .unwrap();

        assert!(name_hit_covers_every_version(&details, "029testnpm"));
    }

    #[test]
    fn name_hit_defers_closed_range_with_listed_versions() {
        let details: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"pkg","ecosystem":"npm"},
                "versions":["1.0.1"],
                "ranges":[{"type":"SEMVER","events":[{"introduced":"1.0.1"},{"fixed":"1.0.2"}]}]}]}"#,
        )
        .unwrap();

        assert!(!name_hit_covers_every_version(&details, "pkg"));
    }

    #[test]
    fn name_hit_defers_closed_range_without_listed_versions() {
        let details: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"pkg","ecosystem":"npm"},
                "versions":[],
                "ranges":[{"type":"SEMVER","events":[{"introduced":"1.0.0"},{"fixed":"2.0.0"}]}]}]}"#,
        )
        .unwrap();

        assert!(!name_hit_covers_every_version(&details, "pkg"));
    }

    #[test]
    fn name_hit_blocks_range_reopened_after_fix() {
        let details: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"pkg","ecosystem":"npm"},
                "versions":["1.0.1","2.0.0"],
                "ranges":[{"type":"SEMVER","events":[
                    {"introduced":"1.0.1"},{"fixed":"1.0.2"},{"introduced":"2.0.0"}]}]}]}"#,
        )
        .unwrap();

        assert!(name_hit_covers_every_version(&details, "pkg"));
    }

    #[test]
    fn range_openness_ignores_event_order() {
        let reopened: OsvRange = serde_json::from_str(
            r#"{"events":[{"introduced":"2.0.0"},{"fixed":"1.0.2"},{"introduced":"1.0.1"}]}"#,
        )
        .unwrap();
        let closed: OsvRange =
            serde_json::from_str(r#"{"events":[{"fixed":"1.0.2"},{"introduced":"0"}]}"#).unwrap();
        let limited: OsvRange =
            serde_json::from_str(r#"{"events":[{"introduced":"0"},{"limit":"3.0.0"}]}"#).unwrap();

        let unlimited: OsvRange =
            serde_json::from_str(r#"{"events":[{"introduced":"0"},{"limit":"*"}]}"#).unwrap();

        assert!(reopened.is_open_ended());
        assert!(unlimited.is_open_ended());
        assert!(!closed.is_open_ended());
        assert!(!limited.is_open_ended());
    }

    #[test]
    fn name_hit_blocks_without_listed_versions_or_matching_package() {
        let no_versions: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"evil-pkg","ecosystem":"npm"}}]}"#,
        )
        .unwrap();
        let other_ecosystem: OsvVulnDetails = serde_json::from_str(
            r#"{"affected":[{"package":{"name":"evil-pkg","ecosystem":"PyPI"},
                "versions":["1.0.0"]}]}"#,
        )
        .unwrap();

        assert!(name_hit_covers_every_version(&no_versions, "evil-pkg"));
        assert!(name_hit_covers_every_version(&other_ecosystem, "evil-pkg"));
    }

    fn name_batch(names: &[&'static str]) -> OsvBatchRequest<'static> {
        OsvBatchRequest {
            queries: names
                .iter()
                .map(|name| OsvQuery {
                    package: OsvPackage {
                        name,
                        ecosystem: "npm",
                    },
                    version: None,
                    page_token: None,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn osv_pages_are_followed_and_merged() {
        let sent = std::cell::RefCell::new(Vec::new());
        let pages = follow_osv_pages(name_batch(&["paged", "plain"]), |page| {
            sent.borrow_mut().push(serde_json::to_value(&page).unwrap());
            let token = page.queries[0].page_token.clone();
            let body = match token.as_deref() {
                None => {
                    r#"{"results":[{"vulns":[{"id":"GHSA-1"}],"next_page_token":"p2"},
                        {"vulns":[{"id":"GHSA-2"}]}]}"#
                }
                Some("p2") => r#"{"results":[{"vulns":[{"id":"GHSA-3"}],"next_page_token":"p3"}]}"#,
                Some("p3") => r#"{"results":[{"vulns":[{"id":"MAL-2026-1"}]}]}"#,
                Some(other) => panic!("unexpected page token {other}"),
            };
            std::future::ready(Ok(serde_json::from_str(body).unwrap()))
        })
        .await
        .unwrap();
        assert!(pages.unfinished.is_none());
        let merged = pages.response;

        // Later pages only re-ask the query that was still paginated,
        // with its version and the token OSV handed back.
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent[1],
            serde_json::json!({"queries":[{"package":{"name":"paged","ecosystem":"npm"},"page_token":"p2"}]})
        );
        let ids = |i: usize| -> Vec<&str> {
            merged.results[i]
                .vulns
                .iter()
                .map(|v| v.id.as_str())
                .collect()
        };
        assert_eq!(ids(0), ["GHSA-1", "GHSA-3", "MAL-2026-1"]);
        assert_eq!(ids(1), ["GHSA-2"]);
        assert!(merged.results.iter().all(|r| r.next_page_token.is_none()));
        let names = vec!["paged".to_string(), "plain".to_string()];
        assert_eq!(extract_malicious(&names, &merged).len(), 1);
        assert_eq!(extract_clean(&names, &merged), ["plain".to_string()]);
    }

    #[tokio::test]
    async fn osv_pages_keep_the_version_on_follow_up_queries() {
        let body = OsvBatchRequest {
            queries: vec![OsvQuery {
                package: OsvPackage {
                    name: "pkg",
                    ecosystem: "npm",
                },
                version: Some("1.2.3"),
                page_token: None,
            }],
        };
        let follow_up = std::cell::RefCell::new(None);
        follow_osv_pages(body, |page| {
            let first = page.queries[0].page_token.is_none();
            if !first {
                *follow_up.borrow_mut() = Some(serde_json::to_value(&page).unwrap());
            }
            let body = if first {
                r#"{"results":[{"next_page_token":"t"}]}"#
            } else {
                r#"{"results":[{}]}"#
            };
            std::future::ready(Ok(serde_json::from_str(body).unwrap()))
        })
        .await
        .unwrap();
        assert_eq!(
            follow_up.into_inner().unwrap(),
            serde_json::json!({"queries":[{"package":{"name":"pkg","ecosystem":"npm"},
                "version":"1.2.3","page_token":"t"}]})
        );
    }

    #[tokio::test]
    async fn osv_pages_that_never_end_leave_the_query_unfinished() {
        let calls = std::cell::Cell::new(0);
        let pages = follow_osv_pages(name_batch(&["endless"]), |_| {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(serde_json::from_str(
                r#"{"results":[{"next_page_token":"again"}]}"#,
            )
            .unwrap()))
        })
        .await
        .unwrap();
        assert!(matches!(
            pages.unfinished,
            Some(SupplyChainError::OsvPaginationLimit {
                pending: 1,
                pages: OSV_MAX_PAGES
            })
        ));
        assert_eq!(calls.get(), OSV_MAX_PAGES);
        assert!(extract_clean(&["endless".to_string()], &pages.response).is_empty());
    }

    #[tokio::test]
    async fn failed_later_page_keeps_hits_already_read() {
        // Page 1 already lists a MAL-* hit for "evil", while "paged" still
        // has more to read. The follow-up page fails.
        let pages = follow_osv_pages(name_batch(&["evil", "paged", "plain"]), |page| {
            let first = page.queries[0].page_token.is_none();
            std::future::ready(if first {
                Ok(serde_json::from_str(
                    r#"{"results":[{"vulns":[{"id":"MAL-2026-9"}]},
                        {"next_page_token":"p2"},{}]}"#,
                )
                .unwrap())
            } else {
                Err(SupplyChainError::Status(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ))
            })
        })
        .await
        .unwrap();
        assert!(matches!(
            pages.unfinished,
            Some(SupplyChainError::Status(
                reqwest::StatusCode::SERVICE_UNAVAILABLE
            ))
        ));
        let names = ["evil", "paged", "plain"].map(String::from);
        let hits = extract_malicious(&names, &pages.response);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].package, "evil");
        // The unread query never counts as clean.
        assert_eq!(
            extract_clean(&names, &pages.response),
            ["plain".to_string()]
        );
    }

    #[tokio::test]
    async fn unfinished_pages_fail_the_probe_only_without_hits() {
        let client = reqwest::Client::new();
        let err = confirm_hits(
            &client,
            Vec::new(),
            Some(SupplyChainError::OsvPaginationLimit {
                pending: 1,
                pages: OSV_MAX_PAGES,
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SupplyChainError::OsvPaginationLimit { .. }));
        assert!(
            confirm_hits(&client, Vec::new(), None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn versioned_batches_overlap_and_keep_original_order() {
        let pairs: Vec<_> = (0..2 * OSV_BATCH_LIMIT + 1)
            .map(|n| (format!("pkg-{n}"), "1.0.0".into()))
            .collect();
        let barrier = tokio::sync::Barrier::new(2);
        let waiting = &barrier;
        let completed = &std::cell::Cell::new(0);
        let (first, last) = (&pairs[0].0, &pairs[2 * OSV_BATCH_LIMIT].0);
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_versioned_chunks(&pairs, |chunk| async move {
                let (name, version) = &chunk[0];
                // The final singleton has no partner. The first two batches
                // would time out on the barrier if dispatched sequentially.
                if name == last {
                    assert_eq!(completed.get(), 2, "at most two batches can overlap");
                } else {
                    waiting.wait().await;
                }
                if name == first {
                    tokio::task::yield_now().await;
                }
                completed.set(completed.get() + 1);
                Ok(vec![MaliciousAdvisory {
                    package: name.clone(),
                    version: Some(version.clone()),
                    advisory_id: "MAL-test".into(),
                }])
            }),
        )
        .await
        .expect("versioned batches should overlap")
        .expect("mock batch should succeed");
        assert_eq!(
            result
                .into_iter()
                .flatten()
                .map(|hit| hit.package)
                .collect::<Vec<_>>(),
            [0, OSV_BATCH_LIMIT, 2 * OSV_BATCH_LIMIT].map(|offset| pairs[offset].0.clone())
        );
    }

    #[test]
    fn a_failed_batch_keeps_the_hits_another_batch_found() {
        let hit = MaliciousAdvisory {
            package: "pkg".into(),
            version: Some("1.0.0".into()),
            advisory_id: "MAL-test".into(),
        };
        let candidates = merge_versioned_chunks(vec![
            Ok((
                VersionedAdvisoryScan {
                    hits: vec![hit],
                    clean_pairs: Vec::new(),
                },
                None,
            )),
            Err(SupplyChainError::TruncatedOsvResponse {
                expected: 1,
                got: 0,
            }),
        ]);
        assert!(candidates.has_candidates());
        assert!(matches!(
            candidates.unfinished,
            Some(SupplyChainError::TruncatedOsvResponse { .. })
        ));
    }

    #[test]
    fn a_failed_batch_alone_leaves_the_probe_unfinished() {
        let candidates =
            merge_versioned_chunks(vec![Err(SupplyChainError::TruncatedOsvResponse {
                expected: 1,
                got: 0,
            })]);
        assert!(!candidates.has_candidates());
        assert!(candidates.scan.clean_pairs.is_empty());
        assert!(candidates.unfinished.is_some());
    }

    #[tokio::test]
    async fn versioned_batch_failure_does_not_return_partial_hits() {
        let pairs = vec![("pkg".to_owned(), "1.0.0".to_owned()); OSV_BATCH_LIMIT + 1];
        let error = fetch_versioned_chunks(&pairs, |chunk| async move {
            if chunk.len() == 1 {
                Err(SupplyChainError::TruncatedOsvResponse {
                    expected: 1,
                    got: 0,
                })
            } else {
                Ok(vec![MaliciousAdvisory {
                    package: "pkg".into(),
                    version: Some("1.0.0".into()),
                    advisory_id: "MAL-test".into(),
                }])
            }
        })
        .await
        .expect_err("a failed batch must propagate");
        assert!(matches!(
            error,
            SupplyChainError::TruncatedOsvResponse {
                expected: 1,
                got: 0
            },
        ));
    }

    #[test]
    fn truncated_osv_response_carries_lengths_in_error() {
        // `fetch_malicious_advisories` rejects a short response
        // rather than silently zipping the prefix — a missing
        // `results[i]` would otherwise let the corresponding query's
        // package skip the malicious-advisory gate entirely. The
        // error carries both expected and actual lengths so the
        // operator-facing log message names the gap.
        let err = SupplyChainError::TruncatedOsvResponse {
            expected: 3,
            got: 1,
        };
        let rendered = err.to_string();
        assert!(rendered.contains("3"), "expected count missing: {rendered}");
        assert!(rendered.contains("1"), "got count missing: {rendered}");
        assert!(
            rendered.contains("truncated"),
            "category word missing: {rendered}"
        );
    }

    #[test]
    fn parse_downloads_treats_error_body_as_unknown() {
        // Scoped packages return 200 with `{"error": "package
        // @scope/name not found"}`. We need that to fold into
        // `Unknown` so callers don't trip the low-download gate
        // on every scoped install.
        let resp = NpmDownloadsResponse {
            downloads: None,
            error: Some("package @scope/name not found".to_string()),
            end: None,
        };
        assert_eq!(parse_downloads(&resp, TODAY), DownloadCount::Unknown);
    }

    #[test]
    fn parse_downloads_reads_known_count() {
        let resp = NpmDownloadsResponse {
            downloads: Some(42_000_000),
            error: None,
            end: None,
        };
        assert_eq!(
            parse_downloads(&resp, TODAY),
            DownloadCount::Known(42_000_000)
        );
    }

    /// 2026-10-27, the day the stale-window outage was observed.
    const TODAY: i64 = 20_753;

    fn downloads_with_end(downloads: u64, end: Option<&str>) -> NpmDownloadsResponse {
        NpmDownloadsResponse {
            downloads: Some(downloads),
            error: None,
            end: end.map(str::to_string),
        }
    }

    #[test]
    fn parse_epoch_days_matches_known_dates() {
        assert_eq!(parse_epoch_days("1970-01-01"), Some(0));
        assert_eq!(parse_epoch_days("2000-03-01"), Some(11_017));
        assert_eq!(parse_epoch_days("2026-10-27"), Some(TODAY));
        assert_eq!(parse_epoch_days("2026-13-01"), None);
        assert_eq!(parse_epoch_days("2026-09-31"), None);
        assert_eq!(parse_epoch_days("2026-02-29"), None);
        assert_eq!(parse_epoch_days("2024-02-29"), Some(19_782));
        assert_eq!(parse_epoch_days("2026-2-3"), None);
        assert_eq!(parse_epoch_days("2026-10-27T00:00"), None);
        assert_eq!(parse_epoch_days("not-a-date"), None);
    }

    #[test]
    fn parse_downloads_treats_stale_window_as_unknown() {
        // npm kept serving the 2026-06-25..2026-07-01 window for every
        // package, so a package created later read as 0 downloads.
        let resp = downloads_with_end(0, Some("2026-07-01"));
        assert_eq!(parse_downloads(&resp, TODAY), DownloadCount::Unknown);
    }

    #[test]
    fn parse_downloads_keeps_count_for_fresh_window() {
        let resp = downloads_with_end(0, Some("2026-10-26"));
        assert_eq!(parse_downloads(&resp, TODAY), DownloadCount::Known(0));
        let edge = downloads_with_end(3, Some("2026-10-20"));
        assert_eq!(parse_downloads(&edge, TODAY), DownloadCount::Known(3));
        let just_stale = downloads_with_end(3, Some("2026-10-19"));
        assert_eq!(parse_downloads(&just_stale, TODAY), DownloadCount::Unknown);
    }

    #[test]
    fn parse_downloads_treats_unparseable_end_as_unknown() {
        let resp = downloads_with_end(0, Some("yesterday"));
        assert_eq!(parse_downloads(&resp, TODAY), DownloadCount::Unknown);
    }

    #[test]
    fn parse_downloads_without_end_field_keeps_known_count() {
        let resp: NpmDownloadsResponse =
            serde_json::from_str(r#"{"downloads":0,"package":"left-pad"}"#).unwrap();
        assert_eq!(parse_downloads(&resp, TODAY), DownloadCount::Known(0));
    }

    #[test]
    fn advisory_url_uses_osv_domain() {
        assert_eq!(
            advisory_url("MAL-2026-3652"),
            "https://osv.dev/vulnerability/MAL-2026-3652"
        );
    }
}
