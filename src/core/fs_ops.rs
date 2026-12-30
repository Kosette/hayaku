use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{HayakuError, Result};
use crate::platform;

static HDD_MODE: AtomicBool = AtomicBool::new(false);

/// Configure opt-in HDD mode prior to first `io_pool()` initialization.
pub fn configure_hdd_mode(enabled: bool) {
    HDD_MODE.store(enabled, Ordering::Relaxed);
}

pub fn is_hdd_mode() -> bool {
    HDD_MODE.load(Ordering::Relaxed)
}

/// Shared bounded thread pool for disk-heavy operations (deletion, bucket scanning).
/// Caps concurrency (default 2 threads, or 1 in opt-in HDD mode; override via `HAYAKU_IO_THREADS`)
/// to prevent HDD head thrashing and Windows NTFS MFT lock contention on high-core machines.
pub fn io_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let default_threads = if is_hdd_mode() { 1 } else { 2 };
        let threads = std::env::var("HAYAKU_IO_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(default_threads)
            .clamp(1, 8);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("hk-io-{i}"))
            .build()
            .expect("build bounded I/O thread pool")
    })
}

/// Safely and recursively remove a directory using bounded parallelism.
///
/// **CRITICAL SAFETY INVARIANT**: Never traverses into symlinks or Windows NTFS junctions!
/// Any symlink/junction encountered is unlinked via `platform::remove_link`, protecting
/// `persist/<app>` data from accidental deletion.
pub fn remove_dir_parallel_safe(path: &Path) -> Result<()> {
    if !path.exists() && !platform::is_link(path) {
        return Ok(());
    }

    if platform::is_link(path) {
        return platform::remove_link(path);
    }

    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(path, e)),
    };

    if !meta.is_dir() {
        make_writable(path);
        return fs::remove_file(path).map_err(|e| HayakuError::io_path(path, e));
    }

    let entries: Vec<PathBuf> = match fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HayakuError::io_path(path, e)),
    };

    // Small directories and opt-in HDD mode delete strictly sequentially on a single head;
    // large directories on SSDs use the bounded I/O pool.
    if is_hdd_mode() || entries.len() <= 16 {
        for child in &entries {
            remove_dir_parallel_safe(child)?;
        }
    } else {
        let results: Vec<Result<()>> = io_pool().install(|| {
            entries
                .into_par_iter()
                .map(|child| remove_dir_parallel_safe(&child))
                .collect()
        });
        for res in results {
            res?;
        }
    }

    make_writable(path);
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(HayakuError::io_path(path, e)),
    }
}

/// Atomically rename `path` to a sibling `.removing.<pid>` temp name, then delete safely.
/// Ensures interrupted removals never leave a corrupted active app or bucket directory.
pub fn atomic_remove_dir_parallel(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if platform::is_link(path) {
        return platform::remove_link(path);
    }

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("target");
    let trash_path = path.with_file_name(format!(".{file_name}.removing.{}", unique_temp_suffix()));

    match fs::rename(path, &trash_path) {
        Ok(()) => remove_dir_parallel_safe(&trash_path),
        Err(e) if is_file_locked_error(&e) => Err(HayakuError::Platform(format!(
            "cannot remove {:?}: files are in use by another process ({e}). \
             Please close running instances of the app and retry",
            path
        ))),
        Err(_) => remove_dir_parallel_safe(path),
    }
}

/// Best-effort sweep of orphaned temporary artifacts (`.staging.*`, `*.removing.*`, `*.download.*`)
/// older than `min_age` left behind by crashed or force-killed processes.
pub fn cleanup_stale_temp_entries(dir: &Path, min_age: Duration) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.filter_map(|e| e.ok()) {
        let fname = entry.file_name();
        let name = fname.to_string_lossy();
        let is_orphan_tmp = name.starts_with(".staging.")
            || name.contains(".removing.")
            || name.contains(".download.");
        if !is_orphan_tmp {
            continue;
        }
        let path = entry.path();
        let stale = fs::symlink_metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= min_age);
        if stale {
            let _ = remove_dir_parallel_safe(&path);
        }
    }
}

/// Generate a collision-free suffix (`<pid>.<seq>.<nanos>`) for temporary files/directories.
pub fn unique_temp_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{pid}.{seq}.{nanos}")
}

