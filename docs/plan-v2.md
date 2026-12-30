# unzippy v0.2+ Speed Roadmap: Prioritized Plan & Experimental Tracks

**Status:** Proposed (baseline: `v0.1.2`, commit `29adeee`).
**Scope:** Implementation plan only; no code changes yet. All estimated gains below are **targets for A/B gating**, not measured results.

## Goal & Constraints

Push `unzippy` extraction and verification (`-t`) speed further across Windows, macOS, and Linux, ranked by expected real-world gains while keeping room for clearly isolated experimental/R&D tracks.

**Non-negotiable invariants (from [`docs/plan.md`](plan.md)):**
- Always-on integrity: CRC-32, confirmed stream end, exact compressed and uncompressed byte counts.
- Pre-write path/index safety: containment, collision checks, overlap rejection, and `1032:1` Deflate zip-bomb cap.
- Strict bounded memory (`--max-mem`, `--max-index-mem`) and strictly single-threaded `-j 1` control baseline.
- Default destination when `-d` is omitted stays `<archive_stem>/`. No `fsync`, no directory mtimes. Supported methods remain Stored (`0`), Deflate (`8`), and Zstd (`93`).
- Every speed change is A/B benchmark-gated (`bench/run.py --compare`) against `29adeee` and the preceding accepted commit with reproducible corpora and zero unresolved regressions.

## Key Code & Measurement Findings (at `29adeee`)

1. **Bug — `allow_par_deflate` disables itself globally:** `src/extract.rs:394-397` requires `plan.large_queue.len() < mem_plan.workers`, and `src/plan.rs:14,406` puts every file `> 4 MiB` into `large_queue`. One 5 GiB file alongside `workers` files of 5 MiB silently decodes the 5 GiB file serially (on the 2-file MacBook Air archive, serial `-t` was `17.13s` vs `4.37–4.98s` parallel, though the mixed-archive cost must be measured directly on `huge-plus-many`).
2. **Bug — `--max-mem` is unenforced for parallel DEFLATE:** `src/extract.rs:984,1178` passes the entire `pool.cap()` without reserving from `SharedBudgetPool`. Multiple concurrent huge entries can each spawn `workers` threads and claim `pool.cap()`. Within one call, `prefix: Vec<u16>` (`src/parallel_deflate.rs:1528`), `comp_buf`, `inflate_in`, `splits`, and recycled writer buffers exceed the naive formula.
3. **Bug — process-wide `umask` race on Unix:** `src/fs/unix.rs:589-592` calls `libc::umask(0)` and restores it per file across parallel threads. Concurrent workers can leave `umask == 0`, creating overly permissive files.
4. **Bug — unchecked `prefix` marker index:** Phase 2 validates `win_dist <= tail_len` only for `tail_u16` (`src/parallel_deflate.rs:1890`), whereas Phase 3 indexes `win[wlen - win_dist]` directly (`src/parallel_deflate.rs:1798`). A true boundary reached after `< 32 KiB` of total output (e.g., crafted archive with `> 128 KiB` of empty Stored blocks) followed by an out-of-range back-reference *earlier* than the final 32 KiB tail can panic. Because release builds set `panic = "abort"` (`Cargo.toml:45`), `FileGuard` cleanup does not run and a partial file can remain.
5. **Windows `-t` uses `DirBatch`:** `src/extract.rs:39-46,607` disables work-stealing even during `-t` verification when no files are written, forcing one worker to drain an entire flat directory.
6. **Redundant copies & zero-fills:** `inflate_bit_range` (`src/parallel_deflate.rs:904`) copies each chunk from `comp_buf` into `inflate_in` (~5.22 GiB `memcpy` on `sksTradhojd04.zip`). Note that `4 MiB` (`TARGET_CHUNK_UNCOMP_BYTES`) is the nominal *uncompressed* target; the compressed target ceiling is `8 MiB` (`MAX_CHUNK_COMP_BYTES`, `src/parallel_deflate.rs:16-17`), and actual compressed intervals can exceed it when splits are missed or removed. `src/extract.rs:881,901` calls `pair.comp.resize(..., 0)` / `pair.out.resize(..., 0)` before overwriting them.
7. **Unmeasured hot-path splits:** There is no counter today for marker bytes vs `libdeflate`-direct/handed-off bytes, barrier idle time, writer backpressure, or per-child Unix RSS/CPU time. Multi-file large archives (`large-multi` `-t` `45.2 GiB/s`, `zstd-multi` `12.9 GiB/s` extract) are near RAM/NVMe throughput on the Windows host. On Windows small files, there is a large extract-vs-verify wall-time gap (`small-flat` `1.150s` vs `-t` `0.103s`), but profiling is needed to separate NTFS metadata, Defender `OnAccess`, and close/timestamp costs.

---

## Priority Overview

| Tier / ID | Item | Target Workload | Est. Gain | Platforms | Memory / Safety | Size | Risk |
|---|---|---|---|---|---|---|---|
| **M0** | Measurement, debug counters, new corpora, I/O probe | All decisions | Unblocks tuning | All | Read-only / harness | S | Low |
| **M1.1** | Fix Unix `umask` race (`src/fs/unix.rs`) | Unix correctness | Bug fix | Unix | Restores mode safety | XS | Low |
| **M1.2** | Bounds-check `prefix` marker distances (`src/parallel_deflate.rs`) | False-split safety | Crash fix | All | Prevents abort/partial file | XS | Low |
| **M1.3** | Real `SharedBudgetPool` admission + hard `comp_buf` cap (paired w/ M2.1) | Concurrent huge entries | Restores `--max-mem` | All | Enforces `--max-mem` | M | Low-Med |
| **M1.4** | Per-entry admission (`par_deflate` + `overlap`) + helper reservation | Huge file + many >4 MiB files | **1–3×** *(ceil. 4×)* | All | Bounded slots & FDs | M | Med |
| **M1.5** | Dedicated `-t` scheduler (drop `DirBatch` in verify) | Windows flat small-file `-t` | **20–60%** `-t` *(low conf.)* | Windows | Zero writes, same cap | S | Low |
| **M1.6** | `libdeflate` spare-capacity output (Zstd/reads stay init.) | Medium whole-buffer entries | **0–10%** | All | Exact length check | S | Low-Med |
| **M1.7** | Sweep `DEFAULT_PARALLEL_DEFLATE_MIN_COMP` (`4/8/16/32 MiB`) | Single `20–100 MiB` files | **1–3×** *(low conf.)* | All | Permit-bounded | XS | Low |
| **M2.1** | Zero-copy in-place dict/align/sentinel + Stage A parse reuse | Low-ratio huge Deflate | **3–12%** *(ships on `FLAT`)* | All | Drops `inflate_in` copy | S-M | Low |
| **M2.2** | Independent Stored-start chunk bypass + safe Resolve skip | 2%-compressed huge Deflate | **1–3%** *(fold into M2.5)* | All | Verified tail contract | M | Low-Med |
| **M2.3** | Bounded high-ratio `-t` trigger (`ratio * 128 KiB <= cap/2`) | `>16×–64×` single huge `-t` | **1–2.5×** *(after M3.1)* | All | `1032:1` bomb cap intact | S | Low |
| **M2.4** | Parallel Stored + block-walked Zstd (`93`) + bounded Zstd DCtx | Huge Stored / multi-frame Zstd | **1–4×** `-t` *(ceil. 8×)* | All | Global Zstd `WindowLogMax` | M | Low-Med |
| **M2.5** | Barrier-free sliding window + pipelined Stage A + late join | Any huge Deflate (esp. cold) | **5–25%** *(barrier-gated)* | All | Permit-bounded ring | M-L | Med |
| **M3.1** | Sparse-marker `Vec<u8>` + optional 12-bit compound decoder | Long-chain text (`single-huge-real`) | **1.2–2×** `-t` | All | **-40–50%** marker RSS | M | Med |
| **M3.2** | Parallel positioned writes (`OVERLAPPED` / `pwrite`) | Huge single-file extract | **0–35%** *(probe-gated)* | Win/Unix* | Unpublished/disp. EOF guard | M | Med-High |
| **M3.3** | Multi-LFH read coalescing + batch-held parent handle | Small-file `-t` & deep trees | **0–20%** `-t`, **0–10%** ext | All | Bounded read buffer | M | Low-Med |
| **M3.4** | OS I/O & scheduler tuning (Win/macOS `F_NOCACHE`/Linux `io_uring`) | Platform-specific | **0–35%** *(per OS)* | Per OS | Opt-in / OS-gated | S-L | Low-Med |
| **M3.5** | LLVM PGO + `clang-cl` for C codecs | All CPU decode | **0–12%** | All / Win | Build-only | S | Low |
| **M4.1** | Entropy micro-probe auto-tuner | Mixed real-world huge zips | **0–15%** outliers *(est.)* | All | `<1 MiB` sample | S | Low |
| **M4.2** | Untrusted seek-index sidecar (verified dict hints, opt-in) | Repeated verify/extract | Unknown; skips Stage A/markers | All | ~32 KiB/split disk (~42.5 MiB/1,360); plaintext data leak risk | M | Med-High |
| **M4.3** | Patched `libdeflate` bit-offset/dict/stop API | All Deflate streaming | **0–8%** *(est., unmeasured)* | All | Removes align/sentinel; fork risk | L | High (fork) |
| **M4.4** | Block cloning (`FICLONE` / `FSCTL_DUPLICATE_EXTENTS`) | Aligned huge Stored on CoW FS | Unknown; I/O-bound *(niche)* | Linux/ReFS | Always-on CRC read still required | S-M | Low |
| **M4.5** | Apple Silicon Metal GPU DEFLATE (`--features metal`) | M-series huge Deflate `-t` | **1–2.5×** *(prototype-gated)* | macOS ARM | Zero-copy shared RAM; CPU fallback | L | High |

