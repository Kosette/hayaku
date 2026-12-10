# hayaku (`hk`)

A blazing-fast, non-blocking, pure-Rust native replacement for [Scoop](https://scoop.sh) — compatible with Scoop's on-disk directory layout (`apps/`, `buckets/`, `cache/`, `persist/`, `shims/`, `config.json`, `install.json`) without PowerShell startup overhead or external `scoop` fallback.

## Features

| Command | Alias | Highlights |
| :--- | :--- | :--- |
| `hk list [query]` | `ls` | Parallel installed-app metadata scan, `--json`, regex filter |
| `hk search [query]` | `s` | Zero-copy `mmap` (`rkyv`) index + SIMD `memchr` search, `--desc`, `--no-cache`, `--json` |
| `hk cat <app>` | — | O(buckets) direct `stat` lookup, TTY JSON syntax highlighting, zero-copy pipe mode |
| `hk info <app>` | — | Detailed resolved manifest + install status, `--verbose`, `--json` |
| `hk status` | — | Parallel version diff against local buckets, held/failed/missing-dep detection, `--json` |
| `hk bucket <add\|list\|rm\|known>` | — | Zero-subprocess `.git` metadata inspection, shallow async clone, parallel delete |
| `hk install <app>...` | `i` | Event-driven DAG pipeline, HTTP/2 + parallel Range chunks, single-pass SHA256/SHA512/SHA1/MD5 hashing, native `zip`/`tar.*`/`7z` extraction, `persist` junctions, shims, batched PATH updates |
| `hk update [* \| <app>...]` | `u` | Concurrent multi-bucket `git pull --ff-only`, incremental index refresh, pipelined app upgrades |
| `hk uninstall <app>...` | `rm` | Reverse dependency check, junction-safe Rayon parallel deletion (never touches `persist/`), `--purge` |

## Key Optimizations

- **Zero-copy binary index cache (`rkyv` + `memmap2`)**: Validates every bucket in O(1) via pure-Rust `.git/HEAD` & directory `mtime` reads (zero `git` subprocesses); cold rebuilds scan only dirty buckets in parallel with Rayon using minimal partial deserialization and atomic temp-file renames.
- **Event-driven async DAG pipeline (`tokio`)**: Overlaps network downloads across dependency levels; offloads CPU-bound extraction and hashing to `spawn_blocking` / Rayon so the async runtime never blocks.
- **Built-in multi-connection Range downloader + single-pass hashing**: Large archives automatically download via parallel `Range` byte slices with lock-free offset writes (`write_all_at` / `seek_write`); single-stream downloads compute hashes on-the-fly with zero second disk read pass.
- **Per-app advisory file locks (`File::try_lock`)**: Installing app A never blocks `search`/`list`/`cat` or concurrent operations on app B.
- **Batched Windows Registry PATH updates**: Commits environment mutations and broadcasts `WM_SETTINGCHANGE` once per command instead of once per app.

## Benchmarks (5,000 Manifests across 3 Buckets, Release Build)

| Operation | Latency |
| :--- | :--- |
| Cold parallel index build (5,000 JSON -> `rkyv`) | **~50 ms** |
| Warm zero-copy `mmap` search (5,000 apps) | **~1.8 ms** |
| Direct `hk cat` manifest lookup + read | **~0.03 ms** |
| Parallel `hk list` (100 installed apps) | **~3.0 ms** |
| Parallel safe recursive delete (1,000 files) | **~14 ms** |

## Building & Testing

```bash
# Run full integration test suite (Linux simulation layer)
cargo test

# Run 5,000-manifest Release benchmark
cargo bench --bench perf_bench

# Build Windows release executable (target/x86_64-pc-windows-gnu/release/hk.exe)
cargo build --release --target x86_64-pc-windows-gnu

# Native Windows build (MSVC)
cargo build --release
```
