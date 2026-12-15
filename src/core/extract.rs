use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;

use crate::core::fs_ops::{
    remove_dir_parallel_safe, safe_join_rel, unique_temp_suffix, validate_path_segment,
};
use crate::error::{HayakuError, Result};

const EXTRACT_WRITE_BUF: usize = 64 * 1024;
const XZ_PIPE_CHUNK: usize = 64 * 1024;
const XZ_PIPE_SLOTS: usize = 8; // bounded to ~512 KiB RAM, zero disk temp files

struct ChannelWriter {
    tx: mpsc::SyncSender<Vec<u8>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: mpsc::SyncSender<Vec<u8>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(XZ_PIPE_CHUNK),
        }
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(XZ_PIPE_CHUNK));
        self.tx
            .send(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "tar consumer closed"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = XZ_PIPE_CHUNK - self.buf.len();
            let take = remaining.len().min(space);
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() >= XZ_PIPE_CHUNK {
                self.flush_chunk()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            cur: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.cur = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let avail = &self.cur[self.pos..];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

/// Options controlling archive extraction behavior.
#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions<'a> {
    pub extract_dir: Option<&'a str>,
    pub extract_to: Option<&'a str>,
    pub innosetup: bool,
    pub shim_dirs: &'a [PathBuf],
}

/// Extract an archive (or place a standalone binary) into `dest_dir`,
/// stripping `extract_dir` inline where possible and rejecting path traversal (zip-slip).
pub fn extract_archive(
    archive_path: &Path,
    logical_filename: &str,
    dest_dir: &Path,
    opts: ExtractOptions<'_>,
) -> Result<()> {
    let target_dir = match opts
        .extract_to
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
    {
        Some(sub) => safe_join_rel(dest_dir, sub, "extract_to")?,
        None => dest_dir.to_path_buf(),
    };
    fs::create_dir_all(&target_dir).map_err(|e| HayakuError::io_path(&target_dir, e))?;

    let lower = logical_filename.to_ascii_lowercase();
    let norm_prefix = normalize_extract_prefix(opts.extract_dir);
    crate::ui::verbose(&format!(
        "extract {} ({}) -> {} (extract_dir={:?})",
        archive_path.display(),
        logical_filename,
        target_dir.display(),
        norm_prefix
    ));

    if opts.innosetup && lower.ends_with(".exe") {
        extract_innosetup(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.shim_dirs,
        )
    } else if lower.ends_with(".zip") || lower.ends_with(".nupkg") {
        extract_zip(archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
        let dec = GzDecoder::new(BufReader::with_capacity(128 * 1024, f));
        extract_tar_reader(dec, archive_path, &target_dir, norm_prefix.as_deref())
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        extract_tar_xz_streaming(archive_path, &target_dir, norm_prefix.as_deref())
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
        extract_7z(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.shim_dirs,
        )
    } else if lower.ends_with(".msi") {
        extract_msi(archive_path, &target_dir, norm_prefix.as_deref())
    } else if let Some(out_name) = strip_single_file_comp_ext(logical_filename, &lower) {
        extract_single_compressed_file(archive_path, &lower, &target_dir, out_name)
    } else {
        // Standalone file / binary (e.g., .exe, .sh, .jar, etc.)
        let safe_name = validate_path_segment(logical_filename, "standalone filename")?;
        let out_path = target_dir.join(safe_name);
        fs::copy(archive_path, &out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        maybe_mark_executable(&out_path, safe_name);
        Ok(())
    }
}

/// Stream `.tar.xz` directly from `lzma_rs` into `tar::Archive` over a bounded in-memory channel,
/// avoiding both multi-GB RAM buffering and a full uncompressed `.tar` temp file on disk.
fn extract_tar_xz_streaming(
    archive_path: &Path,
    target_dir: &Path,
    extract_prefix: Option<&str>,
) -> Result<()> {
    let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    let mut reader = BufReader::with_capacity(128 * 1024, f);
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(XZ_PIPE_SLOTS);

    std::thread::scope(|s| {
        let dec_handle = s.spawn(move || -> std::result::Result<(), String> {
            let mut writer = ChannelWriter::new(tx);
            lzma_rs::xz_decompress(&mut reader, &mut writer).map_err(|e| e.to_string())?;
            writer.flush().map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut chan_reader = ChannelReader::new(rx);
        let tar_res =
            extract_tar_reader(&mut chan_reader, archive_path, target_dir, extract_prefix);
        if tar_res.is_ok() {
            // Drain trailing tar zero-blocks so the xz stream verifies its footer cleanly.
            let _ = io::copy(&mut chan_reader, &mut io::sink());
        }
        drop(chan_reader);

        let dec_res = dec_handle
            .join()
            .unwrap_or_else(|_| Err("xz decoder thread panicked".into()));

        tar_res?;
        dec_res.map_err(|msg| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("xz decompression failed: {msg}"),
        })
    })
}

fn strip_single_file_comp_ext<'a>(logical_filename: &'a str, lower: &str) -> Option<&'a str> {
    for ext in [".gz", ".xz", ".lzma", ".bz2", ".zst"] {
        if lower.ends_with(ext) {
            let trimmed = &logical_filename[..logical_filename.len() - ext.len()];
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn maybe_mark_executable(out_path: &Path, filename: &str) {
    #[cfg(unix)]
    {
        let lower = filename.to_ascii_lowercase();
        if lower.ends_with(".sh") || !filename.contains('.') {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::metadata(out_path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = fs::set_permissions(out_path, perms);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (out_path, filename);
    }
}

fn extract_single_compressed_file(
    archive_path: &Path,
    lower: &str,
    target_dir: &Path,
    out_name: &str,
) -> Result<()> {
    let safe_name = validate_path_segment(out_name, "compressed output filename")?;
    let out_path = target_dir.join(safe_name);
    let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    let mut reader = BufReader::with_capacity(128 * 1024, f);
    let out_file = File::create(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
    let mut writer = BufWriter::with_capacity(EXTRACT_WRITE_BUF, out_file);

    if lower.ends_with(".gz") {
        let mut dec = GzDecoder::new(reader);
        io::copy(&mut dec, &mut writer).map_err(|e| HayakuError::io_path(&out_path, e))?;
    } else if lower.ends_with(".xz") {
        lzma_rs::xz_decompress(&mut reader, &mut writer).map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("xz decompression failed: {e}"),
        })?;
    } else if lower.ends_with(".lzma") {
        lzma_rs::lzma_decompress(&mut reader, &mut writer).map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("lzma decompression failed: {e}"),
        })?;
    } else if lower.ends_with(".bz2") {
        let mut dec = bzip2_rs::DecoderReader::new(reader);
        io::copy(&mut dec, &mut writer).map_err(|e| HayakuError::io_path(&out_path, e))?;
    } else if lower.ends_with(".zst") {
        let mut dec =
            ruzstd::decoding::StreamingDecoder::new(reader).map_err(|e| HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!("zstd init failed: {e}"),
            })?;
        io::copy(&mut dec, &mut writer).map_err(|e| HayakuError::io_path(&out_path, e))?;
    }

    writer
        .flush()
        .map_err(|e| HayakuError::io_path(&out_path, e))?;
    maybe_mark_executable(&out_path, out_name);
    Ok(())
}

/// Unpack an InnoSetup installer using external `innounp` / `innounp-unicode`,
/// matching Scoop's `Expand-InnoArchive` (`innounp -x -d<dest> -c<dir> -y <archive>`).
fn extract_innosetup(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    shim_dirs: &[PathBuf],
) -> Result<()> {
    let names: &[&str] = if cfg!(windows) {
        &["innounp.exe", "innounp-unicode.exe"]
    } else {
        &["innounp", "innounp-unicode"]
    };
    let Some(innounp) = find_external_tool(shim_dirs, names) else {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: "InnoSetup extraction requires 'innounp' (install via: hk install innounp)"
                .into(),
        });
    };

    if let Some(p) = extract_prefix
        && (p.split('/').any(|seg| seg == "..") || p.chars().any(|c| c.is_control()))
    {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("unsafe extract_dir '{p}' for InnoSetup archive"),
        });
    }

    let inno_dir = match extract_prefix {
        Some(p) if p.starts_with('{') => p.replace('/', "\\"),
        Some(p) => format!("{{app}}\\{}", p.replace('/', "\\")),
        None => "{app}".to_string(),
    };

    let output = std::process::Command::new(&innounp)
        .arg("-x")
        .arg(format!("-d{}", dest_dir.display()))
        .arg(format!("-c{inno_dir}"))
        .arg("-y")
        .arg(archive_path)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| HayakuError::ExternalTool {
            tool: innounp.display().to_string(),
            message: format!("failed to launch innounp: {e}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(HayakuError::ExternalTool {
            tool: innounp.display().to_string(),
            message: if detail.is_empty() {
                format!("exited with {}", output.status)
            } else {
                format!("exited with {}: {detail}", output.status)
            },
        });
    }
    Ok(())
}

