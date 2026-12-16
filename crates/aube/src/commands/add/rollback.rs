//! Undoing what an `aube add` whose name gates ran alongside the install
//! changed before they refused: `package.json`, and the module
//! directories the install created in a project that had none.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(super) struct RefusedAddRollback {
    manifest_path: PathBuf,
    original: Vec<u8>,
    /// What the add wrote, once it has. A restore only replaces these
    /// bytes, so a change another program saved in between is kept.
    written: OnceLock<Vec<u8>>,
    /// Directories on the way to the virtual store that did not exist
    /// before the add, deepest first.
    created_dirs: Vec<PathBuf>,
}

impl RefusedAddRollback {
    /// Snapshot `manifest_path` and note which of the module directories
    /// under `install_root` are missing.
    pub(super) fn capture(manifest_path: &Path, install_root: &Path) -> miette::Result<Self> {
        let original = std::fs::read(manifest_path).map_err(|e| {
            miette::miette!(
                "failed to snapshot {} before add: {e}",
                manifest_path.display()
            )
        })?;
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
        Ok(Self {
            manifest_path: manifest_path.to_path_buf(),
            original,
            written: OnceLock::new(),
            created_dirs,
        })
    }

    /// Record what the add wrote to `package.json`.
    pub(super) fn note_written(&self) -> miette::Result<()> {
        let written = std::fs::read(&self.manifest_path).map_err(|e| {
            miette::miette!(
                "failed to read {} after add: {e}",
                self.manifest_path.display()
            )
        })?;
        // Only the first write is the add's.
        let _ = self.written.set(written);
        Ok(())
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
        let Some(written) = self.written.get() else {
            return Ok(());
        };
        let current = std::fs::read(&self.manifest_path).map_err(|e| e.to_string())?;
        if current == self.original {
            return Ok(());
        }
        if current != *written {
            return Err("package.json changed while the add ran, so it was left as is".into());
        }
        aube_util::fs_atomic::atomic_write(&self.manifest_path, &self.original)
            .map_err(|e| e.to_string())?;
        // `atomic_write` treats a rename it could not finish as done when
        // the target exists, so check what is there now.
        if std::fs::read(&self.manifest_path).map_err(|e| e.to_string())? != self.original {
            return Err("could not write it back".into());
        }
        Ok(())
    }
}

/// The termination signals an `aube add` restores `package.json` for
/// before dying from them.
pub(super) struct TerminationSignals {
    #[cfg(unix)]
    signals: [(libc::c_int, Option<tokio::signal::unix::Signal>); 4],
}

impl TerminationSignals {
    /// Start catching SIGINT, SIGTERM, SIGHUP and SIGQUIT. One that can't
    /// be caught keeps its default action.
    pub(super) fn register() -> Self {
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
    pub(super) async fn recv(&mut self) -> i32 {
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
pub(super) fn die_from(signal: i32) -> ! {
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
