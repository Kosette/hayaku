use std::path::Path;

use crate::config::ScoopPaths;
use crate::core::fs_ops::{normalize_rel_path, safe_join_rel, validate_path_segment};
use crate::error::{HayakuError, Result};
use crate::manifest::{BinSpec, ScoopVarContext};
use crate::platform;

/// Create Scoop-compatible shims pointing through `apps/<app>/current/<bin.target>`.
pub fn create_app_shims(
    paths: &ScoopPaths,
    app: &str,
    version: &str,
    bins: &[BinSpec],
    global: bool,
) -> Result<()> {
    if bins.is_empty() {
        return Ok(());
    }
    let shims_dir = paths.shims_dir(global);
    let current_dir = paths.app_current_dir(app, global);
    let var_ctx = ScoopVarContext::from_paths(paths, app, version, global);

    for bin in bins {
        let alias = validate_path_segment(&bin.alias, "shim alias")?;
        let target_norm = normalize_rel_path(bin.target.trim());
        if target_norm.contains(['\r', '\n', '\0']) {
            return Err(HayakuError::Other(format!(
                "unsafe shim target '{}': control characters are not allowed",
                bin.target
            )));
        }
        let (target, is_relative) = if Path::new(&target_norm).is_absolute() {
            (Path::new(&target_norm).to_path_buf(), false)
        } else {
            (
                safe_join_rel(&current_dir, &bin.target, "bin target")?,
                true,
            )
        };
        if is_relative && !target.exists() {
            crate::ui::warn(&format!(
                "shim target '{}' for '{}' does not exist at {}",
                bin.target,
                app,
                target.display()
            ));
        }
        let expanded_args = var_ctx.expand_lines(&bin.args);
        if expanded_args.iter().any(|a| a.contains(['\r', '\n', '\0'])) {
            return Err(HayakuError::Other(format!(
                "unsafe shim args for '{alias}': newlines are not allowed"
            )));
        }
        platform::create_shim(&shims_dir, &paths.root, &target, alias, &expanded_args)?;
    }
    Ok(())
}

/// Remove all shims declared by an app's manifest.
pub fn remove_app_shims(paths: &ScoopPaths, bins: &[BinSpec], global: bool) -> Result<()> {
    let shims_dir = paths.shims_dir(global);
    for bin in bins {
        let Ok(alias) = validate_path_segment(&bin.alias, "shim alias") else {
            continue;
        };
        platform::remove_shim(&shims_dir, alias)?;
    }
    Ok(())
}
