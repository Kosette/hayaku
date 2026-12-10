use futures_util::StreamExt;
use indicatif::{MultiProgress, ProgressBar};
use md5::Md5;
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, RANGE};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};
use crate::manifest::DownloadItem;
use crate::ui;

const DEFAULT_RANGE_THRESHOLD: u64 = 2 * 1024 * 1024; // 2 MiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Sha256,
    Sha512,
    Sha1,
    Md5,
}

pub enum StreamHasher {
    Sha256(Sha256),
    Sha512(Sha512),
    Sha1(Sha1),
    Md5(Md5),
}

impl StreamHasher {
    pub fn new(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Sha256 => Self::Sha256(Sha256::new()),
            HashAlgo::Sha512 => Self::Sha512(Sha512::new()),
            HashAlgo::Sha1 => Self::Sha1(Sha1::new()),
            HashAlgo::Md5 => Self::Md5(Md5::new()),
        }
    }

    #[inline]
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
            Self::Sha1(h) => h.update(data),
            Self::Md5(h) => h.update(data),
        }
    }

    pub fn finalize_hex(self) -> String {
        match self {
            Self::Sha256(h) => hex::encode(h.finalize()),
            Self::Sha512(h) => hex::encode(h.finalize()),
            Self::Sha1(h) => hex::encode(h.finalize()),
            Self::Md5(h) => hex::encode(h.finalize()),
        }
    }
}

/// Parse Scoop hash syntax (`sha256:abc`, `sha512:abc`, `sha1:abc`, `md5:abc`, or bare sha256).
pub fn parse_expected_hash(spec: &str) -> (HashAlgo, String) {
    let trimmed = spec.trim();
    if let Some((prefix, digest)) = trimmed.split_once(':') {
        let algo = match prefix.to_ascii_lowercase().as_str() {
            "sha512" => HashAlgo::Sha512,
            "sha1" => HashAlgo::Sha1,
            "md5" => HashAlgo::Md5,
            _ => HashAlgo::Sha256,
        };
        (algo, digest.trim().to_ascii_lowercase())
    } else {
        (HashAlgo::Sha256, trimmed.to_ascii_lowercase())
    }
}

/// Build Scoop-compatible cache filename: `<app>#<version>#<sanitized_url>`.
pub fn cache_file_path(paths: &ScoopPaths, app: &str, version: &str, raw_url: &str) -> PathBuf {
    let sanitized: String = raw_url
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Guard against OS filename length limits (~255 bytes)
    let url_part = if sanitized.len() > 140 {
        let mut hasher = Sha256::new();
        hasher.update(raw_url.as_bytes());
        let short = hex::encode(hasher.finalize());
        let tail = &sanitized[sanitized.len().saturating_sub(60)..];
        format!("{}_{}", &short[..12], tail)
    } else {
        sanitized
    };
    paths.cache.join(format!("{app}#{version}#{url_part}"))
}

/// Build a pooled HTTP/2-capable reqwest client respecting optional Scoop proxy config.
pub fn build_http_client(paths: &ScoopPaths) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!(
            "hayaku/{} (Scoop-compatible)",
            env!("CARGO_PKG_VERSION")
        ))
        .pool_max_idle_per_host(16)
        .tcp_nodelay(true)
        .connect_timeout(std::time::Duration::from_secs(20));

    if let Some(proxy_str) = paths.config.proxy.as_deref() {
        let p = proxy_str.trim();
        if p.eq_ignore_ascii_case("none") {
            builder = builder.no_proxy();
        }
        if !p.is_empty() && !p.eq_ignore_ascii_case("none") && !p.eq_ignore_ascii_case("default") {
            let proxy_url = if p.contains("://") {
                p.to_string()
            } else {
                format!("http://{p}")
            };
            if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
                builder = builder.proxy(proxy);
            }
        }
    }

    builder
        .build()
        .map_err(|e| HayakuError::Other(format!("failed to create HTTP client: {e}")))
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub no_cache: bool,
    pub skip_hash: bool,
    pub chunks: usize,
}

