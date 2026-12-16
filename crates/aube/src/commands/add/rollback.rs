//! Undoing what an `aube add` whose name gates ran alongside the install
//! changed before they refused: `package.json`, and the module
//! directories the install created in a project that had none.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::commands::ManifestWrite;

/// Holds the add's `package.json` write as the writer recorded it.
///
/// The write and its record happen under one lock, and a restore takes
/// that lock too. So a restore that comes during the write waits for the
/// record, rather than finding none and leaving the write in place, and
/// a write that would come after a restore is refused.
#[derive(Clone, Default)]
pub(super) struct WriteRecord(Arc<Mutex<WriteState>>);

#[derive(Default)]
struct WriteState {
    write: Option<ManifestWrite>,
    restored: bool,
}

impl WriteRecord {
    /// Run `write` and keep what it reports having replaced and written.
    pub(super) fn record(
        &self,
        write: impl FnOnce() -> miette::Result<ManifestWrite>,
    ) -> miette::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.restored {
            return Err(miette::miette!(
                "the add was stopped, so package.json was not updated"
            ));
        }
        state.write = Some(write()?);
        Ok(())
    }
}

pub(super) struct RefusedAddRollback {
    manifest_path: PathBuf,
    /// The bytes the add's `package.json` write replaced and wrote,
    /// recorded by the writer itself. A restore puts back exactly what
    /// that write replaced, and only while the file still holds what it
    /// wrote, so a change another program saved before or after is kept.
    write: WriteRecord,
    /// Directories on the way to the virtual store that did not exist
    /// before the add, deepest first.
    created_dirs: Vec<PathBuf>,
}

impl RefusedAddRollback {
    /// Note which of the module directories under `install_root` are
    /// missing before the add.
    pub(super) fn capture(manifest_path: &Path, install_root: &Path) -> Self {
        let virtual_store = crate::commands::resolve_virtual_store_dir_for_cwd(install_root);
        let mut created_dirs: Vec<PathBuf> = virtual_store
            .ancestors()
            .take_while(|dir| dir.starts_with(install_root) && *dir != install_root)
            .filter(|dir| !dir.exists())
            .map(Path::to_path_buf)
            .collect();
        let modules_dir = crate::commands::project_modules_dir(install_root);
        if !modules_dir.exists() && !created_dirs.contains(&modules_dir) {
            created_dirs.push(modules_dir);
        }
        created_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        Self {
            manifest_path: manifest_path.to_path_buf(),
            write: WriteRecord::default(),
            created_dirs,
        }
    }

    /// Where the manifest update records its write.
    pub(super) fn write_record(&self) -> WriteRecord {
        self.write.clone()
    }

    /// Put `package.json` back and remove the module directories the
    /// install created, if they are empty. Leaves `package.json` alone,
    /// and says so, when it no longer holds what the add wrote.
    pub(super) fn restore(&self) -> Result<(), String> {
        for dir in &self.created_dirs {
            // A directory that is not empty holds something the rollback
            // did not put there, so it stays.
            if let Err(e) = std::fs::remove_dir(dir) {
                tracing::debug!("left {} after a refused add: {e}", dir.display());
            }
        }
        // A write in progress finishes and is recorded first, and none
        // starts after this.
        let mut state = self.write.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.restored = true;
        let Some(write) = state.write.as_ref() else {
            return Ok(());
        };
        let current = std::fs::read(&self.manifest_path).map_err(|e| e.to_string())?;
        if current == write.before {
            return Ok(());
        }
        if current != write.after {
            return Err("package.json changed while the add ran, so it was left as is".into());
        }
        aube_util::fs_atomic::atomic_write(&self.manifest_path, &write.before)
            .map_err(|e| e.to_string())?;
        // `atomic_write` treats a rename it could not finish as done when
        // the target exists, so check what is there now.
        if std::fs::read(&self.manifest_path).map_err(|e| e.to_string())? != write.before {
            return Err("could not write it back".into());
        }
        Ok(())
    }
}

/// Watches for a termination signal while an `aube add` runs its name
/// gates alongside the install.
///
/// A signal after the gates cleared ends the process at once, as it did
/// before. One while they are still out stops the gate, which makes the
/// install unwind through its refusal path and take back the
/// virtual-store entries it placed, and cancels the install. Once that
/// is done ([`Self::finish`]), or after [`UNWIND_LIMIT`] or a second
/// signal, `package.json` is put back and the process dies from the
/// signal.
pub(super) struct StopWatcher {
    stopped_by: Arc<OnceLock<i32>>,
    rollback: Arc<RefusedAddRollback>,
    _task: tokio_util::task::AbortOnDropHandle<()>,
}

/// How long a stopped add waits for the install to unwind.
const UNWIND_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

