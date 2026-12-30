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

    def add_file(self, name: str, method: int, comp: bytes, uncomp_size: int, crc: int) -> None:
        name_b = name.encode("utf-8")
        comp_size = len(comp)
        lh_off = self._offset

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
            self._dos_time,
            self._dos_date,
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
            self._dos_time,
            self._dos_date,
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
]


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
    if name in ("single-huge", "single-huge-real", "huge-incompressible", "zstd-multiframe-huge"):
        if name == "single-huge":
            _generate_single_huge(zip_path, manifest_path)
        elif name == "single-huge-real":
            _generate_single_huge_real(zip_path, manifest_path)
        elif name == "huge-incompressible":
            _generate_huge_incompressible(zip_path, manifest_path)
        else:
            _generate_zstd_multiframe_huge(zip_path, manifest_path)
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        dt = time.perf_counter() - t0
        ratio = manifest["total_bytes"] / max(1, manifest["zip_bytes"])
        print(
            f"[done] {name:14s} files={manifest['file_count']:5d} "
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
    selected = [c.strip() for c in args.corpora.split(",") if c.strip()] if args.corpora else ALL_CORPORA
    for c in selected:
        if c not in valid_corpora:
            ap.error(f"unknown corpus '{c}'; choose from: {', '.join(valid_corpora)}")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    for name in selected:
        generate_corpus(name, args.out_dir, args.force, args.workers)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
