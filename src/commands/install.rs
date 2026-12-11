use futures_util::future::try_join_all;
use indicatif::MultiProgress;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::cli::InstallArgs;
use crate::config::ScoopPaths;
use crate::core::dag::{InstallPlan, PlannedApp, build_install_plan};
use crate::core::download::{DownloadContext, DownloadOptions, build_http_client, download_item};
use crate::core::extract::extract_archive;
use crate::core::fs_ops::{
    atomic_remove_dir_parallel, resolve_env_path, swap_current_link, unique_temp_suffix,
};
use crate::core::lock::AppLock;
use crate::core::persist::{link_persist_entries, unlink_persist_entries};
use crate::core::shim::{create_app_shims, remove_app_shims};
use crate::core::shortcut::{create_app_shortcuts, remove_app_shortcuts};
use crate::core::state::{
    InstallInfo, read_installed_app, resolve_manifest_json, write_install_info,
};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::manifest::{Manifest, ScoopVarContext};
use crate::platform::{self, EnvBatch, ScriptContext};
use crate::ui;

#[derive(Debug, Clone)]
pub struct PipelineOptions {
    pub global: bool,
    pub force: bool,
    pub is_update: bool,
    pub no_cache: bool,
    pub skip_hash: bool,
    pub no_scripts: bool,
    pub quiet: bool,
    pub chunks: usize,
}

#[derive(Debug, Default)]
struct PendingEnvChanges {
    add_paths: Vec<PathBuf>,
    remove_paths: Vec<PathBuf>,
    set_vars: Vec<(String, String)>,
    remove_vars: Vec<String>,
}

pub async fn run(paths: &ScoopPaths, args: InstallArgs, cancel: CancellationToken) -> Result<()> {
    paths.ensure_base_dirs(args.global)?;

    let arch = args
        .arch
        .clone()
        .unwrap_or_else(|| platform::default_arch().to_string());

    let mut specs = Vec::with_capacity(args.apps.len());
    for raw in &args.apps {
        specs.push(AppSpec::parse(raw)?);
    }

    let plan = build_install_plan(paths, &specs, &arch, args.independent)?;
    let opts = PipelineOptions {
        global: args.global,
        force: args.force,
        is_update: false,
        no_cache: args.no_cache,
        skip_hash: args.skip,
        no_scripts: args.no_scripts,
        quiet: false,
        chunks: args.chunks,
    };

    execute_plan(paths, plan, opts, cancel).await
}

