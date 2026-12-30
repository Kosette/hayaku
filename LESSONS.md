# Engineering Lessons & Invariants (`LESSONS.md`)

A concise reference of real pitfalls, Windows-specific traps, and non-negotiable invariants encountered while building `hayaku` (`hk`). Review before modifying filesystem, registry, script execution, download/extract, or locking paths.

---

## 1. Windows NTFS Junctions & `persist/` Data Safety

- **Never traverse reparse points during deletion or sizing.** On Windows, `std::fs::remove_dir_all` / recursive walks can cross or mis-handle NTFS junctions if not checked with `symlink_metadata` + `FILE_ATTRIBUTE_REPARSE_POINT` (`platform::is_link`). Always unlink reparse points first via `platform::remove_link`.
- **Correct junction removal order (`os error 183` / `ACCESS_DENIED`).** `junction::delete(link)` only strips the reparse point tag and leaves an empty directory behind; it must be followed by clearing read-only attributes (only AFTER confirming `!is_link(link)`) and `fs::remove_dir(link)`.
- **Unlink `persist` entries BEFORE deleting any version directory** (including old versions in `hk cleanup` and failed/rolled-back installs). For persisted files, `create_file_link` falls back from `symlink_file` to `fs::hard_link` (same as Scoop); deleting a hard link only decrements the link count and preserves `persist/<app>`.
- **Cross-volume move fallback.** When `apps/` and `persist/` reside on different volumes, `fs::rename` fails with `EXDEV`; always fall back to recursive copy-without-following-links + safe removal.
- **Verify active version before `cleanup` deletes anything.** Never assume `app.version` from `manifest.json` alone is safe — if `current` is missing/broken or `app.version == "unknown"`, deleting `v != app.version` would wipe the sole installed version. Always resolve `current`'s real link target (`platform::read_link_target`), confirm the target directory exists, and skip the app if unverifiable.

## 2. Windows Registry & Environment Variables

- **Preserve `REG_EXPAND_SZ` (`%USERPROFILE%`, `%SystemRoot%`, etc.).** Reading `Path` / `PSModulePath` / `env_set` via `get_value::<String>()` and writing back with `set_value()` silently downgrades `REG_EXPAND_SZ` to `REG_SZ`, breaking unexpanded system paths. Always inspect `get_raw_value()` and write UTF-16LE `RegValue` preserving `REG_EXPAND_SZ` whenever the original type was `REG_EXPAND_SZ` or the new value contains `%...%`.
- **Use `create_subkey("Environment")`, not `open_subkey_with_flags`.** Fresh Windows user profiles may not yet have `HKCU\Environment` created.
- **Match Scoop's `PATH` order and lifecycle timing:**
  - Scoop prepends `env_add_path` entries and ensures `shims/` is in `PATH`.
  - Commit registry environment updates **before** `post_install` runs so `post_install` scripts and child tools observe the new `PATH` / `env_set` immediately.
  - Coalesce `WM_SETTINGCHANGE` (`SendMessageTimeoutW` with `SMTO_ABORTIFHUNG`) to a single broadcast per batch/commit.
- **Serialize concurrent Registry/script mutations.** Concurrent installs writing `HKCU\Environment` or executing `Add-Path`/`Remove-Path` suffer read-modify-write lost updates. Guard both `EnvBatch::commit` and PowerShell hook execution with a shared `script_lock`, and propagate incremental `extra_env`/`extra_paths` via `LiveProcessEnv` without wiping the parent shell's temporary `PATH`.

## 3. Windows `mmap` File-Locking Trap

- **Always `drop(Mmap)` before replacing `.hayaku-index.bin`.** On Windows, an active `memmap2::Mmap` mapping prevents `fs::rename` over the mapped file (`ERROR_ACCESS_DENIED` / sharing violation). Unmap/drop all open index views before atomic rename, and clean up orphaned `.tmp` files on failure.

## 4. PowerShell 5.1 vs PowerShell 7 & Scoop Manifest Scripts

