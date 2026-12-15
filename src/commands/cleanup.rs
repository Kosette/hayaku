use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::cli::CleanupArgs;
use crate::commands::cache::remove_cache_for_apps;
use crate::config::ScoopPaths;
use crate::core::fs_ops::{atomic_remove_dir_parallel, cleanup_stale_temp_entries};
use crate::core::lock::AppLock;
use crate::core::persist::unlink_persist_entries;
use crate::core::state::{
    InstalledApp, find_installed_app, list_app_versions, list_installed_apps, read_installed_app,
    resolve_manifest_json,
};
use crate::error::{HayakuError, Result};
use crate::manifest::Manifest;
use crate::manifest::spec::AppSpec;
use crate::platform;
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: CleanupArgs) -> Result<()> {
    let clean_all = args.all || args.apps.iter().any(|a| a == "*");
    if !clean_all && args.apps.is_empty() {
        return Err(HayakuError::Other(
            "specify app name(s), `*`, or `--all` to clean up old versions".into(),
        ));
    }

    let targets: Vec<InstalledApp> = if clean_all {
        let p = paths.clone();
        let global_only = args.global;
        tokio::task::spawn_blocking(move || {
            list_installed_apps(&p)
                .into_iter()
                .filter(|a| !global_only || a.global)
                .collect()
        })
        .await
        .map_err(|e| HayakuError::Other(e.to_string()))?
    } else {
        let mut list = Vec::new();
        for raw in &args.apps {
            let spec = AppSpec::parse(raw)?;
            let inst = if args.global {
                read_installed_app(paths, &spec.name, true)
            } else {
                find_installed_app(paths, &spec.name)
            };
            let Some(inst) = inst else {
                return Err(HayakuError::AppNotInstalled(spec.name));
            };
            list.push(inst);
        }
        list
    };

    let paths_c = paths.clone();
    let clear_cache = args.cache;
    let (removed_versions, freed_app_bytes, cleaned_names) =
        tokio::task::spawn_blocking(move || -> Result<(usize, u64, Vec<String>)> {
            let mut total_versions = 0usize;
            let mut total_bytes = 0u64;
            let mut cleaned_names = Vec::new();

            for app in targets {
                // Skip failed installs where `current` is absent so we never delete the only version
                if app.failed {
                    continue;
                }
                let Ok(_lock) = AppLock::try_acquire(&paths_c, &app.name) else {
                    eprintln!(
                        "{}",
                        ui::style_yellow(&format!("WARN  Skipping locked app '{}'.", app.name))
                    );
                    continue;
                };

                let app_dir = paths_c.app_dir(&app.name, app.global);
                cleanup_stale_temp_entries(&app_dir, Duration::from_secs(3600));

                let old_versions: Vec<String> = list_app_versions(&app_dir)
                    .into_iter()
                    .filter(|v| v != &app.version)
                    .collect();

                if old_versions.is_empty() {
                    continue;
                }

                let mut app_removed = Vec::new();
                for ver in old_versions {
                    let vdir = app_dir.join(&ver);
                    let mpath = resolve_manifest_json(&vdir);
                    if let Ok(m) = Manifest::from_file(&mpath) {
                        let resolved = m.resolve_for_arch(&app.architecture);
                        let _ = unlink_persist_entries(&vdir, &resolved.persist);
                    }
                    let size = dir_size_no_follow(&vdir);
                    atomic_remove_dir_parallel(&vdir)?;
                    total_versions += 1;
                    total_bytes = total_bytes.saturating_add(size);
                    app_removed.push(ver);
                }

                if !app_removed.is_empty() {
                    println!(
                        "Removing {}: {}",
                        ui::style_cyan(&app.name),
                        app_removed.join(" ")
                    );
                    cleaned_names.push(app.name.to_ascii_lowercase());
                }
            }

            Ok((total_versions, total_bytes, cleaned_names))
        })
        .await
        .map_err(|e| HayakuError::Other(e.to_string()))??;

    let mut freed_cache_bytes = 0u64;
    let mut removed_cache_files = 0usize;
    if clear_cache {
        let paths_c = paths.clone();
        let cache_filter = if clean_all { None } else { Some(cleaned_names) };
        if cache_filter.as_ref().is_none_or(|f| !f.is_empty()) {
            let (n, bytes) = tokio::task::spawn_blocking(move || {
                remove_cache_for_apps(&paths_c, cache_filter.as_deref())
            })
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;
            removed_cache_files = n;
            freed_cache_bytes = bytes;
        }
    }

    if removed_versions == 0 && removed_cache_files == 0 {
        println!("{}", ui::style_green("Everything is shiny now!"));
    } else {
        let total_freed = freed_app_bytes.saturating_add(freed_cache_bytes);
        println!(
            "{}",
            ui::style_green(&format!(
                "Cleaned up {removed_versions} old version(s) and {removed_cache_files} cached file(s), freed {}.",
                ui::format_bytes(total_freed)
            ))
        );
    }

    Ok(())
}

/// Compute total file bytes under `path` without ever following symlinks or NTFS junctions.
fn dir_size_no_follow(path: &Path) -> u64 {
    if platform::is_link(path) {
        return 0;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.filter_map(|e| e.ok()) {
        total = total.saturating_add(dir_size_no_follow(&entry.path()));
    }
    total
}
