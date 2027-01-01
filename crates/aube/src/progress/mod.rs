//! Install-time progress UI built on top of `clx::progress`.
//!
//! Two modes live behind one API so call sites in `install::run` stay the same:
//!
//! * **TTY** — an animated clx bar: a root row with overall counts plus
//!   transient child rows for in-flight tarball fetches. Children collapse on
//!   completion, so the display stays bounded even though the pipeline
//!   resolves → fetches → links concurrently.
//! * **Append-only** — lines safe for GitHub Actions and plain pipes: a
//!   single repeating pnpm-style `Progress:` line emitted on a ~2s
//!   heartbeat, showing `resolved` / `reused` / `downloaded` plus the byte
//!   total for the downloaded set. The heartbeat only prints when something
//!   actually advanced, so a fast install stays quiet and a slow one shows
//!   exactly *why* it's slow (network-bound vs linker-bound). No phase noise,
//!   no child rows, no redraws.
//!
//! `try_new` picks the mode: TTY on an interactive stderr, append-only on a
//! pipe, or append-only when `is_ci::cached()` detects a known CI environment
//! (Buildkite, GitHub Actions, etc.) even if stderr looks like a TTY — those
//! systems allocate a PTY so tools emit colors, but their log capturers strip
//! cursor-control escapes and each animation frame lands as its own log line.
//! The ~2s heartbeat is the right shape for that.
//! It returns `None` only when clx has been forced into text mode
//! (`--silent`, `-v`, `--reporter=append-only|ndjson`) — those modes own
//! their own output and we stay out of the way.

mod ci;
#[cfg(unix)]
pub(crate) mod hosted;
mod render;
mod terminal_restore;

pub(crate) use render::format_bytes;
pub(crate) use terminal_restore::restore_now as restore_terminal_now;

use crate::commands::install::{
    InstallEvent, InstallOutputMode, InstallPhase, InstallProgressSnapshot, InstallReporter,
};
use ci::{CiState, format_duration};
use clx::progress::{
    ProgressJob, ProgressJobBuilder, ProgressJobDoneBehavior, ProgressOutput, ProgressStatus,
};
use clx::style;
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Cap on the number of simultaneously-visible per-package fetch rows
/// in TTY mode. Bursts above this are collapsed into a single overflow
/// row labeled "N more packages…" so the animated display stays
/// bounded on installs that fan out hundreds of tarball fetches at
/// once.
const TTY_MAX_VISIBLE_FETCH_ROWS: usize = 5;

/// Fixed denominator clx's `{{progress_bar}}` is held at in TTY mode.
/// We don't drive clx's progress_current/progress_total with raw
/// package counts because the unified-bar formula needs sub-package
/// precision (resolving fills 20% of the bar, which on a 1230-package
/// install is < 1 package per cell). Encoding the unified-progress
/// fraction as `progress_current / TTY_BAR_SCALE` gives clx 10 000
/// steps to interpolate over — more than enough for the flex-rendered
/// bar to look smooth at any terminal width. The cur/total label is
/// owned separately via the `count` prop so the scaled denominator
/// never leaks into the user-facing text.
const TTY_BAR_SCALE: usize = 10_000;

fn overflow_fetch_label(count: usize) -> String {
    let word = pluralizer::pluralize("package", count as isize, false);
    format!("{count} more {word}…")
}

/// Trim `reused` so `reused + downloaded <= total`. No-op when the
/// counters already fit. Called from `set_total` after a downward
/// rebase (post-`filter_graph`) so streamed-then-pruned credits don't
/// leave the numerator above the new denominator.
fn clamp_reused_to(reused: &AtomicUsize, downloaded: &AtomicUsize, total: usize) {
    let dl = downloaded.load(Ordering::Relaxed);
    let cap = total.saturating_sub(dl);
    let _ = reused.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        (cur > cap).then_some(cap)
    });
}

