//! Only public phases and aggregate counts cross the progress pipe. The
//! existing event reporter remains authoritative for embedded installs.
use super::*;

pub(super) struct Hosted {
    job: Arc<ProgressJob>,
    last: Mutex<Option<(InstallPhase, Instant)>>,
}

impl Hosted {
    pub(super) fn new() -> Self {
        Self {
            job: ProgressJobBuilder::new()
                .activity_with_unit("aube install", "packages")
                .start(),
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
        if last.is_some_and(|(p, t)| {
            p == InstallPhase::Complete || (phase == p && t.elapsed() < Duration::from_millis(100))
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
            InstallPhase::Complete => "installed",
        };
        self.job.activity_message(&format!(
            "{label} · {} reused · {} downloaded · {} bytes",
            s.reused, s.downloaded, s.downloaded_bytes
        ));
        if phase == InstallPhase::Complete {
            self.job.set_status(ProgressStatus::Done);
        }
    }
}
impl Drop for Hosted {
    fn drop(&mut self) {
        if !matches!(self.last.get_mut(), Ok(Some((InstallPhase::Complete, _)))) {
            self.job.set_status(ProgressStatus::Failed);
        }
    }
}
