use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{HayakuError, Result};
use crate::platform::windows::to_wide_null;

fn startmenu_scoop_dir(global: bool) -> Result<PathBuf> {
    let base = if global {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
    } else {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| {
                HayakuError::Platform("APPDATA environment variable is not set".into())
            })?
    };
    Ok(base.join(r"Microsoft\Windows\Start Menu\Programs\Scoop Apps"))
}

/// Prevent `..` or drive prefix traversal outside Start Menu Scoop Apps directory.
fn safe_shortcut_lnk_path(base: &Path, name: &str) -> Result<PathBuf> {
    use std::path::Component;
    let rel = name.replace('/', "\\");
    let mut clean = PathBuf::new();
    for comp in Path::new(&rel).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(HayakuError::Platform(format!(
                    "unsafe shortcut name '{name}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(HayakuError::Platform("empty shortcut name".into()));
    }
    let mut lnk = base.join(clean);
    let has_lnk = lnk
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false);
    if !has_lnk {
        let mut os = lnk.into_os_string();
        os.push(".lnk");
        lnk = PathBuf::from(os);
    }
    Ok(lnk)
}

pub fn create_shortcut(
    _scoop_root: &Path,
    global: bool,
    name: &str,
    target: &Path,
    working_dir: &Path,
    args: Option<&str>,
    icon: Option<(&Path, i32)>,
) -> Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    let base_dir = startmenu_scoop_dir(global)?;
    let lnk_path = safe_shortcut_lnk_path(&base_dir, name)?;
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
    }

    let target_w = to_wide_null(target.as_os_str());
    let work_w = to_wide_null(working_dir.as_os_str());
    let args_w = args.map(|a| to_wide_null(std::ffi::OsStr::new(a)));
    let icon_w = icon.map(|(p, idx)| (to_wide_null(p.as_os_str()), idx));
    let lnk_w = to_wide_null(lnk_path.as_os_str());

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Only call CoUninitialize if this call actually initialized COM on the current thread
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com_guard = ComGuard(hr.is_ok());

        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| {
                HayakuError::Platform(format!("CoCreateInstance(ShellLink) failed: {e}"))
            })?;

        shell_link
            .SetPath(PCWSTR::from_raw(target_w.as_ptr()))
            .map_err(|e| HayakuError::Platform(format!("IShellLinkW::SetPath failed: {e}")))?;
        shell_link
            .SetWorkingDirectory(PCWSTR::from_raw(work_w.as_ptr()))
            .map_err(|e| {
                HayakuError::Platform(format!("IShellLinkW::SetWorkingDirectory failed: {e}"))
            })?;

        if let Some(ref a) = args_w {
            shell_link
                .SetArguments(PCWSTR::from_raw(a.as_ptr()))
                .map_err(|e| {
                    HayakuError::Platform(format!("IShellLinkW::SetArguments failed: {e}"))
                })?;
        }
        if let Some((ref ip, idx)) = icon_w {
            shell_link
                .SetIconLocation(PCWSTR::from_raw(ip.as_ptr()), idx)
                .map_err(|e| {
                    HayakuError::Platform(format!("IShellLinkW::SetIconLocation failed: {e}"))
                })?;
        }

        let persist: IPersistFile = shell_link
            .cast()
            .map_err(|e| HayakuError::Platform(format!("cast to IPersistFile failed: {e}")))?;
        persist
            .Save(PCWSTR::from_raw(lnk_w.as_ptr()), true)
            .map_err(|e| {
                HayakuError::Platform(format!("IPersistFile::Save({:?}) failed: {e}", lnk_path))
            })?;
    }

    Ok(())
}

pub fn remove_shortcut(_scoop_root: &Path, global: bool, name: &str) -> Result<()> {
    let base_dir = startmenu_scoop_dir(global)?;
    let lnk_path = safe_shortcut_lnk_path(&base_dir, name)?;
    if lnk_path.exists() {
        let _ = fs::remove_file(&lnk_path);
    }
    // Remove now-empty subdirectories (e.g. "Git\Git Bash") while preserving the Scoop Apps root
    let mut cur = lnk_path.parent();
    while let Some(dir) = cur {
        if dir == base_dir || !dir.starts_with(&base_dir) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
    Ok(())
}
