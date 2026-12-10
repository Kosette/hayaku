use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::core::fs_ops::remove_dir_parallel_safe;
use crate::error::{HayakuError, Result};
use crate::manifest::PersistSpec;
use crate::platform;

/// 校验并拼接相对路径，防止畸形 manifest 通过 `..` 或绝对路径越界。
fn safe_join_rel(base: &Path, rel: &str) -> Result<PathBuf> {
    let normalized = rel.replace('\\', "/");
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HayakuError::Other(format!(
                    "unsafe persist path '{rel}': path traversal is not allowed"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(HayakuError::Other(format!(
            "invalid empty persist path '{rel}'"
        )));
    }
    Ok(base.join(clean))
}

/// Link Scoop `persist` entries between `version_dir` and `persist_app_dir`.
pub fn link_persist_entries(
    version_dir: &Path,
    persist_app_dir: &Path,
    specs: &[PersistSpec],
) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(persist_app_dir).map_err(|e| HayakuError::io_path(persist_app_dir, e))?;

    for spec in specs {
        let src_path = safe_join_rel(version_dir, &spec.source)?;
        let dst_path = safe_join_rel(persist_app_dir, &spec.target)?;

        if let Some(parent) = src_path.parent() {
            fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
        }
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
        }

        if dst_path.exists() {
            // 已有持久化数据优先：清理新版本解压出来的默认目录/文件，再建链指向 persist
            if platform::is_link(&src_path) {
                platform::remove_link(&src_path)?;
            } else if src_path.is_dir() {
                remove_dir_parallel_safe(&src_path)?;
            } else if fs::symlink_metadata(&src_path).is_ok() {
                fs::remove_file(&src_path).map_err(|e| HayakuError::io_path(&src_path, e))?;
            }

            if dst_path.is_dir() {
                platform::create_dir_link(&src_path, &dst_path)?;
            } else {
                platform::create_file_link(&src_path, &dst_path)?;
            }
        } else if src_path.exists() && !platform::is_link(&src_path) {
            // 首次安装且压缩包带默认配置：迁移进 persist 后再反向建链
            let is_dir = src_path.is_dir();
            move_to_persist(&src_path, &dst_path, is_dir)?;
            if is_dir {
                platform::create_dir_link(&src_path, &dst_path)?;
            } else {
                platform::create_file_link(&src_path, &dst_path)?;
            }
        } else {
            // 两端都不存在时与原版 Scoop 一致：一律创建目录（避免误判 conf.d 等带点号目录）
            if platform::is_link(&src_path) {
                platform::remove_link(&src_path)?;
            }
            fs::create_dir_all(&dst_path).map_err(|e| HayakuError::io_path(&dst_path, e))?;
            platform::create_dir_link(&src_path, &dst_path)?;
        }
    }

    Ok(())
}

/// 优先原子 rename；若 apps/ 与 persist/ 跨盘符则安全拷贝后删除源路径。
fn move_to_persist(src: &Path, dst: &Path, is_dir: bool) -> Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device_error(&e) => {
            if is_dir {
                copy_dir_recursive(src, dst)?;
                remove_dir_parallel_safe(src)?;
            } else {
                fs::copy(src, dst).map_err(|err| HayakuError::io_path(dst, err))?;
                fs::remove_file(src).map_err(|err| HayakuError::io_path(src, err))?;
            }
            Ok(())
        }
        Err(e) => Err(HayakuError::io_path(dst, e)),
    }
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    // Windows ERROR_NOT_SAME_DEVICE = 17; Unix EXDEV = 18
    matches!(err.raw_os_error(), Some(17) | Some(18))
        || err.kind() == std::io::ErrorKind::CrossesDevices
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).map_err(|e| HayakuError::io_path(dst, e))?;
    for entry in fs::read_dir(src).map_err(|e| HayakuError::io_path(src, e))? {
        let entry = entry?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if platform::is_link(&s) {
            continue;
        }
        if s.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else {
            fs::copy(&s, &d).map_err(|e| HayakuError::io_path(&d, e))?;
        }
    }
    Ok(())
}

/// Unlink all `persist` links in `version_dir` without touching `persist_app_dir`.
pub fn unlink_persist_entries(version_dir: &Path, specs: &[PersistSpec]) -> Result<()> {
    for spec in specs {
        let Ok(src_path) = safe_join_rel(version_dir, &spec.source) else {
            continue;
        };
        if platform::is_link(&src_path) {
            platform::remove_link(&src_path)?;
        }
    }
    Ok(())
}
