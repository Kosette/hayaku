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
    if !shims_dir.is_dir() || command == "." || command == ".." {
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
        if let Some(target) = resolve_windows_shim_files(shims_dir, stem) {
            return Some(target);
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

/// Resolve Windows shim wrapper files under `shims_dir`: unwrap `.ps1` targets before `.cmd`/`.bat`
/// wrappers (since `.ps1` shims always create a sibling `.cmd` launcher), then fall back to raw shim files.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_windows_shim_files(shims_dir: &Path, stem: &str) -> Option<PathBuf> {
    let ps1 = shims_dir.join(format!("{stem}.ps1"));
    if ps1.is_file()
        && let Some(target) = parse_ps1_shim_target(&ps1)
    {
        return Some(target);
    }
    for ext in ["cmd", "bat"] {
        let p = shims_dir.join(format!("{stem}.{ext}"));
        if p.is_file()
            && let Some(target) = parse_cmd_shim_target(&p)
        {
            return Some(target);
        }
    }
    for ext in ["exe", "cmd", "bat", "ps1"] {
        let p = shims_dir.join(format!("{stem}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn strip_exec_ext(cmd: &str) -> &str {
    for ext in [".exe", ".cmd", ".bat", ".ps1", ".com", ".shim"] {
        if cmd.len() > ext.len() {
            let start = cmd.len() - ext.len();
            if cmd.is_char_boundary(start) && cmd[start..].eq_ignore_ascii_case(ext) {
                return &cmd[..start];
            }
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

/// Parse `& '<target>' ...` from a Scoop/hayaku `.ps1` shim, properly unescaping PowerShell `''` quotes.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_ps1_shim_line(line: &str) -> Option<PathBuf> {
    let rest = line.trim().strip_prefix("& '")?;
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return (!out.is_empty()).then(|| PathBuf::from(out));
            }
        } else {
            out.push(c);
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn parse_ps1_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    parse_ps1_shim_line(line)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn parse_cmd_shim_target(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("@\""))?
        .trim();
    let rest = line.strip_prefix("@\"")?;
    let end = rest.find('"')?;
    let target = &rest[..end];
    (!target.is_empty()).then(|| PathBuf::from(target.replace("%%", "%")))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_exec_ext_utf8_and_parse_ps1_shim_line() {
        // Multi-byte UTF-8 inputs must never panic on byte-index slicing
        assert_eq!(strip_exec_ext("中文a"), "中文a");
        assert_eq!(strip_exec_ext("测试.exe"), "测试");
        assert_eq!(strip_exec_ext("a中.CMD"), "a中");
        assert_eq!(strip_exec_ext("工具.ps1"), "工具");
        assert_eq!(strip_exec_ext("日本語"), "日本語");
        assert_eq!(strip_exec_ext("git.EXE"), "git");
        assert_eq!(strip_exec_ext(".exe"), ".exe");

        // PowerShell `''` single-quote unescaping in `.ps1` shims
        assert_eq!(
            parse_ps1_shim_line(
                "& 'C:\\Users\\O''Brien\\scoop\\apps\\demo\\current\\run.ps1' '--flag' @args"
            ),
            Some(PathBuf::from(
                r"C:\Users\O'Brien\scoop\apps\demo\current\run.ps1"
            ))
        );
        assert_eq!(
            parse_ps1_shim_line("& 'C:\\tools\\app.ps1' @args"),
            Some(PathBuf::from(r"C:\tools\app.ps1"))
        );
        assert_eq!(parse_ps1_shim_line("& '' @args"), None);
        assert_eq!(parse_ps1_shim_line("not a shim"), None);
    }

    #[test]
    fn test_resolve_windows_shim_files_unwraps_ps1_with_sibling_cmd_launcher() {
        let tmp = tempfile::TempDir::new().unwrap();
        let shims = tmp.path();

        // `.ps1` shim creates BOTH `safeps.ps1` and `safeps.cmd` (PowerShell launcher)
        fs::write(
            shims.join("safeps.ps1"),
            "& 'C:\\Temp\\O''Brien scoop\\apps\\demo\\current\\echo_ps.ps1' '--flag' @args\n",
        )
        .unwrap();
        fs::write(
            shims.join("safeps.cmd"),
            "@echo off\r\npowershell -NoProfile -ExecutionPolicy Bypass -File \"C:\\Temp\\O'Brien scoop\\shims\\safeps.ps1\" %*\r\n",
        )
        .unwrap();

        assert_eq!(
            resolve_windows_shim_files(shims, "safeps"),
            Some(PathBuf::from(
                r"C:\Temp\O'Brien scoop\apps\demo\current\echo_ps.ps1"
            ))
        );

        // `.cmd` shim unwraps `@"<target>"` and unescapes `%%` -> `%`
        fs::write(
            shims.join("safecmd.cmd"),
            "@\"C:\\Temp\\100%%ok\\echo_cmd.cmd\" \"a&b\" %*\r\n",
        )
        .unwrap();
        assert_eq!(
            resolve_windows_shim_files(shims, "safecmd"),
            Some(PathBuf::from(r"C:\Temp\100%ok\echo_cmd.cmd"))
        );
    }
}
