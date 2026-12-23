#![cfg(windows)]

mod common;

use common::{MockHttpServer, MockScoopEnv, build_zip};
use hayaku::core::fs_ops::atomic_remove_dir_parallel;
use hayaku::platform::{self, EnvBatch, ScriptContext};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ};

/// Verify real Windows NTFS junctions never traverse into persist targets during deletion,
/// and handle read-only attributes cleanly without `os error 183` or `ACCESS_DENIED`.
#[test]
fn test_windows_ntfs_junction_and_persist_safety() {
    let tmp = TempDir::new().unwrap();
    let app_dir = tmp.path().join("apps").join("demo");
    let v1 = app_dir.join("1.0.0");
    let v2 = app_dir.join("2.0.0");
    let persist_data = tmp.path().join("persist").join("demo").join("data");

    fs::create_dir_all(&v1).unwrap();
    fs::create_dir_all(&v2).unwrap();
    fs::create_dir_all(&persist_data).unwrap();
    let secret = persist_data.join("state.txt");
    fs::write(&secret, "precious-user-data").unwrap();

    // Create junction inside v1 pointing to persist/demo/data
    let v1_data = v1.join("data");
    platform::create_dir_link(&v1_data, &persist_data).unwrap();
    assert!(platform::is_link(&v1_data));
    assert_eq!(
        fs::read_to_string(v1_data.join("state.txt")).unwrap(),
        "precious-user-data"
    );

    // Verify `current` junction creation and replacement (re-creating over existing link must not hit os error 183)
    let current = app_dir.join("current");
    platform::create_dir_link(&current, &v1).unwrap();
    assert!(platform::is_link(&current));
    let resolved = platform::read_link_target(&current).unwrap();
    assert_eq!(resolved.file_name().and_then(|s| s.to_str()), Some("1.0.0"));

    // Re-point `current` -> `2.0.0` in-place
    platform::create_dir_link(&current, &v2).unwrap();
    let resolved2 = platform::read_link_target(&current).unwrap();
    assert_eq!(
        resolved2.file_name().and_then(|s| s.to_str()),
        Some("2.0.0")
    );

    // Deleting v1 (which still contains the junction to persist/demo/data) MUST NOT touch persist/demo/data!
    atomic_remove_dir_parallel(&v1).unwrap();
    assert!(!v1.exists());
    assert_eq!(fs::read_to_string(&secret).unwrap(), "precious-user-data");

    // Persisted file link (symlink or NTFS hardlink fallback) must preserve target when unlinked
    let persist_cfg = tmp.path().join("persist").join("demo").join("config.ini");
    fs::write(&persist_cfg, "theme=dark").unwrap();
    let v2_cfg = v2.join("config.ini");
    platform::create_file_link(&v2_cfg, &persist_cfg).unwrap();
    assert_eq!(fs::read_to_string(&v2_cfg).unwrap(), "theme=dark");
    platform::remove_link(&v2_cfg).unwrap();
    assert!(!v2_cfg.exists());
    assert_eq!(fs::read_to_string(&persist_cfg).unwrap(), "theme=dark");
}

/// Verify Windows PowerShell script runner injects UTF-8 BOM (preserving CJK strings in PS 5.1)
/// and Scoop built-in helpers (`shimdir`, `versiondir`, `fname`, `$dir`, `$persist_dir`).
#[tokio::test]
async fn test_windows_powershell_bom_cjk_and_scoop_helpers() {
    let tmp = TempDir::new().unwrap();
    let work_dir = tmp.path().join("中文目录_test");
    let persist_dir = tmp.path().join("persist").join("demo");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&persist_dir).unwrap();

    let out_file = work_dir.join("probe.txt");
    let ctx = ScriptContext {
        app: "demo".to_string(),
        version: "1.2.3".to_string(),
        bucket: Some("main".to_string()),
        architecture: "64bit".to_string(),
        cmd: "install".to_string(),
        global: false,
        dir: work_dir.clone(),
        original_dir: work_dir.clone(),
        persist_dir: persist_dir.clone(),
        scoop_dir: tmp.path().to_path_buf(),
        global_dir: tmp.path().join("global"),
        buckets_dir: tmp.path().join("buckets"),
        cache_dir: tmp.path().join("cache"),
        cfg_path: tmp.path().join("config.json"),
        manifest_path: None,
        fname: Some("demo-1.2.3.zip".to_string()),
        extra_env: vec![("HAYAKU_PROBE_ENV".to_string(), "ok-42".to_string())],
        extra_paths: vec![],
    };

    let script = format!(
        r#"$s = shimdir $false
$v = versiondir 'demo' '1.2.3' $false
$f = fname 'https://example.com/a/b/tool.zip#/dl.zip'
$line = "$app|$version|$($env:HAYAKU_PROBE_ENV)|$s|$v|$f|中文测试"
[System.IO.File]::WriteAllText('{}', $line, [System.Text.UTF8Encoding]::new($false))"#,
        out_file.display().to_string().replace('\'', "''")
    );

    platform::run_lifecycle_scripts("post_install", &[script], &ctx)
        .await
        .expect("PowerShell lifecycle script should succeed");

    let content = fs::read_to_string(&out_file).unwrap();
    assert!(content.contains("demo|1.2.3|ok-42|"), "got: {content}");
    assert!(
        content.contains("|dl.zip|中文测试"),
        "CJK or fname mismatch: {content}"
    );
}

