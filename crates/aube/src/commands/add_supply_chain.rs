//! Supply-chain gates that run at the top of `aube add`.
//!
//! Four checks, layered by signal strength:
//!
//! 1. **OSV `MAL-*` advisory check** — hard block via
//!    `ERR_AUBE_MALICIOUS_PACKAGE`. Confirmed malicious advisories
//!    aren't a judgement call. Default fails open on a fetch error
//!    (so offline workflows still install); `advisoryCheck=required`
//!    flips that to fail closed for hardened CI.
//!
//! 2. **Popular-name similarity** — namespace-aware edit-distance
//!    comparison against the top 100,000 npm packages catches names
//!    designed to look like an established dependency.
//!
//! 3. **Weekly-downloads floor** — interactive confirm prompt below
//!    the threshold, hard refusal in non-interactive contexts unless
//!    `--allow-low-downloads` is passed. Catches typosquats and
//!    impersonations that haven't been reported to OSV yet. The
//!    `allowedUnpopularPackages` setting (glob patterns) bypasses
//!    this gate for opted-in names, leaving the OSV check intact.
//!
//! 4. **Package-name age** — applies `minimumPackageAge` to the
//!    registry's `time.created` timestamp. This closes the
//!    slopsquatting window where an attacker registers a plausible
//!    AI-hallucinated name immediately before a victim installs it.
//!
//! The gate fires only on the names the user typed for *registry*
//! packages — git/local/workspace/jsr/aliased specs all skip these
//! checks because the public-registry signal doesn't apply. Names
//! whose resolved registry isn't `registry.npmjs.org` (per
//! `NpmConfig::is_public_npmjs`) are filtered out upstream in
//! `registry_bound_inputs_for_supply_chain`.

use aube_codes::errors::{
    ERR_AUBE_ADVISORY_CHECK_FAILED, ERR_AUBE_LOW_DOWNLOAD_PACKAGE, ERR_AUBE_MALICIOUS_PACKAGE,
    ERR_AUBE_NEW_PACKAGE_NAME, ERR_AUBE_PACKAGE_AGE_CHECK_FAILED, ERR_AUBE_SIMILAR_PACKAGE_NAME,
};
use aube_codes::warnings::{
    WARN_AUBE_ADVISORY_CHECK_FAILED, WARN_AUBE_LOW_DOWNLOAD_PACKAGE, WARN_AUBE_NEW_PACKAGE_NAME,
    WARN_AUBE_OSV_BLOOM_REFRESH_FAILED, WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
    WARN_AUBE_SIMILAR_PACKAGE_NAME,
};
use aube_registry::osv_bloom_client::OsvBloomClient;
use aube_registry::osv_mirror::OsvMirror;
use aube_registry::supply_chain::{
    DownloadCount, MaliciousAdvisory, advisory_url, build_probe_client,
    fetch_malicious_advisories_versioned, fetch_weekly_downloads_with,
    query_malicious_advisories_versioned, scan_malicious_advisories,
    scan_malicious_advisories_versioned,
};
use aube_settings::resolved::{AdvisoryBloomCheck, AdvisoryCheck, AdvisoryCheckOnInstall};
use miette::miette;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OSV_NEGATIVE_CACHE_MS: u64 = 30_000;

/// How long `aube add` waits for OSV's answer about the packages it
/// newly resolved, counted from the moment the install needs the
/// verdict. OSV usually answers in a few hundred milliseconds, but a
/// slow answer used to hold every `aube add` for up to the probe
/// client's 8s timeout. Past this cap the check is skipped with a
/// warning, as a failed request is under `advisoryCheck = on`;
/// `advisoryCheck = required`, and an install with a `securityScanner`
/// (which starts only after the verdict), keep waiting for the full
/// answer.
const NEW_PICKS_OSV_WAIT: Duration = Duration::from_secs(1);

/// Packages the `aube add` name gate already checked against OSV and
/// found free of `MAL-*` advisories. The scoped live check after resolve
/// skips them instead of asking OSV the same question a second time.
#[derive(Debug, Default, Clone)]
pub struct OsvCleared {
    /// No `MAL-*` advisory against any version of these names.
    names: std::collections::HashSet<String>,
    /// No `MAL-*` advisory against these exact versions.
    pairs: std::collections::HashSet<(String, String)>,
    /// The client the name gate asked OSV with. Its connection to
    /// `api.osv.dev` is already open, so the live check after resolve
    /// reuses it instead of paying for a new TLS handshake.
    client: Option<reqwest::Client>,
}

impl OsvCleared {
    /// What the `aube add` name gate will clear once it answers: every
    /// name it asks OSV about without a version, and every exact pair.
    /// Used while the gate is still running alongside the install, so the
    /// install's live check doesn't send OSV the same question again.
    /// [`PendingOsvVerdict::wait_for_add_gate`] checks the pairs it skipped
    /// on this basis once the gate's real answer is in.
    pub(crate) fn provisional(
        names: &[String],
        pairs: &[(String, String)],
        client: Option<reqwest::Client>,
    ) -> Self {
        Self {
            names: names.iter().cloned().collect(),
            pairs: pairs.iter().cloned().collect(),
            client,
        }
    }

    fn covers(&self, name: &str, version: &str) -> bool {
        self.names.contains(name)
            || self
                .pairs
                .contains(&(name.to_string(), version.to_string()))
    }
}

#[derive(Clone)]
pub(crate) struct ReputationPolicy<'a> {
    pub(crate) allow: bool,
    pub(crate) prompt: LowDownloadPrompt,
    pub(crate) minimum_package_age_minutes: u64,
    pub(crate) registry_client: &'a aube_registry::client::RegistryClient,
    pub(crate) full_packument_cache: &'a Path,
}

#[derive(Debug, Clone)]
pub(crate) enum LowDownloadPrompt {
    Terminal,
    Host(crate::commands::install::InstallControl),
}

/// Run the supply-chain gates against the registry-bound specs the
/// user passed to `aube add`. Inputs should already be filtered to
/// packages that resolve via the public npm registry — workspace, git,
/// and local specs are not in scope. Exact pins can use OSV's
/// version-aware query; ranges and dist-tags stay on the name-only
/// query until the resolver picks a concrete version.
///
/// `reputation_policy` controls the per-invocation
/// `--allow-low-downloads` override and whether the caller permits a
/// terminal prompt or delegates confirmation to an embedding host.
///
/// `allowed_unpopular_globs` resolves to the `allowedUnpopularPackages`
/// setting entries: full-name globs that exempt matching names from
/// the similar-name, package-age, and downloads gates. The advisory
/// check still runs against every package regardless — exempting
/// confirmed-malicious advisories is not what this list is for. It is a
/// future so a caller can work it out (reading the lockfile, say) while
/// OSV is already being asked.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_gates(
    name_only_advisory_names: &[String],
    exact_advisory_pairs: &[(String, String)],
    download_names: &[String],
    advisory_check: AdvisoryCheck,
    low_download_threshold: u64,
    reputation_policy: ReputationPolicy<'_>,
    allowed_unpopular_globs: impl std::future::Future<Output = Vec<String>> + Send,
    probe_client: Option<reqwest::Client>,
) -> miette::Result<OsvCleared> {
    let mut cleared = OsvCleared::default();
    if name_only_advisory_names.is_empty()
        && exact_advisory_pairs.is_empty()
        && download_names.is_empty()
    {
        return Ok(cleared);
    }
    // One lightweight client shared across OSV and downloads probes
    // (the caller's, when it has one to share with the install's live
    // check). Package age uses the standard RegistryClient supplied by the
    // caller so it shares full-packument caching and retry policy with
    // the resolver.
    //
    // Builder failure (TLS init, no root certs, etc.) routes through
    // the same `advisoryCheck` policy `osv_gate` applies to HTTP
    // failures: under `Required` it's a hard fail with
    // `ERR_AUBE_ADVISORY_CHECK_FAILED`; otherwise OSV/download probes
    // are skipped while the independent package-age gate still runs.
    let probe_client = match probe_client.map(Ok).unwrap_or_else(build_probe_client) {
        Ok(client) => Some(client),
        Err(e) => {
            if matches!(advisory_check, AdvisoryCheck::Off) {
                tracing::debug!(
                    "supply-chain probe client init failed; OSV is off, skipping downloads probe: {e}"
                );
            } else {
                tracing::warn!(
                    code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                    "supply-chain probe client init failed: {e}"
                );
                if matches!(advisory_check, AdvisoryCheck::Required) {
                    return Err(miette!(
                        code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                        "supply-chain probe client could not be initialised and `advisoryCheck = required` is set: {e}"
                    ));
                }
            }
            None
        }
    };
    let osv_client = probe_client
        .as_ref()
        .filter(|_| !matches!(advisory_check, AdvisoryCheck::Off));
    cleared.client = osv_client.cloned();
    // Each gate needs a network round trip (OSV, the full packument for
    // the package's age, npm's downloads API) and none depends on another's
    // answer, so start them all at once. Running them one after another
    // made every `aube add` wait for the sum of the three. Each gate still
    // decides in the original order, as soon as its own answer is in, so
    // warnings, prompts and the first refusal are the same as before. A
    // refusal drops the probes still running, which cancels their requests.
    // OSV, usually the slowest to answer, starts even before the names the
    // reputation gates cover are known.
    let mut name_osv = Probe::new(async {
        match osv_client {
            Some(client) => Some(scan_malicious_advisories(client, name_only_advisory_names).await),
            None => None,
        }
    });
    let mut versioned_osv = Probe::new(async {
        match osv_client {
            Some(client) => {
                Some(scan_malicious_advisories_versioned(client, exact_advisory_pairs).await)
            }
            None => None,
        }
    });
    let gated_reputation_names = if !reputation_policy.allow {
        let allowed_unpopular_globs = Probe::new(allowed_unpopular_globs)
            .settle(&mut [&mut name_osv, &mut versioned_osv])
            .await;
        download_names_to_gate(download_names, &allowed_unpopular_globs)
    } else {
        Vec::new()
    };
    let age_cutoff = if gated_reputation_names.is_empty()
        || reputation_policy.minimum_package_age_minutes == 0
    {
        None
    } else {
        aube_resolver::MinimumReleaseAge {
            minutes: reputation_policy.minimum_package_age_minutes,
            ..Default::default()
        }
        .cutoff()
    };
    let downloads_client = probe_client
        .as_ref()
        .filter(|_| !gated_reputation_names.is_empty() && low_download_threshold > 0);
    let mut created = Probe::new(async {
        match age_cutoff {
            Some(_) => {
                fetch_package_created(
                    reputation_policy.registry_client,
                    reputation_policy.full_packument_cache,
                    &gated_reputation_names,
                )
                .await
            }
            None => Vec::new(),
        }
    });
    let mut downloads = Probe::new(async {
        match downloads_client {
            Some(client) => fetch_weekly_downloads(client, &gated_reputation_names).await,
            None => std::collections::HashMap::new(),
        }
    });
    if let Some(result) = name_osv
        .settle(&mut [&mut versioned_osv, &mut created, &mut downloads])
        .await
    {
        // Only a query that answered counts: a failure the `on` policy
        // lets through clears nothing, so the live check still runs.
        let result = result.map(|scan| {
            cleared.names.extend(scan.clean_names);
            scan.hits
        });
        handle_osv_result(
            result,
            advisory_check,
            "refusing to add malicious package(s):",
            "advisoryCheck",
        )?;
    }
    if let Some(result) = versioned_osv
        .settle(&mut [&mut created, &mut downloads])
        .await
    {
        let result = result.map(|scan| {
            cleared.pairs.extend(scan.clean_pairs);
            scan.hits
        });
        handle_osv_result(
            result,
            advisory_check,
            "refusing to add malicious package(s):",
            "advisoryCheck",
        )?;
    }
    if !gated_reputation_names.is_empty() {
        Probe::new(similar_name_gate(
            &gated_reputation_names,
            &reputation_policy.prompt,
        ))
        .settle(&mut [&mut created, &mut downloads])
        .await?;
        let created = created.settle(&mut [&mut downloads]).await;
        if let Some(cutoff) = &age_cutoff {
            Probe::new(package_age_gate(
                created,
                reputation_policy.minimum_package_age_minutes,
                cutoff,
                &reputation_policy.prompt,
            ))
            .settle(&mut [&mut downloads])
            .await?;
        }
        if downloads_client.is_some() {
            downloads_gate(
                downloads.settle(&mut []).await,
                &gated_reputation_names,
                low_download_threshold,
                &reputation_policy.prompt,
            )
            .await?;
        }
    }
    Ok(cleared)
}

/// Read each package's first-publish time from its full packument, in
/// `names` order. Stops after the first failure, which the age gate turns
/// into its refusal.
async fn fetch_package_created(
    client: &aube_registry::client::RegistryClient,
    full_packument_cache: &Path,
    names: &[String],
) -> Vec<(String, miette::Result<String>)> {
    let mut created = Vec::with_capacity(names.len());
    for name in names {
        // Full npm packuments can be large. Fetch sequentially and keep only
        // the timestamp so a multi-package add never retains several
        // response bodies at once. Use the registry client's existing
        // full-packument path so URL encoding, retries, body limits, ETag
        // revalidation, and the on-disk cache stay centralized.
        let result = verified_package_created(
            name,
            client
                .fetch_packument_with_time_cached(name, full_packument_cache)
                .await,
        );
        let failed = result.is_err();
        created.push((name.clone(), result));
        if failed {
            break;
        }
    }
    created
}

async fn package_age_gate(
    created: Vec<(String, miette::Result<String>)>,
    minimum_age_minutes: u64,
    cutoff: &str,
    prompt: &LowDownloadPrompt,
) -> miette::Result<()> {
    for (name, created) in created {
        let created = created?;
        if !is_new_package_name(&created, cutoff) {
            continue;
        }
        tracing::warn!(
            code = WARN_AUBE_NEW_PACKAGE_NAME,
            "{name}: package name was first published at {created}"
        );
        if !confirm_new_package(prompt, &name, &created, minimum_age_minutes).await? {
            return Err(miette!(
                code = ERR_AUBE_NEW_PACKAGE_NAME,
                "{}",
                user_declined_to_add(&name)
            ));
        }
    }
    Ok(())
}

fn verified_package_created(
    name: &str,
    result: Result<aube_registry::Packument, aube_registry::Error>,
) -> miette::Result<String> {
    match result {
        Ok(packument) => packument.time.get("created").cloned().ok_or_else(|| {
            miette!(
                code = ERR_AUBE_PACKAGE_AGE_CHECK_FAILED,
                "npm did not return a creation timestamp for {name}; refusing to bypass `minimumPackageAge`"
            )
        }),
        Err(error) => Err(miette!(
            code = ERR_AUBE_PACKAGE_AGE_CHECK_FAILED,
            "could not verify the package-name age for {name}; refusing to bypass `minimumPackageAge`: {error}"
        )),
    }
}

fn is_new_package_name(created: &str, cutoff: &str) -> bool {
    created > cutoff
}

/// Which `(name, version)` pairs the forced live check covers. `NewPicks`
/// carries the lockfile that existed before resolve, whose pinned pairs
/// are skipped, and the packages the `aube add` name gate already found
/// clean, which are skipped too.
#[derive(Clone, Copy)]
pub enum LiveOsvScope<'a> {
    FullGraph,
    NewPicks(Option<&'a aube_lockfile::LockfileGraph>, &'a OsvCleared),
}

/// Single entry point for the post-resolve OSV `MAL-*` routing
/// `install::run` uses from both lockfile branches.
///
/// Pre-PR the routing block was inline in the no-lockfile (Err)
/// match arm only, so `aube ci` and any `aube install` that
/// matched the lockfile cleanly silently skipped OSV entirely —
/// `advisoryCheckEveryInstall = true` and `advisoryCheckOnInstall`
/// were designed for exactly that path. Extracted here so both
/// arms call the same helper and the routing table actually
/// applies to every install entry point.
///
/// Decision table:
/// - `fresh_resolution || osv_transitive_check || advisory_check_every_install`
///   → default fresh installs use a bloom prefilter for more than 10 pairs;
///   explicit add/update/dlx, required policy, and every-install checks stay live
/// - otherwise, when `advisory_bloom_check != Off`
///   → optional bloom gate (`run_transitive_osv_gate_via_bloom`)
/// - otherwise, when `advisory_check_on_install != Off`
///   → local mirror (`run_transitive_osv_gate_via_mirror`)
/// - otherwise → no OSV check
///
/// `advisory_check` is the caller's already-upgraded policy
/// (paranoid → `Required`). Both gates internally short-circuit
/// on `Off`, but skip the call entirely so an empty graph
/// doesn't get a useless `transitive_registry_pairs` walk.
#[allow(clippy::too_many_arguments)]
pub async fn run_post_resolve_osv_routing(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    fresh_resolution: bool,
    osv_transitive_check: bool,
    live_scope: LiveOsvScope<'_>,
    advisory_check: AdvisoryCheck,
    advisory_check_on_install: AdvisoryCheckOnInstall,
    advisory_bloom_check: AdvisoryBloomCheck,
    advisory_check_every_install: bool,
    cap_new_picks_wait: bool,
) -> miette::Result<()> {
    if let Some(route) = fresh_osv_route(
        fresh_resolution,
        osv_transitive_check,
        advisory_check,
        advisory_check_every_install,
    ) {
        match route {
            FreshOsvRoute::Bloom => run_fresh_resolution_osv_gate(cwd, graph).await?,
            FreshOsvRoute::Live => {
                match new_picks_scope(live_scope, advisory_check, advisory_check_every_install) {
                    Some((prior, cleared)) => {
                        start_scoped_osv_check(cwd, graph, prior, cleared)
                            .verdict_waiting(cap_new_picks_wait.then_some(NEW_PICKS_OSV_WAIT))
                            .await?
                    }
                    None => {
                        let pairs = transitive_registry_pairs(cwd, graph);
                        run_transitive_osv_gate_pairs(&pairs, advisory_check).await?
                    }
                }
            }
            FreshOsvRoute::Off => return Ok(()),
        }
    } else if !matches!(advisory_bloom_check, AdvisoryBloomCheck::Off) {
        // Bloom preferred over the local-mirror fallback when both
        // are configured: it's <1 MB on the wire vs the mirror's
        // 200 MB zip, and bloom hits escalate to the same live-API
        // oracle the fresh-resolution path uses, so a confirmed
        // hit produces the identical `ERR_AUBE_MALICIOUS_PACKAGE`
        // either way.
        run_transitive_osv_gate_via_bloom(cwd, graph, advisory_bloom_check).await?;
    } else if !matches!(advisory_check_on_install, AdvisoryCheckOnInstall::Off) {
        run_transitive_osv_gate_via_mirror(cwd, graph, advisory_check_on_install).await?;
    }
    Ok(())
}