impl StopWatcher {
    pub(super) fn start(
        rollback: Arc<RefusedAddRollback>,
        verdict: crate::commands::add_supply_chain::AddGateVerdict,
        gate_task: tokio::task::AbortHandle,
        control: crate::commands::install::InstallControl,
    ) -> Self {
        let stopped_by = Arc::new(OnceLock::new());
        let mut signals = TerminationSignals::register();
        let task = {
            let (stopped_by, rollback) = (stopped_by.clone(), rollback.clone());
            tokio::spawn(async move {
                let signal = signals.recv().await;
                if verdict.has_cleared() {
                    die_from(signal);
                }
                let _ = stopped_by.set(signal);
                gate_task.abort();
                control.cancel();
                tokio::select! {
                    _ = tokio::time::sleep(UNWIND_LIMIT) => {}
                    _ = signals.recv() => {}
                }
                restore_and_die(&rollback, signal)
            })
        };
        Self {
            stopped_by,
            rollback,
            _task: tokio_util::task::AbortOnDropHandle::new(task),
        }
    }

    /// The add is done. If a signal stopped it, finish dying from that.
    pub(super) fn finish(self) {
        if let Some(&signal) = self.stopped_by.get() {
            restore_and_die(&self.rollback, signal);
        }
    }
}

fn restore_and_die(rollback: &RefusedAddRollback, signal: i32) -> ! {
    if let Err(error) = rollback.restore() {
        tracing::debug!("could not restore package.json: {error}");
    }
    die_from(signal)
}

/// The termination signals an `aube add` restores `package.json` for
/// before dying from them.
struct TerminationSignals {
    #[cfg(unix)]
    signals: [(libc::c_int, Option<tokio::signal::unix::Signal>); 4],
}

impl TerminationSignals {
    /// Start catching SIGINT, SIGTERM, SIGHUP and SIGQUIT. One that can't
    /// be caught keeps its default action.
    fn register() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let catch = |number: libc::c_int, kind: SignalKind| {
                let stream = signal(kind)
                    .inspect_err(|e| tracing::debug!("could not catch signal {number}: {e}"))
                    .ok();
                (number, stream)
            };
            Self {
                signals: [
                    catch(libc::SIGINT, SignalKind::interrupt()),
                    catch(libc::SIGTERM, SignalKind::terminate()),
                    catch(libc::SIGHUP, SignalKind::hangup()),
                    catch(libc::SIGQUIT, SignalKind::quit()),
                ],
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// The first signal caught. Never resolves on other platforms.
    async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        {
            async fn next(signal: &mut (libc::c_int, Option<tokio::signal::unix::Signal>)) -> i32 {
                match &mut signal.1 {
                    Some(stream) => {
                        stream.recv().await;
                        signal.0
                    }
                    None => std::future::pending().await,
                }
            }
            let [int, term, hup, quit] = &mut self.signals;
            tokio::select! {
                number = next(int) => number,
                number = next(term) => number,
                number = next(hup) => number,
                number = next(quit) => number,
            }
        }
        #[cfg(not(unix))]
        {
            std::future::pending().await
        }
    }
}

/// Die from `signal` as the default action would have.
fn die_from(signal: i32) -> ! {
    crate::progress::restore_terminal_now();
    #[cfg(unix)]
    // SAFETY: resetting a signal to its default disposition and raising
    // it are plain libc calls with a valid signal number.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
    std::process::exit(128 + signal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restore that comes while the add's write is under way waits for
    /// it, then puts back what it replaced.
    #[test]
    fn restore_during_the_write_waits_for_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        let before = b"{\"name\":\"before\"}\n".to_vec();
        let after = b"{\"name\":\"after\"}\n".to_vec();
        std::fs::write(&path, &before).unwrap();
        let rollback = RefusedAddRollback::capture(&path, dir.path());
        let record = rollback.write_record();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer = {
            let (path, before, after) = (path.clone(), before.clone(), after.clone());
            std::thread::spawn(move || {
                record.record(|| {
                    started_tx.send(()).unwrap();
                    std::fs::write(&path, &after).unwrap();
                    // Long enough for the restore below to start.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    Ok(ManifestWrite { before, after })
                })
            })
        };
        started_rx.recv().unwrap();
        rollback.restore().unwrap();
        writer.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// Once restored, a later write by the add is refused.
    #[test]
    fn write_after_a_restore_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        std::fs::write(&path, b"{}\n").unwrap();
        let rollback = RefusedAddRollback::capture(&path, dir.path());
        rollback.restore().unwrap();
        let wrote = std::cell::Cell::new(false);
        let result = rollback.write_record().record(|| {
            wrote.set(true);
            Ok(ManifestWrite {
                before: Vec::new(),
                after: Vec::new(),
            })
        });
        assert!(result.is_err());
        assert!(!wrote.get());
    }
}
