use futures_util::StreamExt;
use indicatif::{MultiProgress, ProgressBar};
use md5::Md5;
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, COOKIE, RANGE};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};
use crate::manifest::DownloadItem;
use crate::ui;

const DEFAULT_RANGE_THRESHOLD: u64 = 16 * 1024 * 1024; // 16 MiB
const RANGE_WRITE_BUF_SIZE: usize = 1024 * 1024; // 1 MiB write-coalescing buffer per slice
const MAX_PREALLOC_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB cap against spoofed Content-Length headers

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
pub fn parse_expected_hash(spec: &str) -> Result<(HashAlgo, String)> {
    let trimmed = spec.trim();
    if let Some((prefix, digest)) = trimmed.split_once(':') {
        let algo = match prefix.trim().to_ascii_lowercase().as_str() {
            "sha256" => HashAlgo::Sha256,
            "sha512" => HashAlgo::Sha512,
            "sha1" => HashAlgo::Sha1,
            "md5" => HashAlgo::Md5,
            other => {
                return Err(HayakuError::Other(format!(
                    "unsupported hash algorithm '{other}' in '{spec}'"
                )));
            }
        };
        Ok((algo, digest.trim().to_ascii_lowercase()))
    } else {
        Ok((HashAlgo::Sha256, trimmed.to_ascii_lowercase()))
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

/// Scoop-compatible default User-Agent so mirrors/SourceForge/WAFs serve direct binary downloads
/// instead of HTML interstitials or 403 blocks.
const DEFAULT_USER_AGENT: &str =
    "Scoop/1.0 (+http://scoop.sh/) PowerShell/7.4 (Windows NT 10.0; Win64; x64; Desktop)";

/// Build a pooled HTTP/2-capable reqwest client respecting system proxy, optional Scoop proxy
/// config, multi-hop mirror redirects, and Scoop-compatible User-Agent.
pub fn build_http_client(paths: &ScoopPaths) -> Result<reqwest::Client> {
    let ua = std::env::var("HAYAKU_USER_AGENT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            paths
                .config
                .user_agent
                .clone()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());

    let mut builder = reqwest::Client::builder()
        .user_agent(ua)
        .redirect(reqwest::redirect::Policy::limited(15))
        .pool_max_idle_per_host(16)
        .tcp_nodelay(true)
        .connect_timeout(std::time::Duration::from_secs(20));

    if let Some(proxy_str) = paths.config.proxy.as_deref() {
        let p = proxy_str.trim();
        if p.eq_ignore_ascii_case("none") {
            builder = builder.no_proxy();
        } else if !p.is_empty() && !p.eq_ignore_ascii_case("default") {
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

/// Shared execution context for downloading app artifacts.
pub struct DownloadContext<'a> {
    pub client: &'a reqwest::Client,
    pub paths: &'a ScoopPaths,
    pub opts: &'a DownloadOptions,
    pub mp: &'a MultiProgress,
    pub cancel: CancellationToken,
}

/// Download (or retrieve from cache) a single `DownloadItem` with streaming or ranged parallel I/O
/// and cryptographic hash verification.
pub async fn download_item(
    ctx: &DownloadContext<'_>,
    app: &str,
    version: &str,
    item: &DownloadItem,
) -> Result<PathBuf> {
    if ctx.cancel.is_cancelled() {
        return Err(HayakuError::Cancelled);
    }

    tokio::fs::create_dir_all(&ctx.paths.cache)
        .await
        .map_err(|e| HayakuError::io_path(&ctx.paths.cache, e))?;

    let cache_path = cache_file_path(ctx.paths, app, version, &item.raw_url);

    // 1. Local `file://` URL support (handles Unix `file:///tmp/a` and Windows `file:///C:/a%20b`;
    //    explicitly rejects remote UNC hosts like `file://attacker/share` to prevent SMB/NTLM leaks).
    if item.fetch_url.starts_with("file://") {
        let src = parse_local_file_url(&item.fetch_url)?;
        if !ctx.opts.skip_hash
            && let Some(ref expected) = item.hash
        {
            let src_clone = src.clone();
            let exp_clone = expected.clone();
            tokio::task::spawn_blocking(move || verify_file_hash(&src_clone, &exp_clone))
                .await
                .map_err(|e| HayakuError::Other(e.to_string()))??;
        }
        return Ok(src);
    }

    // 2. Cache hit fast path
    if !ctx.opts.no_cache && cache_path.is_file() {
        let expected_hash = if ctx.opts.skip_hash {
            None
        } else {
            item.hash.clone()
        };
        let Some(expected) = expected_hash else {
            ui::verbose(&format!(
                "download cache hit (no hash check): {}",
                cache_path.display()
            ));
            return Ok(cache_path);
        };
        let cp = cache_path.clone();
        let check = tokio::task::spawn_blocking(move || verify_file_hash(&cp, &expected))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))?;
        if check.is_ok() {
            ui::verbose(&format!(
                "download cache hit (verified): {}",
                cache_path.display()
            ));
            return Ok(cache_path);
        }
        ui::verbose(&format!(
            "download cache hash mismatch, re-downloading: {}",
            cache_path.display()
        ));
        // Corrupted cache entry: remove and re-download cleanly
        let _ = tokio::fs::remove_file(&cache_path).await;
    }

    ui::verbose(&format!(
        "downloading {} -> {}",
        item.fetch_url,
        cache_path.display()
    ));

    let tmp_path = cache_path.with_extension(format!(
        "download.{}",
        crate::core::fs_ops::unique_temp_suffix()
    ));

    let range_threshold = std::env::var("HAYAKU_RANGE_THRESHOLD")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_RANGE_THRESHOLD);

    // Probe server for multi-connection ranged download support when chunks > 1.
    // Captures the post-redirect `final_url` so parallel slices hit the same mirror consistently.
    let range_probe = if ctx.opts.chunks > 1 {
        probe_range_support(ctx.client, &item.fetch_url, item.cookie.as_deref()).await
    } else {
        None
    };

    let result = match range_probe {
        Some(probe)
            if probe.total_len >= range_threshold && probe.total_len <= MAX_PREALLOC_BYTES =>
        {
            ui::verbose(&format!(
                "parallel range download: {} ({} bytes, {} chunks)",
                probe.final_url, probe.total_len, ctx.opts.chunks
            ));
            match download_parallel_ranged(ctx, app, item, &probe, &tmp_path).await {
                Ok(true) => Ok(()),
                Ok(false) => {
                    // Server rejected/ignored Range slices; cleanly fall back to single-pass streaming
                    ui::verbose(&format!(
                        "range slices rejected/ignored, falling back to single-stream: {}",
                        item.fetch_url
                    ));
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    download_single_pass_streaming(ctx, app, item, &tmp_path).await
                }
                Err(e) => Err(e),
            }
        }
        _ => download_single_pass_streaming(ctx, app, item, &tmp_path).await,
    };

    match result {
        Ok(()) => {
            if ctx.opts.no_cache {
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

struct RangeProbe {
    final_url: String,
    total_len: u64,
}

/// Probe whether `url` supports byte-range requests and capture its post-redirect final URL.
/// 1. Tries `HEAD` first (cheapest).
/// 2. Falls back to `GET` with `Range: bytes=0-0` for mirrors/CDNs (e.g. SourceForge, S3, GitHub
///    signed URLs) that return 405/403 or omit `Accept-Ranges` on `HEAD`.
async fn probe_range_support(
    client: &reqwest::Client,
    url: &str,
    cookie: Option<&str>,
) -> Option<RangeProbe> {
    // 1. Try HEAD probe
    let mut head_req = client.head(url);
    if let Some(c) = cookie {
        head_req = head_req.header(COOKIE, c);
    }
    if let Ok(resp) = head_req.send().await
        && resp.status().is_success()
    {
        let accepts_bytes = resp
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);
        if accepts_bytes
            && let Some(total_len) = resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
            && total_len > 0
        {
            return Some(RangeProbe {
                final_url: resp.url().to_string(),
                total_len,
            });
        }
    }

    // 2. Fallback: lightweight `GET` with `Range: bytes=0-0` (handles 405/403 HEAD hosts)
    let mut range_req = client.get(url).header(RANGE, "bytes=0-0");
    if let Some(c) = cookie {
        range_req = range_req.header(COOKIE, c);
    }
    let resp = range_req.send().await.ok()?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let total_len = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total)?;
    if total_len == 0 {
        return None;
    }
    Some(RangeProbe {
        final_url: resp.url().to_string(),
        total_len,
    })
}

/// Parse total entity length from an HTTP `Content-Range` header (e.g. `bytes 0-0/123456`).
fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_part) = header.trim().rsplit_once('/')?;
    let total_str = total_part.trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok()
}

/// Parse a `file://` URL into a local filesystem path while rejecting remote UNC hosts
/// (e.g., `file://attacker.example/share/a.zip`) that could leak Windows SMB/NTLM credentials.
fn parse_local_file_url(raw_url: &str) -> Result<PathBuf> {
    let parsed = url::Url::parse(raw_url).map_err(|_| HayakuError::Download {
        url: raw_url.to_string(),
        message: "invalid file:// URL".into(),
    })?;
    if parsed.scheme() != "file" {
        return Err(HayakuError::Download {
            url: raw_url.to_string(),
            message: "expected file:// URL".into(),
        });
    }
    if let Some(host) = parsed.host_str()
        && !host.is_empty()
        && !host.eq_ignore_ascii_case("localhost")
    {
        return Err(HayakuError::Download {
            url: raw_url.to_string(),
            message: format!("remote file:// host '{host}' is not allowed"),
        });
    }
    parsed.to_file_path().map_err(|_| HayakuError::Download {
        url: raw_url.to_string(),
        message: "invalid local file:// path".into(),
    })
}

fn same_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host_str().is_some()
        && ua.host_str() == ub.host_str()
        && ua.port_or_known_default() == ub.port_or_known_default()
}

