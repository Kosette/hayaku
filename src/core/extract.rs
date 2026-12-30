use flate2::GzHeader;
use flate2::bufread::MultiGzDecoder;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use crate::core::fs_ops::{
    remove_dir_parallel_safe, safe_join_rel, unique_temp_suffix, validate_path_segment,
};
use crate::error::{HayakuError, Result};

const EXTRACT_WRITE_BUF: usize = 64 * 1024;
const EXTRACT_READ_BUF: usize = 128 * 1024;
const EXTRACT_PREALLOC_MIN: u64 = 64 * 1024; // avoid syscall overhead on tiny MFT-resident files
const EXTRACT_PREALLOC_MAX: u64 = 512 * 1024 * 1024; // 512 MiB cap against spoofed headers
const LZMA_MEM_LIMIT_KB: u32 = 512 * 1024; // 512 MiB dictionary cap against decompression bombs
const TAR_BLOCK_SIZE: usize = 512;

const DEFAULT_MAX_EXTRACT_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB decompression bomb safety cap

#[derive(Debug, Clone, Copy)]
struct ExtractBudget {
    remaining: u64,
    limit: u64,
}

impl ExtractBudget {
    fn from_env() -> Self {
        let limit = std::env::var("HAYAKU_MAX_EXTRACT_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_EXTRACT_BYTES);
        Self {
            remaining: limit,
            limit,
        }
    }

    fn consume(&mut self, bytes: u64, archive_path: &Path) -> Result<()> {
        if bytes > self.remaining {
            return Err(HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!(
                    "decompressed output exceeds safety limit ({} bytes); set HAYAKU_MAX_EXTRACT_BYTES to override",
                    self.limit
                ),
            });
        }
        self.remaining -= bytes;
        Ok(())
    }
}

/// Stream an archive entry to `out_path` with a 64 KiB `BufWriter`, pre-allocating contiguous
/// extents for medium/large files (`64 KiB..=512 MiB`) and enforcing `budget` against zip/gzip bombs.
fn write_stream_preallocated<R: io::Read>(
    reader: &mut R,
    out_path: &Path,
    declared_size: Option<u64>,
    budget: &mut ExtractBudget,
    archive_path: &Path,
) -> Result<()> {
    let out_file = File::create(out_path).map_err(|e| HayakuError::io_path(out_path, e))?;
    let preallocated = match declared_size {
        Some(sz)
            if (EXTRACT_PREALLOC_MIN..=EXTRACT_PREALLOC_MAX).contains(&sz)
                && sz <= budget.remaining =>
        {
            out_file.set_len(sz).is_ok()
        }
        _ => false,
    };
    let mut writer = BufWriter::with_capacity(EXTRACT_WRITE_BUF, out_file);
    let mut limited = reader.take(budget.remaining.saturating_add(1));
    let copied =
        io::copy(&mut limited, &mut writer).map_err(|e| HayakuError::io_path(out_path, e))?;
    if copied > budget.remaining {
        drop(writer);
        let _ = fs::remove_file(out_path);
        return budget.consume(copied, archive_path);
    }
    budget.consume(copied, archive_path)?;
    writer
        .flush()
        .map_err(|e| HayakuError::io_path(out_path, e))?;
    if preallocated
        && let Some(sz) = declared_size
        && copied < sz
    {
        writer
            .get_ref()
            .set_len(copied)
            .map_err(|e| HayakuError::io_path(out_path, e))?;
    }
    Ok(())
}

/// Options controlling archive extraction behavior.
#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions<'a> {
    pub extract_dir: Option<&'a str>,
    pub extract_to: Option<&'a str>,
    pub innosetup: bool,
    pub use_lessmsi: bool,
    pub scoop_roots: &'a [PathBuf],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleCompKind {
    Gz,
    Xz,
    Lzma,
    Bz2,
    Zst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat<'a> {
    InnoSetup,
    Zip,
    TarPlain,
    TarCompressed(SingleCompKind),
    SevenZip,
    ExternalSevenZ,
    Msi,
    SingleCompressed {
        kind: SingleCompKind,
        fallback_name: &'a str,
    },
    Standalone,
}

