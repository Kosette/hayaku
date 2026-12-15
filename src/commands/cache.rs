use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

use crate::cli::{CacheAction, CacheArgs};
use crate::config::ScoopPaths;
use crate::core::fs_ops::{cleanup_stale_temp_entries, validate_path_segment};
use crate::core::lock::AppLock;
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::ui;

#[derive(Debug, Clone, Serialize)]
struct CacheEntry {
    name: String,
    version: String,
    size_bytes: u64,
    file: String,
    #[serde(skip)]
    path: PathBuf,
}

pub async fn run(paths: &ScoopPaths, args: CacheArgs) -> Result<()> {
    match args.action {
        CacheAction::Show { apps, json } => run_show(paths, &apps, json).await,
        CacheAction::Rm { apps, all } => run_rm(paths, &apps, all).await,
    }
}

async fn run_show(paths: &ScoopPaths, apps: &[String], json: bool) -> Result<()> {
    let paths_c = paths.clone();
    let filter = normalize_app_filter(apps, false)?;
    let entries =
        tokio::task::spawn_blocking(move || scan_cache_entries(&paths_c, filter.as_deref()))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?;

    let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if json {
        #[derive(Serialize)]
        struct CacheReport<'a> {
            total_files: usize,
            total_bytes: u64,
            entries: &'a [CacheEntry],
        }
        let report = CacheReport {
            total_files: entries.len(),
            total_bytes,
            entries: &entries,
        };
        serde_json::to_writer_pretty(&mut out, &report).map_err(|e| HayakuError::Json {
            context: "cache show".into(),
            source: e,
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    if entries.is_empty() {
        writeln!(out, "No cached downloads found.")?;
        out.flush()?;
        return Ok(());
    }

    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|e| {
            vec![
                ui::style_green(&e.name),
                e.version.clone(),
                ui::format_bytes(e.size_bytes),
                ui::style_dim(&e.file),
            ]
        })
        .collect();
    ui::write_table(&mut out, &["Name", "Version", "Length", "File"], &rows)?;
    writeln!(
        out,
        "\nTotal: {} file(s), {}",
        entries.len(),
        ui::style_bold(&ui::format_bytes(total_bytes))
    )?;
    out.flush()?;
    Ok(())
}

async fn run_rm(paths: &ScoopPaths, apps: &[String], all: bool) -> Result<()> {
    let remove_all = all || apps.iter().any(|a| a == "*");
    if !remove_all && apps.is_empty() {
        return Err(HayakuError::Other(
            "specify app name(s), `*`, or `--all` to remove cached downloads".into(),
        ));
    }

    let filter = normalize_app_filter(apps, remove_all)?;
    let paths_c = paths.clone();
    let (removed_files, freed_bytes) =
        tokio::task::spawn_blocking(move || remove_cache_for_apps(&paths_c, filter.as_deref()))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;

    if removed_files == 0 {
        println!("No matching cached downloads to remove.");
    } else {
        println!(
            "{}",
            ui::style_green(&format!(
                "Deleted {removed_files} cached file(s), freed {}.",
                ui::format_bytes(freed_bytes)
            ))
        );
    }
    Ok(())
}

/// Remove cached download files matching `apps` (or all cached files when `apps` is `None`).
/// Preserves hayaku's binary index cache (`.hayaku-index.bin`), `.locks/`, and any non-Scoop files.
/// Acquires per-app `AppLock` before deleting so active installs/updates are never raced.
pub(crate) fn remove_cache_for_apps(
    paths: &ScoopPaths,
    apps: Option<&[String]>,
) -> Result<(usize, u64)> {
    let entries = scan_cache_entries(paths, apps);
    let mut by_app: BTreeMap<String, Vec<CacheEntry>> = BTreeMap::new();
    for entry in entries {
        by_app
            .entry(entry.name.to_ascii_lowercase())
            .or_default()
            .push(entry);
    }

    let mut removed = 0usize;
    let mut freed = 0u64;

    for (app_key, app_entries) in by_app {
        if validate_path_segment(&app_key, "cache app name").is_err() {
            continue;
        }
        let Ok(_lock) = AppLock::try_acquire(paths, &app_key) else {
            eprintln!(
                "{}",
                ui::style_yellow(&format!(
                    "WARN  Skipping cached files for locked app '{app_key}'."
                ))
            );
            continue;
        };

        for entry in app_entries {
            match fs::remove_file(&entry.path) {
                Ok(()) => {
                    removed += 1;
                    freed = freed.saturating_add(entry.size_bytes);
                }
                Err(e) => {
                    eprintln!(
                        "{}",
                        ui::style_yellow(&format!(
                            "WARN  Failed to remove cached file '{}': {e}",
                            entry.file
                        ))
                    );
                }
            }
        }
    }

    // Also sweep stale `.download.*` artifacts older than 1 hour when removing all cache
    if apps.is_none() {
        cleanup_stale_temp_entries(&paths.cache, Duration::from_secs(3600));
    }

    Ok((removed, freed))
}

fn normalize_app_filter(apps: &[String], all: bool) -> Result<Option<Vec<String>>> {
    let mut has_wildcard = all || apps.is_empty();
    let mut normalized = Vec::new();
    for raw in apps {
        if raw == "*" {
            has_wildcard = true;
            continue;
        }
        let spec = AppSpec::parse(raw)?;
        normalized.push(spec.name.to_ascii_lowercase());
    }
    if has_wildcard {
        Ok(None)
    } else {
        Ok(Some(normalized))
    }
}

fn scan_cache_entries(paths: &ScoopPaths, filter: Option<&[String]>) -> Vec<CacheEntry> {
    let Ok(rd) = fs::read_dir(&paths.cache) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in rd.filter_map(|e| e.ok()) {
        let path = item.path();
        let fname = item.file_name();
        let name_str = fname.to_string_lossy();
        // Skip hidden metadata (`.hayaku-index.bin`, `.locks`) and active `.download.*` temp files
        if name_str.starts_with('.') || name_str.contains(".download.") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        // Only recognize Scoop-format `<app>#<version>#<url>` cache files so unrelated files are never deleted
        let Some((app_name, version)) = parse_cache_filename(&name_str) else {
            continue;
        };
        if let Some(f) = filter {
            let lower = app_name.to_ascii_lowercase();
            if !f.iter().any(|wanted| wanted == &lower) {
                continue;
            }
        }
        entries.push(CacheEntry {
            name: app_name,
            version,
            size_bytes: meta.len(),
            file: name_str.into_owned(),
            path,
        });
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.version.cmp(&b.version)));
    entries
}

/// Parse a Scoop cache filename (`<app>#<version>#<encoded_url>`).
/// Returns `None` for arbitrary/non-Scoop files so `hk cache rm *` never touches user files.
fn parse_cache_filename(filename: &str) -> Option<(String, String)> {
    let (app, rest) = filename.split_once('#')?;
    let (ver, url_part) = rest.split_once('#')?;
    if app.is_empty() || ver.is_empty() || url_part.is_empty() {
        return None;
    }
    if validate_path_segment(app, "cache app name").is_err() {
        return None;
    }
    Some((app.to_string(), ver.to_string()))
}
