# unzippy

Fast, safe, multi-threaded `.zip` extractor written in Rust (Windows-first tuning, Linux and macOS supported).

`unzippy` optimizes for wall-clock extraction speed while keeping strict integrity guarantees (always-on CRC-32, confirmed DEFLATE `StreamEnd`, exact compressed-byte and uncompressed-size consumption) and pre-write path/index containment checks.

## Features

- **Fast hybrid decoding:** Whole-buffer `libdeflate` (`libdeflate_deflate_decompress_ex`) for small/medium Deflate entries, streaming `flate2` (`zlib-rs`) for large Deflate entries, lazy `zstd-safe` (`DCtx`) for Zstd (method `93`) single/concatenated frames, and hardware `crc32fast`.
- **Contention-aware parallelism:** Directory-batch scheduling on Windows (avoiding NTFS same-directory lock contention), depth-bucketed parallel disjoint-subtree directory creation, LPT large-entry ordering, and adaptive overlapped streaming (`4 × 2 MiB` ring buffer) when spare CPU cores are available.
- **Speculative parallel DEFLATE (Phase 2):** Single huge compressed entries (`comp_size >= 32 MiB`, `ratio <= 16×`, spare cores available, `-j != 1`) are decoded across all worker threads using RFC 1951 zero-output bit-alignment prefixes, a 42-bit end-of-chunk sentinel, a fast `u64` register-cached `FastBitReader` + 10-bit `HuffTable`, bulk-copy marker decoding, a persistent `Barrier`-synchronized wave pool, parallel marker resolution & CRC-32 with `crc32_combine`, and an overlapped writer thread—with automatic sequential fallback on false-positive splits, single-block streams (e.g., `zlib` level-1 `deflate_quick`), or tight memory caps.
- **Strict safety & integrity:** Outermost-first EOCD/ZIP64 discovery (blocks nested comment-ZIP takeover), upfront Central Directory non-overlap & `1032:1` zip-bomb checks, anchored parent directory handles (`NtCreateFile` / `openat` + `O_NOFOLLOW`), NTFS `$UpCase`-accurate 1:1 collision checks (`straße.txt` and `strasse.txt` coexist), safe sibling-temp overwrite under `-f`, and universal RAII `FileGuard` cleanup.
- **Bounded memory:** Both Stage 1/2 index/planner memory (`--max-index-mem`) and retained worker/pool/overlap buffers (`--max-mem`) are strictly capped.

## Build

Requires Rust stable (`x86_64-pc-windows-msvc` with MSVC build tools on Windows, or GCC/Clang on Linux/macOS).

```sh
cargo build --release
```

Binary output: `target/release/unzippy.exe` (Windows) or `target/release/unzippy` (Unix).

## Usage

```text
unzippy <ARCHIVE> [-d <DIR>] [-f] [-j <N>] [-t] [-q] [--progress] [-V] [--no-times]
        [--max-mem <SIZE>] [--max-index-mem <SIZE>]
        [--max-depth <N>] [--max-dirs <N>] [--max-output <SIZE>]
        [--stats]
```

- **Default destination (`-d` omitted):** Auto-creates `<archive_stem>/` in the current working directory (e.g., `foo.zip` -> `./foo/`, `archive.tar.zip` -> `./archive.tar/`). Rejects empty or OS-unsafe derived stems (such as `.zip` or `NUL.zip` on Windows) with exit code `2`.
- **`-d <DIR>`:** Extract into `<DIR>` (created if missing).
- **`-f`, `--overwrite`:** Atomically replace existing regular files via an exclusive sibling temp file (preserves external hard-link targets, handles read-only targets on NTFS, refuses symlinks/junctions/directories and input-archive self-overwrite).
- **`-j <N>`:** Worker thread count (`0` or omitted = auto; `1` = strictly single-threaded serial mode with no helper writer threads).
- **`-t`, `--test`:** Verify archive structure, DEFLATE/Zstd streams, sizes, and CRC-32 without writing to the destination filesystem.
- **`-q`, `--quiet`:** Disable live progress output on `stderr`.
- **`--progress`:** Force live progress output on `stderr` (default auto-enables on TTY after 500 ms).
- **`-V`, `--version`:** Print version and exit.
- **`--no-times`:** Skip restoring file modification times.
- **`--max-mem <SIZE>`:** Cap total retained decoder/worker/pool/overlap buffer memory (default `clamp(25% RAM, 8 MiB, 512 MiB)`).
- **`--max-index-mem <SIZE>`:** Cap Stage 1 index and Stage 2 planner memory (default `clamp(10% RAM, 128 MiB, 1 GiB)`).
- **`--max-depth <N>`:** Maximum path nesting depth (default `128`).
- **`--max-dirs <N>`:** Maximum deduplicated directory count (default `262144`).
- **`--max-output <SIZE>`:** Optional cap on total extracted uncompressed bytes.
- **`--stats`:** Print extraction summary (files, dirs, bytes, elapsed time, throughput, workers, pool peak) to `stderr`.

