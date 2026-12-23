use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{HayakuError, Result};
use crate::platform::ScriptContext;
use crate::platform::windows::ps_escape;

struct TempScriptGuard(PathBuf);

impl Drop for TempScriptGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Built-in Scoop-compatible PowerShell helper functions injected into manifest lifecycle scripts.
const SCOOP_PS_HELPERS: &str = include_str!("../scoop_helpers.ps1");

fn apply_script_process_env(cmd: &mut tokio::process::Command, ctx: &ScriptContext) {
    for (k, v) in &ctx.extra_env {
        cmd.env(k, v);
    }
    if !ctx.extra_paths.is_empty() {
        let mut combined: Vec<PathBuf> = ctx.extra_paths.clone();
        if let Some(existing) = std::env::var_os("PATH") {
            combined.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(combined) {
            cmd.env("PATH", joined);
        }
    }
}

pub async fn run_lifecycle_scripts(
    phase: &str,
    scripts: &[String],
    ctx: &ScriptContext,
) -> Result<()> {
    let Some(shell) = find_powershell() else {
        return Ok(());
    };

    let manifest_path_str = ctx
        .manifest_path
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let modules_dir = if ctx.global {
        ctx.global_dir.join("modules")
    } else {
        ctx.scoop_dir.join("modules")
    };

    // Inject standard Scoop variables + Scoop helper functions (keep ErrorActionPreference=Continue for compatibility)
    let vars_prelude = format!(
        r#"$app = '{app}'
$version = '{version}'
$bucket = '{bucket}'
$architecture = '{arch}'
$cmd = '{cmd}'
$fname = '{fname}'
$global = ${global}
$dir = '{dir}'
$original_dir = '{orig_dir}'
$persist_dir = '{persist_dir}'
$scoopdir = '{scoop_dir}'
$globaldir = '{global_dir}'
$bucketsdir = '{buckets_dir}'
$cachedir = '{cache_dir}'
$modulesdir = '{modules_dir}'
$cfgpath = '{cfg_path}'
$manifest = $null
foreach ($mfp in @('{manifest_path}', (Join-Path $dir 'scoop-manifest.json'), (Join-Path $dir 'manifest.json'))) {{
    if ($mfp -and (Test-Path -LiteralPath $mfp)) {{
        try {{ $manifest = Get-Content -LiteralPath $mfp -Raw -Encoding UTF8 | ConvertFrom-Json }} catch {{}}
        break
    }}
}}
"#,
        app = ps_escape(&ctx.app),
        version = ps_escape(&ctx.version),
        bucket = ps_escape(ctx.bucket.as_deref().unwrap_or("")),
        arch = ps_escape(&ctx.architecture),
        cmd = ps_escape(&ctx.cmd),
        fname = ps_escape(ctx.fname.as_deref().unwrap_or("")),
        global = if ctx.global { "true" } else { "false" },
        dir = ps_escape(&ctx.dir.to_string_lossy()),
        orig_dir = ps_escape(&ctx.original_dir.to_string_lossy()),
        persist_dir = ps_escape(&ctx.persist_dir.to_string_lossy()),
        scoop_dir = ps_escape(&ctx.scoop_dir.to_string_lossy()),
        global_dir = ps_escape(&ctx.global_dir.to_string_lossy()),
        buckets_dir = ps_escape(&ctx.buckets_dir.to_string_lossy()),
        cache_dir = ps_escape(&ctx.cache_dir.to_string_lossy()),
        modules_dir = ps_escape(&modules_dir.to_string_lossy()),
        cfg_path = ps_escape(&ctx.cfg_path.to_string_lossy()),
        manifest_path = ps_escape(&manifest_path_str),
    );

    // Clear $Error before manifest script execution, then fail cleanly if a direct call hits
    // CommandNotFoundException (e.g., missing Scoop helper) while keeping ErrorActionPreference=Continue
    // so harmless Remove-Item warnings on optional files still succeed.
    const POST_SCRIPT_CHECK: &str = r#"if ($Error.Count -gt 0) {
    foreach ($_hk_err in $Error) {
        if ($_hk_err.Exception -is [System.Management.Automation.CommandNotFoundException] -and
            (-not $_hk_err.InvocationInfo -or -not $_hk_err.InvocationInfo.MyCommand -or $_hk_err.InvocationInfo.MyCommand.Name -ne 'Get-Command')) {
            exit 1
        }
    }
}
"#;

    // Explicitly prepend UTF-8 BOM so Windows PowerShell 5.1 reads CJK paths as UTF-8 instead of ANSI
    let body = format!(
        "\u{feff}{vars_prelude}{SCOOP_PS_HELPERS}\n$Error.Clear()\n{}\n{POST_SCRIPT_CHECK}",
        scripts.join("\n")
    );

    let script_path = std::env::temp_dir().join(format!(
        "hk-{phase}-{}.ps1",
        crate::core::fs_ops::unique_temp_suffix()
    ));
    fs::write(&script_path, body.as_bytes()).map_err(|e| HayakuError::io_path(&script_path, e))?;
    let _guard = TempScriptGuard(script_path.clone());

    let scope_base = if ctx.global {
        ctx.global_dir.as_path()
    } else {
        ctx.scoop_dir.as_path()
    };
    let work_dir = if ctx.dir.is_dir() {
        ctx.dir.as_path()
    } else if scope_base.is_dir() {
        scope_base
    } else if ctx.scoop_dir.is_dir() {
        ctx.scoop_dir.as_path()
    } else {
        Path::new(".")
    };

    crate::ui::verbose(&format!(
        "script {phase}: shell={} work_dir={}",
        shell.display(),
        work_dir.display()
    ));

    let mut cmd = tokio::process::Command::new(&shell);
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .current_dir(work_dir)
        .stdin(std::process::Stdio::null());
    apply_script_process_env(&mut cmd, ctx);

    let status = cmd.status().await.map_err(|e| HayakuError::ExternalTool {
        tool: shell.display().to_string(),
        message: format!("failed to run {phase} script: {e}"),
    })?;

    if !status.success() {
        return Err(HayakuError::ExternalTool {
            tool: shell.display().to_string(),
            message: format!("{phase} script exited with status {status}"),
        });
    }
    Ok(())
}

