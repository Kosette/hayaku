use std::collections::BTreeMap;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};

use crate::error::{HayakuError, Result};
use crate::platform::ScriptContext;

pub fn create_dir_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }
    if fs::symlink_metadata(link).is_ok() {
        remove_link(link)?;
    }
    junction::create(target, link).map_err(|e| {
        HayakuError::Platform(format!(
            "failed to create junction {:?} -> {:?}: {}",
            link, target, e
        ))
    })
}

pub fn create_file_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }
    if fs::symlink_metadata(link).is_ok() {
        remove_link(link)?;
    }
    // 1. 优先尝试文件符号链接（需开发者模式或管理员权限）
    if std::os::windows::fs::symlink_file(target, link).is_ok() {
        return Ok(());
    }
    // 2. 回退到 NTFS 硬链接（无需管理员权限，与原版 Scoop 一致，且删除硬链接不会删掉 persist 原文件）
    fs::hard_link(target, link).map_err(|e| {
        HayakuError::Platform(format!(
            "failed to link persisted file {:?} -> {:?}: {e}. \
             Ensure apps/ and persist/ are on the same NTFS volume or enable Windows Developer Mode",
            link, target
        ))
    })
}

pub fn is_link(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        Err(_) => false,
    }
}

pub fn remove_link(link: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(link) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(link, e)),
    };

    let is_dir_entry = meta.is_dir()
        || (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
        || junction::exists(link).unwrap_or(false);

    if is_dir_entry {
        // 先剥离重解析点，使 link 变为无目标的普通空目录（绝不触碰目标目录），再清除只读并删除空目录本身
        let _ = junction::delete(link);
        if let Ok(m) = fs::symlink_metadata(link)
            && !is_link(link)
        {
            clear_readonly_attr(link, &m);
        }

        fs::remove_dir(link).map_err(|e| HayakuError::io_path(link, e))?;
    } else {
        // 仅对非符号链接的普通文件/硬链接清除只读属性，再删除
        if !meta.file_type().is_symlink() {
            clear_readonly_attr(link, &meta);
        }
        fs::remove_file(link).map_err(|e| HayakuError::io_path(link, e))?;
    }
    Ok(())
}

