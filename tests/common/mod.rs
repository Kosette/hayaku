#![allow(dead_code)]

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zip::write::SimpleFileOptions;

/// Isolated mock Scoop filesystem root for end-to-end testing of the real `hk` binary.
pub struct MockScoopEnv {
    pub temp: TempDir,
    pub root: PathBuf,
    pub global_root: PathBuf,
    pub cache: PathBuf,
    pub config_file: PathBuf,
}

impl MockScoopEnv {
    pub fn new() -> Self {
        let temp = TempDir::new().expect("create tempdir");
        let root = temp.path().join("scoop");
        let global_root = temp.path().join("scoop_global");
        let cache = root.join("cache");
        let config_file = temp.path().join("config.json");
        fs::create_dir_all(root.join("buckets")).unwrap();
        fs::create_dir_all(root.join("apps")).unwrap();
        fs::create_dir_all(root.join("shims")).unwrap();
        fs::create_dir_all(root.join("persist")).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(&config_file, "{}").unwrap();

        Self {
            temp,
            root,
            global_root,
            cache,
            config_file,
        }
    }

    /// Run the compiled `hk` binary against this isolated Scoop root.
    pub fn run_hk(&self, args: &[&str]) -> Output {
        self.run_hk_with_env(args, &[])
    }

    pub fn run_hk_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let bin = env!("CARGO_BIN_EXE_hk");
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("SCOOP", &self.root)
            .env("SCOOP_GLOBAL", &self.global_root)
            .env("SCOOP_CACHE", &self.cache)
            .env("SCOOP_CONFIG", &self.config_file)
            .env("NO_COLOR", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute hk binary")
    }

    /// Create a plain local bucket directory with `bucket/` subdirectory.
    pub fn create_bucket(&self, name: &str) -> PathBuf {
        let dir = self.root.join("buckets").join(name).join("bucket");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write a manifest JSON into `<root>/buckets/<bucket>/bucket/<app>.json`.
    pub fn write_manifest(&self, bucket: &str, app: &str, json: &str) -> PathBuf {
        let dir = self.create_bucket(bucket);
        let p = dir.join(format!("{app}.json"));
        fs::write(&p, json).unwrap();
        p
    }

    /// Create a real Git repository acting as an upstream remote bucket, and return its path.
    pub fn create_git_remote_bucket(&self, name: &str, manifests: &[(&str, &str)]) -> PathBuf {
        let repo = self.temp.path().join("remotes").join(name);
        let bdir = repo.join("bucket");
        fs::create_dir_all(&bdir).unwrap();

        git_run(&repo, &["init", "-b", "main"]);
        git_run(&repo, &["config", "user.email", "test@hayaku.dev"]);
        git_run(&repo, &["config", "user.name", "Hayaku Test"]);

        for (app, json) in manifests {
            fs::write(bdir.join(format!("{app}.json")), json).unwrap();
        }
        git_run(&repo, &["add", "."]);
        git_run(&repo, &["commit", "-m", "initial commit"]);
        repo
    }

    /// Add/update a manifest in an existing local Git remote bucket and commit it.
    pub fn commit_remote_manifest(&self, remote_repo: &Path, app: &str, json: &str, msg: &str) {
        let bdir = remote_repo.join("bucket");
        fs::create_dir_all(&bdir).unwrap();
        fs::write(bdir.join(format!("{app}.json")), json).unwrap();
        git_run(remote_repo, &["add", "."]);
        git_run(remote_repo, &["commit", "-m", msg]);
    }
}

fn git_run(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Lightweight async HTTP/1.1 test server with full `HEAD`, `302`, and `Range` (`206 Partial Content`) support.
pub struct MockHttpServer {
    pub addr: SocketAddr,
    pub get_count: Arc<AtomicUsize>,
    pub range_count: Arc<AtomicUsize>,
    pub redirect_hits: Arc<AtomicUsize>,
    pub last_cookies: Arc<Mutex<Vec<String>>>,
    pub last_user_agents: Arc<Mutex<Vec<String>>>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    pub async fn start(files: HashMap<String, Vec<u8>>) -> Self {
        Self::start_custom(files, HashMap::new(), false, false).await
    }

    /// Start a server that advertises `Accept-Ranges: bytes` on HEAD but ignores `Range` headers
    /// on GET and always replies `200 OK` with the full body (testing Range fallback).
    pub async fn start_ignoring_range(files: HashMap<String, Vec<u8>>) -> Self {
        Self::start_custom(files, HashMap::new(), true, false).await
    }

    /// Start a server simulating multi-hop 302 redirects and `HEAD -> 405 Method Not Allowed`
    /// (common on SourceForge, S3 signed URLs, and university mirrors).
    pub async fn start_with_redirects_and_no_head(
        files: HashMap<String, Vec<u8>>,
        redirects: HashMap<String, String>,
    ) -> Self {
        Self::start_custom(files, redirects, false, true).await
    }

    async fn start_custom(
        files: HashMap<String, Vec<u8>>,
        redirects: HashMap<String, String>,
        ignore_range: bool,
        reject_head: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let files = Arc::new(Mutex::new(files));
        let redirects = Arc::new(redirects);
        let get_count = Arc::new(AtomicUsize::new(0));
        let range_count = Arc::new(AtomicUsize::new(0));
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let last_cookies = Arc::new(Mutex::new(Vec::new()));
        let last_user_agents = Arc::new(Mutex::new(Vec::new()));

        let files_c = Arc::clone(&files);
        let redirects_c = Arc::clone(&redirects);
        let get_c = Arc::clone(&get_count);
        let range_c = Arc::clone(&range_count);
        let redir_c = Arc::clone(&redirect_hits);
        let cookies_c = Arc::clone(&last_cookies);
        let uas_c = Arc::clone(&last_user_agents);

        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let files_cc = Arc::clone(&files_c);
                let redirects_cc = Arc::clone(&redirects_c);
                let get_cc = Arc::clone(&get_c);
                let range_cc = Arc::clone(&range_c);
                let redir_cc = Arc::clone(&redir_c);
                let cookies_cc = Arc::clone(&cookies_c);
                let uas_cc = Arc::clone(&uas_c);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = req.lines();
                    let Some(first_line) = lines.next() else {
                        return;
                    };
                    let parts: Vec<&str> = first_line.split_whitespace().collect();
                    if parts.len() < 2 {
                        return;
                    }
                    let method = parts[0];
                    let path = parts[1];

                    let mut range_hdr: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("Range") {
                                range_hdr = Some(v.trim().to_string());
                            } else if k.eq_ignore_ascii_case("Cookie") {
                                cookies_cc.lock().unwrap().push(v.trim().to_string());
                            } else if k.eq_ignore_ascii_case("User-Agent") {
                                uas_cc.lock().unwrap().push(v.trim().to_string());
                            }
                        }
                    }

                    if let Some(target) = redirects_cc.get(path) {
                        redir_cc.fetch_add(1, Ordering::SeqCst);
                        let hdr = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }

                    let body_opt = {
                        let guard = files_cc.lock().unwrap();
                        guard.get(path).cloned()
                    };

                    let Some(body) = body_opt else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    };

