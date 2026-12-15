use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
};

use crate::error::{HayakuError, Result};

pub fn create_dir_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }
    if fs::symlink_metadata(link).is_ok() {
        remove_link(link)?;
    }
    junction::create(target, link).map_err(|e| {
        HayakuError::Platform(format!(
            "failed to create junction {:?} -> {:?}: {}",
            link, target, e
        ))
    })
}

pub fn create_file_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }
    if fs::symlink_metadata(link).is_ok() {
        remove_link(link)?;
    }
    // 1. Prefer file symlink (requires Developer Mode or Administrator privileges)
    if std::os::windows::fs::symlink_file(target, link).is_ok() {
        return Ok(());
    }
    // 2. Fallback to NTFS hard link (no admin needed, matches Scoop; removing link preserves persist target)
    fs::hard_link(target, link).map_err(|e| {
        HayakuError::Platform(format!(
            "failed to link persisted file {:?} -> {:?}: {e}. \
             Ensure apps/ and persist/ are on the same NTFS volume or enable Windows Developer Mode",
            link, target
        ))
    })
}

pub fn is_link(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        Err(_) => false,
    }
}

pub fn remove_link(link: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(link) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(link, e)),
    };

    let is_dir_entry = meta.is_dir()
        || (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
        || junction::exists(link).unwrap_or(false);

    if is_dir_entry {
        // Strip the reparse point tag first so `link` becomes an ordinary empty directory
        // (never touching the target), then clear read-only attribute and remove the empty dir.
        let _ = junction::delete(link);
        if let Ok(m) = fs::symlink_metadata(link)
            && !is_link(link)
        {
            clear_readonly_attr(link, &m);
        }
        fs::remove_dir(link).map_err(|e| HayakuError::io_path(link, e))?;
    } else {
        if !meta.file_type().is_symlink() {
            clear_readonly_attr(link, &meta);
        }
        fs::remove_file(link).map_err(|e| HayakuError::io_path(link, e))?;
    }
    Ok(())
}

fn clear_readonly_attr(path: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

pub fn read_link_target(link: &Path) -> Result<PathBuf> {
    if let Ok(target) = junction::get_target(link) {
        return Ok(target);
    }
    fs::read_link(link).map_err(|e| HayakuError::io_path(link, e))
}
