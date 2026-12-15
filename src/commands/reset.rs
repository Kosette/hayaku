use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::cli::ResetArgs;
use crate::config::ScoopPaths;
use crate::core::fs_ops::{resolve_env_path, swap_current_link, validate_path_segment};
use crate::core::lock::AppLock;
use crate::core::persist::{link_persist_entries, unlink_persist_entries};
use crate::core::psmodule::{install_psmodule, remove_psmodule};
use crate::core::shim::{create_app_shims, remove_app_shims};
use crate::core::shortcut::{create_app_shortcuts, remove_app_shortcuts};
use crate::core::state::{
    InstallInfo, InstalledApp, find_installed_app, list_app_versions, list_installed_apps,
    read_installed_app, resolve_install_json, resolve_manifest_json,
};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::manifest::{Manifest, ScoopVarContext};
use crate::platform::{self, EnvBatch};
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: ResetArgs) -> Result<()> {
    let reset_all = args.all || args.apps.iter().any(|a| a == "*");
    if !reset_all && args.apps.is_empty() {
        return Err(HayakuError::Other(
            "specify app name(s), '<app>@<version>', '*', or '--all' to reset".into(),
        ));
    }

    // Validate every non-wildcard argument upfront so invalid/traversal specs never slip through
    let mut parsed_specs = Vec::new();
    for raw in &args.apps {
        if raw == "*" {
            continue;
        }
        parsed_specs.push(AppSpec::parse(raw)?);
    }

    let targets: Vec<(InstalledApp, Option<String>)> = if reset_all {
        let p = paths.clone();
        let global_only = args.global;
        tokio::task::spawn_blocking(move || {
            list_installed_apps(&p)
                .into_iter()
                .filter(|a| !global_only || a.global)
                .map(|a| (a, None))
                .collect()
        })
        .await
        .map_err(|e| HayakuError::Other(e.to_string()))?
    } else {
        let mut list = Vec::new();
        let mut seen = HashSet::new();
        for spec in parsed_specs {
            let inst = if args.global {
                read_installed_app(paths, &spec.name, true)
            } else {
                find_installed_app(paths, &spec.name)
            };
            let Some(inst) = inst else {
                return Err(HayakuError::AppNotInstalled(spec.name));
            };
            if seen.insert((inst.name.to_ascii_lowercase(), inst.global)) {
                list.push((inst, spec.version));
            }
        }
        list
    };

    if targets.is_empty() {
        println!("No installed apps to reset.");
        return Ok(());
    }

    let paths_c = paths.clone();
    let (reset_count, first_err) = tokio::task::spawn_blocking(move || {
        let mut user_env_batch = EnvBatch::new(paths_c.base_dir(false), false);
        let mut global_env_batch = EnvBatch::new(paths_c.base_dir(true), true);
        let mut count = 0usize;
        let mut first_err: Option<HayakuError> = None;

        for (inst, requested_ver) in targets {
            let env_batch = if inst.global {
                &mut global_env_batch
            } else {
                &mut user_env_batch
            };
            match reset_single_app(
                &paths_c,
                &inst,
                requested_ver.as_deref(),
                reset_all,
                env_batch,
            ) {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(e) => {
                    if reset_all {
                        eprintln!(
                            "{}",
                            ui::style_yellow(&format!(
                                "WARN  Failed to reset '{}': {e}",
                                inst.name
                            ))
                        );
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    } else {
                        // Still commit any earlier successful resets before returning the error
                        let _ = user_env_batch.commit();
                        let _ = global_env_batch.commit();
                        return (count, Some(e));
                    }
                }
            }
        }

        if let Err(e) = user_env_batch.commit()
            && first_err.is_none()
        {
            first_err = Some(e);
        }
        if let Err(e) = global_env_batch.commit()
            && first_err.is_none()
        {
            first_err = Some(e);
        }

        (count, first_err)
    })
    .await
    .map_err(|e| HayakuError::Other(e.to_string()))?;

    if reset_count > 0 && first_err.is_none() {
        println!(
            "{}",
            ui::style_green(&format!("Reset {reset_count} app(s) successfully."))
        );
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Reset a single installed app (or switch it to `requested_ver`), returning `Ok(true)` if reset
/// occurred or `Ok(false)` if skipped due to lock contention in `--all` mode.
fn reset_single_app(
    paths: &ScoopPaths,
    inst: &InstalledApp,
    requested_ver: Option<&str>,
    skip_if_locked: bool,
    env_batch: &mut EnvBatch,
) -> Result<bool> {
    let _lock = match AppLock::try_acquire(paths, &inst.name) {
        Ok(l) => l,
        Err(e) if skip_if_locked => {
            eprintln!(
                "{}",
                ui::style_yellow(&format!("WARN  Skipping locked app '{}'.", inst.name))
            );
            let _ = e;
            return Ok(false);
        }
        Err(e) => return Err(e),
    };

    let is_global = inst.global;
    let app_dir = paths.app_dir(&inst.name, is_global);
    let current_dir = paths.app_current_dir(&inst.name, is_global);
    let persist_app_dir = paths.app_persist_dir(&inst.name, is_global);

    // 1. Resolve target version directory & validate BEFORE mutating any existing state
    let target_ver = resolve_target_version(&app_dir, inst, requested_ver)?;
    let target_version_dir = app_dir.join(&target_ver);
    let target_manifest_path = resolve_manifest_json(&target_version_dir);
    let target_manifest = Manifest::from_file(&target_manifest_path)?;

    let arch = read_arch_from_dir(&target_version_dir).unwrap_or_else(|| inst.architecture.clone());
    let target_resolved = target_manifest.resolve_for_arch(&arch);

    ui::verbose(&format!(
        "reset '{}' (global={is_global}, arch={arch}) -> version '{target_ver}'",
        inst.name
    ));

    // 2. Inspect existing active state (best-effort; repair mode tolerates broken current/manifest)
    let old_ver = if platform::is_link(&current_dir) {
        platform::read_link_target(&current_dir)
            .ok()
            .and_then(|t| t.file_name().and_then(|s| s.to_str()).map(str::to_string))
    } else {
        None
    };

    let old_resolved = if current_dir.is_dir() {
        Manifest::from_file(&resolve_manifest_json(&current_dir))
            .ok()
            .map(|m| m.resolve_for_arch(&inst.architecture))
    } else {
        None
    };

    // 3. Preserve install metadata (bucket/architecture/hold) if switching to a version lacking it
    if let Some(ref ov) = old_ver
        && ov != &target_ver
    {
        let old_version_dir = app_dir.join(ov);
        ensure_target_install_metadata(&old_version_dir, &target_version_dir);
        if let Some(ref old_res) = old_resolved {
            let _ = unlink_persist_entries(&old_version_dir, &old_res.persist);
        }
    }

    // 4. Remove old shims, shortcuts, psmodule, and obsolete env entries
    if let Some(ref old_res) = old_resolved {
        let _ = remove_app_shims(paths, &old_res.bins, is_global);
        let _ = remove_app_shortcuts(paths, &old_res.shortcuts, is_global);
        if let Some(ref old_psm) = old_res.psmodule {
            let _ = remove_psmodule(paths, old_psm, is_global);
        }
        for rel in &old_res.env_add_path {
            if let Some(p) = resolve_env_path(&current_dir, rel) {
                env_batch.remove_path(&p);
            }
        }
        for k in old_res.env_set.keys() {
            if !target_resolved.env_set.contains_key(k) {
                env_batch.remove_var(k);
            }
        }
    }

    // 5. Swap `current` link and relink persist entries (preserving persist/<app> data!)
    swap_current_link(&app_dir, &target_version_dir)?;
    link_persist_entries(
        &target_version_dir,
        &persist_app_dir,
        &target_resolved.persist,
    )?;

    // 6. Recreate shims, shortcuts, psmodule, and environment bindings
    let var_ctx = ScoopVarContext::from_paths(paths, &inst.name, &target_ver, is_global)
        .with_dir(current_dir.clone())
        .with_arch(&arch);

    create_app_shims(
        paths,
        &inst.name,
        &target_ver,
        &target_resolved.bins,
        is_global,
    )?;
    create_app_shortcuts(
        paths,
        &inst.name,
        &target_ver,
        &target_resolved.shortcuts,
        is_global,
    )?;

    env_batch.add_path(&paths.shims_dir(is_global));
    if let Some(ref psm) = target_resolved.psmodule {
        let modules_dir = install_psmodule(paths, &inst.name, psm, is_global)?;
        env_batch.add_psmodule_path(&modules_dir);
    }
    for rel in &target_resolved.env_add_path {
        if let Some(p) = resolve_env_path(&current_dir, rel) {
            env_batch.add_path(&p);
        }
    }
    for (k, v) in &target_resolved.env_set {
        env_batch.set_var(k, &var_ctx.expand_str(v));
    }

    println!(
        "Resetting {} ({})...",
        ui::style_cyan(&inst.name),
        target_ver
    );
    Ok(true)
}

fn resolve_target_version(
    app_dir: &Path,
    inst: &InstalledApp,
    requested_ver: Option<&str>,
) -> Result<String> {
    if let Some(ver) = requested_ver {
        let clean = validate_path_segment(ver, "version")?;
        if clean.eq_ignore_ascii_case("current") {
            return Err(HayakuError::Other(
                "unsafe version 'current': reserved directory name".into(),
            ));
        }
        if app_dir.join(clean).is_dir() {
            return Ok(clean.to_string());
        }
        let available = list_app_versions(app_dir);
        let hint = if available.is_empty() {
            "no version directories found".to_string()
        } else {
            format!("installed versions: {}", available.join(", "))
        };
        return Err(HayakuError::Other(format!(
            "version '{}' of '{}' is not installed ({hint})",
            clean, inst.name
        )));
    }

    // No explicit version requested: prefer current link's target if valid, else latest installed dir
    let current_dir = app_dir.join("current");
    if platform::is_link(&current_dir)
        && let Ok(target) = platform::read_link_target(&current_dir)
        && let Some(seg) = target.file_name().and_then(|s| s.to_str())
        && validate_path_segment(seg, "version").is_ok()
        && !seg.eq_ignore_ascii_case("current")
        && app_dir.join(seg).is_dir()
    {
        return Ok(seg.to_string());
    }

    if !inst.failed
        && inst.version != "unknown"
        && validate_path_segment(&inst.version, "version").is_ok()
        && app_dir.join(&inst.version).is_dir()
    {
        return Ok(inst.version.clone());
    }

    list_app_versions(app_dir)
        .into_iter()
        .last()
        .ok_or_else(|| {
            HayakuError::Other(format!(
                "no installed version directory found for '{}'",
                inst.name
            ))
        })
}

fn read_arch_from_dir(dir: &Path) -> Option<String> {
    let p = resolve_install_json(dir);
    let raw = fs::read_to_string(&p).ok()?;
    let info: InstallInfo =
        serde_json::from_str(crate::core::fs_ops::strip_utf8_bom_str(&raw)).ok()?;
    info.architecture
}

fn ensure_target_install_metadata(old_version_dir: &Path, target_version_dir: &Path) {
    if resolve_install_json(target_version_dir).is_file() {
        return;
    }
    let old_meta = resolve_install_json(old_version_dir);
    if old_meta.is_file()
        && let Some(fname) = old_meta.file_name()
    {
        let _ = fs::copy(&old_meta, target_version_dir.join(fname));
    }
}