fn clear_readonly_attr(path: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

pub fn read_link_target(link: &Path) -> Result<PathBuf> {
    if let Ok(target) = junction::get_target(link) {
        return Ok(target);
    }
    fs::read_link(link).map_err(|e| HayakuError::io_path(link, e))
}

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

pub struct EnvBatchImpl {
    global: bool,
    add_paths: Vec<String>,
    remove_paths: Vec<String>,
    add_psmodule_paths: Vec<String>,
    set_vars: BTreeMap<String, String>,
    remove_vars: Vec<String>,
}

impl EnvBatchImpl {
    pub fn new(_scoop_root: &Path, global: bool) -> Self {
        Self {
            global,
            add_paths: Vec::new(),
            remove_paths: Vec::new(),
            add_psmodule_paths: Vec::new(),
            set_vars: BTreeMap::new(),
            remove_vars: Vec::new(),
        }
    }

    pub fn add_path(&mut self, path: &Path) {
        self.add_paths.push(path.to_string_lossy().into_owned());
    }

    pub fn remove_path(&mut self, path: &Path) {
        self.remove_paths.push(path.to_string_lossy().into_owned());
    }

    pub fn add_psmodule_path(&mut self, path: &Path) {
        self.add_psmodule_paths
            .push(path.to_string_lossy().into_owned());
    }

    pub fn set_var(&mut self, key: &str, value: &str) {
        self.set_vars.insert(key.to_string(), value.to_string());
    }

    pub fn remove_var(&mut self, key: &str) {
        self.remove_vars.push(key.to_string());
    }

    pub fn commit(self) -> Result<()> {
        if self.commit_no_broadcast()? {
            broadcast_env_change();
        }
        Ok(())
    }

    pub fn commit_no_broadcast(self) -> Result<bool> {
        if self.add_paths.is_empty()
            && self.remove_paths.is_empty()
            && self.add_psmodule_paths.is_empty()
            && self.set_vars.is_empty()
            && self.remove_vars.is_empty()
        {
            return Ok(false);
        }

        let env_key = if self.global {
            RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey_with_flags(
                    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                    KEY_READ | KEY_WRITE,
                )
                .map_err(|e| {
                    HayakuError::Platform(format!("failed to open machine registry env key: {e}"))
                })?
        } else {
            let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
                .create_subkey("Environment")
                .map_err(|e| {
                    HayakuError::Platform(format!("failed to open user registry env key: {e}"))
                })?;
            key
        };

        let mut changed = false;

        if !self.add_paths.is_empty() || !self.remove_paths.is_empty() {
            let current_path: String = env_key.get_value("Path").unwrap_or_default();
            let mut entries: Vec<String> = current_path
                .split(';')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect();
            let mut path_changed = false;

            for rm in &self.remove_paths {
                let norm = normalize_win_path(rm);
                let before = entries.len();
                entries.retain(|e| normalize_win_path(e) != norm);
                if entries.len() != before {
                    path_changed = true;
                }
            }

            // Prepend new entries in declared order (matching original Scoop's Add-Path behavior)
            let mut to_prepend: Vec<String> = Vec::new();
            for add in &self.add_paths {
                let norm = normalize_win_path(add);
                if !entries.iter().any(|e| normalize_win_path(e) == norm)
                    && !to_prepend.iter().any(|e| normalize_win_path(e) == norm)
                {
                    to_prepend.push(add.clone());
                }
            }
            if !to_prepend.is_empty() {
                to_prepend.append(&mut entries);
                entries = to_prepend;
                path_changed = true;
            }

            if path_changed {
                let joined = entries.join(";");
                write_reg_string_preserving_type(&env_key, "Path", &joined)?;
                changed = true;
            }
        }

        if !self.add_psmodule_paths.is_empty() {
            let current: String = env_key.get_value("PSModulePath").unwrap_or_default();
            let mut entries: Vec<String> = current
                .split(';')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect();
            let mut to_prepend: Vec<String> = Vec::new();

            for add in &self.add_psmodule_paths {
                let norm = normalize_win_path(add);
                if !entries.iter().any(|e| normalize_win_path(e) == norm)
                    && !to_prepend.iter().any(|e| normalize_win_path(e) == norm)
                {
                    to_prepend.push(add.clone());
                }
            }

            if !to_prepend.is_empty() {
                to_prepend.append(&mut entries);
                let joined = to_prepend.join(";");
                write_reg_string_preserving_type(&env_key, "PSModulePath", &joined)?;
                changed = true;
            }
        }

        for k in self.remove_vars {
            if env_key.delete_value(&k).is_ok() {
                changed = true;
            }
        }

        for (k, v) in self.set_vars {
            write_reg_string_preserving_type(&env_key, &k, &v)?;
            changed = true;
        }

        Ok(changed)
    }
}

/// Write a Windows environment registry value while preserving `REG_EXPAND_SZ` (or using it
/// whenever the value contains `%...%` variable references) so `%SystemRoot%` etc. keep expanding.
fn write_reg_string_preserving_type(env_key: &RegKey, name: &str, value: &str) -> Result<()> {
    use winreg::RegValue;
    use winreg::enums::{REG_EXPAND_SZ, REG_SZ};

    let keep_expand = matches!(
        env_key.get_raw_value(name).map(|v| v.vtype),
        Ok(REG_EXPAND_SZ)
    ) || value.contains('%');

    let bytes: Vec<u8> = std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0u16))
        .flat_map(u16::to_le_bytes)
        .collect();
    let raw = RegValue {
        bytes: bytes.into(),
        vtype: if keep_expand { REG_EXPAND_SZ } else { REG_SZ },
    };
    env_key
        .set_raw_value(name, &raw)
        .map_err(|e| HayakuError::Platform(format!("failed to write {name}: {e}")))?;
    Ok(())
}