/// Start the live OSV check that [`run_post_resolve_osv_routing`] would
/// run for `aube add`'s newly resolved packages, and return it without
/// waiting for the answer. `None` when the routing would take any other
/// path, which the caller then runs with [`run_post_resolve_osv_routing`].
///
/// The check owns everything it needs, so the install can keep going
/// (and change its graph) while OSV answers. Nothing outside
/// `node_modules` may depend on the packages it covers until
/// [`PendingOsvVerdict::verdict`] has returned `Ok`.
pub fn start_new_picks_osv_check(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
    fresh_resolution: bool,
    osv_transitive_check: bool,
    live_scope: LiveOsvScope<'_>,
    advisory_check: AdvisoryCheck,
    advisory_check_every_install: bool,
) -> Option<PendingOsvVerdict> {
    if fresh_osv_route(
        fresh_resolution,
        osv_transitive_check,
        advisory_check,
        advisory_check_every_install,
    ) != Some(FreshOsvRoute::Live)
    {
        return None;
    }
    let (prior, cleared) =
        new_picks_scope(live_scope, advisory_check, advisory_check_every_install)?;
    Some(start_scoped_osv_check(cwd, graph, prior, cleared))
}

fn start_scoped_osv_check(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
    prior: Option<&aube_lockfile::LockfileGraph>,
    cleared: &OsvCleared,
) -> PendingOsvVerdict {
    let mut pairs = transitive_registry_pairs(cwd, graph);
    let total = pairs.len();
    if let Some(prior) = prior {
        retain_new_picks(&mut pairs, prior);
    }
    let (covered, pairs): (Vec<_>, Vec<_>) = pairs
        .into_iter()
        .partition(|(name, version)| cleared.covers(name, version));
    tracing::debug!(
        "live OSV check scoped to {} new of {total} resolved pairs",
        pairs.len()
    );
    let mut pending = PendingOsvVerdict::start(pairs, cleared.client.clone());
    pending.covered_by_name_gate = covered;
    pending
}

/// A live OSV check of `aube add`'s newly resolved packages, running in
/// its own task. Dropping it cancels the request.
pub struct PendingOsvVerdict {
    query: Option<PendingOsvQuery>,
    /// Set once [`Self::verdict`] lets the install go on.
    cleared: Arc<AtomicBool>,
    /// `aube add`'s name gate, still running alongside the install, and
    /// the task that asks OSV about the covered pairs its real answer did
    /// not clear (an OSV failure the `on` policy lets through) as soon as
    /// it lands. The verdict waits for the gate first, so its refusal
    /// wins.
    add_gate: Option<(
        AddGateVerdict,
        tokio_util::task::AbortOnDropHandle<Option<PendingOsvQuery>>,
    )>,
    /// Pairs left out of `query` because the name gate covers them.
    covered_by_name_gate: Vec<(String, String)>,
}

struct PendingOsvQuery {
    client: reqwest::Client,
    /// Set once any page of the answer names a `MAL-*` advisory.
    candidate_seen: Arc<AtomicBool>,
    task: tokio_util::task::AbortOnDropHandle<
        Result<
            aube_registry::supply_chain::VersionedAdvisoryCandidates,
            aube_registry::supply_chain::SupplyChainError,
        >,
    >,
}

impl PendingOsvVerdict {
    fn start(pairs: Vec<(String, String)>, client: Option<reqwest::Client>) -> Self {
        Self {
            query: PendingOsvQuery::start(pairs, client),
            cleared: Arc::new(AtomicBool::new(false)),
            add_gate: None,
            covered_by_name_gate: Vec::new(),
        }
    }

    /// Hold the verdict until `aube add`'s name gate, started before the
    /// install, has answered too. A refusal from the gate is the verdict.
    pub fn wait_for_add_gate(&mut self, gate: AddGateVerdict) {
        let covered = std::mem::take(&mut self.covered_by_name_gate);
        let recheck = {
            let gate = gate.clone();
            tokio::spawn(async move {
                // A refusal is left for the verdict to take and report.
                let gate_cleared = gate.cleared_when_done().await?;
                let uncleared: Vec<_> = covered
                    .into_iter()
                    .filter(|(name, version)| !gate_cleared.covers(name, version))
                    .collect();
                PendingOsvQuery::start(uncleared, gate_cleared.client)
            })
        };
        self.add_gate = Some((gate, tokio_util::task::AbortOnDropHandle::new(recheck)));
    }

    /// A flag that turns true once the verdict lets the install go on,
    /// for cleanup that has to know whether the check ever cleared.
    pub fn cleared_flag(&self) -> Arc<AtomicBool> {
        self.cleared.clone()
    }

    /// Wait for the verdict: `ERR_AUBE_MALICIOUS_PACKAGE` when OSV
    /// confirms a `MAL-*` advisory against a checked package.
    ///
    /// Waits at most [`NEW_PICKS_OSV_WAIT`] for OSV's batch answer, then
    /// warns and lets the install continue, as a failed request does
    /// under `advisoryCheck = on`. The wait is lifted as soon as any
    /// page names a candidate advisory, and confirming one is never cut
    /// short: giving up there would let through the one package the
    /// check exists to stop. A name gate attached with
    /// [`Self::wait_for_add_gate`] is waited for in full first.
    pub async fn verdict(self) -> miette::Result<()> {
        self.verdict_waiting(Some(NEW_PICKS_OSV_WAIT)).await
    }

    /// [`Self::verdict`] with the wait on OSV's batch answer set by the
    /// caller: `None` waits for the full answer.
    async fn verdict_waiting(self, wait: Option<Duration>) -> miette::Result<()> {
        let Self {
            query,
            cleared,
            add_gate,
            covered_by_name_gate: _,
        } = self;
        let recheck = match add_gate {
            None => None,
            Some((gate, recheck)) => {
                gate.wait().await?;
                recheck.await.map_err(|e| {
                    miette!(
                        code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                        "the OSV check of the added packages did not finish: {e}"
                    )
                })?
            }
        };
        PendingOsvQuery::verdict(query, wait).await?;
        PendingOsvQuery::verdict(recheck, wait).await?;
        cleared.store(true, Ordering::Release);
        Ok(())
    }
}

impl PendingOsvQuery {
    /// Start the live query for `pairs` in its own task. `None` when
    /// there is nothing to ask, or no client can be built (warned, and
    /// skipped as a failed request is under `advisoryCheck = on`).
    fn start(pairs: Vec<(String, String)>, client: Option<reqwest::Client>) -> Option<Self> {
        if pairs.is_empty() {
            return None;
        }
        let client = match client.map(Ok).unwrap_or_else(build_probe_client) {
            Ok(client) => client,
            Err(e) => {
                // Same as `run_versioned_osv_gate` under `on`: a client
                // that cannot be built skips the check with a warning.
                tracing::warn!(
                    code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                    "supply-chain probe client init failed: {e}"
                );
                return None;
            }
        };
        let candidate_seen = Arc::new(AtomicBool::new(false));
        let task = {
            let client = client.clone();
            let candidate_seen = candidate_seen.clone();
            tokio::spawn(async move {
                let _diag = aube_util::diag::Span::new(
                    aube_util::diag::Category::Registry,
                    "osv_live_check",
                );
                query_malicious_advisories_versioned(&client, &pairs, &candidate_seen).await
            })
        };
        Some(Self {
            client,
            candidate_seen,
            task: tokio_util::task::AbortOnDropHandle::new(task),
        })
    }

    async fn verdict(query: Option<Self>, wait: Option<Duration>) -> miette::Result<()> {
        let Some(Self {
            client,
            candidate_seen,
            task,
        }) = query
        else {
            return Ok(());
        };
        verdict_within(task, &candidate_seen, wait, |candidates| async move {
            candidates.confirm(&client).await
        })
        .await
    }
}

/// `aube add`'s name gates (OSV, similar name, package age, downloads),
/// running in their own task while the install resolves and fetches.
/// Clones share one answer. The install waits for it before anything in
/// the project changes beyond `package.json` and new virtual-store
/// entries, and `aube add` restores `package.json` when it refuses.
#[derive(Clone)]
pub struct AddGateVerdict {
    /// Set once the outcome is final, by the gate or by [`Self::stop`].
    done: Arc<tokio::sync::watch::Sender<bool>>,
    outcome: Arc<std::sync::Mutex<AddGateOutcome>>,
}

impl std::fmt::Debug for AddGateVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddGateVerdict")
            .field("done", &*self.done.borrow())
            .finish_non_exhaustive()
    }
}

enum AddGateOutcome {
    Pending,
    Cleared(OsvCleared),
    /// The refusal, until the first waiter takes it to report.
    Refused(Option<miette::Report>),
}

/// How [`AddGateVerdict::settle`] found the gate.
pub enum AddGateSettled {
    Cleared,
    /// The gate refused. The report is `None` when a waiter, such as the
    /// install, already took it to return as its own error.
    Refused(Option<miette::Report>),
}

impl AddGateVerdict {
    /// Run `gate` in its own task. The returned handle aborts it when
    /// dropped; a waiter then sees a refusal.
    pub fn spawn<F>(gate: F) -> (Self, tokio_util::task::AbortOnDropHandle<()>)
    where
        F: std::future::Future<Output = miette::Result<OsvCleared>> + Send + 'static,
    {
        let done = Arc::new(tokio::sync::watch::Sender::new(false));
        let outcome = Arc::new(std::sync::Mutex::new(AddGateOutcome::Pending));
        let task = {
            let outcome = outcome.clone();
            // Moved into the task, so the outcome is final however the
            // task ends: answered, aborted before or after it started, or
            // panicked. A pending outcome then reads as a refusal.
            let mark_done = MarkDone(done.clone());
            tokio::spawn(async move {
                let _mark_done = mark_done;
                let diag = aube_util::diag::Span::new(
                    aube_util::diag::Category::Registry,
                    "add_name_gate",
                );
                let settled = match gate.await {
                    Ok(cleared) => AddGateOutcome::Cleared(cleared),
                    Err(refusal) => AddGateOutcome::Refused(Some(refusal)),
                };
                drop(diag);
                let mut outcome = outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // A stop that came first stands.
                if matches!(*outcome, AddGateOutcome::Pending) {
                    *outcome = settled;
                }
            })
        };
        (
            Self { done, outcome },
            tokio_util::task::AbortOnDropHandle::new(task),
        )
    }

    /// Wait for the gate. `Ok` carries what its OSV check cleared; `Err`
    /// is its refusal (or, once another waiter has taken that, a stand-in
    /// that says the package was refused).
    pub async fn wait(&self) -> miette::Result<OsvCleared> {
        match self.settle().await {
            AddGateSettled::Cleared => Ok(self.cleared()),
            AddGateSettled::Refused(refusal) => Err(refusal.unwrap_or_else(|| {
                miette!("refusing to add: the supply-chain checks did not clear the package")
            })),
        }
    }

    /// Wait for the gate without taking its refusal, for a step that
    /// only has to hold off until the gate clears. `aube add` reports
    /// the refusal itself, so the `Err` here is a stand-in that ends
    /// the install.
    pub async fn wait_cleared(&self) -> miette::Result<()> {
        match self.cleared_when_done().await {
            Some(_) => Ok(()),
            None => Err(miette!(
                code = ERR_AUBE_MALICIOUS_PACKAGE,
                "refusing to add: the supply-chain checks did not clear the package"
            )),
        }
    }

    /// Wait for the gate without taking its refusal: what its OSV check
    /// cleared, or `None` when it refused.
    async fn cleared_when_done(&self) -> Option<OsvCleared> {
        let mut done = self.done.subscribe();
        // The sender lives in `self`, so this cannot fail.
        let _ = done.wait_for(|done| *done).await;
        match &*self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            AddGateOutcome::Cleared(cleared) => Some(cleared.clone()),
            _ => None,
        }
    }

    /// Stop the gate unless it has already cleared, as one decision with
    /// its clearance. `false` means it cleared first and the add goes on
    /// as cleared. `true` means it had not, and it never will: every
    /// waiter, the install's included, sees a refusal.
    pub fn stop(&self) -> bool {
        let mut outcome = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*outcome {
            AddGateOutcome::Cleared(_) => return false,
            AddGateOutcome::Refused(_) => {}
            AddGateOutcome::Pending => {
                *outcome = AddGateOutcome::Refused(Some(miette!(
                    code = aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED,
                    "the add was stopped before the supply-chain checks cleared the package"
                )));
            }
        }
        self.done.send_replace(true);
        true
    }

    /// Wait for the gate and report how it ended, taking its refusal if
    /// no other waiter has yet.
    pub async fn settle(&self) -> AddGateSettled {
        let mut done = self.done.subscribe();
        // The sender lives in `self`, so this cannot fail. A task that
        // ended without an answer leaves the outcome pending, which the
        // match below treats as a refusal.
        let _ = done.wait_for(|done| *done).await;
        let mut outcome = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *outcome {
            AddGateOutcome::Cleared(_) => AddGateSettled::Cleared,
            AddGateOutcome::Refused(refusal) => AddGateSettled::Refused(refusal.take()),
            AddGateOutcome::Pending => AddGateSettled::Refused(Some(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "the supply-chain checks for the added packages did not finish"
            ))),
        }
    }

    fn cleared(&self) -> OsvCleared {
        match &*self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            AddGateOutcome::Cleared(cleared) => cleared.clone(),
            _ => OsvCleared::default(),
        }
    }
}

/// Marks an [`AddGateVerdict`] done when dropped.
struct MarkDone(Arc<tokio::sync::watch::Sender<bool>>);

impl Drop for MarkDone {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

async fn verdict_within<Fut>(
    answer: impl std::future::Future<
        Output = Result<
            Result<
                aube_registry::supply_chain::VersionedAdvisoryCandidates,
                aube_registry::supply_chain::SupplyChainError,
            >,
            tokio::task::JoinError,
        >,
    >,
    candidate_seen: &AtomicBool,
    wait: Option<Duration>,
    confirm: impl FnOnce(aube_registry::supply_chain::VersionedAdvisoryCandidates) -> Fut,
) -> miette::Result<()>
where
    Fut: std::future::Future<
            Output = Result<
                aube_registry::supply_chain::VersionedAdvisoryScan,
                aube_registry::supply_chain::SupplyChainError,
            >,
        >,
{
    let mut answer = std::pin::pin!(answer);
    let answer = match wait {
        None => answer.await,
        Some(wait) => match tokio::time::timeout(wait, answer.as_mut()).await {
            Ok(joined) => joined,
            // A page already named a candidate, so the rest of the answer
            // is worth waiting for in full.
            Err(_) if candidate_seen.load(Ordering::Acquire) => answer.await,
            Err(_) => {
                tracing::warn!(
                    code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV did not answer within {}s; continuing without the advisory check for the newly added packages",
                    wait.as_secs()
                );
                return Ok(());
            }
        },
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "OSV advisory check did not finish: {e}"
            );
            return Ok(());
        }
    };
    let result = match answer {
        Ok(candidates) => {
            let _diag =
                aube_util::diag::Span::new(aube_util::diag::Category::Registry, "osv_confirm_hits");
            confirm(candidates).await.map(|scan| scan.hits)
        }
        Err(e) => Err(e),
    };
    handle_osv_result(
        result,
        AdvisoryCheck::On,
        "refusing to install malicious package(s):",
        "advisoryCheck",
    )
}

#[derive(Debug, PartialEq, Eq)]
enum FreshOsvRoute {
    Bloom,
    Live,
    Off,
}