fn classify_archive(logical_filename: &str, innosetup: bool) -> ArchiveFormat<'_> {
    let lower = logical_filename.to_ascii_lowercase();
    if innosetup && lower.ends_with(".exe") {
        ArchiveFormat::InnoSetup
    } else if lower.ends_with(".zip") || lower.ends_with(".nupkg") {
        ArchiveFormat::Zip
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        ArchiveFormat::TarCompressed(SingleCompKind::Gz)
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        ArchiveFormat::TarCompressed(SingleCompKind::Xz)
    } else if lower.ends_with(".tar.lzma") || lower.ends_with(".tlz") {
        ArchiveFormat::TarCompressed(SingleCompKind::Lzma)
    } else if lower.ends_with(".tar.bz2")
        || lower.ends_with(".tbz2")
        || lower.ends_with(".tbz")
        || lower.ends_with(".tb2")
        || lower.ends_with(".tz2")
    {
        ArchiveFormat::TarCompressed(SingleCompKind::Bz2)
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        ArchiveFormat::TarCompressed(SingleCompKind::Zst)
    } else if lower.ends_with(".tar") {
        ArchiveFormat::TarPlain
    } else if lower.ends_with(".7z") || lower.ends_with(".7z.exe") {
        ArchiveFormat::SevenZip
    } else if lower.ends_with(".rar")
        || lower.ends_with(".cab")
        || lower.ends_with(".lzh")
        || lower.ends_with(".lha")
        || lower.ends_with(".iso")
        || lower.ends_with(".wim")
        || lower.ends_with(".001")
    {
        ArchiveFormat::ExternalSevenZ
    } else if lower.ends_with(".msi") {
        ArchiveFormat::Msi
    } else if let Some((kind, fallback_name)) = strip_single_file_comp_ext(logical_filename, &lower)
    {
        ArchiveFormat::SingleCompressed {
            kind,
            fallback_name,
        }
    } else {
        ArchiveFormat::Standalone
    }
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

    let norm_prefix = normalize_extract_prefix(opts.extract_dir);
    crate::ui::verbose(&format!(
        "extract {} ({}) -> {} (extract_dir={:?})",
        archive_path.display(),
        logical_filename,
        target_dir.display(),
        norm_prefix
    ));

    match classify_archive(logical_filename, opts.innosetup) {
        ArchiveFormat::InnoSetup => extract_innosetup(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.scoop_roots,
        ),
        ArchiveFormat::Zip => extract_zip(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.scoop_roots,
        ),
        ArchiveFormat::TarPlain => {
            let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
            extract_tar_reader(
                BufReader::with_capacity(EXTRACT_READ_BUF, f),
                archive_path,
                &target_dir,
                norm_prefix.as_deref(),
            )
        }
        ArchiveFormat::TarCompressed(kind) => {
            extract_compressed_tar(archive_path, kind, &target_dir, norm_prefix.as_deref())
        }
        ArchiveFormat::SevenZip => extract_7z(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.scoop_roots,
        ),
        ArchiveFormat::ExternalSevenZ => extract_via_external_7z(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.scoop_roots,
            "archive format requires external 7z (install via: hk install 7zip)",
        ),
        ArchiveFormat::Msi => extract_msi(
            archive_path,
            &target_dir,
            norm_prefix.as_deref(),
            opts.use_lessmsi,
            opts.scoop_roots,
        ),
        ArchiveFormat::SingleCompressed {
            kind,
            fallback_name,
        } => extract_single_compressed_file(
            archive_path,
            kind,
            &target_dir,
            fallback_name,
            norm_prefix.as_deref(),
        ),
        ArchiveFormat::Standalone => {
            // Standalone file / binary (e.g., .exe, .sh, .jar, *.zip_, etc.)
            let safe_name = validate_path_segment(logical_filename, "standalone filename")?;
            let out_path = target_dir.join(safe_name);
            fs::copy(archive_path, &out_path).map_err(|e| HayakuError::io_path(&out_path, e))?;
            maybe_mark_executable(&out_path, safe_name);
            Ok(())
        }
    }
}

/// Stream a compressed `.tar.*` archive directly into `tar::Archive` with zero temp `.tar` files.
/// For `.tar.gz`/`.tgz`, transparently falls back to plain tar if the file is an uncompressed tar
/// misnamed with a `.tgz`/`.tar.gz` extension.
fn extract_compressed_tar(
    archive_path: &Path,
    kind: SingleCompKind,
    target_dir: &Path,
    extract_prefix: Option<&str>,
) -> Result<()> {
    let mut f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    if kind == SingleCompKind::Gz {
        let mut head = [0u8; TAR_BLOCK_SIZE];
        let n = read_up_to(&mut f, &mut head).map_err(|e| HayakuError::io_path(archive_path, e))?;
        f.seek(SeekFrom::Start(0))
            .map_err(|e| HayakuError::io_path(archive_path, e))?;
        let is_gzip_magic = n >= 2 && head[0] == 0x1f && head[1] == 0x8b;
        if !is_gzip_magic && n == TAR_BLOCK_SIZE && is_valid_tar_header(&head) {
            return extract_tar_reader(
                BufReader::with_capacity(EXTRACT_READ_BUF, f),
                archive_path,
                target_dir,
                extract_prefix,
            );
        }
    }

    let reader = BufReader::with_capacity(EXTRACT_READ_BUF, f);
    match kind {
        SingleCompKind::Gz => {
            let dec = MultiGzDecoder::new(reader);
            extract_tar_reader(dec, archive_path, target_dir, extract_prefix)
        }
        SingleCompKind::Xz => {
            let dec = lzma_rust2::XzReader::new_mem_limit(reader, true, LZMA_MEM_LIMIT_KB);
            extract_tar_reader(dec, archive_path, target_dir, extract_prefix)
        }
        SingleCompKind::Lzma => {
            let dec = lzma_rust2::LzmaReader::new_mem_limit(reader, LZMA_MEM_LIMIT_KB, None)
                .map_err(|e| HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("lzma init failed: {e}"),
                })?;
            extract_tar_reader(dec, archive_path, target_dir, extract_prefix)
        }
        SingleCompKind::Bz2 => {
            let dec = bzip2_rs::DecoderReader::new(reader);
            extract_tar_reader(dec, archive_path, target_dir, extract_prefix)
        }
        SingleCompKind::Zst => {
            let dec = ruzstd::decoding::StreamingDecoder::new(reader).map_err(|e| {
                HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("zstd init failed: {e}"),
                }
            })?;
            extract_tar_reader(dec, archive_path, target_dir, extract_prefix)
        }
    }
}

fn strip_single_file_comp_ext<'a>(
    logical_filename: &'a str,
    lower: &str,
) -> Option<(SingleCompKind, &'a str)> {
    const EXTS: [(&str, SingleCompKind); 5] = [
        (".gz", SingleCompKind::Gz),
        (".xz", SingleCompKind::Xz),
        (".lzma", SingleCompKind::Lzma),
        (".bz2", SingleCompKind::Bz2),
        (".zst", SingleCompKind::Zst),
    ];
    for (ext, kind) in EXTS {
        if lower.ends_with(ext) {
            let trimmed = &logical_filename[..logical_filename.len() - ext.len()];
            if !trimmed.is_empty() {
                return Some((kind, trimmed));
            }
        }
    }
    None
}

