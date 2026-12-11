use crate::config::ScoopPaths;
use crate::error::Result;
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
        let rel = crate::core::fs_ops::normalize_rel_path(&bin.target);
        let target = current_dir.join(&rel);
        let expanded_args = var_ctx.expand_lines(&bin.args);
        platform::create_shim(&shims_dir, &paths.root, &target, &bin.alias, &expanded_args)?;
    }
    Ok(())
}

/// Remove all shims declared by an app's manifest.
pub fn remove_app_shims(paths: &ScoopPaths, bins: &[BinSpec], global: bool) -> Result<()> {
    let shims_dir = paths.shims_dir(global);
    for bin in bins {
        platform::remove_shim(&shims_dir, &bin.alias)?;
    }
    Ok(())
}