/// Execute an `InstallPlan` using an event-driven, non-blocking async DAG pipeline:
///
/// - **Stage 1 (Network)**: All apps begin downloading & verifying hashes concurrently immediately
///   (bounded by `paths.max_jobs` semaphore), overlapping network I/O across dependency levels.
/// - **Stage 2 (Extract)**: Offloaded to `spawn_blocking` thread pool as soon as downloads complete.
/// - **Stage 3 (Activate)**: Waits for each node's `deps` watch channels, then atomically links
///   persist data, swaps `current`, creates shims, and runs lifecycle scripts.
/// - **Stage 4 (Env)**: Commits all PATH / env_set mutations in one single batch.
pub async fn execute_plan(
    paths: &ScoopPaths,
    plan: InstallPlan,
    opts: PipelineOptions,
    cancel: CancellationToken,
) -> Result<()> {
    if plan.nodes.is_empty() {
        return Ok(());
    }

    let client = Arc::new(build_http_client(paths)?);
    let mp = Arc::new(ui::create_multi_progress(opts.quiet));
    let dl_sem = Arc::new(Semaphore::new(paths.max_jobs));
    let env_changes = Arc::new(Mutex::new(PendingEnvChanges::default()));

    // Create per-node completion watch channels for event-driven DAG scheduling
    let mut senders: HashMap<String, watch::Sender<Option<bool>>> = HashMap::new();
    let mut receivers: HashMap<String, watch::Receiver<Option<bool>>> = HashMap::new();
    for node in &plan.nodes {
        let key = node.name.to_ascii_lowercase();
        let (tx, rx) = watch::channel(None);
        senders.insert(key.clone(), tx);
        receivers.insert(key, rx);
    }

    let mut handles = Vec::with_capacity(plan.nodes.len());

    for node in plan.nodes {
        let key = node.name.to_ascii_lowercase();
        let tx = senders.remove(&key).expect("sender exists");
        let dep_rxs: Vec<(String, watch::Receiver<Option<bool>>)> = node
            .deps
            .iter()
            .filter_map(|d| receivers.get(d).map(|rx| (d.clone(), rx.clone())))
            .collect();

        let paths_c = paths.clone();
        let client_c = Arc::clone(&client);
        let mp_c = Arc::clone(&mp);
        let dl_sem_c = Arc::clone(&dl_sem);
        let env_c = Arc::clone(&env_changes);
        let opts_c = opts.clone();
        let cancel_c = cancel.clone();

        handles.push(tokio::spawn(async move {
            let res = install_single_node(
                &paths_c, &client_c, node, dep_rxs, dl_sem_c, &mp_c, env_c, &opts_c, cancel_c,
            )
            .await;
            let _ = tx.send(Some(res.is_ok()));
            res
        }));
    }

    let mut first_err: Option<HayakuError> = None;
    let mut notes_to_print: Vec<(String, Vec<String>)> = Vec::new();

    for h in handles {
        match h.await {
            Ok(Ok(Some((app_name, notes)))) => {
                if !notes.is_empty() {
                    notes_to_print.push((app_name, notes));
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(HayakuError::Other(e.to_string()));
                }
            }
        }
    }

    // Commit all PATH / environment variable changes in a SINGLE batched registry/state write
    {
        let pending = env_changes.lock().unwrap();
        let mut batch = EnvBatch::new(paths.base_dir(opts.global), opts.global);
        for rm in &pending.remove_paths {
            batch.remove_path(rm);
        }
        for add in &pending.add_paths {
            batch.add_path(add);
        }
        for k in &pending.remove_vars {
            batch.remove_var(k);
        }
        for (k, v) in &pending.set_vars {
            batch.set_var(k, v);
        }
        batch.commit()?;
    }

    if !opts.quiet {
        for (app_name, notes) in notes_to_print {
            println!(
                "\n{} ({}):",
                ui::style_bold("Notes"),
                ui::style_cyan(&app_name)
            );
            for line in notes {
                println!("  {line}");
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn install_single_node(
    paths: &ScoopPaths,
    client: &reqwest::Client,
    node: PlannedApp,
    mut dep_rxs: Vec<(String, watch::Receiver<Option<bool>>)>,
    dl_sem: Arc<Semaphore>,
    mp: &MultiProgress,
    env_changes: Arc<Mutex<PendingEnvChanges>>,
    opts: &PipelineOptions,
    cancel: CancellationToken,
) -> Result<Option<(String, Vec<String>)>> {
    if cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    // Check existing installation status
    let existing = read_installed_app(paths, &node.name, opts.global);
    if let Some(ref inst) = existing
        && !opts.is_update
        && !opts.force
    {
        if node.explicit {
            return Err(HayakuError::AppAlreadyInstalled(
                node.name.clone(),
                inst.version.clone(),
            ));
        }
        return Ok(None);
    }

    // Acquire non-blocking per-app advisory lock
    let _lock = AppLock::try_acquire(paths, &node.name)?;

    // STAGE 1: Concurrent download + streaming hash verification (starts immediately!)
    let dl_opts = DownloadOptions {
        no_cache: opts.no_cache,
        skip_hash: opts.skip_hash,
        chunks: opts.chunks,
    };

    let downloaded_files: Vec<(PathBuf, usize)> = {
        let _permit = dl_sem
            .acquire_owned()
            .await
            .map_err(|_| HayakuError::Cancelled)?;

        let futs = node
            .resolved
            .downloads
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let paths_c = paths.clone();
                let app_c = node.name.clone();
                let ver_c = node.resolved.version.clone();
                let dl_opts_c = dl_opts.clone();
                let cancel_c = cancel.clone();
                async move {
                    let dl_ctx = DownloadContext {
                        client,
                        paths: &paths_c,
                        opts: &dl_opts_c,
                        mp,
                        cancel: cancel_c,
                    };
                    let p = download_item(&dl_ctx, &app_c, &ver_c, item).await?;
                    Ok::<(PathBuf, usize), HayakuError>((p, idx))
                }
            });
        try_join_all(futs).await?
    };

    // Wait for upstream dependencies to finish activation before extracting/activating this app
    for (dep_name, rx) in &mut dep_rxs {
        loop {
            if let Some(ok) = *rx.borrow() {
                if !ok {
                    return Err(HayakuError::Other(format!(
                        "dependency '{dep_name}' failed to install"
                    )));
                }
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(HayakuError::Cancelled),
                res = rx.changed() => {
                    if res.is_err() {
                        return Err(HayakuError::Other(format!(
                            "dependency '{dep_name}' channel closed unexpectedly"
                        )));
                    }
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    // STAGE 2: Offloaded parallel extraction into an isolated staging directory
    let sp = ui::make_spinner(
        mp,
        &node.name,
        &format!("extracting {}...", node.resolved.version),
    );

    let app_dir = paths.app_dir(&node.name, opts.global);
    let version_dir = paths.app_version_dir(&node.name, &node.resolved.version, opts.global);
    let staging_dir = app_dir.join(format!(
        ".staging.{}.{}",
        node.resolved.version,
        unique_temp_suffix()
    ));

    let staging_clone = staging_dir.clone();
    let dl_items = node.resolved.downloads.clone();
    let downloaded_clone = downloaded_files.clone();
    let no_cache = opts.no_cache;

    let extract_res = tokio::task::spawn_blocking(move || -> Result<()> {
        fs::create_dir_all(&staging_clone).map_err(|e| HayakuError::io_path(&staging_clone, e))?;
        for (file_path, idx) in &downloaded_clone {
            let item = &dl_items[*idx];
            extract_archive(
                file_path,
                &item.filename,
                &staging_clone,
                item.extract_dir.as_deref(),
                item.extract_to.as_deref(),
            )?;
            if no_cache && !item.fetch_url.starts_with("file://") {
                let _ = fs::remove_file(file_path);
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| HayakuError::Other(e.to_string()))?;

    if let Err(e) = extract_res {
        sp.finish_and_clear();
        let _ = atomic_remove_dir_parallel(&staging_dir);
        return Err(e);
    }

    // STAGE 3: Atomic directory placement, persist linking, current swap, shims & hooks
    sp.set_message("linking & configuring...");

    // If updating from an older version, clean up previous shims, shortcuts & env entries using its original arch
    let old_manifest = existing.as_ref().and_then(|inst| {
        Manifest::from_file(&resolve_manifest_json(&inst.current_dir))
            .ok()
            .map(|m| m.resolve_for_arch(&inst.architecture))
    });

    if let Some(ref old_m) = old_manifest {
        let _ = remove_app_shims(paths, &old_m.bins, opts.global);
        let _ = remove_app_shortcuts(paths, &old_m.shortcuts, opts.global);
        let mut pending = env_changes.lock().unwrap();
        let current_dir = paths.app_current_dir(&node.name, opts.global);
        for rel in &old_m.env_add_path {
            if let Some(p) = resolve_env_path(&current_dir, rel) {
                pending.remove_paths.push(p);
            }
        }
        for k in old_m.env_set.keys() {
            pending.remove_vars.push(k.clone());
        }
    }

    // If target version dir already exists (--force reinstall), unlink persist safely then remove
    if version_dir.exists() {
        let _ = unlink_persist_entries(&version_dir, &node.resolved.persist);
        let vd_clone = version_dir.clone();
        let rm_res = tokio::task::spawn_blocking(move || atomic_remove_dir_parallel(&vd_clone))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))
            .and_then(|r| r);
        if let Err(e) = rm_res {
            sp.finish_and_clear();
            let _ = atomic_remove_dir_parallel(&staging_dir);
            return Err(e);
        }
    }

    if let Err(e) = fs::rename(&staging_dir, &version_dir) {
        sp.finish_and_clear();
        let _ = atomic_remove_dir_parallel(&staging_dir);
        return Err(HayakuError::io_path(&version_dir, e));
    }

    let persist_app_dir = paths.app_persist_dir(&node.name, opts.global);
    let current_dir = paths.app_current_dir(&node.name, opts.global);

    let script_ctx = ScriptContext {
        app: node.name.clone(),
        version: node.resolved.version.clone(),
        bucket: node.bucket.clone(),
        architecture: node.resolved.architecture.clone(),
        cmd: if opts.is_update {
            "update".to_string()
        } else {
            "install".to_string()
        },
        global: opts.global,
        dir: version_dir.clone(),
        original_dir: version_dir.clone(),
        persist_dir: persist_app_dir.clone(),
        scoop_dir: paths.root.clone(),
        global_dir: paths.global_root.clone(),
        buckets_dir: paths.buckets_dir(),
        cache_dir: paths.cache.clone(),
        cfg_path: paths.config_path.clone(),
        manifest_path: Some(node.manifest_path.clone()),
    };

    if !opts.no_scripts && !node.resolved.pre_install.is_empty() {
        platform::run_lifecycle_scripts("pre_install", &node.resolved.pre_install, &script_ctx)
            .await?;
    }

    // Write manifest.json and install.json into the new version directory
    let saved_manifest = version_dir.join("scoop-manifest.json");
    fs::write(&saved_manifest, &node.raw_manifest)
        .map_err(|e| HayakuError::io_path(&saved_manifest, e))?;

    let install_info = InstallInfo {
        bucket: node.bucket.clone(),
        architecture: Some(node.resolved.architecture.clone()),
        url: if node.bucket.is_none() {
            Some(node.manifest_path.display().to_string())
        } else {
            None
        },
        hold: existing.as_ref().and_then(|e| e.held.then_some(true)),
    };
    write_install_info(&version_dir, &install_info)?;

    // Link persist directories/files
    link_persist_entries(&version_dir, &persist_app_dir, &node.resolved.persist)?;

    // Atomically switch `current` junction/symlink
    swap_current_link(&app_dir, &version_dir)?;

    // Create shims and shortcuts pointing through `current/`
    create_app_shims(
        paths,
        &node.name,
        &node.resolved.version,
        &node.resolved.bins,
        opts.global,
    )?;
    create_app_shortcuts(
        paths,
        &node.name,
        &node.resolved.version,
        &node.resolved.shortcuts,
        opts.global,
    )?;

    let var_ctx =
        ScoopVarContext::from_paths(paths, &node.name, &node.resolved.version, opts.global);
    let expanded_notes = var_ctx.expand_lines(&node.resolved.notes);

    // Queue batched PATH / env_set updates
    if !node.resolved.env_add_path.is_empty() || !node.resolved.env_set.is_empty() {
        let mut pending = env_changes.lock().unwrap();
        for rel in &node.resolved.env_add_path {
            if let Some(p) = resolve_env_path(&current_dir, rel) {
                pending.add_paths.push(p);
            }
        }
        for (k, v) in &node.resolved.env_set {
            pending.set_vars.push((k.clone(), var_ctx.expand_str(v)));
        }
    }

    if !opts.no_scripts && !node.resolved.post_install.is_empty() {
        let mut post_ctx = script_ctx;
        post_ctx.dir = current_dir;
        platform::run_lifecycle_scripts("post_install", &node.resolved.post_install, &post_ctx)
            .await?;
    }

    sp.finish_and_clear();

    if !opts.quiet {
        let verb = if opts.is_update {
            "updated"
        } else {
            "installed"
        };
        let msg = format!(
            "'{}' ({}) was {} successfully!",
            node.name, node.resolved.version, verb
        );
        mp.println(ui::style_green(&msg)).ok();
    }

    Ok(Some((node.name, expanded_notes)))
}
