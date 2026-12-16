//! Request hedging for registry GETs.
//!
//! A request that gets stuck on a dead or congested connection used to
//! hold its install hostage for the whole stall window (tarballs, 10 s)
//! or `fetchTimeout` (metadata, 5 min), while the same request on another
//! connection would have answered in tens of milliseconds. When a request
//! has no response headers after a delay derived from the time-to-headers
//! this client has observed, [`RegistryClient::send_hedged`] sends a
//! duplicate on another connection and keeps whichever answers first. The
//! other is dropped, which cancels it.
//!
//! Hedges are bounded twice so they cannot turn into a load spike that
//! gets the install throttled: at most [`MAX_HEDGES_IN_FLIGHT`] per kind
//! of request, and each one holds a permit from the [`AdaptiveLimit`] its
//! callers run under, registered with [`RegistryClient::set_hedge_limiter`].
//! Requests of a kind with no registered limiter are never hedged, so a
//! host that admits requests through its own limit never sees a duplicate
//! it did not account for. The hedge's permit is dropped without a signal,
//! so a hedge never feeds the limiter a latency sample or throttle of its
//! own; the caller's permit still records the outcome of the operation as
//! a whole.

use super::RegistryClient;
use aube_util::adaptive::{AdaptiveLimit, AdaptivePermit};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Which pool of requests a hedge belongs to. Metadata and tarballs keep
/// separate latency histories (a packument from the CDN edge answers on a
/// different schedule than a tarball) and are gated by different limiters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HedgeKind {
    /// Packument, version, and dist-tag GETs.
    Metadata,
    /// Tarball GETs.
    Tarball,
}

/// Hedge once a request has waited this many times the observed median
/// time-to-headers. Four medians sits well past the bulk of healthy
/// responses, so on a healthy network hedges are rare.
const P50_MULTIPLE: u32 = 4;

/// Samples needed before the median is trusted. Until then the delay is
/// twice the floor, which leaves room for the TLS handshakes of a cold
/// start.
const MIN_SAMPLES: u64 = 16;

/// Longest delay before a hedge. Past this the network is slow overall
/// rather than one connection being stuck, and a duplicate would only add
/// load.
const MAX_HEDGE_DELAY: Duration = Duration::from_secs(5);

/// Hedges allowed in flight at once for each [`HedgeKind`]. Each kind has
/// its own cap, so hedges waiting on a saturated tarball limiter cannot
/// keep a stalled packument from being hedged, or the other way round.
const MAX_HEDGES_IN_FLIGHT: usize = 8;

/// Time-to-headers histogram in quarter-octave buckets (each about 19%
/// wide) from 1 ms up, so recording is one atomic add and the median is a
/// scan of [`BUCKETS`] counters.
struct LatencyHistogram {
    counts: [AtomicU64; BUCKETS],
    total: AtomicU64,
}

const BUCKETS: usize = 64;
/// log2 of the lowest bucket bound, in microseconds (1024 µs).
const BASE_LOG2_US: f64 = 10.0;

impl LatencyHistogram {
    fn new() -> Self {
        Self {
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            total: AtomicU64::new(0),
        }
    }

    fn record(&self, sample: Duration) {
        let us = sample.as_micros().max(1) as f64;
        let idx = ((us.log2() - BASE_LOG2_US) * 4.0).floor();
        let idx = idx.clamp(0.0, (BUCKETS - 1) as f64) as usize;
        self.counts[idx].fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    /// Upper bound of the bucket holding the median, or `None` before
    /// [`MIN_SAMPLES`] samples.
    fn p50(&self) -> Option<Duration> {
        let total = self.total.load(Ordering::Relaxed);
        if total < MIN_SAMPLES {
            return None;
        }
        let half = total.div_ceil(2);
        let mut seen = 0;
        for (idx, count) in self.counts.iter().enumerate() {
            seen += count.load(Ordering::Relaxed);
            if seen >= half {
                let upper_log2 = BASE_LOG2_US + (idx + 1) as f64 / 4.0;
                return Some(Duration::from_micros(upper_log2.exp2() as u64));
            }
        }
        // Concurrent records can bump `total` before their bucket; the
        // top bucket is the honest answer then.
        Some(Duration::from_micros(
            (BASE_LOG2_US + BUCKETS as f64 / 4.0).exp2() as u64,
        ))
    }
}

struct Lane {
    ttfb: LatencyHistogram,
    limiter: std::sync::Mutex<Option<Arc<AdaptiveLimit>>>,
    in_flight: AtomicUsize,
}

impl Lane {
    fn new() -> Self {
        Self {
            ttfb: LatencyHistogram::new(),
            limiter: std::sync::Mutex::new(None),
            in_flight: AtomicUsize::new(0),
        }
    }

