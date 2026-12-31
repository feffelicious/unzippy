# CLI Reference, Guarantees & Tuning

This document holds the full command-line reference, safety guarantees, exit codes, and optional tuning knobs for `unzippy`. For a quick overview and benchmark charts, see the [README](../README.md).

## Syntax

```text
unzippy <ARCHIVE> [PATTERN]... [OPTIONS]
```

## Options

- **`-d <DIR>`:** Extract into `<DIR>` (default when omitted: auto-create `<archive_stem>/` in cwd; rejects unsafe stems like `.zip` or Windows `NUL.zip` with exit `2`).
- **`-l`, `--list`:** List archive entries (`Length`, `Method`, `Size`, `Cmpr`, UTC `Date`, `CRC-32`, `Name`) without decompressing or creating directories.
- **`-t`, `--test`:** Verify archive structure, Deflate/Zstd streams, sizes, and CRC-32 without writing files.
- **`-f`, `--overwrite`:** Atomically replace existing regular files via an exclusive sibling temp file (preserves external hard-link targets, handles read-only targets on NTFS, refuses symlinks/junctions/directories and self-archive overwrite).
- **`-P`, `--password <PW>`:** Password for encrypted archives (falls back to `UNZIPPY_PASSWORD`, an interactive hidden-echo TTY prompt with up to 3 attempts, or the native GUI prompt).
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

## Exit Codes

| Code | Meaning |
|---:|---|
| `0` | Success (all matching entries listed, verified, or extracted). |
| `1` | Runtime error: missing/unreadable archive, missing or wrong password on encrypted archives, I/O/write/close failure, existing file without `-f`, read-time LFH/overlap failure (entry > 0), corrupt/truncated/trailing compressed stream, CRC-32/HMAC/size mismatch, or `Ctrl-C`/`SIGINT`. |
| `2` | Invalid CLI usage or impossible resource/concurrency combination (e.g., conflicting `-l -t`, unsafe default stem, `--max-mem < 8 MiB`, explicit `-j` exceeding `--max-mem` or Unix `RLIMIT_NOFILE`). |
| `3` | Archive rejected during pre-write planning (corrupt/ambiguous EOCD/CD, bad entry-0 LFH, multipart, unknown/proprietary compression method, symlink/special entry, unsafe path, collision, file/dir conflict, limits exceeded, CD overlap, or `>1032:1` Deflate zip-bomb ratio). Zero output files or directories are created. |

## Supported Formats & Guarantees

- **Compression methods:** Stored (`0`), Deflate (`8`, barrier-free parallel), Deflate64 (`9`), BZip2 (`12`), LZMA (`14`), and Zstd (`93`, single and concatenated frames, parallel).
- **Encryption:** Legacy `ZipCrypto` and `WinZip AES-128 / AES-192 / AES-256` (`AE-1` & `AE-2` with verified HMAC-SHA1-80 authentication).
- **ZIP features:** ZIP64 archives & extra fields, data descriptors (bit 3), prepended SFX archives, UTF-8 (bit 11) and CP437 filenames, Extended Timestamp (`0x5455`), NTFS timestamps (`0x000a`), DOS local-time fallback, and Unix permission restoration (`mode & 0o777` & umask; setuid/setgid/sticky stripped).
- **Explicitly rejected on extract/`-t` (exit `3`):** Multipart/split archives, unknown/proprietary compression methods, symlinks and special filesystem entries (`creator_os` Unix/macOS). (`-l` lists all valid ZIP entries safely without decompressing.)
- **Intentional throughput trade-offs:** Only **file** mtimes are restored (no directory mtimes), and `fsync` is not called (all `write_all` and `close`/`CloseHandle` errors are checked before commit). On Linux, huge files (`>= 64 MiB`) use unlinked `O_TMPFILE` + `linkat` so even `SIGKILL` leaves zero partial/holey file on disk.

## Optional Tuning Environment Variables

- `UNZIPPY_PASSWORD=<PW>`: Default password for encrypted archives (equivalent to `-P`/`--password`).
- `UNZIPPY_SCHED=dirbatch|unrestricted|open<N>`: Override small-file scheduler (default: `dirbatch` on Windows, `unrestricted` on Unix; Linux uses a per-directory active-worker cap of `4` for small files).
- `UNZIPPY_POS_DEFLATE=auto|on|off`: Override positioned parallel Deflate writes (default `auto`: enabled on Windows ReFS, off on NTFS and Linux `ext4`).
- `UNZIPPY_DISABLE_BMI2=1`: Disable runtime-dispatched x86-64 BMI2 hot Deflate decoder/scanner paths.
- `UNZIPPY_MACOS_NOCACHE=1` / `UNZIPPY_MACOS_RDADVISE=1`: Opt-in macOS `F_NOCACHE` / `F_RDADVISE` I/O hints for archives/files `>= 64 MiB` (off by default).
- `UNZIPPY_PAR_DEFLATE=0|1`, `UNZIPPY_PAR_DEFLATE_MIN=<SIZE>`, `UNZIPPY_PAR_DEFLATE_MAX_RATIO=<N>`, `UNZIPPY_PAR_DEFLATE_DEBUG=1`: Parallel DEFLATE tuning & diagnostics.

## Testing, CI & Fuzzing

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --release
```

GitHub Actions CI (`.github/workflows/ci.yml`) runs `clippy -D warnings`, full tests, and release builds on **Windows**, **Linux** (including an `RLIMIT_NOFILE=64` clamping check and scheduled `cargo-fuzz` smoke test), and **macOS** (including building and verifying `Unzippy.app`). Tagging `v*` triggers `.github/workflows/release.yml` to publish installers and CLI archives with `SHA256SUMS.txt`.

## Reproducing Benchmarks

```sh
python bench/generate.py
python bench/run.py --tools unzippy,unzippy-j1,unzippy-t,tar,7z,unzip --runs 7 --warmup 1
```

See [bench/README.md](../bench/README.md) for `--compare`, extended corpora, and methodology details.
