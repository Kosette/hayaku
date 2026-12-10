use crate::config::ScoopPaths;
use crate::error::Result;
use crate::manifest::BinSpec;
use crate::platform;

/// Create Scoop-compatible shims pointing through `apps/<app>/current/<bin.target>`.
pub fn create_app_shims(
    paths: &ScoopPaths,
    app: &str,
    bins: &[BinSpec],
    global: bool,
) -> Result<()> {
    let shims_dir = paths.shims_dir(global);
    let current_dir = paths.app_current_dir(app, global);

    for bin in bins {
        let rel = crate::core::fs_ops::normalize_rel_path(&bin.target);
        let target = current_dir.join(&rel);
        platform::create_shim(&shims_dir, &paths.root, &target, &bin.alias, &bin.args)?;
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
