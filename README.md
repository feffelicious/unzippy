# unzippy

Ultra-fast, safe, multi-threaded `.zip` extractor written in Rust for Windows, Linux, and macOS.

`unzippy` is engineered to maximize wall-clock throughput across every archive shape—from 40,000 tiny nested files to single multi-gigabyte Deflate, Stored, and multi-frame Zstd files—while enforcing strict integrity (always-on CRC-32, confirmed stream end, exact compressed/uncompressed byte counts) and pre-write safety containment.

## Highlights

- **#1 on 11/11 Windows benchmark corpora** vs `ripunzip 2.0.3` (`1.14×–8.85×` faster), `bsdtar 3.8.9` (`1.2×–4.6×`), `7-Zip 26.05` (`1.8×–10×`), and `Info-ZIP 6.00` (`2.5×–28×`).
- **Barrier-free speculative parallel DEFLATE:** Unpacks single huge Deflate entries across all CPU cores using pipelined zero-alloc Stage A boundary discovery, an M4.1 `< 384 KiB` entropy micro-probe, runtime-dispatched **BMI2** hot marker decoding & Stage A scanning, `Z_SYNC_FLUSH` empty Stored-block skipping, a `4 MiB` L3-hot unhinted chunk cap (exempting `< 1.5×` low-ratio `>= 512 MiB` archives to exact `8 MiB` cap / `4 MiB` nominal and `> 16×` verify), clean-chunk AVX2/NEON narrowing, Stored-start `libdeflate` bypass, and speculative direct cascade—pushing single-entry verification up to **11.3 GiB/s** (or **48.1 GiB/s** with `--seek-index`) and beating macOS `ditto` by **4.16×–4.30×** on real-world multi-gigabyte archives (`3.46s` normal extract, `3.35s` with `--seek-index`, `2.08s` `-t` with `--seek-index`).
- **Parallel positioned writes & decoupled Zstd + LFH-coalesced `-t`:** Windows **ReFS** `K=4` `FILE_FLAG_OVERLAPPED` positioned Deflate writes (**1.63×** unindexed, **2.07×** `--seek-index` at **7.34 GiB/s**), decoupled multi-frame Zstd positioned writes (**9.74 GiB/s** on Windows ReFS, **8.4 GiB/s** on Linux `ext4`), Linux `ext4` per-directory active-worker cap (`active4`), OS/codec-sliced mutually exclusive streaming buffers, and global LFH-ordered small-entry `-t` verification (**3.44×** faster `small-nested -t` at `0.003–0.016` read calls/file).
- **Daily-driver CLI:** Zero-decompression listing (`-l`/`--list`), glob entry filtering (`unzippy archive.zip "*.tif" "docs/*"` with automatic unneeded-directory pruning), integrity verification (`-t`), live TTY progress, and opt-in verified seek-index sidecars (`--seek-index`).
- **Strict safety & joint bounded memory:** Outermost-first EOCD/ZIP64 discovery (blocks nested comment-ZIP takeover), upfront Central Directory non-overlap & `1032:1` Deflate zip-bomb checks, anchored parent handles (`NtCreateFile` / `openat` + `O_NOFOLLOW`), NTFS `$UpCase`-accurate collision checks (`straße.txt` and `strasse.txt` coexist), atomic `-f` overwrite, universal RAII `FileGuard` cleanup, and exact joint `--max-mem` / `--max-index-mem` accounting across every live buffer.

## Install

### Desktop App & Context Menu (Daily Use)

