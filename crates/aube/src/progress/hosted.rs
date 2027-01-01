//! Only public phases and aggregate counts cross the progress pipe. The
//! existing event reporter remains authoritative for embedded installs.
use super::*;

pub(crate) struct Hosted {
    job: Arc<ProgressJob>,
    succeeded: std::sync::atomic::AtomicBool,
    last: Mutex<Option<(InstallPhase, Instant)>>,
}

impl Hosted {
    pub(crate) fn succeed(&self) {
        self.succeeded.store(true, Ordering::Release);
        self.job.activity_message("installed");
        self.job.set_status(ProgressStatus::Done);
    }

    pub(super) fn new() -> Self {
        Self {
            job: ProgressJobBuilder::new()
                .activity_with_unit("aube install", "packages")
                .start(),
            succeeded: std::sync::atomic::AtomicBool::new(false),
            last: Mutex::new(None),
        }
    }
}
impl InstallReporter for Hosted {
    fn report(&self, event: InstallEvent) {
        let InstallEvent::Progress(s) = event else {
            return;
        };
        let Some(phase) = s.phase else { return };
        let mut last = self.last.lock().unwrap();
        // Workers can report snapshots out of order. InstallPhase is
        // declared in lifecycle order, ending with Complete.
        if last.is_some_and(|(p, t)| {
            p == InstallPhase::Complete
                || (phase as usize) < (p as usize)
                || (phase == p && t.elapsed() < Duration::from_millis(100))
        }) {
            return;
        }
        *last = Some((phase, Instant::now()));
        let done = s.reused.saturating_add(s.downloaded);
        let total = s.total.max(s.resolved).max(done);
        if total > 0 {
            self.job.progress_total(total);
            self.job
                .progress_current(if phase == InstallPhase::Resolving {
                    s.resolved
                } else {
                    done
                });
        }
        let label = match phase {
            InstallPhase::Resolving => "resolving",
            InstallPhase::Fetching => "fetching",
            InstallPhase::Linking => "linking",
            InstallPhase::Complete => "finalizing",
        };
        self.job.activity_metrics(
            &format!(
                "{label} · {} reused · {} downloaded · {} bytes",
                s.reused, s.downloaded, s.downloaded_bytes
            ),
            [
                ("resolved".into(), s.resolved as u64),
                ("reused".into(), s.reused as u64),
                ("downloaded".into(), s.downloaded as u64),
                ("downloaded_bytes".into(), s.downloaded_bytes),
            ]
            .into(),
        );
    }
}
impl Drop for Hosted {
    fn drop(&mut self) {
        if !self.succeeded.load(Ordering::Acquire) {
            self.job.set_status(ProgressStatus::Failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_snapshots_do_not_rewind_the_hosted_phase() {
        let hosted = Hosted::new();
        for phase in [InstallPhase::Fetching, InstallPhase::Resolving] {
            hosted.report(InstallEvent::Progress(InstallProgressSnapshot {
                phase: Some(phase),
                resolved: 1,
                total: 1,
                reused: 0,
                downloaded: 0,
                downloaded_bytes: 0,
                estimated_bytes: 0,
            }));
        }
        assert_eq!(
            hosted.last.lock().unwrap().unwrap().0,
            InstallPhase::Fetching
        );
        hosted.succeed();
    }
}
