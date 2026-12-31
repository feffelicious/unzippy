# M5.1–M5.5 Standalone Kill-Gate Probes

Standalone Cargo crate (intentionally excluded from the root `Cargo.toml`) implementing Plan v3 §4 kill-gate probes:

- **`m5_1`** — Bounded `W`-macro-segment `-t` marker-clearance & streaming `zlib-rs` continuation probe.
- **`m5_2`** — Bijective dual-dictionary `libdeflate` oracle + AVX2 `_mm256_cmpeq_epi8` patch + `libdeflate_crc32` (with `0 B`, `1 B`, `32,767 B`, `32,768 B` edge tests).
- **`m5_4`** — Stage A candidate rejection instrumentation + AVX2 8-alignment header prefilter & `pcmpeqw` Stored prefilter probe.
- **`m5_5_hardkill`** *(Windows)* — `NtCreateFile` `AllocationSize` hard-kill EOF safety probe on ReFS and NTFS (`TerminateProcess` before `CloseHandle`).

(See [`proto/apfs_pos_probe/`](../apfs_pos_probe/README.md) for `M5.3`; `M5.6a/b` and `M5.7` are evaluated via isolated A/B tests against `bench/out_bins/unzippy-3c*`.)

## Usage

```sh
cargo build --release --manifest-path proto/m5_probes/Cargo.toml

# M5.1
./proto/m5_probes/target/release/m5_probes m5_1 bench/corpora

# M5.2
./proto/m5_probes/target/release/m5_probes m5_2 bench/corpora

# M5.4
./proto/m5_probes/target/release/m5_probes m5_4 bench/corpora

# M5.5 hard-kill EOF probe (Windows)
./proto/m5_probes/target/release/m5_probes m5_5_hardkill E:\Git\unzippy\bench\out_m55 C:\Users\felix\AppData\Local\Temp\unzippy-m55-ntfs
```
