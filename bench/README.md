# unzippy Benchmark Suite

Deterministic 9-corpus benchmark harness implementing the Milestone 1 and Milestone 4 measurement protocol from [docs/plan.md](../docs/plan.md).

## Corpora

Generated into `bench/corpora/` (gitignored) with fixed seed `20261229` and matching SHA-256 reference manifests:

| Corpus | Shape | Purpose |
|---|---|---|
| `tiny-archive` | 5 files, ~64 KiB (Deflate) | Process startup & main-thread fast path |
| `small-flat` | 20,000 × 4 KiB in 1 dir (Deflate) | Single-directory open contention ceiling |
| `flat-medium` | 8,000 × 32 KiB in 1 dir (Deflate) | Flat directory where parallel decode/write/close should win |
| `small-nested` | 40,000 × 1–8 KiB across 256 dirs (Deflate) | Multi-directory scaling |
| `many-dirs` | 30,000 × 2 KiB across 5,000 dirs (Deflate) | Upfront dir creation & parent-handle cache churn |
| `mixed-tree` | 5,000 files, 1 KiB–10 MiB, ~500 MiB (Deflate) | Realistic mixed project/asset tree |
| `large-multi` | 32 × 32 MiB, 1 GiB (Deflate) | Multi-core inflate & whole-buffer/streaming threshold |
| `single-huge` | 1 × 2 GiB (Deflate) | Single-stream inflate & overlapped writes |
| `stored-large` | 32 × 32 MiB, 1 GiB (Stored) | Pure I/O + CRC-32 ceiling |

## Usage

```powershell
# Generate all 9 corpora (deterministic, parallel compression)
python bench/generate.py

# Run baseline comparison (warm cache)
python bench/run.py --tools 7z,tar,unzip --runs 5

# Interleaved A/B comparison with Milestone 4 noise-adjusted gate
python bench/run.py --compare unzippy-j1 unzippy --runs 7 --max-runs 25

# Cold-cache run (requires elevated RAMMap -Et on Windows or root on Linux)
python bench/run.py --cold --tools unzippy,7z
```

## Notes

- SHA-256 parity verification and output cleanup run strictly **outside** the timed window.
- If cold-cache eviction is unavailable (unprivileged host), `bench/run.py --cold` exits with status `2` instead of mislabeling cached runs.
- Windows Defender real-time protection and exclusion readability are recorded in every result JSON under `bench/results/` (gitignored).