- **Write temporary `.ps1` scripts with a UTF-8 BOM (`\u{FEFF}`).** Windows PowerShell 5.1 defaults to the system ANSI codepage (e.g. GBK/CP936) without a BOM, corrupting CJK paths and strings inside generated hook scripts.
- **Inject Scoop helper prelude (`src/platform/scoop_helpers.ps1`).** Real-world manifests (e.g. `uv`, `git`, `vscode`, `obsidian`) invoke Scoop internal helpers such as `Add-Path`, `Remove-Path`, `Get-EnvVar`, `Set-EnvVar`, `Get-HelperPath`, `Expand-7zipArchive`, `Expand-ZipArchive`, `Expand-InnoArchive`, `Expand-MsiArchive`, `Expand-ZstdArchive`, `Expand-DarkArchive`, `movedir`, `strip_ext`, `shimdir`, `versiondir`, `installed`, and `fname`. Keep their parameter signatures (`-Path`, `-Global:$global`, `-Force`, `-Removal`, etc.) compatible with Scoop, always use `-LiteralPath` (for `$PLUGINSDIR`, `[...]`), and avoid .NET 6+ overloads like `ZipFile::ExtractToDirectory(src, dst, overwrite)` that do not exist on Windows PowerShell 5.1.
- **Guard against silent PowerShell exit-0 on missing commands.** Under `$ErrorActionPreference = 'Continue'` (required so benign `Remove-Item` warnings on optional files like `$R0` do not abort installs), an unrecognized cmdlet (`CommandNotFoundException`) is non-terminating and PowerShell exits 0. Clear `$Error` before manifest commands and explicitly `exit 1` afterward if any direct `CommandNotFoundException` occurred (excluding `Get-Command` probes).
- **Pause terminal spinners while running child scripts/installers.** `indicatif` progress bars redrawing concurrently with PowerShell stdout/stderr produce garbled lines; suspend `MultiProgress` around hook execution.
- **Escape all interpolated values in scripts, shims, and shortcuts.** Never format raw manifest strings directly into PowerShell/batch commands; use strict single-quote escaping (`'` -> `''`) and validate relative paths with `safe_join_rel` / `validate_path_segment`.

## 5. HDD & Disk I/O Discipline

- **Buffer parallel HTTP Range writes.** Writing raw 8–16 KiB network chunks directly via `seek_write` across 8 concurrent tasks causes severe HDD head thrashing and NTFS fragmentation. Coalesce writes into a 1 MiB buffer (`RANGE_WRITE_BUF_SIZE`) per slice and keep `DEFAULT_RANGE_THRESHOLD` at 16 MiB so small archives stream sequentially.
- **Handle HTTP Range `200 OK` fallback.** Some CDNs advertise `Accept-Ranges: bytes` on `HEAD` but ignore `Range` on `GET` and return `200 OK` with the full body. Detect `200 OK` on slice 0, abort parallel slicing, and fall back cleanly to single-stream download.
- **Bound disk parallelism (`io_pool` / `io_sem`).** Unbounded Rayon parallelism across 16+ CPU threads degrades HDD throughput and triggers NTFS MFT lock contention. Route disk-heavy traversal/deletion through the bounded `io_pool()` (default 2 threads, override via `HAYAKU_IO_THREADS`) and bound concurrent extractions with `io_sem`.
- **Stream `.tar.xz` without intermediate temp files.** Decompressing `.tar.xz` to a temporary `.tar` on disk doubles disk writes and peak space. Use a bounded channel (`sync_channel`) streaming decompressed chunks directly into `tar::Archive` with 64 KiB `BufWriter` outputs.
- **Sweep stale temp artifacts conservatively.** `cleanup_stale_temp_entries` only removes `.removing.*` / `.download.*` / `.extract.*` older than 1 hour so active concurrent operations are never disturbed.

## 6. Locking & Concurrency (`AppLock`)

- **Every mutating operation must acquire `AppLock`.** That includes `install`, `update`, `uninstall`, `cleanup`, AND `cache rm` (grouped per app) so `hk cache rm` cannot delete an archive while another `hk install` is hashing/extracting it.
- **Normalize lock filenames to lowercase.** `AppLock::try_acquire` lowercases `app_name` before creating `.locks/<app>.lock` so lock names match consistently across case-sensitive (Linux/CI) and case-insensitive (Windows) filesystems.
- **Avoid self-deadlock across helper calls.** When `cleanup` calls `remove_cache_for_apps`, per-app `AppLock` guards from the version-cleanup loop MUST be dropped before `remove_cache_for_apps` re-acquires per-app locks.
- **Partial failure resilience in bulk commands.** In `cleanup *` or `cache rm *`, a locked file on one app should warn, record the error, and continue processing remaining apps instead of aborting halfway.

## 7. Manifest Parsing & Security Hardening

