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
    let current_metas: Vec<(String, PathBuf, BucketGitMeta)> = bucket_names
        .into_iter()
        .map(|name| {
            let bdir = paths.bucket_dir(&name);
            let mdir = paths.bucket_manifests_dir(&name);
            let meta = read_bucket_meta(&bdir, &mdir);
            (name, mdir, meta)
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
            // Incremental rebuild: reuse unchanged buckets, rescan only dirty/new ones.
            // Drop `buf` (unmapping the file) before atomically replacing `cache_path` on Windows.
            rebuilt_opt = Some(rebuild_incremental(Some(archived), &current_metas));
        }
        if let Some(rebuilt) = rebuilt_opt
            && let Some(saved) = save_index_atomic(&cache_path, &rebuilt)
        {
            return saved;
        }
    }

    // Full cold parallel build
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
    current: &[(String, PathBuf, BucketGitMeta)],
) -> bool {
    if archived.buckets.len() != current.len() {
        return false;
    }
    for (cached, (name, _, meta)) in archived.buckets.iter().zip(current.iter()) {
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
    current: &[(String, PathBuf, BucketGitMeta)],
) -> BucketIndex {
    let mut cached_map: HashMap<&str, &store::ArchivedIndexedBucket> = HashMap::new();
    if let Some(arch) = existing {
        for b in arch.buckets.iter() {
            cached_map.insert(b.name.as_str(), b);
        }
    }

    let buckets: Vec<IndexedBucket> = current
        .iter()
        .map(|(name, mdir, meta)| {
            if let Some(cached) = cached_map.get(name.as_str())
                && bucket_matches_meta(cached, meta)
            {
                return deserialize_archived_bucket(cached);
            }
            scan_bucket_parallel(name, mdir, meta)
        })
        .collect();

    BucketIndex { buckets }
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

/// Scan all `.json` manifests in a single bucket using bounded disk-friendly parallelism.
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

    let mut apps: Vec<IndexedApp> = crate::core::fs_ops::io_pool().install(|| {
        entries
            .into_par_iter()
            .filter_map(|(app_name, path)| {
                let bytes = fs::read(&path).ok()?;
                let slice = crate::core::fs_ops::strip_utf8_bom_bytes(&bytes);
                let parsed: IndexManifest = serde_json::from_slice(slice).ok()?;
                let bins = parsed.collect_bin_names();
                Some(IndexedApp {
                    name: app_name,
                    version: parsed.version,
                    description: parsed.description.unwrap_or_default(),
                    bins,
                })
            })
            .collect()
    });

    apps.sort_unstable_by(|a, b| a.name.cmp(&b.name));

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
