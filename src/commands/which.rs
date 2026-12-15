use std::fs;
use std::path::{Path, PathBuf};

use crate::cli::WhichArgs;
use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: WhichArgs) -> Result<()> {
    let raw = args.command.trim();
    if raw.is_empty() || raw.contains(['\0', '\r', '\n']) || raw.chars().any(|c| c.is_control()) {
        return Err(HayakuError::Other(format!(
            "invalid command name '{}'",
            args.command
        )));
    }

    if let Some(found) = resolve_command(paths, raw) {
        println!("{}", found.display());
        return Ok(());
    }

    Err(HayakuError::Other(format!("command '{raw}' not found")))
}

fn resolve_command(paths: &ScoopPaths, command: &str) -> Option<PathBuf> {
    // Direct path query (contains `/` or `\`)
    if command.contains(['/', '\\']) {
        let p = PathBuf::from(command);
        return is_runnable_file(&p).then_some(p);
    }

    // 1. Check user & global Scoop shims first (and unwrap `.shim` / wrapper targets like `scoop which`)
    for global in [false, true] {
        if global && paths.shims_dir(true) == paths.shims_dir(false) {
            continue;
        }
        let shims_dir = paths.shims_dir(global);
        if let Some(target) = resolve_in_shims(&shims_dir, command) {
            ui::verbose(&format!(
                "which '{command}': resolved via shims ({}) -> {}",
                shims_dir.display(),
                target.display()
            ));
            return Some(target);
        }
    }

    // 2. Fall back to PATH search
    if let Some(path_var) = std::env::var_os("PATH") {
        let exts = candidate_extensions(command);
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for ext in &exts {
                let candidate = if ext.is_empty() {
                    dir.join(command)
                } else {
                    dir.join(format!("{command}{ext}"))
                };
                if is_runnable_file(&candidate) {
                    // If PATH hit a shim inside shims/, still resolve its `.shim` target if present
                    let stem = candidate
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(command);
                    if let Some(parent) = candidate.parent() {
                        let shim_meta = parent.join(format!("{stem}.shim"));
                        if let Some(real) = parse_dot_shim_target(&shim_meta) {
                            return Some(real);
                        }
                    }
                    ui::verbose(&format!(
                        "which '{command}': resolved via PATH -> {}",
                        candidate.display()
                    ));
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn resolve_in_shims(shims_dir: &Path, command: &str) -> Option<PathBuf> {
    if !shims_dir.is_dir() {
        return None;
    }

    // Strip known executable extension when checking `<stem>.shim`
    let stem = strip_exec_ext(command);

    // Prefer `.shim` metadata file (Scoop standard format: `path = "..."`)
    let dot_shim = shims_dir.join(format!("{stem}.shim"));
    if let Some(target) = parse_dot_shim_target(&dot_shim) {
        return Some(target);
    }

    // Check platform-specific shim files
    #[cfg(windows)]
    {
        for ext in ["exe", "cmd", "bat", "ps1"] {
            let p = shims_dir.join(format!("{stem}.{ext}"));
            if p.is_file() {
                if ext == "ps1"
                    && let Some(target) = parse_ps1_shim_target(&p)
                {
                    return Some(target);
                }
                if (ext == "cmd" || ext == "bat")
                    && let Some(target) = parse_cmd_shim_target(&p)
                {
                    return Some(target);
                }
                return Some(p);
            }
        }
    }

    #[cfg(not(windows))]
    {
        for name in [command, stem] {
            let p = shims_dir.join(name);
            if is_runnable_file(&p) {
                if let Some(target) = parse_unix_shim_target(&p) {
                    return Some(target);
                }
                return Some(p);
            }
        }
    }

    None
}

fn strip_exec_ext(cmd: &str) -> &str {
    for ext in [".exe", ".cmd", ".bat", ".ps1", ".com", ".shim"] {
        if cmd.len() > ext.len() && cmd[cmd.len() - ext.len()..].eq_ignore_ascii_case(ext) {
            return &cmd[..cmd.len() - ext.len()];
        }
    }
    cmd
}

/// Parse `path = "..."` from a Scoop `.shim` file.
fn parse_dot_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("path") {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() {
                    return Some(PathBuf::from(cleaned));
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn parse_ps1_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    let rest = line.strip_prefix("& '")?;
    let end = rest.find('\'')?;
    let target = rest[..end].replace("''", "'");
    (!target.is_empty()).then(|| PathBuf::from(target))
}

#[cfg(windows)]
fn parse_cmd_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("@\""))?
        .trim();
    let rest = line.strip_prefix("@\"")?;
    let end = rest.find('"')?;
    let target = &rest[..end];
    (!target.is_empty()).then(|| PathBuf::from(target))
}

#[cfg(not(windows))]
fn parse_unix_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("exec '") {
            if let Some(end) = rest.find('\'') {
                let target = &rest[..end];
                if !target.is_empty() {
                    return Some(PathBuf::from(target));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("exec \"")
            && let Some(end) = rest.find('"')
        {
            let target = &rest[..end];
            if !target.is_empty() {
                return Some(PathBuf::from(target));
            }
        }
    }
    None
}

fn candidate_extensions(command: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if Path::new(command).extension().is_some() {
            return vec![String::new()];
        }
        let pathext =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1".to_string());
        let mut exts: Vec<String> = pathext
            .split(';')
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .collect();
        if !exts.iter().any(|e| e.eq_ignore_ascii_case(".ps1")) {
            exts.push(".PS1".to_string());
        }
        exts
    }
    #[cfg(not(windows))]
    {
        let _ = command;
        vec![String::new()]
    }
}

fn is_runnable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}