fn fresh_osv_route(
    fresh_resolution: bool,
    explicit: bool,
    policy: AdvisoryCheck,
    every_install: bool,
) -> Option<FreshOsvRoute> {
    if !fresh_resolution && !explicit && !every_install {
        return None;
    }
    Some(match policy {
        AdvisoryCheck::Off => FreshOsvRoute::Off,
        AdvisoryCheck::On if fresh_resolution && !explicit && !every_install => {
            FreshOsvRoute::Bloom
        }
        _ => FreshOsvRoute::Live,
    })
}

/// Live-API transitive OSV `MAL-*` check.
///
/// Runs against the full post-resolve transitive set, batch-querying
/// `api.osv.dev`. Used by the fresh-resolution install paths —
/// `aube add`, `aube update`, missing-lockfile installs, and any
/// install where the resolver picked a `(name, version)` the
/// lockfile didn't already pin. The companion
/// [`run_transitive_osv_gate_via_mirror`] is the local-mirror
/// fallback for plain reinstalls where the lockfile was authoritative.
///
/// Policy mapping (same shape as the existing CLI-name gate):
/// - `Off` → no-op.
/// - `On` → OSV fetch failures degrade to
///   `WARN_AUBE_ADVISORY_CHECK_FAILED` and install proceeds.
/// - `Required` → fetch failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`.
pub async fn run_transitive_osv_gate(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: AdvisoryCheck,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheck::Off) {
        return Ok(());
    }
    let pairs = transitive_registry_pairs(cwd, graph);
    run_transitive_osv_gate_pairs(&pairs, policy).await
}

async fn run_transitive_osv_gate_pairs(
    pairs: &[(String, String)],
    policy: AdvisoryCheck,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheck::Off) || pairs.is_empty() {
        return Ok(());
    }
    run_versioned_osv_gate(pairs, policy, None).await
}

/// The prior lockfile to diff against, and the packages already found
/// clean, when the forced live check is scoped to new picks.
/// `required` (and so `paranoid`) and `advisoryCheckEveryInstall` ask
/// for the full graph on every live check, so they ignore the scope.
/// With no prior lockfile every pair is new.
fn new_picks_scope<'a>(
    scope: LiveOsvScope<'a>,
    policy: AdvisoryCheck,
    every_install: bool,
) -> Option<(Option<&'a aube_lockfile::LockfileGraph>, &'a OsvCleared)> {
    match scope {
        LiveOsvScope::NewPicks(prior, cleared)
            if matches!(policy, AdvisoryCheck::On) && !every_install =>
        {
            Some((prior, cleared))
        }
        _ => None,
    }
}

/// Drop pairs the prior lockfile already pinned. Matches on
/// `(registry_name, version)`, the same key as
/// [`lockfile_has_new_picks`], so an alias of a locked version is not
/// re-queried and a version bump of a locked name is.
fn retain_new_picks(pairs: &mut Vec<(String, String)>, prior: &aube_lockfile::LockfileGraph) {
    let locked: std::collections::HashSet<(&str, &str)> = prior
        .packages
        .values()
        .filter(|p| p.local_source.is_none())
        .map(|p| (p.registry_name(), p.version.as_str()))
        .collect();
    pairs.retain(|(name, version)| !locked.contains(&(name.as_str(), version.as_str())));
}

fn unix_time_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| time.as_millis().try_into().ok())
}

fn osv_negative_cache_key(
    cache_dir: &Path,
    bloom_snapshot: &[u8],
    pairs: &[(String, String)],
) -> (PathBuf, String) {
    let mut sorted: Vec<_> = pairs.iter().collect();
    sorted.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aube-osv-negative-v1\0");
    hasher.update(bloom_snapshot);
    for (name, version) in sorted {
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
        hasher.update(version.as_bytes());
        hasher.update(&[0]);
    }
    let key = hasher.finalize().to_hex().to_string();
    // Fixed 256-file upper bound. A collision in this first-byte slot is a
    // cache miss because the file still carries the complete key.
    let path = cache_dir
        .join("osv-bloom/negative-v1")
        .join(format!("{}.txt", &key[..2]));
    (path, key)
}

fn osv_negative_cache_is_fresh(path: &Path, key: &str, now_ms: u64) -> bool {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut words = contents.split_whitespace();
    let Some(cached_key) = words.next() else {
        return false;
    };
    let Some(checked_at) = words.next().and_then(|word| word.parse::<u64>().ok()) else {
        return false;
    };
    cached_key == key
        && words.next().is_none()
        && now_ms
            .checked_sub(checked_at)
            .is_some_and(|age| age < OSV_NEGATIVE_CACHE_MS)
}

/// A registry package the resolver picked, as `(registry name, version)`,
/// sent to the bloom prefetch so OSV can clear it while resolution goes on.
pub type ResolvedOsvPair = (String, String);

/// The pairs OSV answered clean while the resolver ran, each with when its
/// query was sent. The gate trusts an answer only while it is younger than
/// [`OSV_NEGATIVE_CACHE_MS`], the budget the negative cache already uses.
type EarlyCleared = std::collections::HashMap<ResolvedOsvPair, std::time::Instant>;

/// How many resolved pairs the channel to the bloom prefetch holds. A
/// pair that does not fit is not sent and is left to the gate.
pub const RESOLVED_OSV_PAIR_BUFFER: usize = 4096;

/// Most early OSV queries out at once while the resolver runs. Hits that
/// arrive while this many are out wait and go out together.
const EARLY_OSV_QUERIES_IN_FLIGHT: usize = 4;

/// How long an early OSV query may go unanswered before the same question
/// goes out again in a second request. OSV answers most small batches in
/// 100–200ms, but about one request in ten takes 0.5s or more (up to 6s
/// measured) while requests sent alongside it come back at the usual
/// speed, so asking twice cuts that tail. Whichever answer arrives first
/// is used.
const EARLY_OSV_HEDGE_AFTER: Duration = Duration::from_millis(250);

/// What the bloom prefetch hands the fresh-resolution gate: the refreshed
/// filter, and the pairs OSV already answered clean while the resolver ran.
type BloomPrefetchOutput = (
    Result<OsvBloomClient, aube_registry::osv_bloom_client::BloomError>,
    EarlyCleared,
);

struct BloomPrefetch {
    handle: tokio::task::JoinHandle<BloomPrefetchOutput>,
    /// Tells the task that resolution is over, so it stops waiting for
    /// more pairs and only finishes the queries it has sent.
    resolved: Arc<tokio::sync::Notify>,
}

/// The bloom refresh started by [`prefetch_fresh_resolution_osv_bloom`],
/// taken by the first fresh-resolution gate that needs it.
static FRESH_BLOOM_PREFETCH: std::sync::Mutex<Option<BloomPrefetch>> = std::sync::Mutex::new(None);

/// Start refreshing the OSV bloom filter while the resolver runs, when a
/// fresh resolve would be gated through it. The filter does not depend on
/// the graph, so on a cold cache its download (and on a warm one its
/// load and SHA-256 check) overlaps resolution instead of following it.
/// [`run_fresh_resolution_osv_gate`] awaits the result. Hold the returned
/// guard until the install's OSV routing has run: when the install ends
/// without the gate taking the task (no new picks, an error, a
/// cancellation), dropping the guard aborts it, so the download never
/// outlives the install in an embedder's long-lived runtime. An
/// `--offline` install starts nothing: a request already sent cannot be
/// taken back, and the install may never reach the gate.
///
/// With `check_while_resolving`, the guard also carries a sender (see
/// [`BloomPrefetchGuard::take_resolved_sender`]) for the packages the
/// resolver picks. The task probes each against the filter and asks OSV
/// about the ones the filter flags while resolution is still running,
/// so the gate's live query, which otherwise starts only once the graph
/// is complete, usually has nothing left to ask. Pass it only when every
/// public pick of the resolve is checked anyway (an install with no
/// prior lockfile), so the early queries cover nothing the gate would
/// have skipped.
pub fn prefetch_fresh_resolution_osv_bloom(
    cwd: &Path,
    network_mode: aube_registry::NetworkMode,
    explicit: bool,
    policy: AdvisoryCheck,
    every_install: bool,
    check_while_resolving: bool,
) -> Option<BloomPrefetchGuard> {
    if network_mode == aube_registry::NetworkMode::Offline
        || fresh_osv_route(true, explicit, policy, every_install) != Some(FreshOsvRoute::Bloom)
    {
        return None;
    }
    let cache_dir = aube_store::dirs::cache_dir()?;
    let resolved = Arc::new(tokio::sync::Notify::new());
    let (resolved_tx, early) = if check_while_resolving {
        let (tx, rx) = tokio::sync::mpsc::channel(RESOLVED_OSV_PAIR_BUFFER);
        // The spawned task does not inherit an embedder's scoped env, so
        // capture it here for the config load the task runs.
        let env = aube_util::env::scoped();
        (
            Some(tx),
            Some((rx, cwd.to_path_buf(), env, Arc::clone(&resolved))),
        )
    } else {
        (None, None)
    };
    let handle = tokio::spawn(async move {
        // Reading `.npmrc` files is blocking IO, so it runs off the async
        // workers, alongside the bloom refresh.
        let early = early.map(|(rx, cwd, env, resolved)| {
            let npm_config = tokio::task::spawn_blocking(move || match env {
                Some(env) => {
                    aube_util::env::sync_scope(env, || aube_registry::config::NpmConfig::load(&cwd))
                }
                None => aube_registry::config::NpmConfig::load(&cwd),
            });
            (rx, npm_config, resolved)
        });
        let bloom = refresh_osv_bloom(&cache_dir).await;
        let cleared = match (&bloom, early) {
            (Ok(filter), Some((rx, npm_config, resolved))) => match npm_config.await {
                Ok(npm_config) => clear_resolved_pairs(rx, &resolved, filter, &npm_config).await,
                Err(_) => EarlyCleared::new(),
            },
            _ => EarlyCleared::new(),
        };
        (bloom, cleared)
    });
    let guard = BloomPrefetchGuard {
        abort: handle.abort_handle(),
        resolved_tx,
    };
    if let Some(previous) = FRESH_BLOOM_PREFETCH
        .lock()
        .expect("bloom prefetch mutex poisoned")
        .replace(BloomPrefetch { handle, resolved })
    {
        previous.handle.abort();
    }
    Some(guard)
}

/// Probe the pairs the resolver sends against `filter` and ask OSV about
/// the hits while the resolver keeps going. Returns the pairs OSV
/// answered clean, with when each was asked. A pair whose query failed or
/// named an advisory is left out, so the gate asks about it again and
/// handles the answer as it always has.
async fn clear_resolved_pairs(
    rx: tokio::sync::mpsc::Receiver<ResolvedOsvPair>,
    resolved: &tokio::sync::Notify,
    filter: &OsvBloomClient,
    npm_config: &aube_registry::config::NpmConfig,
) -> EarlyCleared {
    let Ok(client) = build_probe_client() else {
        return EarlyCleared::new();
    };
    clear_pairs_while_resolving(
        rx,
        resolved,
        |pairs| {
            let public: Vec<_> = pairs
                .iter()
                .filter(|(name, _)| npm_config.is_public_npmjs(name))
                .cloned()
                .collect();
            filter
                .probe_lockfile_with_identity(&public)
                .map(|(hits, _)| hits)
                // A filter that cannot answer leaves the pairs to the gate.
                .unwrap_or_default()
        },
        move |pairs, candidate_seen: Arc<AtomicBool>| {
            let client = client.clone();
            async move {
                let _diag = aube_util::diag::Span::new(
                    aube_util::diag::Category::Registry,
                    "osv_early_check",
                )
                .with_meta_fn(|| format!(r#"{{"pairs":{}}}"#, pairs.len()));
                query_malicious_advisories_versioned(&client, &pairs, &candidate_seen)
                    .await
                    .ok()?
                    .confirm(&client)
                    .await
                    .ok()
                    .map(|scan| scan.clean_pairs)
            }
        },
    )
    .await
}

/// The scheduling half of [`clear_resolved_pairs`], with the bloom probe
/// and the OSV query passed in so tests can drive it.
///
/// Hits go out as soon as they arrive, up to
/// [`EARLY_OSV_QUERIES_IN_FLIGHT`] queries at a time while the resolver
/// runs; hits that arrive while that many are out wait for one to answer
/// and go out together, so a resolve that streams hundreds of hits sends
/// a few requests rather than hundreds. Once the resolver is done (its
/// sender dropped, or `resolved` notified), whatever is still waiting
/// goes out straight away. A query still unanswered after
/// [`EARLY_OSV_HEDGE_AFTER`] is asked again (see [`first_answer`]). Each
/// clean pair is stamped with when its first query was sent, which is as
/// old as OSV's answer can be.
async fn clear_pairs_while_resolving<P, Q, Fut>(
    mut rx: tokio::sync::mpsc::Receiver<ResolvedOsvPair>,
    resolved: &tokio::sync::Notify,
    mut probe: P,
    query: Q,
) -> EarlyCleared
where
    P: FnMut(&[ResolvedOsvPair]) -> Vec<ResolvedOsvPair>,
    Q: Fn(Vec<ResolvedOsvPair>, Arc<AtomicBool>) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Option<Vec<ResolvedOsvPair>>> + Send + 'static,
{
    let mut seen = std::collections::HashSet::new();
    let mut waiting: Vec<ResolvedOsvPair> = Vec::new();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut cleared = EarlyCleared::new();
    let mut received = Vec::new();
    let mut resolving = true;
    loop {
        if !waiting.is_empty() && (in_flight.len() < EARLY_OSV_QUERIES_IN_FLIGHT || !resolving) {
            let sent = std::time::Instant::now();
            let answer = first_answer(
                query.clone(),
                std::mem::take(&mut waiting),
                EARLY_OSV_HEDGE_AFTER,
            );
            in_flight.spawn(async move { answer.await.map(|clean| (sent, clean)) });
        }
        if !resolving && in_flight.is_empty() {
            return cleared;
        }
        tokio::select! {
            count = rx.recv_many(&mut received, 1024), if resolving => {
                if count == 0 {
                    resolving = false;
                } else {
                    received.retain(|pair| seen.insert(pair.clone()));
                    waiting.extend(probe(&received));
                    received.clear();
                }
            }
            () = resolved.notified(), if resolving => resolving = false,
            Some(answer) = in_flight.join_next(), if !in_flight.is_empty() => {
                if let Ok(Some((sent, clean))) = answer {
                    cleared.extend(clean.into_iter().map(|pair| (pair, sent)));
                }
            }
        }
    }
}

/// Ask `query` about `pairs`, and when it has not answered within
/// `hedge_after`, ask again in a second request and take whichever answer
/// comes first. A failed answer (`None`) waits for the other request, so
/// the result fails only when both do. A query that fails before
/// `hedge_after` is not asked again: the gate asks about its pairs, as it
/// does for any failed early query.
///
/// Each request gets a flag that `query` sets once OSV names a `MAL-*`
/// advisory on any page of its answer. Once either request has seen one,
/// a clean answer can no longer outrun it: both answers are waited for,
/// and only the pairs both answers cleared are cleared. A request that saw
/// an advisory and then failed clears nothing, so the gate asks about the
/// whole batch again.
async fn first_answer<Q, Fut>(
    query: Q,
    pairs: Vec<ResolvedOsvPair>,
    hedge_after: Duration,
) -> Option<Vec<ResolvedOsvPair>>
where
    Q: Fn(Vec<ResolvedOsvPair>, Arc<AtomicBool>) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<ResolvedOsvPair>>>,
{
    let first_seen = Arc::new(AtomicBool::new(false));
    let mut first = std::pin::pin!(query(pairs.clone(), Arc::clone(&first_seen)));
    tokio::select! {
        answer = first.as_mut() => return answer,
        () = tokio::time::sleep(hedge_after) => {}
    }
    let second_seen = Arc::new(AtomicBool::new(false));
    let mut second = std::pin::pin!(query(pairs, Arc::clone(&second_seen)));
    let (done, first_done) = tokio::select! {
        answer = first.as_mut() => (answer, true),
        answer = second.as_mut() => (answer, false),
    };
    let (done_seen, other_seen) = if first_done {
        (&first_seen, &second_seen)
    } else {
        (&second_seen, &first_seen)
    };
    // The other request has seen nothing, so dropping it unanswered is
    // the same as never having sent it.
    if done.is_some() && !other_seen.load(Ordering::Acquire) {
        return done;
    }
    let other = if first_done {
        second.await
    } else {
        first.await
    };
    let mut cleared: Option<Vec<ResolvedOsvPair>> = None;
    for (answer, seen) in [(done, done_seen), (other, other_seen)] {
        match answer {
            None if seen.load(Ordering::Acquire) => return None,
            None => {}
            Some(clean) => {
                cleared = Some(match cleared {
                    None => clean,
                    Some(earlier) => {
                        let clean: std::collections::HashSet<_> = clean.into_iter().collect();
                        earlier
                            .into_iter()
                            .filter(|pair| clean.contains(pair))
                            .collect()
                    }
                });
            }
        }
    }
    cleared
}

/// Aborts the prefetch it was returned for. A gate that took the task may
/// still be awaiting it when the install is cancelled; dropping that
/// `JoinHandle` would only detach the task, so the guard keeps its own
/// abort handle. Aborting a finished task does nothing.
#[must_use = "dropping the guard aborts the prefetch"]
pub struct BloomPrefetchGuard {
    abort: tokio::task::AbortHandle,
    resolved_tx: Option<tokio::sync::mpsc::Sender<ResolvedOsvPair>>,
}

impl BloomPrefetchGuard {
    /// The sender for the resolver's picks, when the prefetch was started
    /// with `check_while_resolving`. Send each registry package as the
    /// resolver yields it with `try_send`, skipping `file:`/`link:`
    /// packages, and drop the sender when resolution ends. A pair the
    /// full channel refuses is simply checked by the gate.
    pub fn take_resolved_sender(&mut self) -> Option<tokio::sync::mpsc::Sender<ResolvedOsvPair>> {
        self.resolved_tx.take()
    }
}

impl Drop for BloomPrefetchGuard {
    fn drop(&mut self) {
        self.abort.abort();
        // A later install may have replaced the slot with its own task;
        // only this guard's task is removed from it.
        if let Ok(mut slot) = FRESH_BLOOM_PREFETCH.lock()
            && slot
                .as_ref()
                .is_some_and(|prefetch| prefetch.handle.id() == self.abort.id())
        {
            slot.take();
        }
    }
}

/// Drop the bloom hits OSV already answered clean while the resolver ran.
/// An answer asked longer ago than the negative cache's budget is asked
/// again, so a long resolve cannot carry a stale verdict past the gate.
fn drop_recently_cleared(
    hits: &mut Vec<ResolvedOsvPair>,
    cleared: &EarlyCleared,
    now: std::time::Instant,
) {
    let budget = Duration::from_millis(OSV_NEGATIVE_CACHE_MS);
    hits.retain(|pair| {
        !cleared
            .get(pair)
            .is_some_and(|asked| now.saturating_duration_since(*asked) < budget)
    });
}

async fn refresh_osv_bloom(
    cache_dir: &Path,
) -> Result<OsvBloomClient, aube_registry::osv_bloom_client::BloomError> {
    let bloom = OsvBloomClient::open(cache_dir);
    let http = OsvBloomClient::build_client()?;
    bloom.refresh_if_stale_default(&http).await?;
    Ok(bloom)
}

/// Explicit add/update/dlx checks keep the live gate; bulk ordinary fresh installs
/// can use a recent, validated bloom to avoid querying unaffected packages.
async fn run_fresh_resolution_osv_gate(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
) -> miette::Result<()> {
    let pairs = transitive_registry_pairs(cwd, graph);
    let cache_dir = aube_store::dirs::cache_dir();
    let probe = async {
        let cache_dir = cache_dir.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "OSV bloom cache directory unavailable",
            )
        })?;
        let prefetch = FRESH_BLOOM_PREFETCH
            .lock()
            .expect("bloom prefetch mutex poisoned")
            .take();
        let mut cleared = EarlyCleared::new();
        let bloom = match prefetch {
            // The prefetch started before resolution, so a long resolve can
            // carry its filter past the freshness budget. Refresh again then,
            // so the probe sees a filter no older than an unprefetched one.
            Some(prefetch) => {
                prefetch.resolved.notify_one();
                match prefetch.handle.await {
                    Ok((Ok(bloom), clean)) if bloom.is_fresh_default() => {
                        cleared = clean;
                        bloom
                    }
                    Ok((Ok(_), clean)) => {
                        cleared = clean;
                        refresh_osv_bloom(cache_dir).await?
                    }
                    Ok((Err(err), _)) => return Err(err),
                    // The prefetch panicked or was cancelled; refresh here.
                    Err(_) => refresh_osv_bloom(cache_dir).await?,
                }
            }
            None => refresh_osv_bloom(cache_dir).await?,
        };
        let (mut hits, identity) = bloom.probe_lockfile_with_identity(&pairs)?;
        drop_recently_cleared(&mut hits, &cleared, std::time::Instant::now());
        Ok((hits, identity))
    };
    run_fresh_resolution_osv_gate_with(
        &pairs,
        cache_dir.as_deref(),
        probe,
        |queries, cache| async move {
            run_versioned_osv_gate(
                &queries,
                AdvisoryCheck::On,
                cache
                    .as_ref()
                    .map(|(path, key)| (path.as_path(), key.as_str())),
            )
            .await
        },
    )
    .await
}

