use serde::Serialize;
use std::io::{self, BufWriter, Write};
use tokio::process::Command;

use crate::cli::{BucketAction, BucketArgs};
use crate::config::ScoopPaths;
use crate::config::known_buckets::{KNOWN_BUCKETS, lookup_known_bucket};
use crate::core::fs_ops::atomic_remove_dir_parallel;
use crate::error::{HayakuError, Result};
use crate::index::{load_or_build_index, refresh_index};
use crate::ui;

#[derive(Debug, Serialize)]
struct BucketListEntry {
    name: String,
    source: String,
    updated: String,
    manifests: usize,
}

pub async fn run(paths: &ScoopPaths, args: BucketArgs) -> Result<()> {
    match args.action {
        BucketAction::List { json } => run_list(paths, json).await,
        BucketAction::Known => run_known(),
        BucketAction::Add { name, repo, full } => {
            run_add(paths, &name, repo.as_deref(), full).await
        }
        BucketAction::Rm { name } => run_rm(paths, &name).await,
    }
}

async fn run_list(paths: &ScoopPaths, json: bool) -> Result<()> {
    let paths_clone = paths.clone();
    let entries: Vec<BucketListEntry> = tokio::task::spawn_blocking(move || {
        let index_buf = load_or_build_index(&paths_clone, false);
        let Some(archived) = index_buf.as_archived() else {
            return Vec::new();
        };
        archived
            .buckets
            .iter()
            .map(|b| {
                let updated = ui::format_local_timestamp(
                    b.last_updated_unix.as_ref().map(|ts| ts.to_native()),
                );
                BucketListEntry {
                    name: b.name.as_str().to_string(),
                    source: b
                        .remote_url
                        .as_ref()
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_default(),
                    updated,
                    manifests: b.apps.len(),
                }
            })
            .collect()
    })
    .await
    .map_err(|e| HayakuError::Other(e.to_string()))?;

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if json {
        serde_json::to_writer_pretty(&mut out, &entries).map_err(|e| HayakuError::Json {
            context: "bucket list".into(),
            source: e,
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    if entries.is_empty() {
        writeln!(
            out,
            "No buckets installed. Use `hk bucket add main` to add one."
        )?;
        out.flush()?;
        return Ok(());
    }

    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|b| {
            vec![
                ui::style_cyan(&b.name),
                b.source.clone(),
                ui::style_dim(&b.updated),
                b.manifests.to_string(),
            ]
        })
        .collect();

    ui::write_table(&mut out, &["Name", "Source", "Updated", "Manifests"], &rows)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn run_known() -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let rows: Vec<Vec<String>> = KNOWN_BUCKETS
        .iter()
        .map(|(name, url)| vec![ui::style_cyan(name), (*url).to_string()])
        .collect();
    ui::write_table(&mut out, &["Bucket", "Repository"], &rows)?;
    out.flush()?;
    Ok(())
}

async fn run_add(paths: &ScoopPaths, name: &str, repo: Option<&str>, full: bool) -> Result<()> {
    let name = crate::core::fs_ops::validate_path_segment(name, "bucket name")?;
    let url = match repo {
        Some(r) => {
            let trimmed = r.trim();
            let lower = trimmed.to_ascii_lowercase();
            if trimmed.is_empty()
                || trimmed.starts_with('-')
                || lower.starts_with("ext::")
                || lower.starts_with("fd::")
                || trimmed.chars().any(|c| c.is_control())
            {
                return Err(HayakuError::Git {
                    repo: r.to_string(),
                    message: "invalid git repository URL (disallowed protocol or characters)"
                        .into(),
                });
            }
            trimmed.to_string()
        }
        None => lookup_known_bucket(name)
            .ok_or_else(|| HayakuError::UnknownBucket(name.to_string()))?
            .to_string(),
    };

    let dest = paths.bucket_dir(name);
    if dest.exists() {
        return Err(HayakuError::BucketAlreadyExists(name.to_string()));
    }

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| HayakuError::io_path(parent, e))?;
    }

    let mp = ui::create_multi_progress(false);
    let sp = ui::make_spinner(&mp, name, &format!("cloning {url}..."));

    let mut cmd = Command::new("git");
    cmd.args(["-c", "protocol.ext.allow=never", "clone", "--quiet"]);
    if !full {
        cmd.arg("--depth=1");
    }
    cmd.arg("--")
        .arg(&url)
        .arg(&dest)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");

    let output = cmd.output().await.map_err(|e| HayakuError::Git {
        repo: url.clone(),
        message: format!("failed to launch git: {e}"),
    })?;

    if !output.status.success() {
        sp.finish_and_clear();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(HayakuError::Git {
            repo: url,
            message: stderr,
        });
    }

    sp.set_message("indexing manifests...");
    let paths_clone = paths.clone();
    tokio::task::spawn_blocking(move || refresh_index(&paths_clone))
        .await
        .ok();
    sp.finish_and_clear();

    println!(
        "{}",
        ui::style_green(&format!("The {name} bucket was added successfully."))
    );
    Ok(())
}

async fn run_rm(paths: &ScoopPaths, name: &str) -> Result<()> {
    let name = crate::core::fs_ops::validate_path_segment(name, "bucket name")?;
    let dest = paths.bucket_dir(name);
    if !dest.exists() {
        return Err(HayakuError::BucketNotFound(name.to_string()));
    }

    let dest_clone = dest.clone();
    let paths_clone = paths.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        atomic_remove_dir_parallel(&dest_clone)?;
        refresh_index(&paths_clone);
        Ok(())
    })
    .await
    .map_err(|e| HayakuError::Other(e.to_string()))??;

    println!(
        "{}",
        ui::style_green(&format!("The {name} bucket was removed successfully."))
    );
    Ok(())
}