    fn limiter(&self) -> Option<Arc<AdaptiveLimit>> {
        self.limiter.lock().ok().and_then(|guard| guard.clone())
    }
}

/// Per-client hedging state.
pub(super) struct Hedger {
    metadata: Lane,
    tarball: Lane,
}

impl Hedger {
    pub(super) fn new() -> Self {
        Self {
            metadata: Lane::new(),
            tarball: Lane::new(),
        }
    }

    fn lane(&self, kind: HedgeKind) -> &Lane {
        match kind {
            HedgeKind::Metadata => &self.metadata,
            HedgeKind::Tarball => &self.tarball,
        }
    }

    /// How long a request waits for headers before it is hedged.
    fn delay(&self, kind: HedgeKind, floor: Duration) -> Duration {
        let ceiling = MAX_HEDGE_DELAY.max(floor);
        match self.lane(kind).ttfb.p50() {
            Some(p50) => (p50 * P50_MULTIPLE).clamp(floor, ceiling),
            None => (floor * 2).min(ceiling),
        }
    }

    /// Reserve room for one hedge, waiting for a permit from the lane's
    /// limiter. `None` when no limiter is registered or the in-flight cap
    /// is reached.
    async fn reserve(&self, kind: HedgeKind) -> Option<HedgeSlot<'_>> {
        let lane = self.lane(kind);
        let limiter = lane.limiter()?;
        lane.in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_HEDGES_IN_FLIGHT).then_some(n + 1)
            })
            .ok()?;
        let mut slot = HedgeSlot {
            in_flight: &lane.in_flight,
            _permit: None,
        };
        // The slot exists before the wait so a cancelled wait still gives
        // back its share of the in-flight cap.
        slot._permit = Some(limiter.acquire().await);
        // Hedging for this kind may have been turned off, or moved to
        // another limiter, while the hedge waited; it must not go out then.
        let current = lane.limiter()?;
        Arc::ptr_eq(&current, &limiter).then_some(slot)
    }
}

/// One hedge's share of the in-flight cap and of the caller's limiter.
/// Dropping it releases both; the limiter permit drops without a signal.
struct HedgeSlot<'a> {
    in_flight: &'a AtomicUsize,
    _permit: Option<AdaptivePermit>,
}

