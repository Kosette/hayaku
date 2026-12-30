use futures_util::future::try_join_all;
use indicatif::{MultiProgress, ProgressBar};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::cli::InstallArgs;
use crate::config::ScoopPaths;
use crate::core::dag::{InstallPlan, PlannedApp, build_install_plan};
use crate::core::download::{DownloadContext, DownloadOptions, build_http_client, download_item};
use crate::core::extract::{ExtractOptions, extract_archive};
use crate::core::fs_ops::{
    atomic_remove_dir_parallel, cleanup_stale_temp_entries, normalize_rel_path, resolve_env_path,
    safe_join_rel, swap_current_link, unique_temp_suffix, validate_path_segment,
};
use crate::core::lock::AppLock;
use crate::core::persist::{link_persist_entries, unlink_persist_entries};
use crate::core::psmodule::{install_psmodule, remove_psmodule};
use crate::core::shim::{create_app_shims, remove_app_shims};
use crate::core::shortcut::{create_app_shortcuts, remove_app_shortcuts};
use crate::core::state::{
    InstallInfo, InstalledApp, list_installed_apps, read_installed_app, resolve_manifest_json,
    write_install_info,
};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::manifest::{InstallerSpec, Manifest, ResolvedManifest, ScoopVarContext};
use crate::platform::{self, EnvBatch, ScriptContext};
use crate::ui;

const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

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

/// Accumulated in-process env updates from completed apps in the current plan,
/// propagated immediately to `post_install` and downstream dependent app scripts.
#[derive(Debug, Default)]
struct LiveProcessEnv {
    paths: Vec<PathBuf>,
    vars: BTreeMap<String, String>,
}

/// Shared synchronization state for side-effecting scripts and environment mutations.
struct SharedEnvSync {
    /// Serializes lifecycle scripts and Registry read-modify-write commits across concurrent apps.
    script_lock: tokio::sync::Mutex<()>,
    live_env: Mutex<LiveProcessEnv>,
    dirty: AtomicBool,
}

impl SharedEnvSync {
    fn new() -> Self {
        Self {
            script_lock: tokio::sync::Mutex::new(()),
            live_env: Mutex::new(LiveProcessEnv::default()),
            dirty: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> (Vec<(String, String)>, Vec<PathBuf>) {
        let guard = self.live_env.lock().unwrap_or_else(|e| e.into_inner());
        let vars = guard
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        (vars, guard.paths.clone())
    }

    fn record(&self, added_paths: &[PathBuf], set_vars: &[(String, String)]) {
        let mut guard = self.live_env.lock().unwrap_or_else(|e| e.into_inner());
        for p in added_paths.iter().rev() {
            if !guard.paths.contains(p) {
                guard.paths.insert(0, p.clone());
            }
        }
        for (k, v) in set_vars {
            guard.vars.insert(k.clone(), v.clone());
        }
    }
}

/// Shared runtime resources passed to each node task in `execute_plan`.
struct PipelineCtx {
    paths: ScoopPaths,
    client: reqwest::Client,
    mp: MultiProgress,
    dl_sem: Arc<Semaphore>,
    /// Bounds concurrent disk extraction to prevent HDD queue saturation during `hk update *`.
    io_sem: Arc<Semaphore>,
    env_sync: SharedEnvSync,
    opts: PipelineOptions,
    cancel: CancellationToken,
}

struct NodeOutput {
    app_name: String,
    notes: Vec<String>,
    suggest: BTreeMap<String, Vec<String>>,
}

/// RAII guard ensuring an indicatif spinner is always cleared even on early `?` returns.
struct SpinnerGuard(ProgressBar);

impl SpinnerGuard {
    fn pause(&mut self) {
        self.0.finish_and_clear();
    }

    fn resume(&mut self, mp: &MultiProgress, app: &str, msg: &str) {
        self.0 = ui::make_spinner(mp, app, msg);
    }
}

impl Drop for SpinnerGuard {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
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
        chunks: args.chunks.unwrap_or_else(|| paths.default_chunks()).max(1),
    };

    execute_plan(paths, plan, opts, cancel).await
}

/// Execute an `InstallPlan` using an event-driven, non-blocking async DAG pipeline:
///
/// - **Stage 1 (Network)**: Downloads overlap concurrently (bounded by `dl_sem`).
/// - **Stage 2 (Extract)**: Offloaded to blocking pool with bounded disk concurrency (`io_sem`).
/// - **Stage 3 (Activate)**: Waits for dependencies, links persist, swaps `current`, creates
///   shims/shortcuts, commits env before `post_install`, and runs hooks.
/// - **Stage 4 (Broadcast)**: Broadcasts `WM_SETTINGCHANGE` once after all nodes complete.
pub async fn execute_plan(
    paths: &ScoopPaths,
    plan: InstallPlan,
    opts: PipelineOptions,
    cancel: CancellationToken,
) -> Result<()> {
    if plan.nodes.is_empty() {
        return Ok(());
    }

    // Best-effort sweep of crashed `.download.*` artifacts older than 1 hour
    let cache_dir = paths.cache.clone();
    let _ = tokio::task::spawn_blocking(move || {
        cleanup_stale_temp_entries(&cache_dir, STALE_TEMP_AGE);
    })
    .await;

    let io_concurrency = paths.io_concurrency();
    ui::verbose(&format!(
        "pipeline: dl_concurrency={} io_concurrency={} chunks={} hdd_mode={}",
        paths.max_jobs, io_concurrency, opts.chunks, paths.hdd_mode
    ));

    let ctx = Arc::new(PipelineCtx {
        paths: paths.clone(),
        client: build_http_client(paths)?,
        mp: ui::create_multi_progress(opts.quiet),
        dl_sem: Arc::new(Semaphore::new(paths.max_jobs)),
        io_sem: Arc::new(Semaphore::new(io_concurrency)),
        env_sync: SharedEnvSync::new(),
        opts: opts.clone(),
        cancel,
    });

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

        let ctx_c = Arc::clone(&ctx);
        handles.push(tokio::spawn(async move {
            let res = install_single_node(&ctx_c, node, dep_rxs).await;
            let _ = tx.send(Some(res.is_ok()));
            res
        }));
    }

