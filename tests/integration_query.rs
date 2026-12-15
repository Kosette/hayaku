mod common;

use common::MockScoopEnv;
use std::fs;

#[test]
fn test_bucket_known_add_list_rm() {
    let env = MockScoopEnv::new();

    // 1. bucket known
    let out = env.run_hk(&["bucket", "known"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("main"));
    assert!(stdout.contains("extras"));

    // 2. bucket add from local git remote
    let remote = env.create_git_remote_bucket(
        "custom",
        &[
            (
                "ripgrep",
                r#"{"version":"14.1.1","description":"Line-oriented search tool","bin":"rg.exe"}"#,
            ),
            (
                "fd",
                r#"{"version":"10.2.0","description":"Simple fast alternative to find","bin":"fd.exe"}"#,
            ),
        ],
    );
    let out = env.run_hk(&["bucket", "add", "custom", remote.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "bucket add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. bucket list --json verifies zero-subprocess git metadata & manifest count
    let out = env.run_hk(&["bucket", "list", "--json"]);
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "custom");
    assert_eq!(arr[0]["manifests"], 2);
    assert!(arr[0]["source"].as_str().unwrap().contains("custom"));
    assert!(!arr[0]["updated"].as_str().unwrap().is_empty());

    // 4. bucket rm
    let out = env.run_hk(&["bucket", "rm", "custom"]);
    assert!(out.status.success());
    assert!(!env.root.join("buckets/custom").exists());
}

#[test]
fn test_search_cold_warm_bin_and_desc() {
    let env = MockScoopEnv::new();
    env.write_manifest(
        "main",
        "ripgrep",
        r#"{"version":"14.1.1","description":"Fast regex search tool","bin":"rg.exe"}"#,
    );
    env.write_manifest(
        "extras",
        "bat",
        r#"{"version":"0.25.0","description":"Cat clone with wings","bin":["bat.exe"]}"#,
    );

    // Cold search by binary alias `rg`
    let out = env.run_hk(&["search", "rg"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ripgrep"));
    assert!(stdout.contains("includes 'rg'"));
    assert!(env.cache.join(".hayaku-index.bin").is_file());

    // Warm mmap search by description `--desc`
    let out = env.run_hk(&["search", "wings", "--desc", "--json"]);
    assert!(out.status.success());
    let hits: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = hits.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "bat");
    assert_eq!(arr[0]["bucket"], "extras");

    // Regex search
    let out = env.run_hk(&["search", "^rip.*$", "--json"]);
    assert!(out.status.success());
    let hits: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1);
}

#[test]
fn test_cat_and_info() {
    let env = MockScoopEnv::new();
    let manifest_json = r#"{
  "version": "1.2.3",
  "description": "Demo CLI tool",
  "homepage": "https://example.com/demo",
  "license": "MIT",
  "bin": "demo.exe",
  "notes": [
    "Welcome to $app $version!",
    "reg import \"$dir\\install-context.reg\""
  ]
}"#;
    env.write_manifest("main", "demo", manifest_json);

    // cat exact raw output (non-TTY pipe)
    let out = env.run_hk(&["cat", "main/demo"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), manifest_json);

    // info --json
    let out = env.run_hk(&["info", "demo", "--json"]);
    assert!(out.status.success());
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["name"], "demo");
    assert_eq!(info["version"], "1.2.3");
    assert_eq!(info["bucket"], "main");
    assert_eq!(info["license"], "MIT");
    assert_eq!(info["binaries"][0], "demo");
    assert_eq!(info["notes"][0], "Welcome to demo 1.2.3!");
    let expected_dir = env.root.join("apps").join("demo").join("current");
    assert_eq!(
        info["notes"][1],
        format!(
            r#"reg import "{}\install-context.reg""#,
            expected_dir.display()
        )
    );
}

#[test]
fn test_unsupported_command_pure_native_error() {
    let env = MockScoopEnv::new();
    let out = env.run_hk(&["checkup"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Unsupported command 'checkup'"));
    assert!(stderr.contains("pure-native"));
}

#[test]
fn test_list_and_status_with_held_and_outdated() {
    let env = MockScoopEnv::new();
    env.write_manifest(
        "main",
        "alpha",
        r#"{"version":"2.0.0","description":"Alpha tool"}"#,
    );
    env.write_manifest(
        "main",
        "beta",
        r#"{"version":"1.5.0","description":"Beta tool"}"#,
    );

    // Manually seed two installed apps: alpha (outdated 1.0.0), beta (held 1.0.0)
    for (name, ver, held) in [("alpha", "1.0.0", false), ("beta", "1.0.0", true)] {
        let vdir = env.root.join("apps").join(name).join(ver);
        fs::create_dir_all(&vdir).unwrap();
        fs::write(
            vdir.join("manifest.json"),
            format!(r#"{{"version":"{ver}"}}"#),
        )
        .unwrap();
        fs::write(
            vdir.join("install.json"),
            format!(r#"{{"bucket":"main","architecture":"64bit","hold":{held}}}"#),
        )
        .unwrap();
        hayaku::platform::create_dir_link(&env.root.join("apps").join(name).join("current"), &vdir)
            .unwrap();
    }

    // hk list --json
    let out = env.run_hk(&["list", "--json"]);
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);

    // hk status --json
    let out = env.run_hk(&["status", "--json"]);
    assert!(out.status.success());
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = status.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "alpha");
    assert_eq!(arr[0]["outdated"], true);
    assert_eq!(arr[0]["latest_version"], "2.0.0");
    assert_eq!(arr[1]["name"], "beta");
    assert_eq!(arr[1]["held"], true);
}