                    if method == "HEAD" {
                        if reject_head {
                            let _ = sock
                                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }

                    get_cc.fetch_add(1, Ordering::SeqCst);

                    if !ignore_range
                        && let Some(rh) = range_hdr
                        && let Some(spec) = rh.strip_prefix("bytes=")
                        && let Some((s, e)) = spec.split_once('-')
                        && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
                        && start <= end
                        && end < body.len()
                    {
                        range_cc.fetch_add(1, Ordering::SeqCst);
                        let slice = &body[start..=end];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                        return;
                    }

                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        Self {
            addr,
            get_count,
            range_count,
            redirect_hits,
            last_cookies,
            last_user_agents,
            _handle: handle,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

/// Build an in-memory `.zip` archive from `(path, content, unix_mode)` tuples.
pub fn build_zip(entries: &[(&str, &[u8], u32)]) -> (Vec<u8>, String) {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        for (name, content, mode) in entries {
            let opts = SimpleFileOptions::default().unix_permissions(*mode);
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap();
    }
    let bytes = cursor.into_inner();
    let hash = sha256_hex(&bytes);
    (bytes, hash)
}

/// Build an in-memory `.tar.gz` archive from `(path, content, unix_mode)` tuples.
pub fn build_tar_gz(entries: &[(&str, &[u8], u32)]) -> (Vec<u8>, String) {
    let enc = GzEncoder::new(Vec::new(), Compression::fast());
    let mut builder = tar::Builder::new(enc);
    for (name, content, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(*mode);
        header.set_cksum();
        builder.append_data(&mut header, *name, *content).unwrap();
    }
    let enc = builder.into_inner().unwrap();
    let bytes = enc.finish().unwrap();
    let hash = sha256_hex(&bytes);
    (bytes, hash)
}

/// Build an in-memory `.tar.xz` archive from `(path, content, unix_mode)` tuples.
pub fn build_tar_xz(entries: &[(&str, &[u8], u32)]) -> (Vec<u8>, String) {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        for (name, content, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            builder.append_data(&mut header, *name, *content).unwrap();
        }
        builder.finish().unwrap();
    }
    let mut xz_writer =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
    xz_writer.write_all(&tar_bytes).unwrap();
    let xz_bytes = xz_writer.finish().unwrap();
    let hash = sha256_hex(&xz_bytes);
    (xz_bytes, hash)
}

/// Build an in-memory single-file `.gz` stream.
pub fn build_gz(content: &[u8]) -> (Vec<u8>, String) {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(content).unwrap();
    let bytes = enc.finish().unwrap();
    let hash = sha256_hex(&bytes);
    (bytes, hash)
}

/// Build an in-memory single-file `.gz` stream with an RFC 1952 `FNAME` header.
pub fn build_gz_with_fname(content: &[u8], fname: &str) -> (Vec<u8>, String) {
    let mut enc = flate2::GzBuilder::new()
        .filename(fname)
        .write(Vec::new(), Compression::fast());
    enc.write_all(content).unwrap();
    let bytes = enc.finish().unwrap();
    let hash = sha256_hex(&bytes);
    (bytes, hash)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}
