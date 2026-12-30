use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};
use crate::manifest::partial::VersionOnlyManifest;
use crate::platform;

/// Matches original Scoop's `install.json` schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<bool>,
}

/// Snapshot of an installed app's metadata.
#[derive(Debug, Clone, Serialize)]
pub struct InstalledApp {
    pub name: String,
    pub version: String,
    pub source: String,
    pub bucket: Option<String>,
    pub architecture: String,
    pub global: bool,
    pub held: bool,
    pub failed: bool,
    pub updated_unix: Option<i64>,
    pub current_dir: PathBuf,
}

impl InstalledApp {
    pub fn info_tags(&self) -> String {
        let mut tags = Vec::new();
        if self.global {
            tags.push("Global");
        }
        if self.held {
            tags.push("Held package");
        }
        if self.failed {
            tags.push("Install failed");
        }
        tags.join(", ")
    }
}

/// Scan all installed apps (user + global) in parallel using Rayon.
pub fn list_installed_apps(paths: &ScoopPaths) -> Vec<InstalledApp> {
    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();

    for global in [false, true] {
        let apps_dir = paths.apps_dir(global);
        // Avoid double-scanning if global_root == root
        if global && paths.apps_dir(true) == paths.apps_dir(false) {
            continue;
        }
        if let Ok(rd) = fs::read_dir(&apps_dir) {
            for e in rd.filter_map(|r| r.ok()) {
                let path = e.path();
                if path.is_dir()
                    && let Some(name) = e.file_name().to_str()
                    && !name.starts_with('.')
                {
                    entries.push((name.to_string(), path, global));
                }
            }
        }
    }

    let mut apps: Vec<InstalledApp> = if crate::core::fs_ops::is_hdd_mode() {
        entries
            .into_iter()
            .filter_map(|(name, app_dir, global)| inspect_app_dir(&name, &app_dir, global))
            .collect()
    } else {
        entries
            .into_par_iter()
            .filter_map(|(name, app_dir, global)| inspect_app_dir(&name, &app_dir, global))
            .collect()
    };

    apps.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.global.cmp(&b.global)));
    apps
}

/// Read metadata for a single installed app.
pub fn read_installed_app(paths: &ScoopPaths, name: &str, global: bool) -> Option<InstalledApp> {
    let app_dir = paths.app_dir(name, global);
    if !app_dir.is_dir() {
        return None;
    }
    inspect_app_dir(name, &app_dir, global)
}

/// Find an installed app in user scope first, then global scope.
pub fn find_installed_app(paths: &ScoopPaths, name: &str) -> Option<InstalledApp> {
    read_installed_app(paths, name, false).or_else(|| read_installed_app(paths, name, true))
}

fn inspect_app_dir(name: &str, app_dir: &Path, global: bool) -> Option<InstalledApp> {
    let current = app_dir.join("current");
    let (active_dir, version, failed) = if current.exists() {
        let resolved_ver = platform::read_link_target(&current).ok().and_then(|t| {
            t.file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        });
        let ver = resolved_ver
            .or_else(|| read_manifest_version(&resolve_manifest_json(&current)))
            .unwrap_or_else(|| "unknown".to_string());
        (current.clone(), ver, false)
    } else {
        // Fallback: check if any version folder exists (indicates incomplete/failed install)
        let fallback_ver = fs::read_dir(app_dir)
            .ok()?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .find(|n| n != "current" && !n.starts_with('.'));
        let ver = fallback_ver?;
        (app_dir.join(&ver), ver, true)
    };

    let install_json_path = resolve_install_json(&active_dir);
    let info: InstallInfo = fs::read_to_string(&install_json_path)
        .ok()
        .and_then(|s| serde_json::from_str(crate::core::fs_ops::strip_utf8_bom_str(&s)).ok())
        .unwrap_or_default();

    let updated_unix = fs::metadata(&active_dir)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);

    let source = info
        .bucket
        .clone()
        .or_else(|| info.url.clone())
        .unwrap_or_else(|| "<unknown>".to_string());

    Some(InstalledApp {
        name: name.to_string(),
        version,
        source,
        bucket: info.bucket,
        architecture: info
            .architecture
            .unwrap_or_else(|| platform::default_arch().to_string()),
        global,
        held: info.hold.unwrap_or(false),
        failed,
        updated_unix,
        current_dir: active_dir,
    })
}

fn read_manifest_version(manifest_path: &Path) -> Option<String> {
    let bytes = fs::read(manifest_path).ok()?;
    let slice = crate::core::fs_ops::strip_utf8_bom_bytes(&bytes);
    let parsed: VersionOnlyManifest = serde_json::from_slice(slice).ok()?;
    (!parsed.version.is_empty()).then_some(parsed.version)
}

/// Read declared `depends` list from an installed app's manifest (supports both `scoop-manifest.json` and `manifest.json`).
pub fn read_app_depends(current_dir: &Path) -> Vec<String> {
    let manifest_path = resolve_manifest_json(current_dir);
    let Ok(bytes) = fs::read(&manifest_path) else {
        return Vec::new();
    };
    let slice = crate::core::fs_ops::strip_utf8_bom_bytes(&bytes);
    let Ok(parsed) = serde_json::from_slice::<VersionOnlyManifest>(slice) else {
        return Vec::new();
    };
    parsed.depends.map(|d| d.into_vec()).unwrap_or_default()
}

