# `unzippy` Plan v3: Next-Frontier Speed Roadmap (`v0.3.0` → `v0.4+`)

- **Baseline:** `v0.3.0` (`HEAD` `985297b`)
- **Status:** Approved (`docs/plan-v3.md`, agreed after 6-round multi-agent debate; `O48` symlink resolution folded into Wave 0.3)
- **Previous roadmap:** [plan-v2.md](./plan-v2.md) (all core milestones `M0`–`M4.5` settled; see [benchmarks.md](./benchmarks.md))

## 1. Non-Negotiable Constraints

Every change below preserves all locked `unzippy` invariants:

1. **Always-on integrity:** CRC-32 verification, confirmed real stream end (`BFINAL=1` / full Zstd frame), exact compressed and uncompressed byte counts. Sidecar and speculative metadata are strictly untrusted until proven against independently decoded ground truth.
2. **Pre-write safety:** Containment checks, OS-accurate collision checks, non-overlap rejection, `1032:1` Deflate zip-bomb cap, safe overwrite rollback, and hard-kill safety against deceptive partial or holey files.
3. **Bounded memory:** Strict `--max-mem` and `--max-index-mem` caps covering live codec buffers, in-flight write queues, loaded sidecar data, parsing/serialization scratch, and recorded split metadata.
4. **Strictly single-threaded `-j 1`.**
5. **CLI and format defaults:** Default output directory stays `<archive_stem>/`; no `fsync`; no directory mtimes; keep Stored (`0`), Deflate (`8`), and Zstd (`93`).
6. **Evidence discipline:** Every speed-optimization wave requires a concrete hypothesis, A/B benchmark gate against **both** `985297b` and the preceding accepted wave (`n >= 5..25`, interleaved pairs, gain `>= max(5%, 3× noise)`, zero regressions `>= max(2%, 2× noise)`), SHA-256 verification, and archived raw JSON in `docs/benchmarks/`. Correctness, memory-accounting, and benchmark-harness prerequisites (`0.1`, `0.3`, `0.4`) are exempt from positive speedup requirements while retaining regression reporting and functional/memory verification. For cells where unmodified `985297b` demonstrably crashes (e.g., `29+` workers in `0.1`), archive the `985297b` failure as correctness evidence and use **`985297b` plus only the `0.1` clamp fix** as the timing baseline while keeping dual comparison everywhere `985297b` completes successfully.

## 2. Verified `v0.3.0` Bottlenecks Driving This Plan

| Bottleneck | Verified Evidence (`HEAD` `985297b` / Linux `ext4`) | Primary Affected Workloads |
|---|---|---|
| **29+ worker `clamp` panic bug** | `unzippy single-huge-real.zip -t -j 32` panics at `src/parallel_deflate.rs:2904:22` (`min > max. min = 36, max = 32`); with `panic = "abort"`, `FileGuard` cleanup is skipped | Any 32T+ machine extracting a single huge Deflate entry |
| **Parallel-DEFLATE memory cliff, uneven-ratio overflows & hinted extract rejection** | `single-huge-real -t`: `192M` → `766.5 ms` (`recoveries=32`, `seq_mib=896.0`) vs `256M` → `127.7 ms` (`recoveries=0`, `seq_mib=0.0`); `256M` also beats `512M` (`136.6 ms`). Real 512 MiB `.so`/`.rlib` data (`2.81×`, 16T, default `512 MiB`): `-t` hits `4` overflow recoveries (`181–238 ms` vs `108–136 ms` at `1G`); extract hits `12` recoveries (`595 ms` vs `335 ms` at `1G`); recording a sidecar with `-t` then extracting at `512M` hits `hint_rejected=true` (`171.4 MiB` serial), `256M` hits `498.2 MiB` serial (`855 ms`), and `record@1G -> extract@512M` hits `501.8 MiB` serial (`822 ms` vs `595 ms` plain) | Uneven-compressibility real binaries at default `512 MiB` (`-t`, extract, and indexed extract), tight `--max-mem`, and 64T hosts |
| **Stage A rejection of `Z_SYNC_FLUSH` empty Stored blocks** | `src/parallel_deflate.rs:1935` (`len == 0`) discards valid block boundaries on `pigz`-style sync-flushed streams: 512 MiB real binaries (`Z_SYNC_FLUSH` every `128 KiB`) fall back `334 MiB` serial (`547–660 ms` at `512M`/`1G`/`2G`); skipping empty Stored blocks achieves `0 MiB` serial (`266–300 ms` at `512M`, `148–171 ms` at `1G`) | `pigz`-style / `Z_SYNC_FLUSH` Deflate archives |
| **Serial DOS-time OS conversion per entry** | Linux `ext4`: `small-nested -t` `140.3 → 39.5 ms` (**3.55×**), `small-flat -t` `71.5 → 16.0 ms` (**4.47×**) with `TZ=UTC0`; Windows `small-nested -l` alone is `127.7 ms` | Small-file archives lacking UTC `0x5455`/`0x000a` extras |
| **Linux single-directory inode lock** | Linux `ext4` (`TZ=UTC0`): `small-flat` `-j 16` `574.5 ms` vs `-j 4` **`320.3 ms`** (**1.79×**); `flat-medium` `-j 16` `236.2 ms` vs `-j 4` **`128.6 ms`** (**1.84×**) | Linux flat directories of small files |
| **Whole-file buffer page-fault & RSS overhead** | Windows `mixed-tree -t` (5r): `16M` `49.1 ms` → `2M` **`30.7 ms`** / `1M` `33.6 ms` / `4M` `32.6 ms`; Linux `mixed-tree` extract: `16M` `151.4 ms` (`172 MiB`) → `4M` **`130.7 ms`** (`76 MiB`) | Mixed archives with 1–16 MiB entries |
| **Single ordered Deflate writer** | `single-huge-real` extract: Windows `wall=366.0 ms`, **`writer_wait_ms=252.2 ms` (69%)**; Linux `wall=643.8 ms`, **`writer_wait_ms=487.2 ms` (76%)** | Huge Deflate extract (indexed and unindexed) |
| **Mini-chunk no-sidecar Deflate overhead** | `single-huge-real -t`: normal `134.0 ms` (`find=209.6`, `decode=1383.0`, `resolve=471.5`, `marker=1020 MiB`) vs `--seek-index` `51.1 ms` (`decode=759.4`) | Single huge Deflate `-t` and extract without sidecar |

---

## 3. Concrete, High-Confidence Wins (Prioritized Implementation Waves)

### Wave 0 — Correctness, Memory Accounting & Benchmark Harness

