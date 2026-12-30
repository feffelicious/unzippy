# M4.5 Standalone Apple Silicon Metal GPU DEFLATE Kill-Gate Probe

Per [`docs/plan-v2.md`](../../docs/plan-v2.md) (§M4.5), this is a zero-dependency standalone prototype under `proto/` to measure whether Apple Silicon Metal GPU decompression over zero-copy unified memory (`MTLResourceStorageModeShared`) can clear a **≥ 1.5×** end-to-end wall-time speedup over CPU `libdeflate` before any GPU code is ever considered for `src/`.

## What It Measures
1. **Stored copy + CRC-32** (`stored_copy_crc_kernel`): raw UMA memory bandwidth + GPU dispatch latency ceiling.
2. **Real RFC 1951 `Z_FIXED` DEFLATE inflate + LZ77 + CRC-32** (`deflate_fixed_inflate_kernel`): 1 independent chunk per GPU thread across 128 MiB / 512 MiB of realistic JSON/log data (`2,048`–`8,192` concurrent threads), verified **byte-for-byte** and **CRC-32** against multi-core CPU `zlib`.
3. Prints an explicit **PASS / FAIL** kill-gate verdict (accounting for `libdeflate` being ~2× faster than system `zlib` on Apple Silicon).

## Run on Your MacBook Air (M1/M2/M3/M4)
Requires only Apple Command Line Tools (`swiftc` — no Xcode project needed):

```bash
cd proto/metal_deflate_probe
swiftc -O -lz -framework Metal -framework Foundation main.swift -o metal_deflate_probe

# 128 MiB with 64 KiB chunks (2,048 GPU threads)
./metal_deflate_probe 128 64

# 512 MiB with 128 KiB chunks (4,096 GPU threads)
./metal_deflate_probe 512 128
```