/// Verify Windows Registry `EnvBatch` preserves `REG_EXPAND_SZ` for `%...%` values and cleans up.
#[test]
fn test_windows_registry_env_preserves_expand_sz() {
    let var_name = format!("HAYAKU_CI_TEST_VAR_{}", std::process::id());
    struct RegCleanup(String);
    impl Drop for RegCleanup {
        fn drop(&mut self) {
            if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
                .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
            {
                let _ = key.delete_value(&self.0);
            }
        }
    }
    let _cleanup = RegCleanup(var_name.clone());

    let tmp = TempDir::new().unwrap();
    let mut batch = EnvBatch::new(tmp.path(), false);
    batch.set_var(&var_name, r"%USERPROFILE%\hayaku_ci_probe");
    let changed = batch.commit_no_broadcast().unwrap();
    assert!(changed);

    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Environment", KEY_READ)
        .unwrap();
    let raw = key.get_raw_value(&var_name).unwrap();
    assert_eq!(
        raw.vtype, REG_EXPAND_SZ,
        "value with %...% must be stored as REG_EXPAND_SZ"
    );

    let mut rm_batch = EnvBatch::new(tmp.path(), false);
    rm_batch.remove_var(&var_name);
    assert!(rm_batch.commit_no_broadcast().unwrap());
    assert!(key.get_raw_value(&var_name).is_err());
}

/// Verify Windows COM Start Menu shortcut creation, subdirectory cleanup, and traversal rejection.
#[test]
fn test_windows_com_shortcut_lifecycle_and_safety() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("demo.exe");
    fs::write(&target, b"stub").unwrap();

    // Traversal must be rejected
    let bad = platform::create_shortcut(
        tmp.path(),
        false,
        r"..\..\evil",
        &target,
        tmp.path(),
        None,
        None,
    );
    assert!(bad.is_err());

    let sc_name = format!(r"HayakuCITest_{}\DemoApp", std::process::id());
    struct ShortcutCleanup(PathBuf, String);
    impl Drop for ShortcutCleanup {
        fn drop(&mut self) {
            let _ = platform::remove_shortcut(&self.0, false, &self.1);
        }
    }
    let _guard = ShortcutCleanup(tmp.path().to_path_buf(), sc_name.clone());

    platform::create_shortcut(
        tmp.path(),
        false,
        &sc_name,
        &target,
        tmp.path(),
        Some("--flag"),
        None,
    )
    .expect("COM IShellLinkW shortcut creation should succeed");

    let appdata = PathBuf::from(std::env::var_os("APPDATA").unwrap());
    let lnk = appdata
        .join(r"Microsoft\Windows\Start Menu\Programs\Scoop Apps")
        .join(format!("{sc_name}.lnk"));
    assert!(lnk.is_file(), "expected .lnk file at {}", lnk.display());
    assert!(fs::metadata(&lnk).unwrap().len() > 0);

    platform::remove_shortcut(tmp.path(), false, &sc_name).unwrap();
    assert!(!lnk.exists());
    assert!(
        !lnk.parent().unwrap().exists(),
        "empty shortcut subdir should be cleaned up"
    );
}