/// Resolve the target filename for a single-file `.gz` archive matching Scoop / 7-Zip behavior:
/// prefer the RFC 1952 `FNAME` header basename when present and path-safe (e.g.,
/// `tree-sitter-windows-x64.gz` -> `tree-sitter.exe`), falling back to `fallback_name`.
fn resolve_gz_output_name(header: Option<&GzHeader>, fallback_name: &str) -> String {
    if let Some(raw_bytes) = header.and_then(GzHeader::filename) {
        let decoded = match std::str::from_utf8(raw_bytes) {
            Ok(s) => s.to_string(),
            // RFC 1952 specifies ISO 8859-1 (Latin-1) for FNAME
            Err(_) => raw_bytes.iter().map(|&b| b as char).collect(),
        };
        let cleaned = decoded.trim_end_matches('\0').trim();
        if let Some(base) = cleaned.rsplit(['/', '\\']).next().map(str::trim)
            && !base.is_empty()
            && validate_path_segment(base, "gzip FNAME").is_ok()
        {
            return base.to_string();
        }
    }
    fallback_name.to_string()
}

/// Read up to `buf.len()` bytes, retrying short reads until either `buf` is full or EOF is reached.
fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Verify whether a 512-byte block is a valid POSIX/GNU tar header (ustar magic + octal checksum).
fn is_valid_tar_header(block: &[u8]) -> bool {
    if block.len() < TAR_BLOCK_SIZE {
        return false;
    }
    let magic = &block[257..263];
    if magic != b"ustar\0" && magic != b"ustar " {
        return false;
    }
    let raw_cksum = &block[148..156];
    let Ok(cksum_str) = std::str::from_utf8(raw_cksum) else {
        return false;
    };
    let trimmed = cksum_str.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return false;
    }
    let Ok(expected) = i64::from_str_radix(trimmed, 8) else {
        return false;
    };

    let mut unsigned_sum: i64 = 0;
    let mut signed_sum: i64 = 0;
    for (i, &b) in block[..TAR_BLOCK_SIZE].iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += i64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    expected == unsigned_sum || expected == signed_sum
}

/// Stream a single-file decompressed payload either directly into `extract_tar_reader` (when the
/// payload is an embedded `.tar` archive) or to a single output file in `target_dir`.
fn extract_decompressed_stream<R: Read>(
    mut reader: R,
    archive_path: &Path,
    target_dir: &Path,
    out_name: &str,
    extract_prefix: Option<&str>,
    force_tar: bool,
    codec_label: &str,
) -> Result<()> {
    if force_tar {
        return extract_tar_reader(reader, archive_path, target_dir, extract_prefix);
    }

    let mut head = [0u8; TAR_BLOCK_SIZE];
    let n = read_up_to(&mut reader, &mut head).map_err(|e| HayakuError::Extract {
        archive: archive_path.display().to_string(),
        message: format!("{codec_label} decompression failed: {e}"),
    })?;

    if n == TAR_BLOCK_SIZE && is_valid_tar_header(&head) {
        let chained = io::Cursor::new(head).chain(reader);
        return extract_tar_reader(chained, archive_path, target_dir, extract_prefix);
    }

    let safe_name = validate_path_segment(out_name, "compressed output filename")?;
    let out_path = target_dir.join(safe_name);
    let mut budget = ExtractBudget::from_env();
    let mut chained = io::Cursor::new(&head[..n]).chain(reader);
    write_stream_preallocated(&mut chained, &out_path, None, &mut budget, archive_path).map_err(
        |e| match e {
            HayakuError::Extract { .. } => e,
            other => HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!("{codec_label} decompression failed: {other}"),
            },
        },
    )?;
    maybe_mark_executable(&out_path, safe_name);
    Ok(())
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
    kind: SingleCompKind,
    target_dir: &Path,
    fallback_name: &str,
    extract_prefix: Option<&str>,
) -> Result<()> {
    let f = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    let reader = BufReader::with_capacity(EXTRACT_READ_BUF, f);

    match kind {
        SingleCompKind::Gz => {
            let dec = MultiGzDecoder::new(reader);
            let out_name = resolve_gz_output_name(dec.header(), fallback_name);
            let force_tar = out_name.to_ascii_lowercase().ends_with(".tar");
            extract_decompressed_stream(
                dec,
                archive_path,
                target_dir,
                &out_name,
                extract_prefix,
                force_tar,
                "gzip",
            )
        }
        SingleCompKind::Xz => {
            let dec = lzma_rust2::XzReader::new_mem_limit(reader, true, LZMA_MEM_LIMIT_KB);
            let force_tar = fallback_name.to_ascii_lowercase().ends_with(".tar");
            extract_decompressed_stream(
                dec,
                archive_path,
                target_dir,
                fallback_name,
                extract_prefix,
                force_tar,
                "xz",
            )
        }
        SingleCompKind::Lzma => {
            let dec = lzma_rust2::LzmaReader::new_mem_limit(reader, LZMA_MEM_LIMIT_KB, None)
                .map_err(|e| HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("lzma init failed: {e}"),
                })?;
            let force_tar = fallback_name.to_ascii_lowercase().ends_with(".tar");
            extract_decompressed_stream(
                dec,
                archive_path,
                target_dir,
                fallback_name,
                extract_prefix,
                force_tar,
                "lzma",
            )
        }
        SingleCompKind::Bz2 => {
            let dec = bzip2_rs::DecoderReader::new(reader);
            let force_tar = fallback_name.to_ascii_lowercase().ends_with(".tar");
            extract_decompressed_stream(
                dec,
                archive_path,
                target_dir,
                fallback_name,
                extract_prefix,
                force_tar,
                "bzip2",
            )
        }
        SingleCompKind::Zst => {
            let dec = ruzstd::decoding::StreamingDecoder::new(reader).map_err(|e| {
                HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: format!("zstd init failed: {e}"),
                }
            })?;
            let force_tar = fallback_name.to_ascii_lowercase().ends_with(".tar");
            extract_decompressed_stream(
                dec,
                archive_path,
                target_dir,
                fallback_name,
                extract_prefix,
                force_tar,
                "zstd",
            )
        }
    }
}

