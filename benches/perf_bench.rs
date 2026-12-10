use hayaku::config::ScoopPaths;
use hayaku::core::fs_ops::remove_dir_parallel_safe;
use hayaku::core::state::list_installed_apps;
use hayaku::index::load_or_build_index;
use hayaku::manifest::spec::{AppSpec, resolve_manifest};
use rayon::prelude::*;
use std::fs;
use std::time::Instant;
use tempfile::TempDir;

fn main() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path().join("scoop");
    let paths = ScoopPaths::from_root(root.clone());
    paths.ensure_base_dirs(false).unwrap();

    println!("=== hayaku (hk) Performance Benchmark (5,000 Manifests) ===\n");

    // 1. Generate 5,000 realistic Scoop manifests across 3 buckets
    let gen_start = Instant::now();
    let buckets = [
        ("main", 1800usize),
        ("extras", 2200usize),
        ("versions", 1000usize),
    ];
    for (bname, count) in buckets {
        let bdir = paths.bucket_dir(bname).join("bucket");
        fs::create_dir_all(&bdir).unwrap();
        (0..count).into_par_iter().for_each(|i| {
            let name = format!("{bname}-app-{i:04}");
            let json = format!(
                r#"{{
  "version": "1.{}.{i}",
  "description": "High-performance utility package {name} for developer workflows",
  "homepage": "https://example.com/{name}",
  "license": "MIT",
  "url": "https://example.com/releases/{name}-1.0.{i}.zip",
  "hash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "bin": ["bin/{name}.exe", ["bin/cli-{i}.exe", "cli{i}"]],
  "autoupdate": {{ "url": "https://example.com/releases/{name}-$version.zip" }}
}}"#,
                i % 10
            );
            fs::write(bdir.join(format!("{name}.json")), json).unwrap();
        });
    }
    println!(
        "Fixture setup: 5,000 manifests across 3 buckets in {:.2} ms",
        gen_start.elapsed().as_secs_f64() * 1000.0
    );

    // 2. Cold parallel index build (Rayon + partial deserialization + atomic rkyv write)
    let t0 = Instant::now();
    let cold_buf = load_or_build_index(&paths, false);
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let total_indexed: usize = cold_buf
        .as_archived()
        .unwrap()
        .buckets
        .iter()
        .map(|b| b.apps.len())
        .sum();
    assert_eq!(total_indexed, 5000);
    println!("Cold parallel index build (5,000 JSON -> rkyv): {cold_ms:.2} ms");

    // 3. Warm zero-copy mmap index load + substring search across all 5,000 apps (50 runs)
    let iters = 50;
    let t1 = Instant::now();
    let mut matches = 0usize;
    for _ in 0..iters {
        let buf = load_or_build_index(&paths, false);
        let archived = buf.as_archived().unwrap();
        matches = archived
            .buckets
            .as_slice()
            .par_iter()
            .map(|b| {
                b.apps
                    .as_slice()
                    .iter()
                    .filter(|a| {
                        a.name.as_str().contains("app-042")
                            || a.bins.iter().any(|bin| bin.as_str().contains("cli42"))
                    })
                    .count()
            })
            .sum();
    }
    let warm_avg_ms = (t1.elapsed().as_secs_f64() * 1000.0) / iters as f64;
    println!("Warm zero-copy mmap search (5,000 apps, {matches} hits): {warm_avg_ms:.3} ms/op");

    // 4. Direct O(buckets) `cat` manifest lookup (100 runs)
    let spec = AppSpec::parse("extras-app-1999").unwrap();
    let t2 = Instant::now();
    for _ in 0..100 {
        let loc = resolve_manifest(&paths, &spec).unwrap();
        let _bytes = fs::read(&loc.path).unwrap();
    }
    let cat_avg_ms = (t2.elapsed().as_secs_f64() * 1000.0) / 100.0;
    println!("Direct `cat` lookup + read (5,000 manifests):  {cat_avg_ms:.3} ms/op");

    // 5. Parallel `list` across 100 installed apps
    for i in 0..100 {
        let name = format!("installed-app-{i:03}");
        let vdir = paths.app_version_dir(&name, "1.0.0", false);
        fs::create_dir_all(&vdir).unwrap();
        fs::write(
            vdir.join("install.json"),
            r#"{"bucket":"main","architecture":"64bit"}"#,
        )
        .unwrap();
        hayaku::platform::create_dir_link(&paths.app_current_dir(&name, false), &vdir).unwrap();
    }
    let t3 = Instant::now();
    let installed = list_installed_apps(&paths);
    let list_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(installed.len(), 100);
    println!("Parallel `list` (100 installed apps):          {list_ms:.2} ms");

    // 6. Parallel safe recursive directory deletion (1,000 files)
    let del_dir = temp.path().join("big_app_dir");
    for d in 0..20 {
        let sub = del_dir.join(format!("dir_{d}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..50 {
            fs::write(sub.join(format!("file_{f}.dat")), b"benchmark payload").unwrap();
        }
    }
    let t4 = Instant::now();
    remove_dir_parallel_safe(&del_dir).unwrap();
    let del_ms = t4.elapsed().as_secs_f64() * 1000.0;
    println!("Parallel safe delete (1,000 files):            {del_ms:.2} ms");
}