- **Windows (Installer or Portable):**
  - Run `unzippy-v*-x86_64-windows-setup.exe` from [Releases](https://github.com/feffelicious/unzippy/releases/latest) (per-user install, no admin required). Adds **Unzippy ▸** to the Explorer right-click menu, registers **Open with → Unzippy**, and optionally adds `unzippy` to your user `PATH`.
  - Portable ZIP option: extract `unzippy.exe` + `unzippy-gui.exe` and run `unzippy-gui.exe --install --add-to-path` (remove later with `unzippy-gui.exe --uninstall`).
  - Features a 300 ms delayed dark-mode-aware native Win32 progress window (percentage, throughput, ETA, file count, **Cancel** button, conflict prompt, and *"Open destination folder when done"*).
  - *Windows 11 note:* Zero-cert HKCU entries appear under **Show more options** (`Shift+F10`) → **Unzippy**. To make Unzippy the default double-click `.zip` app: right-click a `.zip` → **Open with** → **Choose another app** → **Unzippy** → **Always**.
- **macOS (`Unzippy.app` Universal DMG):**
  - Open `Unzippy-v*-universal.dmg` from [Releases](https://github.com/feffelicious/unzippy/releases/latest) and drag **Unzippy.app** to `/Applications`.
  - Until notarized with an Apple Developer ID, run once after copying: `xattr -cr /Applications/Unzippy.app` (or Right-click → Open).
  - Registers Finder Quick Actions/Services (**Extract with Unzippy**, **Extract to Folder with Unzippy…**), a 300 ms delayed native progress panel with Cancel (`SIGINT`), and an **"Install CLI Link"** button. To replace Archive Utility as the default `.zip` handler: select any `.zip` in Finder → `⌘I` → **Open with → Unzippy** → **Change All…**.

### Prebuilt Binaries (GitHub Releases)

Download the latest archive from [Releases](https://github.com/feffelicious/unzippy/releases/latest):

**macOS (Apple Silicon / Intel):**
```sh
ARCH=$([ "$(uname -m)" = "arm64" ] && echo "aarch64" || echo "x86_64")
curl -fL "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.0-${ARCH}-apple-darwin.tar.gz" | tar -xz
./unzippy-v0.5.0-${ARCH}-apple-darwin/unzippy --version
```

**Linux (`x86_64`):**
```sh
curl -fL "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.0-x86_64-unknown-linux-gnu.tar.gz" | tar -xz
./unzippy-v0.5.0-x86_64-unknown-linux-gnu/unzippy --version
```

**Windows (PowerShell `x86_64`):**
```powershell
Invoke-WebRequest -Uri "https://github.com/feffelicious/unzippy/releases/latest/download/unzippy-v0.5.0-x86_64-pc-windows-msvc.zip" -OutFile unzippy.zip
Expand-Archive unzippy.zip -DestinationPath .\unzippy-bin -Force
.\unzippy-bin\unzippy.exe --version
```

### Build from Source

Requires Rust stable (`x86_64-pc-windows-msvc` with MSVC build tools on Windows, or GCC/Clang on Linux/macOS):

```sh
cargo build --release
```

Binary output: `target/release/unzippy.exe` (Windows) or `target/release/unzippy` (Unix).

## Usage

```text
unzippy <ARCHIVE> [PATTERN]... [OPTIONS]
```

### Common Examples

```sh
# Extract into ./archive/ (auto-created from archive stem)
unzippy archive.zip

# Extract into a specific directory, overwriting existing files atomically
unzippy archive.zip -d ./out -f

# List archive contents without decompressing (supports glob filters)
unzippy -l archive.zip
unzippy -l archive.zip "*.tif" "docs/*"

# Extract or verify only matching entries (unneeded directories are pruned)
unzippy archive.zip -d ./subset "*.md" "images/"
unzippy archive.zip -t "docs/*"

# Verify integrity (CRC-32 + stream end + byte counts) with throughput stats
unzippy archive.zip -t --stats

# Opt-in verified seek-index sidecar (pass 1 writes verified splits; pass 2 runs pure parallel libdeflate)
unzippy huge.zip -t --seek-index huge.uzpx --stats
unzippy huge.zip -d ./out --seek-index huge.uzpx --stats
```

### Options

- **`-d <DIR>`:** Extract into `<DIR>` (default when omitted: auto-create `<archive_stem>/` in cwd; rejects unsafe stems like `.zip` or Windows `NUL.zip` with exit `2`).
- **`-l`, `--list`:** List archive entries (`Length`, `Method`, `Size`, `Cmpr`, UTC `Date`, `CRC-32`, `Name`) without decompressing or creating directories.
- **`-t`, `--test`:** Verify archive structure, Deflate/Zstd streams, sizes, and CRC-32 without writing files.
- **`-f`, `--overwrite`:** Atomically replace existing regular files via an exclusive sibling temp file (preserves external hard-link targets, handles read-only targets on NTFS, refuses symlinks/junctions/directories and self-archive overwrite).
- **`-j <N>`:** Worker thread count (`0` or omitted = auto; `1` = strictly single-threaded serial mode with zero helper threads).
- **`-q`, `--quiet` / `--progress` / `--progress-json`:** Control live progress output on `stderr` (default auto-enables on TTY after 500 ms), or emit structured NDJSON events (`start`, `progress`, `done`, `error`) to `stdout` for GUI/script integration.
- **`--smart-dest`:** Treat `-d <DIR>` (or cwd) as the parent folder: extracts archives with a single top-level directory directly (avoiding `foo/foo/`), and multi-item archives into `<archive_stem>/`.
- **`--auto-rename`:** Avoid clobbering existing destination folders by extracting into `<stem> (2)`, `<stem> (3)`, etc.
- **`--no-times`:** Skip restoring file modification times.
- **`--max-mem <SIZE>`:** Cap total retained worker/pool/overlap memory (default `clamp(25% RAM, 8 MiB, 512 MiB)`).
- **`--max-index-mem <SIZE>`:** Cap Central Directory + planner memory (default `clamp(10% RAM, 128 MiB, 1 GiB)`).
- **`--max-depth <N>` / `--max-dirs <N>` / `--max-output <SIZE>`:** Structural and output size limits.
- **`--seek-index <PATH>`:** Opt-in verified Deflate seek-index sidecar. Every loaded split boundary and 32 KiB dictionary hint is treated as untrusted and proven byte-for-byte against independently decoded predecessors before commit; tampered or corrupt sidecars are quarantined and recovered automatically. Written atomically with owner-only `0600` permissions on Unix.
- **`--stats`:** Print extraction summary (`files`, `dirs_checked`, `bytes`, `elapsed`, `throughput`, `workers`, `pool_peak`) to `stderr`.
- **`-V`, `--version` / `-h`, `--help`:** Print version or usage.

### Optional Tuning Environment Variables

- `UNZIPPY_SCHED=dirbatch|unrestricted|open<N>`: Override small-file scheduler (default: `dirbatch` on Windows, `unrestricted` on Unix; Linux uses per-directory active-worker cap `active4` for small files).
- `UNZIPPY_POS_DEFLATE=auto|on|off`: Override positioned parallel Deflate writes (default `auto`: enabled on Windows ReFS, off on NTFS and Linux `ext4`).
- `UNZIPPY_DISABLE_BMI2=1`: Disable runtime-dispatched x86-64 BMI2 hot Deflate decoder/scanner paths.
- `UNZIPPY_MACOS_NOCACHE=1` / `UNZIPPY_MACOS_RDADVISE=1`: Opt-in macOS `F_NOCACHE` / `F_RDADVISE` I/O hints for archives/files `>= 64 MiB` (off by default).
- `UNZIPPY_PAR_DEFLATE=0|1`, `UNZIPPY_PAR_DEFLATE_MIN=<SIZE>`, `UNZIPPY_PAR_DEFLATE_MAX_RATIO=<N>`, `UNZIPPY_PAR_DEFLATE_DEBUG=1`: Parallel DEFLATE tuning & diagnostics.

### Exit Codes

| Code | Meaning |
|---:|---|
| `0` | Success (all matching entries listed, verified, or extracted). |
| `1` | Runtime error: missing/unreadable archive, I/O/write/close failure, existing file without `-f`, read-time LFH/overlap failure (entry > 0), corrupt/truncated/trailing Deflate/Zstd stream, CRC-32/size mismatch, or `Ctrl-C`/`SIGINT`. |
| `2` | Invalid CLI usage or impossible resource/concurrency combination (e.g., conflicting `-l -t`, unsafe default stem, `--max-mem < 8 MiB`, explicit `-j` exceeding `--max-mem` or Unix `RLIMIT_NOFILE`). |
| `3` | Archive rejected during pre-write planning (corrupt/ambiguous EOCD/CD, bad entry-0 LFH, multipart, encrypted, unsupported compression method, symlink/special entry, unsafe path, collision, file/dir conflict, limits exceeded, CD overlap, or `>1032:1` Deflate zip-bomb ratio). Zero output files or directories are created. |

## Supported Formats & Guarantees

- **Compression methods:** Stored (`0`), Deflate (`8`), and Zstd (`93`, single and concatenated frames).
- **ZIP features:** ZIP64 archives & extra fields, data descriptors (bit 3), prepended SFX archives, UTF-8 (bit 11) and CP437 filenames, Extended Timestamp (`0x5455`), NTFS timestamps (`0x000a`), DOS local-time fallback, and Unix permission restoration (`mode & 0o777` & umask; setuid/setgid/sticky stripped).
- **Explicitly rejected on extract/`-t` (exit `3`):** Encrypted entries, multipart/split archives, unsupported codecs (Deflate64, Bzip2, LZMA), symlinks and special filesystem entries (`creator_os` Unix/macOS). (`-l` lists all valid ZIP entries safely without decompressing.)
- **Intentional throughput trade-offs:** Only **file** mtimes are restored (no directory mtimes), and `fsync` is not called (all `write_all` and `close`/`CloseHandle` errors are checked before commit). On Linux, huge files (`>= 64 MiB`) use unlinked `O_TMPFILE` + `linkat` so even `SIGKILL` leaves zero partial/holey file on disk.

## Benchmarks

Full benchmark history, progression sweeps (`v0.1.2 → v0.3.0`), and archived raw JSON runs live in [docs/benchmarks.md](docs/benchmarks.md) and [`docs/benchmarks/`](docs/benchmarks/).

### Windows 11 — Competitor Shootout (Ryzen 7 9800X3D 8C/16T, NVMe, Warm Cache)

*All extracted outputs 100% SHA-256 verified. Competitor baselines: `ripunzip 2.0.3`, `bsdtar 3.8.9`, `7-Zip 26.05`, `Info-ZIP 6.00`. `unzippy` column reflects latest `v0.2.2+` verified medians (`13`–`16.json`); competitor baselines from `01`/`08`/`10`/`11`/`12.json`.*

| Corpus | `unzippy` Extract | `unzippy -t` | `ripunzip` | `bsdtar` | `7-Zip` | `unzip` | Speedup vs Fastest Competitor |
|---|---:|---:|---:|---:|---:|---:|---|
| `tiny-archive` (5 f, 0.1 MiB) | **0.005s** | 0.004s | 0.009s | 0.007s | 0.010s | 0.014s | **1.4× vs `bsdtar`** |
| `small-flat` (20k f, 78.1 MiB) | **1.028s** | 0.072s | 2.416s | 1.789s | 1.903s | 4.417s | **1.74× vs `bsdtar`** |
| `flat-medium` (8k f, 250 MiB) | **0.659s** | 0.056s | 1.069s | 0.980s | 1.150s | 2.514s | **1.49× vs `bsdtar`** |
| `small-nested` (40k f, 256 dirs) | **1.011s** | 0.123s | 1.414s | 3.943s | 4.856s | 10.526s | **1.40× vs `ripunzip`** |
| `many-dirs` (30k f, 5k dirs) | **1.161s** | 0.073s | 1.425s | 3.183s | 3.079s | 9.526s | **1.23× vs `ripunzip`** |
| `mixed-tree` (5k f, 518 MiB) | **0.181s** | 0.036s | 0.211s | 0.838s | 1.191s | 2.774s | **1.17× vs `ripunzip`** |
| `large-multi` (32×32 MiB, 1 GiB) | **0.094s** | 0.023s | 0.111s | 0.396s | 0.962s | 2.212s | **1.18× vs `ripunzip`** |
| `single-huge` (1×2 GiB, 34×) | **0.541s** | **0.188s** | 1.470s | 0.833s | 1.842s | 4.345s | **1.54× vs `bsdtar`** |
| `single-huge-real` (1×1 GiB, 3.3×) | **0.415s** | **0.150s** | 1.535s | 0.931s | 1.863s | 3.008s | **2.24× vs `bsdtar` / 3.70× vs `ripunzip`** |
| `stored-large` (32×32 MiB, 1 GiB) | **0.103s** | 0.056s | 0.916s | 0.447s | 0.628s | 2.916s | **4.34× vs `bsdtar`** |
| `zstd-multi` (32×32 MiB, 1 GiB) | **0.079s** | 0.028s | 0.100s | FAILED | 0.678s | N/A | **1.27× vs `ripunzip`** |

### Linux `ext4` Highlights (`v0.1.2 → v0.2.3`, WSL 2 Kernel 6.18, 16T)

| Workload | `v0.1.2` | `v0.2.3` | Speedup | Peak Rate |
|---|---:|---:|---:|---:|
| `single-huge-real -t` (1 GiB Deflate) | 0.2351s | **0.1387s** | **1.69×** | **7.4 GiB/s** |
| `stored-huge -t` (1 GiB Stored) | 0.0516s | **0.0269s** | **1.92×** | **38.1 GiB/s** |
| `zstd-multiframe-huge -t` (1 GiB Zstd) | 0.1608s | **0.0304s** | **5.29×** | **33.7 GiB/s** |
| `zstd-multiframe-huge` extract (`O_TMPFILE`+`pwrite`) | 0.3514s | **0.2477s** | **1.42×** | **4.35 GiB/s** |
| `huge-plus-many` extract (mixed 512 MiB + 40×5 MiB) | 0.2615s | **0.1514s** | **1.73×** | — |
| `repro-2pct-128m` extract (2%-compressed proxy) | 0.0685s | **0.0513s** | **1.34×** | **2.5 GiB/s** |

### Real-World macOS Apple Silicon (Apple M2 8C, 5.32 GiB `sksTradhojd04.zip`, 2%-Compressed GeoTIFF)

| Tool | Wall Time | Throughput | Speedup vs `ditto` |
|---|---:|---:|---:|
| **`unzippy v0.4.0 --seek-index -t`** (8T) | **2.08s** | **2,622.5 MiB/s** | **6.93×** (`43 MiB` index, `1,361` splits) |
| **`unzippy v0.4.0 -t`** (8T, index build / warm) | **2.30s / 2.36s** | **2,363.0 / 2,302.3 MiB/s** | **6.25× / 6.09×** |
| **`unzippy v0.4.0 --seek-index`** extract (8T) | **3.35s** | **1,627.3 MiB/s** | **4.30× faster** |
| **`unzippy v0.4.0`** extract (8T) | **3.46s** | **1,574.6 MiB/s** | **4.16× faster** |
| `unzippy v0.3.0 --seek-index -t` (8T) | 1.99s | 2,740.4 MiB/s | 7.25× |
| `unzippy v0.3.0` extract (8T) | 3.51s | 1,550.1 MiB/s | 4.10× |
| `unzippy v0.1.2 -t` (8T) | 4.37s | 1,245.6 MiB/s | 3.29× |
| `unzippy v0.1.1` extract (8T) | 7.72s | 705.0 MiB/s | 1.86× |
| macOS `ditto -xk` (Finder engine) | 14.40s | 378.1 MiB/s | 1.00× |
| `unzippy -j 1 -t` (single-core) | 17.13s | 317.8 MiB/s | 0.84× |

*Note (`M3.4` macOS I/O verdict): `UNZIPPY_MACOS_NOCACHE=1` regressed APFS extraction by 26% (`4.43s` vs `3.51s`), and on `-t` both `UNZIPPY_MACOS_NOCACHE=1` (`2.28s`) and `UNZIPPY_MACOS_RDADVISE=1` (`2.29s`) were within ~1% of warm normal (`2.31s`). Both remain opt-in OFF by default.*

### Opt-In Verified Seek-Index Sidecar (`--seek-index`, `v0.3.0`)

| Host & Corpus | Mode | Normal | `--seek-index` | Speedup | Peak `--stats` |
|---|---|---:|---:|---:|---:|
| Windows `single-huge-real` (1 GiB) | `-t` | 0.1501s | **0.0653s** | **2.30×** | **18.0 GiB/s** |
| Windows `single-huge-real` (1 GiB) | extract | 0.4468s | **0.3428s** | **1.30×** | — |
| Windows `single-huge` (2 GiB) | `-t` | 0.1881s | **0.0502s** | **3.75×** | **48.1 GiB/s** |
| Linux `ext4` `single-huge-real` (1 GiB) | `-t` | 0.1424s | **0.0601s** | **2.37×** | **17.0 GiB/s** |
| Linux `ext4` `single-huge-real` (1 GiB) | extract | 0.4158s | **0.3179s** | **1.31×** | — |
| Linux `ext4` `single-huge` (2 GiB) | `-t` | 0.1940s | **0.0509s** | **3.81×** | **40.2 GiB/s** |
| Linux `ext4` `single-huge` (2 GiB) | extract | 1.5443s | **1.0175s** | **1.52×** | — |

### Plan v3 Highlights (`v0.3.0 → v0.4.0`, Waves 0–3)

Full wave-by-wave tables and archived JSON evidence live in [docs/benchmarks.md](docs/benchmarks.md):

- **Wave 0 (`0.1`–`0.4`):** Joint worst-case live-memory accounting across all parallel Deflate buffers (fixing the `192 MiB` cliff) and verified `--seek-index` sizing.
- **Wave 1 (`1A`–`1F`):** Lazy DOS-time skip & bounded cache, Linux `ext4` per-directory active-worker cap (`active4`), worker-scaled `whole_buffer_cap`, `8 MiB` Deflate parallel launch threshold, ASCII `collision_key` fast path, and `Z_SYNC_FLUSH` empty Stored-block skipping (`+11.5% / +8.0%` on `sync-flush-binary-512m -t`, `find_cpu_ms` `2.7×–5.0×` lower).
- **Wave 2 (`2A`, `2B`, `2C-2`):** Windows **ReFS** `K=4` `OVERLAPPED` positioned Deflate writes (`UZPX0001` unchanged via `tail_out_offset` reservation cursor): **+38.8% (1.63×)** unindexed (`222.6 ms`), **+51.7% (2.07×)** `--seek-index` (**7.34 GiB/s**, `139.5 ms`), `0/150` tail stalls > `2.0×` (gated off on NTFS and Linux `ext4`). Decoupled multi-frame Zstd positioned writes on Windows ReFS: **+30.9% (1.45×, 9.74 GiB/s)** at `16T` and **+45.3% (1.83×)** at `--max-mem 32M`.
- **Wave 3 (`3A`–`3C`) + low-ratio exemption:** Runtime-dispatched **BMI2** hot Deflate decoder & scanner (`find_cpu_ms` `−17%` to `−78%`), `4 MiB` unhinted L3 chunk cap (`+25.7%` `sync-flush-binary-512m -t`, `+14.7%` `single-huge-real` extract on ReFS; `< 1.5×` low-ratio `>= 512 MiB` archives exempt to exact `8 MiB` cap / `4 MiB` nominal), OS/codec-sliced mutually exclusive streaming buffer reuse (`+8.4%–11.5%` on `stored-large` / `real-bins-1m-16m`), and global LFH-ordered `-t` small-entry verification (**`small-nested -t` +70.9% / 3.44×** on Windows, `0.003–0.016` read calls/file).

## Experimental Prototypes

- [`proto/metal_deflate_probe/`](proto/metal_deflate_probe/README.md): Standalone Apple Silicon Metal GPU DEFLATE kill-gate prototype (`swiftc`, zero Xcode dependencies). Tested on Apple M2 (`UMA=true`, 8 CPU cores): **FAIL** (`0.08×–0.13×` vs 8-core CPU `zlib`, `0.04×–0.06×` vs est. `libdeflate`, threshold `>= 1.50×`), so `unzippy` stays CPU-only.
- [`proto/m5_probes/`](proto/m5_probes/README.md): Standalone Cargo kill-gate probes for Plan v3 `M5.1`–`M5.5` (plus `M5.6a/b` and `M5.7` A/B evaluations documented in [docs/benchmarks.md](docs/benchmarks.md)). **0/7** cleared cross-corpus integration gates, so all failed prototypes were reverted cleanly.
- [`proto/apfs_pos_probe/`](proto/apfs_pos_probe/README.md): Standalone zero-dependency macOS APFS positioned-write C probe (`M5.3`, `renameatx_np(RENAME_EXCL)`). Tested on Apple M2 APFS: **HARD FAIL** (`1 GiB`: `0.423s` seq vs `0.476s` `K=4` `0.89×`; `5 GiB`: `2.485s` seq vs `3.380s` `K=4` `0.74×`, threshold `>= 1.30×`), so macOS stays on ordered single-writer extraction.

## Testing, CI & Fuzzing

```sh
cargo clippy --all-targets -- -D warnings
cargo test --release
```

GitHub Actions CI (`.github/workflows/ci.yml`) runs `clippy -D warnings`, full tests, and release builds on **Windows**, **Linux** (including an `RLIMIT_NOFILE=64` clamping check and scheduled `cargo-fuzz` smoke test), and **macOS**. Tagging `v*` triggers `.github/workflows/release.yml` to publish 4-platform archives with `SHA256SUMS.txt`.

## Reproducing Benchmarks

```sh
python bench/generate.py
python bench/run.py --tools unzippy,unzippy-j1,unzippy-t,tar,7z,unzip --runs 7 --warmup 1
```

See [bench/README.md](bench/README.md) for `--compare`, extended corpora, and methodology details.
