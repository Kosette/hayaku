use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::core::fs_ops::{normalize_rel_path, safe_join_rel};
use crate::error::{HayakuError, Result};
use crate::manifest::{ScoopVarContext, ShortcutSpec};
use crate::platform;

/// Create Start Menu shortcuts pointing through `apps/<app>/current/<target>`.
pub fn create_app_shortcuts(
    paths: &ScoopPaths,
    app: &str,
    version: &str,
    shortcuts: &[ShortcutSpec],
    global: bool,
) -> Result<()> {
    if shortcuts.is_empty() {
        return Ok(());
    }
    let current_dir = paths.app_current_dir(app, global);
    let scoop_root = paths.base_dir(global);
    let var_ctx = ScoopVarContext::from_paths(paths, app, version, global);

    for sc in shortcuts {
        let target_expanded = var_ctx.expand_str(&sc.target);
        if target_expanded.contains(['\r', '\n', '\0']) {
            return Err(HayakuError::Other(format!(
                "unsafe shortcut target '{}': control characters are not allowed",
                sc.target
            )));
        }
        let target = resolve_shortcut_path(&current_dir, &target_expanded, "shortcut target")?;
        let working_dir = target.parent().unwrap_or(&current_dir);

        let expanded_args = sc.args.as_deref().map(|a| var_ctx.expand_str(a));
        if expanded_args
            .as_deref()
            .is_some_and(|a| a.contains(['\r', '\n', '\0']))
        {
            return Err(HayakuError::Other(format!(
                "unsafe shortcut args for '{}': control characters are not allowed",
                sc.name
            )));
        }

        // 支持 Scoop 的 icon 写法："app.ico" 或 "app.exe,0"（支持 $dir/$persist_dir 等变量）
        let parsed_icon: Option<(PathBuf, i32)> = match sc.icon.as_deref() {
            Some(raw) => {
                let expanded = var_ctx.expand_str(raw);
                if expanded.contains(['\r', '\n', '\0']) {
                    return Err(HayakuError::Other(format!(
                        "unsafe shortcut icon '{}': control characters are not allowed",
                        raw
                    )));
                }
                let (path_part, idx) = match expanded.rsplit_once(',') {
                    Some((p, i)) => match i.trim().parse::<i32>() {
                        Ok(num) => (p.trim(), num),
                        Err(_) => (expanded.trim(), 0),
                    },
                    None => (expanded.trim(), 0),
                };
                Some((
                    resolve_shortcut_path(&current_dir, path_part, "shortcut icon")?,
                    idx,
                ))
            }
            None => None,
        };

        let icon_ref = parsed_icon.as_ref().map(|(p, idx)| (p.as_path(), *idx));

        platform::create_shortcut(
            scoop_root,
            global,
            &sc.name,
            &target,
            working_dir,
            expanded_args.as_deref(),
            icon_ref,
        )?;
    }
    Ok(())
}

/// Remove Start Menu shortcuts declared by an app's manifest.
pub fn remove_app_shortcuts(
    paths: &ScoopPaths,
    shortcuts: &[ShortcutSpec],
    global: bool,
) -> Result<()> {
    let scoop_root = paths.base_dir(global);
    for sc in shortcuts {
        platform::remove_shortcut(scoop_root, global, &sc.name)?;
    }
    Ok(())
}

fn resolve_shortcut_path(current_dir: &std::path::Path, raw: &str, kind: &str) -> Result<PathBuf> {
    let norm = normalize_rel_path(raw.trim());
    let p = std::path::Path::new(&norm);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        safe_join_rel(current_dir, raw, kind)
    }
}
