use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};

/// Fine-grained per-app non-blocking advisory file lock.
///
/// Locking app `foo` never blocks read commands (`search`/`list`/`cat`/`status`)
/// or concurrent installs/updates of independent app `bar`.
pub struct AppLock {
    _file: File,
    _path: PathBuf,
}

impl AppLock {
    pub fn try_acquire(paths: &ScoopPaths, app_name: &str) -> Result<Self> {
        let locks_dir = paths.locks_dir();
        fs::create_dir_all(&locks_dir).map_err(|e| HayakuError::io_path(&locks_dir, e))?;

        let sanitized: String = app_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let lock_path = locks_dir.join(format!("{sanitized}.lock"));

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| HayakuError::io_path(&lock_path, e))?;

        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                _path: lock_path,
            }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(HayakuError::LockBusy(app_name.to_string()))
            }
            Err(std::fs::TryLockError::Error(e)) => Err(HayakuError::io_path(&lock_path, e)),
        }
    }
}