/// Download (or retrieve from cache) a single `DownloadItem` with streaming or ranged parallel I/O
/// and cryptographic hash verification.
pub async fn download_item(
    client: &reqwest::Client,
    paths: &ScoopPaths,
    app: &str,
    version: &str,
    item: &DownloadItem,
    opts: &DownloadOptions,
    mp: &MultiProgress,
    cancel: CancellationToken,
) -> Result<PathBuf> {
    if cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    tokio::fs::create_dir_all(&paths.cache)
        .await
        .map_err(|e| HayakuError::io_path(&paths.cache, e))?;

    let cache_path = cache_file_path(paths, app, version, &item.raw_url);

    // 1. Local `file://` URL support (great for offline manifests & tests)
    if let Some(local_path) = item.fetch_url.strip_prefix("file://") {
        let src = PathBuf::from(local_path);
        if !opts.skip_hash {
            if let Some(ref expected) = item.hash {
                let src_clone = src.clone();
                let exp_clone = expected.clone();
                tokio::task::spawn_blocking(move || verify_file_hash(&src_clone, &exp_clone))
                    .await
                    .map_err(|e| HayakuError::Other(e.to_string()))??;
            }
        }
        return Ok(src);
    }

    // 2. Cache hit fast path
    if !opts.no_cache && cache_path.is_file() {
        if opts.skip_hash || item.hash.is_none() {
            return Ok(cache_path);
        }
        let cp = cache_path.clone();
        let expected = item.hash.clone().unwrap();
        let check = tokio::task::spawn_blocking(move || verify_file_hash(&cp, &expected))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?;
        if check.is_ok() {
            return Ok(cache_path);
        }
        // Corrupted cache entry: remove and re-download cleanly
        let _ = tokio::fs::remove_file(&cache_path).await;
    }

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp_path = cache_path.with_extension(format!("download.{pid}.{nanos}"));

    let range_threshold = std::env::var("HAYAKU_RANGE_THRESHOLD")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_RANGE_THRESHOLD);

    // Probe server for multi-connection ranged download support when chunks > 1
    let range_info = if opts.chunks > 1 {
        probe_range_support(client, &item.fetch_url).await
    } else {
        None
    };

    let result = match range_info {
        Some(total_len) if total_len >= range_threshold => {
            download_parallel_ranged(
                client,
                app,
                &item.fetch_url,
                &tmp_path,
                total_len,
                opts.chunks,
                item.hash.as_deref(),
                opts.skip_hash,
                mp,
                cancel,
            )
            .await
        }
        _ => {
            download_single_pass_streaming(
                client,
                app,
                &item.fetch_url,
                &tmp_path,
                item.hash.as_deref(),
                opts.skip_hash,
                mp,
                cancel,
            )
            .await
        }
    };

    match result {
        Ok(()) => {
            if opts.no_cache {
                // Keep temp file as download artifact; caller can clean or extract directly
                Ok(tmp_path)
            } else {
                tokio::fs::rename(&tmp_path, &cache_path)
                    .await
                    .map_err(|e| HayakuError::io_path(&cache_path, e))?;
                Ok(cache_path)
            }
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            Err(e)
        }
    }
}

async fn probe_range_support(client: &reqwest::Client, url: &str) -> Option<u64> {
    let resp = client.head(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let accepts_bytes = resp
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("bytes"))
        .unwrap_or(false);
    if !accepts_bytes {
        return None;
    }
    resp.headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
}

/// Single-connection streaming download with **single-pass inline hashing**:
/// computes SHA256/SHA512/SHA1/MD5 on-the-fly as chunks arrive, avoiding a second disk read pass!
#[allow(clippy::too_many_arguments)]
async fn download_single_pass_streaming(
    client: &reqwest::Client,
    app: &str,
    url: &str,
    dest: &Path,
    expected_hash: Option<&str>,
    skip_hash: bool,
    mp: &MultiProgress,
    cancel: CancellationToken,
) -> Result<()> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| HayakuError::Download {
            url: url.to_string(),
            message: e.to_string(),
        })?;

    if !resp.status().is_success() {
        return Err(HayakuError::Download {
            url: url.to_string(),
            message: format!("HTTP {}", resp.status()),
        });
    }

    let total = resp.content_length().unwrap_or(0);
    let pb = if total > 0 {
        let b = mp.add(ProgressBar::new(total));
        b.set_style(ui::download_bar_style());
        b.set_prefix(app.to_string());
        b
    } else {
        ui::make_spinner(mp, app, "downloading...")
    };

    let mut hasher = if !skip_hash {
        expected_hash.map(|h| {
            let (algo, exp) = parse_expected_hash(h);
            (StreamHasher::new(algo), exp)
        })
    } else {
        None
    };

    let file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| HayakuError::io_path(dest, e))?;
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = tokio::select! {
        _ = cancel.cancelled() => {
            pb.finish_and_clear();
            return Err(HayakuError::Cancelled);
        }
        item = stream.next() => item,
    } {
        let chunk = chunk_res.map_err(|e| HayakuError::Download {
            url: url.to_string(),
            message: e.to_string(),
        })?;
        if let Some((ref mut h, _)) = hasher {
            h.update(&chunk);
        }
        writer
            .write_all(&chunk)
            .await
            .map_err(|e| HayakuError::io_path(dest, e))?;
        pb.inc(chunk.len() as u64);
    }

    writer
        .flush()
        .await
        .map_err(|e| HayakuError::io_path(dest, e))?;
    pb.finish_and_clear();

    if let Some((h, expected_hex)) = hasher {
        let actual_hex = h.finalize_hex();
        if actual_hex != expected_hex {
            return Err(HayakuError::HashMismatch {
                file: url.to_string(),
                expected: expected_hex,
                actual: actual_hex,
            });
        }
    }

    Ok(())
}

