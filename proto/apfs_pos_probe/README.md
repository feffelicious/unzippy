# M5.3 Standalone macOS APFS Positioned-Write Kill-Gate Probe

Per [`docs/plan-v3.md`](../../docs/plan-v3.md) (§4 & §7), this standalone zero-dependency C probe measures whether multi-handle `pwrite()` into a hidden sibling `.apfs_pos_probe.*.tmp` file published via `renameatx_np(..., RENAME_EXCL)` clears the **≥ 1.30×** kill-gate (`K=4` writers) on macOS APFS.

> **Owner approval required:** Even if this probe clears `≥ 1.30×`, integrating `M5.3` into `src/` requires explicit owner approval to relax the zero-leftover-after-`SIGKILL` guarantee to a hidden `.unzippy.*.tmp` file for fresh files (matching `-f` overwrite behavior).

## Apple M2 APFS Result: **HARD FAIL**

| Size | `K=1` seq `write()` | `K=2` `pwrite()` | `K=4` `pwrite()` | `K=8` `pwrite()` | Verdict (`K=4 >= 1.30×`) |
|---|---:|---:|---:|---:|---|
| **1 GiB** (`n=5`) | **0.4234s** (`2,418.4 MiB/s`) | 0.4736s (`0.89×`) | 0.4761s (`0.89×`) | 0.5127s (`0.83×`) | **FAIL** |
| **5 GiB** (`n=3`) | **2.4850s** (`2,060.4 MiB/s`) | 3.1689s (`0.78×`) | 3.3798s (`0.74×`) | 3.4885s (`0.71×`) | **FAIL** |

macOS stays on single-writer ordered extraction.

## Build & Run on macOS (Apple Silicon / Intel)

```sh
cd proto/apfs_pos_probe
cc -O3 -pthread main.c -o apfs_pos_probe

# 1 GiB total, 4 MiB chunks, median of 5 runs
./apfs_pos_probe /tmp 1024 4 5

# 5 GiB total (matching sksTradhojd04.zip scale)
./apfs_pos_probe /tmp 5120 4 5
```