    let mut first_err: Option<HayakuError> = None;
    let mut notes_to_print: Vec<(String, Vec<String>)> = Vec::new();
    let mut suggests_to_check: Vec<(String, BTreeMap<String, Vec<String>>)> = Vec::new();

    for h in handles {
        match h.await {
            Ok(Ok(Some(out))) => {
                if !out.notes.is_empty() {
                    notes_to_print.push((out.app_name.clone(), out.notes));
                }
                if !out.suggest.is_empty() {
                    suggests_to_check.push((out.app_name, out.suggest));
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

    // Broadcast a single WM_SETTINGCHANGE notification for all env changes committed above
    if ctx.env_sync.dirty.load(Ordering::Relaxed) {
        platform::broadcast_env_change();
    }

    if !opts.quiet {
        print_post_install_summary(paths, notes_to_print, suggests_to_check).await;
    }

    if let Some(err) = first_err {
        return Err(err);
    }

    Ok(())
}

async fn print_post_install_summary(
    paths: &ScoopPaths,
    notes_to_print: Vec<(String, Vec<String>)>,
    suggests_to_check: Vec<(String, BTreeMap<String, Vec<String>>)>,
) {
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

    if suggests_to_check.is_empty() {
        return;
    }

    let paths_c = paths.clone();
    let installed_names: HashSet<String> = tokio::task::spawn_blocking(move || {
        list_installed_apps(&paths_c)
            .into_iter()
            .map(|a| a.name.to_ascii_lowercase())
            .collect()
    })
    .await
    .unwrap_or_default();

    for (app_name, suggest_map) in suggests_to_check {
        for (feature, candidates) in suggest_map {
            let fulfilled = candidates.iter().any(|c| {
                AppSpec::parse(c)
                    .map(|s| installed_names.contains(&s.name.to_ascii_lowercase()))
                    .unwrap_or(false)
            });
            if !fulfilled {
                let list = candidates
                    .iter()
                    .map(|c| format!("'{}'", ui::style_cyan(c)))
                    .collect::<Vec<_>>()
                    .join(" or ");
                println!(
                    "{} '{}' suggests installing {} (for {}).",
                    ui::style_yellow("INFO "),
                    app_name,
                    list,
                    feature
                );
            }
        }
    }
}

async fn install_single_node(
    ctx: &PipelineCtx,
    node: PlannedApp,
    mut dep_rxs: Vec<(String, watch::Receiver<Option<bool>>)>,
) -> Result<Option<NodeOutput>> {
    if ctx.cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    let safe_ver = validate_path_segment(&node.resolved.version, "version")?;
    if safe_ver.eq_ignore_ascii_case("current") {
        return Err(HayakuError::Other(
            "unsafe version 'current': reserved directory name".into(),
        ));
    }

    let existing = read_installed_app(&ctx.paths, &node.name, ctx.opts.global);
    if let Some(ref inst) = existing
        && !ctx.opts.is_update
        && !ctx.opts.force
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
    let _lock = AppLock::try_acquire(&ctx.paths, &node.name)?;

    // STAGE 1: Concurrent download + streaming hash verification
    let downloaded_files = stage_download(ctx, &node).await?;

    // Wait for upstream dependencies before extracting/activating
    wait_for_dependencies(&mut dep_rxs, &ctx.cancel).await?;

    // STAGE 2: Disk-bounded extraction into isolated staging directory
    let app_dir = ctx.paths.app_dir(&node.name, ctx.opts.global);
    let version_dir =
        ctx.paths
            .app_version_dir(&node.name, &node.resolved.version, ctx.opts.global);
    let staging_dir = app_dir.join(format!(
        ".staging.{}.{}",
        node.resolved.version,
        unique_temp_suffix()
    ));

    let mut sp = SpinnerGuard(ui::make_spinner(
        &ctx.mp,
        &node.name,
        &format!("extracting {}...", node.resolved.version),
    ));

    stage_extract(ctx, &node, &app_dir, &staging_dir, &downloaded_files).await?;

    // STAGE 3: Atomic placement, persist linking, current swap, shims/shortcuts, env & hooks
    sp.0.set_message("linking & configuring...");

    let old_manifest = existing.as_ref().and_then(|inst| {
        let mpath = resolve_manifest_json(&inst.current_dir);
        Manifest::from_file(&mpath)
            .ok()
            .map(|m| (inst, mpath, m.resolve_for_arch(&inst.architecture)))
    });

    if let Some((old_inst, ref old_mpath, ref old_m)) = old_manifest {
        run_update_uninstaller(ctx, &node.name, old_inst, old_mpath, old_m, &mut sp).await?;
    }

    // Replace existing target version dir (--force reinstall) safely without touching persist
    if fs::symlink_metadata(&version_dir).is_ok() {
        let _ = unlink_persist_entries(&version_dir, &node.resolved.persist);
        let vd_clone = version_dir.clone();
        let rm_res = tokio::task::spawn_blocking(move || atomic_remove_dir_parallel(&vd_clone))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))
            .and_then(|r| r);
        if let Err(e) = rm_res {
            let _ = atomic_remove_dir_parallel(&staging_dir);
            return Err(e);
        }
    }

    if let Err(e) = fs::rename(&staging_dir, &version_dir) {
        let _ = atomic_remove_dir_parallel(&staging_dir);
        return Err(HayakuError::io_path(&version_dir, e));
    }

    let persist_app_dir = ctx.paths.app_persist_dir(&node.name, ctx.opts.global);
    let current_dir = ctx.paths.app_current_dir(&node.name, ctx.opts.global);
    let last_fname = node.resolved.downloads.last().map(|d| d.filename.clone());

    let (init_extra_env, init_extra_paths) = ctx.env_sync.snapshot();
    let script_ctx = ScriptContext {
        app: node.name.clone(),
        version: node.resolved.version.clone(),
        bucket: node.bucket.clone(),
        architecture: node.resolved.architecture.clone(),
        cmd: if ctx.opts.is_update {
            "update".to_string()
        } else {
            "install".to_string()
        },
        global: ctx.opts.global,
        dir: version_dir.clone(),
        original_dir: version_dir.clone(),
        persist_dir: persist_app_dir.clone(),
        scoop_dir: ctx.paths.root.clone(),
        global_dir: ctx.paths.global_root.clone(),
        buckets_dir: ctx.paths.buckets_dir(),
        cache_dir: ctx.paths.cache.clone(),
        cfg_path: ctx.paths.config_path.clone(),
        manifest_path: Some(node.manifest_path.clone()),
        fname: last_fname.clone(),
        extra_env: init_extra_env,
        extra_paths: init_extra_paths,
    };

    run_pre_install_hooks(ctx, &node, &version_dir, last_fname, &script_ctx, &mut sp).await?;

    // Persist metadata, link persist directories/files, and atomically swap `current`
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
    link_persist_entries(&version_dir, &persist_app_dir, &node.resolved.persist)?;
    swap_current_link(&app_dir, &version_dir)?;

    // Remove previous version's shims/shortcuts/psmodule only after the new version is live
    if let Some((_, _, ref old_m)) = old_manifest {
        let _ = remove_app_shims(&ctx.paths, &old_m.bins, ctx.opts.global);
        let _ = remove_app_shortcuts(&ctx.paths, &old_m.shortcuts, ctx.opts.global);
        if let Some(ref psm) = old_m.psmodule {
            let _ = remove_psmodule(&ctx.paths, psm, ctx.opts.global);
        }
    }

    // Create shims, shortcuts, and optional PowerShell module link pointing through `current/`
    create_app_shims(
        &ctx.paths,
        &node.name,
        &node.resolved.version,
        &node.resolved.bins,
        ctx.opts.global,
    )?;
    create_app_shortcuts(
        &ctx.paths,
        &node.name,
        &node.resolved.version,
        &node.resolved.shortcuts,
        ctx.opts.global,
    )?;
    let psmodule_dir = match node.resolved.psmodule {
        Some(ref psm) => Some(install_psmodule(
            &ctx.paths,
            &node.name,
            psm,
            ctx.opts.global,
        )?),
        None => None,
    };

    let var_ctx = ScoopVarContext::from_paths(
        &ctx.paths,
        &node.name,
        &node.resolved.version,
        ctx.opts.global,
    )
    .with_arch(&node.resolved.architecture);
    let expanded_notes = var_ctx.expand_lines(&node.resolved.notes);

    commit_env_and_post_install(
        ctx,
        &node,
        old_manifest.as_ref().map(|(_, _, m)| m),
        &current_dir,
        psmodule_dir,
        &var_ctx,
        script_ctx,
        sp,
    )
    .await?;

    if !ctx.opts.quiet {
        let verb = if ctx.opts.is_update {
            "updated"
        } else {
            "installed"
        };
        let msg = format!(
            "'{}' ({}) was {} successfully!",
            node.name, node.resolved.version, verb
        );
        ctx.mp.suspend(|| println!("{}", ui::style_green(&msg)));
    }

    Ok(Some(NodeOutput {
        app_name: node.name,
        notes: expanded_notes,
        suggest: node.resolved.suggest,
    }))
}

async fn stage_download(ctx: &PipelineCtx, node: &PlannedApp) -> Result<Vec<(PathBuf, usize)>> {
    let dl_opts = DownloadOptions {
        no_cache: ctx.opts.no_cache,
        skip_hash: ctx.opts.skip_hash,
        chunks: ctx.opts.chunks,
    };
    let _permit = ctx
        .dl_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| HayakuError::Cancelled)?;

    let futs = node
        .resolved
        .downloads
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let paths_c = ctx.paths.clone();
            let app_c = node.name.clone();
            let ver_c = node.resolved.version.clone();
            let dl_opts_c = dl_opts.clone();
            let cancel_c = ctx.cancel.clone();
            async move {
                let dl_ctx = DownloadContext {
                    client: &ctx.client,
                    paths: &paths_c,
                    opts: &dl_opts_c,
                    mp: &ctx.mp,
                    cancel: cancel_c,
                };
                let p = download_item(&dl_ctx, &app_c, &ver_c, item).await?;
                Ok::<(PathBuf, usize), HayakuError>((p, idx))
            }
        });
    try_join_all(futs).await
}