/// Unpack an InnoSetup installer using external `innounp` / `innounp-unicode`,
/// matching Scoop's `Expand-InnoArchive` (`innounp -x -d<dest> -c<dir> -y <archive>`).
fn extract_innosetup(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    scoop_roots: &[PathBuf],
) -> Result<()> {
    let app_rels: &[&str] = if cfg!(windows) {
        &[
            "apps/innounp-unicode/current/innounp.exe",
            "apps/innounp/current/innounp.exe",
        ]
    } else {
        &[
            "apps/innounp-unicode/current/innounp",
            "apps/innounp/current/innounp",
        ]
    };
    let names: &[&str] = if cfg!(windows) {
        &["innounp.exe", "innounp-unicode.exe"]
    } else {
        &["innounp", "innounp-unicode"]
    };
    let Some(innounp) = find_scoop_helper(scoop_roots, app_rels, names) else {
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

/// Locate an external Scoop helper tool checking `<scoop_root>/apps/...`, `<scoop_root>/shims/`,
/// and system `PATH` (matching Scoop's `Get-HelperPath` search priority).
fn find_scoop_helper(
    scoop_roots: &[PathBuf],
    app_rel_candidates: &[&str],
    exe_names: &[&str],
) -> Option<PathBuf> {
    for root in scoop_roots {
        for rel in app_rel_candidates {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let shims = root.join("shims");
        for name in exe_names {
            let candidate = shims.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in exe_names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_7zip_binary(scoop_roots: &[PathBuf]) -> Option<PathBuf> {
    let app_rels: &[&str] = if cfg!(windows) {
        &["apps/7zip/current/7z.exe", "apps/7zip-zs/current/7z.exe"]
    } else {
        &["apps/7zip/current/7z", "apps/7zip-zs/current/7z"]
    };
    let names: &[&str] = if cfg!(windows) {
        &["7z.exe", "7za.exe"]
    } else {
        &["7z", "7za"]
    };
    find_scoop_helper(scoop_roots, app_rels, names)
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

fn extract_zip(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    scoop_roots: &[PathBuf],
) -> Result<()> {
    let file = File::open(archive_path).map_err(|e| HayakuError::io_path(archive_path, e))?;
    let mut archive = match zip::ZipArchive::new(BufReader::with_capacity(EXTRACT_READ_BUF, file)) {
        Ok(a) => a,
        Err(zip::result::ZipError::UnsupportedArchive(reason)) => {
            return extract_via_external_7z(
                archive_path,
                dest_dir,
                extract_prefix,
                scoop_roots,
                &format!("native zip unsupported ({reason}) and external 7z unavailable"),
            );
        }
        Err(e) => {
            return Err(HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: e.to_string(),
            });
        }
    };

    let mut matched = 0usize;
    let mut budget = ExtractBudget::from_env();
    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(zip::result::ZipError::UnsupportedArchive(reason)) => {
                // Non-Deflate compression inside ZIP (e.g. Deflate64, LZMA, Zstd, BZip2)
                return extract_via_external_7z(
                    archive_path,
                    dest_dir,
                    extract_prefix,
                    scoop_roots,
                    &format!("native zip unsupported ({reason}) and external 7z unavailable"),
                );
            }
            Err(e) => {
                return Err(HayakuError::Extract {
                    archive: archive_path.display().to_string(),
                    message: e.to_string(),
                });
            }
        };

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
            let declared = entry.size();
            write_stream_preallocated(
                &mut entry,
                &out_path,
                Some(declared),
                &mut budget,
                archive_path,
            )?;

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
    let mut budget = ExtractBudget::from_env();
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
            let declared = entry.header().size().ok();
            write_stream_preallocated(&mut entry, &out_path, declared, &mut budget, archive_path)?;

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
    scoop_roots: &[PathBuf],
) -> Result<()> {
    let work_dir = if extract_prefix.is_some() {
        dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()))
    } else {
        dest_dir.to_path_buf()
    };
    fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;

    if let Err(native_err) = sevenz_rust2::decompress_file(archive_path, &work_dir) {
        if extract_prefix.is_some() {
            let _ = remove_dir_parallel_safe(&work_dir);
        }
        return extract_via_external_7z(
            archive_path,
            dest_dir,
            extract_prefix,
            scoop_roots,
            &format!("native 7z failed ({native_err}) and external 7z unavailable"),
        );
    }

    if let Some(prefix) = extract_prefix {
        let res = move_extracted_subdir(&work_dir, dest_dir, prefix, archive_path);
        let _ = remove_dir_parallel_safe(&work_dir);
        res?;
    }
    Ok(())
}

/// Extract an archive via external `7z` / `7za` (`-y -bd -p -snl -aoa`) with isolated staging for `extract_dir`.
fn extract_via_external_7z(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    scoop_roots: &[PathBuf],
    unavailable_msg: &str,
) -> Result<()> {
    let Some(seven_z) = find_7zip_binary(scoop_roots) else {
        return Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: unavailable_msg.to_string(),
        });
    };

    let work_dir = if extract_prefix.is_some() {
        dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()))
    } else {
        dest_dir.to_path_buf()
    };
    fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;

    let output = std::process::Command::new(&seven_z)
        .arg("x")
        .arg("-y")
        .arg("-bd")
        .arg("-p")
        .arg("-snl")
        .arg("-aoa")
        .arg(format!("-o{}", work_dir.display()))
        .arg(archive_path)
        .stdin(std::process::Stdio::null())
        .output();

    match output {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            if extract_prefix.is_some() {
                let _ = remove_dir_parallel_safe(&work_dir);
            }
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: if detail.is_empty() {
                    format!("external 7z exited with {}", out.status)
                } else {
                    format!("external 7z exited with {}: {detail}", out.status)
                },
            });
        }
        Err(e) => {
            if extract_prefix.is_some() {
                let _ = remove_dir_parallel_safe(&work_dir);
            }
            return Err(HayakuError::Extract {
                archive: archive_path.display().to_string(),
                message: format!("{unavailable_msg} ({e})"),
            });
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

    move_dir_children(&src_sub, dest_dir)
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

/// Move all direct children of `src_dir` into `dest_dir`, merging subdirectories safely.
fn move_dir_children(src_dir: &Path, dest_dir: &Path) -> Result<()> {
    for entry in fs::read_dir(src_dir).map_err(|e| HayakuError::io_path(src_dir, e))? {
        let entry = entry?;
        let target = dest_dir.join(entry.file_name());
        merge_move_entry(&entry.path(), &target)?;
    }
    Ok(())
}

/// Unwrap `lessmsi`'s top-level `SourceDir\` wrapper directory if present (matching Scoop's
/// `Expand-MsiArchive` behavior so manifests with `extract_dir` like `7zip`'s `Files\7-Zip`
/// resolve identically under both `lessmsi` and `msiexec /a`).
#[cfg_attr(not(windows), allow(dead_code))]
fn unwrap_lessmsi_sourcedir(work_dir: &Path) -> Result<()> {
    let Some(source_dir) = find_subdir_ci(work_dir, "SourceDir") else {
        return Ok(());
    };
    if crate::platform::is_link(&source_dir) {
        return Err(HayakuError::Extract {
            archive: work_dir.display().to_string(),
            message: "refusing to unwrap symlinked/junctioned lessmsi SourceDir".into(),
        });
    }
    move_dir_children(&source_dir, work_dir)?;
    let _ = fs::remove_dir(&source_dir);
    Ok(())
}

/// Strip Windows verbatim path prefixes (`\\?\` / `\\?\UNC\`) that `msiexec.exe` rejects.
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.to_string()
    }
}

