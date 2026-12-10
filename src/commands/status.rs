use rayon::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, Write};

use crate::cli::StatusArgs;
use crate::config::ScoopPaths;
use crate::core::state::{InstalledApp, list_installed_apps};
use crate::error::Result;
use crate::index::load_or_build_index;
use crate::manifest::partial::VersionOnlyManifest;
use crate::manifest::spec::AppSpec;
use crate::ui;

#[derive(Debug, Clone, Serialize)]
pub struct AppStatusEntry {
    pub name: String,
    pub installed_version: String,
    pub latest_version: Option<String>,
    pub bucket: Option<String>,
    pub global: bool,
    pub held: bool,
    pub failed: bool,
    pub outdated: bool,
    pub missing_dependencies: Vec<String>,
    pub info: String,
}

/// Compute status for all installed apps in parallel using the zero-copy bucket index.
pub fn compute_status(paths: &ScoopPaths) -> Vec<AppStatusEntry> {
    let installed = list_installed_apps(paths);
    if installed.is_empty() {
        return Vec::new();
    }

    let index_buf = load_or_build_index(paths, false);
    let installed_names: HashSet<String> = installed
        .iter()
        .map(|a| a.name.to_ascii_lowercase())
        .collect();

    // Build fast lookup map: (bucket, app_name) -> latest_version, plus fallback app_name -> (bucket, latest_version)
    let mut by_bucket: HashMap<(&str, &str), &str> = HashMap::new();
    let mut any_bucket: HashMap<&str, (&str, &str)> = HashMap::new();

    if let Some(archived) = index_buf.as_archived() {
        for b in archived.buckets.iter() {
            let bname = b.name.as_str();
            for a in b.apps.iter() {
                let aname = a.name.as_str();
                let ver = a.version.as_str();
                by_bucket.insert((bname, aname), ver);
                any_bucket.entry(aname).or_insert((bname, ver));
            }
        }
    }

    let mut entries: Vec<AppStatusEntry> = installed
        .par_iter()
        .map(|app| check_single_app(app, &installed_names, &by_bucket, &any_bucket))
        .collect();

    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    entries
}

fn check_single_app(
    app: &InstalledApp,
    installed_names: &HashSet<String>,
    by_bucket: &HashMap<(&str, &str), &str>,
    any_bucket: &HashMap<&str, (&str, &str)>,
) -> AppStatusEntry {
    let (resolved_bucket, latest_version) = match app.bucket.as_deref() {
        Some(b) => {
            if let Some(&v) = by_bucket.get(&(b, app.name.as_str())) {
                (Some(b.to_string()), Some(v.to_string()))
            } else if let Some(&(fb_b, v)) = any_bucket.get(app.name.as_str()) {
                (Some(fb_b.to_string()), Some(v.to_string()))
            } else {
                (Some(b.to_string()), None)
            }
        }
        None => match any_bucket.get(app.name.as_str()) {
            Some(&(b, v)) => (Some(b.to_string()), Some(v.to_string())),
            None => (None, None),
        },
    };

    let missing_dependencies = find_missing_deps(app, installed_names);

    let outdated = match &latest_version {
        Some(latest) => latest != &app.version && !latest.is_empty(),
        None => false,
    };

    let mut info_parts = Vec::new();
    if app.failed {
        info_parts.push("Install failed".to_string());
    }
    if app.held {
        info_parts.push("Held package".to_string());
    }
    if app.global {
        info_parts.push("Global".to_string());
    }
    if latest_version.is_none() && app.bucket.is_some() {
        info_parts.push("Manifest removed".to_string());
    }

    AppStatusEntry {
        name: app.name.clone(),
        installed_version: app.version.clone(),
        latest_version,
        bucket: resolved_bucket,
        global: app.global,
        held: app.held,
        failed: app.failed,
        outdated,
        missing_dependencies,
        info: info_parts.join(", "),
    }
}

fn find_missing_deps(app: &InstalledApp, installed_names: &HashSet<String>) -> Vec<String> {
    let manifest_path = crate::core::state::resolve_manifest_json(&app.current_dir);
    let Ok(bytes) = std::fs::read(&manifest_path) else {
        return Vec::new();
    };
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let Ok(m) = serde_json::from_slice::<VersionOnlyManifest>(slice) else {
        return Vec::new();
    };
    let Some(deps) = m.depends else {
        return Vec::new();
    };
    deps.into_vec()
        .into_iter()
        .filter_map(|d| {
            let parsed = AppSpec::parse(&d).ok()?;
            if !installed_names.contains(&parsed.name.to_ascii_lowercase()) {
                Some(parsed.name)
            } else {
                None
            }
        })
        .collect()
}

pub async fn run(paths: &ScoopPaths, args: StatusArgs) -> Result<()> {
    let _local = args.local;
    let paths_clone = paths.clone();

    let entries = tokio::task::spawn_blocking(move || compute_status(&paths_clone))
        .await
        .map_err(|e| crate::error::HayakuError::Other(e.to_string()))?;

    let issues: Vec<AppStatusEntry> = entries
        .into_iter()
        .filter(|e| e.outdated || e.failed || !e.missing_dependencies.is_empty() || e.held)
        .collect();

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if args.json {
        serde_json::to_writer_pretty(&mut out, &issues).map_err(|e| {
            crate::error::HayakuError::Json {
                context: "status output".into(),
                source: e,
            }
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    if issues.is_empty() {
        writeln!(out, "{}", ui::style_green("Everything is ok!"))?;
        out.flush()?;
        return Ok(());
    }

    let rows: Vec<Vec<String>> = issues
        .iter()
        .map(|e| {
            let name = if e.failed {
                ui::style_red(&e.name)
            } else if e.outdated {
                ui::style_yellow(&e.name)
            } else {
                ui::style_green(&e.name)
            };
            let latest = e.latest_version.as_deref().unwrap_or("-");
            let latest_styled = if e.outdated {
                ui::style_green(latest)
            } else {
                latest.to_string()
            };
            vec![
                name,
                e.installed_version.clone(),
                latest_styled,
                e.missing_dependencies.join(" | "),
                e.info.clone(),
            ]
        })
        .collect();

    ui::write_table(
        &mut out,
        &[
            "Name",
            "Installed Version",
            "Latest Version",
            "Missing Dependencies",
            "Info",
        ],
        &rows,
    )?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}
