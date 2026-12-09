//! The exclusive lock file that keeps two live runs from overlapping (one run at a time).

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The lock file in the temporary folder.
pub const LOCK_FILE_NAME: &str = "tradesmart-rust-live.lock";

/// Holds the lock; dropping it removes the file.
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // A lock that cannot be removed is reported by the next run's refusal, which names the file.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Creates the lock file in `dir`; fails when it already exists (another live run holds it) or cannot be created.
pub fn take(dir: &Path) -> Result<LockGuard, String> {
    let path = dir.join(LOCK_FILE_NAME);
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(_) => Ok(LockGuard { path }),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(format!(
            "another live run holds {}: the live suite runs one at a time (remove the file only if no run is active)",
            path.display()
        )),
        Err(err) => Err(format!(
            "cannot create the lock file {}: {err}",
            path.display()
        )),
    }
}