/// Validate and format the exact `msiexec.exe` raw command line (`/a "<msi>" /qn TARGETDIR="<dir>"`).
///
/// `msiexec.exe` uses a non-standard property parser that requires `TARGETDIR="<path>"` (quotes
/// around the value only, NOT `"TARGETDIR=<path>"`) and fails on trailing backslashes inside
/// quotes (`\"`) or `\\?\` verbatim prefixes. Rejecting quotes and control characters prevents
/// command-line argument injection through `CommandExt::raw_arg`.
#[cfg_attr(not(windows), allow(dead_code))]
fn format_msiexec_raw_args(msi_path: &Path, work_dir: &Path) -> Result<String> {
    let clean_arg = |p: &Path, label: &str| -> Result<String> {
        let raw = p.to_string_lossy();
        let stripped = strip_windows_verbatim_prefix(&raw);
        let trimmed = stripped.trim_end_matches(['\\', '/']);
        if trimmed.is_empty() || trimmed.ends_with(':') {
            return Err(HayakuError::Extract {
                archive: msi_path.display().to_string(),
                message: format!("invalid {label} path for msiexec: '{raw}'"),
            });
        }
        if trimmed.contains('"') || trimmed.chars().any(|c| c.is_control()) {
            return Err(HayakuError::Extract {
                archive: msi_path.display().to_string(),
                message: format!("unsafe characters in {label} path for msiexec: '{raw}'"),
            });
        }
        Ok(trimmed.to_string())
    };

    let msi_clean = clean_arg(msi_path, "MSI archive")?;
    let dir_clean = clean_arg(work_dir, "TARGETDIR")?;
    Ok(format!(r#"/a "{msi_clean}" /qn TARGETDIR="{dir_clean}""#))
}

/// Returns `true` when `msiexec.exe /a` should receive a clean short temporary filename instead of
/// the Scoop cache path (which contains `#` separators or may exceed conservative path lengths).
#[cfg_attr(not(windows), allow(dead_code))]
fn needs_msi_short_staging(path: &Path) -> bool {
    !path.is_absolute()
        || path.to_string_lossy().len() > 180
        || path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.contains('#'))
}

#[cfg(windows)]
struct StagingDirGuard(PathBuf);

#[cfg(windows)]
impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = remove_dir_parallel_safe(&self.0);
        }
    }
}

#[cfg(windows)]
fn resolve_abs_path(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| HayakuError::io_path(p, e))?
            .join(p))
    }
}

/// Global lock serializing `msiexec.exe` calls within this process so concurrent updates (`hk update *`)
/// never collide on Windows Installer's single-transaction limit (`ERROR_INSTALL_ALREADY_RUNNING = 1618`).
#[cfg(windows)]
static MSIEXEC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
const ERROR_INSTALL_ALREADY_RUNNING: i32 = 1618;

#[cfg(windows)]
fn run_lessmsi(lessmsi: &Path, archive_path: &Path, work_dir: &Path) -> Result<()> {
    let mut dest_arg = work_dir.to_string_lossy().into_owned();
    if !dest_arg.ends_with('\\') {
        dest_arg.push('\\');
    }
    let output = std::process::Command::new(lessmsi)
        .arg("x")
        .arg(archive_path)
        .arg(&dest_arg)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| HayakuError::ExternalTool {
            tool: lessmsi.display().to_string(),
            message: format!("failed to launch lessmsi: {e}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(HayakuError::ExternalTool {
            tool: lessmsi.display().to_string(),
            message: if detail.is_empty() {
                format!("exited with {}", output.status)
            } else {
                format!("exited with {}: {detail}", output.status)
            },
        });
    }
    unwrap_lessmsi_sourcedir(work_dir)
}