### Exit Codes

| Code | Meaning |
|---:|---|
| `0` | Success (all entries extracted or verified with `-t`). |
| `1` | Runtime error: missing/unreadable archive, invalid `<DIR>`, I/O/write/close error, existing-file collision without `-f`, read-time LFH/overlap failure (entry > 0), bad/truncated/trailing DEFLATE stream, CRC-32/size mismatch, or `Ctrl-C`/`SIGINT` cancellation. |
| `2` | Invalid CLI usage or impossible resource/concurrency combination (e.g., unsafe default stem, `--max-mem < 8 MiB`, explicit `-j` exceeding `--max-mem` or Unix `RLIMIT_NOFILE` worker cap). |
| `3` | Archive rejected during pre-write planning (corrupt/ambiguous EOCD/CD, bad entry-0 LFH, multipart, encrypted, unsupported compression method, symlink/special entry, unsafe path, collision, file/dir conflict, `--max-index-mem`/`--max-depth`/`--max-dirs`/`--max-output` exceeded, CD overlap or `>1032:1` zip-bomb ratio). Zero output files or directories are created. |

## Supported Features & v1 Limitations

- **Supported ZIP features:** Stored (method `0`), Deflate (method `8`), and Zstd (method `93`, single and concatenated frames), ZIP64 archives and extra fields, data descriptors (bit 3), prepended SFX archives, UTF-8 (bit 11) and CP437 filenames, Info-ZIP Extended Timestamp (`0x5455`), NTFS timestamps (`0x000a`), DOS local-time fallback, and Unix permission restoration masked to `mode & 0o777` & umask (setuid/setgid/sticky stripped).
- **Explicitly rejected (exit code `3`):** Encrypted entries, multipart/split archives, compression methods other than Stored/Deflate/Zstd (e.g., Deflate64, Bzip2, LZMA), symlinks and special filesystem entries (`creator_os` Unix/macOS). Note: Deflate applies a mathematical `1032:1` zip-bomb cap upfront; Zstd RLE blocks can legitimately exceed `1032:1`, so Zstd is bounded by exact `total_out == uncomp_size` at runtime and optional `--max-output`.
- **No directory mtimes:** Only **file** modification times are restored in v1.
- **No `fsync`:** `unzippy` verifies `write_all` and `close`/`CloseHandle` errors before committing, but does not call `fsync`/`FlushFileBuffers` for maximum extraction throughput.
- **Partial output & hard kills:** On handled errors (`exit 1`) or `Ctrl-C`/`SIGINT`, `FileGuard` removes incomplete failing files and un-renamed temp siblings (preserving pre-existing `-f` targets for all failures up through temp write-handle close). Already-completed files and upfront-created directories may remain on disk. On Windows, a post-replacement `DELETE`-handle close error exits `1` and reports that replacement already committed. An uncatchable hard kill (e.g., `SIGKILL` / `TerminateProcess`) can leave a partial file or `.unzippy.*.tmp` sibling, though extent preallocation uses `FileAllocationInfo` / `FALLOC_FL_KEEP_SIZE` / `F_PREALLOCATE` so visible EOF never jumps ahead of written data.
- **Threat model:** Safety guarantees assume no concurrent adversarial local process mutates the destination directory mid-extraction (single-writer destination model).

## Benchmarks