/// Strip an optional UTF-8 BOM (`\u{feff}`) from a string slice.
#[inline]
pub fn strip_utf8_bom_str(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// Strip an optional UTF-8 BOM (`EF BB BF`) from a byte slice.
#[inline]
pub fn strip_utf8_bom_bytes(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Normalize Scoop manifest relative paths (`/` and `\`) to the host OS separator.
#[inline]
pub fn normalize_rel_path(rel: &str) -> String {
    rel.replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR)
}

/// Validate that `name` is a single safe path segment (no `/`, `\`, `..`, `:`, empty, or control chars).
pub fn validate_path_segment<'a>(name: &'a str, kind: &str) -> Result<&'a str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', ':', '\0', '\r', '\n'])
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(HayakuError::Other(format!(
            "unsafe {kind} '{name}': must be a single valid path segment"
        )));
    }
    Ok(trimmed)
}

/// Validate and join a manifest relative path onto `base`, rejecting `..`, root, drive prefix,
/// NTFS alternate data streams (`:`), and control characters.
pub fn safe_join_rel(base: &Path, rel: &str, kind: &str) -> Result<PathBuf> {
    use std::path::Component;

    let normalized = rel.trim().replace('\\', "/");
    if normalized.chars().any(|c| c.is_control()) {
        return Err(HayakuError::Other(format!(
            "unsafe {kind} path '{rel}': control characters are not allowed"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.to_str().is_none_or(|s| s.contains(':')) {
                    return Err(HayakuError::Other(format!(
                        "unsafe {kind} path '{rel}': ':' is not allowed in relative segments"
                    )));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HayakuError::Other(format!(
                    "unsafe {kind} path '{rel}': path traversal is not allowed"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(HayakuError::Other(format!(
            "invalid empty {kind} path '{rel}'"
        )));
    }
    Ok(base.join(clean))
}

/// Resolve a Scoop `env_add_path` entry relative to `current_dir`, rejecting traversal outside `current_dir`.
pub fn resolve_env_path(current_dir: &Path, rel: &str) -> Option<PathBuf> {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        Some(current_dir.to_path_buf())
    } else {
        safe_join_rel(current_dir, trimmed, "env_add_path").ok()
    }
}

fn is_file_locked_error(err: &std::io::Error) -> bool {
    // Windows: ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
    matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33))
        || err.kind() == std::io::ErrorKind::PermissionDenied
}

/// Atomically point `apps/<app>/current` to `target_version_dir`.
pub fn swap_current_link(app_dir: &Path, target_version_dir: &Path) -> Result<()> {
    let current = app_dir.join("current");
    if fs::symlink_metadata(&current).is_ok() {
        platform::remove_link(&current)?;
    }
    platform::create_dir_link(&current, target_version_dir)
}

fn make_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(perms.mode() | 0o200);
            }
            #[cfg(not(unix))]
            {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
            }
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_join_rel_blocks_traversal_ads_and_control_chars() {
        let base = Path::new("/scoop/apps/demo/current");

        // Valid relative paths
        assert_eq!(
            safe_join_rel(base, "bin/sub/tool.exe", "bin").unwrap(),
            base.join("bin/sub/tool.exe")
        );
        assert_eq!(
            safe_join_rel(base, r".\bin\tool.exe", "bin").unwrap(),
            base.join("bin/tool.exe")
        );

        // Traversal, absolute, NTFS ADS (`:`), drive-relative (`C:foo`), control chars, empty
        for bad in [
            "../escape.exe",
            "bin/../../escape.exe",
            "/etc/passwd",
            r"\Windows\System32\cmd.exe",
            "file.exe:ads",
            "bin/tool.exe:$DATA",
            "C:relative.exe",
            "C:\\abs.exe",
            "bin/bad\0name",
            "bin/bad\nname",
            "bin/bad\rname",
            "",
            ".",
        ] {
            assert!(
                safe_join_rel(base, bad, "test").is_err(),
                "expected safe_join_rel to reject {bad:?}"
            );
        }

        // validate_path_segment rejects traversal, separators, ADS, control chars
        assert_eq!(
            validate_path_segment("MyModule", "psmodule").unwrap(),
            "MyModule"
        );
        for bad in [
            "", ".", "..", "a/b", r"a\b", "mod:ads", "bad\0mod", "bad\nmod",
        ] {
            assert!(
                validate_path_segment(bad, "psmodule").is_err(),
                "expected validate_path_segment to reject {bad:?}"
            );
        }
    }
}
