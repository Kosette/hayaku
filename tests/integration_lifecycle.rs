#![cfg(not(windows))]

mod common;

use common::{MockHttpServer, MockScoopEnv, build_gz, build_tar_gz, build_zip};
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
  "notes": [
    "Run hello $version from $dir",
    "Persist at $persist_dir (keep $dir_other)"
  ]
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

    // Verify notes variables expanded in install stdout
    let install_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        install_stdout.contains(&format!("Run hello 1.0.0 from {}", current.display())),
        "expected expanded $dir in notes, got: {install_stdout}"
    );
    assert!(
        install_stdout.contains(&format!(
            "Persist at {} (keep $dir_other)",
            env.root.join("persist/hello").display()
        )),
        "expected expanded $persist_dir without touching $dir_other, got: {install_stdout}"
    );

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
    assert!(
        sim_env["path"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().ends_with("/shims")),
        "expected shims dir to be added to PATH, got: {:?}",
        sim_env["path"]
    );
    assert!(sim_env["vars"]["HELLO_HOME"].is_string());

    // Verify hooks ran with cmd=install, and post_install already sees HELLO_HOME from env_set
    let hooks_log = fs::read_to_string(env.root.join(".sim_hooks.log")).unwrap();
    assert!(hooks_log.contains("phase=pre_install cmd=install app=hello"));
    assert!(hooks_log.contains("phase=post_install cmd=install app=hello"));
    assert!(
        hooks_log
            .lines()
            .any(|l| l.contains("phase=post_install") && l.contains("HELLO_HOME=")),
        "expected post_install to receive HELLO_HOME in process env, got: {hooks_log}"
    );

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
        r#"{{"version":"1.0.0","url":"{}","hash":"{v1_hash}","bin":[["tool.sh","mytool"]],"persist":"cfg","env_set":{{"MYTOOL_HOME":"$dir","MYTOOL_OLD":"legacy"}}}}"#,
        server.url("/tool-1.0.zip")
    );
    let m_v2 = format!(
        r#"{{"version":"2.0.0","url":"{}","hash":"{v2_hash}","bin":[["tool.sh","mytool"]],"persist":"cfg","env_set":{{"MYTOOL_HOME":"$dir","MYTOOL_VER":"$version"}}}}"#,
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

    // Regression: update must remove obsolete env_set keys AND preserve/update kept env_set keys
    let sim_env_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.root.join(".sim_env.json")).unwrap()).unwrap();
    assert_eq!(
        sim_env_after["vars"]["MYTOOL_HOME"].as_str(),
        Some(env.root.join("apps/mytool/current").to_str().unwrap()),
        "MYTOOL_HOME must remain set after update"
    );
    assert_eq!(sim_env_after["vars"]["MYTOOL_VER"].as_str(), Some("2.0.0"));
    assert!(
        sim_env_after["vars"].get("MYTOOL_OLD").is_none(),
        "obsolete MYTOOL_OLD should be removed after update"
    );

    // Verify `hk status` now reports everything ok
    let st = env.run_hk(&["status"]);
    assert!(st.status.success());
    assert!(String::from_utf8_lossy(&st.stdout).contains("Everything is ok!"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_uninstall_global_app_without_global_flag_cleans_global_env_and_shortcuts() {
    let env = MockScoopEnv::new();

    let (zip_bytes, zip_hash) = build_zip(&[("bin/gtool.sh", b"#!/bin/sh\necho global\n", 0o755)]);
    let mut files = HashMap::new();
    files.insert("/gtool.zip".to_string(), zip_bytes);
    let server = MockHttpServer::start(files).await;

    let manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "sha256:{zip_hash}",
  "bin": [["bin/gtool.sh", "gtool"]],
  "shortcuts": [["bin/gtool.sh", "Global Tool", "--dir $dir --ver $version"]],
  "env_add_path": "bin",
  "env_set": {{ "GTOOL_HOME": "$dir" }}
}}"#,
        url = server.url("/gtool.zip")
    );
    env.write_manifest("main", "gtool", &manifest);

    // Install globally with -g
    let out = env.run_hk(&["install", "-g", "gtool"]);
    assert!(
        out.status.success(),
        "global install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        env.global_root
            .join("apps/gtool/current/bin/gtool.sh")
            .is_file()
    );
    assert!(env.global_root.join("shims/gtool").is_file());

    let lnk = env.global_root.join(".sim_shortcuts/Global Tool.lnk");
    assert!(lnk.is_file(), "expected global shortcut to be created");
    let lnk_body = fs::read_to_string(&lnk).unwrap();
    assert!(
        lnk_body.contains(&format!(
            "args=--dir {} --ver 1.0.0",
            env.global_root.join("apps/gtool/current").display()
        )),
        "expected expanded shortcut args, got: {lnk_body}"
    );

    let global_env_before: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.global_root.join(".sim_env_global.json")).unwrap(),
    )
    .unwrap();
    assert!(global_env_before["vars"]["GTOOL_HOME"].is_string());

    // Uninstall WITHOUT passing -g (auto-discovers global app)
    let out = env.run_hk(&["uninstall", "gtool"]);
    assert!(
        out.status.success(),
        "uninstall without -g failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!env.global_root.join("apps/gtool").exists());
    assert!(!env.global_root.join("shims/gtool").exists());
    assert!(!lnk.exists(), "expected global shortcut to be removed");

    // Regression: global PATH and env_set must be cleaned up even when -g was omitted on uninstall
    let global_env_after: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.global_root.join(".sim_env_global.json")).unwrap(),
    )
    .unwrap();
    assert!(
        global_env_after["vars"].get("GTOOL_HOME").is_none(),
        "GTOOL_HOME must be removed from global env"
    );
    let global_paths = global_env_after["path"].as_array().unwrap();
    assert!(
        !global_paths
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("apps/gtool")),
        "global app PATH entry must be removed, got: {global_paths:?}"
    );
    assert!(
        global_paths
            .iter()
            .any(|v| v.as_str().unwrap_or("").ends_with("/shims")),
        "shared global shims PATH entry should be preserved, got: {global_paths:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_multi_url_extract_to_array_bin_persist_and_uninstall_hooks() {
    let env = MockScoopEnv::new();

    let (core_zip, core_hash) = build_zip(&[
        ("Core-1.0/bin/a.sh", b"#!/bin/sh\necho \"a:$*\"\n", 0o755),
        ("Core-1.0/bin/b.sh", b"#!/bin/sh\necho \"b:$*\"\n", 0o755),
        ("Core-1.0/cfg/app.conf", b"default-cfg", 0o644),
        ("Core-1.0/logs/init.log", b"default-log", 0o644),
    ]);
    let (plugin_zip, plugin_hash) = build_zip(&[("Plugin-Dir/ext.txt", b"plugin-ok", 0o644)]);

    let mut files = HashMap::new();
    files.insert("/core.zip".to_string(), core_zip);
    files.insert("/plugin.zip".to_string(), plugin_zip);
    let server = MockHttpServer::start(files).await;

    let manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": ["{core_url}", "{plugin_url}"],
  "hash": ["sha256:{core_hash}", "sha256:{plugin_hash}"],
  "extract_dir": ["core-1.0", "plugin-dir"],
  "extract_to": ["", "plugins"],
  "bin": [
    "bin/a.sh",
    "bin/b.sh",
    ["bin/a.sh", "a-cfg", "$persist_dir/cfg"]
  ],
  "persist": ["cfg", "logs"],
  "pre_uninstall": "echo pre-un",
  "post_uninstall": "echo post-un"
}}"#,
        core_url = server.url("/core.zip"),
        plugin_url = server.url("/plugin.zip")
    );
    env.write_manifest("main", "suite", &manifest);

    let out = env.run_hk(&["install", "suite"]);
    assert!(
        out.status.success(),
        "install suite failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let current = env.root.join("apps/suite/current");
    assert!(current.join("bin/a.sh").is_file());
    assert!(current.join("bin/b.sh").is_file());
    assert_eq!(
        fs::read_to_string(current.join("plugins/ext.txt")).unwrap(),
        "plugin-ok"
    );

    // Regression: string array `bin: ["bin/a.sh", "bin/b.sh", ...]` must create ALL 3 shims
    let out_a = Command::new(env.root.join("shims/a")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out_a.stdout).trim(), "a:");
    let out_b = Command::new(env.root.join("shims/b")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out_b.stdout).trim(), "b:");

    // Regression: shim args must expand `$persist_dir`
    let out_acfg = Command::new(env.root.join("shims/a-cfg")).output().unwrap();
    let expected_cfg = env.root.join("persist/suite/cfg");
    assert_eq!(
        String::from_utf8_lossy(&out_acfg.stdout).trim(),
        format!("a:{}", expected_cfg.display())
    );

    // Regression: string array `persist: ["cfg", "logs"]` must persist BOTH directories separately
    assert_eq!(
        fs::read_to_string(env.root.join("persist/suite/cfg/app.conf")).unwrap(),
        "default-cfg"
    );
    assert_eq!(
        fs::read_to_string(env.root.join("persist/suite/logs/init.log")).unwrap(),
        "default-log"
    );

    // Uninstall and verify hooks receive `cmd=uninstall` and versioned `$dir` (NOT `current`)
    let out = env.run_hk(&["uninstall", "suite"]);
    assert!(
        out.status.success(),
        "uninstall suite failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hooks_log = fs::read_to_string(env.root.join(".sim_hooks.log")).unwrap();
    let versioned_dir = env.root.join("apps/suite/1.0.0");
    assert!(
        hooks_log.contains(&format!(
            "phase=pre_uninstall cmd=uninstall app=suite version=1.0.0 dir={}",
            versioned_dir.display()
        )),
        "expected versioned dir and cmd=uninstall in pre_uninstall, got: {hooks_log}"
    );
    assert!(
        hooks_log.contains(&format!(
            "phase=post_uninstall cmd=uninstall app=suite version=1.0.0 dir={}",
            versioned_dir.display()
        )),
        "expected versioned dir and cmd=uninstall in post_uninstall, got: {hooks_log}"
    );

    // Security regression: unsafe `extract_to` traversal must be rejected
    let evil_manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": "{plugin_url}",
  "hash": "sha256:{plugin_hash}",
  "extract_to": "../escape"
}}"#,
        plugin_url = server.url("/plugin.zip")
    );
    env.write_manifest("main", "evil-extract", &evil_manifest);
    let out = env.run_hk(&["install", "evil-extract"]);
    assert!(!out.status.success(), "unsafe extract_to must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unsafe extract_to path"),
        "expected path traversal rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_batch2_installer_suggest_psmodule_gz_cookie_and_innosetup() {
    let env = MockScoopEnv::new();

    let (gz_bytes, gz_hash) = build_gz(b"#!/bin/sh\necho \"from-gz:$*\"\n");
    let setup_bytes = b"fake-setup-binary".to_vec();
    let setup_hash = common::sha256_hex(&setup_bytes);
    let (helper_zip, helper_hash) = build_zip(&[("helper.txt", b"ok", 0o644)]);

    let mut files = HashMap::new();
    files.insert("/mycli.sh.gz".to_string(), gz_bytes);
    files.insert("/my-setup.exe".to_string(), setup_bytes);
    files.insert("/helper.zip".to_string(), helper_zip);
    let server = MockHttpServer::start(files).await;

    // 1. Single-file .gz + cookie + psmodule + suggest + installer.file (keep=false) + uninstaller.file
    let manifest = format!(
        r#"{{
  "version": "1.0.0",
  "url": ["{gz_url}", "{setup_url}"],
  "hash": ["sha256:{gz_hash}", "sha256:{setup_hash}"],
  "cookie": {{ "license": "accepted" }},
  "bin": "mycli.sh",
  "psmodule": {{ "name": "MyMod" }},
  "suggest": {{ "Helper": ["main/opt-helper"] }},
  "installer": {{
    "args": ["/S", "/SRC=$fname", "/DIR=$dir", "/ARCH=$architecture"],
    "keep": false
  }},
  "uninstaller": {{
    "file": "mycli.sh",
    "args": ["--clean", "$dir"]
  }}
}}"#,
        gz_url = server.url("/mycli.sh.gz"),
        setup_url = server.url("/my-setup.exe"),
    );
    env.write_manifest("main", "batch2app", &manifest);
    env.write_manifest(
        "main",
        "opt-helper",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{helper_hash}"}}"#,
            server.url("/helper.zip")
        ),
    );

    let out = env.run_hk(&["install", "batch2app"]);
    assert!(
        out.status.success(),
        "install batch2app failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let install_stdout = String::from_utf8_lossy(&out.stdout);

    // Verify HTTP Cookie header was sent to server
    assert!(
        server
            .last_cookies
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("license=accepted")),
        "expected Cookie header 'license=accepted' to be sent"
    );

    // Verify single-file .gz decompressed to executable mycli.sh and shim works
    let current = env.root.join("apps/batch2app/current");
    assert!(current.join("mycli.sh").is_file());
    let shim_out = Command::new(env.root.join("shims/mycli"))
        .arg("hi")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&shim_out.stdout).trim(),
        "from-gz:hi"
    );

    // Verify installer.file ran with expanded $fname/$dir/$architecture AND deleted my-setup.exe (keep=false)
    assert!(
        !current.join("my-setup.exe").exists(),
        "installer file should be removed when keep=false"
    );
    let hooks_log = fs::read_to_string(env.root.join(".sim_hooks.log")).unwrap();
    let vdir = env.root.join("apps/batch2app/1.0.0");
    assert!(
        hooks_log.contains(&format!(
            "phase=installer_file cmd=install app=batch2app file={} args=/S /SRC=my-setup.exe /DIR={}",
            vdir.join("my-setup.exe").display(),
            vdir.display()
        )),
        "expected installer_file log entry, got: {hooks_log}"
    );

    // Verify psmodule symlink created & PSModulePath recorded
    let mod_link = env.root.join("modules/MyMod");
    assert!(mod_link.join("mycli.sh").is_file());
    let sim_env: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.root.join(".sim_env.json")).unwrap()).unwrap();
    assert!(
        sim_env["vars"]["PSModulePath"]
            .as_str()
            .unwrap_or("")
            .contains(&env.root.join("modules").to_string_lossy().to_string()),
        "expected PSModulePath to contain scoop modules dir"
    );

    // Verify suggest displayed on install and exposed in `hk info --json`
    assert!(
        install_stdout.contains("suggests installing")
            && install_stdout.contains("main/opt-helper"),
        "expected suggest output on install, got: {install_stdout}"
    );
    let info_out = env.run_hk(&["info", "batch2app", "--json"]);
    assert!(info_out.status.success());
    let info_json: serde_json::Value = serde_json::from_slice(&info_out.stdout).unwrap();
    assert_eq!(info_json["suggestions"]["Helper"][0], "main/opt-helper");

    // Installing opt-helper fulfills the suggestion on subsequent force reinstall
    assert!(env.run_hk(&["install", "opt-helper"]).status.success());
    let reinstall_out = env.run_hk(&["install", "--force", "batch2app"]);
    assert!(reinstall_out.status.success());
    assert!(
        !String::from_utf8_lossy(&reinstall_out.stdout).contains("suggests installing"),
        "fulfilled suggestion should not be shown again"
    );

    // Uninstall verifies uninstaller.file runs and psmodule link is removed
    let un_out = env.run_hk(&["uninstall", "batch2app"]);
    assert!(
        un_out.status.success(),
        "uninstall batch2app failed: {}",
        String::from_utf8_lossy(&un_out.stderr)
    );
    assert!(
        !mod_link.exists(),
        "psmodule link should be removed on uninstall"
    );
    let hooks_after = fs::read_to_string(env.root.join(".sim_hooks.log")).unwrap();
    assert!(
        hooks_after.contains("phase=uninstaller_file cmd=uninstall app=batch2app"),
        "expected uninstaller_file execution on uninstall, got: {hooks_after}"
    );

    // 2. innosetup: true without innounp installed gives actionable error
    let inno_manifest = format!(
        r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{setup_hash}","innosetup":true}}"#,
        server.url("/my-setup.exe")
    );
    env.write_manifest("main", "inno-app", &inno_manifest);
    let inno_out = env.run_hk_with_env(&["install", "inno-app"], &[("PATH", "")]);
    assert!(!inno_out.status.success());
    assert!(
        String::from_utf8_lossy(&inno_out.stderr)
            .contains("InnoSetup extraction requires 'innounp'"),
        "expected actionable innounp error, got: {}",
        String::from_utf8_lossy(&inno_out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_security_hardening_and_range_fallback() {
    let env = MockScoopEnv::new();

    let (ok_zip, ok_hash) = build_zip(&[("a.sh", b"#!/bin/sh\necho ok\n", 0o755)]);
    let mut files = HashMap::new();
    files.insert("/ok.zip".to_string(), ok_zip.clone());
    let server = MockHttpServer::start(files).await;

    // 1. Unsafe version traversal (`../../escape`) must be rejected
    env.write_manifest(
        "main",
        "bad-ver",
        &format!(
            r#"{{"version":"../../escape","url":"{}","hash":"sha256:{ok_hash}"}}"#,
            server.url("/ok.zip")
        ),
    );
    let out = env.run_hk(&["install", "bad-ver"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unsafe version"),
        "expected unsafe version rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!env.root.join("apps/bad-ver").exists());

    // 2. Reserved version name (`current`) must be rejected
    env.write_manifest(
        "main",
        "cur-ver",
        &format!(
            r#"{{"version":"current","url":"{}","hash":"sha256:{ok_hash}"}}"#,
            server.url("/ok.zip")
        ),
    );
    let out = env.run_hk(&["install", "cur-ver"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("reserved directory name"),
        "expected reserved version rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Unsafe shim alias traversal (`../../evil`) must be rejected
    env.write_manifest(
        "main",
        "bad-shim",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{ok_hash}","bin":[["a.sh","../../evil"]]}}"#,
            server.url("/ok.zip")
        ),
    );
    let out = env.run_hk(&["install", "bad-shim"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unsafe shim alias"),
        "expected unsafe shim alias rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Non-matching extract_dir must fail explicitly instead of silently installing empty dir
    env.write_manifest(
        "main",
        "bad-edir",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{ok_hash}","extract_dir":"nonexistent"}}"#,
            server.url("/ok.zip")
        ),
    );
    let out = env.run_hk(&["install", "bad-edir"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("extract_dir 'nonexistent' not found in archive"),
        "expected extract_dir mismatch error, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 5. Server advertising Accept-Ranges on HEAD but ignoring Range (200 OK) on GET
    //    must cleanly fall back to single-stream download and pass hash verification
    let payload = vec![b'Z'; 48 * 1024];
    let (tgz_bytes, tgz_hash) = build_tar_gz(&[("payload.bin", &payload, 0o644)]);
    let mut nr_files = HashMap::new();
    nr_files.insert("/norange.tar.gz".to_string(), tgz_bytes);
    let nr_server = MockHttpServer::start_ignoring_range(nr_files).await;

    env.write_manifest(
        "main",
        "fallback-pkg",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{tgz_hash}"}}"#,
            nr_server.url("/norange.tar.gz")
        ),
    );
    let out = env.run_hk_with_env(
        &["install", "fallback-pkg", "--chunks", "4"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(
        out.status.success(),
        "Range 200 OK fallback install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(nr_server.range_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        fs::read(env.root.join("apps/fallback-pkg/current/payload.bin")).unwrap(),
        payload
    );

    // 6. Local `file://` URL with percent-encoded space in filename
    let local_zip = env.temp.path().join("my pkg.zip");
    fs::write(&local_zip, &ok_zip).unwrap();
    let file_url = url::Url::from_file_path(&local_zip).unwrap().to_string();
    assert!(
        file_url.contains("my%20pkg.zip"),
        "expected percent-encoded file URL, got: {file_url}"
    );
    env.write_manifest(
        "main",
        "local-pkg",
        &format!(r#"{{"version":"1.0.0","url":"{file_url}","hash":"sha256:{ok_hash}"}}"#),
    );
    let out = env.run_hk(&["install", "local-pkg"]);
    assert!(
        out.status.success(),
        "local file:// install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.root.join("apps/local-pkg/current/a.sh").is_file());

    // 7. Unsafe relative shortcut target traversal (`../../evil.exe`) must be rejected
    env.write_manifest(
        "main",
        "bad-shortcut",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{ok_hash}","shortcuts":[["../../evil.exe","Evil"]]}}"#,
            server.url("/ok.zip")
        ),
    );
    let out = env.run_hk(&["install", "bad-shortcut"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unsafe shortcut target"),
        "expected unsafe shortcut target rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 8. `hk bucket add` must reject repo URLs starting with `-` (git clone flag injection)
    let out = env.run_hk(&["bucket", "add", "evilb", "--", "--upload-pack=id"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid git repository URL"),
        "expected git URL flag rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_streaming_tar_xz_cleanup_and_cache_commands() {
    let env = MockScoopEnv::new();

    // 1. Streaming `.tar.xz` extraction (zero temp `.xz_tmp.*.tar` file on disk)
    let payload_v1 = vec![b'X'; 96 * 1024];
    let (txz_v1, hash_v1) = common::build_tar_xz(&[
        ("pkg-1.0/bin/app.sh", b"#!/bin/sh\necho xz-v1\n", 0o755),
        ("pkg-1.0/data/state.txt", b"v1-default", 0o644),
        ("pkg-1.0/big.bin", &payload_v1, 0o644),
    ]);
    let (txz_v2, hash_v2) = common::build_tar_xz(&[
        ("pkg-2.0/bin/app.sh", b"#!/bin/sh\necho xz-v2\n", 0o755),
        ("pkg-2.0/data/state.txt", b"v2-default", 0o644),
    ]);

    let mut files = HashMap::new();
    files.insert("/pkg-1.0.tar.xz".to_string(), txz_v1);
    files.insert("/pkg-2.0.tar.xz".to_string(), txz_v2);
    let server = MockHttpServer::start(files).await;

    let m_v1 = format!(
        r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{hash_v1}","extract_dir":"pkg-1.0","bin":"bin/app.sh","persist":"data"}}"#,
        server.url("/pkg-1.0.tar.xz")
    );
    let m_v2 = format!(
        r#"{{"version":"2.0.0","url":"{}","hash":"sha256:{hash_v2}","extract_dir":"pkg-2.0","bin":"bin/app.sh","persist":"data"}}"#,
        server.url("/pkg-2.0.tar.xz")
    );
    env.write_manifest("main", "xzpkg", &m_v1);

    let out = env.run_hk(&["install", "xzpkg"]);
    assert!(
        out.status.success(),
        "tar.xz install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(env.root.join("apps/xzpkg/current/big.bin")).unwrap(),
        payload_v1
    );
    // Customize persisted state
    fs::write(
        env.root.join("apps/xzpkg/current/data/state.txt"),
        "keep-me-safe",
    )
    .unwrap();

    // Upgrade to 2.0.0 (leaves 1.0.0 behind until `hk cleanup`)
    env.write_manifest("main", "xzpkg", &m_v2);
    let out = env.run_hk(&["update", "xzpkg", "--no-buckets"]);
    assert!(
        out.status.success(),
        "tar.xz update failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.root.join("apps/xzpkg/1.0.0").is_dir());
    assert!(env.root.join("apps/xzpkg/2.0.0").is_dir());

    // 2. `hk cache show --json` reports both cached tar.xz archives
    let cache_show = env.run_hk(&["cache", "show", "--json"]);
    assert!(cache_show.status.success());
    let cache_json: serde_json::Value = serde_json::from_slice(&cache_show.stdout).unwrap();
    assert_eq!(cache_json["total_files"], 2);
    assert!(cache_json["total_bytes"].as_u64().unwrap() > 0);

    // 3. `hk cleanup *` removes old 1.0.0 dir while preserving 2.0.0, current, and persist data!
    let cleanup = env.run_hk(&["cleanup", "*"]);
    assert!(
        cleanup.status.success(),
        "cleanup failed: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );
    assert!(!env.root.join("apps/xzpkg/1.0.0").exists());
    assert!(env.root.join("apps/xzpkg/2.0.0").is_dir());
    assert_eq!(
        fs::read_to_string(env.root.join("apps/xzpkg/current/data/state.txt")).unwrap(),
        "keep-me-safe"
    );

    // 4. `hk cleanup <app> -k` MUST still clean `<app>`'s cache even when no old versions remain!
    //    First drop a non-Scoop user file into cache/ to verify it is never listed or deleted.
    let user_note = env.cache.join("my-notes.txt");
    fs::write(&user_note, "do not delete me").unwrap();

    // Verify `hk cache show` ignores non-Scoop files and rejects traversal specs
    let show_with_note = env.run_hk(&["cache", "show", "--json"]);
    assert!(show_with_note.status.success());
    let show_json: serde_json::Value = serde_json::from_slice(&show_with_note.stdout).unwrap();
    assert_eq!(show_json["total_files"], 2);
    let bad_show = env.run_hk(&["cache", "show", "../../etc"]);
    assert!(!bad_show.status.success());
    let bad_rm = env.run_hk(&["cache", "rm", "../../etc"]);
    assert!(!bad_rm.status.success());

    // Hold exclusive AppLock for `xzpkg` and verify `hk cache rm xzpkg` skips it safely
    let locks_dir = env.cache.join(".locks");
    fs::create_dir_all(&locks_dir).unwrap();
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(locks_dir.join("xzpkg.lock"))
        .unwrap();
    lock_file.try_lock().unwrap();
    let locked_rm = env.run_hk(&["cache", "rm", "xzpkg"]);
    assert!(locked_rm.status.success());
    assert!(
        String::from_utf8_lossy(&locked_rm.stderr).contains("Skipping cached files for locked app"),
        "expected lock warning on cache rm, got: {}",
        String::from_utf8_lossy(&locked_rm.stderr)
    );
    let still_two: serde_json::Value =
        serde_json::from_slice(&env.run_hk(&["cache", "show", "--json"]).stdout).unwrap();
    assert_eq!(still_two["total_files"], 2);
    drop(lock_file);

    // Now run `hk cleanup xzpkg -k` with 0 old versions left -> must still delete xzpkg's 2 cache files
    let _ = env.run_hk(&["search", "xzpkg"]); // ensure index exists in cache/
    assert!(env.cache.join(".hayaku-index.bin").is_file());
    let cleanup_k = env.run_hk(&["cleanup", "xzpkg", "-k"]);
    assert!(
        cleanup_k.status.success(),
        "cleanup -k failed: {}",
        String::from_utf8_lossy(&cleanup_k.stderr)
    );
    assert!(env.cache.join(".hayaku-index.bin").is_file());
    assert!(user_note.is_file(), "non-Scoop user file must be preserved");
    let after_show = env.run_hk(&["cache", "show", "--json"]);
    let after_json: serde_json::Value = serde_json::from_slice(&after_show.stdout).unwrap();
    assert_eq!(after_json["total_files"], 0);

    // 5. `hk cache rm *` must also preserve non-Scoop files and `.hayaku-index.bin`
    let cache_rm_all = env.run_hk(&["cache", "rm", "*"]);
    assert!(cache_rm_all.status.success());
    assert!(env.cache.join(".hayaku-index.bin").is_file());
    assert!(user_note.is_file());

    // 6. Safety: if `current` is broken / cannot be verified, `hk cleanup` must NOT delete version dirs
    let broken_app = env.root.join("apps/brokenapp");
    fs::create_dir_all(broken_app.join("1.0.0")).unwrap();
    fs::write(broken_app.join("1.0.0/keep.txt"), "precious").unwrap();
    // Create a non-link empty `current` directory with no manifest -> version becomes "unknown"
    fs::create_dir_all(broken_app.join("current")).unwrap();
    let cleanup_broken = env.run_hk(&["cleanup", "*"]);
    assert!(cleanup_broken.status.success());
    assert!(
        broken_app.join("1.0.0/keep.txt").is_file(),
        "cleanup must never delete version dir when active version cannot be verified"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_hold_unhold_reset_which_prefix_and_verbose() {
    let env = MockScoopEnv::new();

    let (zip_v1, hash_v1) = build_zip(&[
        ("bin/tool.sh", b"#!/bin/sh\necho tool-v1\n", 0o755),
        ("bin/only_v1.sh", b"#!/bin/sh\necho only-v1\n", 0o755),
        ("data/state.txt", b"v1-default", 0o644),
    ]);
    let (zip_v2, hash_v2) = build_zip(&[
        ("bin/tool.sh", b"#!/bin/sh\necho tool-v2\n", 0o755),
        ("bin/only_v2.sh", b"#!/bin/sh\necho only-v2\n", 0o755),
        ("data/state.txt", b"v2-default", 0o644),
    ]);

    let mut files = HashMap::new();
    files.insert("/tool-1.0.0.zip".to_string(), zip_v1);
    files.insert("/tool-2.0.0.zip".to_string(), zip_v2);
    let server = MockHttpServer::start(files).await;

    let m_v1 = format!(
        r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "sha256:{hash_v1}",
  "bin": ["bin/tool.sh", "bin/only_v1.sh"],
  "env_set": {{ "TOOL_VER": "1", "V1_ONLY": "yes" }},
  "persist": "data"
}}"#,
        url = server.url("/tool-1.0.0.zip")
    );
    let m_v2 = format!(
        r#"{{
  "version": "2.0.0",
  "url": "{url}",
  "hash": "sha256:{hash_v2}",
  "bin": ["bin/tool.sh", "bin/only_v2.sh"],
  "env_set": {{ "TOOL_VER": "2", "V2_ONLY": "yes" }},
  "persist": "data"
}}"#,
        url = server.url("/tool-2.0.0.zip")
    );
    env.write_manifest("main", "mytool", &m_v1);

    // 1. Install v1 with global `-v` verbose mode
    let out = env.run_hk(&["-v", "install", "mytool"]);
    assert!(
        out.status.success(),
        "install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[verbose] scoop_root="), "got: {stderr}");
    assert!(stderr.contains("[verbose] downloading "), "got: {stderr}");
    assert!(stderr.contains("[verbose] extract "), "got: {stderr}");

    // Verify `hk info mytool -v` still works with global `-v` flag
    let info_v = env.run_hk(&["info", "mytool", "-v"]);
    assert!(info_v.status.success());
    assert!(String::from_utf8_lossy(&info_v.stdout).contains("URL[0]"));

    // 2. `hk prefix` & `hk which`
    let pref = env.run_hk(&["prefix", "mytool"]);
    assert!(pref.status.success());
    assert_eq!(
        String::from_utf8_lossy(&pref.stdout).trim(),
        env.root.join("apps/mytool/current").display().to_string()
    );
    assert!(!env.run_hk(&["prefix", "nonexistent"]).status.success());
    assert!(!env.run_hk(&["prefix", "../../etc"]).status.success());

    let which = env.run_hk(&["which", "tool"]);
    assert!(which.status.success());
    assert_eq!(
        String::from_utf8_lossy(&which.stdout).trim(),
        env.root
            .join("apps/mytool/current/bin/tool.sh")
            .display()
            .to_string()
    );
    assert!(
        !env.run_hk(&["which", "definitely_not_a_real_cmd_xyz"])
            .status
            .success()
    );

    // Write user persisted data
    fs::write(
        env.root.join("apps/mytool/current/data/state.txt"),
        "keep-me",
    )
    .unwrap();

    // 3. `hk hold` blocks update and preserves custom fields in `install.json`
    let hold_out = env.run_hk(&["hold", "mytool"]);
    assert!(hold_out.status.success());
    // Idempotent second hold
    let hold_again = env.run_hk(&["hold", "mytool"]);
    assert!(hold_again.status.success());
    assert!(String::from_utf8_lossy(&hold_again.stdout).contains("already held"));

    env.write_manifest("main", "mytool", &m_v2);
    let upd_held = env.run_hk(&["update", "mytool", "--no-buckets"]);
    assert!(upd_held.status.success());
    assert!(String::from_utf8_lossy(&upd_held.stdout).contains("Skipping held package"));
    assert!(!env.root.join("apps/mytool/2.0.0").exists());

    // 4. `hk unhold` re-enables update -> installs 2.0.0 alongside 1.0.0
    let unhold_out = env.run_hk(&["unhold", "mytool"]);
    assert!(unhold_out.status.success());
    let upd = env.run_hk(&["update", "mytool", "--no-buckets"]);
    assert!(
        upd.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    assert!(env.root.join("apps/mytool/1.0.0").is_dir());
    assert!(env.root.join("apps/mytool/2.0.0").is_dir());
    assert!(env.root.join("shims/only_v2").is_file());
    assert!(!env.root.join("shims/only_v1").exists());

    // 5. `hk reset` validation: nonexistent or traversal version must fail WITHOUT breaking active v2
    assert!(!env.run_hk(&["reset", "mytool@9.9.9"]).status.success());
    assert!(!env.run_hk(&["reset", "mytool@../escape"]).status.success());
    assert!(!env.run_hk(&["reset", "mytool@current"]).status.success());
    let out_v2 = Command::new(env.root.join("shims/tool")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out_v2.stdout).trim(), "tool-v2");

    // 6. `hk reset mytool@1.0.0` switches back cleanly, swaps shims & env, and preserves persist data!
    let reset_v1 = env.run_hk(&["reset", "mytool@1.0.0"]);
    assert!(
        reset_v1.status.success(),
        "reset to 1.0.0 failed: {}",
        String::from_utf8_lossy(&reset_v1.stderr)
    );
    let out_v1 = Command::new(env.root.join("shims/tool")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out_v1.stdout).trim(), "tool-v1");
    assert!(env.root.join("shims/only_v1").is_file());
    assert!(!env.root.join("shims/only_v2").exists());
    assert_eq!(
        fs::read_to_string(env.root.join("apps/mytool/current/data/state.txt")).unwrap(),
        "keep-me"
    );
    let sim_env: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.root.join(".sim_env.json")).unwrap()).unwrap();
    assert_eq!(sim_env["vars"]["TOOL_VER"], "1");
    assert_eq!(sim_env["vars"]["V1_ONLY"], "yes");
    assert!(sim_env["vars"].get("V2_ONLY").is_none());

    // 7. `hk reset mytool` repairs a missing/broken `current` link (restoring latest installed dir 2.0.0)
    fs::remove_file(env.root.join("apps/mytool/current")).unwrap();
    assert!(!env.run_hk(&["prefix", "mytool"]).status.success());
    let repair = env.run_hk(&["reset", "mytool"]);
    assert!(
        repair.status.success(),
        "repair reset failed: {}",
        String::from_utf8_lossy(&repair.stderr)
    );
    let repaired_out = Command::new(env.root.join("shims/tool")).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&repaired_out.stdout).trim(),
        "tool-v2"
    );
    assert_eq!(
        fs::read_to_string(env.root.join("apps/mytool/current/data/state.txt")).unwrap(),
        "keep-me"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_multi_hop_redirect_head_405_range_probe_and_user_agent() {
    let env = MockScoopEnv::new();

    let payload = vec![b'M'; 64 * 1024];
    let (zip_bytes, zip_hash) = build_zip(&[("payload.bin", &payload, 0o644)]);

    let mut files = HashMap::new();
    files.insert("/cdn/final.zip".to_string(), zip_bytes);

    let mut redirects = HashMap::new();
    redirects.insert("/hop1.zip".to_string(), "/hop2.zip".to_string());
    redirects.insert("/hop2.zip".to_string(), "/hop3.zip".to_string());
    redirects.insert("/hop3.zip".to_string(), "/cdn/final.zip".to_string());

    let server = MockHttpServer::start_with_redirects_and_no_head(files, redirects).await;

    env.write_manifest(
        "main",
        "mirror-pkg",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{zip_hash}"}}"#,
            server.url("/hop1.zip")
        ),
    );

    let out = env.run_hk_with_env(
        &["install", "mirror-pkg", "--chunks", "4"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(
        out.status.success(),
        "multi-hop redirect + HEAD 405 install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Verify Scoop-compatible User-Agent was sent
    let uas = server.last_user_agents.lock().unwrap().clone();
    assert!(
        !uas.is_empty() && uas.iter().all(|u| u.starts_with("Scoop/1.0")),
        "expected Scoop/1.0 User-Agent on all requests, got: {uas:?}"
    );

    // Verify Range: bytes=0-0 probe + 4 parallel slices ran (5 total range requests)
    // AND redirect chain was only traversed during probing (3 hops for HEAD + 3 hops for GET 0-0 = 6),
    // NOT repeated for every parallel slice (would be 6 + 4*3 = 18)!
    assert_eq!(server.range_count.load(Ordering::SeqCst), 5);
    assert_eq!(server.redirect_hits.load(Ordering::SeqCst), 6);
    assert_eq!(
        fs::read(env.root.join("apps/mirror-pkg/current/payload.bin")).unwrap(),
        payload
    );

    // Verify HAYAKU_USER_AGENT override works
    let out_ua = env.run_hk_with_env(
        &[
            "install",
            "--force",
            "--no-cache",
            "mirror-pkg",
            "--chunks",
            "1",
        ],
        &[("HAYAKU_USER_AGENT", "CustomMirrorAgent/2.0")],
    );
    assert!(out_ua.status.success());
    assert!(
        server
            .last_user_agents
            .lock()
            .unwrap()
            .iter()
            .any(|u| u == "CustomMirrorAgent/2.0"),
        "expected HAYAKU_USER_AGENT override to be sent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_hdd_mode_opt_in_and_preallocation() {
    let env = MockScoopEnv::new();

    // Build a >64 KiB file inside zip so extract pre-allocation path (>=64 KiB) is exercised too
    let big_payload = vec![b'H'; 96 * 1024];
    let (zip_bytes, zip_hash) = build_zip(&[("data.bin", &big_payload, 0o644)]);

    let mut files = HashMap::new();
    files.insert("/hdd-pkg.zip".to_string(), zip_bytes);
    let server = MockHttpServer::start(files).await;

    env.write_manifest(
        "main",
        "hddpkg",
        &format!(
            r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{zip_hash}"}}"#,
            server.url("/hdd-pkg.zip")
        ),
    );

    // 1. Default (SSD mode): `hdd_mode=false`, `chunks=4`, uses parallel Range when above threshold
    let out_ssd = env.run_hk_with_env(
        &["-v", "install", "hddpkg"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(
        out_ssd.status.success(),
        "SSD install failed: {}",
        String::from_utf8_lossy(&out_ssd.stderr)
    );
    let ssd_stderr = String::from_utf8_lossy(&out_ssd.stderr);
    assert!(
        ssd_stderr.contains("dl_concurrency=4 io_concurrency=2 chunks=4 hdd_mode=false"),
        "unexpected SSD pipeline log: {ssd_stderr}"
    );
    assert!(server.range_count.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        fs::read(env.root.join("apps/hddpkg/current/data.bin")).unwrap(),
        big_payload
    );

    // 2. Opt-in `--hdd` flag: forces `chunks=1` (0 additional range requests), `dl_concurrency=2`, `io_concurrency=1`
    let before_range = server.range_count.load(Ordering::SeqCst);
    let out_hdd = env.run_hk_with_env(
        &["-v", "--hdd", "install", "--force", "--no-cache", "hddpkg"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(
        out_hdd.status.success(),
        "HDD install failed: {}",
        String::from_utf8_lossy(&out_hdd.stderr)
    );
    let hdd_stderr = String::from_utf8_lossy(&out_hdd.stderr);
    assert!(
        hdd_stderr.contains("dl_concurrency=2 io_concurrency=1 chunks=1 hdd_mode=true"),
        "unexpected HDD pipeline log: {hdd_stderr}"
    );
    assert_eq!(
        server.range_count.load(Ordering::SeqCst),
        before_range,
        "HDD mode must use single-stream sequential download (no Range slices)"
    );
    assert_eq!(
        fs::read(env.root.join("apps/hddpkg/current/data.bin")).unwrap(),
        big_payload
    );

    // 3. Persistent `config.json` `"hdd_mode": true`, plus `HAYAKU_HDD_MODE=0` single-run override
    fs::write(&env.config_file, r#"{"hdd_mode": true}"#).unwrap();
    let out_cfg = env.run_hk_with_env(
        &["-v", "install", "--force", "--no-cache", "hddpkg"],
        &[("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(out_cfg.status.success());
    assert!(
        String::from_utf8_lossy(&out_cfg.stderr)
            .contains("dl_concurrency=2 io_concurrency=1 chunks=1 hdd_mode=true")
    );
    assert_eq!(server.range_count.load(Ordering::SeqCst), before_range);

    let out_override = env.run_hk_with_env(
        &["-v", "install", "--force", "--no-cache", "hddpkg"],
        &[("HAYAKU_HDD_MODE", "0"), ("HAYAKU_RANGE_THRESHOLD", "100")],
    );
    assert!(out_override.status.success());
    assert!(
        String::from_utf8_lossy(&out_override.stderr)
            .contains("dl_concurrency=4 io_concurrency=2 chunks=4 hdd_mode=false")
    );
    assert!(server.range_count.load(Ordering::SeqCst) > before_range);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_gz_fname_tree_sitter_and_missing_shim_warning() {
    let env = MockScoopEnv::new();

    // Mirrors Scoop's `tree-sitter.json`: URL is `tree-sitter-windows-x64.gz` while the
    // RFC 1952 GZIP `FNAME` header stores `tree-sitter.sh` and `bin` points to `tree-sitter.sh`.
    let (gz_bytes, gz_hash) =
        common::build_gz_with_fname(b"#!/bin/sh\necho tree-sitter-0.27.3\n", "tree-sitter.sh");
    let (zip_bytes, zip_hash) = build_zip(&[("actual.sh", b"#!/bin/sh\necho ok\n", 0o755)]);

    let mut files = HashMap::new();
    files.insert("/tree-sitter-windows-x64.gz".to_string(), gz_bytes);
    files.insert("/missing-bin.zip".to_string(), zip_bytes);
    let server = MockHttpServer::start(files).await;

    env.write_manifest(
        "main",
        "tree-sitter",
        &format!(
            r#"{{
  "version": "0.27.3",
  "url": "{url}",
  "hash": "{gz_hash}",
  "bin": "tree-sitter.sh"
}}"#,
            url = server.url("/tree-sitter-windows-x64.gz")
        ),
    );
    env.write_manifest(
        "main",
        "badbin",
        &format!(
            r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "sha256:{zip_hash}",
  "bin": "does-not-exist.sh"
}}"#,
            url = server.url("/missing-bin.zip")
        ),
    );

    // 1. Install `tree-sitter`: extracts to `tree-sitter.sh` (via GZIP FNAME), NOT `tree-sitter-windows-x64`
    let out = env.run_hk(&["install", "tree-sitter"]);
    assert!(
        out.status.success(),
        "tree-sitter install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        env.root
            .join("apps/tree-sitter/current/tree-sitter.sh")
            .is_file(),
        "expected GZIP FNAME output tree-sitter.sh"
    );
    assert!(
        !env.root
            .join("apps/tree-sitter/current/tree-sitter-windows-x64")
            .exists(),
        "must not write stripped archive name when GZIP FNAME is present"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("does not exist"),
        "unexpected missing-shim warning: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let shim_out = Command::new(env.root.join("shims/tree-sitter"))
        .output()
        .unwrap();
    assert!(shim_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&shim_out.stdout).trim(),
        "tree-sitter-0.27.3"
    );

    // 2. Install `badbin`: missing relative `bin` target emits explicit WARN on stderr
    let warn_out = env.run_hk(&["install", "badbin"]);
    assert!(warn_out.status.success());
    let warn_stderr = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        warn_stderr.contains("shim target 'does-not-exist.sh' for 'badbin' does not exist"),
        "expected missing-shim warning on stderr, got: {warn_stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dag_update_both_dependent_and_dependency_and_security_boundaries() {
    let env = MockScoopEnv::new();

    let (zeta_v1, zeta_v1_hash) = build_zip(&[("zeta.sh", b"#!/bin/sh\necho zeta-v1\n", 0o755)]);
    let (zeta_v2, zeta_v2_hash) = build_zip(&[("zeta.sh", b"#!/bin/sh\necho zeta-v2\n", 0o755)]);
    let (alpha_v1, alpha_v1_hash) =
        build_zip(&[("alpha.sh", b"#!/bin/sh\necho alpha-v1\n", 0o755)]);
    let (alpha_v2, alpha_v2_hash) =
        build_zip(&[("alpha.sh", b"#!/bin/sh\necho alpha-v2\n", 0o755)]);

    let mut files = HashMap::new();
    files.insert("/zeta-1.zip".to_string(), zeta_v1);
    files.insert("/zeta-2.zip".to_string(), zeta_v2);
    files.insert("/alpha-1.zip".to_string(), alpha_v1);
    files.insert("/alpha-2.zip".to_string(), alpha_v2);
    let server = MockHttpServer::start(files).await;

    // `alpha` sorts alphabetically BEFORE `zeta`, and `alpha` depends on `zeta`.
    // Previously `hk update *` visited `alpha` first, recursed into `zeta` with `is_explicit=false`,
    // marked `zeta` visited & skipped (because `zeta` was already installed), and later dropped `zeta`!
    env.write_manifest(
        "main",
        "zeta",
        &format!(
            r#"{{
  "version": "1.0.0",
  "url": "{url}",
  "hash": "sha256:{zeta_v1_hash}",
  "bin": [["zeta.sh", "zeta"]]
}}"#,
            url = server.url("/zeta-1.zip")
        ),
    );
    env.write_manifest(
        "main",
        "alpha",
        &format!(
            r#"{{
  "version": "1.0.0",
  "depends": ["zeta"],
  "url": "{url}",
  "hash": "sha256:{alpha_v1_hash}",
  "bin": [["alpha.sh", "alpha"]]
}}"#,
            url = server.url("/alpha-1.zip")
        ),
    );

    let out = env.run_hk(&["install", "alpha"]);
    assert!(
        out.status.success(),
        "initial install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(env.root.join("apps/zeta/1.0.0").is_dir());
    assert!(env.root.join("apps/alpha/1.0.0").is_dir());

    // Bump BOTH manifests to 2.0.0
    env.write_manifest(
        "main",
        "zeta",
        &format!(
            r#"{{
  "version": "2.0.0",
  "url": "{url}",
  "hash": "sha256:{zeta_v2_hash}",
  "bin": [["zeta.sh", "zeta"]]
}}"#,
            url = server.url("/zeta-2.zip")
        ),
    );
    env.write_manifest(
        "main",
        "alpha",
        &format!(
            r#"{{
  "version": "2.0.0",
  "depends": ["zeta"],
  "url": "{url}",
  "hash": "sha256:{alpha_v2_hash}",
  "bin": [["alpha.sh", "alpha"]]
}}"#,
            url = server.url("/alpha-2.zip")
        ),
    );

    // 1. `hk update * --no-buckets` MUST upgrade BOTH `zeta` AND `alpha` to 2.0.0
    let upd = env.run_hk(&["update", "*", "--no-buckets"]);
    assert!(
        upd.status.success(),
        "update * failed: stdout={} stderr={}",
        String::from_utf8_lossy(&upd.stdout),
        String::from_utf8_lossy(&upd.stderr)
    );
    assert!(
        env.root.join("apps/zeta/2.0.0").is_dir(),
        "P0 regression: dependency 'zeta' was silently skipped during `hk update *`!"
    );
    assert!(env.root.join("apps/alpha/2.0.0").is_dir());
    let zeta_out = Command::new(env.root.join("shims/zeta")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&zeta_out.stdout).trim(), "zeta-v2");
    let alpha_out = Command::new(env.root.join("shims/alpha")).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&alpha_out.stdout).trim(),
        "alpha-v2"
    );

    // 2. Security boundary: `hk bucket add` rejects `ext::` / `fd::` git remote helper URLs
    let bad_bucket = env.run_hk(&["bucket", "add", "evil", "ext::sh -c id"]);
    assert!(
        !bad_bucket.status.success(),
        "expected bucket add ext:: to be rejected"
    );
    assert!(
        String::from_utf8_lossy(&bad_bucket.stderr).contains("invalid git repository URL"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad_bucket.stderr)
    );

    // 3. Security boundary: `HAYAKU_MAX_EXTRACT_BYTES` enforces decompression bomb limit
    let bomb_out = env.run_hk_with_env(
        &["update", "zeta", "--force", "--no-buckets"],
        &[("HAYAKU_MAX_EXTRACT_BYTES", "8")],
    );
    assert!(
        !bomb_out.status.success(),
        "expected extraction to fail when HAYAKU_MAX_EXTRACT_BYTES=8"
    );
    assert!(
        String::from_utf8_lossy(&bomb_out.stderr)
            .contains("decompressed output exceeds safety limit"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bomb_out.stderr)
    );

    // 4. Logic closure: `hk update` exits non-zero when a git bucket fails to pull
    let remote = env.create_git_remote_bucket("broken", &[("dummy", r#"{"version":"1.0"}"#)]);
    let add_ok = env.run_hk(&["bucket", "add", "broken", remote.to_str().unwrap()]);
    assert!(add_ok.status.success());
    fs::remove_dir_all(&remote).unwrap();
    let fail_upd = env.run_hk(&["update"]);
    assert!(
        !fail_upd.status.success(),
        "expected `hk update` to exit non-zero when bucket pull fails"
    );
    assert!(
        String::from_utf8_lossy(&fail_upd.stderr).contains("broken"),
        "expected failed bucket name in stderr, got: {}",
        String::from_utf8_lossy(&fail_upd.stderr)
    );
}