impl Drop for HedgeSlot<'_> {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl RegistryClient {
    /// Enable hedging for requests of `kind`, gated on `limiter`, the
    /// limiter whose permits the callers of this client hold while their
    /// requests run. Each hedge waits for, and holds, a permit of its own,
    /// so the duplicates never push the request count past the limiter's
    /// current limit. `None` turns hedging for `kind` off again; it is off
    /// until a limiter is registered.
    pub fn set_hedge_limiter(&self, kind: HedgeKind, limiter: Option<Arc<AdaptiveLimit>>) {
        if let Ok(mut slot) = self.hedger.lane(kind).limiter.lock() {
            *slot = limiter;
        }
    }

    /// Delay before a request of `kind` is hedged, or `None` when hedging
    /// is off, no limiter is registered for `kind`, or the stall window
    /// would end the wait first.
    fn hedge_delay(&self, kind: HedgeKind, stall: Option<Duration>) -> Option<Duration> {
        let floor = self.fetch_policy.hedge_floor()?;
        self.hedger.lane(kind).limiter()?;
        let delay = self.hedger.delay(kind, floor);
        match stall {
            Some(stall) if delay >= stall => None,
            _ => Some(delay),
        }
    }

    /// Send `primary`, and if its response headers have not arrived after
    /// the hedge delay, also send `hedge()` and return whichever response
    /// arrives first; the other request is dropped. `hedge` should build
    /// the same request on another connection.
    ///
    /// A transport error from one request waits for the other; if both
    /// fail the primary's error is returned. A response of any status
    /// wins, so a 429 or 5xx still reaches the caller's retry loop.
    /// Returns `None` when neither has headers by the end of `stall`,
    /// counted from the first send; `None` for `stall` waits on the
    /// client's own timeouts.
    pub(super) async fn send_hedged<H>(
        &self,
        kind: HedgeKind,
        stall: Option<Duration>,
        label: &str,
        primary: reqwest::RequestBuilder,
        hedge: H,
    ) -> Option<Result<reqwest::Response, reqwest::Error>>
    where
        H: FnOnce() -> reqwest::RequestBuilder,
    {
        let started = Instant::now();
        // Fix the stall deadline now: an `async` block would only start its
        // timer when first polled, which is after the hedge delay.
        let stall_deadline = stall.map(|stall| tokio::time::Instant::now() + stall);
        let backstop = async {
            match stall_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(backstop);
        let primary = primary.send();
        tokio::pin!(primary);

        let Some(delay) = self.hedge_delay(kind, stall) else {
            return tokio::select! {
                result = &mut primary => Some(self.observed(kind, started, result)),
                () = &mut backstop => None,
            };
        };
        tokio::select! {
            biased;
            result = &mut primary => return Some(self.observed(kind, started, result)),
            () = tokio::time::sleep(delay) => {}
        }

        // Still no headers: reserve room for a hedge while the primary
        // keeps racing, so a primary that answers meanwhile wins outright.
        let slot = tokio::select! {
            biased;
            result = &mut primary => return Some(self.observed(kind, started, result)),
            () = &mut backstop => return None,
            slot = self.hedger.reserve(kind) => slot,
        };
        let Some(slot) = slot else {
            return tokio::select! {
                result = &mut primary => Some(self.observed(kind, started, result)),
                () = &mut backstop => None,
            };
        };

        // Tarball labels are raw URLs that may carry credentials.
        let label = aube_util::url::redact_url(label);
        let label = label.as_str();
        tracing::debug!(
            ?kind,
            delay_ms = delay.as_millis() as u64,
            label,
            "hedging request that has no response yet",
        );
        aube_util::diag::event_lazy(
            aube_util::diag::Category::Registry,
            "request_hedged",
            started.elapsed(),
            || {
                format!(
                    r#"{{"kind":"{kind:?}","delay_ms":{},"label":{}}}"#,
                    delay.as_millis(),
                    aube_util::diag::jstr(label)
                )
            },
        );
        let hedge_started = Instant::now();
        // A tarball hedge goes out on the unpooled client when retries have
        // built it, and otherwise on another pooled HTTP/1.1 connection: the
        // stuck request holds its own, so the pool cannot hand it out.
        let hedged = hedge().send();
        tokio::pin!(hedged);

        // Held while the hedge is on the wire, and given back as soon as it
        // fails so its permit and cap share cover no idle wait.
        let mut slot = Some(slot);
        let mut primary_err = None;
        let mut hedge_failed = false;
        loop {
            tokio::select! {
                result = &mut primary, if primary_err.is_none() => match result {
                    Ok(resp) => return Some(self.observed(kind, started, Ok(resp))),
                    Err(err) if hedge_failed => return Some(Err(err)),
                    Err(err) => primary_err = Some(err),
                },
                result = &mut hedged, if !hedge_failed => match result {
                    Ok(resp) => {
                        tracing::debug!(?kind, label, "hedged request answered first");
                        return Some(self.observed(kind, hedge_started, Ok(resp)));
                    }
                    Err(err) => match primary_err.take() {
                        Some(primary_err) => return Some(Err(primary_err)),
                        None => {
                            tracing::debug!(
                                ?kind,
                                label,
                                error = %crate::format_http_error(&err),
                                "hedged request failed; waiting on the original",
                            );
                            hedge_failed = true;
                            drop(slot.take());
                        }
                    },
                },
                () = &mut backstop => return None,
            }
        }
    }

    /// Fold a response's time-to-headers into the hedge delay.
    fn observed(
        &self,
        kind: HedgeKind,
        started: Instant,
        result: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<reqwest::Response, reqwest::Error> {
        if result.is_ok() {
            self.hedger.lane(kind).ttfb.record(started.elapsed());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_needs_enough_samples() {
        let h = LatencyHistogram::new();
        for _ in 0..MIN_SAMPLES - 1 {
            h.record(Duration::from_millis(50));
        }
        assert_eq!(h.p50(), None);
        h.record(Duration::from_millis(50));
        let p50 = h.p50().expect("enough samples");
        // Bucket upper bound: within one quarter-octave above the sample.
        assert!(p50 >= Duration::from_millis(50), "{p50:?}");
        assert!(p50 < Duration::from_millis(60), "{p50:?}");
    }

    #[test]
    fn median_ignores_a_slow_tail() {
        let h = LatencyHistogram::new();
        for _ in 0..30 {
            h.record(Duration::from_millis(80));
        }
        for _ in 0..10 {
            h.record(Duration::from_secs(10));
        }
        let p50 = h.p50().expect("enough samples");
        assert!(p50 < Duration::from_millis(100), "{p50:?}");
    }

    #[test]
    fn delay_is_a_multiple_of_the_median_within_bounds() {
        let floor = Duration::from_millis(750);
        let hedger = Hedger::new();
        assert_eq!(hedger.delay(HedgeKind::Tarball, floor), floor * 2);

        for _ in 0..MIN_SAMPLES {
            hedger.tarball.ttfb.record(Duration::from_millis(400));
        }
        let delay = hedger.delay(HedgeKind::Tarball, floor);
        assert!(delay >= Duration::from_millis(1600), "{delay:?}");
        assert!(delay < Duration::from_millis(1950), "{delay:?}");
        // Lanes keep separate histories.
        assert_eq!(hedger.delay(HedgeKind::Metadata, floor), floor * 2);

        let fast = Hedger::new();
        for _ in 0..MIN_SAMPLES {
            fast.metadata.ttfb.record(Duration::from_millis(20));
        }
        assert_eq!(fast.delay(HedgeKind::Metadata, floor), floor);

        let slow = Hedger::new();
        for _ in 0..MIN_SAMPLES {
            slow.metadata.ttfb.record(Duration::from_secs(3));
        }
        assert_eq!(slow.delay(HedgeKind::Metadata, floor), MAX_HEDGE_DELAY);
    }

    #[tokio::test]
    async fn hedges_are_capped_and_hold_a_limiter_permit() {
        let hedger = Hedger::new();
        let limiter = AdaptiveLimit::new(64, 1, 64);
        *hedger.tarball.limiter.lock().unwrap() = Some(Arc::clone(&limiter));
        let mut slots = Vec::new();
        for _ in 0..MAX_HEDGES_IN_FLIGHT {
            slots.push(hedger.reserve(HedgeKind::Tarball).await.expect("room"));
        }
        assert_eq!(limiter.inflight(), MAX_HEDGES_IN_FLIGHT);
        assert!(hedger.reserve(HedgeKind::Tarball).await.is_none());
        // The other kind keeps its own room.
        *hedger.metadata.limiter.lock().unwrap() = Some(AdaptiveLimit::new(64, 1, 64));
        assert!(hedger.reserve(HedgeKind::Metadata).await.is_some());
        *hedger.metadata.limiter.lock().unwrap() = None;
        slots.clear();
        assert_eq!(limiter.inflight(), 0);
        // No limiter, no hedges.
        assert!(hedger.reserve(HedgeKind::Metadata).await.is_none());
    }

    #[tokio::test]
    async fn a_hedge_waiting_for_a_permit_is_dropped_when_hedging_is_turned_off() {
        let hedger = Hedger::new();
        let limiter = AdaptiveLimit::new(1, 1, 1);
        *hedger.tarball.limiter.lock().unwrap() = Some(Arc::clone(&limiter));
        let held = limiter.acquire().await;
        let waiting = hedger.reserve(HedgeKind::Tarball);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "the hedge waits for the held permit"
        );
        *hedger.tarball.limiter.lock().unwrap() = None;
        drop(held);
        assert!(waiting.await.is_none());
        assert_eq!(limiter.inflight(), 0);
        assert_eq!(hedger.tarball.in_flight.load(Ordering::Relaxed), 0);
    }
}
