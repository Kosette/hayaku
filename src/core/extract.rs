use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};

use crate::core::fs_ops::{remove_dir_parallel_safe, safe_join_rel, unique_temp_suffix};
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
    let target_dir = match extract_to
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
    {
        Some(sub) => safe_join_rel(dest_dir, sub, "extract_to")?,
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
        extract_msi(archive_path, &target_dir, norm_prefix.as_deref())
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
        .map(|s| s.trim().replace('\\', "/").trim_matches('/').to_string())
        .filter(|s| !s.is_empty() && s != ".")
}

/// Strip `extract_dir` prefix (ASCII case-insensitive, matching Windows Scoop) and validate path has no traversal components.
fn map_entry_path(raw: &Path, extract_prefix: Option<&str>) -> Option<PathBuf> {
    let normalized = raw.to_string_lossy().replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');

    let relative = match extract_prefix {
        Some(prefix) => {
            if trimmed.eq_ignore_ascii_case(prefix) {
                return None;
            }
            let prefix_len = prefix.len();
            if trimmed.len() <= prefix_len
                || !trimmed.is_char_boundary(prefix_len)
                || !trimmed[..prefix_len].eq_ignore_ascii_case(prefix)
                || trimmed.as_bytes()[prefix_len] != b'/'
            {
                return None;
            }
            &trimmed[prefix_len + 1..]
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
        dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()))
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
                if extract_prefix.is_some() {
                    let _ = remove_dir_parallel_safe(&work_dir);
                }
                return Err(HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("native 7z failed ({native_err}) and external 7z unavailable"),
                });
            }
        }
    }

    if let Some(prefix) = extract_prefix {
        let res = move_extracted_subdir(&work_dir, dest_dir, prefix, archive_path);
        let _ = remove_dir_parallel_safe(&work_dir);
        res?;
    }
    Ok(())
}

/// Locate `prefix` under `work_dir` (ASCII case-insensitive) and merge-move its children into `dest_dir`.
fn move_extracted_subdir(
    work_dir: &Path,
    dest_dir: &Path,
    prefix: &str,
    archive_path: &Path,
) -> Result<()> {
    let Some(src_sub) = find_subdir_ci(work_dir, prefix) else {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("extract_dir '{prefix}' not found in archive"),
        });
    };

    for entry in fs::read_dir(&src_sub).map_err(|e| HayakuError::io_path(&src_sub, e))? {
        let entry = entry?;
        let target = dest_dir.join(entry.file_name());
        merge_move_entry(&entry.path(), &target)?;
    }
    Ok(())
}

/// Resolve a relative multi-segment directory path under `base` using ASCII case-insensitive matching.
fn find_subdir_ci(base: &Path, rel_prefix: &str) -> Option<PathBuf> {
    let mut current = base.to_path_buf();
    for seg in rel_prefix.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if seg == ".." {
            return None;
        }
        let direct = current.join(seg);
        if direct.is_dir() {
            current = direct;
            continue;
        }
        let matched = fs::read_dir(&current)
            .ok()?
            .filter_map(|e| e.ok())
            .find(|e| {
                e.path().is_dir()
                    && e.file_name()
                        .to_str()
                        .map(|n| n.eq_ignore_ascii_case(seg))
                        .unwrap_or(false)
            })?;
        current = matched.path();
    }
    current.is_dir().then_some(current)
}

/// Move `src` into `dst`, recursively merging subdirectories when `dst` already exists.
fn merge_move_entry(src: &Path, dst: &Path) -> Result<()> {
    if !dst.exists() {
        return fs::rename(src, dst).map_err(|e| HayakuError::io_path(dst, e));
    }

    if src.is_dir() && dst.is_dir() {
        for entry in fs::read_dir(src).map_err(|e| HayakuError::io_path(src, e))? {
            let entry = entry?;
            merge_move_entry(&entry.path(), &dst.join(entry.file_name()))?;
        }
        let _ = fs::remove_dir(src);
        Ok(())
    } else {
        if dst.is_dir() {
            remove_dir_parallel_safe(dst)?;
        } else {
            fs::remove_file(dst).map_err(|e| HayakuError::io_path(dst, e))?;
        }
        fs::rename(src, dst).map_err(|e| HayakuError::io_path(dst, e))
    }
}

fn extract_msi(archive_path: &Path, dest_dir: &Path, extract_prefix: Option<&str>) -> Result<()> {
    #[cfg(windows)]
    {
        let work_dir = if extract_prefix.is_some() {
            dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()))
        } else {
            dest_dir.to_path_buf()
        };
        fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;

        let status = std::process::Command::new("msiexec.exe")
            .args([
                "/a",
                &archive_path.to_string_lossy(),
                "/qn",
                &format!("TARGETDIR={}", work_dir.display()),
            ])
            .status()
            .map_err(|e| {
                if extract_prefix.is_some() {
                    let _ = remove_dir_parallel_safe(&work_dir);
                }
                HayakuError::ExternalTool {
                    tool: "msiexec.exe".into(),
                    message: e.to_string(),
                }
            })?;
        if !status.success() {
            if extract_prefix.is_some() {
                let _ = remove_dir_parallel_safe(&work_dir);
            }
            return Err(HayakuError::ExternalTool {
                tool: "msiexec.exe".into(),
                message: format!("exited with {status}"),
            });
        }

        if let Some(prefix) = extract_prefix {
            let res = move_extracted_subdir(&work_dir, dest_dir, prefix, archive_path);
            let _ = remove_dir_parallel_safe(&work_dir);
            res?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (dest_dir, extract_prefix);
        Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: "MSI extraction requires Windows msiexec.exe".into(),
        })
    }
}
