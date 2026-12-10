use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};

use crate::error::{HayakuError, Result};

/// Extract an archive (or place a standalone binary) into `dest_dir`,
/// stripping `extract_dir` inline where possible and rejecting path traversal (zip-slip).
pub fn extract_archive(
    archive_path: &Path,
    logical_filename: &str,
    dest_dir: &Path,
    extract_dir: Option<&str>,
    extract_to: Option<&str>,
) -> Result<()> {
    let target_dir = match extract_to.filter(|s| !s.is_empty()) {
        Some(sub) => dest_dir.join(sub),
        None => dest_dir.to_path_buf(),
    };
    fs::create_dir_all(&target_dir).map_err(|e| HayakuError::io_path(&target_dir, e))?;

    let lower = logical_filename.to_ascii_lowercase();
    let norm_prefix = normalize_extract_prefix(extract_dir);

    if lower.ends_with(".zip") || lower.ends_with(".nupkg") {
        extract_zip(archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        let dec = GzDecoder::new(BufReader::with_capacity(128 * 1024, f));
        extract_tar_reader(dec, archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        let mut reader = BufReader::with_capacity(128 * 1024, f);
        let mut decompressed = Vec::new();
        lzma_rs::xz_decompress(&mut reader, &mut decompressed).map_err(|e| {
            HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!("xz decompression failed: {e}"),
            }
        })?;
        extract_tar_reader(
            io::Cursor::new(decompressed),
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
        )
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        let dec = ruzstd::decoding::StreamingDecoder::new(BufReader::with_capacity(128 * 1024, f))
            .map_err(|e| HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!("zstd init failed: {e}"),
            })?;
        extract_tar_reader(dec, archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        let dec = bzip2_rs::DecoderReader::new(BufReader::with_capacity(128 * 1024, f));
        extract_tar_reader(dec, archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        extract_tar_reader(
            BufReader::with_capacity(128 * 1024, f),
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
        )
    } else if lower.ends_with(".7z") {
        extract_7z(archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".msi") {
        extract_msi(archive_path, &target_dir)
    } else {
        // Standalone file / binary (e.g., .exe, .sh, .jar, etc.)
        let out_path = target_dir.join(logical_filename);
        fs::copy(archive_path, &out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        #[cfg(unix)]
        {
            if lower.ends_with(".sh") || !logical_filename.contains('.') {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&out_path) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(&out_path, perms);
                }
            }
        }
        Ok(())
    }
}

fn normalize_extract_prefix(extract_dir: Option<&str>) -> Option<String> {
    extract_dir
        .map(|s| s.replace('\\', "/").trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

/// Strip `extract_dir` prefix and validate path has no traversal components (`..` / root).
fn map_entry_path(raw: &Path, extract_prefix: Option<&str>) -> Option<PathBuf> {
    let normalized = raw.to_string_lossy().replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');

    let relative = match extract_prefix {
        Some(prefix) => {
            if trimmed == prefix {
                return None;
            }
            let with_slash = format!("{prefix}/");
            trimmed.strip_prefix(&with_slash)?
        }
        None => trimmed,
    };

    if relative.is_empty() {
        return None;
    }

    let mut clean = PathBuf::new();
    for comp in Path::new(relative).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            // Reject zip-slip / path traversal attempts
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    (!clean.as_os_str().is_empty()).then_some(clean)
}

fn extract_zip(archive_path: &Path, dest_dir: &Path, extract_prefix: Option<&str>) -> Result<()> {
    let file = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    let mut archive =
        zip::ZipArchive::new(BufReader::with_capacity(128 * 1024, file)).map_err(|e| {
            HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: e.to_string(),
            }
        })?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: e.to_string(),
        })?;

        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(rel) = map_entry_path(&enclosed, extract_prefix) else {
            continue;
        };
        let out_path = dest_dir.join(&rel);

        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
            }
            let mut out_file =
                File::create(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
            io::copy(&mut entry, &mut out_file).map_err(|e| HayakuError::io_path(&out_path, e))?;

            #[cfg(unix)]
            {
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

fn extract_tar_reader<R: io::Read>(
    reader: R,
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().map_err(|e| HayakuError::Extract {
        archive: archive_path.display().to_string(),
        message: e.to_string(),
    })?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: e.to_string(),
        })?;
        let path = entry.path().map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: e.to_string(),
        })?;
        let Some(rel) = map_entry_path(&path, extract_prefix) else {
            continue;
        };
        let out_path = dest_dir.join(&rel);

        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
            }
            let mut out_file =
                File::create(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
            io::copy(&mut entry, &mut out_file).map_err(|e| HayakuError::io_path(&out_path, e))?;

            #[cfg(unix)]
            {
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

fn extract_7z(archive_path: &Path, dest_dir: &Path, extract_prefix: Option<&str>) -> Result<()> {
    let work_dir = if extract_prefix.is_some() {
        dest_dir.join(".7z_staging")
    } else {
        dest_dir.to_path_buf()
    };
    fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;

    let native_res = sevenz_rust2::decompress_file(archive_path, &work_dir);
    if let Err(native_err) = native_res {
        // Fallback to external `7z` binary if installed (handles encrypted / exotic filters)
        let status = std::process::Command::new("7z")
            .arg("x")
            .arg("-y")
            .arg(format!("-o{}", work_dir.display()))
            .arg(archive_path)
            .output();
        match status {
            Ok(out) if out.status.success() => {}
            _ => {
                return Err(HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("native 7z failed ({native_err}) and external 7z unavailable"),
                });
            }
        }
    }

    if let Some(prefix) = extract_prefix {
        let src_sub = work_dir.join(prefix);
        if src_sub.is_dir() {
            for entry in fs::read_dir(&src_sub).map_err(|e| HayakuError::io_path(&src_sub, e))? {
                let entry = entry?;
                let target = dest_dir.join(entry.file_name());
                fs::rename(entry.path(), &target).map_err(|e| HayakuError::io_path(&target, e))?;
            }
        }
        let _ = crate::core::fs_ops::remove_dir_parallel_safe(&work_dir);
    }
    Ok(())
}

fn extract_msi(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("msiexec.exe")
            .args([
                "/a",
                &archive_path.to_string_lossy(),
                "/qn",
                &format!("TARGETDIR={}", dest_dir.display()),
            ])
            .status()
            .map_err(|e| HayakuError::ExternalTool {
                tool: "msiexec.exe".into(),
                message: e.to_string(),
            })?;
        if !status.success() {
            return Err(HayakuError::ExternalTool {
                tool: "msiexec.exe".into(),
                message: format!("exited with {status}"),
            });
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = dest_dir;
        Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: "MSI extraction requires Windows msiexec.exe".into(),
        })
    }
}
