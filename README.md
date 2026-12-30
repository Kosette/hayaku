# hayaku (`hk`)

A standalone, pure-Rust CLI replacement for [Scoop](https://scoop.sh) on Windows.  
`hk` operates directly on Scoop's standard directory layout (`apps/`, `buckets/`, `cache/`, `persist/`, `shims/`, `modules/`, `config.json`) without PowerShell startup overhead or falling back to `scoop`.

## Supported Commands

| Command | Alias | Description |
| :--- | :--- | :--- |
| `hk list [query]` | `ls` | List installed apps (user + global) with regex filter and `--json` |
| `hk search [query]` | `s` | Search local buckets by app name, binary name, or description (`--desc`, `--no-cache`, `--json`) |
| `hk cat <app>` | — | Print raw manifest JSON (`--raw` or pipe mode disables highlighting) |
| `hk info <app>` | — | Show resolved manifest metadata, install status, suggestions, and expanded `notes` (`-v`, `--json`) |
| `hk status` | — | Compare installed apps against local buckets; report outdated, held, failed, or missing dependencies (`--json`) |
| `hk bucket <add\|list\|rm\|known>` | — | Manage local buckets (shallow clone by default, `--full`, `--json`) |
| `hk install <app>...` | `i` | Resolve dependency DAG, download, verify hashes, extract, link `persist`/`current`, create shims/shortcuts/PSModules, and update env (`-g`, `-i`, `-k`, `-s`, `-f`, `-a`, `--no-scripts`, `--chunks`) |
| `hk update [* \| <app>...]` | `u` | Concurrently `git pull --ff-only` buckets and upgrade outdated apps (`-a`, `-f`, `-g`, `-i`, `-k`, `-s`, `-q`, `--no-buckets`, `--no-scripts`, `--chunks`) |
| `hk uninstall <app>...` | `rm` | Check reverse dependencies, run uninstall hooks, unlink `persist`/`current`, remove app directory, optional `--purge` (`-g`, `-p`, `--no-scripts`) |
| `hk cleanup [* \| <app>...]` | — | Safely remove old installed versions (never touches `persist/`), optional `-k`/`--cache`, `-a`, `-g` |
| `hk cache <show\|rm> [* \| <app>...]` | — | Inspect cached downloads (`--json`) or remove cached archives (`-a`/`--all`) |
| `hk hold <app>...` | — | Hold app(s) so `hk update` skips them (`-g`) |
| `hk unhold <app>...` | — | Release held app(s) so `hk update` upgrades them again (`-g`) |
| `hk reset [* \| <app[@ver]>...]` | — | Repair broken `current`/persist/shims/shortcuts/env or switch to another installed version (`-a`, `-g`) |
| `hk which <command>` | — | Locate a command in Scoop `shims/` (resolving `.shim` targets) or `PATH` |
| `hk prefix <app>` | — | Print the `current` installation directory of an installed app (`-g`) |

Global flags: `--no-color`, `-v / --verbose` (diagnostic trace to stderr; also `HAYAKU_VERBOSE=1`), `-j / --jobs <N>` (default `4`, or `2` with `--hdd`), `--hdd` (opt-in HDD mode: sequential downloads, single-threaded extraction/deletion, and `chunks=1` to minimize NTFS fragmentation and VDL zero-fill).  
Config & environment overrides: `config.json` supports `"hdd_mode": true`, `"use_lessmsi": true` (and legacy `"msiextract_use_lessmsi"`), `"proxy"`, and `"user_agent"`; environment overrides include `HAYAKU_HDD_MODE=1|0`, `HAYAKU_IO_THREADS` (default `2`, or `1` in HDD mode), `HAYAKU_RANGE_THRESHOLD` (default `16 MiB`), `HAYAKU_MAX_EXTRACT_BYTES` (default `16 GiB`), and `HAYAKU_USER_AGENT`.

## Manifest & Archive Support

- **Manifest fields**: `version`, `url` (including `#/rename` fragments and local `file://`), `hash` (`sha256`, `sha512`, `sha1`, `md5`), `cookie`, `extract_dir`, `extract_to`, `innosetup`, `bin`, `shortcuts`, `persist`, `psmodule`, `env_add_path`, `env_set`, `depends`, `suggest`, `notes`, `architecture` (`64bit`/`32bit`/`arm64`), `pre_install`, `post_install`, `pre_uninstall`, `post_uninstall`, `installer`, `uninstaller`.
- **Template variables**: Expands `$dir`, `$original_dir`, `$persist_dir`, `$version`, `$app`, `$fname`, `$architecture`, `$scoopdir`, `$globaldir`, `$bucketsdir`, `$cachedir` (with backtick escape `` `$var ``).
- **Archive extraction**:
  - **Built-in (no external tools)**: `.zip`, `.nupkg`, `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz` (streamed directly via `lzma-rust2` without temp `.tar` files), `.tar.lzma`/`.tlz`, `.tar.bz2`/`.tbz2`/`.tbz`/`.tb2`/`.tz2`, `.tar.zst`/`.tzst`, `.7z`/`.7z.exe`, and single-file `.gz` (honoring RFC 1952 `FNAME`, multi-member streams, and embedded `.tar` streams), `.xz`, `.lzma`, `.bz2`, `.zst`.
  - **External tool fallback / requirements**: `.msi` uses Windows `msiexec.exe` (serialized across concurrent installs with `lessmsi` opt-in via `"use_lessmsi": true` and automatic fallback, unwrapping `SourceDir\`); `innosetup: true` requires `innounp`; `.rar`/`.cab`/`.lzh`/`.lha`/`.iso`/`.wim`/`.001`, encrypted/unsupported `.7z`, and non-Deflate `.zip` archives fall back to `7z`; helper binaries are discovered via Scoop's `apps/<tool>/current/` → `shims/` → `PATH`; `bucket add` / `update` invoke `git`.

## Architecture Notes

- **Binary index cache (`rkyv` + `memmap2`)**: Local buckets are indexed into `cache/.hayaku-index.bin` and validated via `.git/HEAD` and directory `mtime` without spawning `git`. On updates, dirty git buckets are patched incrementally via `git diff --name-status --no-renames -z` (falling back to a bounded-concurrency bucket scan when needed).
- **Async DAG pipeline (`tokio`)**: Network downloads use Windows SChannel (`native-tls`) on Windows with HTTP/2, Scoop-compatible User-Agent, 15-hop redirect resolution (same-origin cookie/auth enforcement), `HEAD` + `Range: bytes=0-0` probing, 1 MiB write-coalesced parallel `Range` chunks (≥ 16 MiB), and `set_len` extent pre-allocation on sequential downloads (capped at 4 GiB) and extracted files (64 KiB–512 MiB). Opt-in `--hdd` / `"hdd_mode": true` switches to strictly sequential single-stream I/O (`chunks=1`, `io_threads=1`, `jobs=2`).
- **Safety & Windows integration**:
  - Rejects path traversal, NTFS alternate data streams (`:`), and control characters in app/bucket/version names, archive entries (zip-slip), `extract_to`, `persist`, `bin`, `shortcuts`, and `psmodule`; blocks remote UNC `file://` hosts and `git` `ext::`/`fd::` protocols; caps total decompressed output per archive (`HAYAKU_MAX_EXTRACT_BYTES`, default 16 GiB).
  - Unlinks NTFS junctions/symlinks without traversing into `persist/` during reinstall, cleanup, reset, or uninstall.
  - Uses per-app advisory file locks (`cache/.locks/`) so read queries and independent app operations do not block each other.
  - Escapes arguments in generated `.ps1`/`.cmd` shims, serializes lifecycle scripts and Registry environment updates (preserving `REG_EXPAND_SZ`), ensures `shims/` is on `PATH`, propagates `env_set`/`env_add_path` before `post_install`, and broadcasts `WM_SETTINGCHANGE` once per command.
  - Creates Start Menu `.lnk` shortcuts via native Windows COM (`IShellLinkW`).

## Known Limitations

- **Unimplemented Scoop subcommands**: Commands outside the 16 listed above (e.g., `config`, `export`/`import`, `checkup`, `shim`, `virustotal`) are not implemented and return an error rather than invoking `scoop`.
- **Version pinning (`app@version`)**: Switching between already-installed versions works via `hk reset <app>@<version>`, while installing historical versions from Git history via `hk install <app>@<version>` is not yet implemented.
- **PowerShell lifecycle scripts**: Scripts receive standard Scoop variables and common helper functions (`Add-Path`, `Remove-Path`, `Get-EnvVar`, `Set-EnvVar`, `env_add_path`, `env_rm_path`, `Expand-7zipArchive`, `Expand-ZipArchive`, `Expand-InnoArchive`, `Expand-MsiArchive`, `Expand-ZstdArchive`, `Expand-DarkArchive`, `Get-HelperPath`, `Invoke-ExternalCommand`, `movedir`, `strip_ext`, `url_filename`, `url_remote_filename`, `abort`, `get_config`, `ensure`, `info`, `warn`, `error`, `success`, `bucketsdir`, `appdir`, `persistdir`, `shimdir`, `versiondir`, `installed`, `fname`, `is_admin`). Manifests calling internal Scoop PowerShell functions outside this set fail explicitly (instead of silently succeeding) and can be skipped with `--no-scripts`.
- **Install metadata filenames**: `hk` writes `scoop-manifest.json` and `scoop-install.json` (and reads/updates both `scoop-*.json` and Scoop's `manifest.json`/`install.json`).
- **Windows shim binaries**: When an existing Scoop installation provides `apps/scoop/current/supporting/shims/*/shim.exe`, `hk` reuses it to generate native `.exe` + `.shim` pairs. In standalone environments without original Scoop installed, `hk` falls back to argument-escaped `.cmd` + `.shim` wrappers.
- **`hk status`**: Always compares against local buckets (`--local` is accepted for CLI compatibility).

## Building & Testing

Requires Rust (edition 2024).

```bash
# Native Windows release build -> target/release/hk.exe
cargo build --release

# Run unit and integration tests (uses a filesystem simulation layer on Linux/Unix)
cargo test

# Lint check (Linux + Windows GNU target)
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --locked --target x86_64-pc-windows-gnu -- -D warnings

# Run synthetic 5,000-manifest benchmark
cargo bench --bench perf_bench
```