async fn run_fresh_resolution_osv_gate_with<Fut>(
    pairs: &[(String, String)],
    cache_dir: Option<&Path>,
    probe: impl std::future::Future<
        Output = Result<
            aube_registry::osv_bloom_client::BloomProbe,
            aube_registry::osv_bloom_client::BloomError,
        >,
    >,
    live_check: impl FnOnce(Vec<(String, String)>, Option<(PathBuf, String)>) -> Fut,
) -> miette::Result<()>
where
    Fut: std::future::Future<Output = miette::Result<()>>,
{
    let (queries, bloom_identity) = fresh_osv_queries(pairs, probe).await;
    // A failed Bloom refresh falls back to live validation without using a
    // cached answer. Key by the exact filter used for the probe so a
    // concurrent process refreshing the on-disk files cannot change it.
    let negative_cache = if !queries.is_empty() {
        cache_dir
            .zip(bloom_identity)
            .map(|(dir, identity)| osv_negative_cache_key(dir, &identity, &queries))
    } else {
        None
    };
    if let Some((path, key)) = &negative_cache
        && let Some(now_ms) = unix_time_ms()
        && osv_negative_cache_is_fresh(path, key, now_ms)
    {
        return Ok(());
    }
    live_check(queries, negative_cache).await
}

async fn fresh_osv_queries(
    pairs: &[(String, String)],
    probe: impl std::future::Future<
        Output = Result<
            aube_registry::osv_bloom_client::BloomProbe,
            aube_registry::osv_bloom_client::BloomError,
        >,
    >,
) -> (Vec<(String, String)>, Option<[u8; 32]>) {
    // For a handful of packages, prefer the freshest answer without depending
    // on a locally cached filter. The probe future is lazy and never polled.
    if pairs.len() <= 10 {
        return (pairs.to_vec(), None);
    }
    let _diag =
        aube_util::diag::Span::new(aube_util::diag::Category::Registry, "osv_bloom_prefilter");
    match probe.await {
        Ok((hits, identity)) => (hits, Some(identity)),
        Err(error) => {
            tracing::debug!(%error, "OSV bloom unavailable; checking the full graph live");
            (pairs.to_vec(), None)
        }
    }
}

async fn run_versioned_osv_gate(
    pairs: &[(String, String)],
    policy: AdvisoryCheck,
    negative_cache: Option<(&Path, &str)>,
) -> miette::Result<()> {
    if pairs.is_empty() {
        return Ok(());
    }
    let _diag = aube_util::diag::Span::new(aube_util::diag::Category::Registry, "osv_live_check");
    let client = match aube_registry::supply_chain::build_probe_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "supply-chain probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "supply-chain probe client could not be initialised and `advisoryCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    let result = fetch_malicious_advisories_versioned(&client, pairs).await;
    let confirmed_clean = matches!(&result, Ok(hits) if hits.is_empty());
    handle_osv_result(
        result,
        policy,
        "refusing to install malicious package(s):",
        "advisoryCheck",
    )?;
    if confirmed_clean
        && let Some((path, key)) = negative_cache
        && let Some(now_ms) = unix_time_ms()
    {
        let value = format!("{key} {now_ms}\n");
        if let Err(error) = aube_util::fs_atomic::atomic_write(path, value.as_bytes()) {
            tracing::debug!(%error, "could not cache clean OSV confirmation");
        }
    }
    Ok(())
}

/// Mirror-backed transitive OSV `MAL-*` check for plain reinstalls.
///
/// Counterpart to [`run_transitive_osv_gate`]. Fires when none of
/// the fresh-resolution triggers apply (no `aube add` / `aube
/// update`, no `advisoryCheckEveryInstall`, no lockfile drift) — so
/// the live-API gate is dormant and the mirror picks up the slack
/// against the post-resolve graph without an `api.osv.dev`
/// round-trip on every reinstall. Off by default.
///
/// Policy mapping (mirrors the live-API gate's shape so CI configs
/// that have `advisoryCheck = required` can mirror that bit onto
/// `advisoryCheckOnInstall = required` without surprise):
/// - `Off` → no-op.
/// - `On` → mirror refresh failures degrade to `WARN_AUBE_OSV_MIRROR_REFRESH_FAILED`
///   and a `tracing::warn!`; install continues against the prior
///   (possibly empty) on-disk index.
/// - `Required` → mirror refresh failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`,
///   same as the live-API gate.
pub async fn run_transitive_osv_gate_via_mirror(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: AdvisoryCheckOnInstall,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheckOnInstall::Off) {
        return Ok(());
    }
    let pairs = transitive_registry_pairs(cwd, graph);
    if pairs.is_empty() {
        return Ok(());
    }
    let Some(cache_dir) = aube_store::dirs::cache_dir() else {
        // `$HOME` (or platform equivalent) is unset, so we can't
        // open the mirror. Same policy split as a refresh failure
        // — `Required` is a hard stop, `On` is a warning.
        tracing::warn!(
            code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
            "OSV mirror cache dir unavailable (HOME/XDG_CACHE_HOME unset); skipping install-time advisory check"
        );
        if matches!(policy, AdvisoryCheckOnInstall::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV mirror cache dir unavailable and `advisoryCheckOnInstall = required` is set"
            ));
        }
        return Ok(());
    };
    let mirror = OsvMirror::open(&cache_dir);
    let client = match OsvMirror::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
                "OSV mirror probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryCheckOnInstall::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV mirror probe client could not be initialised and `advisoryCheckOnInstall = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if let Err(e) = mirror.refresh_if_stale_default(&client).await {
        tracing::warn!(
            code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
            "OSV mirror refresh failed: {e}"
        );
        if matches!(policy, AdvisoryCheckOnInstall::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV mirror refresh failed and `advisoryCheckOnInstall = required` is set: {e}"
            ));
        }
        // Fall through under `On`: `refresh_if_stale` already
        // seeded the in-memory cache with whatever the on-disk
        // index held going in, so `lookup_advisories` below
        // checks against the previously cached data. When the
        // mirror has never been synced successfully the prior
        // data is empty and lookup is a no-op — the warning is
        // the only user-visible signal in that case.
    }
    let hits = match mirror.lookup_advisories_versioned(&pairs) {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
                "OSV mirror lookup failed: {e}"
            );
            if matches!(policy, AdvisoryCheckOnInstall::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV mirror lookup failed and `advisoryCheckOnInstall = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if hits.is_empty() {
        return Ok(());
    }
    Err(miette!(
        code = ERR_AUBE_MALICIOUS_PACKAGE,
        "{}",
        format_malicious_message(
            "refusing to install malicious package(s):",
            &hits,
            "Set `advisoryCheckOnInstall = off` to bypass (not recommended).",
        ),
    ))
}

/// Bloom-prefilter transitive OSV `MAL-*` check for lockfile-driven
/// installs. Probes each `(registry_name, semver-major)` against the
/// upstream-published bloom (sub-MB, regenerated every 10 minutes
/// by `endevco/osv-bloom`); only bloom hits escalate to the live
/// OSV API for exact-version confirmation. Cheap enough on the wire
/// that a future PR can flip the default to `on` once we've watched
/// the FPR in real installs.
///
/// Policy mapping mirrors the live-API gate so settings can be
/// composed sensibly:
/// - `Off` → no-op.
/// - `On` → bloom refresh / live-API failures degrade to
///   `WARN_AUBE_OSV_BLOOM_REFRESH_FAILED` or
///   `WARN_AUBE_ADVISORY_CHECK_FAILED` and install proceeds.
/// - `Required` → refresh / live-API failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Confirmed hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`,
///   identical to every other OSV gate.
pub async fn run_transitive_osv_gate_via_bloom(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: AdvisoryBloomCheck,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryBloomCheck::Off) {
        return Ok(());
    }
    let pkgs = transitive_registry_pairs(cwd, graph);
    if pkgs.is_empty() {
        return Ok(());
    }
    let Some(cache_dir) = aube_store::dirs::cache_dir() else {
        tracing::warn!(
            code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
            "OSV bloom cache dir unavailable (HOME/XDG_CACHE_HOME unset); skipping bloom check"
        );
        if matches!(policy, AdvisoryBloomCheck::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV bloom cache dir unavailable and `advisoryBloomCheck = required` is set"
            ));
        }
        return Ok(());
    };
    let bloom_client = OsvBloomClient::open(&cache_dir);
    let http = match OsvBloomClient::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
                "OSV bloom probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV bloom probe client could not be initialised and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if let Err(e) = bloom_client.refresh_if_stale_default(&http).await {
        tracing::warn!(
            code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
            "OSV bloom refresh failed: {e}"
        );
        if matches!(policy, AdvisoryBloomCheck::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV bloom refresh failed and `advisoryBloomCheck = required` is set: {e}"
            ));
        }
        return Ok(());
    }
    let bloom_hits = match bloom_client.probe_lockfile(&pkgs) {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
                "OSV bloom probe failed: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV bloom probe failed and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if bloom_hits.is_empty() {
        return Ok(());
    }
    // Escalate to the live OSV API for exact-version confirmation.
    // The bloom is a prefilter: a hit is a *probable* malicious
    // package, not a confirmed one. False positives turn into one
    // extra `/querybatch` request per FP, which the existing
    // chunking in `fetch_malicious_advisories` already handles.
    let live_policy = match policy {
        AdvisoryBloomCheck::Required => AdvisoryCheck::Required,
        _ => AdvisoryCheck::On,
    };
    let live_client = match aube_registry::supply_chain::build_probe_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "live-OSV probe client init failed during bloom escalation: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "live-OSV probe client could not be initialised and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    // Escalate through the versioned gate: the bloom probe returns
    // the `(name, version)` pairs that *might* be malicious; the
    // live API confirms or clears each pair against its exact
    // pinned version. Name-only escalation here would collapse a
    // version-specific compromise (e.g. `ansi-regex@6.2.1`) into a
    // permanent name-level block of every release. The bloom path's
    // `On`/`Required` policy is `advisoryBloomCheck`, not
    // `advisoryCheck` — `osv_gate_versioned_with_bypass` threads
    // that setting name through to the `ERR_AUBE_MALICIOUS_PACKAGE`
    // footer and the required-failure message.
    osv_gate_versioned_with_bypass(
        &live_client,
        &bloom_hits,
        live_policy,
        "refusing to install malicious package(s):",
        "advisoryBloomCheck",
    )
    .await
}

/// True when the resolved graph contains at least one
/// `(registry_name, version)` pair the pre-existing lockfile
/// didn't already pin — meaning the resolver did fresh work and
/// the result deserves the fresh-resolution OSV gate rather than the
/// lockfile-driven fallback. A missing pre-existing lockfile
/// (`None`) is treated as drift by definition: nothing on disk
/// vouched for what just got resolved.
///
/// Filtered to public-npmjs registry names so private / workspace
/// / git / file deps don't get classified as "new" just because
/// they aren't in a public-npmjs comparison set.
pub fn lockfile_has_new_picks(
    cwd: &std::path::Path,
    prior: Option<&aube_lockfile::LockfileGraph>,
    resolved: &aube_lockfile::LockfileGraph,
) -> bool {
    use std::collections::HashSet;
    let npm_config = aube_registry::config::NpmConfig::load(cwd);
    // Both the prior-pairs set and the resolved walk filter by
    // `local_source.is_none()` + `is_public_npmjs`. Building the
    // prior set as empty when `prior` is `None` means a
    // workspace-only project (all `link:` / `file:` / workspace
    // deps, no public npm) doesn't get classified as drift just
    // because there's no lockfile — the resolved walk also drops
    // those entries, so no fresh pair survives and the function
    // returns `false`. Public-npmjs entries against `None` prior
    // are real fresh picks and surface correctly.
    let prior_pairs: HashSet<(&str, &str)> = prior
        .map(|g| {
            g.packages
                .values()
                .filter(|p| p.local_source.is_none())
                .map(|p| (p.registry_name(), p.version.as_str()))
                .collect()
        })
        .unwrap_or_default();
    resolved
        .packages
        .values()
        .filter(|p| p.local_source.is_none())
        .filter(|p| npm_config.is_public_npmjs(p.registry_name()))
        .any(|p| !prior_pairs.contains(&(p.registry_name(), p.version.as_str())))
}