*\*M3.2 enables out-of-order writes on each Unix filesystem only after a verified unpublished-file publication protocol exists for that filesystem.*

*All ranges include conservative low ends (`0%` / `1×`) pending M0 profiling; upper multiples are ceilings, not additive forecasts.*

---

## Milestone 0: Measurement, Corpora & Probes (Do First)

- **`bench/run.py`:**
  - Add symmetric baseline/candidate support for `-t`, `-j 1`, explicit `-j N`, and `-f` (currently `UNZIPPY_BASE_EXE` only runs extraction, `bench/run.py:123-130`).
  - Register `single-huge-real`, `zstd-multi`, and all new corpora in `ALL_CORPORA` (`bench/run.py:32-42`) and fail loudly if a required gate corpus is missing.
  - Add a macOS `purge` branch to `_drop_caches()` (`bench/run.py:222-227`) instead of writing `/proc/sys/vm/drop_caches` on all POSIX hosts.
  - **Fail-closed comparison verdicts (`bench/run.py:234-248,379-452`):** Treat any runtime error, unequal or insufficient paired sample count, missing required verification, or missing required corpus as an explicit **non-promotable failure** (never compute `GAIN`/`REGRESS` from partial samples or call `median` on an empty list). Even with `--warmup 0`, verify at least one successful output per writing tool outside timing (unless `--no-verify` is explicitly requested for non-gate runs). Add harness tests covering first-run failure, late failure after successful pairs, and repeated runs.
  - Record **per-child** RSS on Unix via `wait4` (`ru_maxrss`, normalizing macOS bytes vs Linux KiB) or a fresh per-invocation wrapper process — **never** cumulative `getrusage(RUSAGE_CHILDREN)` across runs — and validate by alternating known large and small allocations. Record process CPU time on all OSes, build flags, OS/filesystem/Defender/cache state.
  - Keep fresh extraction and identically prepopulated `-f` overwrite runs strictly separate.
  - Support `--archive <PATH>` for testing private real-world archives without committing them.
- **`src/parallel_deflate.rs`, `src/extract.rs`, `src/fs/*` (opt-in debug counters under `UNZIPPY_PAR_DEFLATE_DEBUG=1` / `--stats`, zero overhead when off):**
  - Emit marker-decoded bytes vs direct/`libdeflate`-handed-off bytes, Stored-start chunk count, per-wave max vs median decode time, barrier wait time, writer backpressure/stall time, Stage A read/scan/rejection-stage time, resolve time, recoveries, actual peak retained bytes, and **parallel/overlap admission-reason counters** (method, `comp_size`, ratio, granted cap, worker/helper slots, permit denied).
  - Emit Windows per-operation file timings (**create, write, set-time, close**) on `small-flat` and `flat-medium` so M0 decides whether Windows small-file work (M3.4) moves earlier.
  - Use **marker-byte share** and **barrier wait %** to confirm ordering of M2.5 vs M3.1.
- **`bench/generate.py` — add reproducible corpora:**
  - `huge-plus-many`: 1 × 512 MiB realistic Deflate (`~6.5×`, `~79 MiB` compressed) + 40 × 5 MiB realistic Deflate neighbors (`~6.5×`, `~0.77 MiB` compressed each / `~31 MiB` total; tests M1.4; assert dominance predicate and derive expected `H` from actual generated compressed sizes).
  - `huge-plus-many-high-ratio`: 1 × 512 MiB `~34×` Deflate (`~15 MiB` compressed) + 40 × 5 MiB neighbors in **two** variants — realistic (`~6.5×`, `~31 MiB` total compressed) and barely compressible (`~1×`, `~200 MiB` total compressed) — testing `spare_cores_overlap` dominance on `uncomp_size` in M1.4.
  - `huge-plus-20k-small`: 1 × 256 MiB Deflate + ~20,000 small files (tests M1.4 helper sizing and slot release before the small-file phase).
  - `three-large-plus-20k-small`: 3 × 5 MiB Deflate (`< min_comp`) + ~20,000 small files (tests M1.4 Step 4 assigning leftover `free_slots` to small-file outer workers in both extract and `-t`).
  - `equal-huge-plus-sidecars`: 5 equal huge `.tif`-like entries + 5 × ~100 B sidecars (for 8 threads), and 10 + 10 (for 16 threads) (tests M1.4 Rule 2 ignoring tiny sidecars).
  - `multi-huge`: 4 × 64 MiB compressed entries (tests M1.3).
  - `workers-equal-huge`: `N` equal entries (`N = logical_cpus`, e.g., 16 on the Windows host), each `>= 32 MiB` compressed (verifies M1.4 leaves every worker on a whole entry with zero marker overhead).
  - `workers-half-equal-huge`: `max(2, N / 2)` equal entries (e.g., 8 on 16 threads), each `>= 32 MiB` compressed (tests M1.4 Rule 2 + M1.3 budget sharing).
  - `single-medium-20m-100m`: single files of `20`, `50`, and `100 MiB` uncompressed (`< 32 MiB` compressed, tests M1.7).
  - `huge-incompressible`: 256 MiB ~2%-compressed Deflate (`BTYPE=00` + Dynamic, mirrors `sksTradhojd04.tif`).
  - `single-huge-100x`: **rejection control** — enlarge to `>= 4 GiB` uncompressed (`~40 MiB` compressed, above `DEFAULT_PARALLEL_DEFLATE_MIN_COMP`) or run with `UNZIPPY_PAR_DEFLATE_MIN`, verifying via admission-reason counters that the ratio guard (not the size check) rejects parallel decode; note that at `16 MiB` max cap and `128 KiB` min input, `64×` is the maximum qualifying ratio (`100×` needs `25 MiB` cap). Add companion fixtures just below, equal to, and above the actual granted-cap boundary for M2.3.
  - `stored-huge`: 1 × 1 GiB Stored (tests M2.4).
  - `five-stored-large`: 5 × 200 MiB Stored (tests M1.4 Step 3b overlap-writer grant on 8 threads when no entry is parallel-DEFLATE-eligible).
  - `zstd-multiframe-huge`: 1 × 1 GiB concatenated Zstd frames (tests M2.4).
  - Note: keep synthetic results labeled separately from real-world archives; run cold-cache tests separately when elevated cache eviction is available (`RAMMap -Et` on Windows, `purge` on macOS, `drop_caches` on Linux).