`0.1` and `0.4` land first as prerequisites (exempt from positive speedup requirements); `0.2`, `0.2b`, and `0.3` are then implemented in dependency order and jointly gated together at default memory.

#### 0.1 Fix `clamp(min > max)` Panic at 29+ Workers (Prerequisite)
- **Files:** `src/parallel_deflate.rs` (lines `2888`, `2904`, `2925`, `2944`).
- **Issue:** `(wave_workers * 2).clamp((wave_workers + 4).min(num_chunks_est), 32)` passes `min > max` when `wave_workers >= 29` in `-t` (`>= 31` in extract) and `num_chunks_est >= 33`. Reproduced live with `-t -j 32`.
- **Change:** Extract ring/writer/cap sizing into one pure function `compute_deflate_ring_plan(...)` ensuring `min <= max` (e.g., cap `wave_workers.min(max_ring)` before clamping, or clamp `min_ring = min_ring.min(max_ring)`).
- **Test:** Exhaustive unit test over `workers in 2..=256`, `num_chunks in 2..=512`, `pool_cap in [12 MiB, 512 MiB]`, `skip_write in [false, true]`, `has_hints in [false, true]`. Exempt from positive speedup gate; report regressions only.

#### 0.4 Upgrade Benchmark Harness & Corpora (Prerequisite)
- **Files:** `bench/run.py`, `bench/generate.py`.
- **Exempt from positive speedup gate** (measurement and corpus prerequisite).
- **Deterministic corpora to add in `bench/generate.py`:**
  1. Realistic **directory-ordered** tree (`2–4×` ratio, mixed distinct timestamps for `1A-2`, non-round-robin layout so LFH coalescing reflects real archives for `3C`).
  2. Realistic **1–16 MiB binary corpus** (`~200` files, `2–4×` ratio, for `1C` `-j 1` and multi-core gates).
  3. Single-entry realistic-ratio Deflate archives at `~5, 10, 20, 30 MiB` compressed (for `1D`).
  4. Large single entry (`~512 MiB`) with **uneven compressibility** (concatenated binary-like sections of varying ratio, for `0.2`, `0.2b`, and `M5.1`).
  5. **`Z_SYNC_FLUSH` (`pigz`-style) binary corpus** (`~512 MiB` binary-like data sync-flushed every `128 KiB`, for `1F`).
  6. `2%`-compressed corpus (or standardize gates on existing `huge-incompressible`).
- **Harness upgrades in `bench/run.py`:**
  - Separate immutable lanes for **normal**, **cold `--seek-index` build**, and **warm `--seek-index` reuse** (asserting `hints_ok > 0` outside timed runs; measuring sidecar load/save separately and reporting reuse break-even).
  - Support per-side environment overrides in `--compare`.
  - **Scoped mechanism-exercise rule:** Require evidence that the intended mechanism actually exercised on at least one designated target workload — requiring decode-path switches specifically for codec-threshold/routing sweeps (`1C`, `1D`, `2C-1`), and feature-specific counters for other waves (OS DOS-time conversion counts for `1A`, per-directory active concurrency for `1B`, skipped empty Stored blocks / `seq_mib` for `1F`, positioned bytes / handle utilization for Wave 2, read syscalls per entry for `3C`). Unchanged-path workloads remain valid as non-regression controls.
  - Report `p95`, `max`, CPU time, page faults, RSS, pool/index high-water marks, recovery count + **recovery reason** (overflow vs false split), skipped empty Stored block count, OS DOS-time conversion count, and `writer_wait_ms`.
  - Add an unprivileged Linux cold-cache lane using `POSIX_FADV_DONTNEED`.