/// Distinct public-npmjs `(registry_name, version)` pairs in
/// `graph`, filtered to match the CLI-name gate's
/// `registry_bound_inputs_for_supply_chain` shape so a scoped
/// registry override (`@myorg:registry=...`) or a swapped default
/// registry doesn't ship internal package names to OSV. Workspace /
/// `link:` / `file:` entries drop out via
/// `LockedPackage::local_source.is_none()`. Sorted + deduped so
/// aliased entries (`{"my-alias": "npm:lodash@^4"}`) collapse onto
/// their real registry name.
///
/// Pairs (not just names) because the post-resolve OSV check
/// needs to ask "is *this specific version* malicious?" — a
/// name-only query collapses version-specific compromises (e.g.
/// the Sep 2025 `ansi-regex@6.2.1` worm) into a permanent
/// name-level block of every published release.
fn transitive_registry_pairs(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
) -> Vec<(String, String)> {
    let npm_config = aube_registry::config::NpmConfig::load(cwd);
    let mut pairs: Vec<(String, String)> = graph
        .packages
        .values()
        .filter(|pkg| pkg.local_source.is_none())
        .filter(|pkg| npm_config.is_public_npmjs(pkg.registry_name()))
        .map(|pkg| (pkg.registry_name().to_string(), pkg.version.clone()))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

/// Parse `allowedUnpopularPackages` entries into compiled
/// `glob::Pattern`s. Invalid entries are logged and dropped — we'd
/// rather miss an exemption (and prompt the user) than fail the
/// whole `aube add` over a typo in a user-defined glob.
fn compile_allowed_unpopular(raw: &[String]) -> Vec<glob::Pattern> {
    raw.iter()
        .filter_map(|p| match glob::Pattern::new(p) {
            Ok(pat) => Some(pat),
            Err(e) => {
                tracing::warn!("ignoring malformed allowedUnpopularPackages entry `{p}`: {e}");
                None
            }
        })
        .collect()
}

fn download_names_to_gate(names: &[String], allowed_unpopular_globs: &[String]) -> Vec<String> {
    let patterns = compile_allowed_unpopular(allowed_unpopular_globs);
    names
        .iter()
        .filter(|name| !patterns.iter().any(|pattern| pattern.matches(name)))
        .cloned()
        .collect()
}

/// Versioned-OSV gate with an overridable bypass-setting name.
/// Used by the bloom-prefilter escalation path so the
/// `ERR_AUBE_MALICIOUS_PACKAGE` footer and
/// `ERR_AUBE_ADVISORY_CHECK_FAILED` message point the user at
/// `advisoryBloomCheck` — the setting that actually controls that
/// install gate — rather than `advisoryCheck`, which doesn't.
async fn osv_gate_versioned_with_bypass(
    client: &reqwest::Client,
    pairs: &[(String, String)],
    policy: AdvisoryCheck,
    refusal_header: &str,
    bypass_setting: &str,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheck::Off) {
        return Ok(());
    }
    handle_osv_result(
        fetch_malicious_advisories_versioned(client, pairs).await,
        policy,
        refusal_header,
        bypass_setting,
    )
}

fn handle_osv_result(
    result: Result<Vec<MaliciousAdvisory>, aube_registry::supply_chain::SupplyChainError>,
    policy: AdvisoryCheck,
    refusal_header: &str,
    bypass_setting: &str,
) -> miette::Result<()> {
    match result {
        Ok(hits) if hits.is_empty() => Ok(()),
        Ok(hits) => Err(miette!(
            code = ERR_AUBE_MALICIOUS_PACKAGE,
            "{}",
            format_malicious_message(
                refusal_header,
                &hits,
                &format!("Set `{bypass_setting} = off` to bypass (not recommended)."),
            ),
        )),
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "OSV advisory check failed: {e}"
            );
            // `AdvisoryCheck::Off` short-circuits at the top of the
            // caller and never reaches this branch — only the
            // `On` / `Required` split needs handling here.
            if matches!(policy, AdvisoryCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV advisory check failed and `{bypass_setting} = required` is set: {e}"
                ));
            }
            Ok(())
        }
    }
}

/// Format the user-facing refusal message. Versioned hits surface
/// as `name@version (MAL-…)`; name-only hits (the pre-resolve `aube
/// add` gate) surface as `name (MAL-…)` since no version was
/// queried.
fn format_malicious_message(header: &str, hits: &[MaliciousAdvisory], footer: &str) -> String {
    let mut lines = vec![header.to_string()];
    for hit in hits {
        let display_name = match &hit.version {
            Some(v) => format!("{}@{}", hit.package, v),
            None => hit.package.clone(),
        };
        lines.push(format!(
            "  - {} ({}: {})",
            display_name,
            hit.advisory_id,
            advisory_url(&hit.advisory_id),
        ));
    }
    lines.push(String::new());
    lines.push(footer.to_string());
    lines.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageNameSuggestion {
    name: String,
    rank: usize,
    distance: u8,
}

async fn similar_name_gate(names: &[String], prompt: &LowDownloadPrompt) -> miette::Result<()> {
    let corpus = aube_resolver::popular_package_names();
    for name in names {
        let Some(suggestion) = find_similar_package_name(name, corpus) else {
            continue;
        };
        tracing::warn!(
            code = WARN_AUBE_SIMILAR_PACKAGE_NAME,
            "{name} resembles {} (popularity rank #{}, edit distance {})",
            suggestion.name,
            suggestion.rank,
            suggestion.distance
        );
        if !confirm_similar_package(prompt, name, &suggestion).await? {
            return Err(miette!(
                code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
                "{}",
                user_declined_to_add(name)
            ));
        }
    }
    Ok(())
}

fn find_similar_package_name(name: &str, corpus: &str) -> Option<PackageNameSuggestion> {
    let mut best: Option<PackageNameSuggestion> = None;
    for (index, candidate) in corpus.lines().enumerate() {
        if name == candidate {
            // A name in the popularity corpus is established in its own
            // right. Do not flag it because it also resembles a lower-ranked
            // package (for example, esbuild -> msbuild or @types/node ->
            // @types/code).
            return None;
        }
        let Some((requested_part, candidate_part)) = comparable_name_parts(name, candidate) else {
            continue;
        };
        let threshold = if requested_part.len().max(candidate_part.len()) >= 5 {
            2
        } else {
            1
        };
        let Some(distance) = bounded_damerau_levenshtein(requested_part, candidate_part, threshold)
        else {
            continue;
        };
        let suggestion = PackageNameSuggestion {
            name: candidate.to_string(),
            rank: index + 1,
            distance,
        };
        if best
            .as_ref()
            .is_none_or(|current| (distance, index) < (current.distance, current.rank - 1))
        {
            best = Some(suggestion);
        }
    }
    best
}

fn comparable_name_parts<'a>(requested: &'a str, candidate: &'a str) -> Option<(&'a str, &'a str)> {
    let requested_scoped = requested
        .strip_prefix('@')
        .and_then(|name| name.split_once('/'));
    let candidate_scoped = candidate
        .strip_prefix('@')
        .and_then(|name| name.split_once('/'));
    match (requested_scoped, candidate_scoped) {
        (None, None) => Some((requested, candidate)),
        (Some((requested_scope, requested_name)), Some((candidate_scope, candidate_name)))
            if requested_scope == candidate_scope =>
        {
            Some((requested_name, candidate_name))
        }
        (Some(_), Some(_)) => Some((requested, candidate)),
        _ => None,
    }
}

/// Optimal-string-alignment distance with an upper bound. npm package
/// names are ASCII and capped at 214 characters, so fixed rows avoid
/// allocating while scanning the embedded popularity corpus.
fn bounded_damerau_levenshtein(left: &str, right: &str, limit: u8) -> Option<u8> {
    const MAX_NAME_LEN: usize = 214;
    if !left.is_ascii()
        || !right.is_ascii()
        || left.len() > MAX_NAME_LEN
        || right.len() > MAX_NAME_LEN
        || left.len().abs_diff(right.len()) > usize::from(limit)
    {
        return None;
    }
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut previous_previous = [0_u16; MAX_NAME_LEN + 1];
    let mut previous = [0_u16; MAX_NAME_LEN + 1];
    let mut current = [0_u16; MAX_NAME_LEN + 1];
    for (j, cell) in previous.iter_mut().take(right.len() + 1).enumerate() {
        *cell = j as u16;
    }
    for i in 1..=left.len() {
        current[0] = i as u16;
        let mut row_min = current[0];
        for j in 1..=right.len() {
            let substitution = previous[j - 1] + u16::from(left[i - 1] != right[j - 1]);
            current[j] = (previous[j] + 1).min(current[j - 1] + 1).min(substitution);
            if i > 1 && j > 1 && left[i - 1] == right[j - 2] && left[i - 2] == right[j - 1] {
                current[j] = current[j].min(previous_previous[j - 2] + 1);
            }
            row_min = row_min.min(current[j]);
        }
        if row_min > u16::from(limit) {
            return None;
        }
        previous_previous = previous;
        previous = current;
    }
    let distance = previous[right.len()];
    (distance <= u16::from(limit)).then_some(distance as u8)
}

async fn confirm_similar_package(
    prompt: &LowDownloadPrompt,
    name: &str,
    suggestion: &PackageNameSuggestion,
) -> miette::Result<bool> {
    let refusal = || {
        miette!(
            code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
            help = "pass --allow-low-downloads after verifying the package name",
            "refusing to add {name}: did you mean {} (top-100,000 rank #{}, edit distance {})?",
            suggestion.name,
            suggestion.rank,
            suggestion.distance
        )
    };
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_similar_package(name, suggestion)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => match control
            .confirm(
                crate::commands::install::InstallPrompt::SimilarPackageName {
                    package: name.to_string(),
                    suggested_package: suggestion.name.clone(),
                    popularity_rank: suggestion.rank,
                    edit_distance: suggestion.distance,
                },
            )
            .await
            .unwrap_or_else(|| Err(refusal()))?
        {
            crate::commands::install::InstallPromptDecision::Accept => Ok(true),
            crate::commands::install::InstallPromptDecision::Decline => Ok(false),
            crate::commands::install::InstallPromptDecision::Unavailable => Err(refusal()),
        },
    }
}

fn prompt_similar_package(name: &str, suggestion: &PackageNameSuggestion) -> miette::Result<bool> {
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "  ⚠ {name} resembles a popular package:").ok();
    writeln!(
        stderr,
        "    • did you mean {}? (top-100,000 rank #{}, edit distance {})",
        suggestion.name, suggestion.rank, suggestion.distance
    )
    .ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

async fn fetch_weekly_downloads(
    client: &reqwest::Client,
    names: &[String],
) -> std::collections::HashMap<
    String,
    Result<DownloadCount, aube_registry::supply_chain::SupplyChainError>,
> {
    let mut set: tokio::task::JoinSet<(String, Result<DownloadCount, _>)> =
        tokio::task::JoinSet::new();
    for name in names {
        let client = client.clone();
        let name = name.clone();
        set.spawn(async move {
            let result = fetch_weekly_downloads_with(&client, &name).await;
            (name, result)
        });
    }
    let mut by_name = std::collections::HashMap::with_capacity(names.len());
    while let Some(joined) = set.join_next().await {
        // `join_next` only errors on panic / cancellation — those are
        // bugs in this call site rather than expected probe failures,
        // so propagate via tracing and skip the slot. The OSV gate
        // is still the harder line.
        let (name, result) = match joined {
            Ok(pair) => pair,
            Err(e) => {
                tracing::debug!("downloads probe task join failed: {e}");
                continue;
            }
        };
        by_name.insert(name, result);
    }
    by_name
}

async fn downloads_gate(
    mut by_name: std::collections::HashMap<
        String,
        Result<DownloadCount, aube_registry::supply_chain::SupplyChainError>,
    >,
    names: &[String],
    threshold: u64,
    prompt: &LowDownloadPrompt,
) -> miette::Result<()> {
    // Walk `names`, not the map, so the warning / prompt sequence is
    // deterministic regardless of which probe returned first.
    for name in names {
        let Some(result) = by_name.remove(name) else {
            continue;
        };
        let count = match result {
            Ok(c) => c,
            Err(e) => {
                // Treat a downloads-API fetch error as "no signal" —
                // we'd rather let a sketchy install through than break
                // every add when api.npmjs.org has a hiccup.
                tracing::debug!("downloads probe failed for {name}: {e}");
                continue;
            }
        };
        let DownloadCount::Known(weekly) = count else {
            // Scoped packages, brand-new names with no published
            // history, or registry mirrors that don't proxy
            // `api.npmjs.org` all fall here. No signal → no gate.
            continue;
        };
        if weekly >= threshold {
            continue;
        }
        tracing::warn!(
            code = WARN_AUBE_LOW_DOWNLOAD_PACKAGE,
            "{name}: {weekly} weekly downloads (threshold: {threshold})"
        );
        if !confirm_low_download(prompt, name, weekly, threshold).await? {
            return Err(miette!(
                code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
                "{}",
                user_declined_to_add(name)
            ));
        }
    }
    Ok(())
}

async fn confirm_low_download(
    prompt: &LowDownloadPrompt,
    name: &str,
    weekly: u64,
    threshold: u64,
) -> miette::Result<bool> {
    let refusal = || {
        miette!(
            code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
            help = "pass --allow-low-downloads to bypass, or set `lowDownloadThreshold = 0`",
            "refusing to add {name}: only {weekly} weekly downloads (threshold: {threshold})"
        )
    };
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_continue(name, weekly, threshold)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => match control
            .confirm(
                crate::commands::install::InstallPrompt::LowDownloadPackage {
                    package: name.to_string(),
                    weekly_downloads: weekly,
                    threshold,
                },
            )
            .await
            .unwrap_or_else(|| Err(refusal()))?
        {
            crate::commands::install::InstallPromptDecision::Accept => Ok(true),
            crate::commands::install::InstallPromptDecision::Decline => Ok(false),
            crate::commands::install::InstallPromptDecision::Unavailable => Err(refusal()),
        },
    }
}

fn user_declined_to_add(name: &str) -> String {
    format!("user declined to add {name}")
}

fn prompt_continue(name: &str, weekly: u64, threshold: u64) -> miette::Result<bool> {
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "  ⚠ {name} looks suspicious:").ok();
    writeln!(
        stderr,
        "    • {weekly} downloads last week (threshold: {threshold})"
    )
    .ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

async fn confirm_new_package(
    prompt: &LowDownloadPrompt,
    name: &str,
    created: &str,
    minimum_age_minutes: u64,
) -> miette::Result<bool> {
    let refusal = || {
        miette!(
            code = ERR_AUBE_NEW_PACKAGE_NAME,
            help = "pass --allow-low-downloads to approve this new name explicitly",
            "refusing to add {name}: the package name was first published at {created}, within the configured `minimumPackageAge` of {minimum_age_minutes} minutes"
        )
    };
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_new_package(name, created, minimum_age_minutes)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => match control
            .confirm(crate::commands::install::InstallPrompt::NewPackageName {
                package: name.to_string(),
                created_at: created.to_string(),
                minimum_age_minutes,
            })
            .await
            .unwrap_or_else(|| Err(refusal()))?
        {
            crate::commands::install::InstallPromptDecision::Accept => Ok(true),
            crate::commands::install::InstallPromptDecision::Decline => Ok(false),
            crate::commands::install::InstallPromptDecision::Unavailable => Err(refusal()),
        },
    }
}

fn prompt_new_package(name: &str, created: &str, minimum_age_minutes: u64) -> miette::Result<bool> {
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr, "  ⚠ {name} is a newly registered package name:").ok();
    writeln!(stderr, "    • first published {created}").ok();
    writeln!(stderr, "    • minimum age: {minimum_age_minutes} minutes").ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_NEW_PACKAGE_NAME,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// A future started ahead of when its answer is needed. While one gate
/// waits on its own probe (or prompt), the probes behind it keep being
/// polled, so their requests stay in flight instead of idling until their
/// turn.
struct Probe<F: Future> {
    state: ProbeState<F>,
}

enum ProbeState<F: Future> {
    Running(Pin<Box<F>>),
    Done(F::Output),
    Taken,
}

/// The part of a [`Probe`] that [`Probe::settle`] polls in the background,
/// without knowing its output type.
trait Advance {
    fn advance(&mut self, cx: &mut Context<'_>);
}

impl<F: Future> Advance for Probe<F> {
    fn advance(&mut self, cx: &mut Context<'_>) {
        if let ProbeState::Running(fut) = &mut self.state
            && let Poll::Ready(out) = fut.as_mut().poll(cx)
        {
            self.state = ProbeState::Done(out);
        }
    }
}

impl<F: Future> Probe<F> {
    fn new(fut: F) -> Self {
        Self {
            state: ProbeState::Running(Box::pin(fut)),
        }
    }