/// Single-connection streaming download with **single-pass inline hashing**:
/// computes SHA256/SHA512/SHA1/MD5 on-the-fly as chunks arrive, avoiding a second disk read pass!
async fn download_single_pass_streaming(
    ctx: &DownloadContext<'_>,
    app: &str,
    item: &DownloadItem,
    dest: &Path,
) -> Result<()> {
    let mut hasher = if !ctx.opts.skip_hash {
        match item.hash.as_deref() {
            Some(h) => {
                let (algo, exp) = parse_expected_hash(h)?;
                Some((StreamHasher::new(algo), exp))
            }
            None => None,
        }
    } else {
        None
    };

    let url = &item.fetch_url;
    let mut req = ctx.client.get(url);
    if let Some(ref c) = item.cookie {
        req = req.header(COOKIE, c);
    }
    let resp = req.send().await.map_err(|e| HayakuError::Download {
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
        let b = ctx.mp.add(ProgressBar::new(total));
        b.set_style(ui::download_bar_style());
        b.set_prefix(app.to_string());
        b
    } else {
        ui::make_spinner(ctx.mp, app, "downloading...")
    };

    let file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| HayakuError::io_path(dest, e))?;
    // Pre-allocate contiguous extents before sequential streaming from offset 0
    // (zero NTFS VDL zero-fill overhead since writes advance strictly sequentially).
    let preallocated = if total > 0 && total <= MAX_PREALLOC_BYTES {
        file.set_len(total).await.is_ok()
    } else {
        false
    };
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = tokio::select! {
        _ = ctx.cancel.cancelled() => {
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
        let n = chunk.len() as u64;
        written = written.saturating_add(n);
        pb.inc(n);
    }

    writer
        .flush()
        .await
        .map_err(|e| HayakuError::io_path(dest, e))?;
    // Defensive guard: if server over-reported Content-Length, trim any trailing preallocated bytes
    if preallocated && written < total {
        writer
            .get_ref()
            .set_len(written)
            .await
            .map_err(|e| HayakuError::io_path(dest, e))?;
    }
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
/// Returns `Ok(true)` on success, or `Ok(false)` when the server ignores/rejects `Range`
/// so the caller can cleanly fall back to single-connection streaming.
async fn download_parallel_ranged(
    ctx: &DownloadContext<'_>,
    app: &str,
    item: &DownloadItem,
    probe: &RangeProbe,
    dest: &Path,
) -> Result<bool> {
    let url = &probe.final_url;
    let total_len = probe.total_len;
    // Only forward origin Cookie header to the post-redirect URL if scheme+host+port all match
    let slice_cookie = item
        .cookie
        .as_ref()
        .filter(|_| same_origin(&item.fetch_url, url))
        .cloned();
    let chunk_count = ctx.opts.chunks.clamp(2, 16) as u64;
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

    let pb = ctx.mp.add(ProgressBar::new(total_len));
    pb.set_style(ui::download_bar_style());
    pb.set_prefix(app.to_string());

    let shared_file = Arc::new(
        OpenOptions::new()
            .write(true)
            .open(dest)
            .map_err(|e| HayakuError::io_path(dest, e))?,
    );

    // Child token cancels only sibling slices of THIS download, never sibling apps in the DAG!
    let local_cancel = ctx.cancel.child_token();
    let mut handles = Vec::new();
    for i in 0..chunk_count {
        let start = i * chunk_size;
        if start >= total_len {
            break;
        }
        let end = ((i + 1) * chunk_size - 1).min(total_len - 1);

        let task = RangeSliceTask {
            client: ctx.client.clone(),
            url: url.to_string(),
            cookie: slice_cookie.clone(),
            file: Arc::clone(&shared_file),
            start,
            end,
            pb: pb.clone(),
            cancel: local_cancel.clone(),
        };

        handles.push(tokio::spawn(
            async move { download_range_slice(task).await },
        ));
    }

    let mut fallback_single = false;
    let mut first_err: Option<HayakuError> = None;

    for h in handles {
        match h.await {
            Ok(RangeSliceResult::Ok) => {}
            Ok(RangeSliceResult::FallbackSingle) => {
                fallback_single = true;
                local_cancel.cancel();
            }
            Ok(RangeSliceResult::Err(e)) => {
                if first_err.is_none() && !fallback_single {
                    first_err = Some(e);
                }
                local_cancel.cancel();
            }
            Err(e) => {
                if first_err.is_none() && !fallback_single {
                    first_err = Some(HayakuError::Other(e.to_string()));
                }
                local_cancel.cancel();
            }
        }
    }

    // Ensure all writes are flushed and handles dropped before returning or hashing
    drop(shared_file);
    pb.finish_and_clear();

    if fallback_single {
        return Ok(false);
    }
    if let Some(err) = first_err {
        return Err(err);
    }

    if !ctx.opts.skip_hash
        && let Some(exp) = item.hash.as_deref()
    {
        let dest_c = dest.to_path_buf();
        let exp_c = exp.to_string();
        tokio::task::spawn_blocking(move || verify_file_hash(&dest_c, &exp_c))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;
    }

    Ok(true)
}

enum RangeSliceResult {
    Ok,
    FallbackSingle,
    Err(HayakuError),
}

struct RangeSliceTask {
    client: reqwest::Client,
    url: String,
    cookie: Option<String>,
    file: Arc<File>,
    start: u64,
    end: u64,
    pb: ProgressBar,
    cancel: CancellationToken,
}

async fn download_range_slice(task: RangeSliceTask) -> RangeSliceResult {
    const MAX_ATTEMPTS: usize = 3;
    let mut last_err = None;

    for attempt in 0..MAX_ATTEMPTS {
        if task.cancel.is_cancelled() {
            return RangeSliceResult::Err(HayakuError::Cancelled);
        }
        if attempt > 0 {
            let delay = std::time::Duration::from_millis(if attempt == 1 { 300 } else { 800 });
            tokio::select! {
                _ = task.cancel.cancelled() => return RangeSliceResult::Err(HayakuError::Cancelled),
                _ = tokio::time::sleep(delay) => {}
            }
        }

        let range_hdr = format!("bytes={}-{}", task.start, task.end);
        let mut req = task.client.get(&task.url).header(RANGE, range_hdr);
        if let Some(ref c) = task.cookie {
            req = req.header(COOKIE, c);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(HayakuError::Download {
                    url: task.url.clone(),
                    message: e.to_string(),
                });
                continue;
            }
        };

        let status = resp.status();
        // Server ignored Range or mirror forbids concurrent range slices -> single-stream fallback
        if matches!(
            status,
            reqwest::StatusCode::OK
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
                | reqwest::StatusCode::RANGE_NOT_SATISFIABLE
        ) {
            return RangeSliceResult::FallbackSingle;
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            last_err = Some(HayakuError::Download {
                url: task.url.clone(),
                message: format!("HTTP {status} on range request"),
            });
            continue;
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            return RangeSliceResult::Err(HayakuError::Download {
                url: task.url,
                message: format!("HTTP {status} on range request"),
            });
        }

        match stream_range_response(&task, resp).await {
            Ok(()) => return RangeSliceResult::Ok,
            Err(HayakuError::Cancelled) => return RangeSliceResult::Err(HayakuError::Cancelled),
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        }
    }

    // If rate-limited (429) on parallel connections after retries, fall back to single-stream
    if let Some(ref e) = last_err
        && e.to_string().contains("429")
    {
        return RangeSliceResult::FallbackSingle;
    }

    RangeSliceResult::Err(last_err.unwrap_or_else(|| HayakuError::Download {
        url: task.url,
        message: "range slice failed".into(),
    }))
}

async fn stream_range_response(task: &RangeSliceTask, resp: reqwest::Response) -> Result<()> {
    struct PbRollbackGuard<'a> {
        pb: &'a ProgressBar,
        counted: u64,
        committed: bool,
    }
    impl Drop for PbRollbackGuard<'_> {
        fn drop(&mut self) {
            if !self.committed && self.counted > 0 {
                let cur = self.pb.position();
                self.pb.set_position(cur.saturating_sub(self.counted));
            }
        }
    }

    let expected_end = task.end + 1;
    let mut offset = task.start;
    let mut buf_start = task.start;
    let mut pb_guard = PbRollbackGuard {
        pb: &task.pb,
        counted: 0,
        committed: false,
    };
    let mut write_buf: Vec<u8> = Vec::with_capacity(RANGE_WRITE_BUF_SIZE);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = tokio::select! {
        _ = task.cancel.cancelled() => return Err(HayakuError::Cancelled),
        item = stream.next() => item,
    } {
        let bytes = chunk_res.map_err(|e| HayakuError::Download {
            url: task.url.clone(),
            message: e.to_string(),
        })?;
        let len = bytes.len() as u64;
        if offset.saturating_add(len) > expected_end {
            return Err(HayakuError::Download {
                url: task.url.clone(),
                message: "server returned more bytes than requested range".into(),
            });
        }
        write_buf.extend_from_slice(&bytes);
        offset += len;
        task.pb.inc(len);
        pb_guard.counted = pb_guard.counted.saturating_add(len);

        if write_buf.len() >= RANGE_WRITE_BUF_SIZE {
            let flush_data =
                std::mem::replace(&mut write_buf, Vec::with_capacity(RANGE_WRITE_BUF_SIZE));
            let file_clone = Arc::clone(&task.file);
            let write_offset = buf_start;
            tokio::task::spawn_blocking(move || {
                write_all_at(&file_clone, &flush_data, write_offset)
            })
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;
            buf_start = offset;
        }
    }

    if !write_buf.is_empty() {
        let file_clone = Arc::clone(&task.file);
        let write_offset = buf_start;
        tokio::task::spawn_blocking(move || write_all_at(&file_clone, &write_buf, write_offset))
            .await
            .map_err(|e| HayakuError::Other(e.to_string()))??;
    }

    if offset != expected_end {
        return Err(HayakuError::Download {
            url: task.url.clone(),
            message: format!(
                "incomplete range response: expected {} bytes, got {}",
                expected_end - task.start,
                offset - task.start
            ),
        });
    }
    pb_guard.committed = true;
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
    let (algo, expected_hex) = parse_expected_hash(expected_spec)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_expected_hash_algorithms() {
        let (algo, hex) = parse_expected_hash("sha256:ABCDEF").unwrap();
        assert!(matches!(algo, HashAlgo::Sha256));
        assert_eq!(hex, "abcdef");

        assert!(matches!(
            parse_expected_hash("sha512:1234").unwrap().0,
            HashAlgo::Sha512
        ));
        assert!(matches!(
            parse_expected_hash("sha1:1234").unwrap().0,
            HashAlgo::Sha1
        ));
        assert!(matches!(
            parse_expected_hash("md5:1234").unwrap().0,
            HashAlgo::Md5
        ));
        assert!(matches!(
            parse_expected_hash("deadbeef").unwrap().0,
            HashAlgo::Sha256
        ));

        // Unsupported prefix must error rather than silently falling back to sha256
        let err = parse_expected_hash("sha384:abcd").unwrap_err();
        assert!(
            err.to_string().contains("unsupported hash algorithm"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_content_range_same_origin_and_file_url_security() {
        assert_eq!(parse_content_range_total("bytes 0-0/123456"), Some(123456));
        assert_eq!(parse_content_range_total("bytes 0-99/100"), Some(100));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);

        assert!(same_origin(
            "https://example.com/a/b.zip",
            "https://example.com/cdn/b.zip"
        ));
        // Cross-host and scheme-downgrade redirects must NOT match same_origin
        assert!(!same_origin(
            "https://github.com/org/repo/releases/download/v1/a.zip",
            "https://objects.githubusercontent.com/signed/a.zip"
        ));
        assert!(!same_origin(
            "https://example.com:8080/a.zip",
            "http://example.com:8080/a.zip"
        ));
        assert!(DEFAULT_USER_AGENT.starts_with("Scoop/1.0"));

        // Remote UNC file:// hosts must be rejected to prevent SMB/NTLM credential leaks
        assert!(parse_local_file_url("file://attacker.example/share/evil.zip").is_err());
        assert!(parse_local_file_url("file://10.0.0.1/c$/payload.zip").is_err());
        #[cfg(unix)]
        {
            assert!(parse_local_file_url("file:///tmp/local.zip").is_ok());
            assert!(parse_local_file_url("file://localhost/tmp/local.zip").is_ok());
        }
        #[cfg(windows)]
        {
            assert!(parse_local_file_url("file:///C:/Temp/local.zip").is_ok());
            assert!(parse_local_file_url("file://localhost/C:/Temp/local.zip").is_ok());
        }
    }
}
