use std::path::{Path, PathBuf};

use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};

/// Parsed app specification: `<bucket>/<app>@<version>`, `<app>`, or local JSON file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSpec {
    pub name: String,
    pub bucket: Option<String>,
    pub version: Option<String>,
    pub local_file: Option<PathBuf>,
}

/// Resolved manifest location on disk.
#[derive(Debug, Clone)]
pub struct ManifestLocation {
    pub app: String,
    pub bucket: Option<String>,
    pub path: PathBuf,
}

impl AppSpec {
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(HayakuError::InvalidSpec(
                input.to_string(),
                "empty app specification".into(),
            ));
        }

        // Local manifest file path
        if trimmed.ends_with(".json") && Path::new(trimmed).is_file() {
            let path = PathBuf::from(trimmed);
            let raw_name = path.file_stem().and_then(|s| s.to_str()).ok_or_else(|| {
                HayakuError::InvalidSpec(input.to_string(), "invalid manifest filename".into())
            })?;
            let name = crate::core::fs_ops::validate_path_segment(raw_name, "app name")
                .map_err(|_| {
                    HayakuError::InvalidSpec(input.to_string(), "invalid manifest filename".into())
                })?
                .to_string();
            return Ok(Self {
                name,
                bucket: None,
                version: None,
                local_file: Some(path),
            });
        }

        // Optional `@version` suffix
        let (base, version) = match trimmed.split_once('@') {
            Some((b, v)) if !v.is_empty() => (b, Some(v.to_string())),
            _ => (trimmed, None),
        };

        // Optional `bucket/app` prefix
        let (bucket, name) = match base.split_once('/') {
            Some((b, a)) if !b.is_empty() && !a.is_empty() => (Some(b.to_string()), a.to_string()),
            Some(_) => {
                return Err(HayakuError::InvalidSpec(
                    input.to_string(),
                    "expected <bucket>/<app>".into(),
                ));
            }
            None => (None, base.to_string()),
        };

        if let Some(ref b) = bucket {
            crate::core::fs_ops::validate_path_segment(b, "bucket name").map_err(|_| {
                HayakuError::InvalidSpec(input.to_string(), format!("invalid bucket name '{b}'"))
            })?;
        }
        crate::core::fs_ops::validate_path_segment(&name, "app name").map_err(|_| {
            HayakuError::InvalidSpec(input.to_string(), format!("invalid app name '{name}'"))
        })?;

        Ok(Self {
            name,
            bucket,
            version,
            local_file: None,
        })
    }

    pub fn display_name(&self) -> String {
        match &self.bucket {
            Some(b) => format!("{b}/{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Locate a manifest file in O(number of buckets) `stat` syscalls without scanning directories.
pub fn resolve_manifest(paths: &ScoopPaths, spec: &AppSpec) -> Result<ManifestLocation> {
    if let Some(local) = &spec.local_file {
        if local.is_file() {
            return Ok(ManifestLocation {
                app: spec.name.clone(),
                bucket: None,
                path: local.clone(),
            });
        }
        return Err(HayakuError::ManifestNotFound(local.display().to_string()));
    }

    let filename = format!("{}.json", spec.name);

    // Explicit bucket
    if let Some(bucket) = &spec.bucket {
        let bdir = paths.bucket_dir(bucket);
        if !bdir.is_dir() {
            return Err(HayakuError::BucketNotFound(bucket.clone()));
        }
        for candidate in [bdir.join("bucket").join(&filename), bdir.join(&filename)] {
            if candidate.is_file() {
                return Ok(ManifestLocation {
                    app: spec.name.clone(),
                    bucket: Some(bucket.clone()),
                    path: candidate,
                });
            }
        }
        return Err(HayakuError::ManifestNotFound(spec.display_name()));
    }

    // Search buckets in priority order (main first, then alphabetical)
    for bucket in paths.list_bucket_names() {
        let bdir = paths.bucket_dir(&bucket);
        for candidate in [bdir.join("bucket").join(&filename), bdir.join(&filename)] {
            if candidate.is_file() {
                return Ok(ManifestLocation {
                    app: spec.name.clone(),
                    bucket: Some(bucket),
                    path: candidate,
                });
            }
        }
    }

    // Fallback: check installed app's manifest.json (for locally/URL-installed apps)
    for global in [false, true] {
        let installed_manifest =
            crate::core::state::resolve_manifest_json(&paths.app_current_dir(&spec.name, global));
        if installed_manifest.is_file() {
            return Ok(ManifestLocation {
                app: spec.name.clone(),
                bucket: None,
                path: installed_manifest,
            });
        }
    }

    Err(HayakuError::ManifestNotFound(spec.display_name()))
}