#[cfg(windows)]
fn run_msiexec(archive_path: &Path, work_dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    let abs_work = resolve_abs_path(work_dir)?;
    let _msi_stage_guard: Option<StagingDirGuard>;
    let effective_msi = if needs_msi_short_staging(archive_path) {
        let tmp_dir = std::env::temp_dir().join(format!("hk-msi-{}", unique_temp_suffix()));
        fs::create_dir_all(&tmp_dir).map_err(|e| HayakuError::io_path(&tmp_dir, e))?;
        let guard = StagingDirGuard(tmp_dir.clone());
        let staged = tmp_dir.join("pkg.msi");
        if fs::hard_link(archive_path, &staged).is_err() {
            fs::copy(archive_path, &staged).map_err(|e| HayakuError::io_path(&staged, e))?;
        }
        _msi_stage_guard = Some(guard);
        resolve_abs_path(&staged)?
    } else {
        _msi_stage_guard = None;
        resolve_abs_path(archive_path)?
    };

    let raw_args = format_msiexec_raw_args(&effective_msi, &abs_work)?;

    let _msi_lock = MSIEXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut last_status = None;
    for attempt in 0..=3 {
        let status = std::process::Command::new("msiexec.exe")
            .raw_arg(&raw_args)
            .stdin(std::process::Stdio::null())
            .status()
            .map_err(|e| HayakuError::ExternalTool {
                tool: "msiexec.exe".into(),
                message: e.to_string(),
            })?;
        if status.success() {
            last_status = Some(status);
            break;
        }
        if status.code() == Some(ERROR_INSTALL_ALREADY_RUNNING) && attempt < 3 {
            std::thread::sleep(std::time::Duration::from_secs(2));
            continue;
        }
        last_status = Some(status);
        break;
    }

    let status = last_status.expect("msiexec loop ran at least once");
    if !status.success() {
        return Err(HayakuError::ExternalTool {
            tool: "msiexec.exe".into(),
            message: format!("exited with {status}"),
        });
    }

    // `msiexec /a` copies a duplicate of the `.msi` into `TARGETDIR`; clean it up safely.
    if let Some(fname) = effective_msi.file_name() {
        let copied_msi = abs_work.join(fname);
        if copied_msi.is_file() && copied_msi != effective_msi && copied_msi != archive_path {
            let _ = fs::remove_file(&copied_msi);
        }
    }
    Ok(())
}