Full benchmark history, progression tables, and all archived raw JSON runs live in [docs/benchmarks.md](docs/benchmarks.md) and [`docs/benchmarks/`](docs/benchmarks/).

### Environment & Methodology

- **Host:** Windows 11 build 26300, AMD Ryzen 7 9800X3D (8C / 16T), 32 GiB RAM, PCIe Gen4 NVMe (`E:\`).
- **Windows Defender:** `RealTimeProtectionEnabled=True`, `OnAccessProtectionEnabled=True`; exclusion list unreadable without admin privileges.
- **Competitor versions:**
  - `ripunzip`: `ripunzip 2.0.3` (`docs/benchmarks/10-head-to-head-ripunzip-core.json`, `n=7`, 1 warmup; `11-head-to-head-ripunzip-single-huge-real.json`, `n=5`, 1 warmup)
  - `tar`: `bsdtar 3.8.9` (`libarchive 3.8.9`, `01-competitors-core.json`, `n=5`, 1 warmup)
  - `7z`: `7-Zip 26.05 (x64)` (`01-competitors-core.json`, `n=5`, 1 warmup)
  - `unzip`: `Info-ZIP UnZip 6.00` (`01-competitors-core.json`, `n=5`, 1 warmup)
- **Protocol:** Fresh output directory per run; SHA-256 verification and cleanup strictly outside the timed window. All 10 corpora verified 100% byte-for-byte (SHA-256 manifest match).
- **Cache state:** **Warm cache only.** Cold-cache eviction is unavailable without elevation (`RAMMap -Et` requires admin on Windows), so cold-cache numbers are explicitly unmeasured on this host.
- **Synthetic compressibility caveat:** The deterministic corpora generated by `bench/generate.py` use periodic templates (~34× compression on `large-multi`/`single-huge`), so multi-core inflate rates on lower-ratio real-world data (~3–5×) will be lower than the synthetic peak rates below.
- **Timestamp overhead probe (`small-flat`, 5 runs):** default `1.076s` vs `--no-times` `1.057s` (~1.8%, within run variance).

### Warm-Cache Results (Median Wall Time, Lower Is Better)

| Corpus | `unzippy` (default) | `unzippy` Noise | `unzippy` Throughput / RSS | `unzippy -j 1` | `unzippy -t` | `ripunzip` (2.0.3) | `tar` (3.8.9) | `7z` (26.05) | `unzip` (6.00) | Speedup vs Fastest Competitor |
|---|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| `tiny-archive` (5 f, 0.1 MiB) | **0.006s** | 5.84% | 10.3 MiB/s / 4.9 MiB | 0.005s | 0.005s | 0.009s | 0.007s | 0.010s | 0.014s | **1.19× vs `tar`** |
| `small-flat` (20k f, 78.1 MiB) | **1.150s** | 5.36% | 17,390 f/s / 14.5 MiB | 1.210s | 0.103s | 2.416s | 1.789s | 1.903s | 4.417s | **1.56× vs `tar`** |
| `flat-medium` (8k f, 250 MiB) | **0.739s** | 4.09% | 338.2 MiB/s / 11.8 MiB | 0.592s | 0.075s | 1.069s | 0.980s | 1.150s | 2.514s | **1.33× vs `tar`** |
| `small-nested` (40k f, 256 dirs) | **1.070s** | 1.21% | 37,373 f/s / 23.7 MiB | 2.477s | 0.152s | 1.414s | 3.943s | 4.856s | 10.526s | **1.32× vs `ripunzip`** |
| `many-dirs` (30k f, 5,000 leaf dirs) | **1.217s** | 2.34% | 24,654 f/s / 22.2 MiB | 1.921s | 0.073s | 1.425s | 3.183s | 3.079s | 9.526s | **1.17× vs `ripunzip`** |
| `mixed-tree` (5k f, 518.3 MiB) | **0.185s** | 3.83% | 2,803.9 MiB/s / 180.7 MiB | 0.491s | 0.042s | 0.211s | 0.838s | 1.191s | 2.774s | **1.14× vs `ripunzip`** |
| `large-multi` (32×32 MiB, 1 GiB) | **0.094s** | 2.01% | 10,878.1 MiB/s / 16.5 MiB | 0.446s | 0.023s | 0.111s | 0.396s | 0.962s | 2.212s | **1.18× vs `ripunzip`** |
| `single-huge` (1×2 GiB, 34×) | **0.541s** | 0.52% | 3,783.1 MiB/s / 12.9 MiB | 0.929s | 0.258s | 1.470s | 0.833s | 1.842s | 4.345s | **1.54× vs `tar`** |
| `stored-large` (32×32 MiB, 1 GiB) | **0.103s** | 1.41% | 9,904.1 MiB/s / 15.7 MiB | 0.419s | 0.064s | 0.916s | 0.447s | 0.628s | 2.916s | **4.33× vs `tar`** |

*`unzippy` (default) and `ripunzip` numbers from `docs/benchmarks/10-head-to-head-ripunzip-core.json` (`n=7`, Phase 2 build). `unzippy -j 1` / `-t` from `docs/benchmarks/06-v1-final-core.json` (`n=7`) and `09-phase2-single-huge.json` (`n=5`). Noise = `1.2533 × (1.4826 × MAD / median) / sqrt(n)`. `unzippy -t` throughput reached 45.2 GiB/s on `large-multi` and 7.94 GiB/s on `single-huge`.*

### Phase 2 Speculative Parallel DEFLATE (`single-huge-real`, 1 GiB, 6.48× Ratio)

Optional realistic-ratio corpus generated with `python bench/generate.py --corpora single-huge-real` (`1024.0 MiB` uncompressed, `158.0 MiB` compressed with `zlib` level 6 Dynamic Huffman blocks). `unzippy` and `ripunzip` from `docs/benchmarks/11-head-to-head-ripunzip-single-huge-real.json` (`n=5`, 1 warmup); other tools from `docs/benchmarks/08-phase2-single-huge-real.json` (`n=5`, 1 warmup):

| Tool | Median Wall Time | Range | Throughput | Peak RSS | Speedup of `unzippy` |
|---|---:|---:|---:|---:|---|
| **`unzippy` (Phase 2)** | **0.419s** | [0.413..0.437] | **2,442.4 MiB/s** | 295.5 MiB | **—** |
| `unzippy -t` (Phase 2) | **0.217s** | [0.203..0.246] | **4,728.7 MiB/s** | 235.6 MiB | *(decode ceiling)* |
| `unzippy -j 1` (serial) | 0.921s | [0.917..0.943] | 1,111.6 MiB/s | 5.0 MiB | **2.20× faster** |
| `tar` (bsdtar 3.8.9) | 0.931s | [0.921..0.942] | 1,100.3 MiB/s | 6.0 MiB | **2.22× faster** |
| `ripunzip` (2.0.3) | 1.535s | [1.436..1.554] | 667.1 MiB/s | 6.7 MiB | **3.66× faster** |
| `7z` (26.05) | 1.863s | [1.850..1.886] | 549.6 MiB/s | 8.4 MiB | **4.45× faster** |
| `unzip` (Info-ZIP 6.00) | 3.008s | [2.996..3.019] | 340.5 MiB/s | 8.4 MiB | **7.18× faster** |

### Interleaved A/B Gates

- **4A-1 (Adaptive `4 × 2 MiB` overlapped streaming when spare cores exist, [`04-ab-m4a1-overlap-stream.json`](docs/benchmarks/04-ab-m4a1-overlap-stream.json)):** `single-huge` `0.8822s -> 0.5613s` (**+36.37%**, noise `0.37%`, `GAIN`); all other tested corpora `FLAT`.
- **4B (Depth-bucketed parallel disjoint-subtree dir creation + `DEFAULT_DIR_CACHE_CAP = 1024`, [`05-ab-m4b-parallel-dirs.json`](docs/benchmarks/05-ab-m4b-parallel-dirs.json)):** `many-dirs` `1.4087s -> 1.1914s` (**+15.43%**, noise `1.27%`, `GAIN`); all other tested corpora `FLAT`.
- **Phase 2 (Persistent `Barrier` wave speculative parallel DEFLATE, `ratio <= 16×`, [`07-ab-phase2-parallel-deflate.json`](docs/benchmarks/07-ab-phase2-parallel-deflate.json)):**
  - `single-huge-real` (`n=7`): `0.7385s -> 0.4055s` (**+45.09%**, noise `0.35%`, `GAIN`)
  - `single-huge` (`n=8`): `0.5386s -> 0.5459s` (`-1.36%`, noise `0.86%`, `FLAT`)
  - `mixed-tree` (`n=25`): `0.1812s -> 0.1859s` (`-2.59%`, noise `2.23%`, `FLAT`)
  - `small-flat` (`n=25`): `1.1227s -> 1.1685s` (`-4.08%`, noise `3.63%`, `FLAT`)
  - `large-multi` (`n=25`): `0.0932s -> 0.0978s` (`-4.87%` / `+4.6 ms`, noise `1.63%`, `REGRESS` — Phase 2 is not invoked on `large-multi` since `large_queue.len() == 32 >= 16`; minor LTO layout/system drift, measured `0.094s` / `10,878 MiB/s` in the head-to-head run).

### Zstd Benchmark (`zstd-multi`, 32 × 32 MiB, 1 GiB, 26.52× Ratio)

Optional Zstd (method `93`) corpus generated with `python bench/generate.py --corpora zstd-multi` (`1024.0 MiB` uncompressed, `38.6 MiB` compressed via Python 3.14 `compression.zstd` level 3). Measured in [`docs/benchmarks/12-zstd-multi.json`](docs/benchmarks/12-zstd-multi.json) (`n=7`, 1 warmup, warm cache, 100% SHA-256 verified):

| Tool | Median Wall Time | Range | Noise | Throughput | Peak RSS | Speedup of `unzippy` |
|---|---:|---:|---:|---:|---:|---|
| **`unzippy` (default)** | **0.079s** | [0.078..0.091] | 0.91% | **12,887.0 MiB/s** | 52.5 MiB | **—** |
| `unzippy -t` | **0.029s** | [0.027..0.029] | 1.14% | **35,535.6 MiB/s** | 51.4 MiB | *(decode ceiling)* |
| `ripunzip` (2.0.3) | 0.100s | [0.097..0.103] | 1.76% | 10,218.0 MiB/s | 43.4 MiB | **1.26× faster** |
| `unzippy -j 1` (serial) | 0.484s | [0.465..0.494] | 1.26% | 2,116.4 MiB/s | 7.1 MiB | **6.09× faster** |
| `7z` (26.05) | 0.678s | [0.637..0.720] | 2.56% | 1,510.1 MiB/s | 10.1 MiB | **8.53× faster** |
| `tar` (bsdtar 3.8.9) | FAILED | — | — | — | — | `exit 1: Truncated zstd file body` |

*Info-ZIP `unzip 6.00` does not support Zstd (method `93`).*

## Releases & Packaging

Tagging `v*` triggers `.github/workflows/release.yml`, which builds, tests (on native runners), packages, and publishes prebuilt release archives with `SHA256SUMS.txt` for:

- `x86_64-pc-windows-msvc` (`.zip`)
- `x86_64-unknown-linux-gnu` (`.tar.gz`)
- `aarch64-apple-darwin` (`.tar.gz`)
- `x86_64-apple-darwin` (`.tar.gz`)

## Testing & Fuzzing

```sh
cargo clippy --all-targets -- -D warnings
cargo test
```

A `cargo-fuzz` harness lives in `fuzz/fuzz_targets/parse_plan.rs` (run on Linux with Rust nightly and `cargo fuzz run parse_plan`). Windows runs the same in-memory parser/planner entry point against malformed seeds via `fuzz_parse_plan_seeds_no_panic` in `tests/suite.rs`. GitHub Actions CI is configured in `.github/workflows/ci.yml` (Windows + Linux, a `ulimit -n 64` FD-clamping check, and a scheduled/`workflow_dispatch` Linux nightly `fuzz-smoke` job).

## Reproducing Benchmarks

```sh
python bench/generate.py
python bench/run.py --tools unzippy,unzippy-j1,unzippy-t,tar,7z,unzip --runs 7 --warmup 1
```

See [bench/README.md](bench/README.md) for `--compare`, cold-cache notes, and corpus definitions.
