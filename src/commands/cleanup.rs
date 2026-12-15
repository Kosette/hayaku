use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::cli::CleanupArgs;
use crate::commands::cache::remove_cache_for_apps;
use crate::config::ScoopPaths;
use crate::core::fs_ops::{
    atomic_remove_dir_parallel, cleanup_stale_temp_entries, validate_path_segment,
};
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
        let mut seen = HashSet::new();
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
            if seen.insert((inst.name.to_ascii_lowercase(), inst.global)) {
                list.push(inst);
            }
        }
        list
    };

    let paths_c = paths.clone();
    let clear_cache = args.cache;
    let (removed_versions, freed_app_bytes, cache_target_names, first_err) =
        tokio::task::spawn_blocking(move || -> (usize, u64, Vec<String>, Option<HayakuError>) {
            let mut total_versions = 0usize;
            let mut total_bytes = 0u64;
            let mut cache_target_names = Vec::new();
            let mut first_err: Option<HayakuError> = None;

            for app in targets {
                let Ok(_lock) = AppLock::try_acquire(&paths_c, &app.name) else {
                    eprintln!(
                        "{}",
                        ui::style_yellow(&format!("WARN  Skipping locked app '{}'.", app.name))
                    );
                    continue;
                };

                // Record non-locked targets for `-k` cache cleanup even if no old versions exist.
                cache_target_names.push(app.name.to_ascii_lowercase());

                // Skip failed installs where `current` is absent so we never delete the only version.
                if app.failed {
                    continue;
                }

                let app_dir = paths_c.app_dir(&app.name, app.global);
                cleanup_stale_temp_entries(&app_dir, Duration::from_secs(3600));

                // Defensively resolve and verify the active version directory before deleting anything.
                let Some(active_ver) = resolve_active_version(&app_dir, &app.version) else {
                    eprintln!(
                        "{}",
                        ui::style_yellow(&format!(
                            "WARN  Skipping '{}': unable to verify active version directory.",
                            app.name
                        ))
                    );
                    continue;
                };

                let old_versions: Vec<String> = list_app_versions(&app_dir)
                    .into_iter()
                    .filter(|v| {
                        validate_path_segment(v, "version").is_ok()
                            && !v.eq_ignore_ascii_case("current")
                            && !v.eq_ignore_ascii_case(&active_ver)
                    })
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
                    match atomic_remove_dir_parallel(&vdir) {
                        Ok(()) => {
                            total_versions += 1;
                            total_bytes = total_bytes.saturating_add(size);
                            app_removed.push(ver);
                        }
                        Err(e) => {
                            eprintln!(
                                "{}",
                                ui::style_yellow(&format!(
                                    "WARN  Failed to remove {} {}: {e}",
                                    app.name, ver
                                ))
                            );
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }

                if !app_removed.is_empty() {
                    println!(
                        "Removing {}: {}",
                        ui::style_cyan(&app.name),
                        app_removed.join(" ")
                    );
                }
            }

            (total_versions, total_bytes, cache_target_names, first_err)
        })
        .await
        .map_err(|e| HayakuError::Other(e.to_string()))?;

    let mut freed_cache_bytes = 0u64;
    let mut removed_cache_files = 0usize;
    if clear_cache {
        let paths_c = paths.clone();
        let cache_filter = if clean_all {
            None
        } else {
            Some(cache_target_names)
        };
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

    if removed_versions == 0 && removed_cache_files == 0 && first_err.is_none() {
        println!("{}", ui::style_green("Everything is shiny now!"));
    } else if removed_versions > 0 || removed_cache_files > 0 {
        let total_freed = freed_app_bytes.saturating_add(freed_cache_bytes);
        println!(
            "{}",
            ui::style_green(&format!(
                "Cleaned up {removed_versions} old version(s) and {removed_cache_files} cached file(s), freed {}.",
                ui::format_bytes(total_freed)
            ))
        );
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Resolve and verify the active version directory name for `app_dir`.
/// Returns `None` if `current` is broken or does not resolve to an existing version directory,
/// ensuring cleanup never accidentally removes an active installation.
fn resolve_active_version(app_dir: &Path, reported_version: &str) -> Option<String> {
    let current_dir = app_dir.join("current");
    if platform::is_link(&current_dir) {
        let target = platform::read_link_target(&current_dir).ok()?;
        let seg = target.file_name()?.to_str()?;
        validate_path_segment(seg, "version").ok()?;
        if seg.eq_ignore_ascii_case("current") {
            return None;
        }
        if app_dir.join(seg).is_dir() {
            return Some(seg.to_string());
        }
        return None;
    }

    if reported_version != "unknown"
        && !reported_version.eq_ignore_ascii_case("current")
        && validate_path_segment(reported_version, "version").is_ok()
        && app_dir.join(reported_version).is_dir()
    {
        return Some(reported_version.to_string());
    }
    None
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