- **Create Windows I/O probe (`proto/winio_probe.py`):**
  - Implement and run a standalone probe testing the exact proposed **asynchronous `FILE_FLAG_OVERLAPPED`** multi-handle design: durable `OVERLAPPED`/buffer ownership, pending completion and partial-write handling, cancellation/drain, exact `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` + `SetFileInformationByHandle(FileDispositionInfo)` sequence across all handles, forced termination with holes outstanding (confirming no deceptive partial file remains), successful commit, and failed overwrite rollback. Keep a synchronous offset-handle variant separately for comparison. Also test whether unprivileged `FILE_FLAG_NO_BUFFERING` open evicts cached pages.

---

## Milestone 1: Correctness Bugs & Immediate High-ROI Fixes

### M1.1 — Fix Process-Wide `umask` Race (`src/fs/unix.rs:589-592`)
- Capture `umask` **per extraction** before spawning worker threads and pass it through the destination state (`DestFs`) — **never** cache it in a process-global `OnceLock<u32>` (which returns stale permissions if a library caller changes `umask` between `run()` invocations). Never call `libc::umask(0)` concurrently from workers. Document that POSIX `umask()` itself is process-global so concurrent library callers must not mutate it mid-capture.
- Add an isolated child-process test running two sequential `run()` calls with different masks (`022` then `077`) on an archived `0666` file, verifying `0644` then `0600`.
- Ships on correctness alone.

### M1.2 — Bounds-Check `prefix` Marker Distances (`src/parallel_deflate.rs:1794-1801`)
- Track `max_win_dist: u16` during `decode_chunk_markers` (0 if no markers emitted).
- In Phase 2 (main thread), reject any chunk whose `max_win_dist as usize > tail_len` *before* committing it (same recovery path as `tail_u16` mismatch at `:1890`).
- Keep a checked lookup / fallback error in Phase 3 as defense-in-depth (no unchecked `win[wlen - win_dist]` indexing, preventing `panic = "abort"` from bypassing `FileGuard`).
- Add **two** regression tests:
  1. A deterministic engine-level unit test calling the decoder with the intended split supplied directly (`> 128 KiB` compressed empty Stored blocks yielding `tail_len < 32 KiB`, followed by a valid boundary whose first block references a distance beyond `tail_len` and then emits `>= 32 KiB` of clean output), asserting that the invalid prefix hits the Phase 2 bounds check and returns a clean error without panicking.
  2. A separate end-to-end test overriding `whole_buffer_cap = 0` and `parallel_deflate_min_comp` with sufficient compressed bytes and `>= 2` discovery targets, asserting exit `1` and zero leftover partial files.

### M1.3 — Real `SharedBudgetPool` Admission & Slot Lifecycle (`src/extract.rs:984,1178`, `src/codec.rs`, `src/parallel_deflate.rs`)
- **Land M2.1's `inflate_in` removal before or together with M1.3**, and bound `prefix + body` per slot to one chunk's output (avoid charging full `c` for both `prefix` and `body` separately). Otherwise charging `96c` + `comp_buf` + `inflate_in` on 16 threads / 500 MiB pool collapses `c` to `~3.9–5.0 MiB` (`< 2×` the `4 MiB` target chunk), triggering `MAX_WAVE_RECOVERIES = 32` and serial fallback.
- **Prerequisite slot allocator & joint lifecycle (shared with M1.4):** Introduce the atomic compute-slot tracker (`outer_active`, `helper_active`, `overlap_writers`, plus FD/handle count against `RLIMIT_NOFILE`) and joint `(H, BudgetPermit)` reservation handle in M1.3 so M1.3 has zero forward dependency on M1.4. M1.3 provides the slot-count interface (defaulting to today's eligibility policy); M1.4 adds dominance, Rule 2, and overlap policy on top.
- Add an **evicting, shrink-capable** `SharedBudgetPool::try_acquire_permit_range(min_bytes, max_bytes)` (reusing the idle-eviction loop from `try_acquire` at `src/codec.rs:343-370`, unlike the current all-or-nothing `try_acquire_permit` at `:396-402`).
- **Conditional headroom & explicit per-entry share:** Reserve `headroom = min(64 MiB, pool.cap() / 4)` **only** when other non-huge pool-using entries exist in the plan (single-file archives such as `single-huge-real` keep the full pool). For an entry granted `H` helpers out of `workers = mem_plan.workers` (`1 + H` active compute slots), request `max_bytes = (pool.cap() - headroom) * (1 + H) / workers` so the first huge entry cannot starve concurrent peers into serial fallback. Reserve memory permit and helper slots **together**; if the permit is denied or returns `FallbackToSerial`, release `H` immediately.
- **Hard compressed-range cap per slot:** Derive a permit-backed `max_comp_read` per slot (including M2.1 front headroom + rear sentinel tail space) and check every actual compressed interval **before** resizing `comp_buf` (`src/parallel_deflate.rs:1646-1660`), including after split removal during recovery (`:2037-2040`). If an interval exceeds `max_comp_read`, either subdivide within a bounded search or fall back/resume serially from `verified_bit` (never allocate an unbounded `comp_buf`).
- Derive `target_chunk_uncomp` from the granted permit while keeping `max_chunk_out_bytes >= 2× nominal`, counting actual `Vec` capacities (`prefix: Vec<u16>`, `comp_buf` + headroom/tailroom, `out`/`body`, recycled writer wave, reader scratch, codec contexts, split tables). Shrink `wave_workers`/`batch_size` or fall back cleanly to bounded streaming if even `min_bytes` is unavailable.
- Release permits on completion, error, and cancellation. Split memory tests into two distinct checks:
  1. **Forced-concurrency parallel test** (sufficient workers and `--max-mem` to satisfy `min_bytes` for multiple concurrent entries simultaneously): assert actual concurrent `parallel_deflate` participation, peak live allocation vs granted permits, `worker_baseline + pool_peak <= --max-mem`, cancellation, repeated checkout, and post-error release, plus a **sparse-split + repeated-merge** test verifying `comp_buf` never exceeds `max_comp_read`.
  2. **Tight-cap fallback test** (like existing `tests/suite.rs:664-686` with `Some(4)` and `8 MiB`): assert clean fallback and `worker_baseline + pool_peak <= --max-mem`.
- **Gate nuance (consistent with M1.4 & Validation):** `single-huge-real`, `huge-incompressible`, and `workers-equal-huge` (serial, zero markers) must show zero regression vs `29adeee`. Concurrent parallel huge corpora (`multi-huge`, `workers-half-equal-huge`, `equal-huge-plus-sidecars`) are **budget-capped**: total `baseline + pool <= --max-mem` is mandatory, and any slowdown strictly attributable to capping previously oversubscribed memory is reported explicitly rather than silently bypassed.

### M1.4 — Per-Entry Parallel-DEFLATE & Overlap Admission Policy (`src/extract.rs:387-397`, `src/plan.rs:14,406`)
- Replace archive-global `plan.large_queue.len() < mem_plan.workers` for **both** `allow_par_deflate` (`src/extract.rs:394-397`) and `spare_cores_overlap` (`:387-393`) with per-entry policy using M1.3's joint `(H, BudgetPermit)` allocator (matching today's fixed-size barrier `Barrier::new(wave_workers + 1)` at `src/parallel_deflate.rs:1546`, with dynamic late joining deferred to M2.5).
- Let `W = mem_plan.workers` throughout (never the entry-clamped local `workers` at `extract.rs:364`). Guard `if W < 2`, run strictly serially with zero helpers and no overlap.
- **Active-compute slot accounting (sleeping coordinator is NOT charged a compute slot):** While `wave_workers` decode, the coordinator sleeps at the barrier (`src/parallel_deflate.rs:1849-1850`) and does not compete for a CPU core. Track the coordinator and writer **always** for FDs (`RLIMIT_NOFILE`) and memory, and count **active compute slots** as:
  - In `-t` (`skip_write`): `wave_workers = 1 + H` (`1` entry compute slot + `H` helpers), so parallel decode requires **`H >= 1`** (`>= 2` compute slots; single huge entries keep `wave_workers = W`, matching `v0.1.2` including `W = 2` and `W = 8`).
  - In extract (`!skip_write`): default `writer_cost = 0` (`wave_workers = 1 + H`, `min_useful_H = 1`, matching `v0.1.2` `src/extract.rs:398-402` and `parallel_deflate.rs:1492`). If M0's writer-stall counter shows writer contention warrants charging `writer_cost = 1`, switch to `wave_workers = H` with `min_useful_H = 2` (`>= 3` compute slots).