fn find_external_tool(shim_dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for dir in shim_dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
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

    let mut matched = 0usize;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: e.to_string(),
        })?;

        if entry.is_symlink() {
            continue;
        }
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(rel) = map_entry_path(&enclosed, extract_prefix) else {
            continue;
        };
        matched += 1;
        let out_path = dest_dir.join(&rel);

        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
            }
            let out_file =
                File::create(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
            let mut writer = BufWriter::with_capacity(EXTRACT_WRITE_BUF, out_file);
            io::copy(&mut entry, &mut writer).map_err(|e| HayakuError::io_path(&out_path, e))?;
            writer
                .flush()
                .map_err(|e| HayakuError::io_path(&out_path, e))?;

            #[cfg(unix)]
            {
                if let Some(mode) = entry.unix_mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    if let Some(prefix) = extract_prefix
        && matched == 0
    {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("extract_dir '{prefix}' not found in archive"),
        });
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

    let mut matched = 0usize;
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
            matched += 1;
            fs::create_dir_all(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
        } else if entry.header().entry_type().is_file() {
            matched += 1;
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| HayakuError::io_path(parent, e))?;
            }
            let out_file =
                File::create(&out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
            let mut writer = BufWriter::with_capacity(EXTRACT_WRITE_BUF, out_file);
            io::copy(&mut entry, &mut writer).map_err(|e| HayakuError::io_path(&out_path, e))?;
            writer
                .flush()
                .map_err(|e| HayakuError::io_path(&out_path, e))?;

            #[cfg(unix)]
            {
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    if let Some(prefix) = extract_prefix
        && matched == 0
    {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: format!("extract_dir '{prefix}' not found in archive"),
        });
    }
    Ok(())
}

fn extract_7z(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    shim_dirs: &[PathBuf],
) -> Result<()> {
    let work_dir = if extract_prefix.is_some() {
        dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()))
    } else {
        dest_dir.to_path_buf()
    };
    fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;

    let native_res = sevenz_rust2::decompress_file(archive_path, &work_dir);
    if let Err(native_err) = native_res {
        // Fallback to external `7z` binary (in Scoop shims or PATH) if installed
        let tool_names: &[&str] = if cfg!(windows) {
            &["7z.exe", "7za.exe"]
        } else {
            &["7z", "7za"]
        };
        let seven_z =
            find_external_tool(shim_dirs, tool_names).unwrap_or_else(|| PathBuf::from("7z"));
        let status = std::process::Command::new(&seven_z)
            .arg("x")
            .arg("-y")
            .arg("-bd")
            .arg("-p")
            .arg("-snl")
            .arg(format!("-o{}", work_dir.display()))
            .arg(archive_path)
            .stdin(std::process::Stdio::null())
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
            .stdin(std::process::Stdio::null())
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
