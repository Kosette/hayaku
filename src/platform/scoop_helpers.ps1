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
function is_directory($path) {
    if ([string]::IsNullOrWhiteSpace($path)) { return $false }
    return (Test-Path -LiteralPath $path -PathType Container)
}
function friendly_path($path) { return $path }
function strip_ext($fname) {
    if ([string]::IsNullOrEmpty($fname)) { return '' }
    return ($fname -replace '\.[^\.\\\/]*$', '')
}
function url_filename($url) {
    if ([string]::IsNullOrEmpty($url)) { return '' }
    if ($url -match '#\/(.*)$') {
        return [System.IO.Path]::GetFileName($Matches[1])
    }
    $clean = ($url -split '[?#]')[0].TrimEnd('/')
    return [System.IO.Path]::GetFileName($clean)
}
function url_remote_filename($url) {
    if ([string]::IsNullOrEmpty($url)) { return '' }
    $clean = ($url -split '[?#]')[0].TrimEnd('/')
    return [System.IO.Path]::GetFileName($clean)
}
function abort($msg, $exit_code = 1) {
    error $msg
    exit $exit_code
}
function get_config($name, $default = $null) {
    if ([string]::IsNullOrWhiteSpace($name) -or [string]::IsNullOrWhiteSpace($cfgpath)) { return $default }
    if (-not (Test-Path -LiteralPath $cfgpath -PathType Leaf)) { return $default }
    try {
        $cfg = Get-Content -LiteralPath $cfgpath -Raw -Encoding UTF8 | ConvertFrom-Json
        $prop = $cfg.PSObject.Properties | Where-Object { $_.Name -ieq $name } | Select-Object -First 1
        if ($null -ne $prop -and $null -ne $prop.Value) { return $prop.Value }
    } catch {}
    return $default
}
function movedir($from, $to) {
    if ([string]::IsNullOrWhiteSpace($from) -or [string]::IsNullOrWhiteSpace($to)) { return }
    if (-not (Test-Path -LiteralPath $from)) { return }
    $fromFull = [System.IO.Path]::GetFullPath($from).TrimEnd('\', '/')
    $toFull = [System.IO.Path]::GetFullPath($to).TrimEnd('\', '/')
    if ($fromFull -ieq $toFull) { return }
    ensure $toFull | Out-Null
    foreach ($item in @(Get-ChildItem -LiteralPath $fromFull -Force)) {
        $dest = Join-Path $toFull $item.Name
        if ($item.PSIsContainer) {
            if (Test-Path -LiteralPath $dest -PathType Container) {
                movedir $item.FullName $dest
            } else {
                if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Force }
                Move-Item -LiteralPath $item.FullName -Destination $dest -Force
            }
        } else {
            if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Force -Recurse }
            Move-Item -LiteralPath $item.FullName -Destination $dest -Force
        }
    }
    if (Test-Path -LiteralPath $fromFull) {
        Remove-Item -LiteralPath $fromFull -Force -Recurse -ErrorAction SilentlyContinue
    }
}
function _hk_split_args($raw) {
    $result = [System.Collections.Generic.List[string]]::new()
    if ($null -eq $raw) { return $result }
    if ($raw -is [System.Array]) {
        foreach ($el in $raw) {
            if ($null -ne $el -and -not [string]::IsNullOrWhiteSpace([string]$el)) {
                [void]$result.Add([string]$el)
            }
        }
        return $result
    }
    $s = [string]$raw
    if ([string]::IsNullOrWhiteSpace($s)) { return $result }
    # Quote-aware tokenization preserving flags like `-p"my pass"` or `"-x!foo bar"`
    $sb = [System.Text.StringBuilder]::new()
    $quote = [char]0
    for ($i = 0; $i -lt $s.Length; $i++) {
        $c = $s[$i]
        if ($quote -ne [char]0) {
            if ($c -eq $quote) { $quote = [char]0 } else { [void]$sb.Append($c) }
        } elseif ($c -eq '"' -or $c -eq "'") {
            $quote = $c
        } elseif ([char]::IsWhiteSpace($c)) {
            if ($sb.Length -gt 0) {
                [void]$result.Add($sb.ToString())
                [void]$sb.Clear()
            }
        } else {
            [void]$sb.Append($c)
        }
    }
    if ($sb.Length -gt 0) { [void]$result.Add($sb.ToString()) }
    return $result
}
function _hk_safe_subdir([string]$base, [string]$rel) {
    $norm = $rel.Trim().Replace('/', '\').Trim('\')
    if ([string]::IsNullOrEmpty($norm) -or $norm -eq '.') { return $base }
    $segs = $norm.Split('\', [System.StringSplitOptions]::RemoveEmptyEntries)
    foreach ($seg in $segs) {
        if ($seg -eq '..' -or $seg.Contains(':')) {
            throw "Unsafe ExtractDir '$rel': path traversal is not allowed."
        }
    }
    $baseFull = [System.IO.Path]::GetFullPath($base).TrimEnd('\') + '\'
    $candidate = [System.IO.Path]::GetFullPath((Join-Path $base $norm))
    if (-not $candidate.StartsWith($baseFull, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Unsafe ExtractDir '$rel': resolves outside staging directory."
    }
    return $candidate
}
function Get-HelperPath {
    param(
        [Parameter(Mandatory = $true, Position = 0)]
        [ValidateSet('7zip', 'Lessmsi', 'Innounp', 'Dark', 'Zstd')]
        [string]$Helper
    )
    $candidates = [System.Collections.Generic.List[string]]::new()
    $roots = @($scoopdir, $globaldir) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) } | Select-Object -Unique
    switch ($Helper.ToLowerInvariant()) {
        '7zip' {
            foreach ($r in $roots) {
                [void]$candidates.Add((Join-Path $r 'apps\7zip\current\7z.exe'))
                [void]$candidates.Add((Join-Path $r 'apps\7zip-zs\current\7z.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\7z.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\7za.exe'))
            }
            $exes = @('7z.exe', '7za.exe')
        }
        'innounp' {
            foreach ($r in $roots) {
                [void]$candidates.Add((Join-Path $r 'apps\innounp-unicode\current\innounp.exe'))
                [void]$candidates.Add((Join-Path $r 'apps\innounp\current\innounp.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\innounp.exe'))
            }
            $exes = @('innounp.exe')
        }
        'lessmsi' {
            foreach ($r in $roots) {
                [void]$candidates.Add((Join-Path $r 'apps\lessmsi\current\lessmsi.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\lessmsi.exe'))
            }
            $exes = @('lessmsi.exe')
        }
        'dark' {
            foreach ($r in $roots) {
                [void]$candidates.Add((Join-Path $r 'apps\dark\current\dark.exe'))
                [void]$candidates.Add((Join-Path $r 'apps\wixtoolset\current\dark.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\dark.exe'))
            }
            $exes = @('dark.exe')
        }
        'zstd' {
            foreach ($r in $roots) {
                [void]$candidates.Add((Join-Path $r 'apps\zstd\current\zstd.exe'))
                [void]$candidates.Add((Join-Path $r 'shims\zstd.exe'))
            }
            $exes = @('zstd.exe')
        }
    }
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c -PathType Leaf) { return $c }
    }
    foreach ($exe in $exes) {
        $found = Get-Command $exe -CommandType Application -ErrorAction Ignore | Select-Object -First 1
        if ($found -and $found.Source) { return $found.Source }
    }
    return $null
}
function get_helper_path($helper) { return (Get-HelperPath -Helper $helper) }
function Invoke-ExternalCommand {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$FilePath,
        [Parameter(Position = 1)][object]$ArgumentList,
        [string]$Activity,
        [string]$LogPath,
        [switch]$RunAs,
        [hashtable]$ContinueExitCodes
    )
    if ($Activity) { info $Activity }
    $argsVec = @(_hk_split_args $ArgumentList)
    if ($RunAs) {
        $sp = @{ FilePath = $FilePath; Wait = $true; PassThru = $true; Verb = 'RunAs' }
        if ($argsVec.Count -gt 0) { $sp['ArgumentList'] = $argsVec }
        $proc = Start-Process @sp
        $code = $proc.ExitCode
    } else {
        if ($LogPath) {
            $out = & $FilePath @argsVec 2>&1
            $code = $LASTEXITCODE
            $out | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append
        } else {
            & $FilePath @argsVec
            $code = $LASTEXITCODE
        }
    }
    if ($code -ne 0) {
        if ($ContinueExitCodes -and $ContinueExitCodes.ContainsKey($code)) {
            warn $ContinueExitCodes[$code]
            return $true
        }
        return $false
    }
    return $true
}
function Expand-7zipArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [object]$Switches,
        [ValidateSet('All', 'Skip', 'Rename')][string]$Overwrite = 'All',
        [string]$LogPath,
        [switch]$Removal,
        [switch]$PassThru
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-7zipArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    $sevenZ = Get-HelperPath -Helper 7zip
    if (-not $sevenZ) {
        throw "Expand-7zipArchive: '7z.exe' not found. Install it with 'hk install 7zip'."
    }

    $isCompressedTar = $Path -match '\.(tar\.(gz|xz|bz2|lzma|zst)|tgz|txz|tbz2?|tb2|tz2|tlz|tzst)$'
    $hasExtractDir = -not [string]::IsNullOrWhiteSpace($ExtractDir) -and $ExtractDir.Trim() -ne '.'
    $tarStage = if ($isCompressedTar) {
        Join-Path $DestinationPath ('.hk_tarstage_' + [guid]::NewGuid().ToString('N'))
    } else {
        $null
    }
    $workDir = if ($hasExtractDir) {
        Join-Path $DestinationPath ('.hk_extract_' + [guid]::NewGuid().ToString('N'))
    } else {
        $DestinationPath
    }
    ensure $workDir | Out-Null
    if ($tarStage) { ensure $tarStage | Out-Null }

    try {
        $overwriteFlag = switch ($Overwrite) {
            'Skip'   { '-aos' }
            'Rename' { '-aou' }
            default  { '-aoa' }
        }
        $extra = @(_hk_split_args $Switches)
        $hasPwdSwitch = $false
        foreach ($sw in $extra) {
            if ($sw -like '-p*') { $hasPwdSwitch = $true }
        }

        $firstOutDir = if ($tarStage) { $tarStage } else { $workDir }
        $argList = [System.Collections.Generic.List[string]]::new()
        [void]$argList.Add('x')
        [void]$argList.Add($Path)
        [void]$argList.Add("-o$firstOutDir")
        [void]$argList.Add('-y')
        [void]$argList.Add('-bd')
        [void]$argList.Add($overwriteFlag)
        foreach ($sw in $extra) { [void]$argList.Add($sw) }
        if (-not $hasPwdSwitch) { [void]$argList.Add('-p') }

        $out = & $sevenZ @argList 2>&1
        $code = $LASTEXITCODE
        if ($LogPath) {
            $out | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append
        }
        if ($code -ne 0) {
            $detail = ($out | Out-String).Trim()
            throw "Expand-7zipArchive: 7z exited with code $code extracting '$Path'. $detail"
        }

        if ($tarStage) {
            $stagedFiles = @(Get-ChildItem -LiteralPath $tarStage -File -Force)
            $tarFile = $stagedFiles | Where-Object { $_.Extension -ieq '.tar' } | Select-Object -First 1
            if (-not $tarFile -and $stagedFiles.Count -eq 1) {
                $tarFile = $stagedFiles[0]
            }
            if ($tarFile) {
                $tarArgs = [System.Collections.Generic.List[string]]::new()
                [void]$tarArgs.Add('x')
                [void]$tarArgs.Add($tarFile.FullName)
                [void]$tarArgs.Add("-o$workDir")
                [void]$tarArgs.Add('-y')
                [void]$tarArgs.Add('-bd')
                [void]$tarArgs.Add($overwriteFlag)
                [void]$tarArgs.Add('-p')
                $out2 = & $sevenZ @tarArgs 2>&1
                $code2 = $LASTEXITCODE
                if ($LogPath) {
                    $out2 | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append
                }
                if ($code2 -ne 0) {
                    $detail2 = ($out2 | Out-String).Trim()
                    throw "Expand-7zipArchive: 7z exited with code $code2 extracting inner tar '$($tarFile.Name)'. $detail2"
                }
            } else {
                # Archive was already unpacked directly (e.g. uncompressed tar misnamed .tgz)
                movedir $tarStage $workDir
            }
        }

        if ($hasExtractDir) {
            $sub = _hk_safe_subdir $workDir $ExtractDir
            if (-not (Test-Path -LiteralPath $sub -PathType Container)) {
                throw "Expand-7zipArchive: ExtractDir '$ExtractDir' not found in '$Path'."
            }
            movedir $sub $DestinationPath
        }
    } finally {
        if ($tarStage -and (Test-Path -LiteralPath $tarStage)) {
            Remove-Item -LiteralPath $tarStage -Force -Recurse -ErrorAction SilentlyContinue
        }
        if ($hasExtractDir -and (Test-Path -LiteralPath $workDir)) {
            Remove-Item -LiteralPath $workDir -Force -Recurse -ErrorAction SilentlyContinue
        }
    }

    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
    if ($PassThru) { return $DestinationPath }
}
function extract_7zip($path, $to, $extract_dir) {
    Expand-7zipArchive -Path $path -DestinationPath $to -ExtractDir $extract_dir
}
function Expand-ZipArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [switch]$Removal
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-ZipArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $hasExtractDir = -not [string]::IsNullOrWhiteSpace($ExtractDir) -and $ExtractDir.Trim() -ne '.'
    $workDir = if ($hasExtractDir) {
        Join-Path $DestinationPath ('.hk_extract_' + [guid]::NewGuid().ToString('N'))
    } else {
        $DestinationPath
    }
    ensure $workDir | Out-Null

    $workFull = [System.IO.Path]::GetFullPath($workDir).TrimEnd('\') + '\'
    $zip = $null
    try {
        $zip = [System.IO.Compression.ZipFile]::OpenRead($Path)
        foreach ($entry in $zip.Entries) {
            $relName = $entry.FullName.Replace('/', '\').TrimStart('\')
            if ([string]::IsNullOrEmpty($relName)) { continue }
            $destPath = [System.IO.Path]::GetFullPath((Join-Path $workDir $relName))
            if (-not $destPath.StartsWith($workFull, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "Expand-ZipArchive: unsafe zip entry path '$($entry.FullName)'."
            }
            if ($entry.FullName.EndsWith('/') -or $entry.FullName.EndsWith('\')) {
                ensure $destPath | Out-Null
            } else {
                $parent = [System.IO.Path]::GetDirectoryName($destPath)
                if ($parent) { ensure $parent | Out-Null }
                [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destPath, $true)
            }
        }
        $zip.Dispose()
        $zip = $null

        if ($hasExtractDir) {
            $sub = _hk_safe_subdir $workDir $ExtractDir
            if (-not (Test-Path -LiteralPath $sub -PathType Container)) {
                throw "Expand-ZipArchive: ExtractDir '$ExtractDir' not found in '$Path'."
            }
            movedir $sub $DestinationPath
        }
    } finally {
        if ($null -ne $zip) { $zip.Dispose() }
        if ($hasExtractDir -and (Test-Path -LiteralPath $workDir)) {
            Remove-Item -LiteralPath $workDir -Force -Recurse -ErrorAction SilentlyContinue
        }
    }

    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
}
function extract_zip($path, $to, $extract_dir) {
    Expand-ZipArchive -Path $path -DestinationPath $to -ExtractDir $extract_dir
}
function Expand-InnoArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [object]$Switches,
        [string]$LogPath,
        [switch]$Removal
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-InnoArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    $innounp = Get-HelperPath -Helper Innounp
    if (-not $innounp) {
        throw "Expand-InnoArchive: 'innounp.exe' not found. Install it with 'hk install innounp'."
    }
    $argList = [System.Collections.Generic.List[string]]::new()
    [void]$argList.Add('-x')
    [void]$argList.Add("-d$DestinationPath")
    if (-not [string]::IsNullOrWhiteSpace($ExtractDir) -and $ExtractDir.Trim() -ne '.') {
        $cleanDir = $ExtractDir.Trim().Replace('/', '\').Trim('\')
        if ($cleanDir.Contains('..')) { throw "Expand-InnoArchive: unsafe ExtractDir '$ExtractDir'." }
        [void]$argList.Add("-c$cleanDir")
    }
    [void]$argList.Add('-y')
    foreach ($sw in @(_hk_split_args $Switches)) { [void]$argList.Add($sw) }
    [void]$argList.Add($Path)

    $out = & $innounp @argList 2>&1
    $code = $LASTEXITCODE
    if ($LogPath) { $out | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append }
    if ($code -ne 0) {
        $detail = ($out | Out-String).Trim()
        throw "Expand-InnoArchive: innounp exited with code $code extracting '$Path'. $detail"
    }
    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
}
function extract_inno($path, $to, $extract_dir) {
    Expand-InnoArchive -Path $path -DestinationPath $to -ExtractDir $extract_dir
}
function Expand-MsiArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [object]$Switches,
        [string]$LogPath,
        [switch]$Removal
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-MsiArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    $hasExtractDir = -not [string]::IsNullOrWhiteSpace($ExtractDir) -and $ExtractDir.Trim() -ne '.'
    $workDir = Join-Path $DestinationPath ('.hk_extract_' + [guid]::NewGuid().ToString('N'))
    ensure $workDir | Out-Null

    try {
        $lessmsi = Get-HelperPath -Helper Lessmsi
        if ($lessmsi) {
            $argList = [System.Collections.Generic.List[string]]::new()
            [void]$argList.Add('x')
            [void]$argList.Add($Path)
            [void]$argList.Add(($workDir.TrimEnd('\') + '\'))
            foreach ($sw in @(_hk_split_args $Switches)) { [void]$argList.Add($sw) }
            $out = & $lessmsi @argList 2>&1
            $code = $LASTEXITCODE
            if ($LogPath) { $out | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append }
            if ($code -ne 0) {
                throw "Expand-MsiArchive: lessmsi exited with code $code extracting '$Path'."
            }
            $sourceDir = Join-Path $workDir 'SourceDir'
            if (Test-Path -LiteralPath $sourceDir -PathType Container) {
                $sdItem = Get-Item -LiteralPath $sourceDir -Force
                if (-not ($sdItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
                    movedir $sourceDir $workDir
                }
            }
        } else {
            $fullMsi = [System.IO.Path]::GetFullPath($Path).TrimEnd('\')
            $fullWork = [System.IO.Path]::GetFullPath($workDir).TrimEnd('\')
            $msiArgs = [System.Collections.Generic.List[string]]::new()
            [void]$msiArgs.Add('/a')
            [void]$msiArgs.Add("`"$fullMsi`"")
            [void]$msiArgs.Add('/qn')
            [void]$msiArgs.Add("TARGETDIR=`"$fullWork`"")
            foreach ($sw in @(_hk_split_args $Switches)) { [void]$msiArgs.Add($sw) }
            if ($LogPath) {
                [void]$msiArgs.Add('/l*v')
                [void]$msiArgs.Add("`"$LogPath`"")
            }
            $proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList ($msiArgs -join ' ') -Wait -PassThru -NoNewWindow
            if ($proc.ExitCode -ne 0) {
                throw "Expand-MsiArchive: msiexec exited with code $($proc.ExitCode) extracting '$Path'."
            }
            $copiedMsi = Join-Path $workDir ([System.IO.Path]::GetFileName($fullMsi))
            if ((Test-Path -LiteralPath $copiedMsi -PathType Leaf) -and ($copiedMsi -ine $fullMsi)) {
                Remove-Item -LiteralPath $copiedMsi -Force -ErrorAction SilentlyContinue
            }
        }

        if ($hasExtractDir) {
            $sub = _hk_safe_subdir $workDir $ExtractDir
            if (-not (Test-Path -LiteralPath $sub -PathType Container)) {
                throw "Expand-MsiArchive: ExtractDir '$ExtractDir' not found in '$Path'."
            }
            movedir $sub $DestinationPath
        } else {
            movedir $workDir $DestinationPath
        }
    } finally {
        if (Test-Path -LiteralPath $workDir) {
            Remove-Item -LiteralPath $workDir -Force -Recurse -ErrorAction SilentlyContinue
        }
    }

    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
}
function extract_msi($path, $to, $extract_dir) {
    Expand-MsiArchive -Path $path -DestinationPath $to -ExtractDir $extract_dir
}
function Expand-ZstdArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [switch]$Removal
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-ZstdArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    $zstd = Get-HelperPath -Helper Zstd
    if (-not $zstd) {
        throw "Expand-ZstdArchive: 'zstd.exe' not found. Install it with 'hk install zstd'."
    }
    $leafName = [System.IO.Path]::GetFileName($Path)
    $outName = if ($leafName -match '\.tzst$') {
        (strip_ext $leafName) + '.tar'
    } else {
        strip_ext $leafName
    }
    if ([string]::IsNullOrWhiteSpace($outName)) { $outName = 'extracted' }
    $outFile = Join-Path $DestinationPath $outName
    $out = & $zstd -d -f $Path -o $outFile 2>&1
    if ($LASTEXITCODE -ne 0) {
        $detail = ($out | Out-String).Trim()
        throw "Expand-ZstdArchive: zstd exited with code $LASTEXITCODE extracting '$Path'. $detail"
    }
    if ($outFile -like '*.tar') {
        Expand-7zipArchive -Path $outFile -DestinationPath $DestinationPath -ExtractDir $ExtractDir -Removal
    }
    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
}
function Expand-DarkArchive {
    param(
        [Parameter(Mandatory = $true, Position = 0)][string]$Path,
        [Parameter(Position = 1)][string]$DestinationPath,
        [Parameter(Position = 2)][string]$ExtractDir,
        [object]$Switches,
        [string]$LogPath,
        [switch]$Removal
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Expand-DarkArchive: archive not found: $Path"
    }
    if ([string]::IsNullOrWhiteSpace($DestinationPath)) {
        $DestinationPath = [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Path))
    }
    ensure $DestinationPath | Out-Null

    $dark = Get-HelperPath -Helper Dark
    if (-not $dark) {
        throw "Expand-DarkArchive: 'dark.exe' not found. Install it with 'hk install dark'."
    }
    $hasExtractDir = -not [string]::IsNullOrWhiteSpace($ExtractDir) -and $ExtractDir.Trim() -ne '.'
    $workDir = if ($hasExtractDir) {
        Join-Path $DestinationPath ('.hk_extract_' + [guid]::NewGuid().ToString('N'))
    } else {
        $DestinationPath
    }
    ensure $workDir | Out-Null

    try {
        $argList = [System.Collections.Generic.List[string]]::new()
        [void]$argList.Add('-nologo')
        [void]$argList.Add('-x')
        [void]$argList.Add($workDir)
        foreach ($sw in @(_hk_split_args $Switches)) { [void]$argList.Add($sw) }
        [void]$argList.Add($Path)

        $out = & $dark @argList 2>&1
        $code = $LASTEXITCODE
        if ($LogPath) { $out | Out-File -LiteralPath $LogPath -Encoding UTF8 -Append }
        if ($code -ne 0) {
            $detail = ($out | Out-String).Trim()
            throw "Expand-DarkArchive: dark exited with code $code extracting '$Path'. $detail"
        }

        if ($hasExtractDir) {
            $sub = _hk_safe_subdir $workDir $ExtractDir
            if (-not (Test-Path -LiteralPath $sub -PathType Container)) {
                throw "Expand-DarkArchive: ExtractDir '$ExtractDir' not found in '$Path'."
            }
            movedir $sub $DestinationPath
        }
    } finally {
        if ($hasExtractDir -and (Test-Path -LiteralPath $workDir)) {
            Remove-Item -LiteralPath $workDir -Force -Recurse -ErrorAction SilentlyContinue
        }
    }

    if ($Removal -and (Test-Path -LiteralPath $Path)) {
        Remove-Item -LiteralPath $Path -Force
    }
}
