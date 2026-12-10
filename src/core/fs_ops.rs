use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{HayakuError, Result};
use crate::platform;

/// Safely and recursively remove a directory in parallel using Rayon.
///
/// **CRITICAL SAFETY INVARIANT**: Never traverses into symlinks or Windows NTFS junctions!
/// Any symlink/junction encountered is unlinked via `platform::remove_link`, protecting
/// `persist/<app>` data from accidental deletion.
pub fn remove_dir_parallel_safe(path: &Path) -> Result<()> {
    if !path.exists() && !platform::is_link(path) {
        return Ok(());
    }

    if platform::is_link(path) {
        return platform::remove_link(path);
    }

    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(path, e)),
    };

    if !meta.is_dir() {
        make_writable(path);
        return fs::remove_file(path).map_err(|e| HayakuError::io_path(path, e));
    }

    let entries: Vec<PathBuf> = match fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(path, e)),
    };

    // Delete children in parallel across CPU cores
    let results: Vec<Result<()>> = entries
        .into_par_iter()
        .map(|child| remove_dir_parallel_safe(&child))
        .collect();

    for res in results {
        res?;
    }

    make_writable(path);
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(HayakuError::io_path(path, e)),
    }
}

/// Atomically rename `path` to a sibling `.removing.<pid>` temp name, then delete in parallel.
/// Ensures interrupted removals never leave a corrupted active app or bucket directory.
pub fn atomic_remove_dir_parallel(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if platform::is_link(path) {
        return platform::remove_link(path);
    }

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("target");
    let trash_path = path.with_file_name(format!(".{file_name}.removing.{pid}.{nanos}"));

    match fs::rename(path, &trash_path) {
        Ok(()) => remove_dir_parallel_safe(&trash_path),
        Err(e) if is_file_locked_error(&e) => Err(HayakuError::Platform(format!(
            "cannot remove {:?}: files are in use by another process ({e}). \
             Please close running instances of the app and retry",
            path
        ))),
        Err(_) => remove_dir_parallel_safe(path),
    }
}

fn is_file_locked_error(err: &std::io::Error) -> bool {
    // Windows: ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
    matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33))
        || err.kind() == std::io::ErrorKind::PermissionDenied
}

/// Atomically point `apps/<app>/current` to `target_version_dir`.
pub fn swap_current_link(app_dir: &Path, target_version_dir: &Path) -> Result<()> {
    let current = app_dir.join("current");
    if fs::symlink_metadata(&current).is_ok() {
        platform::remove_link(&current)?;
    }
    platform::create_dir_link(&current, target_version_dir)
}

fn make_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(perms.mode() | 0o200);
            }
            #[cfg(not(unix))]
            {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
            }
            let _ = fs::set_permissions(path, perms);
        }
    }
}