/// Real end-to-end Windows CLI test for `hk.exe`: install -> prefix -> which -> hold -> unhold -> update -> reset -> cleanup -> cache -> uninstall.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_windows_cli_end_to_end_lifecycle() {
    let env = MockScoopEnv::new();

    // Ensure temporary shims directory added to HKCU\Environment\Path is always removed on drop
    struct PathCleanupGuard(PathBuf);
    impl Drop for PathCleanupGuard {
        fn drop(&mut self) {
            let mut batch = EnvBatch::new(&self.0, false);
            batch.remove_path(&self.0.join("shims"));
            let _ = batch.commit_no_broadcast();
        }
    }
    let _path_guard = PathCleanupGuard(env.root.clone());

    let (zip_v1, hash_v1) = build_zip(&[
        (
            "bin/hello.cmd",
            b"@echo off\r\necho hello-win-v1 %*\r\n",
            0o755,
        ),
        ("data/state.txt", b"v1-default", 0o644),
    ]);
    let (zip_v2, hash_v2) = build_zip(&[
        (
            "bin/hello.cmd",
            b"@echo off\r\necho hello-win-v2 %*\r\n",
            0o755,
        ),
        ("data/state.txt", b"v2-default", 0o644),
    ]);

    let mut files = HashMap::new();
    files.insert("/hello-1.0.0.zip".to_string(), zip_v1);
    files.insert("/hello-2.0.0.zip".to_string(), zip_v2);
    let server = MockHttpServer::start(files).await;

    let m1 = format!(
        r#"{{"version":"1.0.0","url":"{}","hash":"sha256:{hash_v1}","bin":"bin/hello.cmd","persist":"data"}}"#,
        server.url("/hello-1.0.0.zip")
    );
    let m2 = format!(
        r#"{{"version":"2.0.0","url":"{}","hash":"sha256:{hash_v2}","bin":"bin/hello.cmd","persist":"data"}}"#,
        server.url("/hello-2.0.0.zip")
    );
    env.write_manifest("main", "winhello", &m1);

    // 1. Install v1 (skip env registry pollution by not setting env_set/env_add_path; shims dir only)
    let out = env.run_hk(&["install", "winhello", "-v"]);
    assert!(
        out.status.success(),
        "install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("[verbose]"));

    // Verify shim execution on real Windows cmd.exe
    let shim_out = Command::new("cmd")
        .args([
            "/C",
            &env.root.join("shims").join("hello.cmd").to_string_lossy(),
            "world",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&shim_out.stdout).trim(),
        "hello-win-v1 world"
    );

    // 2. prefix & which
    let pref = env.run_hk(&["prefix", "winhello"]);
    assert!(pref.status.success());
    assert_eq!(
        PathBuf::from(String::from_utf8_lossy(&pref.stdout).trim()),
        env.root.join("apps").join("winhello").join("current")
    );

    let which = env.run_hk(&["which", "hello"]);
    assert!(which.status.success());
    let which_path = String::from_utf8_lossy(&which.stdout)
        .trim()
        .to_ascii_lowercase();
    assert!(
        which_path.ends_with(r"apps\winhello\current\bin\hello.cmd"),
        "got: {which_path}"
    );

    // 3. hold prevents update, unhold allows update
    fs::write(
        env.root
            .join("apps")
            .join("winhello")
            .join("current")
            .join("data")
            .join("state.txt"),
        "user-kept",
    )
    .unwrap();
    assert!(env.run_hk(&["hold", "winhello"]).status.success());
    env.write_manifest("main", "winhello", &m2);
    let skipped = env.run_hk(&["update", "winhello", "--no-buckets"]);
    assert!(skipped.status.success());
    assert!(String::from_utf8_lossy(&skipped.stdout).contains("Skipping held package"));

    assert!(env.run_hk(&["unhold", "winhello"]).status.success());
    let updated = env.run_hk(&["update", "winhello", "--no-buckets"]);
    assert!(updated.status.success());

    // 4. reset winhello@1.0.0 switches back cleanly while preserving persist data
    let reset_back = env.run_hk(&["reset", "winhello@1.0.0"]);
    assert!(
        reset_back.status.success(),
        "reset failed: {}",
        String::from_utf8_lossy(&reset_back.stderr)
    );
    let shim_v1 = Command::new("cmd")
        .args([
            "/C",
            &env.root.join("shims").join("hello.cmd").to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&shim_v1.stdout).trim(),
        "hello-win-v1"
    );
    assert_eq!(
        fs::read_to_string(
            env.root
                .join("persist")
                .join("winhello")
                .join("data")
                .join("state.txt")
        )
        .unwrap(),
        "user-kept"
    );

    // 5. cleanup & uninstall
    assert!(env.run_hk(&["cleanup", "winhello", "-k"]).status.success());
    assert!(
        !env.root
            .join("apps")
            .join("winhello")
            .join("2.0.0")
            .exists()
    );
    assert!(env.run_hk(&["uninstall", "winhello"]).status.success());
    assert!(!env.root.join("apps").join("winhello").exists());
    assert_eq!(
        fs::read_to_string(
            env.root
                .join("persist")
                .join("winhello")
                .join("data")
                .join("state.txt")
        )
        .unwrap(),
        "user-kept"
    );
}

