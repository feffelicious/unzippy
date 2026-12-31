# unzippy

Ultra-fast, safe, multi-threaded `.zip` extractor for Windows, Linux, and macOS — written in Rust with native desktop apps and a zero-bloat CLI.

[![CI](https://github.com/feffelicious/unzippy/actions/workflows/ci.yml/badge.svg)](https://github.com/feffelicious/unzippy/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/feffelicious/unzippy)](https://github.com/feffelicious/unzippy/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Performance

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-windows-competitors-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/bench-windows-competitors-light.svg">
    <img alt="Windows 11 Extraction Speed vs. Competitors" src="docs/assets/bench-windows-competitors-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-macos-realworld-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/bench-macos-realworld-light.svg">
    <img alt="macOS Apple M2 Real-World 5.32 GiB Archive Benchmark" src="docs/assets/bench-macos-realworld-light.svg" width="100%">
  </picture>
</p>

**#1 across all 11/11 Windows benchmark corpora** (`1.17×–28×` faster, 100% SHA-256 verified) and **4.2×–4.3× faster than macOS Finder (`ditto`)** on a real 5.32 GiB GeoTIFF. See [docs/benchmarks.md](docs/benchmarks.md) for full tables, Linux results, `--seek-index` speedups (up to `48 GiB/s` verify), and raw JSON runs.

## Why unzippy?

- **Multi-core single-file DEFLATE:** Speculatively splits giant compressed files across all CPU cores — no single-thread bottleneck on multi-gigabyte archives.
- **Fast on every shape:** Handles 40,000 tiny nested files, huge Stored files, and multi-frame Zstd archives with parallel positioned writes on ReFS/Linux and low-overhead scheduling.
- **Native desktop apps + tiny CLI:** Lightweight Win32 app on Windows (Explorer context menu + Open With) and Universal AppKit `Unzippy.app` on macOS (Finder Quick Actions + drag-and-drop), plus a ~1.2 MiB CLI binary.
- **Strict safety & bounded memory:** Upfront zip-bomb, overlap, symlink, and path-traversal rejection (zero files written on reject), always-on CRC-32 and byte-count checks, atomic `-f` overwrites, and strict memory caps.

## Install

### Desktop App (Recommended for Daily Use)

- **Windows:** Download and run `unzippy-v0.5.2-x86_64-windows-setup.exe` from [Releases](https://github.com/feffelicious/unzippy/releases/latest) (no admin required). Adds **Unzippy ▸** to the Explorer right-click menu *(Win11: under **Show more options**)*, registers **Open with**, and optionally adds `unzippy` to your `PATH`.
- **macOS (`Unzippy.app`, Apple Silicon & Intel):** Download `Unzippy-v0.5.2-universal.dmg` from [Releases](https://github.com/feffelicious/unzippy/releases/latest), drag **Unzippy.app** to `/Applications`, then run once (until notarized):
  ```sh
  xattr -cr /Applications/Unzippy.app
  ```
  Adds Finder Quick Actions, a drag-and-drop window with progress panel, and an **Install CLI Link** button.

### CLI Binaries

Download prebuilt archives from [Releases](https://github.com/feffelicious/unzippy/releases/latest):

```sh
# macOS (Apple Silicon / Intel)
ARCH=$([ "$(uname -m)" = "arm64" ] && echo "aarch64" || echo "x86_64")
curl -fL "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.2-${ARCH}-apple-darwin.tar.gz" | tar -xz

# Linux (x86_64)
curl -fL "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.2-x86_64-unknown-linux-gnu.tar.gz" | tar -xz
```

```powershell
# Windows (x86_64 PowerShell)
Invoke-WebRequest -Uri "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.2-x86_64-pc-windows-msvc.zip" -OutFile unzippy.zip
Expand-Archive unzippy.zip -DestinationPath .\unzippy-bin -Force
```

Or build from source with Rust stable: `cargo build --release`.

## Quick Start

```sh
# Extract into ./archive/ (auto-created from archive stem)
unzippy archive.zip

# Extract into a folder, replacing existing files atomically
unzippy archive.zip -d ./out -f

# List contents without decompressing
unzippy -l archive.zip

# Extract only matching files (skips unneeded directories)
unzippy archive.zip -d ./subset "*.tif" "docs/*"

# Verify integrity (CRC-32 + stream end + sizes) with throughput stats
unzippy archive.zip -t --stats

# Opt-in verified seek index for repeated huge-archive reads
unzippy huge.zip -t --seek-index huge.uzpx --stats
```

## Documentation

- [CLI Reference, Exit Codes, Formats & Tuning](docs/usage.md)
- [Full Benchmarks & Methodology](docs/benchmarks.md)
- [Benchmark Harness](bench/README.md)