- **Serde `#[serde(untagged)]` ordering trap.** In Scoop manifests, `bin` and `persist` accept either a single string, a flat string array (`["a.exe", "b.exe"]`), or nested string arrays (`[["a.exe", "alias", "args"]]`). Putting `Single(BinEntry)` before `Multiple(Vec<BinEntry>)` causes `["a.exe", "b.exe"]` to parse as ONE entry with alias `b.exe`! Always match `Single(String)` (string only) before `Multiple(Vec<BinEntry>)`.
- **Strict path validation everywhere.** Reject `..`, `/`, `\`, `:` (NTFS Alternate Data Streams & drive-relative `C:foo`), control characters, and reserved names (`version == "current"`) via `validate_path_segment` and `safe_join_rel` across `AppSpec`, `version`, `extract_to`, `extract_dir`, `bin` aliases, `shortcuts` targets/names, `psmodule` names, and `cache` filenames.
- **Shim escaping & command injection defense (`src/platform/windows/shim.rs`).** Never interpolate manifest `bin` args raw into `.ps1` or `.cmd` shims. In `.ps1` shims, single-quote every argument individually (`'` → `''`) to neutralize `;`, `$()`, and backticks. In `.cmd` shims, reject `"`, `\r`, `\n`, `\0`, and control chars, escape `%` → `%%` (prevents `%VAR%` smuggling even inside quotes), and double-quote args containing spaces or `cmd.exe` metacharacters (`& | < > ( ) ^ ; , =`).
- **Only touch Scoop-formatted files in `cache/`.** `hk cache show` / `hk cache rm` must strictly match `<app>#<version>#<encoded_url>` (and skip hidden files like `.hayaku-index.bin`, `.locks/`, and `.download.*`) so unrelated user files in `cache/` are never deleted.
- **External command & network safety (`git`, `7z`, `msiexec`, `innounp`, `download`, `extract`).**
  - Pass `--` before positional URLs in `git clone`, explicitly reject URLs starting with `-`, reject `ext::` / `fd::` remote helpers, and pass `-c protocol.ext.allow=never` (prevents `--upload-pack=...` and `ext::` arbitrary command execution).
  - Set `GIT_TERMINAL_PROMPT=0` and `Stdio::null()` for `stdin` so non-interactive installs never hang waiting for credentials/passwords.
  - Pass `-p` and `-bd` to `7z` (fail immediately on encrypted archives instead of prompting) and reject symlinks/unsafe paths during extraction.
  - Parse `file://` URLs with `url::Url::to_file_path()` and reject remote UNC hosts (only allow empty host or `localhost`) to block SMB NTLM relay leaks; enforce `same_origin` (`scheme` + `host` + `port`) when forwarding cookies across redirects; cap `set_len` preallocation (4 GiB) and total decompressed output per archive (`ExtractBudget` / `HAYAKU_MAX_EXTRACT_BYTES`, default 16 GiB).
- **DAG resolution invariant (`src/core/dag.rs`).** When resolving an explicit upgrade batch (`hk update *`), build an `explicit_specs` lookup map upfront before DFS: if app `A` (sorted earlier) depends on already-installed app `B`, visiting `B` as a dependency MUST still plan `B` when `B` is in `explicit_specs` (preserving `B -> A` topological order) instead of marking `B` visited/skipped and silently dropping its upgrade.
- **Archive extraction parity with Scoop / 7-Zip (`src/core/extract.rs`).**
  - Single-file `.gz` archives (e.g., `tree-sitter-windows-x64.gz`) often rely on the RFC 1952 GZIP `FNAME` header (`tree-sitter.exe`) rather than stripping `.gz`. Always decode with `flate2::bufread::MultiGzDecoder`, read `header().filename()` (taking only a `validate_path_segment`-validated basename), and fall back to stripping `.gz` only when `FNAME` is absent or unsafe.
  - Peek the first 512 bytes of single-file decompressed streams (`.gz`/`.xz`/`.lzma`/`.bz2`/`.zst`) for a valid `ustar` tar header + checksum so compressed tarballs renamed via `#/dl.gz` (or misnamed uncompressed `.tgz`) unpack directly without leaving raw `.tar` files behind.
  - Route `.7z.exe`, `.rar`, `.cab`, `.lzh`/`.lha`, `.iso`, `.wim`, `.001`, and `ZipError::UnsupportedArchive` (Deflate64/LZMA/Zstd ZIPs) to external `7z` via Scoop's `apps/<helper>/current/` → `shims/` → `PATH` lookup, and emit an explicit warning when a relative `bin` shim target does not exist on disk.
  - **Windows `.msi` extraction (`msiexec` & `lessmsi`)**:
    - `lessmsi x` always wraps output in a top-level `SourceDir\` directory; always unwrap non-reparse `SourceDir\` in an isolated staging dir so `extract_dir` (e.g., `7zip`'s `Files\7-Zip`) resolves identically to `msiexec /a`.
    - `msiexec.exe /a` requires `TARGETDIR="<abs_path>"` (quotes around the value only, NO `\\?\` prefix, NO trailing backslash), rejects `#`/long/junctioned paths with Error 1619 (stage to a short temp `pkg.msi` via hard-link/copy), and enforces a global single-transaction limit (`ERROR_INSTALL_ALREADY_RUNNING = 1618` -> serialize with `MSIEXEC_LOCK` + retry on 1618, and always reject `"` / control chars before `CommandExt::raw_arg`).

## 8. Cross-Platform Packaging & Cargo Rebuild Gotcha

- **ZIP timestamps & timezone skew.** If a ZIP archive is built in a UTC-8 environment and unpacked on a UTC+8 Windows machine over an existing directory, extracted source files can carry mtimes older than an already-built `target/release/hk.exe`, causing `cargo build --release` to treat the crate as up to date. When updating from an archive, run `cargo clean -p hayaku --release && cargo build --release` (or pull via Git).
