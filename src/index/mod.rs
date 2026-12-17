pub mod git_meta;
pub mod store;

use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::ScoopPaths;
use crate::manifest::partial::IndexManifest;
use git_meta::{BucketGitMeta, read_bucket_meta};
use store::{
    ArchivedBucketIndex, BucketIndex, IndexBuffer, IndexedApp, IndexedBucket, load_mmap_index,
    save_index_atomic,
};

/// Load or incrementally rebuild the zero-copy bucket index.
///
/// - **Hot path**: When all local buckets match their cached `(head_oid, dir_mtime)`,
///   returns the `mmap` handle directly with zero JSON parsing and zero heap cloning.
/// - **Incremental / Cold path**: Keeps unchanged buckets from cache and scans only
///   changed/new buckets in parallel across CPU cores using Rayon + minimal JSON structs.
pub fn load_or_build_index(paths: &ScoopPaths, bypass_cache: bool) -> IndexBuffer {
    let bucket_names = paths.list_bucket_names();
    let current_metas: Vec<(String, PathBuf, PathBuf, BucketGitMeta)> = bucket_names
        .into_iter()
        .map(|name| {
            let bdir = paths.bucket_dir(&name);
            let mdir = paths.bucket_manifests_dir(&name);
            let meta = read_bucket_meta(&bdir, &mdir);
            (name, bdir, mdir, meta)
        })
        .collect();

    let cache_path = paths.index_cache_path();

    if !bypass_cache {
        let mut rebuilt_opt: Option<BucketIndex> = None;
        if let Some(buf) = load_mmap_index(&cache_path)
            && let Some(archived) = buf.as_archived()
        {
            if is_cache_completely_fresh(archived, &current_metas) {
                return buf;
            }
            // Incremental rebuild: reuse unchanged buckets, patch git-updated buckets via
            // file-level `git diff`, and fall back to full scan only when needed.
            // Drop `buf` (unmapping the file) before atomically replacing `cache_path` on Windows.
            rebuilt_opt = Some(rebuild_incremental(Some(archived), &current_metas));
        }
        if let Some(rebuilt) = rebuilt_opt
            && let Some(saved) = save_index_atomic(&cache_path, &rebuilt)
        {
            return saved;
        }
    }

    // Full cold build
    let built = rebuild_incremental(None, &current_metas);
    if !bypass_cache && let Some(saved) = save_index_atomic(&cache_path, &built) {
        return saved;
    }
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&built)
        .expect("serializing BucketIndex should not fail");
    IndexBuffer::Owned(bytes)
}

fn is_cache_completely_fresh(
    archived: &ArchivedBucketIndex,
    current: &[(String, PathBuf, PathBuf, BucketGitMeta)],
) -> bool {
    if archived.buckets.len() != current.len() {
        return false;
    }
    for (cached, (name, _, _, meta)) in archived.buckets.iter().zip(current.iter()) {
        if cached.name.as_str() != name.as_str() {
            return false;
        }
        if !bucket_matches_meta(cached, meta) {
            return false;
        }
    }
    true
}

fn bucket_matches_meta(cached: &store::ArchivedIndexedBucket, meta: &BucketGitMeta) -> bool {
    cached.head_oid.as_str() == meta.head_oid.as_str()
        && cached.dir_mtime_secs.to_native() == meta.dir_mtime_secs
        && cached.dir_mtime_nanos.to_native() == meta.dir_mtime_nanos
}

fn rebuild_incremental(
    existing: Option<&ArchivedBucketIndex>,
    current: &[(String, PathBuf, PathBuf, BucketGitMeta)],
) -> BucketIndex {
    let mut cached_map: HashMap<&str, &store::ArchivedIndexedBucket> = HashMap::new();
    if let Some(arch) = existing {
        for b in arch.buckets.iter() {
            cached_map.insert(b.name.as_str(), b);
        }
    }

    let buckets: Vec<IndexedBucket> = current
        .iter()
        .map(|(name, bdir, mdir, meta)| {
            if let Some(cached) = cached_map.get(name.as_str()) {
                if bucket_matches_meta(cached, meta) {
                    return deserialize_archived_bucket(cached);
                }
                if let Some(patched) = try_patch_bucket_via_git_diff(name, bdir, mdir, cached, meta)
                {
                    return patched;
                }
            }
            scan_bucket_parallel(name, mdir, meta)
        })
        .collect();

    BucketIndex { buckets }
}