pub fn write_install_info(dir: &Path, info: &InstallInfo) -> Result<()> {
    let target = dir.join("scoop-install.json");
    let tmp = dir.join("scoop-install.json.tmp");
    let content = serde_json::to_string_pretty(info).map_err(|e| HayakuError::Json {
        context: target.display().to_string(),
        source: e,
    })?;
    fs::write(&tmp, content).map_err(|e| HayakuError::io_path(&tmp, e))?;
    fs::rename(&tmp, &target).map_err(|e| HayakuError::io_path(&target, e))?;
    Ok(())
}

/// Atomically toggle `hold` in an app's install metadata (`scoop-install.json` or `install.json`),
/// preserving all existing fields and keeping both metadata filenames in sync if both exist.
pub fn set_app_hold(current_dir: &Path, hold: bool) -> Result<()> {
    let target = resolve_install_json(current_dir);
    let mut obj = if target.is_file() {
        let raw = fs::read_to_string(&target).map_err(|e| HayakuError::io_path(&target, e))?;
        match serde_json::from_str::<serde_json::Value>(crate::core::fs_ops::strip_utf8_bom_str(
            &raw,
        )) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    } else {
        serde_json::Map::new()
    };

    if hold {
        obj.insert("hold".to_string(), serde_json::Value::Bool(true));
    } else {
        obj.remove("hold");
    }

    let content = serde_json::to_string_pretty(&serde_json::Value::Object(obj)).map_err(|e| {
        HayakuError::Json {
            context: target.display().to_string(),
            source: e,
        }
    })?;

    let tmp = target.with_extension("json.tmp");
    fs::write(&tmp, &content).map_err(|e| HayakuError::io_path(&tmp, e))?;
    fs::rename(&tmp, &target).map_err(|e| HayakuError::io_path(&target, e))?;

    // If both `scoop-install.json` and `install.json` coexist, keep the sibling in sync
    let sibling = if target
        .file_name()
        .is_some_and(|n| n == "scoop-install.json")
    {
        current_dir.join("install.json")
    } else {
        current_dir.join("scoop-install.json")
    };
    if sibling.is_file() {
        let sib_tmp = sibling.with_extension("json.tmp");
        let _ = fs::write(&sib_tmp, &content).and_then(|_| fs::rename(&sib_tmp, &sibling));
    }
    Ok(())
}

/// List all version directories installed under `apps/<app>` (excluding `current` and hidden temp dirs).
pub fn list_app_versions(app_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(app_dir) else {
        return Vec::new();
    };
    let mut versions: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s != "current" && !s.starts_with('.') && !s.contains(".removing.") && e.path().is_dir()
        })
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    versions.sort_by(|a, b| compare_versions_natural(a, b));
    versions
}

/// Compare version strings naturally by numeric/text segments (`"9.0"` < `"10.0"` < `"10.2.1"`),
/// falling back to lexicographical tie-breaking for deterministic ordering.
fn compare_versions_natural(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ai = a.as_bytes();
    let mut bi = b.as_bytes();
    while !ai.is_empty() && !bi.is_empty() {
        let a_digit = ai[0].is_ascii_digit();
        let b_digit = bi[0].is_ascii_digit();
        if a_digit && b_digit {
            let a_len = ai.iter().take_while(|c| c.is_ascii_digit()).count();
            let b_len = bi.iter().take_while(|c| c.is_ascii_digit()).count();
            let a_num = &ai[..a_len];
            let b_num = &bi[..b_len];
            let a_trim = &a_num[a_num.iter().take_while(|&&c| c == b'0').count()..];
            let b_trim = &b_num[b_num.iter().take_while(|&&c| c == b'0').count()..];
            let ord = a_trim
                .len()
                .cmp(&b_trim.len())
                .then_with(|| a_trim.cmp(b_trim));
            if ord != Ordering::Equal {
                return ord;
            }
            ai = &ai[a_len..];
            bi = &bi[b_len..];
        } else {
            let ord = ai[0].to_ascii_lowercase().cmp(&bi[0].to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            ai = &ai[1..];
            bi = &bi[1..];
        }
    }
    ai.len().cmp(&bi.len()).then_with(|| a.cmp(b))
}

pub fn resolve_install_json(dir: &Path) -> PathBuf {
    let prefixed = dir.join("scoop-install.json");
    if prefixed.is_file() {
        prefixed
    } else {
        dir.join("install.json")
    }
}

pub fn resolve_manifest_json(dir: &Path) -> PathBuf {
    let prefixed = dir.join("scoop-manifest.json");
    if prefixed.is_file() {
        prefixed
    } else {
        dir.join("manifest.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare_versions_natural() {
        let mut versions = vec![
            "10.10.0".to_string(),
            "9.0".to_string(),
            "10.2.1".to_string(),
            "10.0".to_string(),
            "2.0.0".to_string(),
            "10.2.0-beta.2".to_string(),
            "10.2.0-beta.10".to_string(),
        ];
        versions.sort_by(|a, b| compare_versions_natural(a, b));
        assert_eq!(
            versions,
            vec![
                "2.0.0",
                "9.0",
                "10.0",
                "10.2.0-beta.2",
                "10.2.0-beta.10",
                "10.2.1",
                "10.10.0",
            ]
        );
    }
}
