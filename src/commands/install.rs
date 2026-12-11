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
    atomic_remove_dir_parallel, normalize_rel_path, resolve_env_path, safe_join_rel,
    swap_current_link, unique_temp_suffix, validate_path_segment,
};
use crate::core::lock::AppLock;
use crate::core::persist::{link_persist_entries, unlink_persist_entries};
use crate::core::psmodule::{install_psmodule, remove_psmodule};
use crate::core::shim::{create_app_shims, remove_app_shims};
use crate::core::shortcut::{create_app_shortcuts, remove_app_shortcuts};
use crate::core::state::{
    InstallInfo, list_installed_apps, read_installed_app, resolve_manifest_json, write_install_info,
};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::manifest::{InstallerSpec, Manifest, ScoopVarContext};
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
        let guard = self.live_env.lock().unwrap();
        let vars = guard
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        (vars, guard.paths.clone())
    }

    fn record(&self, added_paths: &[PathBuf], set_vars: &[(String, String)]) {
        let mut guard = self.live_env.lock().unwrap();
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

struct NodeOutput {
    app_name: String,
    notes: Vec<String>,
    suggest: BTreeMap<String, Vec<String>>,
}

/// RAII guard ensuring an indicatif spinner is always cleared even on early `?` returns.
struct SpinnerGuard(ProgressBar);

impl SpinnerGuard {
    /// Clear the spinner line before launching an external script so stdout/stderr stay clean.
    fn pause(&mut self) {
        self.0.finish_and_clear();
    }

    /// Re-attach a fresh spinner to `mp` after an external script completes.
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
        chunks: args.chunks,
    };

    execute_plan(paths, plan, opts, cancel).await
}