pub async fn run_installer_file(
    phase: &str,
    file_path: &Path,
    args: &[String],
    work_dir: &Path,
    ctx: &ScriptContext,
) -> Result<()> {
    let ext = file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let (mut cmd, tool_label) = if ext == "ps1" {
        let shell = find_powershell().ok_or_else(|| HayakuError::ExternalTool {
            tool: "powershell.exe".into(),
            message: format!("PowerShell not found to run {phase} script {:?}", file_path),
        })?;
        let mut c = tokio::process::Command::new(&shell);
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(file_path)
            .args(args);
        (c, shell.display().to_string())
    } else {
        let mut c = tokio::process::Command::new(file_path);
        c.args(args);
        (c, file_path.display().to_string())
    };

    let cwd = if work_dir.is_dir() {
        work_dir
    } else {
        Path::new(".")
    };

    crate::ui::verbose(&format!(
        "installer {phase}: file={} args={:?} cwd={}",
        file_path.display(),
        args,
        cwd.display()
    ));

    cmd.current_dir(cwd).stdin(std::process::Stdio::null());
    apply_script_process_env(&mut cmd, ctx);

    let status = cmd.status().await.map_err(|e| HayakuError::ExternalTool {
        tool: tool_label.clone(),
        message: format!("failed to launch {phase} file {:?}: {e}", file_path),
    })?;

    if !status.success() {
        return Err(HayakuError::ExternalTool {
            tool: tool_label,
            message: format!("{phase} file exited with status {status}"),
        });
    }
    Ok(())
}

fn find_powershell() -> Option<PathBuf> {
    for exe in ["pwsh.exe", "powershell.exe"] {
        if let Some(paths) = std::env::var_os("PATH") {
            for p in std::env::split_paths(&paths) {
                let candidate = p.join(exe);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    // Fallback to built-in Windows PowerShell even if PATH is minimal
    if let Some(sys_root) = std::env::var_os("SystemRoot") {
        let fallback =
            PathBuf::from(sys_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
    }
    None
}