fn extract_msi(
    archive_path: &Path,
    dest_dir: &Path,
    extract_prefix: Option<&str>,
    use_lessmsi: bool,
    scoop_roots: &[PathBuf],
) -> Result<()> {
    #[cfg(windows)]
    {
        // Always stage MSI extraction in an isolated directory under `dest_dir` so:
        // - `lessmsi`'s `SourceDir\` unwrap never touches pre-existing files in `dest_dir`,
        // - `msiexec` -> `lessmsi` fallback starts from a clean directory, and
        // - `msiexec /a`'s duplicate `.msi` copy is strictly contained inside staging.
        let work_dir = dest_dir.join(format!(".extract_staging.{}", unique_temp_suffix()));
        fs::create_dir_all(&work_dir).map_err(|e| HayakuError::io_path(&work_dir, e))?;
        let _work_guard = StagingDirGuard(work_dir.clone());

        let lessmsi = find_scoop_helper(
            scoop_roots,
            &["apps/lessmsi/current/lessmsi.exe"],
            &["lessmsi.exe"],
        );

        let extract_res = if use_lessmsi {
            if let Some(ref tool) = lessmsi {
                run_lessmsi(tool, archive_path, &work_dir)
            } else {
                run_msiexec(archive_path, &work_dir)
            }
        } else {
            match run_msiexec(archive_path, &work_dir) {
                Ok(()) => Ok(()),
                Err(msi_err) => {
                    if let Some(ref tool) = lessmsi {
                        let _ = remove_dir_parallel_safe(&work_dir);
                        fs::create_dir_all(&work_dir)
                            .map_err(|e| HayakuError::io_path(&work_dir, e))?;
                        run_lessmsi(tool, archive_path, &work_dir).or(Err(msi_err))
                    } else {
                        Err(msi_err)
                    }
                }
            }
        };

        extract_res?;

        if let Some(prefix) = extract_prefix {
            move_extracted_subdir(&work_dir, dest_dir, prefix, archive_path)?;
        } else {
            move_dir_children(&work_dir, dest_dir)?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (dest_dir, extract_prefix, use_lessmsi, scoop_roots);
        Err(HayakuError::Extract {
            archive: archive_path.display().to_string(),
            message: "MSI extraction requires Windows msiexec.exe".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, GzBuilder};
    use tempfile::TempDir;

    fn build_tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, path, *content).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn gzip_with_fname(payload: &[u8], fname: Option<&str>) -> Vec<u8> {
        let mut b = GzBuilder::new();
        if let Some(name) = fname {
            b = b.filename(name);
        }
        let mut enc = b.write(Vec::new(), Compression::fast());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn test_classify_archive_formats() {
        assert_eq!(
            classify_archive("tree-sitter-windows-x64.gz", false),
            ArchiveFormat::SingleCompressed {
                kind: SingleCompKind::Gz,
                fallback_name: "tree-sitter-windows-x64",
            }
        );
        assert_eq!(
            classify_archive("PortableGit-2.47-64-bit.7z.exe", false),
            ArchiveFormat::SevenZip
        );
        assert_eq!(
            classify_archive("pkg.tar.lzma", false),
            ArchiveFormat::TarCompressed(SingleCompKind::Lzma)
        );
        assert_eq!(
            classify_archive("pkg.tlz", false),
            ArchiveFormat::TarCompressed(SingleCompKind::Lzma)
        );
        assert_eq!(
            classify_archive("pkg.tbz", false),
            ArchiveFormat::TarCompressed(SingleCompKind::Bz2)
        );
        assert_eq!(
            classify_archive("pkg.tb2", false),
            ArchiveFormat::TarCompressed(SingleCompKind::Bz2)
        );
        assert_eq!(
            classify_archive("pkg.tz2", false),
            ArchiveFormat::TarCompressed(SingleCompKind::Bz2)
        );
        assert_eq!(
            classify_archive("archive.rar", false),
            ArchiveFormat::ExternalSevenZ
        );
        assert_eq!(
            classify_archive("driver.cab", false),
            ArchiveFormat::ExternalSevenZ
        );
        assert_eq!(
            classify_archive("part.001", false),
            ArchiveFormat::ExternalSevenZ
        );
        // Trailing underscore intentionally skips auto-extraction (Scoop convention `#/dl.zip_`)
        assert_eq!(
            classify_archive("dl.zip_", false),
            ArchiveFormat::Standalone
        );
        assert_eq!(
            classify_archive("tool.exe", false),
            ArchiveFormat::Standalone
        );
        assert_eq!(
            classify_archive("setup.exe", true),
            ArchiveFormat::InnoSetup
        );
    }

    #[test]
    fn test_extract_gz_uses_rfc1952_fname_like_tree_sitter() {
        let tmp = TempDir::new().unwrap();
        let gz_path = tmp.path().join("tree-sitter-windows-x64.gz");
        let dest = tmp.path().join("out");
        let payload = b"MZ\x90\x00dummy-tree-sitter-binary";
        fs::write(&gz_path, gzip_with_fname(payload, Some("tree-sitter.exe"))).unwrap();

        extract_archive(
            &gz_path,
            "tree-sitter-windows-x64.gz",
            &dest,
            ExtractOptions {
                extract_dir: None,
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();

        assert_eq!(fs::read(dest.join("tree-sitter.exe")).unwrap(), payload);
        assert!(!dest.join("tree-sitter-windows-x64").exists());
    }

    #[test]
    fn test_extract_gz_sanitizes_path_traversal_and_supports_multi_member() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("out");

        // 1. Traversal FNAME strips directory prefix safely -> only basename "safe.exe"
        let gz_prefixed = tmp.path().join("pkg.gz");
        fs::write(
            &gz_prefixed,
            gzip_with_fname(b"ok-prefixed", Some("build/release/safe.exe")),
        )
        .unwrap();
        extract_archive(
            &gz_prefixed,
            "pkg.gz",
            &dest,
            ExtractOptions {
                extract_dir: None,
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("safe.exe")).unwrap(), b"ok-prefixed");

        // 2. Malicious FNAME ending in ".." falls back to stripped archive filename
        let gz_bad = tmp.path().join("fallback.bin.gz");
        fs::write(&gz_bad, gzip_with_fname(b"safe-fallback", Some("../../.."))).unwrap();
        extract_archive(
            &gz_bad,
            "fallback.bin.gz",
            &dest,
            ExtractOptions {
                extract_dir: None,
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(dest.join("fallback.bin")).unwrap(),
            b"safe-fallback"
        );

        // 3. Multi-member concatenated gzip stream preserves all members
        let mut multi = gzip_with_fname(b"part1-", Some("joined.txt"));
        multi.extend_from_slice(&gzip_with_fname(b"part2", None));
        let gz_multi = tmp.path().join("multi.gz");
        fs::write(&gz_multi, &multi).unwrap();
        extract_archive(
            &gz_multi,
            "multi.gz",
            &dest,
            ExtractOptions {
                extract_dir: None,
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("joined.txt")).unwrap(), b"part1-part2");
    }

    #[test]
    fn test_extract_gz_embedded_tar_and_misnamed_tgz() {
        let tmp = TempDir::new().unwrap();
        let tar_bytes = build_tar_bytes(&[("pkg-1.0/bin/tool.exe", b"tar-inner")]);

        // 1. `.gz` with no FNAME wrapping a `.tar` stream (auto-detected via ustar header + checksum)
        let gz_tar = tmp.path().join("dl.gz");
        fs::write(&gz_tar, gzip_with_fname(&tar_bytes, None)).unwrap();
        let dest1 = tmp.path().join("out1");
        extract_archive(
            &gz_tar,
            "dl.gz",
            &dest1,
            ExtractOptions {
                extract_dir: Some("pkg-1.0"),
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest1.join("bin/tool.exe")).unwrap(), b"tar-inner");

        // 2. Uncompressed tar misnamed `.tgz` (Scoop #6144)
        let misnamed = tmp.path().join("plain.tgz");
        fs::write(&misnamed, &tar_bytes).unwrap();
        let dest2 = tmp.path().join("out2");
        extract_archive(
            &misnamed,
            "plain.tgz",
            &dest2,
            ExtractOptions {
                extract_dir: Some("pkg-1.0"),
                extract_to: None,
                innosetup: false,
                use_lessmsi: false,
                scoop_roots: &[],
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest2.join("bin/tool.exe")).unwrap(), b"tar-inner");
    }

    #[test]
    fn test_is_valid_tar_header_rejects_non_tar() {
        let tar_bytes = build_tar_bytes(&[("hello.txt", b"world")]);
        assert!(is_valid_tar_header(&tar_bytes[..TAR_BLOCK_SIZE]));

        // Corrupt checksum
        let mut bad = tar_bytes[..TAR_BLOCK_SIZE].to_vec();
        bad[0] ^= 0xff;
        assert!(!is_valid_tar_header(&bad));

        // Non-tar binary with spoofed magic only
        let mut fake = vec![0u8; TAR_BLOCK_SIZE];
        fake[257..263].copy_from_slice(b"ustar\0");
        assert!(!is_valid_tar_header(&fake));
    }

    #[test]
    fn test_unwrap_lessmsi_sourcedir_and_extract_dir() {
        let tmp = TempDir::new().unwrap();
        let stage = tmp.path().join("stage");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(&dest).unwrap();

        // Simulate `lessmsi x 7z2606-x64.msi stage\` creating `stage/SourceDir/Files/7-Zip/...`
        let seven_zip_dir = stage.join("SourceDir").join("Files").join("7-Zip");
        fs::create_dir_all(&seven_zip_dir).unwrap();
        fs::write(seven_zip_dir.join("7z.exe"), b"7z-bin").unwrap();
        fs::write(seven_zip_dir.join("7-zip.chm"), b"help").unwrap();

        unwrap_lessmsi_sourcedir(&stage).unwrap();
        assert!(!stage.join("SourceDir").exists());
        assert!(stage.join("Files").join("7-Zip").join("7z.exe").is_file());

        // Idempotent when SourceDir is absent
        unwrap_lessmsi_sourcedir(&stage).unwrap();

        // `extract_dir: "Files\\7-Zip"` (normalized to `Files/7-Zip`) resolves cleanly into `dest`
        let prefix = normalize_extract_prefix(Some(r"Files\7-Zip")).unwrap();
        move_extracted_subdir(&stage, &dest, &prefix, Path::new("7z2606-x64.msi")).unwrap();
        assert_eq!(fs::read(dest.join("7z.exe")).unwrap(), b"7z-bin");
        assert_eq!(fs::read(dest.join("7-zip.chm")).unwrap(), b"help");

        // Security boundary: refuse to unwrap a symlinked/junctioned `SourceDir`
        let evil_stage = tmp.path().join("evil_stage");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&evil_stage).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"keep").unwrap();
        crate::platform::create_dir_link(&evil_stage.join("SourceDir"), &outside).unwrap();
        assert!(unwrap_lessmsi_sourcedir(&evil_stage).is_err());
        assert!(outside.join("secret.txt").is_file());
    }

    #[test]
    fn test_format_msiexec_raw_args_quoting_and_security() {
        // Spaces in paths must produce `TARGETDIR="<path>"`, NOT `"TARGETDIR=<path>"`
        let args = format_msiexec_raw_args(
            Path::new(r"\\?\C:\Users\First Last\Temp\pkg.msi"),
            Path::new(r"\\?\C:\Users\First Last\scoop\apps\7zip\.staging\"),
        )
        .unwrap();
        assert_eq!(
            args,
            r#"/a "C:\Users\First Last\Temp\pkg.msi" /qn TARGETDIR="C:\Users\First Last\scoop\apps\7zip\.staging""#
        );

        // UNC verbatim prefix `\\?\UNC\server\share` -> `\\server\share`
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\fileserver\scoop\pkg.msi"),
            r"\\fileserver\scoop\pkg.msi"
        );

        // Security boundaries: reject quote injection, newlines, NUL, empty, or bare drive root
        assert!(
            format_msiexec_raw_args(
                Path::new(r#"C:\ok\pkg.msi" /i evil"#),
                Path::new(r"C:\ok\dir")
            )
            .is_err()
        );
        assert!(
            format_msiexec_raw_args(Path::new(r"C:\ok\pkg.msi"), Path::new("C:\\ok\\dir\n/x"))
                .is_err()
        );
        assert!(
            format_msiexec_raw_args(Path::new(r"C:\ok\pkg.msi"), Path::new("C:\\ok\\dir\0"))
                .is_err()
        );
        assert!(format_msiexec_raw_args(Path::new(r"C:\ok\pkg.msi"), Path::new(r"C:\")).is_err());
        assert!(format_msiexec_raw_args(Path::new(""), Path::new(r"C:\ok\dir")).is_err());
    }

    #[test]
    fn test_needs_msi_short_staging() {
        let abs_root = if cfg!(windows) { r"C:\scoop" } else { "/scoop" };
        // Scoop cache filename with `#` must trigger short staging
        assert!(needs_msi_short_staging(&PathBuf::from(format!(
            "{abs_root}/cache/7zip#26.06#https_github.com_ip7z_7zip.msi"
        ))));
        // Relative path must trigger short staging
        assert!(needs_msi_short_staging(Path::new("cache/pkg.msi")));
        // Very long path (>180 chars) must trigger short staging
        let long_path = format!("{abs_root}/{}/pkg.msi", "a".repeat(185));
        assert!(needs_msi_short_staging(Path::new(&long_path)));
        // Short clean absolute path does not need staging
        let clean_abs = if cfg!(windows) {
            Path::new(r"C:\tmp\clean\pkg.msi")
        } else {
            Path::new("/tmp/clean/pkg.msi")
        };
        assert!(!needs_msi_short_staging(clean_abs));
    }

    #[test]
    fn test_extract_budget_stops_decompression_bomb() {
        let tmp = TempDir::new().unwrap();
        let out_path = tmp.path().join("bomb.bin");
        let payload = vec![b'A'; 4096];
        let mut cursor = io::Cursor::new(&payload);
        let mut budget = ExtractBudget {
            remaining: 64,
            limit: 64,
        };

        let err = write_stream_preallocated(
            &mut cursor,
            &out_path,
            Some(4096),
            &mut budget,
            Path::new("bomb.zip"),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("decompressed output exceeds safety limit"),
            "unexpected error: {msg}"
        );
        assert!(
            !out_path.exists(),
            "partial output file should be cleaned up when budget is exceeded"
        );

        // Within-budget write succeeds and decrements remaining bytes accurately
        let ok_path = tmp.path().join("ok.bin");
        let mut ok_cursor = io::Cursor::new(b"hello-world");
        write_stream_preallocated(
            &mut ok_cursor,
            &ok_path,
            Some(11),
            &mut budget,
            Path::new("ok.zip"),
        )
        .unwrap();
        assert_eq!(fs::read(&ok_path).unwrap(), b"hello-world");
        assert_eq!(budget.remaining, 64 - 11);
    }
}