    /// Wait for this probe's output while polling `others`, so they keep
    /// making progress until their own turn.
    async fn settle(mut self, others: &mut [&mut (dyn Advance + Send)]) -> F::Output {
        std::future::poll_fn(|cx| {
            for other in others.iter_mut() {
                other.advance(cx);
            }
            self.advance(cx);
            match std::mem::replace(&mut self.state, ProbeState::Taken) {
                ProbeState::Done(out) => Poll::Ready(out),
                running => {
                    self.state = running;
                    Poll::Pending
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::install::{
        InstallControl, InstallPrompt, InstallPromptDecision, InstallPromptDecisionFuture,
        InstallPromptDecisionHandler, InstallPromptFuture, InstallPromptHandler,
    };
    use std::sync::{Arc, Mutex};

    async fn wait_finished(handle: &tokio::task::AbortHandle) -> bool {
        for _ in 0..100 {
            if handle.is_finished() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        handle.is_finished()
    }

    fn test_guard(abort: tokio::task::AbortHandle) -> BloomPrefetchGuard {
        BloomPrefetchGuard {
            abort,
            resolved_tx: None,
        }
    }

    fn pair(name: &str, version: &str) -> ResolvedOsvPair {
        (name.to_string(), version.to_string())
    }

    #[tokio::test]
    async fn resolved_pairs_are_cleared_while_the_resolver_runs() {
        let (tx, rx) = tokio::sync::mpsc::channel(RESOLVED_OSV_PAIR_BUFFER);
        let resolved = tokio::sync::Notify::new();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);
        // The bloom flags everything but `safe`; OSV names `evil` and
        // fails the query that holds `flaky`.
        let probe = |pairs: &[ResolvedOsvPair]| {
            pairs
                .iter()
                .filter(|(name, _)| name != "safe")
                .cloned()
                .collect()
        };
        let query = move |pairs: Vec<ResolvedOsvPair>, _: Arc<AtomicBool>| {
            recorded.lock().unwrap().push(pairs.clone());
            async move {
                if pairs.iter().any(|(name, _)| name == "flaky") {
                    return None;
                }
                Some(
                    pairs
                        .into_iter()
                        .filter(|(name, _)| name != "evil")
                        .collect(),
                )
            }
        };
        tx.try_send(pair("a", "1.0.0")).unwrap();
        tx.try_send(pair("safe", "1.0.0")).unwrap();
        tx.try_send(pair("evil", "1.0.0")).unwrap();
        // A pair the resolver yields twice (two peer contexts) is asked once.
        tx.try_send(pair("a", "1.0.0")).unwrap();
        let scan = clear_pairs_while_resolving(rx, &resolved, probe, query);
        let sender = async move {
            tokio::task::yield_now().await;
            tx.try_send(pair("b", "2.0.0")).unwrap();
            tx.try_send(pair("flaky", "1.0.0")).unwrap();
            drop(tx);
        };
        let (cleared, ()) = tokio::join!(scan, sender);
        let queries = queries.lock().unwrap();
        // Whatever OSV answered clean is cleared; a pair it named, or one
        // in a failed query, is left for the gate to ask about again.
        let expected: std::collections::HashSet<_> = queries
            .iter()
            .filter(|query| !query.iter().any(|(name, _)| name == "flaky"))
            .flatten()
            .filter(|(name, _)| name != "evil")
            .cloned()
            .collect();
        let cleared_pairs: std::collections::HashSet<_> = cleared.keys().cloned().collect();
        assert_eq!(cleared_pairs, expected);
        assert!(cleared.contains_key(&pair("a", "1.0.0")));
        assert!(!cleared.contains_key(&pair("evil", "1.0.0")));
        assert!(!cleared.contains_key(&pair("flaky", "1.0.0")));
        let asked: Vec<ResolvedOsvPair> = queries.concat();
        assert_eq!(asked.len(), 4, "each flagged pair is asked once: {asked:?}");
        assert!(!asked.contains(&pair("safe", "1.0.0")));
    }

    #[test]
    fn early_clean_answers_expire_with_the_negative_cache_budget() {
        let asked = std::time::Instant::now();
        let cleared: EarlyCleared = [(pair("fresh", "1.0.0"), asked)].into_iter().collect();
        let all = vec![pair("fresh", "1.0.0"), pair("unasked", "1.0.0")];

        let mut hits = all.clone();
        drop_recently_cleared(&mut hits, &cleared, asked + Duration::from_secs(5));
        assert_eq!(hits, vec![pair("unasked", "1.0.0")]);

        // Past the budget the gate asks again rather than trust the answer.
        let mut hits = all.clone();
        drop_recently_cleared(
            &mut hits,
            &cleared,
            asked + Duration::from_millis(OSV_NEGATIVE_CACHE_MS),
        );
        assert_eq!(hits, all);
    }

    #[tokio::test]
    async fn a_notified_resolve_stops_waiting_for_more_pairs() {
        // The gate notifies the task when it needs the answer, even if the
        // resolver's sender is still alive somewhere.
        let (tx, rx) = tokio::sync::mpsc::channel(RESOLVED_OSV_PAIR_BUFFER);
        let resolved = tokio::sync::Notify::new();
        tx.try_send(pair("a", "1.0.0")).unwrap();
        resolved.notify_one();
        let cleared = clear_pairs_while_resolving(
            rx,
            &resolved,
            |pairs: &[ResolvedOsvPair]| pairs.to_vec(),
            |pairs: Vec<ResolvedOsvPair>, _: Arc<AtomicBool>| async move { Some(pairs) },
        )
        .await;
        drop(tx);
        assert!(cleared.len() <= 1);
    }

    #[tokio::test]
    async fn hits_go_out_while_earlier_queries_are_unanswered() {
        let (tx, rx) = tokio::sync::mpsc::channel(RESOLVED_OSV_PAIR_BUFFER);
        let resolved = tokio::sync::Notify::new();
        let queries = Arc::new(Mutex::new(Vec::<Vec<ResolvedOsvPair>>::new()));
        let recorded = Arc::clone(&queries);
        // No query answers until the test hands out permits.
        let answers = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::clone(&answers);
        let query = move |pairs: Vec<ResolvedOsvPair>, _: Arc<AtomicBool>| {
            // A hedge repeats its query's pairs; only first asks count.
            let mut recorded = recorded.lock().unwrap();
            if !recorded.contains(&pairs) {
                recorded.push(pairs.clone());
            }
            let answers = Arc::clone(&answers);
            async move {
                answers.acquire().await.ok()?.forget();
                Some(pairs)
            }
        };
        let asked = || queries.lock().unwrap().clone();
        let scan = clear_pairs_while_resolving(rx, &resolved, |pairs| pairs.to_vec(), query);
        let resolver = async {
            for i in 0..EARLY_OSV_QUERIES_IN_FLIGHT + 2 {
                tx.send(pair(&format!("p{i}"), "1.0.0")).await.unwrap();
                let expected = (i + 1).min(EARLY_OSV_QUERIES_IN_FLIGHT);
                for _ in 0..1000 {
                    if asked().len() >= expected {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert_eq!(asked().len(), expected, "after sending p{i}");
            }
            // Past the cap, hits wait and go out together once resolution
            // ends.
            drop(tx);
            for _ in 0..1000 {
                if asked().len() > EARLY_OSV_QUERIES_IN_FLIGHT {
                    break;
                }
                tokio::task::yield_now().await;
            }
            release.add_permits(64);
        };
        let (cleared, ()) = tokio::join!(scan, resolver);
        let asked = asked();
        let singles: Vec<_> = (0..EARLY_OSV_QUERIES_IN_FLIGHT)
            .map(|i| vec![pair(&format!("p{i}"), "1.0.0")])
            .collect();
        assert_eq!(asked[..EARLY_OSV_QUERIES_IN_FLIGHT], singles[..]);
        let n = EARLY_OSV_QUERIES_IN_FLIGHT;
        assert_eq!(
            asked[n..],
            [vec![
                pair(&format!("p{n}"), "1.0.0"),
                pair(&format!("p{}", n + 1), "1.0.0"),
            ]]
        );
        assert_eq!(cleared.len(), n + 2);
    }

    type BoxedAnswer =
        std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<ResolvedOsvPair>>> + Send>>;

    /// A query that counts its calls and answers the `n`th (from 0) with
    /// `answer(n, pairs, candidate_seen)`.
    fn scripted_query(
        answer: impl Fn(usize, Vec<ResolvedOsvPair>, Arc<AtomicBool>) -> BoxedAnswer,
    ) -> (
        Arc<std::sync::atomic::AtomicUsize>,
        impl Fn(Vec<ResolvedOsvPair>, Arc<AtomicBool>) -> BoxedAnswer,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let query = move |pairs, candidate_seen| {
            answer(
                counter.fetch_add(1, Ordering::SeqCst),
                pairs,
                candidate_seen,
            )
        };
        (calls, query)
    }

    #[tokio::test]
    async fn a_slow_early_query_is_asked_again() {
        let (calls, query) = scripted_query(|call, pairs, _| match call {
            0 => Box::pin(std::future::pending()),
            _ => Box::pin(async move { Some(pairs) }),
        });
        let answer = tokio::time::timeout(
            Duration::from_secs(60),
            first_answer(query, vec![pair("a", "1.0.0")], Duration::from_millis(10)),
        )
        .await
        .expect("the second request answers");
        assert_eq!(answer, Some(vec![pair("a", "1.0.0")]));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failed_hedge_waits_for_the_first_answer() {
        // The first request answers only once the hedge has failed, so the
        // hedge is always sent and always fails first.
        let hedge_failed = Arc::new(tokio::sync::Notify::new());
        let (calls, query) = scripted_query(move |call, pairs, _| {
            let hedge_failed = Arc::clone(&hedge_failed);
            match call {
                0 => Box::pin(async move {
                    hedge_failed.notified().await;
                    Some(pairs)
                }),
                _ => Box::pin(async move {
                    hedge_failed.notify_one();
                    None
                }),
            }
        });
        let answer = first_answer(query, vec![pair("a", "1.0.0")], Duration::from_millis(10)).await;
        assert_eq!(answer, Some(vec![pair("a", "1.0.0")]));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_clean_hedge_does_not_outrun_a_candidate_advisory() {
        // The first request sees a `MAL-*` candidate and is still
        // confirming it when the hedge comes back clean. The first
        // request's answer, which leaves the pair out, is the one used.
        let hedge_answered = Arc::new(tokio::sync::Notify::new());
        let (calls, query) = scripted_query(move |call, pairs, candidate_seen| {
            let hedge_answered = Arc::clone(&hedge_answered);
            match call {
                0 => Box::pin(async move {
                    candidate_seen.store(true, Ordering::Release);
                    hedge_answered.notified().await;
                    Some(Vec::new())
                }),
                _ => Box::pin(async move {
                    hedge_answered.notify_one();
                    Some(pairs)
                }),
            }
        });
        let answer = first_answer(
            query,
            vec![pair("evil", "1.0.0")],
            Duration::from_millis(10),
        )
        .await;
        assert_eq!(answer, Some(Vec::new()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn requests_that_flag_different_packages_clear_neither() {
        // The first request flags `a` and clears `b`; the hedge flags `b`
        // and clears `a`. Only what both cleared may skip the gate.
        let hedge_answered = Arc::new(tokio::sync::Notify::new());
        let (_, query) = scripted_query(move |call, _, candidate_seen| {
            let hedge_answered = Arc::clone(&hedge_answered);
            candidate_seen.store(true, Ordering::Release);
            match call {
                0 => Box::pin(async move {
                    hedge_answered.notified().await;
                    Some(vec![pair("b", "1.0.0"), pair("c", "1.0.0")])
                }),
                _ => Box::pin(async move {
                    hedge_answered.notify_one();
                    Some(vec![pair("a", "1.0.0"), pair("c", "1.0.0")])
                }),
            }
        });
        let pairs = vec![pair("a", "1.0.0"), pair("b", "1.0.0"), pair("c", "1.0.0")];
        let answer = first_answer(query, pairs, Duration::from_millis(10)).await;
        assert_eq!(answer, Some(vec![pair("c", "1.0.0")]));
    }

    #[tokio::test]
    async fn a_request_that_saw_an_advisory_and_failed_clears_nothing() {
        // The first request flags a candidate and fails (say, while
        // confirming it) before the hedge comes back clean; the clean
        // answer must not stand in for it.
        let hedge_sent = Arc::new(tokio::sync::Notify::new());
        let first_failed = Arc::new(tokio::sync::Notify::new());
        let (calls, query) = scripted_query(move |call, pairs, candidate_seen| {
            let hedge_sent = Arc::clone(&hedge_sent);
            let first_failed = Arc::clone(&first_failed);
            match call {
                0 => Box::pin(async move {
                    candidate_seen.store(true, Ordering::Release);
                    hedge_sent.notified().await;
                    first_failed.notify_one();
                    None
                }),
                _ => Box::pin(async move {
                    hedge_sent.notify_one();
                    first_failed.notified().await;
                    Some(pairs)
                }),
            }
        });
        let answer = first_answer(
            query,
            vec![pair("evil", "1.0.0")],
            Duration::from_millis(10),
        )
        .await;
        assert_eq!(answer, None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_early_query_fails_only_when_both_requests_fail() {
        let hedge_failed = Arc::new(tokio::sync::Notify::new());
        let (calls, query) = scripted_query(move |call, _, _| {
            let hedge_failed = Arc::clone(&hedge_failed);
            match call {
                0 => Box::pin(async move {
                    hedge_failed.notified().await;
                    None
                }),
                _ => Box::pin(async move {
                    hedge_failed.notify_one();
                    None
                }),
            }
        });
        let answer = first_answer(query, vec![pair("a", "1.0.0")], Duration::from_millis(10)).await;
        assert_eq!(answer, None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_fast_failure_is_not_asked_again() {
        let (calls, query) = scripted_query(|_, _, _| Box::pin(async { None }));
        let answer = first_answer(query, vec![pair("a", "1.0.0")], Duration::from_secs(3600)).await;
        assert_eq!(answer, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dropping_the_prefetch_guard_aborts_only_its_own_task() {
        let ours = tokio::spawn(std::future::pending());
        let ours_abort = ours.abort_handle();
        let other = tokio::spawn(std::future::pending::<()>());
        let other_abort = other.abort_handle();
        let other_guard = test_guard(other.abort_handle());
        let our_guard = test_guard(ours.abort_handle());
        *FRESH_BLOOM_PREFETCH.lock().unwrap() = Some(BloomPrefetch {
            handle: ours,
            resolved: Arc::default(),
        });

        // A guard whose task no longer holds the slot leaves the slot alone.
        drop(other_guard);
        assert!(FRESH_BLOOM_PREFETCH.lock().unwrap().is_some());
        assert!(wait_finished(&other_abort).await);
        assert!(!ours_abort.is_finished());

        drop(our_guard);
        assert!(FRESH_BLOOM_PREFETCH.lock().unwrap().is_none());
        assert!(wait_finished(&ours_abort).await);
    }

    #[tokio::test]
    async fn offline_installs_start_no_bloom_prefetch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let guard = prefetch_fresh_resolution_osv_bloom(
            tmp.path(),
            aube_registry::NetworkMode::Offline,
            false,
            AdvisoryCheck::On,
            false,
            true,
        );
        assert!(guard.is_none());
    }

    #[tokio::test]
    async fn dropping_the_prefetch_guard_aborts_a_task_the_gate_took() {
        let task = tokio::spawn(std::future::pending::<()>());
        let task_abort = task.abort_handle();
        let guard = test_guard(task.abort_handle());
        // The gate took the JoinHandle and was cancelled while awaiting it.
        drop(task);
        drop(guard);
        assert!(wait_finished(&task_abort).await);
    }

    struct RecordingPromptHandler {
        answer: bool,
        prompts: Mutex<Vec<InstallPrompt>>,
    }

    impl InstallPromptHandler for RecordingPromptHandler {
        fn confirm(&self, prompt: InstallPrompt) -> InstallPromptFuture<'_> {
            self.prompts.lock().unwrap().push(prompt);
            Box::pin(async move { Ok(self.answer) })
        }
    }

    struct DecisionPromptHandler {
        decision: InstallPromptDecision,
    }

    impl InstallPromptDecisionHandler for DecisionPromptHandler {
        fn decide(&self, _prompt: InstallPrompt) -> InstallPromptDecisionFuture<'_> {
            Box::pin(async move { Ok(self.decision) })
        }
    }

    #[tokio::test]
    async fn probe_settles_without_waiting_for_slower_probes() {
        let mut stuck = Probe::new(std::future::pending::<()>());
        let answered = Probe::new(async { 7 });
        assert_eq!(answered.settle(&mut [&mut stuck]).await, 7);
    }

    #[tokio::test]
    async fn probe_keeps_slower_probes_running_while_it_waits() {
        let mut background = Probe::new(async { 1 });
        let waiting = Probe::new(async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            2
        });
        assert_eq!(waiting.settle(&mut [&mut background]).await, 2);
        assert!(matches!(background.state, ProbeState::Done(1)));
    }

    #[tokio::test]
    async fn osv_gate_off_skips_network() {
        // `Off` short-circuits before any HTTP — important so users
        // who set `advisoryCheck = off` for an air-gapped registry
        // don't see spurious timeouts on add. The dummy client is
        // never touched on this code path; we still have to
        // construct one to satisfy the type signature.
        let names = vec!["lodash".to_string()];
        let pairs = vec![("lodash".to_string(), "4.17.21".to_string())];
        assert!(
            run_gates(
                &names,
                &pairs,
                &[],
                AdvisoryCheck::Off,
                0,
                ReputationPolicy {
                    allow: true,
                    prompt: LowDownloadPrompt::Terminal,
                    minimum_package_age_minutes: 0,
                    registry_client: &crate::commands::make_client(std::path::Path::new(".")),
                    full_packument_cache: std::path::Path::new("."),
                },
                std::future::ready(Vec::new()),
                None,
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn run_gates_no_op_on_empty() {
        // Workspace/git/local-only invocations end up with an empty
        // registry-name list. The function must be a no-op in that
        // case (no network, no error) so those code paths stay free.
        assert!(
            run_gates(
                &[],
                &[],
                &[],
                AdvisoryCheck::Required,
                1000,
                ReputationPolicy {
                    allow: false,
                    prompt: LowDownloadPrompt::Terminal,
                    minimum_package_age_minutes: 43_200,
                    registry_client: &crate::commands::make_client(std::path::Path::new(".")),
                    full_packument_cache: std::path::Path::new("."),
                },
                std::future::ready(Vec::new()),
                None,
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn embedded_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));

        assert!(
            confirm_low_download(&prompt, "@scope/tiny", 12, 1000)
                .await
                .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::LowDownloadPackage {
                package: "@scope/tiny".to_string(),
                weekly_downloads: 12,
                threshold: 1000,
            }]
        );
    }

    #[tokio::test]
    async fn embedded_confirmation_without_a_handler_fails_closed() {
        let prompt = LowDownloadPrompt::Host(InstallControl::silent());

        let error = confirm_low_download(&prompt, "tiny", 12, 1000)
            .await
            .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_LOW_DOWNLOAD_PACKAGE)
        );
        assert!(error.to_string().contains("only 12 weekly downloads"));
        assert!(!error.to_string().contains("user"));
    }

    #[tokio::test]
    async fn unavailable_embedded_confirmation_returns_the_gate_refusal() {
        let handler = Arc::new(DecisionPromptHandler {
            decision: InstallPromptDecision::Unavailable,
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_decision_handler(handler));

        let error = confirm_low_download(&prompt, "tiny", 12, 1000)
            .await
            .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_LOW_DOWNLOAD_PACKAGE)
        );
        assert!(error.to_string().contains("only 12 weekly downloads"));
        assert_eq!(
            error.help().map(|help| help.to_string()).as_deref(),
            Some("pass --allow-low-downloads to bypass, or set `lowDownloadThreshold = 0`")
        );
        assert!(!error.to_string().contains("user"));
    }

    #[tokio::test]
    async fn declined_embedded_confirmation_does_not_invent_a_host_command() {
        let handler = Arc::new(DecisionPromptHandler {
            decision: InstallPromptDecision::Decline,
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_decision_handler(handler));

        let decision = confirm_low_download(&prompt, "tiny", 12, 1000)
            .await
            .unwrap();

        assert!(!decision);
        let message = user_declined_to_add("tiny");
        assert_eq!(message, "user declined to add tiny");
        assert!(!message.contains("mise add"));
    }

    #[tokio::test]
    async fn embedded_new_package_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));

        assert!(
            confirm_new_package(
                &prompt,
                "plausible-ai-package",
                "2026-07-28T10:00:00.000Z",
                1440,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::NewPackageName {
                package: "plausible-ai-package".to_string(),
                created_at: "2026-07-28T10:00:00.000Z".to_string(),
                minimum_age_minutes: 1440,
            }]
        );
    }

    #[tokio::test]
    async fn new_package_refusal_names_the_governing_setting() {
        let prompt = LowDownloadPrompt::Host(InstallControl::silent());
        let error = confirm_new_package(
            &prompt,
            "plausible-ai-package",
            "2026-07-28T10:00:00.000Z",
            43_200,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("`minimumPackageAge`"));
        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_NEW_PACKAGE_NAME)
        );
    }

    #[tokio::test]
    async fn embedded_similar_name_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));
        let suggestion = PackageNameSuggestion {
            name: "lodash".to_string(),
            rank: 12,
            distance: 1,
        };

        assert!(
            confirm_similar_package(&prompt, "lodahs", &suggestion)
                .await
                .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::SimilarPackageName {
                package: "lodahs".to_string(),
                suggested_package: "lodash".to_string(),
                popularity_rank: 12,
                edit_distance: 1,
            }]
        );
    }

    #[test]
    fn similar_name_detects_adjacent_transposition() {
        assert_eq!(
            find_similar_package_name("lodahs", "react\nlodash\nexpress\n"),
            Some(PackageNameSuggestion {
                name: "lodash".to_string(),
                rank: 2,
                distance: 1,
            })
        );
    }

    #[test]
    fn bundled_corpus_detects_common_package_typo() {
        let suggestion =
            find_similar_package_name("lodahs", aube_resolver::popular_package_names())
                .expect("lodash should be present in the popularity corpus");
        assert_eq!(suggestion.name, "lodash");
        assert_eq!(suggestion.distance, 1);
    }

    #[test]
    fn similar_name_compares_basename_within_same_scope() {
        assert_eq!(
            find_similar_package_name("@babel/parserr", "@types/node\n@babel/parser\n"),
            Some(PackageNameSuggestion {
                name: "@babel/parser".to_string(),
                rank: 2,
                distance: 1,
            })
        );
    }

    #[test]
    fn similar_name_compares_full_name_across_scopes() {
        assert_eq!(
            find_similar_package_name("@type/node", "@types/node\n"),
            Some(PackageNameSuggestion {
                name: "@types/node".to_string(),
                rank: 1,
                distance: 1,
            })
        );
    }

    #[test]
    fn similar_name_does_not_compare_scoped_with_unscoped() {
        assert_eq!(find_similar_package_name("@example/react", "react\n"), None);
    }

    #[test]
    fn similar_name_skips_exact_and_distant_names() {
        assert_eq!(
            find_similar_package_name("lodash", "lodash\nexpress\n"),
            None
        );
    }

    #[test]
    fn popular_package_is_not_flagged_by_a_lower_ranked_similar_name() {
        assert_eq!(
            find_similar_package_name("esbuild", "esbuild\nmsbuild\n"),
            None
        );
        assert_eq!(
            find_similar_package_name("@types/node", "@types/node\n@types/code\n"),
            None
        );
    }

    #[test]
    fn similar_name_prefers_distance_then_popularity_rank() {
        assert_eq!(
            find_similar_package_name("foobarz", "foobars\nfoobaz\n"),
            Some(PackageNameSuggestion {
                name: "foobars".to_string(),
                rank: 1,
                distance: 1,
            })
        );
    }

    #[test]
    fn exact_allowed_names_skip_reputation_gates() {
        let names = vec!["locked[tiny]".to_string(), "new-tiny".to_string()];
        let allowed = vec![glob::Pattern::escape("locked[tiny]")];

        assert_eq!(
            download_names_to_gate(&names, &allowed),
            vec!["new-tiny".to_string()]
        );
    }

    #[test]
    fn package_name_age_is_strictly_newer_than_cutoff() {
        let cutoff = "2026-07-27T00:00:00.000Z";
        assert!(is_new_package_name("2026-07-27T00:00:00.001Z", cutoff));
        assert!(!is_new_package_name(cutoff, cutoff));
        assert!(!is_new_package_name("2026-07-26T23:59:59.999Z", cutoff));
    }

    #[test]
    fn package_age_probe_requires_a_creation_timestamp() {
        let error = verified_package_created(
            "missing-time",
            Ok(aube_registry::Packument {
                name: "missing-time".to_string(),
                modified: None,
                versions: Default::default(),
                dist_tags: Default::default(),
                time: Default::default(),
            }),
        )
        .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_AGE_CHECK_FAILED)
        );
    }

    #[test]
    fn package_age_probe_reads_created_from_standard_packument() {
        let created = "2026-07-28T10:00:00.000Z";
        let value = verified_package_created(
            "plausible-ai-package",
            Ok(aube_registry::Packument {
                name: "plausible-ai-package".to_string(),
                modified: None,
                versions: Default::default(),
                dist_tags: Default::default(),
                time: [("created".to_string(), created.to_string())]
                    .into_iter()
                    .collect(),
            }),
        )
        .unwrap();

        assert_eq!(value, created);
    }

    #[test]
    fn package_age_probe_fails_closed_on_registry_errors() {
        let error = verified_package_created(
            "unreachable",
            Err(aube_registry::Error::NotFound("unreachable".to_string())),
        )
        .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_AGE_CHECK_FAILED)
        );
    }

    #[test]
    fn compile_allowed_unpopular_drops_invalid_patterns() {
        // `[` is a malformed range — we keep the well-formed entries
        // and drop the broken one so a single typo doesn't disable
        // every exemption.
        let pats = compile_allowed_unpopular(&[
            "@myorg/*".to_string(),
            "[unterminated".to_string(),
            "internal-*".to_string(),
        ]);
        assert_eq!(pats.len(), 2);
        assert!(pats.iter().any(|p| p.matches("@myorg/foo")));
        assert!(pats.iter().any(|p| p.matches("internal-thing")));
        assert!(!pats.iter().any(|p| p.matches("public-pkg")));
    }

    #[test]
    fn compile_allowed_unpopular_scope_glob_matches_only_in_scope() {
        // `@myorg/*` should match every name in the `@myorg` scope
        // but not a same-named unscoped package, and not a different
        // scope. Catches the regression where a too-greedy pattern
        // (e.g. plain `myorg*`) would skip arbitrary names.
        let pats = compile_allowed_unpopular(&["@myorg/*".to_string()]);
        assert!(pats[0].matches("@myorg/utils"));
        assert!(pats[0].matches("@myorg/nested-name"));
        assert!(!pats[0].matches("@otherorg/utils"));
        assert!(!pats[0].matches("myorg-utils"));
    }

    fn registry_pkg(name: &str, version: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn transitive_registry_pairs_skips_local_source_entries() {
        // `file:` / `link:` / workspace edges resolve outside the
        // public registry — OSV has nothing to say about them, and
        // forwarding the workspace package name to OSV could leak
        // an internal name to a public API.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(pairs, vec![("lodash".to_string(), "4.17.21".to_string())],);
    }

    #[test]
    fn transitive_registry_pairs_dedups_by_registry_name_and_version() {
        // Alias entries (`{"my-alias": "npm:lodash@^4"}`) and the
        // real package both report under `registry_name() = "lodash"`.
        // The mirror lookup shouldn't see duplicates — and shouldn't
        // surface the alias name to the public API either.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let mut aliased = registry_pkg("my-alias", "4.17.21");
        aliased.alias_of = Some("lodash".to_string());
        packages.insert("my-alias@4.17.21".to_string(), aliased);
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(pairs, vec![("lodash".to_string(), "4.17.21".to_string())],);
    }

    #[test]
    fn transitive_registry_pairs_keeps_distinct_versions_of_one_name() {
        // Two pinned versions of the same name (common when a peer
        // pulls in an older copy) must both reach OSV — checking
        // only one would leave the other's per-version compromise
        // status unanswered.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "ansi-regex@3.0.1".to_string(),
            registry_pkg("ansi-regex", "3.0.1"),
        );
        packages.insert(
            "ansi-regex@6.2.1".to_string(),
            registry_pkg("ansi-regex", "6.2.1"),
        );
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(
            pairs,
            vec![
                ("ansi-regex".to_string(), "3.0.1".to_string()),
                ("ansi-regex".to_string(), "6.2.1".to_string()),
            ],
        );
    }

    #[test]
    fn retain_new_picks_drops_locked_pairs_and_keeps_bumps() {
        // `aube add` scopes its live OSV query to what the add brought
        // in: a pair the prior lockfile pinned is skipped, while a new
        // name or a new version of a locked name is still checked.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        packages.insert("debug@4.3.4".to_string(), registry_pkg("debug", "4.3.4"));
        let prior = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let mut pairs = vec![
            ("debug".to_string(), "4.4.0".to_string()),
            ("del".to_string(), "8.0.0".to_string()),
            ("lodash".to_string(), "4.17.21".to_string()),
        ];
        retain_new_picks(&mut pairs, &prior);
        assert_eq!(
            pairs,
            vec![
                ("debug".to_string(), "4.4.0".to_string()),
                ("del".to_string(), "8.0.0".to_string()),
            ],
        );
    }

    #[test]
    fn retain_new_picks_matches_aliases_by_registry_name() {
        // A locked alias (`my-alias` -> `lodash@4.17.21`) pins the real
        // registry pair, which is what OSV is asked about.
        use std::collections::BTreeMap;
        let mut aliased = registry_pkg("my-alias", "4.17.21");
        aliased.alias_of = Some("lodash".to_string());
        let mut packages = BTreeMap::new();
        packages.insert("my-alias@4.17.21".to_string(), aliased);
        let prior = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let mut pairs = vec![("lodash".to_string(), "4.17.21".to_string())];
        retain_new_picks(&mut pairs, &prior);
        assert!(pairs.is_empty());
    }

    #[test]
    fn new_picks_scope_only_applies_under_default_policy() {
        // `required` (and so `paranoid`) and `advisoryCheckEveryInstall`
        // keep the full live check; only the default `on` policy diffs
        // against the prior lockfile.
        let prior = aube_lockfile::LockfileGraph::default();
        let cleared = OsvCleared::default();
        let scoped = LiveOsvScope::NewPicks(Some(&prior), &cleared);
        assert!(new_picks_scope(scoped, AdvisoryCheck::On, false).is_some());
        assert!(new_picks_scope(scoped, AdvisoryCheck::Required, false).is_none());
        assert!(new_picks_scope(scoped, AdvisoryCheck::On, true).is_none());
        assert!(matches!(
            new_picks_scope(
                LiveOsvScope::NewPicks(None, &cleared),
                AdvisoryCheck::On,
                false
            ),
            Some((None, _))
        ));
        assert!(new_picks_scope(LiveOsvScope::FullGraph, AdvisoryCheck::On, false).is_none());
    }

    #[test]
    fn osv_cleared_covers_names_for_any_version_and_pairs_exactly() {
        let mut cleared = OsvCleared::default();
        cleared.names.insert("left-pad".to_string());
        cleared
            .pairs
            .insert(("is-number".to_string(), "7.0.0".to_string()));
        assert!(cleared.covers("left-pad", "1.3.0"));
        assert!(cleared.covers("left-pad", "0.0.1"));
        assert!(cleared.covers("is-number", "7.0.0"));
        assert!(!cleared.covers("is-number", "7.0.1"));
        assert!(!cleared.covers("debug", "4.4.0"));
    }

    #[test]
    fn format_malicious_message_includes_version_when_present() {
        // Versioned hits should surface as `name@version` so the
        // user can see which pinned version OSV flagged. The
        // pre-resolve gate (no version) keeps the bare name shape
        // it had before.
        let hits = vec![
            MaliciousAdvisory {
                package: "ansi-regex".to_string(),
                advisory_id: "MAL-2025-46966".to_string(),
                version: Some("6.2.1".to_string()),
            },
            MaliciousAdvisory {
                package: "evil".to_string(),
                advisory_id: "MAL-9999".to_string(),
                version: None,
            },
        ];
        let msg = format_malicious_message("header:", &hits, "footer.");
        assert!(msg.contains("ansi-regex@6.2.1"));
        assert!(msg.contains("MAL-2025-46966"));
        assert!(msg.contains("- evil ("), "name-only hit keeps bare name");
        assert!(msg.starts_with("header:"));
        assert!(msg.ends_with("footer."));
    }

    #[test]
    fn add_exact_pin_refusal_uses_add_header() {
        let err = handle_osv_result(
            Ok(vec![MaliciousAdvisory {
                package: "nx".to_string(),
                advisory_id: "MAL-2025-41443".to_string(),
                version: Some("20.9.0".to_string()),
            }]),
            AdvisoryCheck::On,
            "refusing to add malicious package(s):",
            "advisoryCheck",
        )
        .expect_err("malicious hit should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("refusing to add malicious package(s):"));
        assert!(!rendered.contains("refusing to install malicious package(s):"));
        assert!(rendered.contains("nx@20.9.0"));
    }

    #[test]
    fn lockfile_drift_no_prior_lockfile_is_drift_when_resolved_has_entries() {
        // No on-disk lockfile + non-empty resolve = fresh
        // resolution by definition. The router needs this to flip
        // to the live API even though the user typed plain
        // `aube install`.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let resolved = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_no_prior_with_only_workspace_entries_is_not_drift() {
        // Workspace-only project (all `link:` / `file:` / workspace
        // deps, no public npm) with no lockfile must NOT be classified
        // as fresh-resolution drift — the live-API OSV gate has
        // nothing to check against a graph of internal-only entries.
        // Regression: the `None`-prior short-circuit used to ignore
        // the local-source / public-npmjs filter and surfaced workspace
        // graphs as drift, forcing an unnecessary live-API hit.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let resolved = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_empty_resolve_and_no_prior_is_not_drift() {
        // No lockfile + nothing resolved (e.g. a workspace with no
        // deps) shouldn't flip the live-API gate on — there's
        // nothing to check anyway.
        let resolved = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_fully_pinned_is_not_drift() {
        // Prior and resolved hold the same (registry_name, version)
        // pair: the lockfile was authoritative, fall through to the
        // mirror path.
        use std::collections::BTreeMap;
        let mut prior_packages = BTreeMap::new();
        prior_packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let prior = aube_lockfile::LockfileGraph {
            packages: prior_packages.clone(),
            ..Default::default()
        };
        let resolved = aube_lockfile::LockfileGraph {
            packages: prior_packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[test]
    fn lockfile_drift_new_version_is_drift() {
        // Resolver picked a version the lockfile didn't pin — the
        // canonical fresh-resolution signal. Same name, different
        // version, both public-npmjs.
        use std::collections::BTreeMap;
        let mut prior_packages = BTreeMap::new();
        prior_packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let prior = aube_lockfile::LockfileGraph {
            packages: prior_packages,
            ..Default::default()
        };
        let mut resolved_packages = BTreeMap::new();
        resolved_packages.insert(
            "lodash@4.17.22".to_string(),
            registry_pkg("lodash", "4.17.22"),
        );
        let resolved = aube_lockfile::LockfileGraph {
            packages: resolved_packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[test]
    fn lockfile_drift_ignores_local_source_entries() {
        // Workspace / link: / file: entries shouldn't trigger
        // drift detection even when they aren't in the prior
        // lockfile — they don't resolve through the public
        // registry, so OSV has no signal on them.
        use std::collections::BTreeMap;
        let mut resolved_packages = BTreeMap::new();
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        resolved_packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let resolved = aube_lockfile::LockfileGraph {
            packages: resolved_packages,
            ..Default::default()
        };
        let prior = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_off_skips_network() {
        // Mirror of the live-API gate's off-policy test: `Off`
        // must short-circuit before any client construction or
        // network access.
        let graph = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate(tmp.path(), &graph, AdvisoryCheck::Off)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_via_mirror_off_short_circuits() {
        // `advisoryCheckOnInstall = off` is the default for every
        // user that hasn't opted in. A `LockfileGraph` with real
        // entries must not refresh the on-disk mirror or hit the
        // network — that would defeat the "no per-install network
        // cost" promise of the install-time gate.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate_via_mirror(tmp.path(), &graph, AdvisoryCheckOnInstall::Off,)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_via_mirror_empty_graph_is_noop() {
        // No public-npmjs entries → nothing to check. The mirror
        // should not even be opened, much less refreshed.
        let graph = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate_via_mirror(tmp.path(), &graph, AdvisoryCheckOnInstall::On,)
                .await
                .is_ok()
        );
    }

    #[test]
    fn fresh_osv_routing_preserves_explicit_and_required_live_checks() {
        for fresh in [false, true] {
            for policy in [AdvisoryCheck::On, AdvisoryCheck::Required] {
                assert_eq!(
                    fresh_osv_route(fresh, true, policy, false),
                    Some(FreshOsvRoute::Live)
                );
                assert_eq!(
                    fresh_osv_route(fresh, false, policy, true),
                    Some(FreshOsvRoute::Live)
                );
                assert_eq!(
                    fresh_osv_route(fresh, true, policy, true),
                    Some(FreshOsvRoute::Live)
                );
            }
        }
        assert_eq!(
            fresh_osv_route(true, false, AdvisoryCheck::On, false),
            Some(FreshOsvRoute::Bloom)
        );
        assert_eq!(
            fresh_osv_route(true, false, AdvisoryCheck::Required, false),
            Some(FreshOsvRoute::Live)
        );
        for fresh in [false, true] {
            for explicit in [false, true] {
                for every in [false, true] {
                    let expected = if fresh || explicit || every {
                        Some(FreshOsvRoute::Off)
                    } else {
                        None
                    };
                    assert_eq!(
                        fresh_osv_route(fresh, explicit, AdvisoryCheck::Off, every),
                        expected
                    );
                }
            }
        }
        for policy in [
            AdvisoryCheck::Off,
            AdvisoryCheck::On,
            AdvisoryCheck::Required,
        ] {
            assert_eq!(fresh_osv_route(false, false, policy, false), None);
        }
    }

    #[tokio::test]
    async fn fresh_osv_small_sets_do_not_load_the_bloom() {
        for count in [0, 1, 10] {
            let pairs: Vec<_> = (0..count)
                .map(|i| (format!("package-{i}"), "1.0.0".to_string()))
                .collect();
            let (queries, bloom_identity) = fresh_osv_queries(&pairs, async {
                panic!("small checks must go directly to the live API")
            })
            .await;
            assert_eq!(queries, pairs);
            assert!(bloom_identity.is_none());
        }
    }

    #[tokio::test]
    async fn fresh_osv_large_sets_only_query_exact_bloom_hits() {
        let pairs: Vec<_> = (0..11)
            .map(|i| (format!("package-{i}"), format!("1.0.{i}")))
            .collect();
        let hits = vec![pairs[2].clone(), pairs[7].clone()];
        let identity = [7u8; 32];
        let (queries, bloom_identity) =
            fresh_osv_queries(&pairs, async { Ok((hits.clone(), identity)) }).await;
        assert_eq!(queries, hits);
        assert_eq!(bloom_identity, Some(identity));
        let (queries, bloom_identity) =
            fresh_osv_queries(&pairs, async { Ok((Vec::new(), identity)) }).await;
        assert!(
            queries.is_empty(),
            "a clean validated filter needs no live queries"
        );
        assert_eq!(bloom_identity, Some(identity));
    }

    #[tokio::test]
    async fn fresh_osv_failed_bloom_keeps_every_package_for_live_validation() {
        use aube_registry::osv_bloom_client::BloomError;
        let pairs: Vec<_> = (0..11)
            .map(|i| (format!("package-{i}"), "1.0.0".to_string()))
            .collect();
        for error in [
            BloomError::NotInitialized,
            BloomError::BadFormat("corrupt cache"),
            BloomError::Integrity {
                expected: "a".into(),
                actual: "b".into(),
                origin: "on-disk cache",
            },
            BloomError::Io(std::io::Error::other("refresh failed")),
        ] {
            let (queries, bloom_identity) = fresh_osv_queries(&pairs, async { Err(error) }).await;
            assert_eq!(queries, pairs);
            assert!(bloom_identity.is_none());
        }
    }

    #[tokio::test]
    async fn fresh_osv_gate_reuses_only_a_current_clean_confirmation() {
        use aube_registry::osv_bloom_client::BloomError;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs: Vec<_> = (0..11)
            .map(|i| (format!("package-{i}"), "1.0.0".to_string()))
            .collect();
        let hits = vec![pairs[2].clone()];
        let identity = [7u8; 32];
        let calls = AtomicUsize::new(0);

        run_fresh_resolution_osv_gate_with(
            &pairs,
            Some(tmp.path()),
            async { Ok((hits.clone(), identity)) },
            |queries, cache| {
                let calls = &calls;
                let hits = &hits;
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(&queries, hits);
                    let (path, key) = cache.expect("validated Bloom result has a cache key");
                    let now = unix_time_ms().expect("current timestamp");
                    aube_util::fs_atomic::atomic_write(&path, format!("{key} {now}\n").as_bytes())
                        .expect("cache clean confirmation");
                    Ok(())
                }
            },
        )
        .await
        .expect("first live confirmation");

        run_fresh_resolution_osv_gate_with(
            &pairs,
            Some(tmp.path()),
            async { Ok((hits.clone(), identity)) },
            |_, _| async { panic!("current clean confirmation must skip the live check") },
        )
        .await
        .expect("cached repeat");
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        run_fresh_resolution_osv_gate_with(
            &pairs,
            Some(tmp.path()),
            async { Ok((hits.clone(), [8u8; 32])) },
            |queries, cache| {
                let calls = &calls;
                let hits = &hits;
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(&queries, hits);
                    assert!(cache.is_some());
                    Ok(())
                }
            },
        )
        .await
        .expect("changed Bloom filter calls OSV");

        let (path, key) = osv_negative_cache_key(tmp.path(), &identity, &hits);
        aube_util::fs_atomic::atomic_write(&path, format!("{key} 0\n").as_bytes())
            .expect("expire cache");
        run_fresh_resolution_osv_gate_with(
            &pairs,
            Some(tmp.path()),
            async { Ok((hits.clone(), identity)) },
            |queries, cache| {
                let calls = &calls;
                let hits = &hits;
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(&queries, hits);
                    assert!(cache.is_some());
                    Ok(())
                }
            },
        )
        .await
        .expect("expired confirmation calls OSV");

        run_fresh_resolution_osv_gate_with(
            &pairs,
            Some(tmp.path()),
            async { Err(BloomError::NotInitialized) },
            |queries, cache| {
                let calls = &calls;
                let pairs = &pairs;
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(&queries, pairs);
                    assert!(cache.is_none());
                    Ok(())
                }
            },
        )
        .await
        .expect("failed Bloom probe calls OSV with the full graph");
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn osv_negative_cache_requires_the_same_bloom_and_exact_versions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = vec![
            ("svelte".to_string(), "5.0.0".to_string()),
            ("vite".to_string(), "6.0.0".to_string()),
        ];
        let (path, key) = osv_negative_cache_key(tmp.path(), b"bloom-a", &pairs);
        let mut reversed = pairs.clone();
        reversed.reverse();
        assert_eq!(
            (path.clone(), key.clone()),
            osv_negative_cache_key(tmp.path(), b"bloom-a", &reversed)
        );
        aube_util::fs_atomic::atomic_write(&path, format!("{key} 1000000\n").as_bytes())
            .expect("write cache");
        assert!(osv_negative_cache_is_fresh(&path, &key, 1_029_999));
        assert!(!osv_negative_cache_is_fresh(&path, &key, 1_030_000));
        assert!(!osv_negative_cache_is_fresh(&path, &key, 999_999));

        for (snapshot, pairs) in [
            (b"bloom-b".as_slice(), pairs.clone()),
            (
                b"bloom-a".as_slice(),
                vec![
                    ("svelte".to_string(), "5.0.1".to_string()),
                    ("vite".to_string(), "6.0.0".to_string()),
                ],
            ),
        ] {
            let (other_path, other_key) = osv_negative_cache_key(tmp.path(), snapshot, &pairs);
            assert!(!osv_negative_cache_is_fresh(
                &other_path,
                &other_key,
                1_010_000
            ));
        }
    }

    #[test]
    fn osv_negative_cache_rejects_corrupt_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (path, key) = osv_negative_cache_key(
            tmp.path(),
            b"bloom",
            &[("svelte".to_string(), "5.0.0".to_string())],
        );
        for bytes in [
            b"".as_slice(),
            b"not-a-cache".as_slice(),
            b"wrong 1000\n".as_slice(),
        ] {
            aube_util::fs_atomic::atomic_write(&path, bytes).expect("write cache");
            assert!(!osv_negative_cache_is_fresh(&path, &key, 1_000));
        }
    }

    mod deferred_verdict {
        use super::*;
        use aube_registry::supply_chain::{
            SupplyChainError, VersionedAdvisoryCandidates, VersionedAdvisoryScan,
        };

        type Answer =
            Result<Result<VersionedAdvisoryCandidates, SupplyChainError>, tokio::task::JoinError>;

        fn malicious_scan() -> VersionedAdvisoryScan {
            VersionedAdvisoryScan {
                hits: vec![MaliciousAdvisory {
                    package: "evil".to_string(),
                    advisory_id: "MAL-2026-1".to_string(),
                    version: Some("1.0.0".to_string()),
                }],
                clean_pairs: Vec::new(),
            }
        }

        fn is_malicious_refusal(result: &miette::Result<()>) -> bool {
            result.as_ref().is_err_and(|error| {
                error
                    .code()
                    .is_some_and(|code| code.to_string() == ERR_AUBE_MALICIOUS_PACKAGE)
            })
        }

        #[tokio::test]
        async fn an_answer_slower_than_the_wait_lets_the_install_continue() {
            let answer = std::future::pending::<Answer>();
            let result = verdict_within(
                answer,
                &AtomicBool::new(false),
                Some(Duration::from_millis(20)),
                |_| async { Ok(malicious_scan()) },
            )
            .await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn confirming_a_candidate_is_not_cut_short_by_the_wait() {
            let answer = std::future::ready::<Answer>(Ok(Ok(Default::default())));
            let result = verdict_within(
                answer,
                &AtomicBool::new(false),
                Some(Duration::from_millis(10)),
                |_| async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Ok(malicious_scan())
                },
            )
            .await;
            assert!(is_malicious_refusal(&result));
        }

        #[tokio::test]
        async fn a_candidate_seen_before_the_wait_ends_is_waited_for() {
            let seen = AtomicBool::new(false);
            let answer = async {
                // One batch names a candidate; another is still running
                // when the wait ends.
                seen.store(true, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok::<_, tokio::task::JoinError>(Ok(Default::default()))
            };
            let result =
                verdict_within(answer, &seen, Some(Duration::from_millis(10)), |_| async {
                    Ok(malicious_scan())
                })
                .await;
            assert!(is_malicious_refusal(&result));
        }

        #[tokio::test]
        async fn no_wait_waits_for_the_full_answer() {
            let answer = async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok::<_, tokio::task::JoinError>(Ok(Default::default()))
            };
            let result = verdict_within(answer, &AtomicBool::new(false), None, |_| async {
                Ok(malicious_scan())
            })
            .await;
            assert!(is_malicious_refusal(&result));
        }

        #[tokio::test]
        async fn a_failed_query_lets_the_install_continue() {
            let answer = std::future::ready::<Answer>(Ok(Err(SupplyChainError::Status(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            ))));
            let result = verdict_within(
                answer,
                &AtomicBool::new(false),
                Some(Duration::from_secs(1)),
                |_| async { Ok(malicious_scan()) },
            )
            .await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn a_clean_answer_clears_the_install() {
            let answer = std::future::ready::<Answer>(Ok(Ok(Default::default())));
            let result = verdict_within(
                answer,
                &AtomicBool::new(false),
                Some(Duration::from_secs(1)),
                |_| async { Ok(VersionedAdvisoryScan::default()) },
            )
            .await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn no_new_packages_means_no_query() {
            let pending = PendingOsvVerdict::start(Vec::new(), None);
            assert!(pending.query.is_none());
            assert!(pending.verdict().await.is_ok());
        }

        #[tokio::test]
        async fn the_name_gate_refusal_is_the_verdict() {
            let (gate, _task) = AddGateVerdict::spawn(async {
                Err(miette!(
                    code = ERR_AUBE_MALICIOUS_PACKAGE,
                    "refusing to add malicious package(s): evil"
                ))
            });
            let mut pending = PendingOsvVerdict::start(Vec::new(), None);
            let cleared = pending.cleared_flag();
            pending.wait_for_add_gate(gate.clone());
            assert!(is_malicious_refusal(&pending.verdict().await));
            assert!(!cleared.load(Ordering::Acquire));
            // The verdict took the refusal to report it; `aube add` still
            // learns the gate refused.
            assert!(matches!(gate.settle().await, AddGateSettled::Refused(None)));
        }

        #[tokio::test]
        async fn a_cleared_name_gate_lets_the_verdict_through() {
            let (gate, _task) = AddGateVerdict::spawn(async { Ok(OsvCleared::default()) });
            let mut pending = PendingOsvVerdict::start(Vec::new(), None);
            let cleared = pending.cleared_flag();
            pending.wait_for_add_gate(gate.clone());
            assert!(pending.verdict().await.is_ok());
            assert!(cleared.load(Ordering::Acquire));
            assert!(matches!(gate.settle().await, AddGateSettled::Cleared));
        }

        #[tokio::test]
        async fn every_waiter_sees_the_refusal_but_only_one_takes_it() {
            let (gate, _task) = AddGateVerdict::spawn(async {
                Err(miette!(
                    code = ERR_AUBE_MALICIOUS_PACKAGE,
                    "refusing to add malicious package(s): evil"
                ))
            });
            let first = gate.wait().await;
            assert!(is_malicious_refusal(&first.map(|_| ())));
            assert!(gate.wait().await.is_err());
            assert!(matches!(gate.settle().await, AddGateSettled::Refused(None)));
        }

        #[tokio::test]
        async fn a_stop_before_clearance_outlasts_a_later_clearance() {
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let (gate, task) = AddGateVerdict::spawn(async move {
                let _ = released.await;
                Ok(OsvCleared::default())
            });
            assert!(gate.stop());
            // The gate finishes clearing after the stop.
            release.send(()).unwrap();
            task.await.unwrap();
            assert!(gate.wait_cleared().await.is_err());
            assert!(gate.wait().await.is_err());
            assert!(gate.stop());
        }

        #[tokio::test]
        async fn a_stop_after_clearance_leaves_the_add_cleared() {
            let (gate, _task) = AddGateVerdict::spawn(async { Ok(OsvCleared::default()) });
            gate.wait().await.unwrap();
            assert!(!gate.stop());
            assert!(gate.wait_cleared().await.is_ok());
        }

        #[tokio::test]
        async fn a_stop_wakes_a_waiter_before_the_gate_answers() {
            let (gate, _task) = AddGateVerdict::spawn(std::future::pending());
            let waiter = tokio::spawn({
                let gate = gate.clone();
                async move { gate.wait_cleared().await }
            });
            tokio::task::yield_now().await;
            assert!(gate.stop());
            assert!(waiter.await.unwrap().is_err());
        }

        #[tokio::test]
        async fn a_name_gate_that_never_finished_counts_as_a_refusal() {
            let (gate, task) = AddGateVerdict::spawn(std::future::pending());
            drop(task);
            assert!(gate.wait().await.is_err());
        }

        #[test]
        fn provisional_clearance_covers_what_the_name_gate_asks_about() {
            let cleared = OsvCleared::provisional(
                &["react".to_string()],
                &[("nx".to_string(), "23.0.0".to_string())],
                None,
            );
            assert!(cleared.covers("react", "19.0.0"));
            assert!(cleared.covers("nx", "23.0.0"));
            assert!(!cleared.covers("nx", "23.0.1"));
            assert!(!cleared.covers("left-pad", "1.3.0"));
        }
    }
}