/// Parallel multi-connection HTTP Range download (built-in aria2-like acceleration).
#[allow(clippy::too_many_arguments)]
async fn download_parallel_ranged(
    client: &reqwest::Client,
    app: &str,
    url: &str,
    dest: &Path,
    total_len: u64,
    chunks: usize,
    expected_hash: Option<&str>,
    skip_hash: bool,
    mp: &MultiProgress,
    cancel: CancellationToken,
) -> Result<()> {
    let chunk_count = chunks.clamp(2, 16) as u64;
    let chunk_size = total_len.div_ceil(chunk_count);

    // Pre-allocate destination file so parallel offset writes are lock-free
    {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dest)
            .map_err(|e| HayakuError::io_path(dest, e))?;
        f.set_len(total_len)
            .map_err(|e| HayakuError::io_path(dest, e))?;
    }

    let pb = mp.add(ProgressBar::new(total_len));
    pb.set_style(ui::download_bar_style());
    pb.set_prefix(app.to_string());

    let shared_file = Arc::new(
        OpenOptions::new()
            .write(true)
            .open(dest)
            .map_err(|e| HayakuError::io_path(dest, e))?,
    );

    let mut handles = Vec::new();
    for i in 0..chunk_count {
        let start = i * chunk_size;
        if start >= total_len {
            break;
        }
        let end = ((i + 1) * chunk_size - 1).min(total_len - 1);

        let client_c = client.clone();
        let url_c = url.to_string();
        let file_c = Arc::clone(&shared_file);
        let pb_c = pb.clone();
        let cancel_c = cancel.clone();

        handles.push(tokio::spawn(async move {
            download_range_slice(&client_c, &url_c, file_c, start, end, pb_c, cancel_c).await
        }));
    }

    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                cancel.cancel();
                pb.finish_and_clear();
                return Err(e);
            }
            Err(e) => {
                cancel.cancel();
                pb.finish_and_clear();
                return Err(HayakuError::Other(e.to_string()));
            }
        }
    }

    // Ensure all writes are flushed before hashing
    drop(shared_file);
    pb.finish_and_clear();

    if !skip_hash {
        if let Some(exp) = expected_hash {
            let dest_c = dest.to_path_buf();
            let exp_c = exp.to_string();
            tokio::task::spawn_blocking(move || verify_file_hash(&dest_c, &exp_c))
                .await
                .map_err(|e| HayakuError::Other(e.to_string()))??;
        }
    }

    Ok(())
}

async fn download_range_slice(
    client: &reqwest::Client,
    url: &str,
    file: Arc<File>,
    start: u64,
    end: u64,
    pb: ProgressBar,
    cancel: CancellationToken,
) -> Result<()> {
    let range_hdr = format!("bytes={start}-{end}");
    let resp = client
        .get(url)
        .header(RANGE, range_hdr)
        .send()
        .await
        .map_err(|e| HayakuError::Download {
            url: url.to_string(),
            message: e.to_string(),
        })?;

    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT && !resp.status().is_success() {
        return Err(HayakuError::Download {
            url: url.to_string(),
            message: format!("HTTP {} on range request", resp.status()),
        });
    }

    let mut offset = start;
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = tokio::select! {
        _ = cancel.cancelled() => return Err(HayakuError::Cancelled),
        item = stream.next() => item,
    } {
        let bytes = chunk_res.map_err(|e| HayakuError::Download {
            url: url.to_string(),
            message: e.to_string(),
        })?;
        let len = bytes.len() as u64;
        let file_clone = Arc::clone(&file);
        let write_offset = offset;
        tokio::task::spawn_blocking(move || write_all_at(&file_clone, &bytes, write_offset))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;
        offset += len;
        pb.inc(len);
    }

    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)?;
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(HayakuError::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            )));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Verify an existing file's hash using a large 256 KiB sequential buffer.
pub fn verify_file_hash(path: &Path, expected_spec: &str) -> Result<()> {
    let (algo, expected_hex) = parse_expected_hash(expected_spec);
    let file = File::open(path).map_err(|e| HayakuError::io_path(path, e))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hasher = StreamHasher::new(algo);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| HayakuError::io_path(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_hex = hasher.finalize_hex();
    if actual_hex != expected_hex {
        return Err(HayakuError::HashMismatch {
            file: path.display().to_string(),
            expected: expected_hex,
            actual: actual_hex,
        });
    }
    Ok(())
}

/// Compute SHA256 hex digest of bytes (utility helper).
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

#[allow(dead_code)]
fn _assert_write_trait<W: Write>() {}
