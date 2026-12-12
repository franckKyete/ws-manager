//! Cross-process locks, one per workspace, so that the CLI, the daemon and plugin-driven
//! `ws` runs never mutate the same workspace at once.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::errors::WSError;
use crate::output::OutputHandler;

/// Longer than any honest operation; anyone who can read the file can hold the lock.
const PATIENCE: Duration = Duration::from_secs(600);

thread_local! {
    /// `flock` is per open file, so re-locking in the same thread would deadlock.
    static HELD: RefCell<HashSet<PathBuf>> = RefCell::default();
}

/// Held until dropped.
#[derive(Debug)]
pub struct WorkspaceLock {
    /// `None` for a nested acquisition: the outer guard owns the lock.
    held: Option<(PathBuf, File)>,
}

impl WorkspaceLock {
    /// Lock `workspace` of the project at `project_root`, waiting for other holders.
    pub fn acquire(project_root: &Path, workspace: &str) -> Result<Self, WSError> {
        Self::acquire_unless(project_root, workspace, &|| false)
    }

    /// [`acquire`](Self::acquire), giving up as soon as `cancelled` says so.
    pub fn acquire_unless(
        project_root: &Path,
        workspace: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, WSError> {
        let name = Path::new(workspace.trim_start_matches('@'))
            .file_name()
            .ok_or_else(|| WSError::Validation(format!("Invalid workspace name '{workspace}'")))?;
        let dir = project_root.join(".ws").join("locks");
        std::fs::create_dir_all(&dir)?;
        // The project may be writable by others: the lock must not be created elsewhere.
        for part in [project_root.join(".ws"), dir.clone()] {
            if std::fs::symlink_metadata(&part)?.is_symlink() {
                return Err(WSError::Validation(format!(
                    "{} must not be a symlink",
                    part.display()
                )));
            }
        }
        let mut path = dir.join(name).into_os_string();
        path.push(".lock");
        let path = PathBuf::from(path);
        if HELD.with_borrow(|held| held.contains(&path)) {
            return Ok(Self { held: None });
        }
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        // Something else may have planted a link or a FIFO there: neither follow nor hang.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        let file = options.open(&path)?;
        if file.try_lock().is_err() {
            OutputHandler::print_info(&format!(
                "Waiting for another ws process to finish with '{workspace}'..."
            ));
            let deadline = Instant::now() + PATIENCE;
            while file.try_lock().is_err() {
                if Instant::now() >= deadline || cancelled() {
                    return Err(WSError::Validation(format!(
                        "gave up waiting: {} is still locked",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        HELD.with_borrow_mut(|held| held.insert(path.clone()));
        Ok(Self {
            held: Some((path, file)),
        })
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        if let Some((path, _file)) = self.held.take() {
            HELD.with_borrow_mut(|held| held.remove(&path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join(".ws")).unwrap();
        assert!(WorkspaceLock::acquire(root.path(), "feat").is_err());
    }

    #[test]
    fn nesting_is_reentrant_and_other_threads_wait() {
        let root = tempfile::tempdir().unwrap();
        let outer = WorkspaceLock::acquire(root.path(), "@feat").unwrap();
        let inner = WorkspaceLock::acquire(root.path(), "feat").unwrap();
        drop(inner);
        let (tx, rx) = mpsc::channel();
        let path = root.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let _other = WorkspaceLock::acquire(&path, "feat").unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(outer);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }
}
