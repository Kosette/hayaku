mod common;

use common::{MockHttpServer, MockScoopEnv, build_tar_gz, build_zip};
use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::atomic::Ordering;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_install_zip_extract_dir_shims_env_hooks_and_cache_hit() {
    let env = MockScoopEnv::new();

    let script = b"#!/bin/sh\necho \"hello-v1 $@\"\n";
    let (zip_bytes, zip_hash) = build_zip(&[
        ("hello-1.0.0/bin/hello.sh", script, 0o755),
        ("hello-1.0.0/data/default.txt", b"initial-data", 0o644),
    ]);

    let mut files = HashMap::new();
    files.insert("/hello-1.0.0.zip".to_string(), zip_bytes);
    let server = MockHttpServer::start(files).await;

    let manifest = format!(
        r#"{{
  "version": "1.0.0",
  "description": "Hello CLI",
  "url": "{url}",
  "hash": "sha256:{zip_hash}",
  "extract_dir": "hello-1.0.0",
  "bin": [["bin/hello.sh", "hello", "--greet"]],
  "env_add_path": "bin",
  "env_set": {{ "HELLO_HOME": "$dir" }},
  "persist": "data",
  "pre_install": "echo pre",
  "post_install": "echo post",
  "notes": "Run hello to test"
}}"#,
        url = server.url("/hello-1.0.0.zip")
    );
    env.write_manifest("main", "hello", &manifest);

    // 1. Install
    let out = env.run_hk(&["install", "hello"]);
    assert!(
        out.status.success(),
        "install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(server.get_count.load(Ordering::SeqCst), 1);

    // Verify extract_dir stripped properly
    let current = env.root.join("apps/hello/current");
    assert!(current.join("bin/hello.sh").is_file());
    assert!(!current.join("hello-1.0.0").exists());

    // Verify shim executes and passes configured args
    let shim_out = Command::new(env.root.join("shims/hello"))
        .arg("world")
        .output()
        .expect("run shim");
    assert!(shim_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&shim_out.stdout).trim(),
        "hello-v1 --greet world"
    );

    // Verify .sim_env.json recorded PATH and env_set
    let sim_env: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.root.join(".sim_env.json")).unwrap()).unwrap();
    assert!(
        sim_env["path"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().ends_with("apps/hello/current/bin"))
    );
    assert!(sim_env["vars"]["HELLO_HOME"].is_string());

    // Verify hooks ran
    let hooks_log = fs::read_to_string(env.root.join(".sim_hooks.log")).unwrap();
    assert!(hooks_log.contains("phase=pre_install app=hello"));
    assert!(hooks_log.contains("phase=post_install app=hello"));

    // Modify persisted file through current/data
    fs::write(current.join("data/user.txt"), "precious-user-state").unwrap();

    // 2. Uninstall (without --purge): must remove app & shims & env, MUST preserve persist!
    let out = env.run_hk(&["uninstall", "hello"]);
    assert!(
        out.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!env.root.join("apps/hello").exists());
    assert!(!env.root.join("shims/hello").exists());
    assert_eq!(
        fs::read_to_string(env.root.join("persist/hello/data/user.txt")).unwrap(),
        "precious-user-state"
    );
    let sim_env_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.root.join(".sim_env.json")).unwrap()).unwrap();
    assert!(sim_env_after["vars"].get("HELLO_HOME").is_none());

    // 3. Reinstall from cache: HTTP server MUST see 0 new GET requests, and persisted data re-links!
    let out = env.run_hk(&["install", "hello"]);
    assert!(out.status.success());
    assert_eq!(
        server.get_count.load(Ordering::SeqCst),
        1,
        "expected cache hit with zero additional HTTP downloads"
    );
    assert_eq!(
        fs::read_to_string(env.root.join("apps/hello/current/data/user.txt")).unwrap(),
        "precious-user-state"
    );

    // 4. Uninstall with --purge: removes persist too
    let out = env.run_hk(&["uninstall", "hello", "--purge"]);
    assert!(out.status.success());
    assert!(!env.root.join("persist/hello").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_parallel_ranged_download_and_hash_mismatch_rejection() {
    let env = MockScoopEnv::new();

    // Build a ~16 KiB tar.gz archive and lower range threshold to 1024 bytes so 4-way parallel Range triggers
    let big_payload = vec![b'A'; 64 * 1024];
    let (tgz_bytes, tgz_hash) = build_tar_gz(&[("payload.bin", &big_payload, 0o644)]);

    let mut files = HashMap::new();
    files.insert("/big.tar.gz".to_string(), tgz_bytes);
    let server = MockHttpServer::start(files).await;

    let good_manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "{tgz_hash}"
}}"#,
        url = server.url("/big.tar.gz")
    );
    env.write_manifest("main", "bigpkg", &good_manifest);

    let out = env.run_hk_with_env(
        &["install", "bigpkg", "--chunks", "4"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(
        out.status.success(),
        "ranged install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server.range_count.load(Ordering::SeqCst) >= 4,
        "expected >= 4 parallel Range requests, got {}",
        server.range_count.load(Ordering::SeqCst)
    );
    assert_eq!(
        fs::read(env.root.join("apps/bigpkg/current/payload.bin")).unwrap(),
        big_payload
    );

    // Bad hash must fail cleanly and leave NO app dir
    let bad_manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "0000000000000000000000000000000000000000000000000000000000000000"
}}"#,
        url = server.url("/big.tar.gz")
    );
    env.write_manifest("main", "badpkg", &bad_manifest);
    let out = env.run_hk(&["install", "badpkg"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Hash mismatch"));
    assert!(!env.root.join("apps/badpkg").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dag_dependencies_and_cycle_detection() {
    let env = MockScoopEnv::new();

    let (z_base, h_base) = build_zip(&[("base.txt", b"base", 0o644)]);
    let (z_mid, h_mid) = build_zip(&[("mid.txt", b"mid", 0o644)]);
    let (z_top, h_top) = build_zip(&[("top.txt", b"top", 0o644)]);

    let mut files = HashMap::new();
    files.insert("/base.zip".to_string(), z_base);
    files.insert("/mid.zip".to_string(), z_mid);
    files.insert("/top.zip".to_string(), z_top);
    let server = MockHttpServer::start(files).await;

    env.write_manifest(
        "main",
        "dep-base",
        &format!(
            r#"{{"version":"1.0","url":"{}","hash":"{h_base}"}}"#,
            server.url("/base.zip")
        ),
    );
    env.write_manifest(
        "main",
        "dep-mid",
        &format!(
            r#"{{"version":"1.0","depends":"dep-base","url":"{}","hash":"{h_mid}"}}"#,
            server.url("/mid.zip")
        ),
    );
    env.write_manifest(
        "main",
        "dep-top",
        &format!(
            r#"{{"version":"1.0","depends":["dep-mid"],"url":"{}","hash":"{h_top}"}}"#,
            server.url("/top.zip")
        ),
    );

    let out = env.run_hk(&["install", "dep-top"]);
    assert!(
        out.status.success(),
        "DAG install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.root.join("apps/dep-base/current/base.txt").is_file());
    assert!(env.root.join("apps/dep-mid/current/mid.txt").is_file());
    assert!(env.root.join("apps/dep-top/current/top.txt").is_file());

    // Cycle detection
    env.write_manifest(
        "main",
        "cyc-a",
        r#"{"version":"1.0","depends":"cyc-b","url":"http://127.0.0.1:1/a.zip"}"#,
    );
    env.write_manifest(
        "main",
        "cyc-b",
        r#"{"version":"1.0","depends":"cyc-a","url":"http://127.0.0.1:1/b.zip"}"#,
    );
    let out = env.run_hk(&["install", "cyc-a"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Dependency cycle"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_bucket_update_and_app_upgrade() {
    let env = MockScoopEnv::new();

    let (v1_bytes, v1_hash) = build_zip(&[
        ("tool.sh", b"#!/bin/sh\necho v1\n", 0o755),
        ("cfg/app.conf", b"default-v1", 0o644),
    ]);
    let (v2_bytes, v2_hash) = build_zip(&[
        ("tool.sh", b"#!/bin/sh\necho v2\n", 0o755),
        ("cfg/app.conf", b"default-v2", 0o644),
    ]);

    let mut files = HashMap::new();
    files.insert("/tool-1.0.zip".to_string(), v1_bytes);
    files.insert("/tool-2.0.zip".to_string(), v2_bytes);
    let server = MockHttpServer::start(files).await;

    let m_v1 = format!(
        r#"{{"version":"1.0.0","url":"{}","hash":"{v1_hash}","bin":[["tool.sh","mytool"]],"persist":"cfg"}}"#,
        server.url("/tool-1.0.zip")
    );
    let m_v2 = format!(
        r#"{{"version":"2.0.0","url":"{}","hash":"{v2_hash}","bin":[["tool.sh","mytool"]],"persist":"cfg"}}"#,
        server.url("/tool-2.0.zip")
    );

    // Create 3 independent local Git remote buckets
    let remote_main = env.create_git_remote_bucket("main", &[("mytool", &m_v1)]);
    let remote_extras =
        env.create_git_remote_bucket("extras", &[("other", r#"{"version":"1.0"}"#)]);
    let remote_versions =
        env.create_git_remote_bucket("versions", &[("vapp", r#"{"version":"1.0"}"#)]);

    for (name, repo) in [
        ("main", &remote_main),
        ("extras", &remote_extras),
        ("versions", &remote_versions),
    ] {
        let out = env.run_hk(&["bucket", "add", name, repo.to_str().unwrap()]);
        assert!(out.status.success());
    }

    // Install v1.0.0 and customize persisted config
    let out = env.run_hk(&["install", "mytool"]);
    assert!(out.status.success());
    fs::write(
        env.root.join("apps/mytool/current/cfg/app.conf"),
        "user-custom",
    )
    .unwrap();

    // Push updates to all 3 git remotes
    env.commit_remote_manifest(&remote_main, "mytool", &m_v2, "bump mytool 2.0.0");
    env.commit_remote_manifest(
        &remote_extras,
        "other",
        r#"{"version":"2.0"}"#,
        "bump other",
    );
    env.commit_remote_manifest(
        &remote_versions,
        "vapp",
        r#"{"version":"2.0"}"#,
        "bump vapp",
    );

    // Run `hk update *` — concurrently syncs all 3 buckets and upgrades mytool to 2.0.0!
    let out = env.run_hk(&["update", "*"]);
    assert!(
        out.status.success(),
        "update * failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Verify upgraded shim outputs v2 and persisted config stayed `user-custom`!
    let shim_out = Command::new(env.root.join("shims/mytool"))
        .output()
        .expect("run upgraded shim");
    assert_eq!(String::from_utf8_lossy(&shim_out.stdout).trim(), "v2");
    assert_eq!(
        fs::read_to_string(env.root.join("apps/mytool/current/cfg/app.conf")).unwrap(),
        "user-custom"
    );

    // Verify `hk status` now reports everything ok
    let st = env.run_hk(&["status"]);
    assert!(st.status.success());
    assert!(String::from_utf8_lossy(&st.stdout).contains("Everything is ok!"));
}