/// Attempt a fast file-level incremental index update using `git diff --name-status`.
/// Reads only manifests added/modified between `cached.head_oid` and `meta.head_oid`
/// instead of re-scanning thousands of unchanged JSON files (200x-400x less random I/O).
/// Returns `None` to fall back to full scan whenever history is unavailable or ambiguous.
fn try_patch_bucket_via_git_diff(
    name: &str,
    bucket_dir: &Path,
    manifests_dir: &Path,
    cached: &store::ArchivedIndexedBucket,
    meta: &BucketGitMeta,
) -> Option<IndexedBucket> {
    let old_oid = cached.head_oid.as_str();
    let new_oid = meta.head_oid.as_str();
    // Only use git-diff fast path when HEAD actually moved between two valid commit OIDs.
    // If HEAD is unchanged (e.g. local uncommitted edit changed dir_mtime), fall back to full scan.
    if old_oid == new_oid || !is_valid_hex_oid(old_oid) || !is_valid_hex_oid(new_oid) {
        return None;
    }

    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(bucket_dir)
        .args([
            "diff",
            "--name-status",
            "--no-renames",
            "-z",
            old_oid,
            new_oid,
            "--",
        ])
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let rel_prefix = manifests_dir
        .strip_prefix(bucket_dir)
        .ok()
        .and_then(|p| p.to_str())
        .map(|s| s.replace('\\', "/"))
        .unwrap_or_default();

    let changes = parse_git_diff_name_status_z(&output.stdout, &rel_prefix)?;

    // Start from cached bucket entries and apply only the diffed manifests
    let mut app_map: HashMap<String, IndexedApp> =
        HashMap::with_capacity(cached.apps.len() + changes.upserts.len());
    for a in cached.apps.iter() {
        app_map.insert(
            a.name.as_str().to_string(),
            IndexedApp {
                name: a.name.as_str().to_string(),
                version: a.version.as_str().to_string(),
                description: a.description.as_str().to_string(),
                bins: a.bins.iter().map(|b| b.as_str().to_string()).collect(),
            },
        );
    }

    for del_name in &changes.deletes {
        app_map.remove(del_name);
    }

    let to_parse: Vec<(String, PathBuf)> = changes
        .upserts
        .iter()
        .map(|(app_name, fname)| (app_name.clone(), manifests_dir.join(fname)))
        .collect();

    let parsed_updates: Vec<(String, Option<IndexedApp>)> =
        if crate::core::fs_ops::is_hdd_mode() || to_parse.len() <= 16 {
            to_parse
                .into_iter()
                .map(|(app_name, path)| {
                    let parsed = parse_single_manifest(&app_name, &path);
                    (app_name, parsed)
                })
                .collect()
        } else {
            crate::core::fs_ops::io_pool().install(|| {
                to_parse
                    .into_par_iter()
                    .map(|(app_name, path)| {
                        let parsed = parse_single_manifest(&app_name, &path);
                        (app_name, parsed)
                    })
                    .collect()
            })
        };

    for (app_name, entry) in parsed_updates {
        if let Some(app) = entry {
            app_map.insert(app_name, app);
        } else {
            app_map.remove(&app_name);
        }
    }

    let mut apps: Vec<IndexedApp> = app_map.into_values().collect();
    apps.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    crate::ui::verbose(&format!(
        "index bucket '{name}': git-diff incremental ({} added/modified, {} deleted, {} total)",
        changes.upserts.len(),
        changes.deletes.len(),
        apps.len()
    ));

    Some(IndexedBucket {
        name: name.to_string(),
        head_oid: meta.head_oid.clone(),
        dir_mtime_secs: meta.dir_mtime_secs,
        dir_mtime_nanos: meta.dir_mtime_nanos,
        remote_url: meta.remote_url.clone(),
        last_updated_unix: meta.last_updated_unix,
        apps,
    })
}

/// Validate a Git object ID (40-char SHA-1 or 64-char SHA-256 hex) to prevent flag injection.
fn is_valid_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

struct GitDiffChanges {
    upserts: Vec<(String, String)>,
    deletes: Vec<String>,
}

/// Parse NUL-delimited `git diff --name-status --no-renames -z` output into
/// direct `.json` additions/modifications and deletions inside `rel_prefix` (e.g. `"bucket"` or `""`).
/// Returns `None` if an unexpected multi-path status (`R`/`C`) is encountered so caller falls back safely.
fn parse_git_diff_name_status_z(raw: &[u8], rel_prefix: &str) -> Option<GitDiffChanges> {
    let prefix_slash = if rel_prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", rel_prefix.trim_matches('/'))
    };

    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    let mut parts = raw.split(|&b| b == 0);

    while let Some(status_bytes) = parts.next() {
        if status_bytes.is_empty() {
            break;
        }
        let status = std::str::from_utf8(status_bytes).ok()?;
        // `--no-renames` guarantees single-path records; defensively bail out if R/C ever appears
        if status.starts_with('R') || status.starts_with('C') {
            return None;
        }
        let path_bytes = parts.next()?;
        let path_str = std::str::from_utf8(path_bytes).ok()?;

        let filename = if prefix_slash.is_empty() {
            if path_str.contains('/') {
                continue;
            }
            path_str
        } else {
            let Some(rest) = path_str.strip_prefix(&prefix_slash) else {
                continue;
            };
            if rest.contains('/') {
                continue;
            }
            rest
        };

        let Some(app_name) = filename.strip_suffix(".json") else {
            continue;
        };
        if app_name.is_empty() {
            continue;
        }

        if status == "D" {
            deletes.push(app_name.to_string());
        } else {
            upserts.push((app_name.to_string(), filename.to_string()));
        }
    }

    Some(GitDiffChanges { upserts, deletes })
}

