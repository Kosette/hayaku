use std::fs;
use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::core::fs_ops::safe_join_rel;
use crate::error::{HayakuError, Result};
use crate::manifest::PsModuleSpec;
use crate::platform;

/// Link a Scoop PowerShell module (`modules/<name>` -> `apps/<app>/current`) and return
/// the parent `modules/` directory so the caller can register it in `PSModulePath`.
pub fn install_psmodule(
    paths: &ScoopPaths,
    app: &str,
    spec: &PsModuleSpec,
    global: bool,
) -> Result<PathBuf> {
    let modules_dir = paths.modules_dir(global);
    fs::create_dir_all(&modules_dir).map_err(|e| HayakuError::io_path(&modules_dir, e))?;

    let link_path = safe_join_rel(&modules_dir, &spec.name, "psmodule")?;
    let current_dir = paths.app_current_dir(app, global);
    platform::create_dir_link(&link_path, &current_dir)?;
    Ok(modules_dir)
}

/// Safely unlink `modules/<name>` without touching target files inside `apps/<app>`.
pub fn remove_psmodule(paths: &ScoopPaths, spec: &PsModuleSpec, global: bool) -> Result<()> {
    let modules_dir = paths.modules_dir(global);
    let Ok(link_path) = safe_join_rel(&modules_dir, &spec.name, "psmodule") else {
        return Ok(());
    };
    if platform::is_link(&link_path) || link_path.exists() {
        platform::remove_link(&link_path)?;
    }
    Ok(())
}
