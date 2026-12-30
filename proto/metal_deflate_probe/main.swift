import Foundation
import Metal
import zlib

// Standalone M4.5 Kill-Gate Prototype: Apple Silicon Metal GPU DEFLATE Probe
//
// Compares zero-copy Apple Silicon UMA (MTLResourceStorageModeShared) GPU parallel chunk
// decompression against multi-core CPU zlib across independent RFC 1951 Z_FIXED chunks
// and Stored-block copy+CRC-32 workloads.
//
// Build & run on any Apple Silicon Mac (requires Command Line Tools only, no Xcode project):
//   swiftc -O -lz -framework Metal -framework Foundation main.swift -o metal_deflate_probe
//   ./metal_deflate_probe [total_mib=128] [chunk_kib=64]

let metalShaderSource = #"""
#include <metal_stdlib>
using namespace metal;

struct ChunkDesc {
    uint32_t in_offset;
    uint32_t in_len;
    uint32_t out_offset;
    uint32_t out_len;
};

constant uint16_t LEN_BASE[29] = {
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
    35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258
};
constant uint8_t LEN_EXTRA[29] = {
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
    3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0
};
constant uint16_t DIST_BASE[30] = {
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
    257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577
};
constant uint8_t DIST_EXTRA[30] = {
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
    7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13
};

inline uint32_t crc32_byte(uint32_t crc, uint8_t b) {
    crc ^= uint32_t(b);
    for (int i = 0; i < 8; ++i) {
        crc = (crc >> 1) ^ (0xEDB88320u & (0u - (crc & 1u)));
    }
    return crc;
}

// Kernel 1: Raw Stored-block copy + CRC-32 bandwidth ceiling probe (1 thread per chunk).
kernel void stored_copy_crc_kernel(
    device const uint8_t* in_buf [[buffer(0)]],
    device uint8_t* out_buf [[buffer(1)]],
    device const ChunkDesc* descs [[buffer(2)]],
    device uint32_t* out_crcs [[buffer(3)]],
    constant uint32_t& num_chunks [[buffer(4)]],
    uint tid [[thread_position_in_grid]]
) {
    if (tid >= num_chunks) return;
    ChunkDesc d = descs[tid];
    uint32_t crc = 0xFFFFFFFFu;
    uint32_t in_p = d.in_offset;
    uint32_t out_p = d.out_offset;
    for (uint32_t i = 0; i < d.out_len; ++i) {
        uint8_t b = in_buf[in_p + i];
        out_buf[out_p + i] = b;
        crc = crc32_byte(crc, b);
    }
    out_crcs[tid] = ~crc;
}

struct BitReader {
    device const uint8_t* data;
    uint32_t pos;
    uint32_t end;
    uint64_t bitbuf;
    uint32_t bits;

    inline void refill() {
        while (bits <= 56 && pos < end) {
            bitbuf |= uint64_t(data[pos++]) << bits;
            bits += 8;
        }
    }

    inline uint32_t read_bits(uint32_t n) {
        if (bits < n) refill();
        uint32_t v = uint32_t(bitbuf & ((1ull << n) - 1ull));
        bitbuf >>= n;
        bits -= n;
        return v;
    }

    inline void align_byte() {
        uint32_t drop = bits & 7u;
        bitbuf >>= drop;
        bits -= drop;
    }

    inline uint8_t read_aligned_byte() {
        if (bits >= 8) {
            uint8_t b = uint8_t(bitbuf & 0xFFu);
            bitbuf >>= 8;
            bits -= 8;
            return b;
        }
        return (pos < end) ? data[pos++] : 0;
    }
};

inline uint32_t rev_bits(uint32_t v, uint32_t n) {
    uint32_t r = 0;
    for (uint32_t i = 0; i < n; ++i) {
        r = (r << 1) | ((v >> i) & 1u);
    }
    return r;
}