fn deserialize_archived_bucket(cached: &store::ArchivedIndexedBucket) -> IndexedBucket {
    IndexedBucket {
        name: cached.name.as_str().to_string(),
        head_oid: cached.head_oid.as_str().to_string(),
        dir_mtime_secs: cached.dir_mtime_secs.to_native(),
        dir_mtime_nanos: cached.dir_mtime_nanos.to_native(),
        remote_url: cached.remote_url.as_ref().map(|s| s.as_str().to_string()),
        last_updated_unix: cached.last_updated_unix.as_ref().map(|v| v.to_native()),
        apps: cached
            .apps
            .iter()
            .map(|a| IndexedApp {
                name: a.name.as_str().to_string(),
                version: a.version.as_str().to_string(),
                description: a.description.as_str().to_string(),
                bins: a.bins.iter().map(|b| b.as_str().to_string()).collect(),
            })
            .collect(),
    }
}

fn parse_single_manifest(app_name: &str, path: &Path) -> Option<IndexedApp> {
    let bytes = fs::read(path).ok()?;
    let slice = crate::core::fs_ops::strip_utf8_bom_bytes(&bytes);
    let parsed: IndexManifest = serde_json::from_slice(slice).ok()?;
    let bins = parsed.collect_bin_names();
    Some(IndexedApp {
        name: app_name.to_string(),
        version: parsed.version,
        description: parsed.description.unwrap_or_default(),
        bins,
    })
}

/// Scan all `.json` manifests in a single bucket using bounded disk-friendly parallelism
/// (or strictly sequentially when opt-in HDD mode is enabled).
pub fn scan_bucket_parallel(
    name: &str,
    manifests_dir: &Path,
    meta: &BucketGitMeta,
) -> IndexedBucket {
    let entries: Vec<(String, PathBuf)> = match fs::read_dir(manifests_dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    let app_name = path.file_stem()?.to_str()?.to_string();
                    Some((app_name, path))
                } else {
                    None
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    };

    let mut apps: Vec<IndexedApp> = if crate::core::fs_ops::is_hdd_mode() {
        entries
            .into_iter()
            .filter_map(|(app_name, path)| parse_single_manifest(&app_name, &path))
            .collect()
    } else {
        crate::core::fs_ops::io_pool().install(|| {
            entries
                .into_par_iter()
                .filter_map(|(app_name, path)| parse_single_manifest(&app_name, &path))
                .collect()
        })
    };

    apps.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    crate::ui::verbose(&format!(
        "index bucket '{name}': full scan ({} manifests)",
        apps.len()
    ));

    IndexedBucket {
        name: name.to_string(),
        head_oid: meta.head_oid.clone(),
        dir_mtime_secs: meta.dir_mtime_secs,
        dir_mtime_nanos: meta.dir_mtime_nanos,
        remote_url: meta.remote_url.clone(),
        last_updated_unix: meta.last_updated_unix,
        apps,
    }
}

/// Force-invalidate and rebuild the cache after bucket mutations (add/rm/update).
pub fn refresh_index(paths: &ScoopPaths) {
    let _ = load_or_build_index(paths, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_hex_oid() {
        assert!(is_valid_hex_oid("0123456789abcdef0123456789abcdef01234567"));
        assert!(is_valid_hex_oid(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_valid_hex_oid("--upload-pack=evil"));
        assert!(!is_valid_hex_oid("short"));
        assert!(!is_valid_hex_oid(
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ));
    }

    #[test]
    fn test_parse_git_diff_name_status_z() {
        let raw = b"A\0bucket/delta.json\0M\0bucket/alpha.json\0D\0bucket/gamma.json\0M\0README.md\0A\0bucket/nested/skip.json\0";
        let c = parse_git_diff_name_status_z(raw, "bucket").unwrap();
        assert_eq!(
            c.upserts,
            vec![
                ("delta".to_string(), "delta.json".to_string()),
                ("alpha".to_string(), "alpha.json".to_string()),
            ]
        );
        assert_eq!(c.deletes, vec!["gamma".to_string()]);

        // Root-level bucket (no `bucket/` prefix)
        let root_raw = b"A\0foo.json\0D\0bar.json\0M\0sub/ignore.json\0";
        let c2 = parse_git_diff_name_status_z(root_raw, "").unwrap();
        assert_eq!(
            c2.upserts,
            vec![("foo".to_string(), "foo.json".to_string())]
        );
        assert_eq!(c2.deletes, vec!["bar".to_string()]);

        // Unexpected rename record must bail out to trigger safe full-scan fallback
        let rename_raw = b"R100\0bucket/a.json\0bucket/b.json\0";
        assert!(parse_git_diff_name_status_z(rename_raw, "bucket").is_none());
    }
}
