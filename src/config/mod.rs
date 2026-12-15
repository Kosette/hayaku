pub mod known_buckets;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{HayakuError, Result};

/// Scoop's `~/.config/scoop/config.json` schema (compatible with original Scoop).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ScoopConfig {
    pub root_path: Option<PathBuf>,
    pub global_path: Option<PathBuf>,
    pub cache_path: Option<PathBuf>,
    pub last_update: Option<String>,
    pub scoop_branch: Option<String>,
    pub scoop_repo: Option<String>,
    pub proxy: Option<String>,
    pub user_agent: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Resolved Scoop filesystem layout.
#[derive(Debug, Clone)]
pub struct ScoopPaths {
    pub root: PathBuf,
    pub global_root: PathBuf,
    pub cache: PathBuf,
    pub config_path: PathBuf,
    pub config: ScoopConfig,
    pub max_jobs: usize,
}

impl ScoopPaths {
    pub fn discover(jobs_override: Option<usize>) -> Result<Self> {
        let config_path = resolve_config_path();
        let config = load_config(&config_path)?;

        let root = std::env::var_os("SCOOP")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| config.root_path.clone())
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("scoop")
            });

        let global_root = std::env::var_os("SCOOP_GLOBAL")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| config.global_path.clone())
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    std::env::var_os("ProgramData")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
                        .join("scoop")
                } else {
                    root.join("global")
                }
            });

        let cache = std::env::var_os("SCOOP_CACHE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| config.cache_path.clone())
            .unwrap_or_else(|| root.join("cache"));

        let default_jobs = std::thread::available_parallelism()
            .map(|n| (n.get() * 2).clamp(4, 16))
            .unwrap_or(8);

        Ok(Self {
            root,
            global_root,
            cache,
            config_path,
            config,
            max_jobs: jobs_override.unwrap_or(default_jobs).max(1),
        })
    }

    pub fn from_root(root: PathBuf) -> Self {
        let global_root = root.join("global");
        let cache = root.join("cache");
        let config_path = root.join("config.json");
        Self {
            root,
            global_root,
            cache,
            config_path,
            config: ScoopConfig::default(),
            max_jobs: 8,
        }
    }

    pub fn base_dir(&self, global: bool) -> &Path {
        if global {
            &self.global_root
        } else {
            &self.root
        }
    }

    pub fn apps_dir(&self, global: bool) -> PathBuf {
        self.base_dir(global).join("apps")
    }

    pub fn buckets_dir(&self) -> PathBuf {
        self.root.join("buckets")
    }

    pub fn bucket_dir(&self, name: &str) -> PathBuf {
        self.buckets_dir().join(name)
    }

    /// Returns the directory containing manifest JSON files for a bucket (`bucket/` subdir if present, else bucket root).
    pub fn bucket_manifests_dir(&self, name: &str) -> PathBuf {
        let base = self.bucket_dir(name);
        let sub = base.join("bucket");
        if sub.is_dir() { sub } else { base }
    }

    pub fn shims_dir(&self, global: bool) -> PathBuf {
        self.base_dir(global).join("shims")
    }

    pub fn persist_dir(&self, global: bool) -> PathBuf {
        self.base_dir(global).join("persist")
    }

    pub fn modules_dir(&self, global: bool) -> PathBuf {
        self.base_dir(global).join("modules")
    }

    pub fn app_dir(&self, app: &str, global: bool) -> PathBuf {
        self.apps_dir(global).join(app)
    }

    pub fn app_current_dir(&self, app: &str, global: bool) -> PathBuf {
        self.app_dir(app, global).join("current")
    }

    pub fn app_version_dir(&self, app: &str, version: &str, global: bool) -> PathBuf {
        self.app_dir(app, global).join(version)
    }

    pub fn app_persist_dir(&self, app: &str, global: bool) -> PathBuf {
        self.persist_dir(global).join(app)
    }

    pub fn index_cache_path(&self) -> PathBuf {
        self.cache.join(".hayaku-index.bin")
    }

    pub fn locks_dir(&self) -> PathBuf {
        self.cache.join(".locks")
    }

    pub fn ensure_base_dirs(&self, global: bool) -> Result<()> {
        for dir in [
            self.apps_dir(global),
            self.shims_dir(global),
            self.persist_dir(global),
            self.buckets_dir(),
            self.cache.clone(),
            self.locks_dir(),
        ] {
            fs::create_dir_all(&dir).map_err(|e| HayakuError::io_path(&dir, e))?;
        }
        Ok(())
    }

    /// Return sorted list of installed bucket names (with `main` prioritized first, matching Scoop).
    pub fn list_bucket_names(&self) -> Vec<String> {
        let dir = self.buckets_dir();
        let Ok(rd) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort_by(|a, b| match (a == "main", b == "main") {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.cmp(b),
        });
        names
    }
}

fn resolve_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SCOOP_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("scoop").join("config.json");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("scoop")
        .join("config.json")
}

fn load_config(path: &Path) -> Result<ScoopConfig> {
    if !path.is_file() {
        return Ok(ScoopConfig::default());
    }
    let raw = fs::read_to_string(path).map_err(|e| HayakuError::io_path(path, e))?;
    let clean = crate::core::fs_ops::strip_utf8_bom_str(&raw);
    if clean.trim().is_empty() {
        return Ok(ScoopConfig::default());
    }
    serde_json::from_str(clean).map_err(|e| HayakuError::Json {
        context: path.display().to_string(),
        source: e,
    })
}