/// Whether the vendor attribution (`by jdx.dev`) may render into the banner.
/// The vendor tag is aube's own credit, so it shows only when the active
/// embedder is standalone aube; any other embedder suppresses it, so the
/// engine's vendor brand never leaks into a host's user-facing install output.
/// Keyed on name matching standalone aube's, since `embedder()` returns a
/// copied profile with no stable pointer to compare against `AUBE`. Takes the
/// caller's already-fetched profile so the banner resolves it once.
fn banner_vendor(id: &'static aube_util::Embedder) -> Option<&'static str> {
    if id.name == aube_util::AUBE.name {
        id.vendor
    } else {
        None
    }
}

/// Render the product banner — `<display_name> <VERSION>[ <vendor>]` —
/// used by the install-progress headers and the no-op/fast-mode
/// summaries. The optional vendor attribution is gated by
/// [`banner_vendor`] so the engine's brand never leaks into an
/// embedder's install output. Trailing `suffix` (already styled) is
/// appended verbatim — `" · ✓ msg"` for the summary lines, empty for
/// the bare header.
fn product_banner(suffix: &str) -> String {
    let id = aube_util::embedder();
    match banner_vendor(id) {
        Some(vendor) => format!(
            "{} {} {}{suffix}",
            style::emagenta(id.display_name).bold(),
            style::edim(crate::version::VERSION.as_str()),
            style::edim(vendor),
        ),
        None => format!(
            "{} {}{suffix}",
            style::emagenta(id.display_name).bold(),
            style::edim(crate::version::VERSION.as_str()),
        ),
    }
}

/// Build the standard `<product banner> · <msg>` one-line header used
/// by the no-op and fast-mode summaries. Centralizes the header shape
/// so the install-finished, already-up-to-date, and fast-mode-summary
/// paths all read consistently.
pub(crate) fn aube_prefix_line(msg: &str) -> String {
    product_banner(&format!(" {} {msg}", style::edim("·")))
}

/// Install-time progress UI. Cheap to clone (internally `Arc`).
pub struct InstallProgress {
    mode: Mode,
    /// Per-dep_path `unpacked_size` values captured during streaming
    /// resolve. The running `estimated_bytes` total is the sum, but
    /// `filter_graph` later prunes platform-mismatched optionals from
    /// `graph.packages` — leaving that pruned size still folded into
    /// the estimate would overstate the `~13.8 MB` segment. The post-
    /// `filter_graph` reconcile walks the surviving dep_paths through
    /// this map and resets the estimate to the survivors' sum. `Mutex`
    /// is fine: the streaming pass is the only writer and the
    /// reconcile reads once at the phase boundary.
    unpacked_sizes: Arc<Mutex<HashMap<String, u64>>>,
    /// Whether this handle is the one `try_new` built, as opposed to a
    /// clone handed to a spawned task. Only the original tears the TTY
    /// display down in `Drop` (see the `Drop` impl for why a refcount
    /// can't decide that here).
    owns_display: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum TtyFinishBehavior {
    Preserve,
    Clear,
}

#[derive(Clone)]
enum Mode {
    Tty {
        root: Arc<ProgressJob>,
        /// Set after explicit finish so Drop does not later clear the
        /// terminal rows that the success path intentionally preserved.
        finished: Arc<AtomicBool>,
        /// Our own mirror of the denominator so `inc_total` can atomically
        /// fetch-add without racing a concurrent reader/writer through clx's
        /// separate `overall_progress()` / `progress_total()` calls.
        total: Arc<AtomicUsize>,
        /// Resolving-phase denominator hint. Seeded from any lockfile
        /// on disk before resolution starts and raised by the
        /// resolver's BFS-frontier signal during resolution.
        /// `fetch_max` semantics keep it from ever shrinking. Drives
        /// the resolving-slice fill via the shared
        /// [`render::unified_progress`] math — the clx
        /// `{{progress_bar}}` template reads `progress_current` /
        /// `progress_total`, which `refresh_tty_bar` scales to encode
        /// the unified-progress fraction.
        target_total: Arc<AtomicUsize>,
        /// Mirror of cumulative reused-package count so the TTY bar can
        /// recompute the live numerator without taking a round-trip
        /// through clx's progress accessors.
        reused: Arc<AtomicUsize>,
        /// Mirror of cumulative downloaded-package count for the same
        /// reason.
        downloaded: Arc<AtomicUsize>,
        /// Phase number: 0=init, 1=resolving, 2=fetching, 3=linking. Used
        /// by the rate / ETA props to gate display to the fetching
        /// window and switch to the `linking` label in phase 3.
        phase_num: Arc<AtomicUsize>,
        /// Cumulative downloaded bytes. Fed into the transfer-rate
        /// calculation displayed in the TTY bar's `rate` prop.
        downloaded_bytes: Arc<AtomicU64>,
        /// Running sum of `dist.unpackedSize` from packuments seen
        /// during the streaming resolve. `0` on the lockfile fast path.
        /// The bar's `bytes` prop renders `4.2 MB / ~13.8 MB` when this
        /// is set; otherwise just `4.2 MB`.
        estimated_bytes: Arc<AtomicU64>,
        /// Captured the first time `set_phase("fetching")` is called.
        /// Used as the rate denominator so the displayed throughput
        /// measures the fetch window only, not `bytes / (resolve_time +
        /// fetch_time)`.
        fetch_start: Arc<OnceLock<Instant>>,
        /// Snapshot of `reused + downloaded` at the moment
        /// `set_phase("fetching")` first fires. Used as the baseline
        /// for the fetch-window ETA so the displayed estimate
        /// reflects per-package throughput *during fetching*, not the
        /// install-elapsed denominator. `usize::MAX` sentinel = "not
        /// captured yet"; render falls back to `ETA …`.
        completed_at_fetch_start: Arc<AtomicUsize>,
        /// Bounded visible-fetch-row bookkeeping. `visible` is the count
        /// of live per-package child rows (capped at
        /// `TTY_MAX_VISIBLE_FETCH_ROWS`); `overflow` is the count of
        /// in-flight fetches folded into the single overflow row. The
        /// overflow row itself is lazily added on first overspill and
        /// retained for the rest of the install.
        fetch_state: Arc<Mutex<FetchState>>,
    },
    Ci(Arc<CiState>),
    Events(Arc<EventState>),
}

struct EventState {
    reporter: Arc<dyn InstallReporter>,
    phase: AtomicUsize,
    resolved: AtomicUsize,
    total: AtomicUsize,
    reused: AtomicUsize,
    downloaded: AtomicUsize,
    downloaded_bytes: AtomicU64,
    estimated_bytes: AtomicU64,
}

impl EventState {
    fn phase(&self) -> Option<InstallPhase> {
        match self.phase.load(Ordering::Relaxed) {
            1 => Some(InstallPhase::Resolving),
            2 => Some(InstallPhase::Fetching),
            3 => Some(InstallPhase::Linking),
            4 => Some(InstallPhase::Complete),
            _ => None,
        }
    }

    fn report_progress(&self) {
        self.reporter
            .report(InstallEvent::Progress(InstallProgressSnapshot {
                phase: self.phase(),
                resolved: self.resolved.load(Ordering::Relaxed),
                total: self.total.load(Ordering::Relaxed),
                reused: self.reused.load(Ordering::Relaxed),
                downloaded: self.downloaded.load(Ordering::Relaxed),
                downloaded_bytes: self.downloaded_bytes.load(Ordering::Relaxed),
                estimated_bytes: self.estimated_bytes.load(Ordering::Relaxed),
            }));
    }
}

struct FetchState {
    visible: usize,
    overflow: usize,
    overflow_row: Option<Arc<ProgressJob>>,
}

impl Clone for InstallProgress {
    /// CI mode tracks its own "alive clones" refcount instead of relying on
    /// `Arc::strong_count`, because the heartbeat thread owns an `Arc<CiState>`
    /// for the entire run and would otherwise pin `strong_count ≥ 2` — defeating
    /// the `== 1` shutdown check in `Drop`.
    ///
    /// TTY mode doesn't count at all: a clone is never the display owner, so
    /// tearing the renderer down stays the original handle's job.
    fn clone(&self) -> Self {
        if let Mode::Ci(s) = &self.mode {
            s.alive.fetch_add(1, Ordering::Relaxed);
        }
        Self {
            mode: self.mode.clone(),
            unpacked_sizes: self.unpacked_sizes.clone(),
            owns_display: false,
        }
    }
}

/// Holds the terminal-restore duties for one TTY display and hands them back
/// when it drops.
///
/// The hold belongs to the *display*, not to a handle on it: `new_tty` takes
/// one, and exactly one release follows it — from whichever of `finish` or the
/// owning handle's `Drop` runs first. The shared `finished` flag is what makes
/// those mutually exclusive, so a clone calling `finish` releases the
/// display's own hold rather than one it never took, and the owner's later
/// `Drop` sees the flag set and does nothing. `Drop` checks `owns_display` for
/// an unrelated reason: clones drop routinely while the install is still
/// running, and only the owner's drop means the display is over.
///
/// The hand-back has to survive an unwind, not just a normal return: the
/// repaint and clx teardown that precede it can panic, and `aube-ffi` /
/// `aube-node` build with `panic = "unwind"` and catch at their boundary, so
/// the host keeps running. Releasing from a `Drop` means such a host doesn't
/// keep aube's signal handlers — or a stuck holder count — for the rest of
/// its life.
struct TerminalRestoreHold;

impl Drop for TerminalRestoreHold {
    fn drop(&mut self) {
        terminal_restore::disarm();
    }
}

impl InstallProgress {
    /// Construct a new install progress UI, or `None` if progress should be
    /// disabled (clx text mode — i.e. `--silent`, `-v`, or a line-oriented
    /// reporter that owns its own output).
    pub fn try_new() -> Option<Self> {
        let control = crate::commands::install::control::current();
        match control.output_mode() {
            InstallOutputMode::Events => return Some(Self::new_events(control.reporter()?)),
            InstallOutputMode::Silent => return None,
            InstallOutputMode::Human => {}
        }
        if clx::progress::output() == ProgressOutput::Text {
            return None;
        }
        // Prefer append-only mode whenever we're in a known CI environment
        // (`is_ci` checks `CI`, `BUILDKITE`, `GITHUB_ACTIONS`, and friends),
        // even when stderr looks like a TTY. Most CI runners allocate a PTY
        // so child processes emit colors, which makes `is_terminal()` return
        // true — but the log capturer then strips cursor-control escapes and
        // each animation frame becomes its own log line, flooding the build
        // log with thousands of near-duplicate spinner rows. The 2s heartbeat
        // is the right shape there. `--reporter=append-only` forces the same
        // mode on demand in an interactive terminal.
        if std::io::stderr().is_terminal() && !is_ci::cached() {
            Some(Self::new_tty())
        } else {
            Some(Self::new_ci())
        }
    }

    #[cfg(unix)]
    fn hosted_enabled() -> bool {
        clx::progress::pipe::attached()
            && matches!(
                crate::commands::install::control::current().output_mode(),
                InstallOutputMode::Human
            )
    }

    /// A verified warm install returns before creating the live reporter.
    #[cfg(unix)]
    pub(crate) fn report_cached(total: usize) {
        use clx::progress::pipe::{Completion, Worker};
        if Self::hosted_enabled()
            && let Some(job) = Worker::start("aube install")
        {
            let _ = job.report(
                "already up to date",
                [
                    ("reused".into(), total as u64),
                    ("downloaded".into(), 0),
                    ("downloaded_bytes".into(), 0),
                ]
                .into(),
            );
            job.finish(Completion::Cached);
        }
    }

    #[cfg(unix)]
    pub(crate) fn for_install(host: &mut Option<Arc<hosted::Hosted>>) -> Option<Self> {
        if Self::hosted_enabled() {
            let reporter = host.insert(Arc::new(hosted::Hosted::new()));
            return Some(Self::new_events(reporter.clone()));
        }
        Self::try_new()
    }

    fn new_events(reporter: Arc<dyn InstallReporter>) -> Self {
        Self {
            mode: Mode::Events(Arc::new(EventState {
                reporter,
                phase: AtomicUsize::new(0),
                resolved: AtomicUsize::new(0),
                total: AtomicUsize::new(0),
                reused: AtomicUsize::new(0),
                downloaded: AtomicUsize::new(0),
                downloaded_bytes: AtomicU64::new(0),
                estimated_bytes: AtomicU64::new(0),
            })),
            unpacked_sizes: Arc::new(Mutex::new(HashMap::new())),
            owns_display: true,
        }
    }

    fn new_tty() -> Self {
        // Colored header: magenta bold display name, dim version, dim
        // vendor. Mirrors the `mise VERSION by @jdx` / `hk VERSION by
        // @jdx` convention for visual parity across the trio. The vendor
        // attribution renders only for standalone aube (see
        // `product_banner`); an embedder drops it so the engine brand
        // never leaks into the host's install output.
        let header = product_banner("");
        // Layout: header, animated bar, count segment, optional bytes
        // segment (running download, with `/ ~estimated` when
        // available), phase-gated rate, ETA. Mirrors the CI-mode
        // label segment-for-segment so both modes show the same
        // information. `{{count}}` is a custom prop populated by
        // `refresh_tty_bar` (using the shared
        // [`render::count_segment`] helper) so the cur/total shape
        // matches CI exactly — phase-conditional, suppressed-slash
        // during resolving-without-an-estimate, and so on. The clx
        // built-in `{{cur}}/{{total}}` is bypassed because
        // `progress_total` is held at `TTY_BAR_SCALE` to encode the
        // unified-progress fraction in the bar, which would otherwise
        // leak into the label as the scaled denominator.
        // Ctrl-C (or a SIGTERM from a supervisor) kills aube outright, so the
        // renderer's own teardown never runs and the terminal keeps the
        // hidden cursor and the taskbar indicator the bar set. Armed for as
        // long as the bar owns the terminal, disarmed by `finish` / `Drop`.
        terminal_restore::arm();
        // Nothing below is expected to panic — it is clx builder calls and
        // allocations — but if it did there would be no `InstallProgress` for
        // `finish` or `Drop` to release the hold through, and an embedding
        // host that caught the unwind would keep aube's handlers for good.
        // The guard covers that; `forget` defuses it once the value exists
        // and owns the hold itself.
        let hold = TerminalRestoreHold;
        let root = ProgressJobBuilder::new()
            .body(
                "{{aube}}{{phase}}  {{progress_bar(flex=true)}} {{count}}{{bytes}}{{rate}}{{eta}}",
            )
            .body_text(Some("{{aube}}{{phase}} {{count}}{{bytes}}{{rate}}{{eta}}"))
            .prop("aube", &header)
            .prop("phase", "")
            .prop("count", "")
            .prop("bytes", "")
            .prop("rate", "")
            .prop("eta", "")
            .progress_current(0)
            .progress_total(TTY_BAR_SCALE)
            .on_done(ProgressJobDoneBehavior::Collapse)
            .start();
        let display = Self {
            mode: Mode::Tty {
                root,
                finished: Arc::new(AtomicBool::new(false)),
                total: Arc::new(AtomicUsize::new(0)),
                target_total: Arc::new(AtomicUsize::new(0)),
                reused: Arc::new(AtomicUsize::new(0)),
                downloaded: Arc::new(AtomicUsize::new(0)),
                phase_num: Arc::new(AtomicUsize::new(0)),
                downloaded_bytes: Arc::new(AtomicU64::new(0)),
                estimated_bytes: Arc::new(AtomicU64::new(0)),
                fetch_start: Arc::new(OnceLock::new()),
                completed_at_fetch_start: Arc::new(AtomicUsize::new(usize::MAX)),
                fetch_state: Arc::new(Mutex::new(FetchState {
                    visible: 0,
                    overflow: 0,
                    overflow_row: None,
                })),
            },
            unpacked_sizes: Arc::new(Mutex::new(HashMap::new())),
            owns_display: true,
        };
        std::mem::forget(hold);
        display
    }

    fn new_ci() -> Self {
        // Header + first progress line are deferred to the first heartbeat
        // tick (see `CiState::spawn_heartbeat`). A fast install that
        // finishes before the 2s heartbeat interval therefore prints
        // nothing at all — no header, no bar, no summary — which is what
        // we want for the no-op and near-no-op cases.
        let state = Arc::new(CiState::new());
        CiState::spawn_heartbeat(&state);
        Self {
            mode: Mode::Ci(state),
            unpacked_sizes: Arc::new(Mutex::new(HashMap::new())),
            owns_display: true,
        }
    }

    /// Raise the resolving-phase denominator floor. Only ever
    /// increases the displayed total — a smaller `n` is silently
    /// ignored. Used by the install command to seed the resolving bar
    /// from any lockfile on disk and to surface the resolver's
    /// BFS-frontier high-water mark while resolution is in flight,
    /// so phase 1 renders a real bar instead of the empty-bar
    /// placeholder. No-op once resolution finishes — phase 2+ reads
    /// the actual count via `total` (set by [`set_total`]).
    pub fn set_total_floor(&self, n: usize) {
        match &self.mode {
            Mode::Tty { target_total, .. } => {
                target_total.fetch_max(n, Ordering::Relaxed);
                self.refresh_tty_bar();
            }
            Mode::Ci(s) => {
                s.target_total.fetch_max(n, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                s.total.fetch_max(n, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// Set the total (`resolved`) package count. Safe to call repeatedly.
    ///
    /// When this lowers the denominator (e.g. `filter_graph` just
    /// pruned platform-mismatched optionals after the streaming fetch
    /// already credited some of them), trim the `reused` numerator down
    /// so `reused + downloaded <= total`. Without this the final
    /// summary reports `reused N > resolved M` and the CI heartbeat
    /// trips `WARN_AUBE_PROGRESS_OVERFLOW` on a purely cosmetic
    /// inconsistency. Reused is the one trimmed (not downloaded)
    /// because registry tarballs are deferred at stream-time, so only
    /// the local-source / cached path can overshoot; downloaded
    /// reflects real network work and stays untouched.
    pub fn set_total(&self, total: usize) {
        match &self.mode {
            Mode::Tty {
                total: t,
                reused,
                downloaded,
                ..
            } => {
                t.store(total, Ordering::Relaxed);
                clamp_reused_to(reused, downloaded, total);
                // Refresh *after* clamping so the bar/count label
                // pick up the corrected numerator on the same tick
                // the denominator drops.
                self.refresh_tty_bar();
                self.refresh_eta();
            }
            Mode::Ci(s) => {
                s.resolved.store(total, Ordering::Relaxed);
                clamp_reused_to(&s.reused, &s.downloaded, total);
            }
            Mode::Events(s) => {
                s.resolved.store(total, Ordering::Relaxed);
                s.total.store(total, Ordering::Relaxed);
                clamp_reused_to(&s.reused, &s.downloaded, total);
                s.report_progress();
            }
        }
    }

    /// Atomically bump the total (`resolved`) by `n` packages.
    pub fn inc_total(&self, n: usize) {
        match &self.mode {
            Mode::Tty { total, .. } => {
                total.fetch_add(n, Ordering::Relaxed);
                self.refresh_tty_bar();
                self.refresh_eta();
            }
            Mode::Ci(s) => {
                s.resolved.fetch_add(n, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                let resolved = s.resolved.fetch_add(n, Ordering::Relaxed) + n;
                s.total.fetch_max(resolved, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// Add `bytes` to the running estimated-total-download counter
    /// and record the per-`dep_path` contribution. Fed from
    /// `dist.unpackedSize` as resolver streams in packuments;
    /// surfaces as the `/ ~13.8 MB` suffix on the bytes segment so
    /// users have a sense of total install scope before the fetch
    /// finishes.
    ///
    /// The `dep_path` map lets [`reconcile_estimated_bytes`] later
    /// subtract platform-mismatched optionals that `filter_graph`
    /// drops, so the displayed estimate doesn't overstate the install
    /// size by the dropped-optionals' unpacked sizes. No-op when the
    /// packument lacks the field.
    pub fn inc_estimated_bytes(&self, dep_path: &str, bytes: u64) {
        // Streaming resolver should only see each dep_path once, but
        // a defensive duplicate stream would otherwise have the map
        // overwrite cleanly while the atomic running total
        // double-counts (the next `reconcile_estimated_bytes` would
        // re-sync from the map, but the bar would display an
        // inflated estimate in the meantime). Add only the *delta*
        // between the new value and any prior recorded value, so the
        // atomic stays in lockstep with the map.
        let prior = self
            .unpacked_sizes
            .lock()
            .unwrap()
            .insert(dep_path.to_string(), bytes)
            .unwrap_or(0);
        match &self.mode {
            Mode::Tty {
                estimated_bytes, ..
            } => {
                if prior > 0 {
                    estimated_bytes.fetch_sub(prior, Ordering::Relaxed);
                }
                estimated_bytes.fetch_add(bytes, Ordering::Relaxed);
                self.refresh_bytes_segment();
            }
            Mode::Ci(s) => {
                if prior > 0 {
                    s.estimated_bytes.fetch_sub(prior, Ordering::Relaxed);
                }
                s.estimated_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                if prior > 0 {
                    s.estimated_bytes.fetch_sub(prior, Ordering::Relaxed);
                }
                s.estimated_bytes.fetch_add(bytes, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// Recompute the estimated-total-download from the surviving set
    /// of dep_paths after `filter_graph` has pruned the resolver
    /// graph. Called from `install::run` once filtering completes —
    /// the running sum from `inc_estimated_bytes` includes platform-
    /// mismatched optionals that `filter_graph` just dropped, and
    /// without this reconcile the `~X MB` segment would overcount by
    /// their cumulative size. Mirrors the `set_total(graph.packages.len())`
    /// reconcile applied to the package denominator at the same site.
    pub fn reconcile_estimated_bytes<I, S>(&self, surviving_dep_paths: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let map = self.unpacked_sizes.lock().unwrap();
        let sum: u64 = surviving_dep_paths
            .into_iter()
            .filter_map(|k| map.get(k.as_ref()).copied())
            .sum();
        drop(map);
        match &self.mode {
            Mode::Tty {
                estimated_bytes, ..
            } => {
                estimated_bytes.store(sum, Ordering::Relaxed);
                self.refresh_bytes_segment();
            }
            Mode::Ci(s) => {
                s.estimated_bytes.store(sum, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                s.estimated_bytes.store(sum, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// Set the phase label shown to the right of the header (e.g. "resolving",
    /// "fetching", "linking"). Empty string clears it.
    pub fn set_phase(&self, phase: &str) {
        match &self.mode {
            Mode::Tty {
                root,
                phase_num,
                fetch_start,
                reused,
                downloaded,
                completed_at_fetch_start,
                ..
            } => {
                if phase.is_empty() {
                    root.prop("phase", "");
                } else {
                    // Single cyan accent across phases so the phase
                    // word reads as a status label, not a severity
                    // signal. Yellow used to flag `resolving` which
                    // reads like a warning in a terminal palette.
                    let colored_phase = match phase {
                        "resolving" | "linking" => style::ecyan(phase).to_string(),
                        _ => style::edim(phase).to_string(),
                    };
                    root.prop("phase", &format!(" {} {}", style::edim("—"), colored_phase));
                }
                let n = match phase {
                    "resolving" => 1,
                    "fetching" => 2,
                    "linking" => 3,
                    _ => 0,
                };
                phase_num.store(n, Ordering::Relaxed);
                if n == 2 {
                    // Seed the rate denominator on the fetching transition.
                    // First-writer-wins; repeated calls are no-ops.
                    let _ = fetch_start.set(Instant::now());
                    // Capture the completion baseline so the ETA divides
                    // remaining work by *fetch-window* throughput, not by
                    // total install elapsed (which would inflate the
                    // estimate when resolve was slow). `compare_exchange`
                    // matches `fetch_start` first-writer-wins.
                    let baseline =
                        reused.load(Ordering::Relaxed) + downloaded.load(Ordering::Relaxed);
                    let _ = completed_at_fetch_start.compare_exchange(
                        usize::MAX,
                        baseline,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                } else if n == 3 {
                    // Linking phase: rate / ETA aren't meaningful — the
                    // network's done, the linker work is dominated by
                    // filesystem ops on a fixed package count. Clear
                    // both props so the "linking" word reads cleanly.
                    root.prop("rate", "");
                    root.prop("eta", "");
                }
                self.refresh_bytes_segment();
                self.refresh_rate();
                self.refresh_eta();
                // Phase change shifts the unified-progress slice
                // (resolving → fetching crosses the
                // `RESOLVE_BAR_WEIGHT` boundary; fetching → linking
                // locks at 100%), so the bar + count label must
                // recompute even when no counter advanced this turn.
                self.refresh_tty_bar();
            }
            Mode::Ci(s) => s.set_phase(phase),
            Mode::Events(s) => {
                let (n, phase) = match phase {
                    "resolving" => (1, InstallPhase::Resolving),
                    "fetching" => (2, InstallPhase::Fetching),
                    "linking" => (3, InstallPhase::Linking),
                    "" => {
                        s.phase.store(0, Ordering::Relaxed);
                        s.report_progress();
                        return;
                    }
                    _ => return,
                };
                s.phase.store(n, Ordering::Relaxed);
                s.reporter.report(InstallEvent::Phase(phase));
                s.report_progress();
            }
        }
    }

    /// Credit `n` packages to the `reused` bucket: served from the global
    /// content-addressed store (cache hit) or materialized from a local
    /// `file:` / `link:` source — anything that didn't touch the network.
    pub fn inc_reused(&self, n: usize) {
        match &self.mode {
            Mode::Tty { reused, .. } => {
                reused.fetch_add(n, Ordering::Relaxed);
                self.refresh_tty_bar();
                self.refresh_eta();
            }
            Mode::Ci(s) => {
                s.reused.fetch_add(n, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                s.reused.fetch_add(n, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// Credit `bytes` to the downloaded-bytes total. Called once per
    /// tarball after the registry fetch completes, on top of the per-package
    /// increment that `FetchRow::drop` contributes to the downloaded count.
    ///
    /// In TTY mode this refreshes the bytes / rate / ETA props on the
    /// animated bar. In CI mode the heartbeat re-renders from the
    /// cumulative byte counter on each tick; here we just bump that
    /// counter.
    pub fn inc_downloaded_bytes(&self, bytes: u64) {
        match &self.mode {
            Mode::Tty {
                downloaded_bytes, ..
            } => {
                downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
                self.refresh_bytes_segment();
                self.refresh_rate();
                // The package counter that drives ETA only changes via
                // `inc_reused` and `FetchRow::drop`, but bytes landing
                // is the strongest signal that fetch-window throughput
                // is still alive — refresh ETA on every byte event so
                // it keeps ticking down through long-lived downloads
                // even when no new package completion has fired.
                self.refresh_eta();
            }
            Mode::Ci(s) => {
                s.downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Mode::Events(s) => {
                s.downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
                s.report_progress();
            }
        }
    }

    /// TTY-only: rebuild the `bytes` prop from the current downloaded /
    /// estimated counters. Picks shape based on what we know:
    ///   `4.2 MB / ~13.8 MB` when both are available, `4.2 MB` when
    /// TTY-only: recompute the bar fill + count label from the current
    /// TTY atomics and push them to clx. Shares the unified-progress
    /// math with CI mode via [`render::unified_progress`] and the
    /// count-segment shape via [`render::count_segment`], so a tweak
    /// to either lands in both renderers. clx's
    /// `progress_total`/`progress_current` are held at
    /// `TTY_BAR_SCALE / scaled-progress` to drive the flex-rendered
    /// bar; the user-facing cur/total label lives in the `count` prop
    /// so the scaled denominator never leaks into the text.
    fn refresh_tty_bar(&self) {
        let Mode::Tty {
            root,
            total,
            target_total,
            reused,
            downloaded,
            phase_num,
            ..
        } = &self.mode
        else {
            return;
        };
        refresh_tty_bar_from_atomics(root, total, target_total, reused, downloaded, phase_num);
    }

    ///   only the running total is, `~13.8 MB` when only the estimate
    ///   is, empty otherwise. CI mode does this inside the heartbeat
    ///   render — no per-call refresh needed there.
    fn refresh_bytes_segment(&self) {
        let Mode::Tty {
            root,
            downloaded_bytes,
            estimated_bytes,
            total,
            downloaded,
            reused,
            phase_num,
            ..
        } = &self.mode
        else {
            return;
        };
        let bytes = downloaded_bytes.load(Ordering::Relaxed);
        // `estimated_bytes` is the raw `unpackedSize` sum; route it
        // through `estimated_total_download` to convert to the same
        // compressed-tarball units that `bytes` is in *and* blend in
        // the observed bytes-per-package average so the displayed
        // estimate converges to the real total as the install
        // progresses. CI mode does the same conversion inside its
        // render path.
        let estimated_unpacked = estimated_bytes.load(Ordering::Relaxed);
        // `total` here is the same atomic CI mode exposes as
        // `snap.resolved` — both grow as BFS resolution streams in
        // new packages. Use it directly as the "expected to download"
        // denominator so both render paths feed
        // `estimated_total_download` the same way and the displayed
        // `~XX MB` doesn't drift between modes mid-install. (It is
        // *not* `target_total`, which is the resolving-phase BFS
        // frontier hint used only for the resolve-slice bar fill.)
        let resolved_pkgs = total.load(Ordering::Relaxed);
        let downloaded_pkgs = downloaded.load(Ordering::Relaxed);
        let reused_pkgs = reused.load(Ordering::Relaxed);
        let expected_to_download = resolved_pkgs.saturating_sub(reused_pkgs);
        let estimated = render::estimated_total_download(
            estimated_unpacked,
            bytes,
            downloaded_pkgs,
            expected_to_download,
        );
        let phase = phase_num.load(Ordering::Relaxed);
        // The bytes segment is only useful during fetching. Hide it
        // before fetching (nothing downloaded yet) and during linking
        // (the post-install summary line reports the total, so showing
        // it inline is just duplicate noise).
        if phase != 2 || (bytes == 0 && estimated == 0) {
            root.prop("bytes", "");
            return;
        }
        let segment = if estimated > bytes && bytes > 0 {
            format!(
                " · {} {} {}",
                style::ebold(render::format_bytes(bytes)),
                style::edim("/"),
                style::edim(format!("~{}", render::format_bytes(estimated))),
            )
        } else if bytes > 0 {
            format!(" · {}", style::ebold(render::format_bytes(bytes)))
        } else {
            // bytes == 0, estimated > 0
            format!(
                " · {}",
                style::edim(format!("~{}", render::format_bytes(estimated)))
            )
        };
        root.prop("bytes", &segment);
    }

    /// TTY-only: rebuild the `rate` prop. Active during fetching only;
    /// cleared in resolving (no data) and linking (network done).
    fn refresh_rate(&self) {
        let Mode::Tty {
            root,
            phase_num,
            downloaded_bytes,
            fetch_start,
            ..
        } = &self.mode
        else {
            return;
        };
        if phase_num.load(Ordering::Relaxed) != 2 {
            root.prop("rate", "");
            return;
        }
        let bytes = downloaded_bytes.load(Ordering::Relaxed);
        let Some(start) = fetch_start.get() else {
            return;
        };
        let elapsed_ms = start.elapsed().as_millis() as u64;
        if bytes == 0 || elapsed_ms == 0 {
            root.prop("rate", "");
            return;
        }
        let rate = bytes.saturating_mul(1000) / elapsed_ms;
        root.prop(
            "rate",
            &format!(
                " · {}",
                style::edim(format!("{}/s", render::format_bytes(rate)))
            ),
        );
    }

    /// TTY-only: rebuild the `eta` prop. `ETA …` while we don't have
    /// enough fetch-window data to extrapolate; `ETA Xs` once we do.
    /// Mirrors the CI render's eta_segment logic: divides remaining
    /// work by fetch-window throughput (`completed - baseline / fetch_elapsed_ms`)
    /// instead of total install elapsed, so a slow resolve doesn't
    /// inflate the early-fetching estimate.
    fn refresh_eta(&self) {
        let Mode::Tty {
            root,
            total,
            reused,
            downloaded,
            phase_num,
            fetch_start,
            completed_at_fetch_start,
            ..
        } = &self.mode
        else {
            return;
        };
        let phase = phase_num.load(Ordering::Relaxed);
        // Only show ETA in resolving + fetching. Linking is fast and
        // bounded — adding an ETA there would just flap around 0s.
        if phase == 0 || phase == 3 {
            root.prop("eta", "");
            return;
        }
        let total_n = total.load(Ordering::Relaxed);
        let completed =
            (reused.load(Ordering::Relaxed) + downloaded.load(Ordering::Relaxed)).min(total_n);
        let baseline = completed_at_fetch_start.load(Ordering::Relaxed);
        let placeholder = || root.prop("eta", &format!(" · {}", style::edim("ETA …")));
        if completed >= total_n || total_n == 0 || baseline == usize::MAX {
            placeholder();
            return;
        }
        let Some(start) = fetch_start.get() else {
            placeholder();
            return;
        };
        let fetch_elapsed_ms = start.elapsed().as_millis() as u64;
        let fetch_completed = completed.saturating_sub(baseline);
        if fetch_completed == 0 || fetch_elapsed_ms == 0 {
            placeholder();
            return;
        }
        let remaining = total_n - completed;
        let eta_ms = fetch_elapsed_ms.saturating_mul(remaining as u64) / fetch_completed as u64;
        let eta_str = format_duration(Duration::from_millis(eta_ms));
        root.prop(
            "eta",
            &format!(" · {}", style::edim(format!("ETA {eta_str}"))),
        );
    }

    /// Add a transient child row for an in-flight tarball fetch. Drop the
    /// returned `FetchRow` when the fetch completes to remove the row and
    /// bump the `downloaded` bucket.
    ///
    /// In CI mode this creates no child row — the returned value just
    /// increments the `downloaded` counter on drop so the heartbeat advances.
    pub fn start_fetch(&self, name: &str, version: &str) -> FetchRow {
        match &self.mode {
            Mode::Tty {
                root,
                fetch_state,
                total,
                target_total,
                reused,
                downloaded,
                phase_num,
                ..
            } => {
                let make_row = |child: Arc<ProgressJob>, visible: bool| FetchRow {
                    inner: FetchRowInner::Tty {
                        child,
                        root: Arc::downgrade(root),
                        fetch_state: Arc::downgrade(fetch_state),
                        total: Arc::downgrade(total),
                        target_total: Arc::downgrade(target_total),
                        reused: Arc::downgrade(reused),
                        downloaded: Arc::downgrade(downloaded),
                        phase_num: Arc::downgrade(phase_num),
                        visible,
                    },
                    completed: false,
                };
                let mut st = fetch_state.lock().unwrap();
                if st.visible < TTY_MAX_VISIBLE_FETCH_ROWS {
                    st.visible += 1;
                    drop(st);
                    let label = format!("{name}@{version}");
                    let label = aube_util::terminal::sanitize_inline(&label);
                    let child = ProgressJobBuilder::new()
                        .body("  {{spinner()}} {{label | flex}}")
                        .body_text(None::<String>)
                        .prop("label", label.as_ref())
                        .status(ProgressStatus::Running)
                        .on_done(ProgressJobDoneBehavior::Hide)
                        .build();
                    let child = root.add(child);
                    return make_row(child, true);
                }
                // Over the visible-row cap: fold this fetch into the
                // single "N more packages…" overflow row. Lazily
                // create the row on first overspill; it persists for
                // the rest of the install (no promotion back to
                // visible — avoids row churn on flappy fetch queues).
                st.overflow += 1;
                if st.overflow_row.is_none() {
                    let row = ProgressJobBuilder::new()
                        .body("  {{spinner()}} {{label | flex}}")
                        .body_text(None::<String>)
                        .prop("label", &overflow_fetch_label(st.overflow))
                        .status(ProgressStatus::Running)
                        .on_done(ProgressJobDoneBehavior::Hide)
                        .build();
                    st.overflow_row = Some(root.add(row));
                } else if let Some(row) = &st.overflow_row {
                    row.prop("label", &overflow_fetch_label(st.overflow));
                }
                let child = st.overflow_row.as_ref().unwrap().clone();
                drop(st);
                make_row(child, false)
            }
            Mode::Ci(s) => FetchRow {
                inner: FetchRowInner::Ci(Arc::downgrade(s)),
                completed: false,
            },
            Mode::Events(s) => FetchRow {
                inner: FetchRowInner::Events(Arc::downgrade(s)),
                completed: false,
            },
        }
    }

    /// Finalize the progress display. TTY mode either preserves the collapsed
    /// final root row or clears it according to `tty_behavior`. CI mode blocks
    /// until the heartbeat thread has actually stopped so no stray tick can
    /// appear after this returns, and optionally writes the final framed
    /// `[ ✓ … ]` status line.
    /// Idempotent.
    ///
    /// `print_ci_summary`: set to `false` when a later call site will
    /// print its own end-of-install line (so the main install path
    /// doesn't double up with [`print_install_summary`]). Set to `true`
    /// for early-return paths (`--lockfile-only`, drift check) that
    /// want the framed summary to remain the end of CI log output.
    pub fn finish(&self, print_ci_summary: bool, tty_behavior: TtyFinishBehavior) {
        match &self.mode {
            Mode::Tty {
                root,
                finished,
                total,
                target_total,
                reused,
                downloaded,
                phase_num,
                ..
            } => {
                // The doc promise of idempotence has to hold here, not just
                // for the repaint (`AcqRel` so a concurrent `Drop` on another
                // thread cannot also win this): `disarm` gives up this
                // display's hold on
                // the terminal-restore handlers, and a second `finish` would
                // give up one it no longer has — retiring the handlers out
                // from under a concurrent embedded install whose bar is still
                // painting. Whoever calls `finish` first retires the display,
                // clone or owner alike, which is why the hold below is not
                // gated on `owns_display` (see [`TerminalRestoreHold`]).
                if finished.swap(true, Ordering::AcqRel) {
                    return;
                }
                let _hold = TerminalRestoreHold;
                // Promote to the "done" phase and repaint at 100%
                // before retiring the display. The mid-work 95% cap
                // is about not lying while linking is in flight; at
                // `finish()` the install is fully complete and the
                // last frame the user sees should match that. Clear
                // the phase word so the header reads cleanly without
                // a stale "— linking" trailing the full bar.
                phase_num.store(4, Ordering::Relaxed);
                root.prop("phase", "");
                refresh_tty_bar_from_atomics(
                    root,
                    total,
                    target_total,
                    reused,
                    downloaded,
                    phase_num,
                );
                root.set_status(ProgressStatus::Done);
                match tty_behavior {
                    TtyFinishBehavior::Preserve => clx::progress::stop(),
                    TtyFinishBehavior::Clear => clx::progress::stop_clear(),
                }
            }
            Mode::Ci(s) => s.stop(print_ci_summary),
            Mode::Events(s) => {
                if s.phase.swap(4, Ordering::Relaxed) != 4 {
                    s.reporter
                        .report(InstallEvent::Phase(InstallPhase::Complete));
                    s.report_progress();
                }
            }
        }
    }

    /// Emit the post-install summary line after the progress display has
    /// been torn down. Two shapes:
    ///
    /// * `linked > 0` — `aube VERSION by jdx.dev · ✓ installed N packages
    ///   in Xs`, TTY-only (CI mode prints its own framed `✓` summary
    ///   from the heartbeat's final tick).
    /// * `linked == 0 && top_level_linked == 0` — `Already up to date`
    ///   (matches pnpm), printed in both TTY and CI modes so cache-only
    ///   runs confirm nothing needed doing. Stays silent in reporter
    ///   modes where `prog_ref` is `None`.
    ///
    /// The `top_level_linked` guard distinguishes a true no-op from the
    /// `rm -rf node_modules && aube install` case where the global store
    /// was warm (so `packages_linked` is 0) but every top-level symlink
    /// had to be recreated — that's not "up to date" from the user's
    /// perspective.
    ///
    /// **Safety:** must be called *after* [`InstallProgress::finish`]. The
    /// write goes straight to stderr without routing through
    /// `PausingWriter` or `with_terminal_lock`, which is only safe once
    /// `finish()` has synchronously stopped the render loop. A new call site
    /// placed before `finish()` would silently race the animated display.
    pub fn print_install_summary(
        &self,
        linked: usize,
        top_level_linked: usize,
        total_packages: usize,
        elapsed: Duration,
    ) {
        if matches!(self.mode, Mode::Events(_)) {
            return;
        }
        if linked == 0 && top_level_linked == 0 {
            let body = if total_packages == 0 {
                "Already up to date".to_string()
            } else {
                format!(
                    "Already up to date ({})",
                    pluralizer::pluralize("package", total_packages as isize, true)
                )
            };
            // Only the check mark is green so it stays the visual
            // success cue without the whole message bleeding green.
            // Same single-line `aube VERSION by jdx.dev · ✓ msg` shape
            // for both TTY and CI modes; CI mode's heartbeat may have
            // emitted intermediate progress lines above this.
            let msg = format!("{} {}", style::egreen("✓").bold(), style::ebold(&body));
            let line = aube_prefix_line(&msg);
            let _ = writeln!(std::io::stderr(), "{line}");
            return;
        }
        if linked == 0 {
            return;
        }
        // CI mode prints its own multi-segment summary from the
        // heartbeat's final tick (resolve / reused / downloaded
        // breakdown). For fast installs that never hit the heartbeat,
        // print the single-line summary here so the user still sees
        // a confirmation. TTY mode always prints here.
        let needs_summary = match &self.mode {
            Mode::Tty { .. } => true,
            Mode::Ci(s) => !s.shown.load(Ordering::Relaxed),
            Mode::Events(_) => false,
        };
        if !needs_summary {
            return;
        }
        // Only the check mark is green so the success cue is sharp
        // without the whole sentence bleeding into one color block.
        let msg = format!(
            "{} installed {} in {}",
            style::egreen("✓").bold(),
            style::ebold(pluralizer::pluralize("package", linked as isize, true)),
            style::edim(format_duration(elapsed)),
        );
        let line = aube_prefix_line(&msg);
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

/// TTY-only bar refresh primitive. Strongly-typed `&AtomicUsize` /
/// `&ProgressJob` references so both the `InstallProgress`
/// method (which holds Arcs) and `FetchRow::drop` (which holds
/// Weaks and upgrades them) can share the math without duplicating
/// the snapshot/scale/prop-set sequence. Reads the same field set
/// as `Mode::Tty` and feeds it through `render::unified_progress` /
/// `render::count_segment`, so a tweak to either lands in both
/// renderers.
fn refresh_tty_bar_from_atomics(
    root: &Arc<ProgressJob>,
    total: &AtomicUsize,
    target_total: &AtomicUsize,
    reused: &AtomicUsize,
    downloaded: &AtomicUsize,
    phase_num: &AtomicUsize,
) {
    let phase = phase_num.load(Ordering::Relaxed);
    let resolved = total.load(Ordering::Relaxed);
    let target = target_total.load(Ordering::Relaxed);
    let r = reused.load(Ordering::Relaxed);
    let d = downloaded.load(Ordering::Relaxed);
    // Reuse the CI-mode `Snap` shape so the shared helpers don't
    // need a TTY-specific variant. The byte/rate/ETA fields aren't
    // consulted by `unified_progress` or `count_segment`; their
    // zero values are inert.
    let snap = ci::Snap {
        phase,
        resolved,
        target_total: target,
        reused: r,
        downloaded: d,
        bytes: 0,
        estimated: 0,
        fetch_elapsed_ms: 0,
        completed_at_fetch_start: None,
    };
    // Same clamp the CI render applies — keeps the numerator from
    // exceeding the resolved denominator if a deferred-package
    // catch-up reorders against `set_total`.
    let completed = (r + d).min(resolved);
    let progress = render::unified_progress(snap, completed);
    let scaled = ((progress * TTY_BAR_SCALE as f64).round() as usize).min(TTY_BAR_SCALE);
    root.progress_current(scaled);
    root.prop("count", &render::count_segment(snap, completed));
}

impl Drop for InstallProgress {
    /// Safety net: if `install::run` bails through `?` without reaching
    /// `finish()` (flaky network, lockfile parse error, trust-policy
    /// rejection, linker failure, …) the renderer would otherwise be left
    /// running — and since every TTY frame ends with the cursor hidden,
    /// the shell prompt comes back invisible
    /// (<https://github.com/aubepkg/aube/discussions/1557>).
    ///
    /// TTY mode keys the teardown on `owns_display` rather than a
    /// refcount. `Arc::strong_count(root) == 1` looks like the natural
    /// check but can never hold: `ProgressJobBuilder::start` pushes a
    /// clone of the root job into clx's process-global `JOBS` registry
    /// and nothing ever drains it, so the count is pinned at ≥ 2 for the
    /// life of the process. The owner is the handle `install::run` holds,
    /// which drops on the main task as the error propagates — before the
    /// diagnostic is rendered — so the bar is cleared exactly once.
    ///
    /// A clone abandoned in an aborted task (the fresh-resolve fetch
    /// coordinator) can outlive that drop: `JoinSet::abort` only takes
    /// effect at the task's next await point, so it may still open a fetch
    /// row afterwards. That can't repaint over the error report, because
    /// `stop_clear` latches clx's `STOPPING` flag — past that point
    /// `ProgressJob::update` and `notify` return without rendering and the
    /// refresh thread exits. `clear_jobs` is the only thing that unlatches
    /// it, and aube never calls it.
    ///
    /// CI mode has the same refcount problem — the heartbeat thread holds
    /// its own clone of `Arc<CiState>` for the entire run — and solves it
    /// with the `CiState::alive` counter, incremented in `Clone` and
    /// decremented here, because its heartbeat has to be joined by
    /// whichever clone goes last. Error paths drop without printing the
    /// `Done in Xs` summary — the heartbeat still gets joined so no stray
    /// tick escapes.
    fn drop(&mut self) {
        match &self.mode {
            Mode::Tty { root, finished, .. } => {
                // A swap, not a load: this and `finish` race for the right
                // to retire the display, and only a read-modify-write on the
                // one flag settles that. Two threads both reading `false`
                // would each release the display's hold, taking the handlers
                // out from under a concurrent embedded install.
                if self.owns_display && !finished.swap(true, Ordering::AcqRel) {
                    let _hold = TerminalRestoreHold;
                    root.set_status(ProgressStatus::Done);
                    clx::progress::stop_clear();
                }
            }
            Mode::Ci(s) => {
                if s.alive.fetch_sub(1, Ordering::Relaxed) == 1 {
                    s.stop(false);
                }
            }
            Mode::Events(_) => {}
        }
    }
}

/// A single in-flight fetch row. Dropping completes it (hide + bump the
/// download counter in TTY mode; download-counter-only in CI mode).
pub struct FetchRow {
    inner: FetchRowInner,
    completed: bool,
}

enum FetchRowInner {
    Tty {
        child: Arc<ProgressJob>,
        /// Weak ref so orphaned rows (e.g. spawned fetch tasks still in flight
        /// after an error short-circuits the install) don't hold the root job
        /// alive and block `InstallProgress::Drop` from clearing the display.
        root: Weak<ProgressJob>,
        /// Weak ref to the shared fetch bookkeeping so drop can
        /// decrement visible/overflow counters and refresh the
        /// overflow row label without pinning it alive.
        fetch_state: Weak<Mutex<FetchState>>,
        /// Weak refs to every TTY counter the unified-bar refresh
        /// reads. Bundled here so `FetchRow::drop` can recompute the
        /// bar fill + count label after bumping `downloaded`, without
        /// requiring a back-pointer to `InstallProgress` (which is
        /// not itself reference-counted). Mirrors the field set
        /// `refresh_tty_bar` reads off `Mode::Tty`.
        total: Weak<AtomicUsize>,
        target_total: Weak<AtomicUsize>,
        reused: Weak<AtomicUsize>,
        downloaded: Weak<AtomicUsize>,
        phase_num: Weak<AtomicUsize>,
        /// Whether this row occupies one of the `TTY_MAX_VISIBLE_FETCH_ROWS`
        /// visible slots. Overflow rows share a single child job; they
        /// only bump the overflow counter and the label on drop.
        visible: bool,
    },
    /// Matches the TTY variant's weak-ref discipline: orphaned CI fetch
    /// rows shouldn't prevent `CiState` from being dropped after the
    /// last `InstallProgress` clone is gone.
    Ci(Weak<CiState>),
    Events(Weak<EventState>),
}

impl FetchRow {
    fn finish_inner(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;
        match &self.inner {
            FetchRowInner::Tty {
                child,
                root,
                fetch_state,
                total,
                target_total,
                reused,
                downloaded,
                phase_num,
                visible,
            } => {
                // Bump the downloaded counter, then refresh the
                // unified bar (clx `progress_current` + `count` prop)
                // by upgrading the weak refs to each TTY atomic.
                // `refresh_eta` is *not* called here — the ETA prop
                // is recomputed on every `inc_downloaded_bytes`
                // event, which fires once per tarball before this
                // drop. The off-by-one (ETA computed against pre-bump
                // `downloaded`) self-corrects on the next fetch's
                // bytes; for the very last fetch, `set_phase("linking")`
                // immediately clears the prop.
                if let Some(d) = downloaded.upgrade() {
                    d.fetch_add(1, Ordering::Relaxed);
                }
                if let (
                    Some(root),
                    Some(total),
                    Some(target_total),
                    Some(reused),
                    Some(downloaded),
                    Some(phase_num),
                ) = (
                    root.upgrade(),
                    total.upgrade(),
                    target_total.upgrade(),
                    reused.upgrade(),
                    downloaded.upgrade(),
                    phase_num.upgrade(),
                ) {
                    refresh_tty_bar_from_atomics(
                        &root,
                        &total,
                        &target_total,
                        &reused,
                        &downloaded,
                        &phase_num,
                    );
                }
                if *visible {
                    child.set_status(ProgressStatus::Done);
                    if let Some(st) = fetch_state.upgrade() {
                        let mut st = st.lock().unwrap();
                        if st.visible > 0 {
                            st.visible -= 1;
                        }
                    }
                } else if let Some(st) = fetch_state.upgrade() {
                    let mut st = st.lock().unwrap();
                    if st.overflow > 0 {
                        st.overflow -= 1;
                    }
                    if st.overflow == 0 {
                        if let Some(row) = st.overflow_row.take() {
                            row.set_status(ProgressStatus::Done);
                        }
                    } else if let Some(row) = &st.overflow_row {
                        row.prop("label", &overflow_fetch_label(st.overflow));
                    }
                }
            }
            FetchRowInner::Ci(weak) => {
                if let Some(s) = weak.upgrade() {
                    s.downloaded.fetch_add(1, Ordering::Relaxed);
                }
            }
            FetchRowInner::Events(weak) => {
                if let Some(s) = weak.upgrade() {
                    s.downloaded.fetch_add(1, Ordering::Relaxed);
                    s.report_progress();
                }
            }
        }
    }
}

impl Drop for FetchRow {
    fn drop(&mut self) {
        self.finish_inner();
    }
}

/// A `tracing_subscriber` writer that coordinates with clx so log
/// events don't get overwritten by the animated progress display.
///
/// Default `std::io::stderr` writes race the render loop: a `warn!`
/// emitted mid-frame lands in the middle of a redraw, leaving the bar
/// fragments smeared across the log line (and the log line smeared
/// across the bar) until the next tick repaints over it.
///
/// `PausingWriter` fixes this by buffering each event in-memory and
/// flushing the whole buffer atomically at the end of the event:
///
///   1. `make_writer` returns a fresh buffered guard — one per event.
///   2. The fmt layer writes the formatted record (level prefix,
///      message, fields, trailing newline) into the guard's buffer.
///   3. On drop, the guard takes clx's terminal lock, pauses the
///      render loop, writes the whole buffer in a single `write_all`,
///      then resumes.
///
/// Holding the terminal lock across the pause/write/resume window
/// serializes against `ProgressJob::println` and the render thread,
/// so neither can interleave half a frame mid-event. In text mode
/// (`-v`, `--silent`, append-only, ndjson) the progress display
/// isn't running; pause/resume become benign no-ops and the event
/// still flushes cleanly.
/// Print a message to stderr safely while the install progress bar
/// may be active. Direct `eprintln!` during an active bar smears
/// output across frames (bar paints over half the message, next tick
/// repaints over what remains). Use this for warnings that need to
/// surface mid-install like peer-dep errors, allowBuilds policy
/// warnings, retry notifications, etc. If no bar is up, degenerates
/// to a plain stderr write. Trailing newline is appended. Call sites
/// that already hold a bar handle can use ProgressJob::println
/// instead, but this works without one.
pub fn safe_eprintln(msg: &str) {
    use std::io::Write;
    let msg = aube_util::terminal::sanitize(msg);
    let was_paused = clx::progress::is_paused();
    if !was_paused {
        clx::progress::pause();
    }
    let _: () = clx::progress::with_terminal_lock(|| {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{msg}");
        let _ = stderr.flush();
    });
    if !was_paused {
        clx::progress::resume();
    }
}

#[derive(Clone, Copy, Default)]
pub struct PausingWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for PausingWriter {
    type Writer = PausingWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        PausingWriterGuard { buf: Vec::new() }
    }
}

/// Per-event writer guard returned by [`PausingWriter::make_writer`].
/// Accumulates into `buf` and flushes once on drop. See `PausingWriter`
/// for the full pause/write/resume protocol.
pub struct PausingWriterGuard {
    buf: Vec<u8>,
}

impl Write for PausingWriterGuard {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for PausingWriterGuard {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let buf = std::mem::take(&mut self.buf);
        let text = String::from_utf8_lossy(&buf);
        let sanitized = aube_util::terminal::strip_formatting(&text);
        // Pause *before* taking `TERM_LOCK`: `pause()` internally
        // calls `clear()`, which also grabs `TERM_LOCK`, and
        // `std::sync::Mutex` isn't reentrant — taking the lock first
        // would deadlock. Same ordering `ProgressJob::println` uses.
        //
        // The `is_paused()` → `pause()` check is intentionally not
        // atomic. Two guards dropping concurrently can both observe
        // `was_paused = false`, and the first `resume()` can restart
        // the render loop before the second thread's write lands.
        // That's a benign visual artifact (the progress bar may
        // briefly redraw between the two log lines), not a correctness
        // hazard: byte-level atomicity comes from `with_terminal_lock`
        // below, which serializes every writer — render thread,
        // `ProgressJob::println`, and other `PausingWriterGuard`
        // drops. `pause`/`resume` are best-effort visual guards on
        // top of that hard serialization.
        let was_paused = clx::progress::is_paused();
        if !was_paused {
            clx::progress::pause();
        }
        // Hold `TERM_LOCK` across the actual write so the render
        // thread (which also takes it before `write_frame`) and any
        // concurrent `ProgressJob::println` can't interleave between
        // our bytes. `with_terminal_lock` returns `()` here; the
        // explicit annotation silences its `#[must_use]`.
        let _: () = clx::progress::with_terminal_lock(|| {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(sanitized.as_bytes());
            let _ = stderr.flush();
        });
        if !was_paused {
            clx::progress::resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingReporter(Mutex<Vec<InstallEvent>>);

    impl InstallReporter for RecordingReporter {
        fn report(&self, event: InstallEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn event_mode_reports_phase_progress_and_completion() {
        let reporter = Arc::new(RecordingReporter::default());
        let control = crate::commands::install::InstallControl::events(reporter.clone());

        crate::commands::install::control::scope(control, async {
            let progress = InstallProgress::try_new().unwrap();
            progress.set_phase("resolving");
            progress.set_total_floor(3);
            progress.inc_total(1);
            progress.inc_total(1);
            progress.set_total(2);
            progress.inc_reused(1);
            progress.set_phase("fetching");
            progress.set_phase("future-phase");
            progress.inc_downloaded_bytes(512);
            drop(progress.start_fetch("dep", "1.0.0"));
            progress.finish(false, TtyFinishBehavior::Preserve);
        })
        .await;

        let events = reporter.0.lock().unwrap();
        assert!(events.contains(&InstallEvent::Phase(InstallPhase::Resolving)));
        assert!(events.contains(&InstallEvent::Phase(InstallPhase::Fetching)));
        assert!(events.contains(&InstallEvent::Phase(InstallPhase::Complete)));
        assert!(events.iter().any(|event| matches!(
            event,
            InstallEvent::Progress(snapshot)
                if snapshot.phase == Some(InstallPhase::Resolving)
                    && snapshot.resolved == 2
                    && snapshot.total == 3
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            InstallEvent::Progress(snapshot)
                if snapshot.phase == Some(InstallPhase::Fetching)
                    && snapshot.downloaded_bytes == 512
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            InstallEvent::Progress(snapshot)
                if snapshot.phase == Some(InstallPhase::Complete)
                    && snapshot.resolved == 2
                    && snapshot.reused == 1
                    && snapshot.downloaded == 1
                    && snapshot.downloaded_bytes == 512
        )));
    }

    #[test]
    fn overflow_fetch_label_pluralizes_count() {
        assert_eq!(overflow_fetch_label(1), "1 more package…");
        assert_eq!(overflow_fetch_label(2), "2 more packages…");
    }

    #[test]
    fn clamp_reused_trims_overshoot_after_downward_rebase() {
        // Streamed-then-pruned scenario: resolver bumped reused for
        // local sources that filter_graph later GC'd as unreachable
        // through dropped optional edges. set_total(graph.packages.len())
        // then has to trim the numerator so it doesn't exceed the new
        // denominator.
        let reused = AtomicUsize::new(229);
        let downloaded = AtomicUsize::new(0);
        clamp_reused_to(&reused, &downloaded, 226);
        assert_eq!(reused.load(Ordering::Relaxed), 226);
        assert_eq!(downloaded.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn clamp_reused_preserves_downloaded() {
        // Trim reused (cosmetic over-credit from streaming) but never
        // touch downloaded — that count reflects real network work and
        // registry tarballs are deferred at stream-time, so it can't
        // overshoot on its own.
        let reused = AtomicUsize::new(50);
        let downloaded = AtomicUsize::new(80);
        clamp_reused_to(&reused, &downloaded, 100);
        assert_eq!(reused.load(Ordering::Relaxed), 20);
        assert_eq!(downloaded.load(Ordering::Relaxed), 80);
    }

    #[test]
    fn clamp_reused_is_noop_when_within_cap() {
        let reused = AtomicUsize::new(40);
        let downloaded = AtomicUsize::new(30);
        clamp_reused_to(&reused, &downloaded, 100);
        assert_eq!(reused.load(Ordering::Relaxed), 40);
        assert_eq!(downloaded.load(Ordering::Relaxed), 30);
    }

    #[test]
    fn clamp_reused_floors_at_zero_when_downloaded_exceeds_total() {
        // Defensive: if downloaded somehow exceeds total (shouldn't
        // happen in practice — deferral prevents it), still cap reused
        // at zero rather than wrapping.
        let reused = AtomicUsize::new(5);
        let downloaded = AtomicUsize::new(110);
        clamp_reused_to(&reused, &downloaded, 100);
        assert_eq!(reused.load(Ordering::Relaxed), 0);
        assert_eq!(downloaded.load(Ordering::Relaxed), 110);
    }

    /// Restores clx's process-global output mode when the test that
    /// changed it ends, including on an assertion panic, so a test binary
    /// running these in one process can't leak a render mode into whatever
    /// runs next.
    struct OutputModeGuard(ProgressOutput);

    impl Drop for OutputModeGuard {
        fn drop(&mut self) {
            clx::progress::set_output(self.0);
        }
    }

    #[test]
    fn only_the_original_tty_handle_owns_the_display() {
        // Quiet keeps the job under test from painting into the test
        // harness's captured stderr. The ownership bookkeeping asserted
        // here doesn't depend on the render mode.
        let _output_mode = OutputModeGuard(clx::progress::output());
        clx::progress::set_output(ProgressOutput::Quiet);
        let prog = InstallProgress::new_tty();
        let clone = prog.clone();
        assert!(prog.owns_display, "try_new's handle owns the display");
        assert!(!clone.owns_display, "a clone never tears the display down");
        drop(clone);

        // Why `owns_display` exists: `Arc::strong_count(root) == 1` was the
        // original Drop guard and could never fire, because
        // `ProgressJobBuilder::start` parks a clone of the root job in
        // clx's process-global registry for the life of the process. With
        // the clone above gone, this is the original handle plus that
        // registry entry.
        let Mode::Tty { root, .. } = &prog.mode else {
            panic!("new_tty built a non-TTY mode");
        };
        assert!(
            Arc::strong_count(root) > 1,
            "clx pins a strong ref to every started job",
        );
    }
}
