#!/usr/bin/env python3
"""Deterministic 9-corpus benchmark generator for unzippy.

Generates realistic semi-compressible ZIP32/ZIP64 archives and SHA-256
reference manifests into bench/corpora/.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import struct
import time
import zlib

SEED = 20261229
DEFAULT_OUT = Path(__file__).resolve().parent / "corpora"

_TEMPLATES = (
    b'{"ts":"2026-12-29T12:34:56.789Z","level":"INFO","svc":"worker","req":"a1b2c3d4","ms":14.2,"ok":true}\n',
    b"pub fn process_chunk(buf: &[u8], out: &mut Vec<u8>, seed: u64) -> usize {\n",
    b"    let mut acc = seed.wrapping_mul(6364136223846793005).wrapping_add(1);\n",
    b"    for &b in buf { acc = acc.rotate_left(7) ^ (b as u64); out.push(b); }\n",
    b"    acc as usize\n}\n",
    b"SELECT id, parent_id, name, size_bytes, crc32, updated_at FROM entries WHERE active = 1;\n",
    b"[2026-12-29 12:34:56] cache hit ratio=0.942 active_workers=16 queue_depth=42 rss_mb=128\n",
    b"fn main() -> Result<(), Box<dyn std::error::Error>> { println!(\"unzippy bench\"); Ok(()) }\n",
)

# Prebuild a 16 MiB deterministic semi-compressible base slab (~4-5x deflate ratio)
# mixed with pseudo-random tokens so codecs do real Huffman/LZ work.
def _build_base_slab(slab_size: int = 16 << 20) -> bytes:
    buf = bytearray()
    state = SEED
    n_tpl = len(_TEMPLATES)
    while len(buf) < slab_size:
        state = (state * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        tpl = _TEMPLATES[(state >> 32) % n_tpl]
        buf.extend(tpl)
        if (state & 0xF) == 0:
            # Sprinkle deterministic hex noise to keep LZ matches non-trivial.
            buf.extend(f"tok={state:016x} n={(state >> 17) & 0xFFFF:04x}\n".encode("ascii"))
    return bytes(buf[:slab_size])


BASE_SLAB = _build_base_slab()
BASE_SLAB_LEN = len(BASE_SLAB)


def make_payload(size: int, file_id: int) -> bytes:
    """Return a deterministic payload of exact `size` bytes, salted per `file_id`."""
    if size == 0:
        return b""
    offset = ((file_id * 2654435761) & 0xFFFFFFFF) % (BASE_SLAB_LEN - 4096)
    header = f"// id={file_id:08d} seed={SEED} size={size}\n".encode("ascii")
    if size <= len(header):
        return header[:size]
    out = bytearray(size)
    hlen = len(header)
    out[:hlen] = header
    pos = hlen
    cur = offset
    while pos < size:
        take = min(size - pos, BASE_SLAB_LEN - cur)
        out[pos : pos + take] = BASE_SLAB[cur : cur + take]
        pos += take
        cur = (cur + 9973) % (BASE_SLAB_LEN - 4096)
    # Perturb a few interior bytes deterministically per file so files are unique.
    if size > 128:
        stride = max(64, size // 64)
        s = (file_id * 1103515245 + SEED) & 0x7FFFFFFF
        for p in range(hlen + 17, size - 1, stride):
            s = (s * 1103515245 + 12345) & 0x7FFFFFFF
            out[p] = 97 + (s % 26)
    return bytes(out)


def _compress_entry(args: tuple[str, int, int, int]) -> tuple[str, int, int, bytes, str]:
    """Worker: generate payload, compute CRC-32 + SHA-256, compress payload."""
    rel_path, size, file_id, method = args
    data = make_payload(size, file_id)
    crc = zlib.crc32(data) & 0xFFFFFFFF
    sha = hashlib.sha256(data).hexdigest()
    if method == 0:
        comp = data
    elif method == 8:
        co = zlib.compressobj(6, zlib.DEFLATED, -15)
        comp = co.compress(data) + co.flush()
    elif method == 93:
        try:
            from compression import zstd as _py_zstd
        except ImportError as exc:
            raise RuntimeError(
                "zstd-multi requires Python 3.14+ stdlib compression.zstd"
            ) from exc
        comp = _py_zstd.compress(data, level=3)
    else:
        raise ValueError(f"unsupported compression method: {method}")
    return rel_path, size, crc, comp, sha


class _ZipWriter:
    """Minimal, strict ZIP32/ZIP64 writer accepting pre-compressed raw payloads."""

    def __init__(self, path: Path) -> None:
        self._fp = open(path, "wb", buffering=8 << 20)
        self._cd: list[bytes] = []
        self._count = 0
        self._offset = 0
        self._dos_time = (12 << 11) | (0 << 5) | 0  # 12:00:00
        self._dos_date = ((2026 - 1980) << 9) | (12 << 5) | 29  # 2026-12-29

    def add_file(
        self,
        name: str,
        method: int,
        comp: bytes,
        uncomp_size: int,
        crc: int,
        dos_time: int | None = None,
        dos_date: int | None = None,
    ) -> None:
        name_b = name.encode("utf-8")
        comp_size = len(comp)
        lh_off = self._offset
        entry_dos_time = self._dos_time if dos_time is None else dos_time
        entry_dos_date = self._dos_date if dos_date is None else dos_date

        need_lfh_z64 = uncomp_size >= 0xFFFFFFFF or comp_size >= 0xFFFFFFFF
        if need_lfh_z64:
            lfh_comp = 0xFFFFFFFF
            lfh_uncomp = 0xFFFFFFFF
            lfh_extra = struct.pack("<HHQQ", 0x0001, 16, uncomp_size, comp_size)
            ver_need = 45
        else:
            lfh_comp = comp_size
            lfh_uncomp = uncomp_size
            lfh_extra = b""
            ver_need = 20

        flags = 0x0800  # UTF-8
        lfh = struct.pack(
            "<IHHHHHIIIHH",
            0x04034B50,
            ver_need,
            flags,
            method,
            entry_dos_time,
            entry_dos_date,
            crc,
            lfh_comp,
            lfh_uncomp,
            len(name_b),
            len(lfh_extra),
        )
        self._fp.write(lfh)
        self._fp.write(name_b)
        if lfh_extra:
            self._fp.write(lfh_extra)
        self._fp.write(comp)
        self._offset += len(lfh) + len(name_b) + len(lfh_extra) + comp_size

        cd_extra_fields = bytearray()
        if uncomp_size >= 0xFFFFFFFF:
            cd_uncomp = 0xFFFFFFFF
            cd_extra_fields.extend(struct.pack("<Q", uncomp_size))
        else:
            cd_uncomp = uncomp_size
        if comp_size >= 0xFFFFFFFF:
            cd_comp = 0xFFFFFFFF
            cd_extra_fields.extend(struct.pack("<Q", comp_size))
        else:
            cd_comp = comp_size
        if lh_off >= 0xFFFFFFFF:
            cd_lh_off = 0xFFFFFFFF
            cd_extra_fields.extend(struct.pack("<Q", lh_off))
        else:
            cd_lh_off = lh_off

        if cd_extra_fields:
            cd_extra = struct.pack("<HH", 0x0001, len(cd_extra_fields)) + bytes(cd_extra_fields)
            cd_ver_need = 45
        else:
            cd_extra = b""
            cd_ver_need = 20

        cd_hdr = struct.pack(
            "<IHHHHHHIIIHHHHHII",
            0x02014B50,
            (3 << 8) | 45,  # version made by: Unix, 4.5
            cd_ver_need,
            flags,
            method,
            entry_dos_time,
            entry_dos_date,
            crc,
            cd_comp,
            cd_uncomp,
            len(name_b),
            len(cd_extra),
            0,  # comment len
            0,  # disk start
            0,  # internal attrs
            (0o100644 << 16),  # regular file 0644
            cd_lh_off,
        )
        self._cd.append(cd_hdr + name_b + cd_extra)
        self._count += 1

    def close(self) -> int:
        cd_offset = self._offset
        cd_bytes = b"".join(self._cd)
        cd_size = len(cd_bytes)
        self._fp.write(cd_bytes)
        self._offset += cd_size

        need_z64 = (
            self._count >= 0xFFFF
            or cd_size >= 0xFFFFFFFF
            or cd_offset >= 0xFFFFFFFF
        )
        if need_z64:
            eocd64_off = self._offset
            eocd64 = struct.pack(
                "<IQHHIIQQQQ",
                0x06064B50,
                44,
                (3 << 8) | 45,
                45,
                0,
                0,
                self._count,
                self._count,
                cd_size,
                cd_offset,
            )
            loc64 = struct.pack("<IIQI", 0x07064B50, 0, eocd64_off, 1)
            self._fp.write(eocd64)
            self._fp.write(loc64)
            self._offset += len(eocd64) + len(loc64)

        eocd_count = 0xFFFF if self._count >= 0xFFFF else self._count
        eocd_cd_size = 0xFFFFFFFF if cd_size >= 0xFFFFFFFF else cd_size
        eocd_cd_off = 0xFFFFFFFF if cd_offset >= 0xFFFFFFFF else cd_offset
        eocd = struct.pack(
            "<IHHHHIIH",
            0x06054B50,
            0,
            0,
            eocd_count,
            eocd_count,
            eocd_cd_size,
            eocd_cd_off,
            0,
        )
        self._fp.write(eocd)
        self._offset += len(eocd)
        self._fp.close()
        return self._offset


def _corpus_specs(name: str) -> tuple[int, list[tuple[str, int, int, int]]]:
    """Return (method, list of (rel_path, size, file_id, method))."""
    specs: list[tuple[str, int, int, int]] = []
    if name == "tiny-archive":
        sizes = [4096, 8192, 16384, 16384, 20480]
        for i, sz in enumerate(sizes):
            specs.append((f"tiny_{i}.txt", sz, i, 8))
        return 8, specs

    if name == "small-flat":
        for i in range(20_000):
            specs.append((f"f_{i:05d}.txt", 4096, i, 8))
        return 8, specs

    if name == "flat-medium":
        for i in range(8_000):
            specs.append((f"m_{i:04d}.log", 32 * 1024, i, 8))
        return 8, specs

    if name == "small-nested":
        for i in range(40_000):
            d = i % 256
            sz = 1024 + ((i * 7919) % (7 * 1024 + 1))  # 1 KiB..8 KiB
            specs.append((f"d{d // 16:02d}/s{d % 16:02d}/file_{i:05d}.txt", sz, i, 8))
        return 8, specs

    if name == "many-dirs":
        # 30,000 x 2 KiB files across 5,000 nested directories (6 files/dir).
        for i in range(30_000):
            d = i % 5_000
            l0 = d // 250  # 0..19
            l1 = (d // 25) % 10  # 0..9
            l2 = d % 25  # 0..24
            specs.append((f"t{l0:02d}/m{l1:02d}/b{l2:02d}/f_{i:05d}.txt", 2048, i, 8))
        return 8, specs

    if name == "mixed-tree":
        # ~5,000 files ranging 1 KiB..10 MiB, ~500 MiB total.
        fid = 0
        # 16 large files (~10 MiB each = 160 MiB)
        for i in range(16):
            specs.append((f"assets/big_{i:02d}.bin", 10 << 20, fid, 8))
            fid += 1
        # 100 medium-large files (1..3 MiB, ~200 MiB)
        for i in range(100):
            sz = (1 << 20) + ((i * 131071) % (2 << 20))
            specs.append((f"data/g{i % 10:02d}/med_{i:03d}.dat", sz, fid, 8))
            fid += 1
        # 400 medium files (128..512 KiB, ~128 MiB)
        for i in range(400):
            sz = (128 << 10) + ((i * 65521) % (384 << 10))
            specs.append((f"lib/p{i % 20:02d}/mod_{i:03d}.rs", sz, fid, 8))
            fid += 1
        # 4,484 small files (1..8 KiB, ~20 MiB)
        for i in range(4484):
            sz = 1024 + ((i * 3571) % (7 * 1024 + 1))
            specs.append((f"src/d{i % 64:02d}/s{i % 8:02d}/f_{i:04d}.txt", sz, fid, 8))
            fid += 1
        return 8, specs

    if name == "large-multi":
        for i in range(32):
            specs.append((f"chunk_{i:02d}.dat", 32 << 20, i, 8))
        return 8, specs

    if name == "single-huge":
        return 8, [("huge_2g.log", 2 << 30, 0, 8)]

    if name == "stored-large":
        for i in range(32):
            specs.append((f"stored_{i:02d}.bin", 32 << 20, i, 0))
        return 0, specs

    if name == "zstd-multi":
        for i in range(32):
            specs.append((f"zstd_{i:02d}.bin", 32 << 20, i, 93))
        return 93, specs

    if name == "huge-plus-many":
        # 1 x 512 MiB realistic Deflate + 40 x 5 MiB realistic Deflate (~6.5x neighbors)
        specs.append(("huge_512m.log", 512 << 20, 0, 8))
        for i in range(40):
            specs.append((f"nbr_{i:02d}.dat", 5 << 20, 1 + i, 8))
        return 8, specs

    if name == "huge-plus-20k-small":
        specs.append(("huge_256m.log", 256 << 20, 0, 8))
        for i in range(20_000):
            specs.append((f"s/f_{i:05d}.txt", 1024, 1 + i, 8))
        return 8, specs

    if name == "three-large-plus-20k-small":
        for i in range(3):
            specs.append((f"med_{i}.dat", 5 << 20, i, 8))
        for i in range(20_000):
            specs.append((f"s/f_{i:05d}.txt", 1024, 10 + i, 8))
        return 8, specs

    if name == "equal-huge-plus-sidecars":
        n = int(os.environ.get("UNZIPPY_CORPUS_N", "5"))
        for i in range(n):
            specs.append((f"tile_{i:02d}.tif", 64 << 20, i, 8))
            specs.append((f"tile_{i:02d}.tfw", 100, 1000 + i, 8))
        return 8, specs

    if name == "multi-huge":
        for i in range(4):
            specs.append((f"huge_{i}.dat", 128 << 20, i, 8))
        return 8, specs

    if name == "workers-equal-huge":
        n = max(2, os.cpu_count() or 8)
        for i in range(n):
            specs.append((f"w_{i:02d}.dat", 128 << 20, i, 8))
        return 8, specs

    if name == "workers-half-equal-huge":
        n = max(2, (os.cpu_count() or 8) // 2)
        for i in range(n):
            specs.append((f"wh_{i:02d}.dat", 128 << 20, i, 8))
        return 8, specs

    if name == "single-medium-20m-100m":
        for sz_mib in (20, 50, 100):
            specs.append((f"m_{sz_mib}m.dat", sz_mib << 20, sz_mib, 8))
        return 8, specs

    if name == "stored-huge":
        return 0, [("stored_1g.bin", 1 << 30, 0, 0)]

    if name == "five-stored-large":
        for i in range(5):
            specs.append((f"stored_{i}.bin", 200 << 20, i, 0))
        return 0, specs

    if name == "stored-med-verify":
        for i in range(16):
            specs.append((f"stored_med_{i:02d}.bin", 16 << 20, i, 0))
        return 0, specs

    raise ValueError(f"unknown corpus: {name}")


ALL_CORPORA = [
    "tiny-archive",
    "small-flat",
    "flat-medium",
    "small-nested",
    "many-dirs",
    "mixed-tree",
    "large-multi",
    "single-huge",
    "stored-large",
]


def _generate_single_huge(zip_path: Path, manifest_path: Path) -> None:
    """Stream-compress the 2 GiB single-huge corpus without holding 2 GiB in RAM."""
    total_size = 2 << 30
    chunk_size = 8 << 20
    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    written = 0
    block_idx = 0
    while written < total_size:
        take = min(chunk_size, total_size - written)
        off = ((block_idx * 2654435761) & 0xFFFFFFFF) % (BASE_SLAB_LEN - 4096)
        chunk = BASE_SLAB[off : off + take] if off + take <= BASE_SLAB_LEN else make_payload(take, block_idx)
        sha.update(chunk)
        crc = zlib.crc32(chunk, crc) & 0xFFFFFFFF
        comp_parts.append(co.compress(chunk))
        written += take
        block_idx += 1
    comp_parts.append(co.flush())
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("huge_2g.log", 8, comp, total_size, crc)
    zip_bytes = zw.close()

    manifest = {
        "corpus": "single-huge",
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"huge_2g.log": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


V3_CORPORA = [
    "dir-ordered-tree",
    "real-bins-1m-16m",
    "single-comp-5m",
    "single-comp-10m",
    "single-comp-20m",
    "single-comp-30m",
    "stored-med-verify",
    "uneven-binary-512m",
    "sync-flush-binary-512m",
]

OPTIONAL_CORPORA = [
    "single-huge-real",
    "zstd-multi",
    "huge-plus-many",
    "huge-plus-20k-small",
    "three-large-plus-20k-small",
    "equal-huge-plus-sidecars",
    "multi-huge",
    "workers-equal-huge",
    "workers-half-equal-huge",
    "single-medium-20m-100m",
    "huge-incompressible",
    "stored-huge",
    "five-stored-large",
    "zstd-multiframe-huge",
    *V3_CORPORA,
]

_BIN_SLAB_CACHE: dict[str, bytes] = {}


def _get_binary_slab(kind: str) -> bytes:
    """Lazily build deterministic binary-like slabs with targeted deflate ratios."""
    cached = _BIN_SLAB_CACHE.get(kind)
    if cached is not None:
        return cached

    if kind == "medium":
        # Realistic ELF/.so/.rlib-like ~3.0-3.3x deflate ratio (16 MiB slab).
        size = 16 << 20
        out = bytearray(size)
        opcodes = (
            b"\x55\x48\x89\xe5\x41\x57\x41\x56\x41\x55\x41\x54\x53\x48\x83\xec\x28\x48\x8b\x45\xf8\x48\x89\xc7\xe8\x00\x00\x00\x00\x85\xc0\x0f",
            b"\x48\x8b\x45\xf8\x48\x89\xc7\xe8\x00\x00\x00\x00\x85\xc0\x0f\x84\x18\x00\x00\x00\x48\x8b\x7d\xe8\x48\x83\xc7\x10\x48\x89\xde\x90",
            b"\x48\x83\xc4\x28\x5b\x41\x5c\x41\x5d\x41\x5e\x41\x5f\x5d\xc3\x90\x66\x2e\x0f\x1f\x84\x00\x00\x00\x00\x00\x0f\x1f\x44\x00\x00\x90",
            b"\x00\x00\x00\x00\x00\x00\x00\x00_ZN7unzippy4core6decode17h0123456789abcdefE\x00\x00\x00\x00",
        )
        pos = 0
        blk = 0
        s = SEED ^ 0x517CC1B727220A95
        while pos < size:
            s = (s * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
            mode = (blk * 7 + (s >> 56)) % 10
            if mode == 0:
                # High-entropy immediate/constant/debug bytes (40 B, ~12.5% raw volume).
                d = hashlib.blake2b(struct.pack("<QQ", s, blk), digest_size=40).digest()
                end = min(size, pos + 40)
                out[pos:end] = d[: end - pos]
                pos = end
            elif mode < 6:
                # Structured machine code with realistic varying displacements (32 B).
                tpl = bytearray(opcodes[(s >> 32) & 3])
                tpl[4] = (s >> 8) & 0xFF
                tpl[11] = (s >> 16) & 0xFF
                tpl[19] = (s >> 24) & 0xFF
                tpl[27] = (s >> 40) & 0xFF
                end = min(size, pos + len(tpl))
                out[pos:end] = tpl[: end - pos]
                pos = end
            else:
                # Relocation / symbol table records with small structured deltas (32 B).
                rec = struct.pack(
                    "<QQQQ",
                    0x0000_0000_0040_0000 + ((blk * 64) & 0xFFFFF),
                    (s & 0xFFF) << 4,
                    0x0000_0007_0000_0000 | (blk & 0xFFFF),
                    (s >> 48) & 0xFFFF,
                )
                end = min(size, pos + len(rec))
                out[pos:end] = rec[: end - pos]
                pos = end
            blk += 1
        data = bytes(out)
    elif kind == "high_entropy":
        # ~1.12x deflate ratio (8 MiB slab) mimicking embedded compressed/crypto blobs.
        size = 8 << 20
        out = bytearray(size)
        pos = 0
        blk = 0
        while pos < size:
            d = hashlib.blake2b(struct.pack("<QQ", SEED ^ 0xCAFEBABE, blk), digest_size=64).digest()
            end = min(size, pos + 64)
            out[pos:end] = d[: end - pos]
            pos = end
            blk += 1
        data = bytes(out)
    elif kind == "sparse":
        # ~12-16x deflate ratio (8 MiB slab) mimicking .bss-like zero-padded tables & repeated symbols.
        size = 8 << 20
        out = bytearray(size)
        sym = b"_ZN7unzippy8parallel12decode_chunkE\x00" + (b"\x00" * 96)
        pos = 0
        blk = 0
        while pos < size:
            if (blk & 31) == 0:
                chunk = struct.pack("<QQ", blk, (blk * 2654435761) & 0xFFFFFFFF) + sym
            else:
                chunk = sym
            end = min(size, pos + len(chunk))
            out[pos:end] = chunk[: end - pos]
            pos = end
            blk += 1
        data = bytes(out)
    else:
        raise ValueError(f"unknown binary slab kind: {kind}")

    _BIN_SLAB_CACHE[kind] = data
    return data


def _make_binary_payload(size: int, file_id: int, kind: str = "medium") -> bytes:
    slab = _get_binary_slab(kind)
    slab_len = len(slab)
    if size == 0:
        return b""
    offset = ((file_id * 104729 + 17) & 0xFFFFFFFF) % (slab_len - 4096)
    header = struct.pack("<4sQQI", b"\x7fELF", SEED, size, file_id)
    if size <= len(header):
        return header[:size]
    out = bytearray(size)
    hlen = len(header)
    out[:hlen] = header
    pos = hlen
    cur = offset
    while pos < size:
        take = min(size - pos, slab_len - cur)
        out[pos : pos + take] = slab[cur : cur + take]
        pos += take
        cur = (cur + 65521) % (slab_len - 4096)
    return bytes(out)


def _generate_dir_ordered_tree(zip_path: Path, manifest_path: Path, workers: int) -> None:
    """20,000 files in 256 directories, directory-ordered, ~3x ratio, mixed DOS timestamps."""
    _get_binary_slab("medium")
    specs: list[tuple[str, int, int, int, int]] = []
    fid = 0
    for d in range(256):
        n_files = 79 if d < 32 else 78
        dir_prefix = f"d{d // 16:02d}/s{d % 16:02d}"
        for j in range(n_files):
            sz = 1024 + (((fid * 7919) + d * 131) % (7 * 1024 + 1))
            # Mixed distinct DOS timestamps spanning 2020-2026 across all 12 months (winter & summer).
            year = 2020 + ((fid * 7 + d) % 7)
            month = 1 + ((fid * 13 + j) % 12)
            day = 1 + ((fid * 17 + d * 3) % 28)
            hour = (fid * 5 + j) % 24
            minute = (fid * 11 + d) % 60
            sec2 = (fid * 3 + j) % 30
            dos_date = ((year - 1980) << 9) | (month << 5) | day
            dos_time = (hour << 11) | (minute << 5) | sec2
            specs.append((f"{dir_prefix}/f_{fid:05d}.bin", sz, fid, dos_time, dos_date))
            fid += 1

    def _work(item: tuple[str, int, int, int, int]) -> tuple[str, int, int, bytes, str, int, int]:
        rel_path, size, file_id, dt, dd = item
        data = _make_binary_payload(size, file_id, "medium")
        crc = zlib.crc32(data) & 0xFFFFFFFF
        sha = hashlib.sha256(data).hexdigest()
        co = zlib.compressobj(6, zlib.DEFLATED, -15)
        comp = co.compress(data) + co.flush()
        return rel_path, size, crc, comp, sha, dt, dd

    zw = _ZipWriter(zip_path)
    files_meta: dict[str, dict[str, object]] = {}
    dirs_set: set[str] = set()
    total_bytes = 0
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for start in range(0, len(specs), 2048):
            for rel_path, size, crc, comp, sha, dt, dd in pool.map(_work, specs[start : start + 2048]):
                zw.add_file(rel_path, 8, comp, size, crc, dos_time=dt, dos_date=dd)
                files_meta[rel_path] = {"size": size, "sha256": sha}
                total_bytes += size
                parent = rel_path.rsplit("/", 1)[0]
                while parent and parent not in dirs_set:
                    dirs_set.add(parent)
                    parent = parent.rsplit("/", 1)[0] if "/" in parent else ""
    zip_bytes = zw.close()
    manifest = {
        "corpus": "dir-ordered-tree",
        "seed": SEED,
        "method": "deflate",
        "file_count": len(specs),
        "dir_count": len(dirs_set),
        "total_bytes": total_bytes,
        "zip_bytes": zip_bytes,
        "dirs": sorted(dirs_set),
        "files": files_meta,
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_real_bins_1m_16m(zip_path: Path, manifest_path: Path, workers: int) -> None:
    """198 realistic binary-like files sized 1-16 MiB (~699 MiB total, ~3x ratio) for Wave 1C."""
    _get_binary_slab("medium")
    specs: list[tuple[str, int, int]] = []
    # Deterministic distribution across 1..16 MiB summing to ~699 MiB across 198 files.
    for i in range(198):
        if i < 120:
            sz = (1 << 20) + ((i * 262147) % (2 << 20))  # 1..3 MiB
        elif i < 170:
            sz = (3 << 20) + ((i * 524287) % (5 << 20))  # 3..8 MiB
        else:
            sz = (8 << 20) + ((i * 1048573) % (8 << 20))  # 8..16 MiB
        specs.append((f"lib/mod_{i // 20:02d}/bin_{i:03d}.so", sz, i))

    def _work(item: tuple[str, int, int]) -> tuple[str, int, int, bytes, str]:
        rel_path, size, file_id = item
        data = _make_binary_payload(size, file_id, "medium")
        crc = zlib.crc32(data) & 0xFFFFFFFF
        sha = hashlib.sha256(data).hexdigest()
        co = zlib.compressobj(6, zlib.DEFLATED, -15)
        comp = co.compress(data) + co.flush()
        return rel_path, size, crc, comp, sha

    zw = _ZipWriter(zip_path)
    files_meta: dict[str, dict[str, object]] = {}
    dirs_set: set[str] = set()
    total_bytes = 0
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for start in range(0, len(specs), 8):
            for rel_path, size, crc, comp, sha in pool.map(_work, specs[start : start + 8]):
                zw.add_file(rel_path, 8, comp, size, crc)
                files_meta[rel_path] = {"size": size, "sha256": sha}
                total_bytes += size
                parent = rel_path.rsplit("/", 1)[0]
                while parent and parent not in dirs_set:
                    dirs_set.add(parent)
                    parent = parent.rsplit("/", 1)[0] if "/" in parent else ""
    zip_bytes = zw.close()
    manifest = {
        "corpus": "real-bins-1m-16m",
        "seed": SEED,
        "method": "deflate",
        "file_count": len(specs),
        "dir_count": len(dirs_set),
        "total_bytes": total_bytes,
        "zip_bytes": zip_bytes,
        "dirs": sorted(dirs_set),
        "files": files_meta,
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_single_comp_target(name: str, target_comp_mib: int, zip_path: Path, manifest_path: Path) -> None:
    """Single-entry realistic-ratio Deflate archive sized to ~target_comp_mib compressed (for Wave 1D)."""
    # At ~2.45x medium binary ratio, uncompressed size ~= target_comp_mib * 2.42 MiB.
    total_size = int(target_comp_mib * 2.42 * (1 << 20))
    chunk_size = 8 << 20
    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    written = 0
    idx = 0
    while written < total_size:
        take = min(chunk_size, total_size - written)
        chunk = _make_binary_payload(take, 1000 + target_comp_mib * 100 + idx, "medium")
        sha.update(chunk)
        crc = zlib.crc32(chunk, crc) & 0xFFFFFFFF
        comp_parts.append(co.compress(chunk))
        written += take
        idx += 1
    comp_parts.append(co.flush())
    comp = b"".join(comp_parts)
    del comp_parts

    entry_name = f"payload_{target_comp_mib}m_comp.bin"
    zw = _ZipWriter(zip_path)
    zw.add_file(entry_name, 8, comp, total_size, crc)
    zip_bytes = zw.close()
    manifest = {
        "corpus": name,
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {entry_name: {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_uneven_binary_512m(zip_path: Path, manifest_path: Path) -> None:
    """512 MiB single Deflate entry with strongly uneven local compressibility (~2.8x overall).

    Concatenates high-entropy (~1.1x), typical binary (~3.1x), and sparse symbol/table (~14x)
    sections so local 1-2 MiB compressed spans expand >12-16 MiB and stress Wave 0.2/0.2b/M5.1.
    """
    # 64 MiB repeating pattern x 8 = 512 MiB:
    # 12 MiB high_entropy (~11 MiB comp) + 20 MiB medium (~6.5 MiB comp) + 24 MiB sparse (~1.5 MiB comp) + 8 MiB medium (~2.6 MiB comp)
    # Total per 64 MiB cycle: ~21.6 MiB comp => ~2.96x overall, while sparse section spikes ~16x (~5.4x avg ratio).
    pattern = [
        ("high_entropy", 12 << 20),
        ("medium", 20 << 20),
        ("sparse", 24 << 20),
        ("medium", 8 << 20),
    ]
    total_size = 512 << 20
    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    written = 0
    sec_id = 0
    while written < total_size:
        for kind, sec_len in pattern:
            if written >= total_size:
                break
            rem = min(sec_len, total_size - written)
            sub = 0
            while sub < rem:
                take = min(4 << 20, rem - sub)
                chunk = _make_binary_payload(take, 5000 + sec_id * 16 + (sub >> 22), kind)
                sha.update(chunk)
                crc = zlib.crc32(chunk, crc) & 0xFFFFFFFF
                comp_parts.append(co.compress(chunk))
                sub += take
                written += take
            sec_id += 1
    comp_parts.append(co.flush())
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("uneven_512m.rlib", 8, comp, total_size, crc)
    zip_bytes = zw.close()
    manifest = {
        "corpus": "uneven-binary-512m",
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"uneven_512m.rlib": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_sync_flush_binary_512m(zip_path: Path, manifest_path: Path) -> None:
    """512 MiB realistic binary Deflate entry with Z_SYNC_FLUSH every 128 KiB (pigz-style, for Wave 1F)."""
    total_size = 512 << 20
    flush_step = 128 << 10
    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    # Mix medium and sparse sections so compressible spans have frequent Z_SYNC_FLUSH empty stored blocks.
    pattern = [("medium", 16 << 20), ("sparse", 16 << 20)]
    written = 0
    sec_id = 0
    while written < total_size:
        for kind, sec_len in pattern:
            if written >= total_size:
                break
            rem = min(sec_len, total_size - written)
            slab_chunk = _make_binary_payload(rem, 9000 + sec_id, kind)
            sha.update(slab_chunk)
            crc = zlib.crc32(slab_chunk, crc) & 0xFFFFFFFF
            mv = memoryview(slab_chunk)
            for off in range(0, rem, flush_step):
                piece = mv[off : off + flush_step]
                comp_parts.append(co.compress(piece))
                comp_parts.append(co.flush(zlib.Z_SYNC_FLUSH))
            written += rem
            sec_id += 1
    comp_parts.append(co.flush(zlib.Z_FINISH))
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("sync_flush_512m.bin", 8, comp, total_size, crc)
    zip_bytes = zw.close()
    manifest = {
        "corpus": "sync-flush-binary-512m",
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"sync_flush_512m.bin": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_huge_incompressible(zip_path: Path, manifest_path: Path) -> None:
    """256 MiB ~2%-compressed Deflate corpus mirroring sksTradhojd04.tif."""
    total_size = 256 << 20
    chunk_size = 8 << 20
    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    rng_state = SEED ^ 0x123456789ABCDEF0
    written = 0
    while written < total_size:
        take = min(chunk_size, total_size - written)
        # Deterministic pseudo-random block with 2% zeroed runs (mirroring GeoTIFF sparsity).
        buf = bytearray(take)
        # Fast deterministic fill using repeated 64 KiB hashed blocks.
        pos = 0
        while pos < take:
            blk = min(65536, take - pos)
            h = hashlib.blake2b(struct.pack("<QQ", rng_state, written + pos), digest_size=64).digest()
            raw = (h * (blk // 64 + 1))[:blk]
            # Make ~98% incompressible via counter-mixed sha256 blocks
            part = bytearray(blk)
            for off in range(0, blk, 64):
                rng_state = (rng_state * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
                end = min(blk, off + 64)
                if off < 1312:
                    part[off:end] = b"\x00" * (end - off)
                else:
                    d = hashlib.blake2b(struct.pack("<Q", rng_state), digest_size=end - off).digest()
                    part[off:end] = d
            buf[pos : pos + blk] = part
            pos += blk
            _ = raw
        sha.update(buf)
        crc = zlib.crc32(buf, crc) & 0xFFFFFFFF
        comp_parts.append(co.compress(buf))
        written += take
    comp_parts.append(co.flush())
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("incomp_256m.tif", 8, comp, total_size, crc)
    zip_bytes = zw.close()
    manifest = {
        "corpus": "huge-incompressible",
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"incomp_256m.tif": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_zstd_multiframe_huge(zip_path: Path, manifest_path: Path) -> None:
    """1 GiB concatenated multi-frame Zstd archive (16 x 64 MiB frames)."""
    try:
        from compression import zstd as _py_zstd
    except ImportError as exc:
        raise RuntimeError("zstd-multiframe-huge requires Python 3.14+ stdlib compression.zstd") from exc
    frame_size = 64 << 20
    num_frames = 16
    total_size = frame_size * num_frames
    sha = hashlib.sha256()
    crc = 0
    comp_parts: list[bytes] = []
    for i in range(num_frames):
        frame_raw = make_payload(frame_size, 500 + i)
        sha.update(frame_raw)
        crc = zlib.crc32(frame_raw, crc) & 0xFFFFFFFF
        comp_parts.append(_py_zstd.compress(frame_raw, level=3))
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("multiframe_1g.zst", 93, comp, total_size, crc)
    zip_bytes = zw.close()
    manifest = {
        "corpus": "zstd-multiframe-huge",
        "seed": SEED,
        "method": "zstd",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"multiframe_1g.zst": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def _generate_single_huge_real(zip_path: Path, manifest_path: Path) -> None:
    """Stream-compress an optional 1 GiB corpus with realistic ~3-4x deflate ratio."""
    total_size = 1 << 30
    chunk_size = 8 << 20
    templates = (
        b'{"event":"request","service":"edge-gw","status":200,"region":"eu-central-1","payload":"',
        b"SELECT id, user_id, path, size_bytes, crc32 FROM archive_entries ORDER BY offset LIMIT 64; ",
        b"INFO worker=04 elapsed_ms=12.48 bytes_read=65536 cache=hit retry=0 trace=",
        b"pub fn decode_block(src: &[u8], dst: &mut [u8]) -> Result<usize, Error> { Ok(0) } // ",
    )
    slab = bytearray()
    s = SEED ^ 0x9E3779B97F4A7C15
    while len(slab) < (16 << 20):
        s = (s * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        slab.extend(templates[(s >> 32) & 3])
        n_hex = 16 + ((s >> 16) % 24)
        tok = f"{s:016x}{(s ^ 0xA5A5A5A5A5A5A5A5):016x}{(s.bit_count() ^ (s >> 11)) & 0xFFFFFFFF:08x}".encode("ascii")
        slab.extend(tok[:n_hex])
        slab.append(10)
    slab_bytes = bytes(slab[: 16 << 20])
    slab_len = len(slab_bytes)

    sha = hashlib.sha256()
    crc = 0
    co = zlib.compressobj(6, zlib.DEFLATED, -15)
    comp_parts: list[bytes] = []
    written = 0
    idx = 0
    while written < total_size:
        take = min(chunk_size, total_size - written)
        off = ((idx * 104729) % (slab_len - take)) if take < slab_len else 0
        chunk = slab_bytes[off : off + take]
        sha.update(chunk)
        crc = zlib.crc32(chunk, crc) & 0xFFFFFFFF
        comp_parts.append(co.compress(chunk))
        written += take
        idx += 1
    comp_parts.append(co.flush())
    comp = b"".join(comp_parts)
    del comp_parts

    zw = _ZipWriter(zip_path)
    zw.add_file("huge_1g_real.log", 8, comp, total_size, crc)
    zip_bytes = zw.close()

    manifest = {
        "corpus": "single-huge-real",
        "seed": SEED,
        "method": "deflate",
        "file_count": 1,
        "dir_count": 0,
        "total_bytes": total_size,
        "zip_bytes": zip_bytes,
        "dirs": [],
        "files": {"huge_1g_real.log": {"size": total_size, "sha256": sha.hexdigest()}},
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")


def generate_corpus(name: str, out_dir: Path, force: bool, workers: int) -> None:
    zip_path = out_dir / f"{name}.zip"
    manifest_path = out_dir / f"{name}.manifest.json"
    if not force and zip_path.exists() and manifest_path.exists():
        print(f"[skip] {name} (already exists)")
        return

    t0 = time.perf_counter()
    custom_single = {
        "single-huge",
        "single-huge-real",
        "huge-incompressible",
        "zstd-multiframe-huge",
        "dir-ordered-tree",
        "real-bins-1m-16m",
        "single-comp-5m",
        "single-comp-10m",
        "single-comp-20m",
        "single-comp-30m",
        "uneven-binary-512m",
        "sync-flush-binary-512m",
    }
    if name in custom_single:
        if name == "single-huge":
            _generate_single_huge(zip_path, manifest_path)
        elif name == "single-huge-real":
            _generate_single_huge_real(zip_path, manifest_path)
        elif name == "huge-incompressible":
            _generate_huge_incompressible(zip_path, manifest_path)
        elif name == "zstd-multiframe-huge":
            _generate_zstd_multiframe_huge(zip_path, manifest_path)
        elif name == "dir-ordered-tree":
            _generate_dir_ordered_tree(zip_path, manifest_path, workers)
        elif name == "real-bins-1m-16m":
            _generate_real_bins_1m_16m(zip_path, manifest_path, workers)
        elif name == "single-comp-5m":
            _generate_single_comp_target(name, 5, zip_path, manifest_path)
        elif name == "single-comp-10m":
            _generate_single_comp_target(name, 10, zip_path, manifest_path)
        elif name == "single-comp-20m":
            _generate_single_comp_target(name, 20, zip_path, manifest_path)
        elif name == "single-comp-30m":
            _generate_single_comp_target(name, 30, zip_path, manifest_path)
        elif name == "uneven-binary-512m":
            _generate_uneven_binary_512m(zip_path, manifest_path)
        else:
            _generate_sync_flush_binary_512m(zip_path, manifest_path)
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        dt = time.perf_counter() - t0
        ratio = manifest["total_bytes"] / max(1, manifest["zip_bytes"])
        print(
            f"[done] {name:22s} files={manifest['file_count']:5d} "
            f"raw={manifest['total_bytes'] / (1<<20):8.1f} MiB "
            f"zip={manifest['zip_bytes'] / (1<<20):7.1f} MiB ({ratio:.2f}x) "
            f"time={dt:5.1f}s"
        )
        return

    method, specs = _corpus_specs(name)
    zw = _ZipWriter(zip_path)
    files_meta: dict[str, dict[str, object]] = {}
    dirs_set: set[str] = set()
    total_bytes = 0

    with ThreadPoolExecutor(max_workers=workers) as pool:
        # Process in bounded batches to keep peak RSS low on large corpora.
        large_names = {
            "large-multi",
            "stored-large",
            "zstd-multi",
            "huge-plus-many",
            "huge-plus-20k-small",
            "three-large-plus-20k-small",
            "equal-huge-plus-sidecars",
            "multi-huge",
            "workers-equal-huge",
            "workers-half-equal-huge",
            "single-medium-20m-100m",
            "stored-huge",
            "five-stored-large",
            "stored-med-verify",
        }
        batch_size = 2048 if name not in large_names else 4
        for start in range(0, len(specs), batch_size):
            batch = specs[start : start + batch_size]
            for rel_path, size, crc, comp, sha in pool.map(_compress_entry, batch):
                zw.add_file(rel_path, method, comp, size, crc)
                files_meta[rel_path] = {"size": size, "sha256": sha}
                total_bytes += size
                parent = rel_path.rsplit("/", 1)[0] if "/" in rel_path else ""
                while parent and parent not in dirs_set:
                    dirs_set.add(parent)
                    parent = parent.rsplit("/", 1)[0] if "/" in parent else ""

    zip_bytes = zw.close()
    method_name = {0: "stored", 8: "deflate", 93: "zstd"}.get(method, str(method))
    manifest = {
        "corpus": name,
        "seed": SEED,
        "method": method_name,
        "file_count": len(specs),
        "dir_count": len(dirs_set),
        "total_bytes": total_bytes,
        "zip_bytes": zip_bytes,
        "dirs": sorted(dirs_set),
        "files": files_meta,
    }
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    dt = time.perf_counter() - t0
    ratio = total_bytes / max(1, zip_bytes)
    print(
        f"[done] {name:14s} files={len(specs):5d} dirs={len(dirs_set):4d} "
        f"raw={total_bytes / (1<<20):8.1f} MiB "
        f"zip={zip_bytes / (1<<20):7.1f} MiB ({ratio:.2f}x) "
        f"time={dt:5.1f}s"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description="Generate deterministic unzippy benchmark corpora.")
    ap.add_argument("--out-dir", type=Path, default=DEFAULT_OUT)
    ap.add_argument("--corpora", help="Comma-separated list of corpora (default: all 9).")
    ap.add_argument("--force", action="store_true", help="Regenerate existing archives.")
    ap.add_argument("--workers", type=int, default=min(16, os.cpu_count() or 4))
    args = ap.parse_args()

    valid_corpora = ALL_CORPORA + OPTIONAL_CORPORA
    if args.corpora:
        selected: list[str] = []
        for tok in (c.strip() for c in args.corpora.split(",") if c.strip()):
            if tok == "v3":
                selected.extend(V3_CORPORA)
            else:
                selected.append(tok)
    else:
        selected = ALL_CORPORA
    for c in selected:
        if c not in valid_corpora:
            ap.error(f"unknown corpus '{c}'; choose from: {', '.join(valid_corpora)}")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    for name in selected:
        generate_corpus(name, args.out_dir, args.force, args.workers)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
