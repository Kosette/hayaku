use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::error::{HayakuError, Result};
use crate::platform::ScriptContext;

pub fn create_dir_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }
    if is_link(link) || link.exists() {
        let _ = remove_link(link);
    }
    std::os::unix::fs::symlink(target, link).map_err(|e| HayakuError::io_path(link, e))
}

pub fn create_file_link(link: &Path, target: &Path) -> Result<()> {
    create_dir_link(link, target)
}

pub fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn remove_link(link: &Path) -> Result<()> {
    match fs::symlink_metadata(link) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.is_file() {
                fs::remove_file(link).map_err(|e| HayakuError::io_path(link, e))?;
            } else if meta.is_dir() {
                fs::remove_dir(link).map_err(|e| HayakuError::io_path(link, e))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(HayakuError::io_path(link, e)),
    }
}

pub fn read_link_target(link: &Path) -> Result<PathBuf> {
    fs::read_link(link).map_err(|e| HayakuError::io_path(link, e))
}

pub fn create_shim(
    shims_dir: &Path,
    _scoop_root: &Path,
    target: &Path,
    alias: &str,
    args: &[String],
) -> Result<()> {
    fs::create_dir_all(shims_dir).map_err(|e| HayakuError::io_path(shims_dir, e))?;

    let target_str = target.to_string_lossy();
    let args_str = args.join(" ");

    // Write Scoop-compatible .shim metadata file
    let shim_file = shims_dir.join(format!("{alias}.shim"));
    let mut shim_content = format!("path = \"{target_str}\"\n");
    if !args_str.is_empty() {
        shim_content.push_str(&format!("args = {args_str}\n"));
    }
    fs::write(&shim_file, shim_content).map_err(|e| HayakuError::io_path(&shim_file, e))?;

    // Write an executable POSIX shim script so integration tests can invoke it directly on Linux
    let exec_path = shims_dir.join(alias);
    let quoted_target = target_str.replace('\'', "'\\''");
    let quoted_args: Vec<String> = args
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
        .collect();
    let script = if quoted_args.is_empty() {
        format!("#!/bin/sh\nexec '{quoted_target}' \"$@\"\n")
    } else {
        format!(
            "#!/bin/sh\nexec '{quoted_target}' {} \"$@\"\n",
            quoted_args.join(" ")
        )
    };
    fs::write(&exec_path, script).map_err(|e| HayakuError::io_path(&exec_path, e))?;
    let mut perms = fs::metadata(&exec_path)
        .map_err(|e| HayakuError::io_path(&exec_path, e))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exec_path, perms).map_err(|e| HayakuError::io_path(&exec_path, e))?;
    Ok(())
}