fn normalize_win_path(p: &str) -> String {
    p.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

pub fn broadcast_env_change() {
    let wide: Vec<u16> = std::ffi::OsStr::new("Environment")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut _result: usize = 0;
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            &mut _result,
        );
    }
}

struct TempScriptGuard(PathBuf);

impl Drop for TempScriptGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Built-in Scoop-compatible PowerShell helper functions injected into manifest lifecycle scripts
/// (`pre_install`, `post_install`, `pre_uninstall`, `post_uninstall`, `installer.script`, `uninstaller.script`).
/// Compatible with both Windows PowerShell 5.1 and PowerShell 7+ (`pwsh`).
const SCOOP_PS_HELPERS: &str = r#"
function ensure($d) { if ($d -and !(Test-Path -LiteralPath $d)) { New-Item -ItemType Directory -Path $d -Force | Out-Null }; return $d }
function info($msg) { Write-Host "INFO  $msg" }
function warn($msg) { Write-Host "WARN  $msg" -ForegroundColor Yellow }
function error($msg) { Write-Host "ERROR $msg" -ForegroundColor Red }
function success($msg) { Write-Host $msg -ForegroundColor Green }
function bucketsdir() { return $bucketsdir }
function appdir($name, $g) { $base = if ($g) { $globaldir } else { $scoopdir }; return (Join-Path (Join-Path $base 'apps') $name) }
function persistdir($name, $g) { $base = if ($g) { $globaldir } else { $scoopdir }; return (Join-Path (Join-Path $base 'persist') $name) }
function shimdir($g) { $base = if ($g) { $globaldir } else { $scoopdir }; return (Join-Path $base 'shims') }
function versiondir($name, $ver, $g) { return (Join-Path (appdir $name $g) $ver) }
function installed($name, $g) {
    if ($null -eq $g) {
        return (Test-Path -LiteralPath (Join-Path (appdir $name $false) 'current')) -or (Test-Path -LiteralPath (Join-Path (appdir $name $true) 'current'))
    }
    return (Test-Path -LiteralPath (Join-Path (appdir $name ([bool]$g)) 'current'))
}
function fname($path) { return [System.IO.Path]::GetFileName($path) }
function is_admin() {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $p = New-Object Security.Principal.WindowsPrincipal($id)
    return $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}
