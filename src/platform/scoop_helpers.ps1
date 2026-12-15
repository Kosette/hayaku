# Built-in Scoop-compatible PowerShell helper functions injected into manifest lifecycle scripts
# (`pre_install`, `post_install`, `pre_uninstall`, `post_uninstall`, `installer.script`, `uninstaller.script`).
# Compatible with both Windows PowerShell 5.1 and PowerShell 7+ (`pwsh`).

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
