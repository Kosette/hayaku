use std::collections::BTreeMap;
use std::path::Path;

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};

use crate::error::{HayakuError, Result};
use crate::platform::windows::to_wide_null;

pub struct EnvBatchImpl {
    global: bool,
    add_paths: Vec<String>,
    remove_paths: Vec<String>,
    add_psmodule_paths: Vec<String>,
    set_vars: BTreeMap<String, String>,
    remove_vars: Vec<String>,
}

impl EnvBatchImpl {
    pub fn new(_scoop_root: &Path, global: bool) -> Self {
        Self {
            global,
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
        if self.commit_no_broadcast()? {
            broadcast_env_change();
        }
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

        let env_key = if self.global {
            RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey_with_flags(
                    r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
                    KEY_READ | KEY_WRITE,
                )
                .map_err(|e| {
                    HayakuError::Platform(format!("failed to open machine registry env key: {e}"))
                })?
        } else {
            let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
                .create_subkey("Environment")
                .map_err(|e| {
                    HayakuError::Platform(format!("failed to open user registry env key: {e}"))
                })?;
            key
        };

        let mut changed = false;

        if !self.add_paths.is_empty() || !self.remove_paths.is_empty() {
            let current_path: String = env_key.get_value("Path").unwrap_or_default();
            let mut entries: Vec<String> = current_path
                .split(';')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect();
            let mut path_changed = false;

            for rm in &self.remove_paths {
                let norm = normalize_win_path(rm);
                let before = entries.len();
                entries.retain(|e| normalize_win_path(e) != norm);
                if entries.len() != before {
                    path_changed = true;
                }
            }

            // Prepend new entries in declared order (matching original Scoop's Add-Path behavior)
            let mut to_prepend: Vec<String> = Vec::new();
            for add in &self.add_paths {
                let norm = normalize_win_path(add);
                if !entries.iter().any(|e| normalize_win_path(e) == norm)
                    && !to_prepend.iter().any(|e| normalize_win_path(e) == norm)
                {
                    to_prepend.push(add.clone());
                }
            }
            if !to_prepend.is_empty() {
                to_prepend.append(&mut entries);
                entries = to_prepend;
                path_changed = true;
            }

            if path_changed {
                let joined = entries.join(";");
                write_reg_string_preserving_type(&env_key, "Path", &joined)?;
                changed = true;
            }
        }

        if !self.add_psmodule_paths.is_empty() {
            let current: String = env_key.get_value("PSModulePath").unwrap_or_default();
            let mut entries: Vec<String> = current
                .split(';')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect();
            let mut to_prepend: Vec<String> = Vec::new();

            for add in &self.add_psmodule_paths {
                let norm = normalize_win_path(add);
                if !entries.iter().any(|e| normalize_win_path(e) == norm)
                    && !to_prepend.iter().any(|e| normalize_win_path(e) == norm)
                {
                    to_prepend.push(add.clone());
                }
            }

            if !to_prepend.is_empty() {
                to_prepend.append(&mut entries);
                let joined = to_prepend.join(";");
                write_reg_string_preserving_type(&env_key, "PSModulePath", &joined)?;
                changed = true;
            }
        }

        for k in self.remove_vars {
            if self.set_vars.keys().any(|sk| sk.eq_ignore_ascii_case(&k)) {
                continue;
            }
            if env_key.delete_value(&k).is_ok() {
                changed = true;
            }
        }

        for (k, v) in self.set_vars {
            write_reg_string_preserving_type(&env_key, &k, &v)?;
            changed = true;
        }

        Ok(changed)
    }
}

/// Write a Windows environment registry value while preserving `REG_EXPAND_SZ` (or using it
/// whenever the value contains `%...%` variable references) so `%SystemRoot%` etc. keep expanding.
fn write_reg_string_preserving_type(env_key: &RegKey, name: &str, value: &str) -> Result<()> {
    use winreg::RegValue;
    use winreg::enums::{REG_EXPAND_SZ, REG_SZ};

    let keep_expand = matches!(
        env_key.get_raw_value(name).map(|v| v.vtype),
        Ok(REG_EXPAND_SZ)
    ) || value.contains('%');

    let bytes: Vec<u8> = to_wide_null(std::ffi::OsStr::new(value))
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    let raw = RegValue {
        bytes: bytes.into(),
        vtype: if keep_expand { REG_EXPAND_SZ } else { REG_SZ },
    };
    env_key
        .set_raw_value(name, &raw)
        .map_err(|e| HayakuError::Platform(format!("failed to write {name}: {e}")))?;
    Ok(())
}

fn normalize_win_path(p: &str) -> String {
    p.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

pub fn broadcast_env_change() {
    let wide = to_wide_null(std::ffi::OsStr::new("Environment"));
    unsafe {
        let mut _result: usize = 0;
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(wide.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&mut _result),
        );
    }
}