- **Eligibility & snapshot rule:** Snapshot `large` (unclaimed `large_queue` entries `> 4 MiB`, including candidate itself — **never** tiny sidecars) and `other_small` (count and total bytes) at launch. Reserve parallel helpers **only** for entries passing the **full** parallel eligibility check (`method == 8`, `comp_size >= min_comp`, ratio guard; plus M2.4 Stored/Zstd rules once landed).
- **Deterministic 4-step launch allocation (single decreasing budget, complete partition, no idle slots):**
  Let `has_sig_small = (other_small_count >= 64) || (other_small_bytes >= 1 MiB)`. Initialize `reserved_total = 0`, `step1_reserved = {}`, `step1_forced_serial = {}`, and `permit_denied = {}`. Use `writer_cost` consistently for both parallel-DEFLATE writers and overlapped-streaming writers (default `0` for `v0.1.2` parity; M0's writer-stall counter decides whether to switch to `1`).
  1. **Step 1 — Dominant entries (Rule 1, single decreasing compute-slot budget):**
     - **Phase 1a — Overlap-dominant streaming entries (`!skip_write` and `uncomp_size > whole_buffer_cap`):** Only entries expected to stream (`> 16 MiB` at `src/codec.rs:14`) may reserve an overlap writer, so whole-buffer entries like `5 MiB` files never hold unused writer slots. Collect ineligible streaming `large` entries passing `entry.uncomp_size > 2 * (total_large_uncomp - entry.uncomp_size) / (W - 1)` (sorted by `uncomp_size` descending, ties by entry index), since overlapped streaming hides output write latency proportional to uncompressed bytes. Let `overlap_cost = 1 + writer_cost` (`1` slot at default `writer_cost = 0`, `2` slots if `writer_cost = 1`). For each candidate, set `min_outer_cand = 1` if `has_sig_small || large.len() > step1_reserved.len() + 1`, else `0`. If `reserved_total + overlap_cost <= W.saturating_sub(min_outer_cand)` and `RLIMIT_NOFILE` allows, reserve `1` dedicated overlap-writer slot (`reserved_total += overlap_cost`, insert into `step1_reserved`). Otherwise leave it for `other_large`.
     - **Phase 1b — Parallel-dominant eligible entries:** Collect remaining `large \ step1_reserved` entries that pass the full parallel eligibility check AND `entry.comp_size > 2 * (total_large_comp - entry.comp_size) / (W - 1)` (sorted by `comp_size` descending, ties by entry index). Set `min_outer = 1` if `has_sig_small || large.len() > step1_reserved.len() + par_candidates.len()`, else `0`, and compute **`par_budget = W.saturating_sub(reserved_total).saturating_sub(min_outer)`**.
       - **Bounds guard before clamping:** If **`par_budget < 1 + min_useful_H`** (condition **true** — e.g., `W = 2` with `>= 64` small files, or `W = 3` with `writer_cost = 1` and `min_outer = 1`), skip parallel reservation for those candidates and insert them into **`step1_forced_serial`** (never call `clamp` with `lower > upper`, and exclude `step1_forced_serial` from Step 3a so their serial fallback is preserved).
       - Otherwise (`par_budget >= 1 + min_useful_H`): for one candidate, compute `target = round(W * entry.comp_size / total_large_comp).clamp(1 + min_useful_H, par_budget)`, reserve `H = target - 1` (`reserved_total += target`, insert into `step1_reserved`). For multiple candidates, allocate `par_budget` proportionally by `comp_size` (floor + largest fractional remainder, ties by entry index), dropping the smallest-share candidate (leaving it unreserved for `other_large`) and re-running if any receives `< 1 + min_useful_H`. Record any candidate whose M1.3 permit fails in **`permit_denied`** (leaving it unreserved for `other_large`).
     - **Invariant before Step 2:** assert `reserved_total <= W`.
  2. **Step 2 — Unreserved `large` entries & outer workers (`claimed_outer_slots` defined explicitly):** Define **`other_large = large \ step1_reserved`** — every `large` entry without a successful Step 1 reservation (ineligible dominants in `-t`, bounds-guard / dropped candidates, permit denials, and non-dominant large entries), guaranteeing a complete partition where every entry is processed exactly once. Compute `avail = W.saturating_sub(reserved_total)`, **`other_outer = other_large.len().min(avail)`** (`0` when `other_large` is empty — all small-entry workers are assigned solely in Step 4, avoiding double-counting), and **`free_slots = avail.saturating_sub(other_outer)`**.
  3. **Step 3 — Idle slots (Rule 2, `other_large` only):**
     - **3a — Parallel helper distribution:** While `free_slots > 0`, collect parallel-eligible entries in `other_large \ (step1_forced_serial ∪ permit_denied)`; if empty, exit Step 3a (proceeding to Step 3b). Distribute `free_slots` proportionally to `comp_size` (floor + largest fractional remainder, ties by entry index), dropping the smallest-share entry to `H = 0` and re-running if any gets `H < min_useful_H`. Record any entry whose joint M1.3 permit is denied in `permit_denied` (it keeps its serial outer slot and is not retried in this allocation). Subtract granted `H` from `free_slots`; **if a pass grants zero helpers, break out of Step 3a immediately** so Step 3a always terminates in bounded passes and passes unused slots onward.
     - **3b — Leftover overlap-writer grant (single bounded pass):** In `!skip_write`, if `free_slots > 0`, make **one bounded pass** over distinct remaining ineligible streaming entries in `other_large` (`uncomp_size > whole_buffer_cap`, not already given a writer, not previously denied a writer permit in this allocation). Attempt each writer reservation at most once (subject to `RLIMIT_NOFILE` and stopping early if `writer_cost == 1 && free_slots == 0`): on success, decrement `free_slots` by `writer_cost`; on permit denial, continue serially without retrying. After exhausting candidates, proceed directly to Step 4.
  4. **Step 4 — Small-file outer workers:** Assign any remaining `free_slots` to small-file outer workers: `small_outer = free_slots.min(other_small_count)`, `free_slots -= small_outer`. **Invariant:** no compute slot stays idle while unclaimed entries remain (unless bounded by `RLIMIT_NOFILE` or memory permits), and small entries are never counted in both Step 2 and Step 4.
- **Release & priority:** Reserve `H` (or an overlap-writer slot) and M1.3's memory permit together; **immediately release `H` and any overlap-writer slot back to the outer worker pool** when the entry finishes, succeeds on whole-buffer admission without streaming, returns `FallbackToSerial`, or has its permit denied, so remaining queues (e.g., 20k small files in `huge-plus-20k-small`) run with all `W` workers. Whole-entry work retains priority over helper work.
- **Expected allocations & tests (default `min_useful_H = 1`, `writer_cost = 0`):**
  - 1 huge + 0–1 tiny sidecar: `W = 1` → serial; `W = 2` → `H = 1` (`wave_workers = 2`); `W = 3` → `H = 2` (`wave_workers = 3`); `W = 8` → `H = 7` (`wave_workers = 8`, zero regression vs `v0.1.2`).
  - Bounds-guard cases: `W = 2` with `63` tiny neighbors (`has_sig_small = false`, `par_budget = 2` → `H = 1`, `wave_workers = 2`) vs `64` tiny neighbors (`has_sig_small = true`, `par_budget = 1 < 2` → `step1_forced_serial`, `other_outer = 1`, Step 4 `small_outer = 1`, no `clamp` panic); `W = 2` with several `5 MiB` neighbors (serial outer); `W = 3` with `writer_cost = 1` and `64` tiny neighbors (`par_budget = 2 < 3` → `step1_forced_serial`, `other_outer = 1`, Step 4 `small_outer = 2`).
  - Mixed dominant codecs (`O55`/`O56` budget tests, both entry orders, plus persistent permit-denial variation): with default `writer_cost = 0`, `W = 8` with `128/128 MiB` eligible + `15/512 MiB` high-ratio in extract → Phase 1a grants `1` compute slot to overlap entry (`overlap_cost = 1`), Phase 1b grants `par_budget = 7` (`H = 6`) to eligible entry (`reserved_total = 8 <= 8`; with `writer_cost = 1`, `2 + 6 = 8`); `W = 16` with `256/1024 MiB` eligible + `~5/512 MiB` high-ratio → Phase 1a grants `1`, Phase 1b grants `15` (`H = 14`, `reserved_total = 16 <= 16`; with `writer_cost = 1`, `2 + 14 = 16`). Under persistent M1.3 permit denial (e.g., pool below `12 MiB`), the parallel entry is recorded in `permit_denied`, Step 3a terminates in bounded attempts with zero retries, it completes once serially in `other_large`, and unused slots pass to Step 3b/Step 4.
  - `three-large-plus-20k-small` (`3 × 5 MiB < min_comp` and `<= whole_buffer_cap` + ~20k small, `W = 16`, extract & `-t`): Phase 1a skips all three (`5 MiB <= 16 MiB`), `reserved_total = 0`, `other_outer = 3`, Step 3a/3b empty, Step 4 `small_outer = 13` (16 total active workers, zero regression vs `v0.1.2`).
  - `five-stored-large` (`5 × 200 MiB` Stored, `W = 8`, extract): Phase 1a false, `other_outer = 5`, `free_slots = 3`, Step 3a empty, Step 3b makes one bounded pass over the 5 streaming Stored entries (granting overlap writers as memory/FDs allow; test both successful zero-cost grants with small files waiting and persistent writer-permit denial proceeding straight to Step 4).
  - `9` small files (no large files, `W = 16`): `other_outer = 0`, `free_slots = 16`, Step 4 `small_outer = 9` (no double-counting).
  - `huge-plus-many` (1 × `~79 MiB` comp + 40 × `5 MiB` at `~6.5×` = `~31 MiB` total comp, `W = 16`): Step 1b gives `target = round(16 * 79 / 110) = 11` (`H = 10`, `wave_workers = 11`), `other_outer = 5`, `free_slots = 0` (asserted from actual generated compressed sizes).
  - `huge-plus-many-high-ratio` (1 × `512 MiB` at `~34×` + 40 × `5 MiB` realistic or barely compressible, `W = 16`, extract): Phase 1a evaluates `uncomp_size` (`512 > 2 * 200 / 15 = 26.7`), reserves `1` overlap writer (`overlap_cost = 1` compute slot at `writer_cost = 0` → `other_outer = 15`; `2` compute slots at `writer_cost = 1` → `other_outer = 14`).
  - `huge-plus-20k-small` (1 huge + ~20k small, `W = 16`): `min_outer = 1`, huge gets `H = 14` (`wave_workers = 15`), `other_outer = 0`, Step 4 gives `small_outer = 1`, and all `15` slots return on completion so 20k small files use all `16` workers.
  - `equal-huge-plus-sidecars`: `5 + 5` on `W = 8` → `other_outer = 5`, `free_slots = 3` → 3 entries at `H = 1` (`wave_workers = 2`), 2 serial; `10 + 10` on `W = 16` → `other_outer = 10`, `free_slots = 6` → 6 entries at `H = 1`, 4 serial.
  - `workers-half-equal-huge` (8 equal on `W = 16`): all 8 get `H = 1` (`wave_workers = 2`).
  - 15 equal on `W = 16`: `other_outer = 15`, `free_slots = 1` → 1 entry at `H = 1` (`wave_workers = 2`), 14 serial.
  - `workers-equal-huge` (16 equal on `W = 16`): `other_outer = 16`, `free_slots = 0` → all 16 serial (zero marker overhead).
  - **Exactly-once scheduling assertions:** empty archives, single high-ratio `-t`, Stored `-t`, Zstd `-t`, 1 high-ratio + 20k small `-t` (`other_outer = 1`, Step 4 `small_outer = 15`), mixed dominant codecs, and persistent permit-denial runs (verifying bounded attempts and every entry processed exactly once).

### M1.5 — Dedicated `-t` Verification Scheduler (`src/extract.rs:39-46,606-615`)
- On Windows, `-t` creates zero files, so `DirBatch` provides no NTFS lock benefit and forces one worker to drain an entire flat directory (`small-flat`, `flat-medium`).
- Switch `-t` default to `SchedMode::Unrestricted` and skip `DirOpenGate`.
- A/B test contiguous claims of 8 / 32 / 64 entries (with byte cap) to preserve LFH read locality while keeping atomics cheap. Strictly preserve `-j 1`.

### M1.6 — `libdeflate` Spare-Capacity Whole-Buffer Output (`src/extract.rs:881,901`, `src/codec.rs:110`)
- Split `libdeflate` output from Zstd and archive reads:
  - For `METHOD_DEFLATE` in the pooled whole-buffer path, call `LibdeflateDecoder::decompress_into_vec` directly into `pair.out` spare capacity (eliminating `pair.out.resize(uncomp_len, 0)`), and **explicitly enforce `actual_in == comp_len && actual_out == uncomp_len`** on `RawDecompressStatus::Ok` (treating mismatch as exit `1` runtime error).
  - Keep initialized buffers for `METHOD_ZSTD` (`&mut [u8]` required by `zstd_safe`) and for `pair.comp` archive reads until dedicated sound `MaybeUninit` APIs exist.
  - Charge any capacity growth to `SharedBudgetPool`, and test partial reads, trailing bytes, size mismatch, and decoder errors.

### M1.7 — Revisit `DEFAULT_PARALLEL_DEFLATE_MIN_COMP` (`src/extract.rs:29`)
- Sweep `min_comp` across `4`, `8`, `16`, and `32 MiB` on the new `single-medium-20m-100m` corpus (20–100 MiB uncompressed single files, `< 32 MiB` compressed) and existing corpora, keeping the lowest threshold that passes the A/B gate with zero regressions.

---

## Milestone 2: Main-Line Parallel Deflate & Single-Entry Upgrades

### M2.1 — Zero-Copy In-Place Dict/Align/Sentinel + Stage A Parse Reuse (`src/parallel_deflate.rs:148,590,701,769,904,946`)
*(Land together with or before M1.3 so M1.3 doesn't double-charge `inflate_in`. **Ships on `FLAT`** because it is a prerequisite for M1.3.)*
- Note that `TARGET_CHUNK_UNCOMP_BYTES` is `4 MiB`, `MAX_CHUNK_COMP_BYTES` is `8 MiB`, and actual compressed intervals can exceed `8 MiB` (bounded by M1.3's hard `max_comp_read`). Allocate worker `comp_buf` with **both** checked front headroom (`HEADROOM = WINDOW_SIZE + 64`) **and** checked rear sentinel tailroom (`TAILROOM = SENTINEL.len() + 8`, covering `build_sentinel_tail` / `SmallBitWriter` at `parallel_deflate.rs:148-159,946-1003`), both charged to the permit. Read payloads into `comp_buf[HEADROOM..HEADROOM + read_len]`.
- Stamp the alignment prefix, optional 5-byte Stored header + `<=32 KiB` dictionary, and sentinel tail directly in place (saving/restoring the 1–2 boundary bytes only if retried). Remove `inflate_in` copy completely.
- Explicitly retain the `start_byte == end_byte && !is_last_chunk` special case (`:946-977`) and exact input-length validation. For already byte-aligned final chunks with no dict, pass a borrowed slice directly with zero modifications.
- Note: `HuffTable::build` already runs a Kraft check before allocating (`src/parallel_deflate.rs:316-375`). Instead of duplicating it, profile Stage A rejection stages and prototype **reusing the first successful `parse_dynamic_tables` result** (`:769-793`) inside `decode_chunk_markers` (`:590-596`), preserving single-code and empty-distance exceptions.

### M2.2 — Independent Stored-Start Chunk Bypass & Safe Resolve Skip (`src/parallel_deflate.rs:535,1674-1773`)
*(Ships **only as part of M2.5**, or standalone solely if M0 shows `>= 5%` gain on `huge-incompressible`, because `check_early_handoff = true` already clears Stored-start chunks at the first clean `>= 32 KiB` block boundary at `:678-692`.)*
- Detect chunks whose initial valid `BTYPE=00` Stored-block run emits `>= 32 KiB` before any Huffman block. Those bytes overwrite the entire sliding window, making the chunk **provably independent** of prior history: bypass the `u16` marker decoder and invoke `libdeflate` directly with `dict = None`.
- Generalize direct-chunk tail propagation beyond slot 0 (`src/parallel_deflate.rs:1852-1915`), including short chunks that must retain preceding history.
- **Safe Resolve skip:** Skip the Phase 3 Resolve barrier **only** when every accepted slot either has an empty prefix OR has already finalized output bytes, `out_len`, `prefix_crc`, and tail during Decode (never skip merely because a slot has zero unresolved markers, since `ReachedEnd` at `:1763-1773` leaves `prefix` unfinalized!). Add tests with mixed direct + short marker-free final slots (`1`, `16,000`, and `32,767` trailing bytes) for both extract and `-t`.

### M2.3 — Bounded High-Ratio `-t` Parallel DEFLATE Trigger (`src/extract.rs:29`, `src/parallel_deflate.rs:15`)
*(Test the existing `UNZIPPY_PAR_DEFLATE_MAX_RATIO` override first; schedule after M3.1 since highly repetitive streams are most sensitive to marker chains.)*
- Keep `DEFAULT_PARALLEL_DEFLATE_MAX_RATIO = 16` for write-bound extraction.
- In `-t` (`skip_write`) mode, never allow an uncapped ratio (`MIN_CHUNK_COMP_BYTES = 128 KiB` overflows a `10.4 MiB` cap around `83×`, and at `MAX_CHUNK_OUT_CAP_BYTES = 16 MiB` the maximum qualifying ratio is **`64×`**; `100×` requires a `25 MiB` cap). Enable a higher ratio **only** when `ratio * MIN_CHUNK_COMP_BYTES <= granted_chunk_cap / 2`, split density is confirmed, and retry work is bounded.
- Gate on `single-huge` (`34×`), rejection control `single-huge-100x` (verifying via admission-reason counters that the ratio guard fired), and companion fixtures just below, equal to, and above the actual granted-cap boundary. Keep the pre-write `1032:1` zip-bomb rejection unchanged.

### M2.4 — Single-Entry Parallel Stored, Block-Walked Zstd & Global Zstd Budget (`src/codec.rs`, `src/extract.rs`, new `src/parallel_codecs.rs`)
- **Bounded Zstd admission across ALL paths (serial, overlapped, AND parallel):** Charge Zstd `DCtx`, `DParameter::WindowLogMax`, frame metadata buffers, and output buffers to `SharedBudgetPool` on **every** route (closing the current unrestricted `DCtx` gap at `src/codec.rs:162-182,1084,1245`, including decoders retained in `WorkerState` across entries at `src/extract.rs:299-316`).
  - **Zero-pool / tiny-archive & explicit-`-j` safeguard:** On `8 MiB` `--max-mem` with 16 logical CPUs, automatic planning (`src/codec.rs:12,527-559`) reserves `16 × 512 KiB = 8 MiB`, leaving `shared_pool_cap = 0` even when a one-file tiny archive clamps actual `workers = 1` (`src/extract.rs:340-364,381`). When planning an archive containing `METHOD_ZSTD`:
    - Under **automatic concurrency** (or clamped tiny archives), reserve a minimum viable serial Zstd budget by reclaiming unused worker baseline reservations after clamping `workers` and reducing automatic concurrency when needed so `shared_pool_cap` stays positive for at least one minimal `DCtx` + frame buffer.
    - Under **explicit `-j`** (e.g., `-j 16` at `8 MiB` with `>= 16` non-tiny Zstd entries, where no unused worker baselines exist to reclaim), return a clean method-aware **usage error (exit `2`) before creating destination files** (matching existing `-j` vs `RLIMIT_NOFILE` handling at `src/codec.rs:545-550`).
  - **Temporary contention vs oversized frame:** If a Zstd frame fits within `pool.cap()` alone but cannot acquire its permit right now because peer entries hold the pool, release idle retained decoders first and **wait (condvar) or defer the entry** without holding other pool memory. Reserve the clean exit-`1` error solely for a frame that cannot fit even alone within `--max-mem`.
  - **Tests:** Large declared windows, unknown content sizes, concatenated frames, decoder reuse under tight caps, **5 × `128 MiB`-window entries (`640 MiB` total) on the default `500 MiB` pool** (contention test), **one-file tiny + multi-entry Zstd at `8 MiB` `--max-mem` on 16 logical CPUs** under automatic concurrency (asserts success), and **explicit `-j 16` with `>= 16` non-tiny Zstd entries at `8 MiB`** (asserts exit `2` with no destination files created).
- **Stored (`METHOD_STORED`):** When `comp_size >= 32 MiB`, spare workers exist (via M1.4 budget), and `-j != 1`, split into `4 MiB` slices inside a `SharedBudgetPool` permit, read + `crc32_whole` in parallel, combine with `crc32_combine`, and commit in order to the writer thread (or positioned writes if M3.2 lands).
- **Multi-frame Zstd (`METHOD_ZSTD`):** **Do not scan for magic bytes** (a valid-looking `0xFD2FB528` header can appear inside raw block payload). Instead, walk exact frame extents starting from entry offset `0` using validated frame headers, 3-byte block headers per **RFC 8878 §3.1.1.2** (`Block_Type`: advance by `block_size` for Raw `0` and Compressed `2`, by **`1`** byte for RLE `1`, and reject Reserved `3`), skippable frames (`0x184D2A50..=0x184D2A5F`), and optional 4-byte `Content_Checksum_Flag`. Add a multi-frame test containing RLE blocks.
- **Out-of-order Zstd frame output:** In `-t`, frames need only window + `DCtx` because CRC streams directly. During **extraction**, enable parallel Zstd only when every in-flight frame's declared `Frame_Content_Size` fits inside its reserved output slot in the permit (or block later frames on a bounded buffer); never hold unbounded out-of-order frame output.
- Enable parallel Zstd decode **only** when every frame declares `Frame_Content_Size`, the sum equals entry `uncomp_size`, total compressed extent equals `comp_size`, and the budget/window checks above pass. Fall back cleanly to the bounded serial decoder before emitting any output if framing or budget checks fail.

### M2.5 — Barrier-Free Sliding Window + Pipelined Stage A (`src/parallel_deflate.rs:1343`)
*(Prioritize before M3.1 if M0 shows high barrier wait / Stage A latency; after M3.1 if M0 shows marker decode dominates.)*
- Replace global `Barrier` + `WaveCmd` with a bounded sequence-numbered ring of chunk slots (`k_commit .. k_commit + W`, strictly charged to `SharedBudgetPool`).
- Priority work items: `Write(k)` -> `Resolve(k)` -> `Decode(k)` -> `Find(k + W)`. Discovery runs just ahead of decoding (avoids upfront `309 ms` dead time and double-reading cold SSD blocks).
- Whichever worker finishes `k_commit` forwards its 32 KiB tail immediately (if the predecessor tail is already known before `Decode(k)` starts, skip markers and call `libdeflate` directly!).
- **Late joining:** Once the ring replaces the fixed-size barrier, expose **every** active entry above `min_comp` (not only initially dominant ones) to the active-entry help queue so outer workers that finish draining queues can join dynamically under the shared CPU/handle/memory budget.
- On false split or `ExceededMaxOut`, invalidate only affected speculative descendants at `k_commit` and keep other workers active. Guarantee deadlock-freedom and immediate wake-up on error/cancel.

---

## Milestone 3: Workload & Platform Specialists (A/B Gated Per OS)

### M3.1 — Sparse-Marker `Vec<u8>` + Optional 12-Bit Compound Decoder (`src/parallel_deflate.rs:535`)
*(Gated on M0 showing high marker-byte share on text-like streams like `single-huge-real`.)*
- Replace `prefix: Vec<u16>` with `prefix_bytes: Vec<u8>` (1× bandwidth, ~40–50% lower RSS) plus a sparse `markers: Vec<(u32, u16)>` (`byte_offset`, `win_dist_minus_1`), keeping `Vec<u16>` fallback if marker density exceeds a threshold.
- Propagate markers accurately on intra-chunk LZ77 copies using a `last_marker_pos` high-water mark and cursor. During Resolve, patch only marker offsets in-place and call `crc32_whole` directly on `prefix_bytes`.
- Optional sub-step: upgrade `HuffTable` to a 12-bit primary table with compound `(lit, lit)` / `(lit, len)` entries and safe scalar fallback near buffer ends.
- **Safety gate:** differential-fuzz against `zlib-rs` on all marker-aliasing and overlapping-copy edge cases.

### M3.2 — Parallel Positioned Writes for Single Huge Files (`src/fs/{win,unix}.rs`)
*(Strictly gated on running the new M0 `proto/winio_probe.py` — and equivalent APFS/ext4 probes — with the exact **asynchronous** multi-handle design and showing `>= 1.5×` over sequential append.)*
- When `uncomp_size >= 64 MiB` and exact output offsets of committed chunks are known, allow 2–4 writer threads (or workers) to issue positioned writes (`WriteFile` with `FILE_FLAG_OVERLAPPED` on non-synchronous Windows handles; `pwrite` on Unix).
- **Required `src/fs/win.rs` changes (`:677-684`):** Today `nt_create_exclusive` uses `FILE_SHARE_READ` only and `FILE_SYNCHRONOUS_IO_NONALERT`. Positioned async writes require opening with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` (opening any extra handles before setting delete disposition), removing `FILE_SYNCHRONOUS_IO_NONALERT` for async handles, durable `OVERLAPPED`/buffer ownership, pending completion + partial-write handling, and cancellation/drain.
- **Hard-kill EOF invariant (`docs/plan.md:150`):**
  - On Windows, use `SetFileInformationByHandle(FileDispositionInfo)` (information class `4`, *not* `FILE_FLAG_DELETE_ON_CLOSE`): set `DeleteFile = TRUE` before extending EOF/writing, and clear to `FALSE` only after CRC-32 + stream end pass. Document that this does not cover power loss and may behave differently on FAT/exFAT/network shares (fall back to single writer there).
  - **On Unix (every filesystem, Linux/macOS/BSD):** Require a **verified unpublished-file publication protocol** (`O_TMPFILE` + `linkat` on Linux, or an equivalent proven mechanism) before enabling out-of-order positioned writes — **otherwise retain ordered writes regardless of probe speed**. Specify fresh no-clobber publication, overwrite rollback, checked-close semantics, and a forced-kill test where the final extent completes first.

### M3.3 — Multi-LFH Read Coalescing & Anchored Parent-Handle Reuse (`src/zip.rs`, `src/extract.rs`, `src/fs/{win,unix}.rs`)
- Extend LFH coalescing (`src/zip.rs:743-769`) across bounded contiguous runs of neighboring entries in LFH-offset order, validating every LFH against its own `next_lfh_offset` (falling back on gaps/descriptors).
- Hold one checked anchored parent handle across a directory batch (`src/fs/win.rs:265-299`, `src/fs/unix.rs:320-332`) to avoid per-file cache mutex lookups. Measure lock contention first.

### M3.4 — Isolated Platform I/O & Scheduler Tuning (`src/io.rs`, `src/fs/*`)
- **Windows:** Using M0's create / write / set-time / close split on `small-flat` and `flat-medium`, prototype single-creator + async `CloseHandle` handoff **only** if `CloseHandle`/Defender dominates (move earlier if M0 shows it is the top cost). Rerun `UNZIPPY_SCHED=open1` for archived evidence. A/B `FILE_FLAG_SEQUENTIAL_SCAN` on large sequential inputs.
- **macOS:** Run scheduler shootout (`DirBatch` vs `Unrestricted`) on APFS. A/B `F_NOCACHE` + `F_RDADVISE` for archives `>= 256 MiB` / larger than RAM (avoids unified-memory page-cache thrash on 8–16 GB MacBook Airs).
- **Linux:** Run scheduler shootout on ext4. Add an optional Cargo-feature (`--features io-uring`) prototype batching `openat` + `write` + `close` + `futimens` for small-file trees.

### M3.5 — Build & Toolchain Optimizations
- A/B LLVM Profile-Guided Optimization (PGO) trained across `small-nested`, `mixed-tree`, `single-huge-real`, and `huge-incompressible`.
- A/B `clang-cl` vs MSVC for compiling `libdeflate-sys` and `zstd-sys` on Windows CI.

---

## Milestone 4: Experimental / Moonshot R&D (Opt-In, Separate Modules)

1. **M4.1 — Entropy Micro-Probe Auto-Tuner:** Sample 2–3 `256 KiB` windows (`<1 MiB`, `<1 ms`) on entries `>= 64 MiB` to classify Stored-dominated, Dynamic-short, Dynamic-long-chain, or high-ratio; auto-select chunk size, batch target, and engine path. Bounded estimate: `0–15%` on outlier streams; cross-platform.
2. **M4.2 — Untrusted Seek-Index Sidecar (opt-in, higher-risk experiment):** Persist split points + 32 KiB windows from a first pass so repeat verify/extract runs skip discovery (estimated cost: `32 KiB` per split, e.g., **~42.5 MiB** of decompressed archive contents for 1,360 targets — a concrete storage and confidentiality cost). Require **opt-in explicit path/flag**, owner-only file permissions (`0600` / restrictive DACL), atomic write/cleanup on error, and treat **all** sidecar fields strictly as untrusted speculation hints: compare every supplied dictionary byte (and valid length) **byte-for-byte** against the independently established predecessor tail before accepting dependent output; validate contiguous split coverage and real stream end; invalidate dependent speculative work on mismatch; and strictly bound sidecar parsing and storage. CRC-32 and byte counts alone are insufficient to trust a persisted dictionary. Gain: unknown (bounded by Stage A + marker share from M0); cross-platform.
3. **M4.3 — Patched `libdeflate` Resumable API (experimental branch):** Add start-at-bit + dictionary + stop-at-block-boundary entry points to eliminate align prefixes, Stored dict headers, and sentinels. Estimated `0–8%` (unmeasured); cross-platform. Pursue only if M2.1 leaves measurable overhead, given fork-maintenance cost.
4. **M4.4 — Copy-on-Write Block Cloning (`FICLONE` / `FSCTL_DUPLICATE_EXTENTS_TO_FILE`):** Niche fast path for filesystem-block-aligned Stored entries on ReFS, Btrfs, or XFS (unknown gain, I/O-bound). **Still requires a full CRC-32 verification read** over cloned data before committing output (to preserve always-on integrity matching `src/extract.rs:889-900`).
5. **M4.5 — Apple Silicon Unified-Memory Metal GPU Parallel DEFLATE (`--features metal`, opt-in):**
   - Unlike discrete PCIe GPUs, Apple Silicon shares RAM (`MTLResourceStorageModeShared`, zero-copy).
   - **Kill-gate first:** Build a standalone minimal MSL benchmark decoding byte-aligned Stored + basic Dynamic chunks on an M-series MacBook Air before any `unzippy` integration. Proceed only if it beats CPU `v0.1.2+` by `>= 1.5×` end-to-end (accounting for APFS SSD read bandwidth ~2–3 GiB/s and Huffman warp divergence). Fallback any unresolved/complex chunk to CPU `libdeflate`.
6. **Out of scope / Not pursuing:**
   - Discrete PCIe GPU decompression (copy overhead dominates).
   - Parallel decoding of a single Zstd frame (no general independent split points).
   - Changing default destination, adding `fsync`, or relaxing integrity / zip-bomb checks.

---

## Validation, Differential Testing & Promotion Gates

- **Benchmark gate (`bench/run.py --compare`):** Freeze `29adeee` as reference. Compare each isolated change against both `29adeee` and the prior accepted commit.
  - Errors, unequal/insufficient sample pairs, missing required verification, or missing required corpora are **non-promotable failures** (no `GAIN`/`REGRESS` verdict emitted).
  - Promote on `GAIN` (`>= max(5%, 3× combined noise)`) with zero `REGRESS` (`> max(2%, 2× combined noise)`). Investigate even inactive-path regressions (cf. historical `large-multi` drift in [`docs/benchmarks.md`](benchmarks.md)).
  - **Exceptions:** **M1.1 (`umask`)** and **M1.2 (bounds check)** ship on correctness regardless of speed delta. **M2.1** ships on `FLAT` as a prerequisite for M1.3. **M2.2** ships only as part of M2.5 (unless M0 shows `>= 5%` standalone gain). **M1.3 (`--max-mem`)** enforces `baseline + pool <= --max-mem` on concurrent parallel huge corpora (`multi-huge`, `workers-half-equal-huge`, `equal-huge-plus-sidecars`), reporting any cap-induced slowdown explicitly, while requiring zero regression on `single-huge-real`, `huge-incompressible`, and `workers-equal-huge`.
  - Record raw JSONs under `docs/benchmarks/` with peak RSS, CPU time, cache state, Defender state, and tool versions.
- **Differential & adversarial tests:**
  - Compare extracted bytes, CRC-32, exact compressed/uncompressed counts, and exit codes against serial `zlib-rs` / `libdeflate` / `zstd`.
  - Cover forced false splits, out-of-range markers before chunk tail, all 64 `(start_bit % 8, end_bit % 8)` alignments, `<32 KiB` histories, trailing bytes, truncated streams, concurrent huge entries under tight `--max-mem`, cancellation, writer errors, overwrite rollback, `RLIMIT_NOFILE=64`, and strict single-threaded `-j 1`.

## Recommended Execution Order

1. **M0** (harness, per-child Unix RSS, debug counters, new corpora, extended async `winio_probe.py`)
2. **M1.1 + M1.2** (correctness: `umask` race, `prefix` bounds check)
3. **M2.1 + M1.3** (zero-copy headroom paired with evicting `SharedBudgetPool` admission, hard `comp_buf` cap, and shared slot allocator/lifecycle)
4. **M1.4 + M1.5 + M1.6 + M1.7** (per-entry admission & overlap policy on top of M1.3's slot allocator, `-t` scheduler, `libdeflate` spare-capacity output, `min_comp` sweep)
5. **M2.4** (single-entry parallel Stored + block-walked multi-frame Zstd)
6. **M2.5 (folding M2.2) vs M3.1** (ordered by M0 marker-byte share & barrier-wait data)
7. **M2.3** (bounded high-ratio `-t`, after M3.1)
8. **M3.2** *(only if extended async probe shows `>= 1.5×`)*, **M3.3**, **M3.4**, **M3.5**
9. **M4.x** opt-in R&D prototypes (starting with **M4.1** / **M4.2** / standalone **M4.5** Metal kill-gate benchmark)

## Risks

- **Speculative/out-of-order complexity:** M2.5 and M3.1 introduce non-barrier concurrency and dense/sparse marker aliasing; mitigate with permit-bounded queues, cancellation wake-up tests, and differential fuzzing against `zlib-rs`.
- **FS locking & EOF semantics:** M3.2 may fail to beat append on NTFS/APFS/ext4 and conflicts with `docs/plan.md`'s no-early-EOF rule unless guarded by `FileDispositionInfo` on Windows or a verified unpublished-file publication protocol (`O_TMPFILE` + `linkat` or equivalent) on every Unix filesystem; strictly probe- and protocol-gated.
- **Incomplete platform & cold-cache data:** Only one Windows host has archived benchmarks and MacBook Air numbers had background agent load; never extrapolate Unix defaults or cold-cache wins without clean isolated runs.
- **Budget enforcement slowdown:** Fixing M1.3 honestly caps concurrent huge entries inside `--max-mem`, which can slow workloads that previously relied on silent oversubscription.
- **Metal GPU ceiling:** M4.5 risks high effort only to hit APFS SSD read speed or warp divergence; mitigated by the standalone kill-gate prototype before touching `src/`.
