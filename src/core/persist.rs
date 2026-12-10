use std::fs;
use std::path::Path;

use crate::core::fs_ops::remove_dir_parallel_safe;
use crate::error::{HayakuError, Result};
use crate::manifest::PersistSpec;
use crate::platform;

/// Link Scoop `persist` entries between `version_dir` and `persist_app_dir`.
///
/// Mirrors Scoop semantics:
/// 1. If persistent target already exists: remove default file/dir in `version_dir` and link to persist.
/// 2. Else if `source` exists in `version_dir`: move it into `persist_app_dir` and link back.
/// 3. Else: create empty directory (or file if it looks like a file) in `persist_app_dir` and link.
pub fn link_persist_entries(
    version_dir: &Path,
    persist_app_dir: &Path,
    specs: &[PersistSpec],
) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(persist_app_dir).map_err(|e| HayakuError::io_path(persist_app_dir, e))?;

    for spec in specs {
        let source_rel = spec.source.replace('\\', "/");
        let target_rel = spec.target.replace('\\', "/");
        let src_path = version_dir.join(&source_rel);
        let dst_path = persist_app_dir.join(&target_rel);

        if let Some(parent) = src_path.parent() {
            fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
        }
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
        }

        if dst_path.exists() {
            // Existing persisted data takes precedence
            if platform::is_link(&src_path) {
                platform::remove_link(&src_path)?;
            } else if src_path.is_dir() {
                remove_dir_parallel_safe(&src_path)?;
            } else if src_path.exists() {
                fs::remove_file(&src_path).map_err(|e| HayakuError::io_path(&src_path, e))?;
            }
            if dst_path.is_dir() {
                platform::create_dir_link(&src_path, &dst_path)?;
            } else {
                platform::create_file_link(&src_path, &dst_path)?;
            }
        } else if src_path.exists() && !platform::is_link(&src_path) {
            // Seed persist directory with default data from the app archive
            let is_dir = src_path.is_dir();
            fs::rename(&src_path, &dst_path).map_err(|e| HayakuError::io_path(&dst_path, e))?;
            if is_dir {
                platform::create_dir_link(&src_path, &dst_path)?;
            } else {
                platform::create_file_link(&src_path, &dst_path)?;
            }
        } else {
            // Neither exists: create empty dir (or empty file if it has an extension)
            let looks_like_file = dst_path.extension().is_some();
            if looks_like_file {
                fs::write(&dst_path, b"").map_err(|e| HayakuError::io_path(&dst_path, e))?;
                platform::create_file_link(&src_path, &dst_path)?;
            } else {
                fs::create_dir_all(&dst_path).map_err(|e| HayakuError::io_path(&dst_path, e))?;
                platform::create_dir_link(&src_path, &dst_path)?;
            }
        }
    }

    Ok(())
}

/// Unlink all `persist` links in `version_dir` without touching `persist_app_dir`.
pub fn unlink_persist_entries(version_dir: &Path, specs: &[PersistSpec]) -> Result<()> {
    for spec in specs {
        let source_rel = spec.source.replace('\\', "/");
        let src_path = version_dir.join(&source_rel);
        if platform::is_link(&src_path) {
            platform::remove_link(&src_path)?;
        }
    }
    Ok(())
}