#### 0.2 Fix the Parallel-DEFLATE Memory Cliff & Uneven-Compressibility Overflow Recoveries
- **Files:** `src/parallel_deflate.rs` (lines `3943–3954`, `4026`, `4035`).
- **Issue:** Chunk target stays fixed at `4 MiB` (`TARGET_CHUNK_UNCOMP_BYTES`) even when the granted `max_chunk_out_bytes` is `< 4 MiB` (`3.8 MiB` at `--max-mem 192M`), triggering 32 overflows/recoveries and dropping `896 MiB` onto single-core sequential decode (`766.5 ms` vs `127.7 ms` at `256M`). Furthermore, on real uneven-compressibility binaries at **default `512 MiB`** (16T: `7.8 MiB` `-t` cap, `6.6 MiB` extract cap), sizing strictly from the entry's average ratio still allows chunks with local ratio `> 2×` average to overflow: `-t` hits `4` recoveries (`181–238 ms` vs `108–136 ms` at `1G`) and extract hits `12` recoveries (`595 ms` vs `335 ms` at `1G`), emptying every finished slot at or after the failing chunk and decoding them again.
- **Change:**
  - Derive effective nominal chunk target from the jointly budgeted grant (`0.3`) so `max_chunk_out_bytes >= 2× nominal` whenever achievable. When `MIN_CHUNK_COMP_BYTES` (`128 KiB`) prevents meeting `2×`, keep `chunk_comp_bytes = MIN_CHUNK_COMP_BYTES` and either reduce `ring_size`/`wave_workers` until `cap >= 2× expected_out` or fall back cleanly to serial instead of thrashing recoveries.
  - Handle uneven-ratio overflows cheaply: preserve already-decoded successor marker chunks (`k > rk`) when chunk `rk` overflows (their start boundaries and marker outputs are independent of `rk`'s output size, so they only need re-keying after a split is inserted inside `rk`), **and/or** reserve 1–2 full-size (`16 MiB`) overflow buffers inside the jointly budgeted pool.
- **Joint Gate (evaluated together with `0.2b` and `0.3`):**
  - `single-huge-real -t --max-mem 192M` completes with `recoveries=0` and `seq_mib=0.0`.
  - Uneven-compressibility binary corpus at **default `512 MiB`** for both `-t` and extract shows measurable reductions in overflow recoveries, decode CPU, and wall time.
  - Default `512 MiB` `-t` and extract at **8, 16, and 32 workers** on `single-huge-real` and `single-huge` pass the no-regression gate on wall time and memory caps (letting `0.3` select the honest ring size that fits the budget and recording the chosen ring size and granted cap per workload; note high-ratio unhinted verification intentionally uses ring `16` at 16T per `src/parallel_deflate.rs:2898–2901`). For the 32-worker cells where unmodified `985297b` panics, archive the `985297b` panic as correctness evidence and compare against **`985297b` + `0.1` only**.

#### 0.2b Oversize Hinted-Chunk Recovery & Sidecar Re-Recording (Before Wave 2A)
- **Files:** `src/parallel_deflate.rs` (`2864–2865`, `3424–3444`, `3530–3534`, `3909–3933`), `src/extract.rs` (`1473–1483`, `1936`).
- **Issue:** Hinted chunk sizes come from the sidecar rather than the memory grant (`targets` is empty). When a single hinted chunk exceeds **either `max_chunk_out_bytes` (`ExceededMaxOut`, `3530–3534`) or `max_comp_read` (`read_len > max_comp_read`, `3424–3444`, which sidecar thinning in `0.3` can also trigger)** — common when recording with `-t` and extracting with extract's smaller cap, or under `0.3`/Wave 2A — `src/parallel_deflate.rs:3909–3933` treats it like tampering (`hints_active = false; stop_after_tail = true`), dropping all remaining hints and decoding to EOF on one core. Because `record_seek` requires no hints (`src/extract.rs:1936`), the stale sidecar is never replaced.
- **Change:**
  - Separate **resource-cap failures** (both **output overflow `ExceededMaxOut`** and **compressed-input overflow `read_len > max_comp_read`**) from **hint mismatch / tamper**.
  - **Require both** sizing and outlier recovery (not either alone):
    1. Before decoding, estimate each hinted chunk's output from its compressed length and the entry's ratio (and check its compressed span against `max_comp_read`), lowering the active worker count until typical hinted chunks fit within the joint budget (aiming for `~2×` headroom over estimated chunk output, matching `0.2`).
    2. Use single-chunk retry (`[verified_bit .. next_hint_bit)`) for remaining outliers and resume independently verified hints instead of abandoning the rest of the entry; lower the active worker count further if retries keep happening.
  - Re-record/replace a sidecar after hint rejection (subject to `0.3`'s preservation rules when an existing sidecar is `BudgetSkipped` or `Unrecognized`).
- **Gate:** Record sidecar with default `-t`, then extract on the uneven-compressibility binary corpus at `512M`, `256M`, and `192M` (plus record at `1G` → extract at `512M`): require `hint_rejected=false`, zero full-entry serial fallback, and no regression vs plain extract. Also verify `single-huge-real` hinted `-t` at `80–96M` and extract at `160–192M` without cliff collapse, plus a **thinned-sidecar reuse test** and a **compressed-span boundary test** (e.g., two merged intervals ending on an interior byte boundary requiring `2 MiB + 1 B` inclusive read).

#### 0.3 Joint Live-Memory Accounting & Safe Best-Effort Sidecar Persistence
- **Files:** `src/seek_index.rs` (`73–95`, `155–202`, `246–254`), `src/extract.rs` (`903–908`, `1473–1483`), `src/parallel_deflate.rs` (`2289–2307`, `2885–2983`, `3131–3132`, `3556–3583`, `4153–4165`), `src/codec.rs`.
- **Issues:**
  1. Output (`pool/(workers+2)` or slot ring formulas) and compressed input (`pool/4`) are budgeted independently against `shared_pool_cap`. Charging compressed input at today's `pool/4` ceiling unnecessarily shrinks the default ring and chunk caps.
  2. The buffer inventory must include **`slot.body` and `work_body`** (`src/parallel_deflate.rs:3131–3132, 3556–3583`), recycled `(out, body)` pairs (`4153–4165`), and dictionary/sentinel slack (`WINDOW_SIZE + SENTINEL.len()`), not just `slot.out`/`work_out` and `slot.prefix`.
  3. `SeekIndexStore::load_untrusted` retains raw bytes and decoded `Vec<SeekSplit>` alongside the worker pool without charging `--max-index-mem`. Skipping sidecar loading due to memory pressure — or returning `Self::default()` for any existing non-sidecar file (wrong magic, unknown version, oversize `> MAX_SIDECAR_BYTES`, or even the input archive itself) — lets `loaded_seek_index.unwrap_or_default()` (`src/extract.rs:1473–1483`) **silently overwrite and destroy** the target file while exiting `0`.
  4. `4,096 × (32,768 + 10) = 134,258,688 > MAX_SIDECAR_BYTES (134,217,728)`, causing `store.save_atomic(seek_path)?` to fail an otherwise verified run with exit `1` on very large entries (reproduced on a valid 19 GiB entry).
- **Change:**
  - **Worker pool (`--max-mem`):** Reserve the **joint sum** of all live allocations before deriving chunk target or admitting a worker:
    - Charge compressed input buffers from the **planned chunk size** (e.g., `2× chunk_comp_bytes + INPLACE_HEADROOM + INPLACE_TAILROOM`) with a hard runtime check — **NOT** from `pool/4`.
    - Explicitly charge **`slot.out`, `work_out`, `slot.body`, `work_body`, recycled `(out, body)` pairs, `slot.prefix`, dictionary/sentinel capacity (`WINDOW_SIZE + SENTINEL.len()`),** scan windows, LUT/dictionary scratch, queued + in-flight positioned write buffers, and any `0.2` reserved overflow buffers (or cap `prefix + body` together at one `max_chunk_out_bytes` limit).
    - Keep buffer-internal `out_offset` / `body_offset` (`src/parallel_deflate.rs:2289–2307`, which skip synthetic dictionary bytes) explicitly distinct from logical file offsets (`tail_out_offset` in Wave 2).
  - **Index budget (`--max-index-mem`) & non-destructive persistence:**
    - Reject a `--seek-index` path that resolves to the input archive itself (by file ID) as a **usage error before any work**.
    - Exclude the `--seek-index` path from planned extraction destinations using **on-disk resolved paths** (canonicalizing existing ancestor directories before joining remaining components so a symlinked output folder cannot slip past name-only comparison) together with the existing OS-aware path and collision rules before writing (covering fresh extraction and `-f` overwrites, even when an archive entry contains valid `UZPX0001` bytes): reject the conflicting invocation before any write (or disable sidecar persistence with a warning if aliasing is only discovered later).
    - Track sidecar load state explicitly as **`Missing`**, **`Loaded`**, **`BudgetSkipped`**, or **`Unrecognized`** (existing file that is not a valid readable sidecar of this version: wrong magic, unknown version, oversize `> MAX_SIDECAR_BYTES`, or parse failure). **Never overwrite** a `BudgetSkipped` or `Unrecognized` file on disk; warn and preserve the exit code of the verified run. Allow replacement **only** for files that start with the known sidecar magic (`UZPX0001`).
    - **Re-check the target immediately before the atomic replace** (in addition to the existing non-regular check at `src/seek_index.rs:246–254`): if a file exists there and does not start with `UZPX0001`, keep it untouched and warn, whatever the load state was (protects files created externally or during the run).
    - Admit recording against **both** remaining live `--max-index-mem` (including parse/serialization scratch) and aggregate encoded format limits (`MAX_SIDECAR_BYTES = 128 MiB`).
    - Make sidecar saving **best-effort**: thin splits (e.g., keep every second split) or skip with a warning when exceeding `MAX_SIDECAR_BYTES` or budget, **never failing a verified run with exit `1`**.
- **Tests & Joint Gate:**
  - Adversarial high-concurrency memory tests (hinted and unhinted, multi-entry, tight `--max-mem` and `--max-index-mem`) including a **mixed marker-prefix + direct-body handoff** case asserting actual live retained capacity never exceeds user limits.
  - **4,096-split boundary test** (verifying exit `0` and best-effort thinning or warning).
  - Byte-for-byte preservation tests covering empty, filtered, repeated, and near-limit updates; `Unrecognized` targets (wrong magic/text file, unknown version, oversize `> 128 MiB`); passing the input archive itself as `--seek-index` (rejected upfront as a usage error with the archive untouched); a target file created at the sidecar path mid-run (caught by the save-time magic re-check); **and fresh + `-f` extraction tests where a planned entry at the `--seek-index` path contains a valid 16-byte `UZPX0001` empty-sidecar payload** (verifying the conflict is refused or persistence is disabled and the extracted entry's final SHA-256 matches the archive manifest).
  - Exempt from standalone positive speedup gate; jointly gated with `0.2`/`0.2b` at default `512 MiB` memory across `8, 16, 32` workers.

---

### Wave 1 — High-Impact, Surgical Wins

#### 1A. Lazy & Cached DOS-Time Conversion
- **Files:** `src/zip.rs` (`dos_datetime_to_local_system_time`, `RawEntry`), `src/plan.rs`, `src/extract.rs`.
- **Hypothesis:** Eliminating 20k–40k serial `mktime` / `TzSpecificLocalTimeToSystemTime` calls per archive removes 60–78% of Linux `-t` wall time and ~16% of Windows `small-nested -t`.
- **Two-step rollout (independently gated):**
  1. **1A-1 (Lazy skip):** Store raw `(dos_date, dos_time)` in `RawEntry` and skip conversion completely in `-t` and `--no-times`. Preserve `0x5455` (Extended Timestamp) and `0x000a` (NTFS) precedence unchanged, and **preserve `-l` listing timestamps even when `--no-times` is passed**.
     - **1A-1 Gate:** `>= 1.5×` on Linux `small-nested -t` and `small-flat -t` (confirming zero OS DOS-time conversions); no regression on UTC-extra archives or Windows/macOS.
  2. **1A-2 (Extract & `-l` cache):** Start with bounded exact raw `(dos_date, dos_time)` memoization as the **default portable path** (real trees leave at most ~4.2% OS calls). Add a secondary arithmetic/per-day cache only if exact memoization leaves measurable cost on the mixed-timestamp corpus; if added, require **authoritative transition-free intervals or explicit OS fallback on uncertain dates/timezone rules** (four sampled bracket endpoints cannot theoretically exclude two transitions inside one day), calendar validation preserving OS behavior (e.g., Feb 31), and a documented deterministic single-threaded rule for ambiguous/skipped DST transition hours.
     - **1A-2 Gate (independent):** `>= 5%` on Linux `small-nested` and `many-dirs` **extract**, plus measurable gain on **`-l`** and on the new **mixed-timestamp corpus** (extract and `-l`, confirming OS conversion count reduction), with `-t` and UTC-extra archives as regression controls.
- **Test:** Exhaustive parity tests across multiple timezones outside transition hours, calendar-edge cases (Feb 31), determinism tests on DST transition hours, and `-l --no-times` timestamp preservation.

#### 1B. Linux Per-Directory Active-Worker Cap (Small Files)
- **Files:** `src/extract.rs` (Phase B/C directory work-stealing loop, `SchedMode`).
- **Hypothesis:** Capping concurrent workers **actively executing inside the same directory** at 3–4 (when mean entry size in that directory is small) eliminates Linux `ext4` inode lock thrashing while letting excess workers steal **other** directories immediately.
- **Why this is NOT the rejected `open<N>` gate:** `open<N>` held workers blocked on a single directory's gate (`625 ms` vs `-j 4` `344 ms`). An active-worker cap routes excess workers to unclaimed directories (or exits cleanly when only 1 hot directory exists).
- **Platform scope:** **Linux only** (Windows keeps `DirBatch`; macOS keeps `Unrestricted` unchanged until an APFS sweep passes the same gate). Explicit `-j` and `UNZIPPY_SCHED` overrides continue to work; `-t` stays unrestricted.
- **Gate:** Sweep 1/2/3/4/8 workers/dir across 1–256 directories, 1 KiB–1 MiB file sizes, and skewed trees on `ext4` (and verify crossover stability). Require `>= 1.5×` on `small-flat` and `flat-medium` extract, flat on `small-nested`, `many-dirs`, and holdout skewed trees.

#### 1C. Lower `DEFAULT_WHOLE_BUFFER_CAP` (`16 MiB` → `1–4 MiB` Sweep)
- **Files:** `src/codec.rs` (`DEFAULT_WHOLE_BUFFER_CAP`), `src/extract.rs`.
- **Hypothesis:** Fresh 1–16 MiB whole-file allocations incur heavy first-touch page faults and inflate RSS (`172 MiB → 26–76 MiB`).
- **Measured evidence:** On Windows `mixed-tree -t` (5-round rerun), `1M` `33.6 ms`, **`2M` `30.7 ms`**, `4M` `32.6 ms`, `8M` `32.6 ms` all beat `16M` (`49.1 ms`, **1.60×** at `2M`). On Linux `mixed-tree` extract, `4M` (`130.7 ms`, `76 MiB` pool) beat `16M` (`151.4 ms`, `172 MiB` pool). However, lowering one global constant slows `-j 1 -t` on 198 real `1–16 MiB` binaries (`699 MiB`, `3.33×`, `ext4`): `16M` `516.6 ms`, `8M` `572.1 ms`, `4M` `615.6 ms`, `2M` `634.3 ms`, `1M` `640.7 ms`.
- **Change:** Sweep `{1 MiB, 2 MiB, 4 MiB, 8 MiB}` **only when `workers > 1`**, keeping `16 MiB` at **`-j 1`** — **or** make a retained per-worker `libdeflate` buffer (up to `4–16 MiB` inside `--max-mem`) the primary design so `-j 1` never loses `libdeflate` on realistic `1–16 MiB` files. Pay explicit attention to:
  - `compute_launch_plan` (`streaming_eligible` and `headroom` both read `whole_buffer_cap`),
  - low-ratio `1–8 MiB` entries (where `zlib-rs` streaming replaces `libdeflate` whole-buffer when `workers > 1`),
  - `stored-large` (`32 MiB` entries, `< 64 MiB` `POSITIONED_MIN_BYTES`, already on ordinary streaming at `-j 1` and outer-entry parallelism at `-j N`): use `stored-large` as a no-regression control for existing streaming and outer-entry parallelism, and use **`stored-huge`** (`1 GiB`) for positioned-path retention (any new large-buffer Stored streaming is gated separately in `3B`).
- **Gate:** `>= 1.10×` on `mixed-tree` extract or `-t` and `>= 1.15×` multi-core on the new `0.4` realistic `1–16 MiB` binary corpus, with zero regressions on core 11 corpora, **`-j 1 -t`, `-j 1` extract, `-j 2 -t`, and `-j 2` extract on the realistic `1–16 MiB` binary corpus**, `stored-large` (streaming control), and `stored-huge` (positioned retention).

#### 1D. Sweep `DEFAULT_PARALLEL_DEFLATE_MIN_COMP` (`32 MiB` → `4/8/16 MiB`)
- **Files:** `src/extract.rs` (`DEFAULT_PARALLEL_DEFLATE_MIN_COMP`).
- **Hypothesis:** `5–30 MiB` compressed single Deflate entries currently stay serial despite scaling well (`20.7 MiB` compressed: `-t` `2.04×`, extract `1.37×`; `5.2 MiB` compressed: `-t` `1.42×`, extract `1.13×`).
- **Why existing corpora cannot test this:** Largest compressed entries in `single-medium-20m-100m` (`2.91 MiB`), `mixed-tree` (`0.29 MiB`), and `large-multi` (`0.93 MiB`) are all below `4 MiB` (only `huge-plus-many`'s `14.9 MiB` entry changes path at `<= 8 MiB`).
- **Change:** First decouple `METHOD_STORED` onto its own constant (`DEFAULT_PARALLEL_STORED_MIN_COMP = 32 MiB`) at `src/extract.rs:972` (launch) and `src/extract.rs:1918` (`try_par_stored`), keeping launch and execution aligned so lowering Deflate's threshold cannot silently shift `4–32 MiB` Stored `-t` entries onto the parallel path (which regressed `-20.85%` to `-33.02%` on `five-stored-large -t` in Wave 7b). Then sweep `{4 MiB, 8 MiB, 16 MiB, 32 MiB}` for Deflate (allowing separate extract vs `-t` defaults if warranted) on the new `0.4` single-entry archives (`~5, 10, 20, 30 MiB` compressed, realistic ratio) plus mixed multi-entry archives containing such entries.
- **Gate:** Harness must confirm Deflate path changes occurred; require measurable gain on `5–30 MiB` compressed entries with zero regressions on mixed multi-entry corpora, `huge-plus-many`, and `4–32 MiB` Stored `-t` controls.

#### 1E. Single-Threaded Stage 1/2 Planner Cleanup
- **Files:** `src/zip.rs`, `src/plan.rs`.
- **Changes:**
  - ASCII fast path in Windows/macOS `collision_key` (`if component.is_ascii() { return component.to_ascii_uppercase(); }` on Windows — exact NTFS `$UpCase` match for `0x00..=0x7F`, avoiding 120k `LCMapStringEx` calls and 240k UTF-16 heap allocations on `small-nested`/`many-dirs`).
  - Borrow valid UTF-8 names through validation, moving one owned `display_name` into `PlannedEntry` (drop redundant `clone()`).
  - Fast-path repeated parent directory lookups against the previous entry's directory ID.
  - **Invariant:** Retain DoS-resistant randomized hashing on `node_kind` (do NOT switch to unkeyed `FxHash`). Keep CP437, original display/error names, and OS-specific non-ASCII collision semantics verified by differential tests.
- **Gate:** Profile serial parse+plan before and after; require `>= 5%` wall-time win on `small-nested` or `many-dirs` `-t` (post-1A) with zero regressions.

#### 1F. Skip Empty `Z_SYNC_FLUSH` Stored Blocks in Stage A
- **Files:** `src/parallel_deflate.rs:1935` (`verify_block_chain_fast`).
- **Hypothesis:** `pigz`-style writers joining chunks with `Z_SYNC_FLUSH` emit a zero-length Stored block (`BTYPE=00, LEN=0, NLEN=0xFFFF`) after each chunk. Today `if len == 0 || (len ^ nlen) != 0xFFFF { return false; }` discards valid block boundaries, forcing `334 MiB` of serial fallback (`547–660 ms`) on a `512 MiB` sync-flushed binary stream regardless of `--max-mem`.
- **Change:** Step over `BTYPE=00, LEN=0, NLEN=0xFFFF` blocks **without** incrementing the two-block confirmation count (capping consecutive empty Stored blocks to prevent spinning on degenerate inputs), recovering `0 MiB` serial (`266–300 ms` at `512M`, `148–171 ms` at `1G` in prototyping).
- **Test & Gate:** Bit-exact differential tests on sync-flushed streams, malformed `len == 0 && nlen != 0xFFFF` rejection, and consecutive empty-block cap tests. Interleaved A/B on the `0.4` `Z_SYNC_FLUSH` binary corpus (`>= 1.5×` wall-time win, `seq_mib == 0`, reduced `find_cpu_ms`/recoveries) with zero regressions on normal corpora.

---

### Wave 2 — Parallel Positioned Writes for Deflate Extraction (Option 3a, Keeping `UZPX0001`)

#### Key Architectural Decision: **Do NOT Add `out_offset` to the Sidecar Format (`UZPX0001` Stays Unchanged)**
- When the coordinator advances `k_tail` in order, chunk `k`'s boundaries and predecessor tail are already proven, so its exact **logical file offset** (explicitly distinct from buffer-internal `out_offset` / `body_offset` at `src/parallel_deflate.rs:2289–2307`) is computed from a **separate `tail_out_offset: u64` reservation cursor** maintained exclusively in the `k_tail` loop — never from `total_written`, which only advances later in the `k_commit` loop (`src/parallel_deflate.rs:4102`).
- Storing `out_offset` in a `UZPX0002` sidecar would add another untrusted field with zero algorithmic benefit — and `tail_out_offset` makes positioned writes work for **both `--seek-index` AND unindexed Deflate extraction**.

#### Design (`src/parallel_deflate.rs`, `src/extract.rs`, `src/fs/unix.rs`, `src/fs/win.rs`)
- Maintain `tail_out_offset: u64` strictly inside the `k_tail` loop (`src/parallel_deflate.rs:3689–3961`). When chunk `k` clears `k_tail`, compute `chunk_len = prefix.len() + body_len` for marker chunks (never `slot.out_len`, which stays `0` until Resolve at lines `3342/3351`) or `out_len` for direct chunks.
- **Pre-write bounds check:** Before queueing any positioned write, require `let Some(next_off) = tail_out_offset.checked_add(chunk_len); if next_off > uncomp_size { reject }` — preventing out-of-range writes before `k_commit`. Advance `tail_out_offset = next_off` only on acceptance.
- Add `ReadyToWrite { k, epoch, offset }` and `Writing { k, epoch }` slot states (or a bounded `K=2..8`-handle write queue transferring owned buffers, recycling only after completion).
- Charge every queued and in-flight write buffer to `shared_pool_cap`; never hold scheduler mutexes while blocked on I/O.
- At `k_commit` (`4043–4209`), **assert `chunk_offset == total_written`** before advancing `total_written` and combining CRC-32 (`crc32_combine`) strictly in logical order while physical `pwrite` / `OVERLAPPED` writes execute out of order.
- **Mandatory recovery invariant:** `stream_sequential_to_eof` currently appends at the OS file cursor. After **any** positioned write, sequential recovery MUST either write via positioned I/O starting at exact verified `total_written` (after draining all in-flight writes and verifying contiguous coverage), **or** discard the unpublished file and restart cleanly. Because CRC-32 checks decoded bytes rather than bytes on disk, a stale cursor bug would pass CRC while silently corrupting the file!
- Publish (`linkat` on Linux / disarm `FileDispositionInfo(0)` + checked closes on Windows) **only** after real `BFINAL=1`, `total_in == comp_size`, `total_written == uncomp_size`, `running_crc == expected_crc`, and complete contiguous extent coverage.

#### Rollout Order & Gates
1. **Wave 2A — Linux `O_TMPFILE` + `pwrite` (indexed first, then unindexed):**
   - Reuse existing `src/fs/unix.rs` `O_TMPFILE` + `linkat` path (`SIGKILL` leaves zero visible file). Sweep `K in {2, 4, 8}` handles carved from the granted concurrency budget (including coordinator cost).
   - Gate: `>= 1.30×` on Linux `ext4` `single-huge-real` extract (indexed vs indexed-ordered, then unindexed vs unindexed-ordered), zero regressions on `huge-incompressible` or concurrent huge files, plus a unit test where multiple `k_tail` advances and delayed marker resolution precede the first `k_commit` (checking **on-disk SHA-256**), forced-`SIGKILL` (last extent written first), `ENOSPC`, short-write, cancel, corrupt-hint, trailing-input, and overwrite-rollback tests.
2. **Wave 2B — Windows NTFS/ReFS `FILE_FLAG_OVERLAPPED` (gated separately per filesystem):**
   - Fixed total concurrency (`compute + writers <= budget`), sweeping `K in {2, 4, 8}` handles with `FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES` (`0x00120196`) and `FileDispositionInfo(1)` armed until commit.
   - **Strict median + tail-latency gate (on BOTH NTFS and ReFS):** `n >= 25` interleaved pairs requiring `>= 1.20×` median improvement, **PLUS a separate `~150`-run candidate tail check per filesystem** (`~97%` detection probability at the observed `2.4%` stall rate vs `~45%` at `n = 25`) requiring **zero runs exceeding `2.0×` baseline median** — or identify and fix the root cause of the unexplained `1.7–3.0s` ReFS stalls first. If either filesystem fails, keep positioned Deflate off on that filesystem.
3. **Wave 2C — Post-Wave-2 Unlocks (Strictly After 2A/2B Land, Independently Gated):**
   - **2C-1 (Extract ratio guard):** Re-evaluate raising `DEFAULT_PARALLEL_DEFLATE_MAX_RATIO` (`16× → 64×`) for extract (expected `1.3–1.8×` on `single-huge` extract once positioned writes land; raising it alone regressed `629 → 873 ms`). Gate: `>= 1.20×` on `single-huge` extract, zero regressions on `single-huge-real` or `huge-plus-many`.
   - **2C-2 (Zstd decode/write decoupling):** Decouple Zstd decode worker count from the 4 positioned write handles in `decode_zstd_multiframe_parallel_positioned` (`src/parallel_codecs.rs:618–622`), bounding decoded frames inside `--max-mem`. Target: `zstd-multiframe-huge` extract on 8–16T hosts (expected `1.15–1.5×`). Gate: `>= 1.15×` on `zstd-multiframe-huge` extract, zero regressions on `zstd-multi` or tight `--max-mem`.

---

### Wave 3 — Decoder CPU, Cache Footprint & Syscall Polish

#### 3A. Runtime-Dispatched BMI2 Hot Decoder & Chunk/Ring Sweep
- **Files:** `src/parallel_deflate.rs`.
- **Change:**
  - Today only `narrow_u16_clean_avx2` has runtime dispatch; `decode_chunk_markers_fast` and Stage A scanning compile for baseline `x86-64`. Add runtime `#[target_feature(enable = "bmi2")]` dispatch (expected 5–15% decode CPU reduction).
  - Independently sweep chunk/ring footprint (motivated by `256M` beating `512M` on `single-huge-real -t`).
  - *Note on `k == known_tail_k`:* `src/parallel_deflate.rs:3244` is a correctness guard protecting dictionary identity, not a bug (`cascade=0` occurs naturally when speculative workers run ahead of predecessor verification; `3136` is LUT setup). Any future bounded-lookahead dispatch experiment (e.g., on 4–8 worker hosts, theoretical upper bound `~9%` at 16T / `~18%` at 8T) must stay isolated from BMI2 dispatch and preserve exact dictionary-to-chunk identity and epoch checks.
- **Gate:** Standard interleaved A/B gate on `single-huge`, `single-huge-real`, and `huge-incompressible` (verify runtime CPU feature detection prevents `SIGILL` on older CPUs).

#### 3B. Streaming Buffer Sizing (`64 KiB` → `256 KiB` with Explicit Budget & Cache Fix)
- **Files:** `src/codec.rs`, `src/extract.rs`.
- **Issue in current layout:** Two `256 KiB` scratch buffers plus two `256 KiB` stream buffers total `1,024 KiB`, exceeding `WORKER_COMFORT_BYTES` (`768 KiB` at `src/codec.rs:13,716–718`). Reusing `ws.small_comp` directly without invalidating `ws.lfh_cache_len` would corrupt subsequent entries in a coalesced LFH run (`src/extract.rs:1493–1543,1636–1645`).
- **Change:** Choose **one** explicitly accounted option: (a) raise per-worker baseline in `compute_memory_plan` and subtract it from `shared_pool_cap`, **or** (b) reuse mutually exclusive `ws.small_comp`/`ws.small_out` storage and unconditionally reset `ws.lfh_cache_len = 0` before streaming.
- **Test & Gate:** Regression test packing a highly compressible `3 MiB` entry (`~90 KiB` compressed) and small entries into one contiguous LFH run (under `UNZIPPY_WHOLE_CAP=2M`). Interleaved A/B on `stored-large`, `zstd-multi`, and `large-multi` (default and tight `--max-mem`).

#### 3C. Global LFH-Ordered Small-Entry Verification (`-t`)
- **Files:** `src/plan.rs` (`403–415`, `584–603`), `src/extract.rs` (`1095–1120`, `1290–1330`, `1365–1411`, `1492–1535`).
- **Change:** Individual `dir_queues` are already sorted by `lfh_offset` (including after filtering), so multi-LFH coalescing only misses **cross-directory** adjacency on interleaved archives. In `-t` (no directory locks), build one **global LFH-ordered small-entry sequence** across directories (or a bounded-memory k-way merge of `dir_queues`), covering filtered, inline, and multithreaded traversal — **explicitly retaining** `large_queue` descending-size LPT scheduling (`src/plan.rs:412–414`, `src/extract.rs:1242–1289`) and existing full-archive overlap checks.
- **Gate:** Interleaved A/B on both directory-ordered and interleaved corpora (reporting read syscalls per entry alongside wall time) with zero regressions on core 11 corpora.

---

## 4. Experimental / Moonshot Probes (Standalone Kill-Gates)

| Probe | Hypothesis & Mechanism | Kill-Gate / Abort Criterion |
|---|---|---|
| **M5.1 — Bounded `W`-Macro-Segment `-t` Mode** | Explore splitting `-t` into `~W` macro-segments to reduce Stage A scans (`find_cpu_ms`), decoding only a bounded leading prefix per segment before switching to a **genuinely streaming or bounded-subchunk continuation** (`zlib-rs` streaming, or bounded `libdeflate` chunks with additional splits — **NOT** one-shot `libdeflate` over a whole `64–128 MiB` segment, since `libdeflate` has no streaming API and `1–2 GiB` exceeds `--max-mem`). `single-huge-real` and `single-huge` had **0/15** segments clear markers, so this probe targets real binary-heavy archives where markers are sparser. | **First kill-gate:** On a real binary-heavy corpus inside `--max-mem`, demonstrate `>= 15` percentage points more direct output than today's ring (which already hits ~63% direct on `.so` binaries), plus a measured marker-clearance distribution and fallback cost. Abort otherwise. |
| **M5.2 — Bijective Dual-Dictionary `libdeflate` Oracle** | Prime two static 32 KiB dicts: `DICT_A[j] = (j & 0xFF)` and `DICT_B[j] = (j & 0xFF).wrapping_add(1 + (j >> 8))` (`j in 0..32768`). Then `delta = out_b[i].wrapping_sub(out_a[i])` is `0` iff byte `i` is a literal, and `1..=128` iff it references `j = ((delta - 1) << 8) | out_a[i]` (`win_dist = 32768 - j`, preserving `win_dist <= wlen`). Resolve scans `(out_a, out_b)` with AVX2 `_mm256_cmpeq_epi8` / NEON `vceqq_u8` (`0xFFFF_FFFF` skips 32 clean bytes in-place), patches only mismatches into `out_a`, and runs hardware `libdeflate_crc32`. Early speculative tail publication for chunk `k` is allowed **only when chunk `k` actually emitted `>= 32 KiB` (`WINDOW_SIZE`) of output with an equal 32 KiB suffix**; shorter/empty chunks retain predecessor history (`src/parallel_deflate.rs:2313–2332`) and must append to the verified predecessor window once available or wait. Keep speculative tails separate from proven history until boundary, back-reference distance, and predecessor checks pass. | **Standalone first kill-gate:** Single-thread oracle decode + SIMD patch (no integration) must beat today's marker decode + resolve on the **same chunk** by **`>= 1.25×`**, tested on `single-huge-real`, `single-huge`, **and a real binary-heavy corpus** (~5% markers where SIMD skip actually fires), with unit tests covering **`0 B`, `1 B`, `32,767 B`, and `32,768 B`** chunk outputs. Naive scalar patch ran `3.75×`–`11.3×` one direct pass, so abort immediately if SIMD patching fails to clear `>= 1.25×`. |
| **M5.3 — macOS APFS Positioned Writes (`renameatx_np(RENAME_EXCL)`)** | Target the Apple M2 gap between `2.31s` `-t` and `3.51s` extract on `sksTradhojd04.zip` by writing to a hidden `.unzippy.*.tmp` with 4 `pwrite` handles and publishing via `renameatx_np(RENAME_EXCL)`. | **Requires explicit owner approval** (relaxes Linux's zero-leftover-after-`SIGKILL` property to a hidden `.tmp` file, matching `-f` overwrite behavior) **AND** standalone APFS probe `>= 1.30×` with 4 writers. |
| **M5.4 — AVX2/NEON Stage A Header Prefilter** | First instrument candidate rejection reasons in `verify_block_chain_fast`. Then prototype SIMD prefiltering for `BFINAL=0, BTYPE=10` + valid `hlit<=29, hdist<=29` or `BTYPE=00` `len == !nlen` (`pcmpeqw`). | Require `>= 20%` (ideally `>= 2×`) lower `find_cpu_ms`, identical accepted boundaries across all 8 bit alignments, zero extra recoveries, and a measurable `-t` wall-time win. Abort if memory traffic dominates. |
| **M5.5 — Windows `NtCreateFile` `AllocationSize` + Stack `[u16; 260]` Name Buffer** | Pass `AllocationSize` directly in `NtCreateFile` param 5 (eliminating `FileAllocationInfo` syscall for `>= 256 KiB` files) and use stack `[u16; 260]` buffers for UTF-16 names (`src/fs/win.rs`). | Standalone NTFS/ReFS probe must prove `AllocationSize` does **not** extend visible EOF after hard kill AND deliver `>= 5%` end-to-end gain on `mixed-tree`/`flat-medium`/`small-flat`. |
| **M5.6 — Tile-Fused Resolve+CRC+`pwrite` & `MADV_HUGEPAGE` Ring Buffers** | (a) Resolve directly into a 256 KiB L2-hot tile → CRC → `pwrite` (drop heap output buffer); (b) `MADV_HUGEPAGE` for ring buffers (`~57k` faults on `single-huge-real -t`). | Abort thresholds: (a) `< 8%` over Wave 2; (b) `< 5%` on `-t` or RSS over cap. |
| **M5.7 — Cold-Cache Readahead Coalescing** | Avoid double-reading Stage A scan windows from NVMe in the Linux cold-cache lane. | Abort if `< 10%` gain in the cold-cache lane. |

---

## 5. Rejected & Out-of-Scope Items

| Item | Decision & Evidence |
|---|---|
| **Companion parallel zipper / packer (`zippy` / `unzippy pack`, Option 3b)** | **OUT OF SCOPE.** Unanimous decision: requires controlling archive creation, does not accelerate existing real-world `.zip` files, and substantially widens maintenance/format surface. A separate tool could later emit standard multi-frame Zstd or `Z_FULL_FLUSH` Deflate archives that `unzippy` already accelerates natively. |
| **Adding `out_offset` to `--seek-index` (`UZPX0002`)** | **REJECTED.** Unnecessary untrusted sidecar field; Wave 2 computes exact verified offsets from the coordinator's dedicated `tail_out_offset` reservation cursor at `k_tail` (asserted equal to `total_written` at `k_commit`) and works without any sidecar. |
| **Whole-chunk AArch64 `crc32fast → libdeflate_crc32` swap** | **ALREADY DONE.** `src/codec.rs:312–320` already uses `libdeflate_crc32` across all architectures for `crc32_whole` / `crc32_update` in the parallel Deflate path. |
| **Raising `DEFAULT_PARALLEL_DEFLATE_MAX_RATIO` alone (without Wave 2)** | **REJECTED.** Measured `0.72×` slower on `single-huge` (`629 → 873 ms`) without positioned writes. Deferred to Wave 2C-1. |
| **Increasing `DEFAULT_WHOLE_BUFFER_CAP` (`16 → 32–40 MiB`)** | **REJECTED.** Live Windows `-t` sweep regressed `large-multi` (`25.7 → 56.5 ms`), `zstd-multi` (`33.5 → 79.5 ms`), and caused `500+ MiB` pool spikes. |
| **`mmap` for input archive or output file** | **REJECTED.** Input `mmap` exposes `SIGBUS` crash risk on external truncation; output `mmap` measured slower on `ext4` (`3.5 GiB/s` max vs `6.0 GiB/s` `pwrite`) and turns disk errors into `SIGBUS`. |
| **`copy_file_range` / `sendfile` / block-cloning Stored entries** | **REJECTED.** Always-on userspace CRC-32 still reads every byte, and payloads are rarely block-aligned. |
| **Presetting EOF / extra threads per dir on ReFS / single-frame Zstd parallelism** | **REJECTED.** No gain on ReFS and slower on Linux (`ext4`); single-frame Zstd has no stateless split points. |
| **Previously rejected (`M3.5` PGO, `M3.4` small-file `io_uring`, default macOS `F_NOCACHE`/`F_RDADVISE`, `Wave 8` `vpgatherdd`, `M4.5` Metal GPU DEFLATE)** | **REMAIN REJECTED.** No new mechanism overcomes their measured failure modes. |

---

## 6. Execution Order & Verification

`0.1` → `0.4` → `0.2` + `0.2b` + `0.3` (jointly gated) → `1A-1` → `1A-2` → `1B (Linux)` → `1C` → `1D` → `1E` → `1F` → `2A (Linux)` → `2B (Windows NTFS/ReFS)` → `2C-1` / `2C-2` → `3A` → `3B` → `3C` (with `M5.1`–`M5.7` probes run independently on branches/in `proto/`).

Each wave lands as its own commit with:
- `cargo clippy --all-targets -- -D warnings` clean on Windows, Linux, and macOS CI,
- full `cargo test --release` (including targeted unit/adversarial tests for every new invariant),
- `-j 1` strictly single-threaded check,
- interleaved `bench/run.py --compare` results archived under `docs/benchmarks/` and summarized in `docs/benchmarks.md`.

## 7. Open Owner Decision & Key Risks

- **Owner decision (required only for optional Probe `M5.3`):** On macOS APFS, is leaving a hidden `.unzippy.*.tmp` file after an uncatchable `SIGKILL` (matching `-f` overwrite behavior, never leaving the final filename) acceptable for fresh files if `M5.3` clears `>= 1.30×`?
- **Key risks:**
  1. **Dual-dict oracle break-even (`M5.2`):** Naive scalar patching measured `3.75×`–`11.3×` one direct pass on `single-huge*` because 76–98% of bytes are markers; the standalone SIMD kill-gate on real binaries (~5% markers) must pass before any integration.
  2. **Stale file-cursor recovery & offset reservation in Wave 2:** Using `total_written` at `k_tail` instead of a dedicated `tail_out_offset` reservation cursor causes silent overlapping writes; `stream_sequential_to_eof` also breaks if it appends at a stale OS cursor. Dedicated tests must verify **on-disk SHA-256** (not just decoded CRC-32) under lagging commits and mid-stream recovery.
  3. **Joint live-memory accounting (`0.3`):** Input, output, marker, write-queue, and sidecar buffers can coexist; independent format/pool caps risk silently exceeding `--max-mem` or `--max-index-mem`.
  4. **Unexplained ReFS tail stalls:** Four `1.7–3.0s` stalls appeared in an early multi-handle ReFS run (none in the next 164, `<= 2.4%` upper-bound rate). Wave 2B adds a separate `~150`-run candidate tail check per filesystem (`~97%` detection probability at `2.4%` vs `~45%` at `n = 25`) — or requires finding the root cause first — before enabling positioned Deflate writes on ReFS.
  5. **WSL VM vs bare-metal variance:** Linux `1A`/`1B`/`1C` gains are reproduced on WSL 2 `ext4`, and `1B`/`1C`/`3A` crossovers still need validation across bare-metal Linux filesystems (`ext4`/`XFS`/`Btrfs`), APFS (for `1B`), and NTFS (not just ReFS).
  6. **DST transition correctness (`1A-2`) & non-ASCII collisions (`1E`):** Exact raw `(dos_date, dos_time)` memoization is the default portable `1A-2` path; any optional arithmetic/per-day cache requires authoritative transition-free intervals or explicit OS fallback on uncertain dates/timezone rules (sampled bracket endpoints cannot exclude two transitions inside one day), calendar validation, and a deterministic transition-hour rule. The `collision_key` ASCII fast path must leave non-ASCII NTFS `$UpCase` and macOS behavior unchanged (macOS normalization remains an approximation at `src/plan.rs:837`).
  7. **Sidecar reuse break-even:** Report cold pass-1 index build cost and reuse break-even separately from warm pass-2 speedups.
