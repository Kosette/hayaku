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

    // Script targets (.cmd/.bat/.ps1) get lightweight wrapper scripts, matching Scoop behavior.
    match ext.as_str() {
        "ps1" => {
            let shim_ps1 = shims_dir.join(format!("{alias}.ps1"));
            let content = format_ps1_shim(&target_str, args);
            fs::write(&shim_ps1, content).map_err(|e| HayakuError::io_path(&shim_ps1, e))?;
            let shim_cmd = shims_dir.join(format!("{alias}.cmd"));
            let ps1_path_str = shim_ps1.to_string_lossy();
            let safe_ps1 = escape_cmd_literal(&ps1_path_str, "ps1 shim path")?;
            let cmd_content = format!(
                "@echo off\r\npowershell -NoProfile -ExecutionPolicy Bypass -File \"{safe_ps1}\" %*\r\n"
            );
            fs::write(&shim_cmd, cmd_content).map_err(|e| HayakuError::io_path(&shim_cmd, e))?;
            return Ok(());
        }
        "cmd" | "bat" => {
            return write_cmd_shim(shims_dir, alias, &target_str, args);
        }
        _ => {}
    }

    // Write Scoop-standard .shim metadata file
    let args_str = args.join(" ");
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
        write_cmd_shim(shims_dir, alias, &target_str, args)?;
    }

    Ok(())
}

/// Format a `.ps1` shim invoking `target` with each argument individually single-quoted so
/// manifest `bin` args can never inject PowerShell statements or subexpressions (`;`, `$()`, `` ` ``).
fn format_ps1_shim(target_str: &str, args: &[String]) -> String {
    let ps_target = ps_escape(target_str);
    if args.is_empty() {
        format!("& '{ps_target}' @args\n")
    } else {
        let quoted_args: Vec<String> = args.iter().map(|a| format!("'{}'", ps_escape(a))).collect();
        format!("& '{ps_target}' {} @args\n", quoted_args.join(" "))
    }
}

/// Validate a string placed inside double quotes in a `.cmd` batch file, escaping `%` -> `%%`
/// so environment variable expansion cannot be smuggled and rejecting quotes/newlines/NUL.
fn escape_cmd_literal(raw: &str, kind: &str) -> Result<String> {
    if raw.contains(['"', '\r', '\n', '\0']) || raw.chars().any(|c| c.is_control()) {
        return Err(HayakuError::Platform(format!("unsafe {kind} '{raw}'")));
    }
    Ok(raw.replace('%', "%%"))
}

/// Format a single argument for a `.cmd` batch shim: rejects quotes/control chars, escapes `%`,
/// and double-quotes any argument containing spaces or `cmd.exe` shell metacharacters.
fn format_cmd_arg(arg: &str) -> Result<String> {
    let escaped = escape_cmd_literal(arg, "cmd shim arg")?;
    let needs_quotes = escaped.is_empty()
        || escaped.chars().any(|c| {
            c.is_whitespace()
                || matches!(c, '&' | '|' | '<' | '>' | '(' | ')' | '^' | ';' | ',' | '=')
        });
    if needs_quotes {
        Ok(format!("\"{escaped}\""))
    } else {
        Ok(escaped)
    }
}

fn write_cmd_shim(shims_dir: &Path, alias: &str, target_str: &str, args: &[String]) -> Result<()> {
    let safe_target = escape_cmd_literal(target_str, "cmd shim target")?;
    let mut formatted_args = Vec::with_capacity(args.len());
    for a in args {
        formatted_args.push(format_cmd_arg(a)?);
    }
    let shim_cmd = shims_dir.join(format!("{alias}.cmd"));
    let content = if formatted_args.is_empty() {
        format!("@\"{safe_target}\" %*\r\n")
    } else {
        format!("@\"{safe_target}\" {} %*\r\n", formatted_args.join(" "))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ps1_and_cmd_shim_escaping_and_injection_defense() {
        // .ps1 shim: single-quotes target and every arg, neutralizing `;`, `$()`, and `'`
        let ps1 = format_ps1_shim(
            r"C:\Users\O'Brien\scoop\apps\demo\current\run.ps1",
            &[
                "--flag".to_string(),
                "a; Write-Host $(whoami)".to_string(),
                "it's".to_string(),
            ],
        );
        assert_eq!(
            ps1,
            "& 'C:\\Users\\O''Brien\\scoop\\apps\\demo\\current\\run.ps1' '--flag' 'a; Write-Host $(whoami)' 'it''s' @args\n"
        );

        // .cmd shim args: clean args stay unquoted; whitespace/metacharacters get double-quoted; `%` -> `%%`
        assert_eq!(format_cmd_arg("--greet").unwrap(), "--greet");
        assert_eq!(format_cmd_arg("hello world").unwrap(), "\"hello world\"");
        assert_eq!(format_cmd_arg("foo&calc").unwrap(), "\"foo&calc\"");
        assert_eq!(format_cmd_arg("a|b").unwrap(), "\"a|b\"");
        assert_eq!(format_cmd_arg("%TEMP%\\x").unwrap(), "%%TEMP%%\\x");
        assert_eq!(
            format_cmd_arg("%PATH% & dir").unwrap(),
            "\"%%PATH%% & dir\""
        );
        assert_eq!(format_cmd_arg("").unwrap(), "\"\"");

        // Unsafe quotes, newlines, NUL, and control chars must be rejected
        assert!(format_cmd_arg("bad\"arg").is_err());
        assert!(format_cmd_arg("bad\r\ncalc").is_err());
        assert!(format_cmd_arg("bad\0arg").is_err());
        assert!(escape_cmd_literal("C:\\bad\"path\\app.exe", "target").is_err());
        assert!(escape_cmd_literal("C:\\ok\npath", "target").is_err());
    }
}