/// Execute an `InstallPlan` using an event-driven, non-blocking async DAG pipeline:
///
/// - **Stage 1 (Network)**: All apps begin downloading & verifying hashes concurrently immediately
///   (bounded by `paths.max_jobs` semaphore), overlapping network I/O across dependency levels.
/// - **Stage 2 (Extract)**: Offloaded to `spawn_blocking` thread pool as soon as downloads complete.
/// - **Stage 3 (Activate)**: Waits for each node's `deps` watch channels, atomically links persist
///   data, swaps `current`, creates shims/shortcuts, commits env before `post_install`, and runs hooks.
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

    let client = Arc::new(build_http_client(paths)?);
    let mp = Arc::new(ui::create_multi_progress(opts.quiet));
    let dl_sem = Arc::new(Semaphore::new(paths.max_jobs));
    let env_sync = Arc::new(SharedEnvSync::new());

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
        let env_sync_c = Arc::clone(&env_sync);
        let opts_c = opts.clone();
        let cancel_c = cancel.clone();

        handles.push(tokio::spawn(async move {
            let res = install_single_node(
                &paths_c, &client_c, node, dep_rxs, dl_sem_c, &mp_c, env_sync_c, &opts_c, cancel_c,
            )
            .await;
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
    if env_sync.dirty.load(Ordering::Relaxed) {
        platform::broadcast_env_change();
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

        if !suggests_to_check.is_empty() {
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
    env_sync: Arc<SharedEnvSync>,
    opts: &PipelineOptions,
    cancel: CancellationToken,
) -> Result<Option<NodeOutput>> {
    if cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    let safe_ver = validate_path_segment(&node.resolved.version, "version")?;
    if safe_ver.eq_ignore_ascii_case("current") {
        return Err(HayakuError::Other(
            "unsafe version 'current': reserved directory name".into(),
        ));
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
    let mut sp = SpinnerGuard(ui::make_spinner(
        mp,
        &node.name,
        &format!("extracting {}...", node.resolved.version),
    ));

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
    let innosetup = node.resolved.innosetup;
    let shim_dirs = vec![paths.shims_dir(false), paths.shims_dir(true)];

    let extract_res = tokio::task::spawn_blocking(move || -> Result<()> {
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
                    shim_dirs: &shim_dirs,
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
        let _ = atomic_remove_dir_parallel(&staging_dir);
        return Err(e);
    }

    // STAGE 3: Atomic directory placement, persist linking, current swap, shims & hooks
    sp.0.set_message("linking & configuring...");

    // If updating from an older version, run its uninstaller (on update) and clean up old shims/shortcuts/psmodule/env
    let old_manifest = existing.as_ref().and_then(|inst| {
        let mpath = resolve_manifest_json(&inst.current_dir);
        Manifest::from_file(&mpath)
            .ok()
            .map(|m| (inst, mpath, m.resolve_for_arch(&inst.architecture)))
    });

    if let Some((old_inst, ref old_mpath, ref old_m)) = old_manifest
        && opts.is_update
        && !opts.no_scripts
        && let Some(ref uninst) = old_m.uninstaller
    {
        let _script_guard = env_sync.script_lock.lock().await;
        sp.pause();
        let (extra_env, extra_paths) = env_sync.snapshot();
        let old_ver_dir = paths.app_version_dir(&node.name, &old_inst.version, opts.global);
        let old_dir = if old_ver_dir.is_dir() {
            old_ver_dir
        } else {
            old_inst.current_dir.clone()
        };
        let old_persist = paths.app_persist_dir(&node.name, opts.global);
        let old_script_ctx = ScriptContext {
            app: node.name.clone(),
            version: old_inst.version.clone(),
            bucket: old_inst.bucket.clone(),
            architecture: old_inst.architecture.clone(),
            cmd: "update".to_string(),
            global: opts.global,
            dir: old_dir.clone(),
            original_dir: old_dir.clone(),
            persist_dir: old_persist,
            scoop_dir: paths.root.clone(),
            global_dir: paths.global_root.clone(),
            buckets_dir: paths.buckets_dir(),
            cache_dir: paths.cache.clone(),
            cfg_path: paths.config_path.clone(),
            manifest_path: old_mpath.is_file().then(|| old_mpath.clone()),
            fname: None,
            extra_env,
            extra_paths,
        };
        let old_var_ctx =
            ScoopVarContext::from_paths(paths, &node.name, &old_inst.version, opts.global)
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
        sp.resume(mp, &node.name, "linking & configuring...");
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
            let _ = atomic_remove_dir_parallel(&staging_dir);
            return Err(e);
        }
    }

    if let Err(e) = fs::rename(&staging_dir, &version_dir) {
        let _ = atomic_remove_dir_parallel(&staging_dir);
        return Err(HayakuError::io_path(&version_dir, e));
    }

    let persist_app_dir = paths.app_persist_dir(&node.name, opts.global);
    let current_dir = paths.app_current_dir(&node.name, opts.global);
    let last_fname = node.resolved.downloads.last().map(|d| d.filename.clone());

    let (init_extra_env, init_extra_paths) = env_sync.snapshot();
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
        fname: last_fname.clone(),
        extra_env: init_extra_env,
        extra_paths: init_extra_paths,
    };

    let has_pre_hooks = !opts.no_scripts
        && (!node.resolved.pre_install.is_empty() || node.resolved.installer.is_some());
    if has_pre_hooks {
        let _script_guard = env_sync.script_lock.lock().await;
        let (extra_env, extra_paths) = env_sync.snapshot();
        let mut pre_ctx = script_ctx.clone();
        pre_ctx.extra_env = extra_env;
        pre_ctx.extra_paths = extra_paths;
        sp.pause();
        if !node.resolved.pre_install.is_empty() {
            platform::run_lifecycle_scripts("pre_install", &node.resolved.pre_install, &pre_ctx)
                .await?;
        }
        if let Some(ref inst_spec) = node.resolved.installer {
            let inst_var_ctx =
                ScoopVarContext::from_paths(paths, &node.name, &node.resolved.version, opts.global)
                    .with_dir(version_dir.clone())
                    .with_fname(last_fname)
                    .with_arch(&node.resolved.architecture);
            run_installer_spec(
                "installer",
                inst_spec,
                &version_dir,
                &inst_var_ctx,
                &pre_ctx,
                true,
            )
            .await?;
        }
        sp.resume(mp, &node.name, "linking & configuring...");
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

    // Remove previous version's shims/shortcuts/psmodule only after the new version is live
    if let Some((_, _, ref old_m)) = old_manifest {
        let _ = remove_app_shims(paths, &old_m.bins, opts.global);
        let _ = remove_app_shortcuts(paths, &old_m.shortcuts, opts.global);
        if let Some(ref psm) = old_m.psmodule {
            let _ = remove_psmodule(paths, psm, opts.global);
        }
    }

    // Create shims, shortcuts, and optional PowerShell module link pointing through `current/`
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
    let psmodule_dir = match node.resolved.psmodule {
        Some(ref psm) => Some(install_psmodule(paths, &node.name, psm, opts.global)?),
        None => None,
    };

    let var_ctx =
        ScoopVarContext::from_paths(paths, &node.name, &node.resolved.version, opts.global)
            .with_arch(&node.resolved.architecture);
    let expanded_notes = var_ctx.expand_lines(&node.resolved.notes);

    // Commit this app's PATH / shims / PSModulePath / env_set BEFORE `post_install` and downstream
    // dependent apps run (matching Scoop's lifecycle order), serialized via `script_lock`.
    // `WM_SETTINGCHANGE` broadcast is still coalesced to once at the end of `execute_plan`.
    {
        let _script_guard = env_sync.script_lock.lock().await;
        let mut batch = EnvBatch::new(paths.base_dir(opts.global), opts.global);
        let mut added_paths: Vec<PathBuf> = Vec::new();
        let mut set_vars: Vec<(String, String)> = Vec::new();

        if let Some((_, _, ref old_m)) = old_manifest {
            for rel in &old_m.env_add_path {
                if let Some(p) = resolve_env_path(&current_dir, rel) {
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
            let shims_dir = paths.shims_dir(opts.global);
            batch.add_path(&shims_dir);
            added_paths.push(shims_dir);
        }
        for rel in &node.resolved.env_add_path {
            if let Some(p) = resolve_env_path(&current_dir, rel) {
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
            env_sync.dirty.store(true, Ordering::Relaxed);
        }
        env_sync.record(&added_paths, &set_vars);

        drop(sp);

        if !opts.no_scripts && !node.resolved.post_install.is_empty() {
            let (extra_env, extra_paths) = env_sync.snapshot();
            let mut post_ctx = script_ctx;
            post_ctx.dir = current_dir;
            post_ctx.extra_env = extra_env;
            post_ctx.extra_paths = extra_paths;
            platform::run_lifecycle_scripts("post_install", &node.resolved.post_install, &post_ctx)
                .await?;
        }
    }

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

    Ok(Some(NodeOutput {
        app_name: node.name,
        notes: expanded_notes,
        suggest: node.resolved.suggest,
    }))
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