async fn wait_for_dependencies(
    dep_rxs: &mut [(String, watch::Receiver<Option<bool>>)],
    cancel: &CancellationToken,
) -> Result<()> {
    for (dep_name, rx) in dep_rxs {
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
    Ok(())
}

async fn stage_extract(
    ctx: &PipelineCtx,
    node: &PlannedApp,
    app_dir: &Path,
    staging_dir: &Path,
    downloaded_files: &[(PathBuf, usize)],
) -> Result<()> {
    let _io_permit = ctx
        .io_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| HayakuError::Cancelled)?;

    let app_dir_c = app_dir.to_path_buf();
    let staging_clone = staging_dir.to_path_buf();
    let dl_items = node.resolved.downloads.clone();
    let downloaded_clone = downloaded_files.to_vec();
    let no_cache = ctx.opts.no_cache;
    let innosetup = node.resolved.innosetup;
    let use_lessmsi = ctx.paths.use_lessmsi();
    let scoop_roots = vec![ctx.paths.root.clone(), ctx.paths.global_root.clone()];

    let extract_res = tokio::task::spawn_blocking(move || -> Result<()> {
        cleanup_stale_temp_entries(&app_dir_c, STALE_TEMP_AGE);
        fs::create_dir_all(&staging_clone).map_err(|e| HayakuError::io_path(&staging_clone, e))?;
        for (file_path, idx) in &downloaded_clone {
            let item = &dl_items[*idx];
            extract_archive(
                file_path,
                &item.filename,
                &staging_clone,
                ExtractOptions {
                    extract_dir: item.extract_dir.as_deref(),
                    extract_to: item.extract_to.as_deref(),
                    innosetup,
                    use_lessmsi,
                    scoop_roots: &scoop_roots,
                },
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
        let _ = atomic_remove_dir_parallel(staging_dir);
        return Err(e);
    }
    Ok(())
}

async fn run_update_uninstaller(
    ctx: &PipelineCtx,
    app_name: &str,
    old_inst: &InstalledApp,
    old_mpath: &Path,
    old_m: &ResolvedManifest,
    sp: &mut SpinnerGuard,
) -> Result<()> {
    if !ctx.opts.is_update || ctx.opts.no_scripts {
        return Ok(());
    }
    let Some(ref uninst) = old_m.uninstaller else {
        return Ok(());
    };

    let _script_guard = ctx.env_sync.script_lock.lock().await;
    sp.pause();
    let (extra_env, extra_paths) = ctx.env_sync.snapshot();
    let old_ver_dir = ctx
        .paths
        .app_version_dir(app_name, &old_inst.version, ctx.opts.global);
    let old_dir = if old_ver_dir.is_dir() {
        old_ver_dir
    } else {
        old_inst.current_dir.clone()
    };
    let old_persist = ctx.paths.app_persist_dir(app_name, ctx.opts.global);
    let old_script_ctx = ScriptContext {
        app: app_name.to_string(),
        version: old_inst.version.clone(),
        bucket: old_inst.bucket.clone(),
        architecture: old_inst.architecture.clone(),
        cmd: "update".to_string(),
        global: ctx.opts.global,
        dir: old_dir.clone(),
        original_dir: old_dir.clone(),
        persist_dir: old_persist,
        scoop_dir: ctx.paths.root.clone(),
        global_dir: ctx.paths.global_root.clone(),
        buckets_dir: ctx.paths.buckets_dir(),
        cache_dir: ctx.paths.cache.clone(),
        cfg_path: ctx.paths.config_path.clone(),
        manifest_path: old_mpath.is_file().then(|| old_mpath.to_path_buf()),
        fname: None,
        extra_env,
        extra_paths,
    };
    let old_var_ctx =
        ScoopVarContext::from_paths(&ctx.paths, app_name, &old_inst.version, ctx.opts.global)
            .with_dir(old_dir.clone())
            .with_arch(&old_inst.architecture);
    run_installer_spec(
        "uninstaller",
        uninst,
        &old_dir,
        &old_var_ctx,
        &old_script_ctx,
        false,
    )
    .await?;
    sp.resume(&ctx.mp, app_name, "linking & configuring...");
    Ok(())
}

async fn run_pre_install_hooks(
    ctx: &PipelineCtx,
    node: &PlannedApp,
    version_dir: &Path,
    last_fname: Option<String>,
    script_ctx: &ScriptContext,
    sp: &mut SpinnerGuard,
) -> Result<()> {
    let has_pre_hooks = !ctx.opts.no_scripts
        && (!node.resolved.pre_install.is_empty() || node.resolved.installer.is_some());
    if !has_pre_hooks {
        return Ok(());
    }

    let _script_guard = ctx.env_sync.script_lock.lock().await;
    let (extra_env, extra_paths) = ctx.env_sync.snapshot();
    let mut pre_ctx = script_ctx.clone();
    pre_ctx.extra_env = extra_env;
    pre_ctx.extra_paths = extra_paths;
    sp.pause();
    if !node.resolved.pre_install.is_empty() {
        platform::run_lifecycle_scripts("pre_install", &node.resolved.pre_install, &pre_ctx)
            .await?;
    }
    if let Some(ref inst_spec) = node.resolved.installer {
        let inst_var_ctx = ScoopVarContext::from_paths(
            &ctx.paths,
            &node.name,
            &node.resolved.version,
            ctx.opts.global,
        )
        .with_dir(version_dir.to_path_buf())
        .with_fname(last_fname)
        .with_arch(&node.resolved.architecture);
        run_installer_spec(
            "installer",
            inst_spec,
            version_dir,
            &inst_var_ctx,
            &pre_ctx,
            true,
        )
        .await?;
    }
    sp.resume(&ctx.mp, &node.name, "linking & configuring...");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn commit_env_and_post_install(
    ctx: &PipelineCtx,
    node: &PlannedApp,
    old_m: Option<&ResolvedManifest>,
    current_dir: &Path,
    psmodule_dir: Option<PathBuf>,
    var_ctx: &ScoopVarContext,
    script_ctx: ScriptContext,
    sp: SpinnerGuard,
) -> Result<()> {
    // Commit this app's PATH / shims / PSModulePath / env_set BEFORE `post_install` and downstream
    // dependent apps run (matching Scoop's lifecycle order), serialized via `script_lock`.
    let _script_guard = ctx.env_sync.script_lock.lock().await;
    let mut batch = EnvBatch::new(ctx.paths.base_dir(ctx.opts.global), ctx.opts.global);
    let mut added_paths: Vec<PathBuf> = Vec::new();
    let mut set_vars: Vec<(String, String)> = Vec::new();

    if let Some(old_m) = old_m {
        for rel in &old_m.env_add_path {
            if let Some(p) = resolve_env_path(current_dir, rel) {
                batch.remove_path(&p);
            }
        }
        for k in old_m.env_set.keys() {
            let key = k.trim();
            if !key.is_empty() {
                batch.remove_var(key);
            }
        }
    }

    // Ensure `<scoop>/shims` (or global shims) is on PATH whenever shims are created (matching Scoop)
    if !node.resolved.bins.is_empty() {
        let shims_dir = ctx.paths.shims_dir(ctx.opts.global);
        batch.add_path(&shims_dir);
        added_paths.push(shims_dir);
    }
    for rel in &node.resolved.env_add_path {
        if let Some(p) = resolve_env_path(current_dir, rel) {
            batch.add_path(&p);
            added_paths.push(p);
        }
    }
    if let Some(mdir) = psmodule_dir {
        batch.add_psmodule_path(&mdir);
    }
    for (k, v) in &node.resolved.env_set {
        let key = k.trim();
        if !key.is_empty() {
            let expanded = var_ctx.expand_str(v);
            batch.set_var(key, &expanded);
            set_vars.push((key.to_string(), expanded));
        }
    }

    if batch.commit_no_broadcast()? {
        ctx.env_sync.dirty.store(true, Ordering::Relaxed);
    }
    ctx.env_sync.record(&added_paths, &set_vars);

    drop(sp);

    if !ctx.opts.no_scripts && !node.resolved.post_install.is_empty() {
        let (extra_env, extra_paths) = ctx.env_sync.snapshot();
        let mut post_ctx = script_ctx;
        post_ctx.dir = current_dir.to_path_buf();
        post_ctx.extra_env = extra_env;
        post_ctx.extra_paths = extra_paths;
        platform::run_lifecycle_scripts("post_install", &node.resolved.post_install, &post_ctx)
            .await?;
    }
    Ok(())
}

/// Execute a Scoop `installer` or `uninstaller` directive (`script` takes precedence over `file`).
/// When `is_installer` is true, `file` defaults to `script_ctx.fname` and is deleted afterward
/// unless `spec.keep == Some(true)`.
pub(crate) async fn run_installer_spec(
    phase: &str,
    spec: &InstallerSpec,
    work_dir: &Path,
    var_ctx: &ScoopVarContext,
    script_ctx: &ScriptContext,
    is_installer: bool,
) -> Result<()> {
    if let Some(ref script) = spec.script {
        let lines = script.as_vec();
        if !lines.is_empty() {
            return platform::run_lifecycle_scripts(phase, &lines, script_ctx).await;
        }
    }

    let file_rel = spec
        .file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(if is_installer {
            script_ctx.fname.as_deref()
        } else {
            None
        });

    let Some(file_rel) = file_rel else {
        return Ok(());
    };

    let expanded_file = var_ctx.expand_str(file_rel);
    let file_path = {
        let norm = normalize_rel_path(&expanded_file);
        let p = Path::new(&norm);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            safe_join_rel(work_dir, &expanded_file, phase)?
        }
    };

    let expanded_args: Vec<String> = spec
        .args
        .as_ref()
        .map(|a| var_ctx.expand_lines(&a.as_vec()))
        .unwrap_or_default();

    platform::run_installer_file(phase, &file_path, &expanded_args, work_dir, script_ctx).await?;

    if is_installer && spec.keep != Some(true) && file_path.is_file() {
        let _ = fs::remove_file(&file_path);
    }

    Ok(())
}
