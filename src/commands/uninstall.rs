use std::path::PathBuf;

use crate::cli::UninstallArgs;
use crate::config::ScoopPaths;
use crate::core::fs_ops::atomic_remove_dir_parallel;
use crate::core::lock::AppLock;
use crate::core::persist::unlink_persist_entries;
use crate::core::shim::remove_app_shims;
use crate::core::shortcut::remove_app_shortcuts;
use crate::core::state::{
    find_installed_app, list_app_versions, list_installed_apps, read_installed_app,
    resolve_manifest_json,
};
use crate::error::{HayakuError, Result};
use crate::manifest::Manifest;
use crate::manifest::partial::VersionOnlyManifest;
use crate::manifest::spec::AppSpec;
use crate::platform::{self, EnvBatch, ScriptContext};
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: UninstallArgs) -> Result<()> {
    let all_installed = {
        let p = paths.clone();
        tokio::task::spawn_blocking(move || list_installed_apps(&p))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?
    };

    let mut env_batch = EnvBatch::new(paths.base_dir(args.global), args.global);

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

        let _lock = AppLock::try_acquire(paths, &inst.name)?;
        let is_global = inst.global;

        // Warn if other installed apps depend on this app
        let dependents = find_reverse_dependents(&all_installed, &inst.name);
        if !dependents.is_empty() {
            eprintln!(
                "{}",
                ui::style_yellow(&format!(
                    "WARN  '{}' is required by: {}",
                    inst.name,
                    dependents.join(", ")
                ))
            );
        }

        let app_dir = paths.app_dir(&inst.name, is_global);
        let current_dir = paths.app_current_dir(&inst.name, is_global);
        let persist_app_dir = paths.app_persist_dir(&inst.name, is_global);

        let manifest_path = resolve_manifest_json(&inst.current_dir);
        let resolved = Manifest::from_file(&manifest_path)
            .ok()
            .map(|m| m.resolve_for_arch(&inst.architecture));

        let script_ctx = ScriptContext {
            app: inst.name.clone(),
            version: inst.version.clone(),
            bucket: inst.bucket.clone(),
            architecture: inst.architecture.clone(),
            global: is_global,
            dir: inst.current_dir.clone(),
            original_dir: inst.current_dir.clone(),
            persist_dir: persist_app_dir.clone(),
            scoop_dir: paths.base_dir(is_global).to_path_buf(),
        };

        if let Some(ref res) = resolved {
            if !args.no_scripts && !res.pre_uninstall.is_empty() {
                platform::run_lifecycle_scripts("pre_uninstall", &res.pre_uninstall, &script_ctx)
                    .await?;
            }

            // Remove shims
            remove_app_shims(paths, &res.bins, is_global)?;
            remove_app_shortcuts(paths, &res.shortcuts, is_global)?;

            // Queue batched PATH / env_set removals
            for rel in &res.env_add_path {
                let p: PathBuf = if rel == "." {
                    current_dir.clone()
                } else {
                    current_dir.join(rel.replace('\\', "/"))
                };
                env_batch.remove_path(&p);
            }
            for k in res.env_set.keys() {
                env_batch.remove_var(k);
            }

            // Explicitly unlink persist entries in ALL version directories before deletion
            for ver in list_app_versions(&app_dir) {
                let vdir = app_dir.join(ver);
                let _ = unlink_persist_entries(&vdir, &res.persist);
            }
        }

        // Unlink `current` junction/symlink first
        if platform::is_link(&current_dir) {
            platform::remove_link(&current_dir)?;
        }

        // Parallel junction-safe atomic deletion of `apps/<app>`
        let app_dir_c = app_dir.clone();
        tokio::task::spawn_blocking(move || atomic_remove_dir_parallel(&app_dir_c))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;

        // Optionally purge persistent data
        if args.purge && persist_app_dir.exists() {
            let pdir_c = persist_app_dir.clone();
            tokio::task::spawn_blocking(move || atomic_remove_dir_parallel(&pdir_c))
                .await
                .map_err(|e| HayakuError::Other(e.to_string()))??;
        }

        if let Some(ref res) = resolved
            && !args.no_scripts
            && !res.post_uninstall.is_empty()
        {
            platform::run_lifecycle_scripts("post_uninstall", &res.post_uninstall, &script_ctx)
                .await?;
        }

        println!(
            "{}",
            ui::style_green(&format!("'{}' was uninstalled.", inst.name))
        );
    }

    env_batch.commit()?;
    Ok(())
}

fn find_reverse_dependents(
    installed: &[crate::core::state::InstalledApp],
    target: &str,
) -> Vec<String> {
    let mut deps = Vec::new();
    for app in installed {
        if app.name.eq_ignore_ascii_case(target) {
            continue;
        }
        let manifest_path = resolve_manifest_json(&app.current_dir);
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            continue;
        };
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let Ok(m) = serde_json::from_slice::<VersionOnlyManifest>(slice) else {
            continue;
        };
        if let Some(dep_list) = m.depends {
            let matches = dep_list.into_vec().into_iter().any(|d| {
                AppSpec::parse(&d)
                    .map(|s| s.name.eq_ignore_ascii_case(target))
                    .unwrap_or(false)
            });
            if matches {
                deps.push(app.name.clone());
            }
        }
    }
    deps
}