/// Verify built-in Scoop PowerShell archive/utility helpers (`Expand-ZipArchive`,
/// `strip_ext`, `url_filename`, `-LiteralPath` with `$PLUGINSDIR`, benign missing
/// `Remove-Item`) and the `CommandNotFoundException` post-script failure guard.
#[tokio::test]
async fn test_windows_powershell_archive_helpers_and_command_not_found_guard() {
    let tmp = TempDir::new().unwrap();
    let app_dir = tmp.path().join("app");
    let plugins_dir = app_dir.join("$PLUGINSDIR");
    fs::create_dir_all(&plugins_dir).unwrap();

    let (zip_bytes, _) = build_zip(&[
        ("inner/hello.txt", b"hello-from-nested-zip", 0o644),
        ("other/ignored.txt", b"should-not-be-moved", 0o644),
    ]);
    let nested_zip = plugins_dir.join("app-64.zip");
    fs::write(&nested_zip, &zip_bytes).unwrap();

    let ctx = ScriptContext {
        app: "obsidian-test".into(),
        version: "1.0.0".into(),
        bucket: Some("extras".into()),
        architecture: "64bit".into(),
        cmd: "install".into(),
        fname: Some("Obsidian-1.0.0.exe".into()),
        global: false,
        dir: app_dir.clone(),
        original_dir: app_dir.clone(),
        persist_dir: tmp.path().join("persist"),
        scoop_dir: tmp.path().to_path_buf(),
        global_dir: tmp.path().join("global"),
        buckets_dir: tmp.path().join("buckets"),
        cache_dir: tmp.path().join("cache"),
        cfg_path: tmp.path().join("config.json"),
        manifest_path: None,
        extra_env: Vec::new(),
        extra_paths: Vec::new(),
    };

    // 1. Expand-ZipArchive with `$PLUGINSDIR`, ExtractDir, -Removal, utility helpers,
    //    and benign Remove-Item on a missing optional file (like `$R0`).
    let ok_scripts = vec![
        r#"Expand-ZipArchive "$dir\`$PLUGINSDIR\app-64.zip" "$dir" "inner" -Removal"#.to_string(),
        r#"Set-Content -LiteralPath "$dir\meta.txt" -Value ((strip_ext $fname) + '|' + (url_filename 'https://example.com/a.exe#/dl.7z'))"#.to_string(),
        r#"Remove-Item "$dir\`$PLUGINSDIR", "$dir\`$R0" -Force -Recurse"#.to_string(),
    ];
    platform::run_lifecycle_scripts("pre_install", &ok_scripts, &ctx)
        .await
        .expect("archive helper script should succeed");

    assert_eq!(
        fs::read_to_string(app_dir.join("hello.txt")).unwrap(),
        "hello-from-nested-zip"
    );
    assert!(!app_dir.join("ignored.txt").exists());
    assert!(!plugins_dir.exists());
    assert_eq!(
        fs::read_to_string(app_dir.join("meta.txt")).unwrap().trim(),
        "Obsidian-1.0.0|dl.7z"
    );

    // 2. Expand-7zipArchive on a missing file must throw and fail the script (no silent success).
    let missing_7z = vec![r#"Expand-7zipArchive "$dir\does-not-exist.7z" "$dir""#.to_string()];
    assert!(
        platform::run_lifecycle_scripts("pre_install", &missing_7z, &ctx)
            .await
            .is_err(),
        "Expand-7zipArchive on missing file must return Err"
    );

    // 3. Calling an unrecognized cmdlet must fail via POST_SCRIPT_CHECK instead of exiting 0.
    let unknown_cmd = vec!["Invoke-DefinitelyNonExistentScoopHelper_12345".to_string()];
    assert!(
        platform::run_lifecycle_scripts("pre_install", &unknown_cmd, &ctx)
            .await
            .is_err(),
        "CommandNotFoundException must fail the lifecycle script"
    );
}
