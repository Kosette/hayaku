use futures_util::stream::{self, StreamExt};
use indicatif::MultiProgress;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::cli::UpdateArgs;
use crate::commands::install::{PipelineOptions, execute_plan};
use crate::commands::status::compute_status;
use crate::config::ScoopPaths;
use crate::core::dag::build_install_plan;
use crate::core::state::{find_installed_app, read_installed_app};
use crate::error::{HayakuError, Result};
use crate::index::refresh_index;
use crate::manifest::spec::AppSpec;
use crate::platform;
use crate::ui;

#[derive(Debug)]
struct BucketSyncOutcome {
    name: String,
    changed: bool,
    err: Option<String>,
}

pub async fn run(paths: &ScoopPaths, args: UpdateArgs, cancel: CancellationToken) -> Result<()> {
    // Phase 1: Concurrent bucket git updates (unless --no-buckets)
    let failed_buckets = if !args.no_buckets {
        update_all_buckets_concurrent(paths, args.quiet, cancel.clone()).await?
    } else {
        Vec::new()
    };

    let update_all = args.all || args.apps.iter().any(|a| a == "*");

    // `hk update` with no app args updates buckets only (matching `scoop update`)
    if !update_all && args.apps.is_empty() {
        if !failed_buckets.is_empty() {
            return Err(HayakuError::Git {
                repo: failed_buckets.join(", "),
                message: format!("{} bucket(s) failed to update", failed_buckets.len()),
            });
        }
        return Ok(());
    }

    // Phase 2: Determine outdated apps to upgrade
    let target_specs: Vec<(AppSpec, bool, String)> = if update_all {
        let paths_c = paths.clone();
        let statuses = tokio::task::spawn_blocking(move || compute_status(&paths_c))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?;

        let mut list = Vec::new();
        for st in statuses {
            if args.global && !st.global {
                continue;
            }
            if st.held && !args.force {
                if !args.quiet {
                    println!(
                        "{}",
                        ui::style_yellow(&format!("Skipping held package '{}'.", st.name))
                    );
                }
                continue;
            }
            if st.outdated || (args.force && st.latest_version.is_some()) {
                let spec_str = match &st.bucket {
                    Some(b) => format!("{b}/{}", st.name),
                    None => st.name.clone(),
                };
                let installed = read_installed_app(paths, &st.name, st.global);
                let arch = installed
                    .map(|i| i.architecture)
                    .unwrap_or_else(|| platform::default_arch().to_string());
                list.push((AppSpec::parse(&spec_str)?, st.global, arch));
            }
        }
        list
    } else {
        let paths_c = paths.clone();
        let statuses = tokio::task::spawn_blocking(move || compute_status(&paths_c))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?;

        let mut list = Vec::new();
        for raw in &args.apps {
            let parsed = AppSpec::parse(raw)?;
            let inst = if args.global {
                read_installed_app(paths, &parsed.name, true)
            } else {
                find_installed_app(paths, &parsed.name)
            };
            let Some(inst) = inst else {
                return Err(HayakuError::AppNotInstalled(parsed.name));
            };
            if inst.held && !args.force {
                if !args.quiet {
                    println!(
                        "{}",
                        ui::style_yellow(&format!("Skipping held package '{}'.", inst.name))
                    );
                }
                continue;
            }

            let is_outdated = statuses
                .iter()
                .find(|s| s.name == inst.name && s.global == inst.global)
                .map(|s| s.outdated)
                .unwrap_or(true);

            if !is_outdated && !args.force {
                if !args.quiet {
                    println!(
                        "{}: {} (latest version)",
                        ui::style_green(&inst.name),
                        inst.version
                    );
                }
                continue;
            }

            let spec = if parsed.bucket.is_some() {
                parsed
            } else if let Some(b) = inst.bucket {
                AppSpec {
                    name: inst.name,
                    bucket: Some(b),
                    version: None,
                    local_file: None,
                }
            } else {
                parsed
            };

            list.push((spec, inst.global, inst.architecture));
        }
        list
    };

    if target_specs.is_empty() {
        if !args.quiet {
            println!("{}", ui::style_green("All apps are up to date!"));
        }
        if !failed_buckets.is_empty() {
            return Err(HayakuError::Git {
                repo: failed_buckets.join(", "),
                message: format!("{} bucket(s) failed to update", failed_buckets.len()),
            });
        }
        return Ok(());
    }

    // Group by (global, arch) so 32bit/arm64 installs keep their original architecture on update
    let mut grouped: BTreeMap<(bool, String), Vec<AppSpec>> = BTreeMap::new();
    for (spec, is_global, arch) in target_specs {
        grouped.entry((is_global, arch)).or_default().push(spec);
    }

    for ((is_global, arch), specs) in grouped {
        if specs.is_empty() {
            continue;
        }
        paths.ensure_base_dirs(is_global)?;
        let plan = build_install_plan(paths, &specs, &arch, args.independent)?;
        let opts = PipelineOptions {
            global: is_global,
            force: true,
            is_update: true,
            no_cache: args.no_cache,
            skip_hash: args.skip,
            no_scripts: args.no_scripts,
            quiet: args.quiet,
            chunks: args.chunks.unwrap_or_else(|| paths.default_chunks()).max(1),
        };
        execute_plan(paths, plan, opts, cancel.clone()).await?;
    }

    if !failed_buckets.is_empty() {
        return Err(HayakuError::Git {
            repo: failed_buckets.join(", "),
            message: format!("{} bucket(s) failed to update", failed_buckets.len()),
        });
    }

    Ok(())
}

