use std::path::{Path, PathBuf};

use crate::error::Result;

#[cfg(not(windows))]
mod unix_sim;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
use unix_sim as imp;
#[cfg(windows)]
use windows as imp;

/// Execution context passed to manifest lifecycle scripts.
#[derive(Debug, Clone)]
pub struct ScriptContext {
    pub app: String,
    pub version: String,
    pub bucket: Option<String>,
    pub architecture: String,
    pub cmd: String,
    pub global: bool,
    pub dir: PathBuf,
    pub original_dir: PathBuf,
    pub persist_dir: PathBuf,
    pub scoop_dir: PathBuf,
    pub global_dir: PathBuf,
    pub buckets_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub cfg_path: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub fname: Option<String>,
    /// Environment variables set by this app or its dependencies that must be visible immediately.
    pub extra_env: Vec<(String, String)>,
    /// PATH entries added by this app or its dependencies to prepend to child process PATH.
    pub extra_paths: Vec<PathBuf>,
}

/// Detect the default Scoop architecture string for the current host.
pub fn default_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_pointer_width = "64") {
        "64bit"
    } else {
        "32bit"
    }
}

/// Create a directory junction (Windows) or symlink (Unix).
pub fn create_dir_link(link: &Path, target: &Path) -> Result<()> {
    imp::create_dir_link(link, target)
}

/// Create a file symlink / hardlink (Windows) or symlink (Unix).
pub fn create_file_link(link: &Path, target: &Path) -> Result<()> {
    imp::create_file_link(link, target)
}

/// Return true if `path` is a symlink or Windows reparse point (junction).
/// Never follows links.
pub fn is_link(path: &Path) -> bool {
    imp::is_link(path)
}

/// Safely unlink a directory junction or symlink WITHOUT deleting or traversing its target.
pub fn remove_link(link: &Path) -> Result<()> {
    imp::remove_link(link)
}

/// Read the target of a directory junction or symlink.
pub fn read_link_target(link: &Path) -> Result<PathBuf> {
    imp::read_link_target(link)
}

/// Create a Scoop-compatible shim for `target` under `shims_dir`.
pub fn create_shim(
    shims_dir: &Path,
    scoop_root: &Path,
    target: &Path,
    alias: &str,
    args: &[String],
) -> Result<()> {
    imp::create_shim(shims_dir, scoop_root, target, alias, args)
}

/// Remove all shim files associated with `alias`.
pub fn remove_shim(shims_dir: &Path, alias: &str) -> Result<()> {
    imp::remove_shim(shims_dir, alias)
}

/// Batched environment & PATH updater (commits once and broadcasts WM_SETTINGCHANGE once on Windows).
pub struct EnvBatch {
    inner: imp::EnvBatchImpl,
}

impl EnvBatch {
    pub fn new(scoop_root: &Path, global: bool) -> Self {
        Self {
            inner: imp::EnvBatchImpl::new(scoop_root, global),
        }
    }

    pub fn add_path(&mut self, path: &Path) {
        self.inner.add_path(path);
    }

    pub fn remove_path(&mut self, path: &Path) {
        self.inner.remove_path(path);
    }

    pub fn add_psmodule_path(&mut self, path: &Path) {
        self.inner.add_psmodule_path(path);
    }

    pub fn set_var(&mut self, key: &str, value: &str) {
        self.inner.set_var(key, value);
    }

    pub fn remove_var(&mut self, key: &str) {
        self.inner.remove_var(key);
    }

    pub fn commit(self) -> Result<()> {
        self.inner.commit()
    }

    /// Commit environment mutations to persistent storage without broadcasting `WM_SETTINGCHANGE`.
    /// Returns `true` if any value changed; caller should call `broadcast_env_change()` once afterward.
    pub fn commit_no_broadcast(self) -> Result<bool> {
        self.inner.commit_no_broadcast()
    }
}

/// Broadcast a single `WM_SETTINGCHANGE` ("Environment") notification on Windows (no-op on Unix).
pub fn broadcast_env_change() {
    imp::broadcast_env_change();
}

/// Run manifest PowerShell lifecycle scripts (`pre_install`, `post_install`, `installer`, etc.).
pub async fn run_lifecycle_scripts(
    phase: &str,
    scripts: &[String],
    ctx: &ScriptContext,
) -> Result<()> {
    if scripts.is_empty() {
        return Ok(());
    }
    imp::run_lifecycle_scripts(phase, scripts, ctx).await
}

/// Execute a manifest `installer.file` or `uninstaller.file` executable/script.
pub async fn run_installer_file(
    phase: &str,
    file_path: &Path,
    args: &[String],
    work_dir: &Path,
    ctx: &ScriptContext,
) -> Result<()> {
    imp::run_installer_file(phase, file_path, args, work_dir, ctx).await
}

/// Create a Start Menu shortcut (`.lnk` on Windows, metadata stub on Unix simulation).
pub fn create_shortcut(
    scoop_root: &Path,
    global: bool,
    name: &str,
    target: &Path,
    working_dir: &Path,
    args: Option<&str>,
    icon: Option<(&Path, i32)>,
) -> Result<()> {
    imp::create_shortcut(scoop_root, global, name, target, working_dir, args, icon)
}

/// Remove a Start Menu shortcut and prune empty parent subdirectories under `Scoop Apps`.
pub fn remove_shortcut(scoop_root: &Path, global: bool, name: &str) -> Result<()> {
    imp::remove_shortcut(scoop_root, global, name)
}