// Decode one RFC 1951 Fixed-Huffman literal/length symbol directly from bitbuf.
inline uint32_t decode_fixed_ll(thread BitReader& br) {
    if (br.bits < 9) br.refill();
    uint32_t b7 = rev_bits(uint32_t(br.bitbuf & 0x7Fu), 7);
    if (b7 <= 23u) {
        br.bitbuf >>= 7;
        br.bits -= 7;
        return 256u + b7;
    }
    uint32_t b8 = rev_bits(uint32_t(br.bitbuf & 0xFFu), 8);
    if (b8 >= 48u && b8 <= 191u) {
        br.bitbuf >>= 8;
        br.bits -= 8;
        return b8 - 48u;
    }
    if (b8 >= 192u && b8 <= 199u) {
        br.bitbuf >>= 8;
        br.bits -= 8;
        return 280u + (b8 - 192u);
    }
    uint32_t b9 = rev_bits(uint32_t(br.bitbuf & 0x1FFu), 9);
    br.bitbuf >>= 9;
    br.bits -= 9;
    return 144u + (b9 - 400u);
}

// Kernel 2: Real RFC 1951 Fixed-Huffman + Stored DEFLATE inflate + CRC-32 (1 thread per chunk).
kernel void deflate_fixed_inflate_kernel(
    device const uint8_t* in_buf [[buffer(0)]],
    device uint8_t* out_buf [[buffer(1)]],
    device const ChunkDesc* descs [[buffer(2)]],
    device uint32_t* out_crcs [[buffer(3)]],
    device uint32_t* out_status [[buffer(4)]],
    constant uint32_t& num_chunks [[buffer(5)]],
    uint tid [[thread_position_in_grid]]
) {
    if (tid >= num_chunks) return;
    ChunkDesc d = descs[tid];
    BitReader br;
    br.data = in_buf;
    br.pos = d.in_offset;
    br.end = d.in_offset + d.in_len;
    br.bitbuf = 0;
    br.bits = 0;
    br.refill();

    uint32_t out_base = d.out_offset;
    uint32_t out_pos = 0;
    uint32_t out_limit = d.out_len;
    uint32_t crc = 0xFFFFFFFFu;
    uint32_t ok = 1u;

    bool done = false;
    while (!done) {
        uint32_t bfinal = br.read_bits(1);
        uint32_t btype = br.read_bits(2);
        if (btype == 0u) {
            br.align_byte();
            uint16_t lo = uint16_t(br.read_aligned_byte());
            uint16_t hi = uint16_t(br.read_aligned_byte());
            uint16_t len = lo | (hi << 8);
            uint16_t nlo = uint16_t(br.read_aligned_byte());
            uint16_t nhi = uint16_t(br.read_aligned_byte());
            uint16_t nlen = nlo | (nhi << 8);
            if ((len ^ nlen) != 0xFFFFu || out_pos + len > out_limit) {
                ok = 0u;
                break;
            }
            for (uint32_t i = 0; i < len; ++i) {
                uint8_t b = br.read_aligned_byte();
                out_buf[out_base + out_pos++] = b;
                crc = crc32_byte(crc, b);
            }
        } else if (btype == 1u) {
            while (true) {
                uint32_t sym = decode_fixed_ll(br);
                if (sym < 256u) {
                    if (out_pos >= out_limit) { ok = 0u; break; }
                    uint8_t b = uint8_t(sym);
                    out_buf[out_base + out_pos++] = b;
                    crc = crc32_byte(crc, b);
                } else if (sym == 256u) {
                    break;
                } else if (sym <= 285u) {
                    uint32_t li = sym - 257u;
                    uint32_t length = uint32_t(LEN_BASE[li]) + (LEN_EXTRA[li] > 0 ? br.read_bits(LEN_EXTRA[li]) : 0u);
                    uint32_t dsym = rev_bits(br.read_bits(5), 5);
                    if (dsym >= 30u) { ok = 0u; break; }
                    uint32_t dist = uint32_t(DIST_BASE[dsym]) + (DIST_EXTRA[dsym] > 0 ? br.read_bits(DIST_EXTRA[dsym]) : 0u);
                    if (dist == 0u || dist > out_pos || out_pos + length > out_limit) {
                        ok = 0u;
                        break;
                    }
                    for (uint32_t i = 0; i < length; ++i) {
                        uint8_t b = out_buf[out_base + out_pos - dist];
                        out_buf[out_base + out_pos++] = b;
                        crc = crc32_byte(crc, b);
                    }
                } else {
                    ok = 0u;
                    break;
                }
            }
            if (ok == 0u) break;
        } else {
            ok = 0u;
            break;
        }
        if (bfinal != 0u) done = true;
    }

    if (out_pos != out_limit) ok = 0u;
    out_crcs[tid] = ~crc;
    out_status[tid] = ok;
}
"""#

struct ChunkDesc {
    var in_offset: UInt32
    var in_len: UInt32
    var out_offset: UInt32
    var out_len: UInt32
}

func deflateFixedRaw(_ input: UnsafePointer<UInt8>, len: Int) -> [UInt8] {
    var stream = z_stream()
    let initRc = deflateInit2_(
        &stream,
        6,
        Z_DEFLATED,
        -15,
        8,
        Z_FIXED,
        ZLIB_VERSION,
        Int32(MemoryLayout<z_stream>.size)
    )
    precondition(initRc == Z_OK, "deflateInit2 failed: \(initRc)")
    defer { deflateEnd(&stream) }

    let bound = Int(deflateBound(&stream, uLong(len))) + 64
    var out = [UInt8](repeating: 0, count: bound)
    stream.next_in = UnsafeMutablePointer(mutating: input)
    stream.avail_in = uInt(len)
    out.withUnsafeMutableBufferPointer { outPtr in
        stream.next_out = outPtr.baseAddress
        stream.avail_out = uInt(bound)
        let rc = deflate(&stream, Z_FINISH)
        precondition(rc == Z_STREAM_END, "deflate Z_FINISH failed: \(rc)")
    }
    out.removeSubrange(Int(stream.total_out)..<out.count)
    return out
}

func inflateRawCPU(
    inPtr: UnsafePointer<UInt8>,
    inLen: Int,
    outPtr: UnsafeMutablePointer<UInt8>,
    outLen: Int
) -> UInt32 {
    var stream = z_stream()
    let initRc = inflateInit2_(
        &stream,
        -15,
        ZLIB_VERSION,
        Int32(MemoryLayout<z_stream>.size)
    )
    precondition(initRc == Z_OK, "inflateInit2 failed: \(initRc)")
    defer { inflateEnd(&stream) }

    stream.next_in = UnsafeMutablePointer(mutating: inPtr)
    stream.avail_in = uInt(inLen)
    stream.next_out = outPtr
    stream.avail_out = uInt(outLen)
    let rc = inflate(&stream, Z_FINISH)
    precondition(rc == Z_STREAM_END && Int(stream.total_out) == outLen, "CPU inflate failed: \(rc)")
    let crc = zlib.crc32(0, outPtr, uInt(outLen))
    return UInt32(crc)
}

func makeRealisticData(size: Int) -> [UInt8] {
    let tpl: [UInt8] = Array("{\"event\":\"request\",\"service\":\"edge-gw\",\"status\":200,\"region\":\"eu-central-1\",\"trace\":\"".utf8)
    let hex: [UInt8] = Array("0123456789abcdef".utf8)
    var out = [UInt8](repeating: 0, count: size)
    var s: UInt64 = 0x9E37_79B9_7F4A_7C15
    var pos = 0
    while pos < size {
        let take = min(tpl.count, size - pos)
        for i in 0..<take { out[pos + i] = tpl[i] }
        pos += take
        for _ in 0..<24 where pos < size {
            s = s &* 6364136223846793005 &+ 1442695040888963407
            out[pos] = hex[Int((s >> 28) & 0xF)]
            pos += 1
        }
        if pos < size {
            out[pos] = 10
            pos += 1
        }
    }
    return out
}

func nowSeconds() -> Double {
    var ts = timespec()
    clock_gettime(CLOCK_UPTIME_RAW, &ts)
    return Double(ts.tv_sec) + Double(ts.tv_nsec) * 1e-9
}

let args = CommandLine.arguments
let totalMiB = args.count > 1 ? (Int(args[1]) ?? 128) : 128
let chunkKiB = args.count > 2 ? (Int(args[2]) ?? 64) : 64
let totalBytes = totalMiB * 1024 * 1024
let chunkBytes = chunkKiB * 1024
let numChunks = totalBytes / chunkBytes

guard let device = MTLCreateSystemDefaultDevice() else {
    fputs("error: no Metal GPU device available\n", stderr)
    exit(1)
}
guard let queue = device.makeCommandQueue() else {
    fputs("error: failed to create Metal command queue\n", stderr)
    exit(1)
}

print("M4.5 Metal DEFLATE Kill-Gate Probe")
print("  GPU:        \(device.name) (UMA=\(device.hasUnifiedMemory))")
print("  CPU cores:  \(ProcessInfo.processInfo.activeProcessorCount)")
print("  Workload:   \(totalMiB) MiB uncompressed (\(numChunks) chunks x \(chunkKiB) KiB)")

let library = try device.makeLibrary(source: metalShaderSource, options: nil)
let storedPSO = try device.makeComputePipelineState(function: library.makeFunction(name: "stored_copy_crc_kernel")!)
let fixedPSO = try device.makeComputePipelineState(function: library.makeFunction(name: "deflate_fixed_inflate_kernel")!)

print("Generating and compressing \(numChunks) independent Z_FIXED chunks...")
let plain = makeRealisticData(size: totalBytes)
let compChunksPtr = UnsafeMutablePointer<[UInt8]>.allocate(capacity: numChunks)
compChunksPtr.initialize(repeating: [], count: numChunks)
defer {
    compChunksPtr.deinitialize(count: numChunks)
    compChunksPtr.deallocate()
}
plain.withUnsafeBufferPointer { plainBuf in
    DispatchQueue.concurrentPerform(iterations: numChunks) { i in
        compChunksPtr[i] = deflateFixedRaw(plainBuf.baseAddress!.advanced(by: i * chunkBytes), len: chunkBytes)
    }
}

var totalCompBytes = 0
for i in 0..<numChunks { totalCompBytes += compChunksPtr[i].count }
let ratio = Double(totalBytes) / Double(max(totalCompBytes, 1))
print(String(format: "  Compressed: %.1f MiB (%.2fx Z_FIXED ratio)\n", Double(totalCompBytes) / (1024 * 1024), ratio))

// Allocate zero-copy UMA MTLResourceStorageModeShared buffers.
let storedInBuf = device.makeBuffer(length: totalBytes, options: .storageModeShared)!
memcpy(storedInBuf.contents(), plain, totalBytes)
let fixedInBuf = device.makeBuffer(length: totalCompBytes, options: .storageModeShared)!
let gpuOutBuf = device.makeBuffer(length: totalBytes, options: .storageModeShared)!
let cpuOutBuf = UnsafeMutablePointer<UInt8>.allocate(capacity: totalBytes)
defer { cpuOutBuf.deallocate() }

var storedDescs = [ChunkDesc]()
var fixedDescs = [ChunkDesc]()
storedDescs.reserveCapacity(numChunks)
fixedDescs.reserveCapacity(numChunks)

var compCursor = 0
let fixedInPtr = fixedInBuf.contents().assumingMemoryBound(to: UInt8.self)
for i in 0..<numChunks {
    let outOff = i * chunkBytes
    storedDescs.append(ChunkDesc(in_offset: UInt32(outOff), in_len: UInt32(chunkBytes), out_offset: UInt32(outOff), out_len: UInt32(chunkBytes)))
    let clen = compChunksPtr[i].count
    compChunksPtr[i].withUnsafeBufferPointer { cp in
        _ = memcpy(fixedInPtr.advanced(by: compCursor), cp.baseAddress!, clen)
    }
    fixedDescs.append(ChunkDesc(in_offset: UInt32(compCursor), in_len: UInt32(clen), out_offset: UInt32(outOff), out_len: UInt32(chunkBytes)))
    compCursor += clen
}

let storedDescBuf = device.makeBuffer(bytes: storedDescs, length: numChunks * MemoryLayout<ChunkDesc>.stride, options: .storageModeShared)!
let fixedDescBuf = device.makeBuffer(bytes: fixedDescs, length: numChunks * MemoryLayout<ChunkDesc>.stride, options: .storageModeShared)!
let crcBuf = device.makeBuffer(length: numChunks * MemoryLayout<UInt32>.stride, options: .storageModeShared)!
let statusBuf = device.makeBuffer(length: numChunks * MemoryLayout<UInt32>.stride, options: .storageModeShared)!
var countU32 = UInt32(numChunks)

func runMetal(pso: MTLComputePipelineState, inBuf: MTLBuffer, descBuf: MTLBuffer, withStatus: Bool) -> Double {
    let t0 = nowSeconds()
    let cmd = queue.makeCommandBuffer()!
    let enc = cmd.makeComputeCommandEncoder()!
    enc.setComputePipelineState(pso)
    enc.setBuffer(inBuf, offset: 0, index: 0)
    enc.setBuffer(gpuOutBuf, offset: 0, index: 1)
    enc.setBuffer(descBuf, offset: 0, index: 2)
    enc.setBuffer(crcBuf, offset: 0, index: 3)
    if withStatus {
        enc.setBuffer(statusBuf, offset: 0, index: 4)
        enc.setBytes(&countU32, length: MemoryLayout<UInt32>.stride, index: 5)
    } else {
        enc.setBytes(&countU32, length: MemoryLayout<UInt32>.stride, index: 4)
    }
    let tgWidth = min(pso.maxTotalThreadsPerThreadgroup, 64)
    enc.dispatchThreads(MTLSize(width: numChunks, height: 1, depth: 1),
                        threadsPerThreadgroup: MTLSize(width: tgWidth, height: 1, depth: 1))
    enc.endEncoding()
    cmd.commit()
    cmd.waitUntilCompleted()
    return nowSeconds() - t0
}

// Warmup + 3 timed runs for each benchmark.
let rounds = 3

// 1. Stored copy + CRC-32
_ = runMetal(pso: storedPSO, inBuf: storedInBuf, descBuf: storedDescBuf, withStatus: false)
var gpuStoredTimes = [Double]()
for _ in 0..<rounds {
    gpuStoredTimes.append(runMetal(pso: storedPSO, inBuf: storedInBuf, descBuf: storedDescBuf, withStatus: false))
}
gpuStoredTimes.sort()
let gpuStoredMed = gpuStoredTimes[rounds / 2]

var cpuStoredCrcs = [UInt32](repeating: 0, count: numChunks)
var cpuStoredTimes = [Double]()
for _ in 0..<rounds {
    let t0 = nowSeconds()
    plain.withUnsafeBufferPointer { plainBuf in
        cpuStoredCrcs.withUnsafeMutableBufferPointer { crcPtr in
            DispatchQueue.concurrentPerform(iterations: numChunks) { i in
                let off = i * chunkBytes
                memcpy(cpuOutBuf.advanced(by: off), plainBuf.baseAddress!.advanced(by: off), chunkBytes)
                crcPtr[i] = UInt32(zlib.crc32(0, cpuOutBuf.advanced(by: off), uInt(chunkBytes)))
            }
        }
    }
    cpuStoredTimes.append(nowSeconds() - t0)
}
cpuStoredTimes.sort()
let cpuStoredMed = cpuStoredTimes[rounds / 2]

let gpuStoredCrcPtr = crcBuf.contents().assumingMemoryBound(to: UInt32.self)
for i in 0..<numChunks {
    precondition(gpuStoredCrcPtr[i] == cpuStoredCrcs[i], "Stored CRC mismatch at chunk \(i)")
}

// 2. Real RFC 1951 Z_FIXED inflate + CRC-32
_ = runMetal(pso: fixedPSO, inBuf: fixedInBuf, descBuf: fixedDescBuf, withStatus: true)
var gpuFixedTimes = [Double]()
for _ in 0..<rounds {
    gpuFixedTimes.append(runMetal(pso: fixedPSO, inBuf: fixedInBuf, descBuf: fixedDescBuf, withStatus: true))
}
gpuFixedTimes.sort()
let gpuFixedMed = gpuFixedTimes[rounds / 2]

let statusPtr = statusBuf.contents().assumingMemoryBound(to: UInt32.self)
let gpuFixedCrcPtr = crcBuf.contents().assumingMemoryBound(to: UInt32.self)
for i in 0..<numChunks {
    precondition(statusPtr[i] == 1, "GPU fixed inflate reported failure on chunk \(i)")
}

var cpuFixedCrcs = [UInt32](repeating: 0, count: numChunks)
var cpuFixedTimes = [Double]()
for _ in 0..<rounds {
    let t0 = nowSeconds()
    cpuFixedCrcs.withUnsafeMutableBufferPointer { crcPtr in
        DispatchQueue.concurrentPerform(iterations: numChunks) { i in
            let d = fixedDescs[i]
            crcPtr[i] = inflateRawCPU(
                inPtr: fixedInPtr.advanced(by: Int(d.in_offset)),
                inLen: Int(d.in_len),
                outPtr: cpuOutBuf.advanced(by: Int(d.out_offset)),
                outLen: Int(d.out_len)
            )
        }
    }
    cpuFixedTimes.append(nowSeconds() - t0)
}
cpuFixedTimes.sort()
let cpuFixedMed = cpuFixedTimes[rounds / 2]

// Verify bit-for-byte identity & CRC match between Metal GPU and CPU zlib!
for i in 0..<numChunks {
    precondition(gpuFixedCrcPtr[i] == cpuFixedCrcs[i], "Fixed CRC mismatch at chunk \(i)")
}
precondition(memcmp(gpuOutBuf.contents(), cpuOutBuf, totalBytes) == 0, "GPU output bytes differ from CPU output!")

let mib = Double(totalBytes) / (1024.0 * 1024.0)
let storedRatio = cpuStoredMed / gpuStoredMed
let fixedRatio = cpuFixedMed / gpuFixedMed

print("Results (median of \(rounds) runs, bit-exactness verified):")
print(String(format: "  Stored copy+CRC : CPU %.4fs (%.0f MiB/s) | Metal GPU %.4fs (%.0f MiB/s) -> %.2fx",
             cpuStoredMed, mib / cpuStoredMed, gpuStoredMed, mib / gpuStoredMed, storedRatio))
print(String(format: "  Z_FIXED inflate : CPU %.4fs (%.0f MiB/s) | Metal GPU %.4fs (%.0f MiB/s) -> %.2fx",
             cpuFixedMed, mib / cpuFixedMed, gpuFixedMed, mib / gpuFixedMed, fixedRatio))
print("")
// Note: unzippy's CPU libdeflate is typically ~1.8-2.5x faster than system zlib on Apple Silicon.
let estVsLibdeflate = fixedRatio / 2.0
let verdict = estVsLibdeflate >= 1.5 ? "PASS (worth investigating M4.5 Dynamic-Huffman GPU path)" : "FAIL (keep CPU-only libdeflate; do NOT add Metal to src/)"
print(String(format: "Kill-Gate Verdict (vs est. libdeflate = %.2fx, threshold >= 1.50x): %@", estVsLibdeflate, verdict))
