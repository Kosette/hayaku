use std::fs;
use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::core::fs_ops::validate_path_segment;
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

    let safe_name = validate_path_segment(&spec.name, "psmodule name")?;
    let link_path = modules_dir.join(safe_name);
    let current_dir = paths.app_current_dir(app, global);
    platform::create_dir_link(&link_path, &current_dir)?;
    Ok(modules_dir)
}

/// Safely unlink `modules/<name>` without touching target files inside `apps/<app>` or real directories.
pub fn remove_psmodule(paths: &ScoopPaths, spec: &PsModuleSpec, global: bool) -> Result<()> {
    let modules_dir = paths.modules_dir(global);
    let Ok(safe_name) = validate_path_segment(&spec.name, "psmodule name") else {
        return Ok(());
    };
    let link_path = modules_dir.join(safe_name);
    if platform::is_link(&link_path) {
        platform::remove_link(&link_path)?;
    }
    Ok(())
}
