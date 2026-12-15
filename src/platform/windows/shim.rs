use std::fs;
use std::path::Path;

use crate::error::{HayakuError, Result};
use crate::platform::windows::links::is_link;
use crate::platform::windows::ps_escape;

pub fn create_shim(
    shims_dir: &Path,
    scoop_root: &Path,
    target: &Path,
    alias: &str,
    args: &[String],
) -> Result<()> {
    fs::create_dir_all(shims_dir).map_err(|e| HayakuError::io_path(shims_dir, e))?;

    let ext = target
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let target_str = target.to_string_lossy();
    let args_str = args.join(" ");

    // Script targets (.cmd/.bat/.ps1) get lightweight wrapper scripts, matching Scoop behavior.
    match ext.as_str() {
        "ps1" => {
            let shim_ps1 = shims_dir.join(format!("{alias}.ps1"));
            let ps_target = ps_escape(&target_str);
            let content = if args_str.is_empty() {
                format!("& '{ps_target}' @args\n")
            } else {
                format!("& '{ps_target}' {args_str} @args\n")
            };
            fs::write(&shim_ps1, content).map_err(|e| HayakuError::io_path(&shim_ps1, e))?;
            let shim_cmd = shims_dir.join(format!("{alias}.cmd"));
            let cmd_content = format!(
                "@echo off\r\npowershell -NoProfile -ExecutionPolicy Bypass -File \"{}\" {}\r\n",
                shim_ps1.display(),
                "%*"
            );
            fs::write(&shim_cmd, cmd_content).map_err(|e| HayakuError::io_path(&shim_cmd, e))?;
            return Ok(());
        }
        "cmd" | "bat" => {
            return write_cmd_shim(shims_dir, alias, &target_str, &args_str);
        }
        _ => {}
    }

    // Write Scoop-standard .shim metadata file
    let shim_file = shims_dir.join(format!("{alias}.shim"));
    let mut shim_content = format!("path = \"{target_str}\"\n");
    if !args_str.is_empty() {
        shim_content.push_str(&format!("args = {args_str}\n"));
    }
    fs::write(&shim_file, shim_content).map_err(|e| HayakuError::io_path(&shim_file, e))?;

    // Prefer copying existing native Scoop shim.exe if present; otherwise write a fast .cmd shim.
    let candidates = [
        scoop_root.join("apps/scoop/current/supporting/shims/kiennq/shim.exe"),
        scoop_root.join("apps/scoop/current/supporting/shims/71/shim.exe"),
        scoop_root.join("apps/scoop/current/supporting/shims/scoopcs/shim.exe"),
    ];

    if let Some(template) = candidates.iter().find(|p| p.is_file()) {
        let shim_exe = shims_dir.join(format!("{alias}.exe"));
        fs::copy(template, &shim_exe).map_err(|e| HayakuError::io_path(&shim_exe, e))?;
    } else {
        write_cmd_shim(shims_dir, alias, &target_str, &args_str)?;
    }

    Ok(())
}

fn write_cmd_shim(shims_dir: &Path, alias: &str, target_str: &str, args_str: &str) -> Result<()> {
    if target_str.contains(['"', '\r', '\n']) {
        return Err(HayakuError::Platform(format!(
            "unsafe cmd shim target '{target_str}'"
        )));
    }
    let shim_cmd = shims_dir.join(format!("{alias}.cmd"));
    let content = if args_str.is_empty() {
        format!("@\"{target_str}\" %*\r\n")
    } else {
        format!("@\"{target_str}\" {args_str} %*\r\n")
    };
    fs::write(&shim_cmd, content).map_err(|e| HayakuError::io_path(&shim_cmd, e))
}

pub fn remove_shim(shims_dir: &Path, alias: &str) -> Result<()> {
    for ext in ["exe", "shim", "cmd", "bat", "ps1"] {
        let p = shims_dir.join(format!("{alias}.{ext}"));
        if p.exists() || is_link(&p) {
            let _ = fs::remove_file(&p);
        }
    }
    let bare = shims_dir.join(alias);
    if bare.exists() || is_link(&bare) {
        let _ = fs::remove_file(&bare);
    }
    Ok(())
}
