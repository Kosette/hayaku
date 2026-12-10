use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Metadata extracted directly from `.git/` in pure Rust (< 0.1ms, zero subprocesses).
#[derive(Debug, Clone, Default)]
pub struct BucketGitMeta {
    pub head_oid: String,
    pub remote_url: Option<String>,
    pub last_updated_unix: Option<i64>,
    pub dir_mtime_secs: u64,
    pub dir_mtime_nanos: u32,
}

/// Inspect a bucket directory and its `.git` metadata without spawning `git`.
pub fn read_bucket_meta(bucket_dir: &Path, manifests_dir: &Path) -> BucketGitMeta {
    let mut meta = BucketGitMeta::default();

    if let Ok(md) = fs::metadata(manifests_dir) {
        if let Ok(modified) = md.modified() {
            if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                meta.dir_mtime_secs = dur.as_secs();
                meta.dir_mtime_nanos = dur.subsec_nanos();
            }
        }
    }

    let Some(git_dir) = resolve_git_dir(bucket_dir) else {
        meta.last_updated_unix = Some(meta.dir_mtime_secs as i64);
        return meta;
    };

    meta.head_oid = read_head_oid(&git_dir).unwrap_or_default();
    meta.remote_url = read_origin_url(&git_dir);
    meta.last_updated_unix = read_last_updated_unix(&git_dir)
        .or_else(|| (meta.dir_mtime_secs > 0).then_some(meta.dir_mtime_secs as i64));

    meta
}

fn resolve_git_dir(repo_dir: &Path) -> Option<PathBuf> {
    let dot_git = repo_dir.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        if let Some(rel) = line.strip_prefix("gitdir:") {
            let p = PathBuf::from(rel.trim());
            return Some(if p.is_absolute() { p } else { repo_dir.join(p) });
        }
    }
    None
}

fn read_head_oid(git_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(ref_name) = trimmed.strip_prefix("ref:") {
        let ref_name = ref_name.trim();
        let ref_path = git_dir.join(ref_name);
        if let Ok(oid) = fs::read_to_string(&ref_path) {
            let s = oid.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        // Fallback to packed-refs
        if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((oid, r)) = line.split_once(' ') {
                    if r.trim() == ref_name {
                        return Some(oid.trim().to_string());
                    }
                }
            }
        }
        None
    } else if !trimmed.is_empty() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn read_origin_url(git_dir: &Path) -> Option<String> {
    let cfg = fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_origin = false;
    for line in cfg.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

fn read_last_updated_unix(git_dir: &Path) -> Option<i64> {
    // Fast path: parse timestamp from last line of `.git/logs/HEAD`
    // Format: `<old> <new> <name> <<email>> <unix_ts> <tz>\t<msg>`
    if let Ok(log) = fs::read_to_string(git_dir.join("logs").join("HEAD")) {
        if let Some(last_line) = log.lines().rev().find(|l| !l.trim().is_empty()) {
            let before_tab = last_line.split('\t').next().unwrap_or(last_line);
            let parts: Vec<&str> = before_tab.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(ts) = parts[parts.len() - 2].parse::<i64>() {
                    return Some(ts);
                }
            }
        }
    }

    // Fallback: FETCH_HEAD or HEAD mtime
    for file in ["FETCH_HEAD", "HEAD"] {
        if let Ok(md) = fs::metadata(git_dir.join(file)) {
            if let Ok(t) = md.modified() {
                if let Ok(d) = t.duration_since(UNIX_EPOCH) {
                    return Some(d.as_secs() as i64);
                }
            }
        }
    }
    None
}