pub fn remove_shim(shims_dir: &Path, alias: &str) -> Result<()> {
    for ext in ["shim", "exe", "cmd", "bat", "ps1"] {
        let p = shims_dir.join(format!("{alias}.{ext}"));
        if p.exists() || is_link(&p) {
            let _ = fs::remove_file(&p);
        }
    }
    let bare = shims_dir.join(alias);
    if bare.exists() || is_link(&bare) {
        let _ = fs::remove_file(&bare);
    }
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SimEnvState {
    path: Vec<String>,
    vars: BTreeMap<String, String>,
}

pub struct EnvBatchImpl {
    state_file: PathBuf,
    add_paths: Vec<String>,
    remove_paths: Vec<String>,
    add_psmodule_paths: Vec<String>,
    set_vars: BTreeMap<String, String>,
    remove_vars: Vec<String>,
}

impl EnvBatchImpl {
    pub fn new(scoop_root: &Path, global: bool) -> Self {
        let name = if global {
            ".sim_env_global.json"
        } else {
            ".sim_env.json"
        };
        Self {
            state_file: scoop_root.join(name),
            add_paths: Vec::new(),
            remove_paths: Vec::new(),
            add_psmodule_paths: Vec::new(),
            set_vars: BTreeMap::new(),
            remove_vars: Vec::new(),
        }
    }

    pub fn add_path(&mut self, path: &Path) {
        self.add_paths.push(path.to_string_lossy().into_owned());
    }

    pub fn remove_path(&mut self, path: &Path) {
        self.remove_paths.push(path.to_string_lossy().into_owned());
    }

    pub fn add_psmodule_path(&mut self, path: &Path) {
        self.add_psmodule_paths
            .push(path.to_string_lossy().into_owned());
    }

    pub fn set_var(&mut self, key: &str, value: &str) {
        self.set_vars.insert(key.to_string(), value.to_string());
    }

    pub fn remove_var(&mut self, key: &str) {
        self.remove_vars.push(key.to_string());
    }

    pub fn commit(self) -> Result<()> {
        let _ = self.commit_no_broadcast()?;
        Ok(())
    }

    pub fn commit_no_broadcast(self) -> Result<bool> {
        if self.add_paths.is_empty()
            && self.remove_paths.is_empty()
            && self.add_psmodule_paths.is_empty()
            && self.set_vars.is_empty()
            && self.remove_vars.is_empty()
        {
            return Ok(false);
        }

        if let Some(parent) = self.state_file.parent() {
            fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
        }

        let mut state: SimEnvState = if self.state_file.is_file() {
            let data = fs::read_to_string(&self.state_file)
                .map_err(|e| HayakuError::io_path(&self.state_file, e))?;
            serde_json::from_str(&data).unwrap_or_default()
        } else {
            SimEnvState::default()
        };

        for rm in &self.remove_paths {
            state.path.retain(|p| p != rm);
        }
        // Prepend new entries in declared order (matching Windows/Scoop behavior)
        let mut to_prepend: Vec<String> = Vec::new();
        for add in &self.add_paths {
            if !state.path.iter().any(|p| p == add) && !to_prepend.iter().any(|p| p == add) {
                to_prepend.push(add.clone());
            }
        }
        if !to_prepend.is_empty() {
            to_prepend.append(&mut state.path);
            state.path = to_prepend;
        }
        for k in self.remove_vars {
            state.vars.remove(&k);
        }
        for (k, v) in self.set_vars {
            state.vars.insert(k, v);
        }
        if !self.add_psmodule_paths.is_empty() {
            let existing = state.vars.get("PSModulePath").cloned().unwrap_or_default();
            let mut entries: Vec<String> = existing
                .split(':')
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .collect();
            let mut prepend_ps: Vec<String> = Vec::new();
            for add in &self.add_psmodule_paths {
                if !entries.iter().any(|p| p == add) && !prepend_ps.iter().any(|p| p == add) {
                    prepend_ps.push(add.clone());
                }
            }
            if !prepend_ps.is_empty() {
                prepend_ps.append(&mut entries);
                entries = prepend_ps;
            }
            state
                .vars
                .insert("PSModulePath".to_string(), entries.join(":"));
        }

        let tmp = self.state_file.with_extension("json.tmp");
        let serialized = serde_json::to_string_pretty(&state).map_err(|e| HayakuError::Json {
            context: "sim env state".into(),
            source: e,
        })?;
        fs::write(&tmp, serialized).map_err(|e| HayakuError::io_path(&tmp, e))?;
        fs::rename(&tmp, &self.state_file)
            .map_err(|e| HayakuError::io_path(&self.state_file, e))?;
        Ok(true)
    }
}

pub fn broadcast_env_change() {}

pub async fn run_lifecycle_scripts(
    phase: &str,
    scripts: &[String],
    ctx: &ScriptContext,
) -> Result<()> {
    // On Linux simulation mode, record lifecycle hooks deterministically into <scoop_root>/.sim_hooks.log
    let log_path = ctx.scoop_dir.join(".sim_hooks.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| HayakuError::io_path(&log_path, e))?;
    let env_summary = ctx
        .extra_env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",");
    writeln!(
        f,
        "phase={phase} cmd={} app={} version={} dir={} env=[{env_summary}] scripts={}",
        ctx.cmd,
        ctx.app,
        ctx.version,
        ctx.dir.display(),
        scripts.join(" ; ")
    )
    .map_err(|e| HayakuError::io_path(&log_path, e))?;
    Ok(())
}

pub async fn run_installer_file(
    phase: &str,
    file_path: &Path,
    args: &[String],
    work_dir: &Path,
    ctx: &ScriptContext,
) -> Result<()> {
    let log_path = ctx.scoop_dir.join(".sim_hooks.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| HayakuError::io_path(&log_path, e))?;
    writeln!(
        f,
        "phase={phase}_file cmd={} app={} file={} args={} dir={}",
        ctx.cmd,
        ctx.app,
        file_path.display(),
        args.join(" "),
        work_dir.display()
    )
    .map_err(|e| HayakuError::io_path(&log_path, e))?;
    Ok(())
}

pub fn create_shortcut(
    scoop_root: &Path,
    _global: bool,
    name: &str,
    target: &Path,
    working_dir: &Path,
    args: Option<&str>,
    icon: Option<(&Path, i32)>,
) -> Result<()> {
    let dir = scoop_root.join(".sim_shortcuts");
    let rel = name.replace('\\', "/");
    let lnk = dir.join(format!("{rel}.lnk"));
    if let Some(p) = lnk.parent() {
        fs::create_dir_all(p).map_err(|e| HayakuError::io_path(p, e))?;
    }
    let body = format!(
        "target={}\nworking_dir={}\nargs={}\nicon={:?}\n",
        target.display(),
        working_dir.display(),
        args.unwrap_or(""),
        icon
    );
    fs::write(&lnk, body).map_err(|e| HayakuError::io_path(&lnk, e))
}

pub fn remove_shortcut(scoop_root: &Path, _global: bool, name: &str) -> Result<()> {
    let lnk = scoop_root
        .join(".sim_shortcuts")
        .join(format!("{}.lnk", name.replace('\\', "/")));
    if lnk.exists() {
        let _ = fs::remove_file(&lnk);
    }
    Ok(())
}