/// Update all installed git buckets concurrently with non-blocking streaming progress.
/// Returns the list of bucket names whose `git pull` failed (if any).
async fn update_all_buckets_concurrent(
    paths: &ScoopPaths,
    quiet: bool,
    cancel: CancellationToken,
) -> Result<Vec<String>> {
    let buckets = paths.list_bucket_names();
    if buckets.is_empty() {
        if !quiet {
            println!("No buckets installed.");
        }
        return Ok(Vec::new());
    }

    if !quiet {
        println!("Updating {} bucket(s) concurrently...", buckets.len());
    }

    let mp = Arc::new(ui::create_multi_progress(quiet));
    let concurrency = paths.max_jobs.min(buckets.len().max(1));
    let hdd_mode = paths.hdd_mode;

    let outcomes: Vec<BucketSyncOutcome> = stream::iter(buckets)
        .map(|name| {
            let bdir = paths.bucket_dir(&name);
            let mp_c = Arc::clone(&mp);
            let cancel_c = cancel.clone();
            async move { sync_single_bucket(name, bdir, mp_c, hdd_mode, cancel_c).await }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    if cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    // Print per-bucket pull results immediately so the user sees progress before indexing
    let mut failed_buckets = Vec::new();
    for outcome in &outcomes {
        if let Some(ref err) = outcome.err {
            failed_buckets.push(outcome.name.clone());
            eprintln!(
                "  {} {}: {}",
                ui::style_red("✗"),
                ui::style_cyan(&outcome.name),
                err
            );
        } else if !quiet {
            let status = if outcome.changed {
                ui::style_green("updated")
            } else {
                ui::style_dim("up to date")
            };
            println!(
                "  {} {}: {}",
                ui::style_green("✓"),
                ui::style_cyan(&outcome.name),
                status
            );
        }
    }

    // Incrementally update the zero-copy binary index cache off the Tokio runtime
    // with an explicit spinner so cold-cache builds never look stalled.
    let idx_sp = ui::make_spinner(&mp, "index", "updating search index...");
    let paths_c = paths.clone();
    let _ = tokio::task::spawn_blocking(move || refresh_index(&paths_c)).await;
    idx_sp.finish_and_clear();

    if !quiet && failed_buckets.is_empty() {
        println!("{}", ui::style_green("Buckets updated successfully!"));
    }

    Ok(failed_buckets)
}

async fn sync_single_bucket(
    name: String,
    bdir: std::path::PathBuf,
    mp: Arc<MultiProgress>,
    hdd_mode: bool,
    cancel: CancellationToken,
) -> BucketSyncOutcome {
    if !bdir.join(".git").exists() {
        return BucketSyncOutcome {
            name,
            changed: false,
            err: None,
        };
    }

    let sp = ui::make_spinner(&mp, &name, "fetching...");
    let old_head = read_git_head_quick(&bdir);

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&bdir);
    if hdd_mode {
        // Avoid triggering heavy background/foreground `git gc` repack storms on HDDs during update
        cmd.args(["-c", "gc.auto=0"]);
    }
    let fut = cmd
        .args(["pull", "--ff-only", "--quiet"])
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();

    let out = tokio::select! {
        _ = cancel.cancelled() => {
            sp.finish_and_clear();
            return BucketSyncOutcome {
                name,
                changed: false,
                err: Some("cancelled".into()),
            };
        }
        res = fut => res,
    };

    sp.finish_and_clear();

    match out {
        Ok(o) if o.status.success() => {
            let new_head = read_git_head_quick(&bdir);
            BucketSyncOutcome {
                name,
                changed: old_head != new_head,
                err: None,
            }
        }
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
            BucketSyncOutcome {
                name,
                changed: false,
                err: Some(if msg.is_empty() {
                    format!("git pull exited with {}", o.status)
                } else {
                    msg
                }),
            }
        }
        Err(e) => BucketSyncOutcome {
            name,
            changed: false,
            err: Some(format!("failed to invoke git: {e}")),
        },
    }
}

fn read_git_head_quick(bdir: &std::path::Path) -> String {
    let mdir = {
        let sub = bdir.join("bucket");
        if sub.is_dir() {
            sub
        } else {
            bdir.to_path_buf()
        }
    };
    crate::index::git_meta::read_bucket_meta(bdir, &mdir).head_oid
}