function _hk_open_env_key([bool]$Global, [bool]$Writable) {
    if ($Global) {
        return [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $Writable)
    }
    if ($Writable) {
        return [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    }
    return [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
}
function _hk_broadcast_env() {
    try {
        if (-not ('Hayaku.NativeEnv' -as [type])) {
            Add-Type -Namespace 'Hayaku' -Name 'NativeEnv' -MemberDefinition '[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);' -ErrorAction SilentlyContinue | Out-Null
        }
        $res = [UIntPtr]::Zero
        [void][Hayaku.NativeEnv]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 0x0002, 2000, [ref]$res)
    } catch {}
}
function _hk_norm_path([string]$p) {
    if ([string]::IsNullOrWhiteSpace($p)) { return '' }
    return $p.Trim().TrimEnd('\', '/').ToLowerInvariant()
}
function Get-EnvVar {
    param([string]$Name, [switch]$Global)
    if ([string]::IsNullOrWhiteSpace($Name)) { return $null }
    $key = _hk_open_env_key ([bool]$Global) $false
    if ($null -eq $key) { return $null }
    try {
        return $key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    } finally {
        $key.Close()
    }
}
function Set-EnvVar {
    param([string]$Name, [string]$Value, [switch]$Global)
    if ([string]::IsNullOrWhiteSpace($Name)) { return }
    $key = _hk_open_env_key ([bool]$Global) $true
    if ($null -eq $key) { return }
    try {
        if ([string]::IsNullOrEmpty($Value)) {
            if ($null -ne $key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)) {
                $key.DeleteValue($Name, $false)
            }
            if ($Name -ine 'PATH') {
                [Environment]::SetEnvironmentVariable($Name, $null, [EnvironmentVariableTarget]::Process)
            }
        } else {
            $existingKind = $null
            try { $existingKind = $key.GetValueKind($Name) } catch {}
            $kind = if ($existingKind -eq [Microsoft.Win32.RegistryValueKind]::ExpandString -or $Value.Contains('%')) {
                [Microsoft.Win32.RegistryValueKind]::ExpandString
            } else {
                [Microsoft.Win32.RegistryValueKind]::String
            }
            $key.SetValue($Name, $Value, $kind)
            if ($Name -ine 'PATH') {
                [Environment]::SetEnvironmentVariable($Name, [Environment]::ExpandEnvironmentVariables($Value), [EnvironmentVariableTarget]::Process)
            }
        }
    } finally {
        $key.Close()
    }
    _hk_broadcast_env
}
function Add-Path {
    param(
        [string[]]$Path,
        [string]$TargetEnvVar = 'PATH',
        [switch]$Global,
        [switch]$Force,
        [switch]$Quiet
    )
    if ($null -eq $Path -or $Path.Count -eq 0) { return }
    $regName = if ($TargetEnvVar -ieq 'PATH') { 'Path' } else { $TargetEnvVar }
    $cur = Get-EnvVar -Name $regName -Global:$Global
    $entries = [System.Collections.Generic.List[string]]::new()
    if (-not [string]::IsNullOrEmpty($cur)) {
        foreach ($e in ($cur -split ';')) {
            if (-not [string]::IsNullOrWhiteSpace($e)) { [void]$entries.Add($e) }
        }
    }
    $toPrepend = [System.Collections.Generic.List[string]]::new()
    foreach ($raw in $Path) {
        if ([string]::IsNullOrWhiteSpace($raw)) { continue }
        $item = $raw.Trim()
        if (-not $Force -and -not (Test-Path -LiteralPath $item)) { continue }
        $norm = _hk_norm_path $item
        $exists = $false
        foreach ($e in $entries) {
            if ((_hk_norm_path $e) -eq $norm) { $exists = $true; break }
        }
        if (-not $exists) {
            foreach ($e in $toPrepend) {
                if ((_hk_norm_path $e) -eq $norm) { $exists = $true; break }
            }
        }
        if (-not $exists) {
            [void]$toPrepend.Add($item)
            if (-not $Quiet) { info "Adding $item to your path." }
        }
    }
    if ($toPrepend.Count -gt 0) {
        $merged = [System.Collections.Generic.List[string]]::new()
        foreach ($p in $toPrepend) { [void]$merged.Add($p) }
        foreach ($e in $entries) { [void]$merged.Add($e) }
        Set-EnvVar -Name $regName -Value ($merged -join ';') -Global:$Global
        # Incrementally prepend to current process env without wiping parent shell's temporary PATH entries
        $procCur = [Environment]::GetEnvironmentVariable($TargetEnvVar, [EnvironmentVariableTarget]::Process)
        $procList = [System.Collections.Generic.List[string]]::new()
        foreach ($p in $toPrepend) { [void]$procList.Add([Environment]::ExpandEnvironmentVariables($p)) }
        if (-not [string]::IsNullOrEmpty($procCur)) {
            foreach ($e in ($procCur -split ';')) {
                if ([string]::IsNullOrWhiteSpace($e)) { continue }
                $en = _hk_norm_path $e
                $dup = $false
                foreach ($p in $procList) { if ((_hk_norm_path $p) -eq $en) { $dup = $true; break } }
                if (-not $dup) { [void]$procList.Add($e) }
            }
        }
        [Environment]::SetEnvironmentVariable($TargetEnvVar, ($procList -join ';'), [EnvironmentVariableTarget]::Process)
    }
}
function Remove-Path {
    param(
        [string[]]$Path,
        [string]$TargetEnvVar = 'PATH',
        [switch]$Global,
        [switch]$Force,
        [switch]$Quiet
    )
    if ($null -eq $Path -or $Path.Count -eq 0) { return }
    $regName = if ($TargetEnvVar -ieq 'PATH') { 'Path' } else { $TargetEnvVar }
    $targets = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($raw in $Path) {
        $n = _hk_norm_path $raw
        if (-not [string]::IsNullOrEmpty($n)) { [void]$targets.Add($n) }
    }
    $cur = Get-EnvVar -Name $regName -Global:$Global
    if (-not [string]::IsNullOrEmpty($cur)) {
        $kept = [System.Collections.Generic.List[string]]::new()
        $changed = $false
        foreach ($e in ($cur -split ';')) {
            if ([string]::IsNullOrWhiteSpace($e)) { continue }
            if ($targets.Contains((_hk_norm_path $e))) {
                $changed = $true
                if (-not $Quiet) { info "Removing $e from your path." }
            } else {
                [void]$kept.Add($e)
            }
        }
        if ($changed) {
            Set-EnvVar -Name $regName -Value ($kept -join ';') -Global:$Global
        }
    }
    # Incrementally remove from current process env without wiping unrelated entries
    $procCur = [Environment]::GetEnvironmentVariable($TargetEnvVar, [EnvironmentVariableTarget]::Process)
    if (-not [string]::IsNullOrEmpty($procCur)) {
        $procKept = [System.Collections.Generic.List[string]]::new()
        $procChanged = $false
        foreach ($e in ($procCur -split ';')) {
            if ([string]::IsNullOrWhiteSpace($e)) { continue }
            if ($targets.Contains((_hk_norm_path $e))) {
                $procChanged = $true
            } else {
                [void]$procKept.Add($e)
            }
        }
        if ($procChanged) {
            [Environment]::SetEnvironmentVariable($TargetEnvVar, ($procKept -join ';'), [EnvironmentVariableTarget]::Process)
        }
    }
}
function env_add_path($manifest, $dir, $global, $arch) {
    if ($manifest -and $manifest.env_add_path) {
        foreach ($p in @($manifest.env_add_path)) {
            Add-Path -Path (Join-Path $dir $p) -Global:$global -Force
        }
    }
}
function env_rm_path($manifest, $dir, $global, $arch) {
    if ($manifest -and $manifest.env_add_path) {
        foreach ($p in @($manifest.env_add_path)) {
            Remove-Path -Path (Join-Path $dir $p) -Global:$global -Force
        }
    }
}
"#;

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

    // 注入 Scoop 标准变量 + 常用辅助函数（保持默认 ErrorActionPreference=Continue 以兼容现有清单）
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

    // 显式写入 UTF-8 BOM，避免 Windows PowerShell 5.1 按系统 ANSI 编码读取导致中文路径乱码
    let body = format!(
        "\u{feff}{vars_prelude}{SCOOP_PS_HELPERS}\n{}\n",
        scripts.join("\n")
    );

    let script_path = std::env::temp_dir().join(format!(
        "hk-{phase}-{}.ps1",
        crate::core::fs_ops::unique_temp_suffix()
    ));
    fs::write(&script_path, body.as_bytes()).map_err(|e| HayakuError::io_path(&script_path, e))?;
    let _guard = TempScriptGuard(script_path.clone());

    // 修复 post_uninstall 时 ctx.dir 已被删除导致 current_dir 报错的 Bug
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

fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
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
    // 兜底：即使 PATH 被精简也能找到系统自带的 Windows PowerShell
    if let Some(sys_root) = std::env::var_os("SystemRoot") {
        let fallback =
            PathBuf::from(sys_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
    }
    None
}

fn startmenu_scoop_dir(global: bool) -> Result<PathBuf> {
    let base = if global {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
    } else {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| {
                HayakuError::Platform("APPDATA environment variable is not set".into())
            })?
    };
    Ok(base.join(r"Microsoft\Windows\Start Menu\Programs\Scoop Apps"))
}

fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 防止 shortcut name 中包含 `..` 或盘符越界写到 Start Menu 之外
fn safe_shortcut_lnk_path(base: &Path, name: &str) -> Result<PathBuf> {
    use std::path::Component;
    let rel = name.replace('/', "\\");
    let mut clean = PathBuf::new();
    for comp in Path::new(&rel).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(HayakuError::Platform(format!(
                    "unsafe shortcut name '{name}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(HayakuError::Platform("empty shortcut name".into()));
    }
    let mut lnk = base.join(clean);
    let has_lnk = lnk
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false);
    if !has_lnk {
        let mut os = lnk.into_os_string();
        os.push(".lnk");
        lnk = PathBuf::from(os);
    }
    Ok(lnk)
}

pub fn create_shortcut(
    _scoop_root: &Path,
    global: bool,
    name: &str,
    target: &Path,
    working_dir: &Path,
    args: Option<&str>,
    icon: Option<(&Path, i32)>,
) -> Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    let base_dir = startmenu_scoop_dir(global)?;
    let lnk_path = safe_shortcut_lnk_path(&base_dir, name)?;
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }

    let target_w = to_wide_null(target.as_os_str());
    let work_w = to_wide_null(working_dir.as_os_str());
    let args_w = args.map(|a| to_wide_null(std::ffi::OsStr::new(a)));
    let icon_w = icon.map(|(p, idx)| (to_wide_null(p.as_os_str()), idx));
    let lnk_w = to_wide_null(lnk_path.as_os_str());

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // 仅当本次调用实际初始化了 COM 时才在结束时反初始化（避免干扰已有 STA/MTA 线程）
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com_guard = ComGuard(hr.is_ok());

        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| {
                HayakuError::Platform(format!("CoCreateInstance(ShellLink) failed: {e}"))
            })?;

        shell_link
            .SetPath(PCWSTR::from_raw(target_w.as_ptr()))
            .map_err(|e| HayakuError::Platform(format!("IShellLinkW::SetPath failed: {e}")))?;
        shell_link
            .SetWorkingDirectory(PCWSTR::from_raw(work_w.as_ptr()))
            .map_err(|e| {
                HayakuError::Platform(format!("IShellLinkW::SetWorkingDirectory failed: {e}"))
            })?;

        if let Some(ref a) = args_w {
            shell_link
                .SetArguments(PCWSTR::from_raw(a.as_ptr()))
                .map_err(|e| {
                    HayakuError::Platform(format!("IShellLinkW::SetArguments failed: {e}"))
                })?;
        }
        if let Some((ref ip, idx)) = icon_w {
            shell_link
                .SetIconLocation(PCWSTR::from_raw(ip.as_ptr()), idx)
                .map_err(|e| {
                    HayakuError::Platform(format!("IShellLinkW::SetIconLocation failed: {e}"))
                })?;
        }

        let persist: IPersistFile = shell_link
            .cast()
            .map_err(|e| HayakuError::Platform(format!("cast to IPersistFile failed: {e}")))?;
        persist
            .Save(PCWSTR::from_raw(lnk_w.as_ptr()), true)
            .map_err(|e| {
                HayakuError::Platform(format!("IPersistFile::Save({:?}) failed: {e}", lnk_path))
            })?;
    }

    Ok(())
}

pub fn remove_shortcut(_scoop_root: &Path, global: bool, name: &str) -> Result<()> {
    let base_dir = startmenu_scoop_dir(global)?;
    let lnk_path = safe_shortcut_lnk_path(&base_dir, name)?;
    if lnk_path.exists() {
        let _ = fs::remove_file(&lnk_path);
    }
    // 若 shortcut 位于子目录（如 "Git\Git Bash"），删除后顺手清理变空的子目录（保留 Scoop Apps 根目录）
    let mut cur = lnk_path.parent();
    while let Some(dir) = cur {
        if dir == base_dir || !dir.starts_with(&base_dir) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break; // 目录非空则停止
        }
        cur = dir.parent();
    }
    Ok(())
}
