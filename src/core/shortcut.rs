use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::error::Result;
use crate::manifest::ShortcutSpec;
use crate::platform;

/// Create Start Menu shortcuts pointing through `apps/<app>/current/<target>`.
pub fn create_app_shortcuts(
    paths: &ScoopPaths,
    app: &str,
    shortcuts: &[ShortcutSpec],
    global: bool,
) -> Result<()> {
    if shortcuts.is_empty() {
        return Ok(());
    }
    let current_dir = paths.app_current_dir(app, global);
    let persist_dir = paths.app_persist_dir(app, global);
    let scoop_root = paths.base_dir(global);
    let sep = std::path::MAIN_SEPARATOR_STR;

    for sc in shortcuts {
        let target_rel = sc.target.replace(['/', '\\'], sep);
        let target = current_dir.join(&target_rel);
        let working_dir = target.parent().unwrap_or(&current_dir);

        let expanded_args = sc.args.as_deref().map(|a| {
            a.replace("$dir", &current_dir.to_string_lossy())
                .replace("$persist_dir", &persist_dir.to_string_lossy())
                .replace("$scoopdir", &scoop_root.to_string_lossy())
        });

        // 支持 Scoop 的 icon 写法："app.ico" 或 "app.exe,0"
        let parsed_icon: Option<(PathBuf, i32)> = sc.icon.as_deref().map(|raw| {
            let (path_part, idx) = match raw.rsplit_once(',') {
                Some((p, i)) => match i.trim().parse::<i32>() {
                    Ok(num) => (p.trim(), num),
                    Err(_) => (raw.trim(), 0),
                },
                None => (raw.trim(), 0),
            };
            let rel = path_part.replace(['/', '\\'], sep);
            (current_dir.join(rel), idx)
        });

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
