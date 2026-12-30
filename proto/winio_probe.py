#!/usr/bin/env python3
"""Standalone Windows Win32 I/O kill-gate probe for M3.2 (parallel positioned writes).

Tests:
1. Throughput comparison on 1 GiB (256 x 4 MiB chunks, 3 rounds each):
   - seq_append          : 1 synchronous handle, sequential WriteFile (matches src/fs/win.rs)
   - async_2t            : 2 FILE_FLAG_OVERLAPPED handles + FileDispositionInfo + FileEndOfFileInfo
   - async_4t            : 4 FILE_FLAG_OVERLAPPED handles + FileDispositionInfo + FileEndOfFileInfo
   - async_4t_no_prealloc: 4 FILE_FLAG_OVERLAPPED handles + FileDispositionInfo (no FileEndOfFileInfo)
   - sync_offset_2t      : 2 synchronous handles with OVERLAPPED offset + FileDispositionInfo
   - sync_offset_4t      : 4 synchronous handles with OVERLAPPED offset + FileDispositionInfo
2. Safety & correctness checks:
   - Forced-kill hole check (--child-kill-test spawned and terminated mid-write)
   - Out-of-order commit integrity (16 MiB SHA-256 verification)
   - Failed overwrite rollback (destination untouched, temp auto-deleted)
3. Informational check:
   - Unprivileged FILE_FLAG_NO_BUFFERING open/close cache-eviction check (64 MiB)
"""

from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import hashlib
import os
from pathlib import Path
import queue
import shutil
import statistics
import subprocess
import sys
import threading
import time

# Win32 constants
GENERIC_READ = 0x80000000
GENERIC_WRITE = 0x40000000
DELETE = 0x00010000

FILE_SHARE_READ = 0x00000001
FILE_SHARE_WRITE = 0x00000002
FILE_SHARE_DELETE = 0x00000004
FILE_SHARE_ALL = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE

CREATE_NEW = 1
OPEN_EXISTING = 3

FILE_ATTRIBUTE_NORMAL = 0x00000080
FILE_FLAG_OVERLAPPED = 0x40000000
FILE_FLAG_NO_BUFFERING = 0x20000000

FileDispositionInfo = 4
FileEndOfFileInfo = 6

ERROR_IO_PENDING = 997

INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

CHUNK_SIZE = 4 * 1024 * 1024
TOTAL_CHUNKS = 256  # 1 GiB
TOTAL_BYTES = CHUNK_SIZE * TOTAL_CHUNKS
ROUNDS = 3
KILL_GATE_SPEEDUP = 1.5

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


class FILE_DISPOSITION_INFO(ctypes.Structure):
    _fields_ = [("DeleteFile", ctypes.c_ubyte)]


class FILE_END_OF_FILE_INFO(ctypes.Structure):
    _fields_ = [("EndOfFile", ctypes.c_int64)]


class _OverlappedOffset(ctypes.Structure):
    _fields_ = [
        ("Offset", wintypes.DWORD),
        ("OffsetHigh", wintypes.DWORD),
    ]


class _OverlappedUnion(ctypes.Union):
    _fields_ = [
        ("DUMMYSTRUCTNAME", _OverlappedOffset),
        ("Pointer", ctypes.c_void_p),
    ]


class OVERLAPPED(ctypes.Structure):
    _fields_ = [
        ("Internal", ctypes.c_size_t),
        ("InternalHigh", ctypes.c_size_t),
        ("DUMMYUNIONNAME", _OverlappedUnion),
        ("hEvent", wintypes.HANDLE),
    ]


kernel32.CreateFileW.argtypes = [
    wintypes.LPCWSTR,
    wintypes.DWORD,
    wintypes.DWORD,
    ctypes.c_void_p,
    wintypes.DWORD,
    wintypes.DWORD,
    wintypes.HANDLE,
]
kernel32.CreateFileW.restype = wintypes.HANDLE

kernel32.WriteFile.argtypes = [
    wintypes.HANDLE,
    ctypes.c_void_p,
    wintypes.DWORD,
    ctypes.POINTER(wintypes.DWORD),
    ctypes.POINTER(OVERLAPPED),
]
kernel32.WriteFile.restype = wintypes.BOOL

kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL

kernel32.CreateEventW.argtypes = [
    ctypes.c_void_p,
    wintypes.BOOL,
    wintypes.BOOL,
    wintypes.LPCWSTR,
]
kernel32.CreateEventW.restype = wintypes.HANDLE

kernel32.ResetEvent.argtypes = [wintypes.HANDLE]
kernel32.ResetEvent.restype = wintypes.BOOL

kernel32.GetOverlappedResult.argtypes = [
    wintypes.HANDLE,
    ctypes.POINTER(OVERLAPPED),
    ctypes.POINTER(wintypes.DWORD),
    wintypes.BOOL,
]
kernel32.GetOverlappedResult.restype = wintypes.BOOL

kernel32.CancelIoEx.argtypes = [wintypes.HANDLE, ctypes.POINTER(OVERLAPPED)]
kernel32.CancelIoEx.restype = wintypes.BOOL

kernel32.SetFileInformationByHandle.argtypes = [
    wintypes.HANDLE,
    ctypes.c_int,
    ctypes.c_void_p,
    wintypes.DWORD,
]
kernel32.SetFileInformationByHandle.restype = wintypes.BOOL


def _raise_winerr(ctx: str, err: int | None = None) -> None:
    code = ctypes.get_last_error() if err is None else err
    raise OSError(None, f"{ctx}: WinError {code}", None, code)


def _check_handle(h: int | None, ctx: str) -> int:
    if not h or h == INVALID_HANDLE_VALUE:
        _raise_winerr(ctx)
    return int(h)


def _open_file(path: Path, access: int, share: int, disp: int, flags: int) -> int:
    h = kernel32.CreateFileW(str(path), access, share, None, disp, flags, None)
    return _check_handle(h, f"CreateFileW({path})")


def _set_disposition(handle: int, delete_file: bool) -> None:
    info = FILE_DISPOSITION_INFO(1 if delete_file else 0)
    ok = kernel32.SetFileInformationByHandle(
        handle,
        FileDispositionInfo,
        ctypes.byref(info),
        ctypes.sizeof(info),
    )
    if not ok:
        _raise_winerr(f"SetFileInformationByHandle(FileDispositionInfo={delete_file})")


def _set_eof(handle: int, size: int) -> None:
    info = FILE_END_OF_FILE_INFO(size)
    ok = kernel32.SetFileInformationByHandle(
        handle,
        FileEndOfFileInfo,
        ctypes.byref(info),
        ctypes.sizeof(info),
    )
    if not ok:
        _raise_winerr(f"SetFileInformationByHandle(FileEndOfFileInfo={size})")


def _write_at(
    handle: int,
    buf_addr: int,
    length: int,
    offset: int,
    is_async: bool,
    ov: OVERLAPPED,
    event: int | None,
) -> None:
    sent = 0
    while sent < length:
        cur_off = offset + sent
        ov.Internal = 0
        ov.InternalHigh = 0
        ov.DUMMYUNIONNAME.DUMMYSTRUCTNAME.Offset = cur_off & 0xFFFFFFFF
        ov.DUMMYUNIONNAME.DUMMYSTRUCTNAME.OffsetHigh = (cur_off >> 32) & 0xFFFFFFFF
        ov.hEvent = event if is_async else None
        if is_async and event is not None:
            if not kernel32.ResetEvent(event):
                _raise_winerr("ResetEvent")
        written = wintypes.DWORD(0)
        ok = kernel32.WriteFile(
            handle,
            ctypes.c_void_p(buf_addr + sent),
            length - sent,
            ctypes.byref(written),
            ctypes.byref(ov),
        )
        if not ok:
            err = ctypes.get_last_error()
            if is_async and err == ERROR_IO_PENDING:
                if not kernel32.GetOverlappedResult(
                    handle, ctypes.byref(ov), ctypes.byref(written), True
                ):
                    kernel32.CancelIoEx(handle, ctypes.byref(ov))
                    _raise_winerr("GetOverlappedResult")
            else:
                _raise_winerr("WriteFile", err)
        if written.value == 0:
            raise RuntimeError(f"WriteFile wrote 0 bytes at offset {cur_off}")
        sent += written.value


def _write_seq(handle: int, buf_addr: int, length: int) -> None:
    sent = 0
    while sent < length:
        written = wintypes.DWORD(0)
        ok = kernel32.WriteFile(
            handle,
            ctypes.c_void_p(buf_addr + sent),
            length - sent,
            ctypes.byref(written),
            None,
        )
        if not ok:
            _raise_winerr("WriteFile(seq)")
        if written.value == 0:
            raise RuntimeError("WriteFile(seq) wrote 0 bytes")
        sent += written.value


def _make_chunk_buffer(size: int, seed: int) -> ctypes.Array[ctypes.c_char]:
    pattern = bytes((seed + i * 31) & 0xFF for i in range(4096))
    raw = pattern * (size // len(pattern))
    if len(raw) < size:
        raw += pattern[: size - len(raw)]
    return ctypes.create_string_buffer(raw, size)


def run_seq_append(path: Path, buf: ctypes.Array[ctypes.c_char]) -> float:
    addr = ctypes.addressof(buf)
    t0 = time.perf_counter()
    h = _open_file(
        path,
        GENERIC_WRITE | DELETE,
        FILE_SHARE_READ,
        CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL,
    )
    try:
        for _ in range(TOTAL_CHUNKS):
            _write_seq(h, addr, CHUNK_SIZE)
    finally:
        kernel32.CloseHandle(h)
    return time.perf_counter() - t0


def run_parallel_positioned(
    path: Path,
    bufs: list[ctypes.Array[ctypes.c_char]],
    threads: int,
    is_async: bool,
    prealloc_eof: bool,
) -> float:
    flags = FILE_ATTRIBUTE_NORMAL | (FILE_FLAG_OVERLAPPED if is_async else 0)
    t0 = time.perf_counter()
    primary_h = _open_file(
        path,
        GENERIC_WRITE | DELETE,
        FILE_SHARE_ALL,
        CREATE_NEW,
        flags,
    )
    extra_handles: list[int] = []
    events: list[int] = []
    errors: list[BaseException] = []
    err_lock = threading.Lock()
    abort = threading.Event()

    try:
        # Open extra handles BEFORE setting FileDispositionInfo(1) to avoid DELETE_PENDING.
        for _ in range(threads - 1):
            extra_handles.append(
                _open_file(path, GENERIC_WRITE, FILE_SHARE_ALL, OPEN_EXISTING, flags)
            )
        _set_disposition(primary_h, True)
        if prealloc_eof:
            _set_eof(primary_h, TOTAL_BYTES)

        handles = [primary_h] + extra_handles
        if is_async:
            for _ in range(threads):
                ev = kernel32.CreateEventW(None, True, False, None)
                if not ev:
                    _raise_winerr("CreateEventW")
                events.append(int(ev))

        work: queue.Queue[int | None] = queue.Queue()
        for idx in range(TOTAL_CHUNKS):
            work.put(idx)
        for _ in range(threads):
            work.put(None)

        def worker(tid: int) -> None:
            h = handles[tid]
            ev = events[tid] if is_async else None
            ov = OVERLAPPED()
            buf = bufs[tid]
            addr = ctypes.addressof(buf)
            try:
                while not abort.is_set():
                    item = work.get()
                    if item is None:
                        break
                    _write_at(h, addr, CHUNK_SIZE, item * CHUNK_SIZE, is_async, ov, ev)
            except BaseException as exc:
                abort.set()
                if is_async:
                    kernel32.CancelIoEx(h, None)
                with err_lock:
                    errors.append(exc)

        workers = [threading.Thread(target=worker, args=(i,)) for i in range(threads)]
        for w in workers:
            w.start()
        for w in workers:
            w.join()

        if errors:
            raise errors[0]

        _set_disposition(primary_h, False)
    finally:
        for ev in events:
            kernel32.CloseHandle(ev)
        for h in extra_handles:
            kernel32.CloseHandle(h)
        kernel32.CloseHandle(primary_h)

    return time.perf_counter() - t0


def child_kill_test(path_str: str) -> int:
    path = Path(path_str)
    flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED
    primary_h = _open_file(path, GENERIC_WRITE | DELETE, FILE_SHARE_ALL, CREATE_NEW, flags)
    second_h = _open_file(path, GENERIC_WRITE, FILE_SHARE_ALL, OPEN_EXISTING, flags)
    _set_disposition(primary_h, True)
    _set_eof(primary_h, 64 * 1024 * 1024)
    ev = int(kernel32.CreateEventW(None, True, False, None))
    if not ev:
        _raise_winerr("CreateEventW(child)")
    buf = _make_chunk_buffer(CHUNK_SIZE, 0xA5)
    ov = OVERLAPPED()
    # Write ONLY the final 4 MiB extent at offset 60 MiB (leaves 60 MiB sparse/hole prefix).
    _write_at(second_h, ctypes.addressof(buf), CHUNK_SIZE, 60 * 1024 * 1024, True, ov, ev)
    sys.stdout.write("READY\n")
    sys.stdout.flush()
    time.sleep(60)
    return 0


def probe_forced_kill(work_dir: Path) -> bool:
    target = work_dir / "kill_hole_test.bin"
    if target.exists():
        target.unlink()
    proc = subprocess.Popen(
        [sys.executable, __file__, "--child-kill-test", str(target)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        line = proc.stdout.readline() if proc.stdout else ""
        if line.strip() != "READY":
            err = proc.stderr.read() if proc.stderr else ""
            proc.kill()
            proc.wait(timeout=10)
            print(f"[FAIL] forced-kill hole check: child did not emit READY (got {line!r}, err={err!r})")
            return False
        # Verify the file exists with delete disposition while child is alive.
        existed_alive = target.exists()
        proc.kill()
        proc.wait(timeout=10)
        # Brief wait for NTFS handle teardown.
        for _ in range(20):
            if not target.exists():
                break
            time.sleep(0.05)
        gone = not target.exists()
        ok = existed_alive and gone
        print(
            f"[{'PASS' if ok else 'FAIL'}] forced-kill hole check: "
            f"existed_while_alive={existed_alive} deleted_after_kill={gone}"
        )
        return ok
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)
        if target.exists():
            target.unlink(missing_ok=True)


def probe_out_of_order_integrity(work_dir: Path) -> bool:
    target = work_dir / "ooo_integrity.bin"
    if target.exists():
        target.unlink()
    chunk_sz = 4 * 1024 * 1024
    count = 4  # 16 MiB
    chunks = [_make_chunk_buffer(chunk_sz, i * 17 + 3) for i in range(count)]
    expected_sha = hashlib.sha256()
    for c in chunks:
        expected_sha.update(c.raw)
    expected_hex = expected_sha.hexdigest()

    flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED
    h1 = _open_file(target, GENERIC_WRITE | DELETE, FILE_SHARE_ALL, CREATE_NEW, flags)
    h2 = _open_file(target, GENERIC_WRITE, FILE_SHARE_ALL, OPEN_EXISTING, flags)
    ev1 = int(kernel32.CreateEventW(None, True, False, None))
    ev2 = int(kernel32.CreateEventW(None, True, False, None))
    try:
        _set_disposition(h1, True)
        _set_eof(h1, chunk_sz * count)
        ov1 = OVERLAPPED()
        ov2 = OVERLAPPED()
        # Intentionally write out of order: 3, 1, 0, 2.
        _write_at(h2, ctypes.addressof(chunks[3]), chunk_sz, 3 * chunk_sz, True, ov2, ev2)
        _write_at(h1, ctypes.addressof(chunks[1]), chunk_sz, 1 * chunk_sz, True, ov1, ev1)
        _write_at(h2, ctypes.addressof(chunks[0]), chunk_sz, 0 * chunk_sz, True, ov2, ev2)
        _write_at(h1, ctypes.addressof(chunks[2]), chunk_sz, 2 * chunk_sz, True, ov1, ev1)
        _set_disposition(h1, False)
    finally:
        kernel32.CloseHandle(ev1)
        kernel32.CloseHandle(ev2)
        kernel32.CloseHandle(h2)
        kernel32.CloseHandle(h1)

    actual_size = target.stat().st_size
    actual_sha = hashlib.sha256()
    with target.open("rb") as f:
        while data := f.read(1024 * 1024):
            actual_sha.update(data)
    actual_hex = actual_sha.hexdigest()
    target.unlink(missing_ok=True)
    ok = (actual_size == chunk_sz * count) and (actual_hex == expected_hex)
    print(
        f"[{'PASS' if ok else 'FAIL'}] out-of-order commit integrity: "
        f"size={actual_size}/{chunk_sz * count} sha256_match={actual_hex == expected_hex}"
    )
    return ok


def probe_failed_overwrite_rollback(work_dir: Path) -> bool:
    dest = work_dir / "rollback_dest.bin"
    tmp = work_dir / "rollback_dest.bin.tmp"
    sentinel = b"UNZIPPY_SENTINEL_CONTENT_" * 1024
    dest.write_bytes(sentinel)
    tmp.unlink(missing_ok=True)

    flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED
    h = _open_file(tmp, GENERIC_WRITE | DELETE, FILE_SHARE_ALL, CREATE_NEW, flags)
    ev = int(kernel32.CreateEventW(None, True, False, None))
    try:
        _set_disposition(h, True)
        partial = ctypes.create_string_buffer(b"PARTIAL_WRITE", 13)
        ov = OVERLAPPED()
        _write_at(h, ctypes.addressof(partial), 13, 0, True, ov, ev)
        # Intentionally do NOT clear FileDispositionInfo(0) to simulate failure before commit.
    finally:
        kernel32.CloseHandle(ev)
        kernel32.CloseHandle(h)

    tmp_gone = not tmp.exists()
    dest_ok = dest.exists() and dest.read_bytes() == sentinel
    dest.unlink(missing_ok=True)
    ok = tmp_gone and dest_ok
    print(
        f"[{'PASS' if ok else 'FAIL'}] failed overwrite rollback: "
        f"dest_intact={dest_ok} tmp_deleted={tmp_gone}"
    )
    return ok


def _time_python_read(path: Path) -> tuple[float, float]:
    size = path.stat().st_size
    total = 0
    t0 = time.perf_counter()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            total += len(chunk)
    dt = time.perf_counter() - t0
    assert total == size
    return dt, (size / (1024 * 1024)) / dt


def probe_no_buffering_eviction(work_dir: Path) -> None:
    target = work_dir / "nobuf_test.bin"
    size_mib = 64
    buf = _make_chunk_buffer(CHUNK_SIZE, 0x5A)
    with target.open("wb") as f:
        for _ in range(size_mib // 4):
            f.write(buf.raw)
    try:
        _time_python_read(target)  # warm cache
        t_warm, mib_warm = _time_python_read(target)
        # Open and close with FILE_FLAG_NO_BUFFERING (unprivileged).
        h = _open_file(
            target,
            GENERIC_READ,
            FILE_SHARE_ALL,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING,
        )
        kernel32.CloseHandle(h)
        t_after, mib_after = _time_python_read(target)
        evicted_hint = mib_after < mib_warm * 0.7
        print(
            f"[INFO] FILE_FLAG_NO_BUFFERING open/close eviction check (64 MiB): "
            f"warm={t_warm:.4f}s ({mib_warm:.0f} MiB/s) "
            f"after={t_after:.4f}s ({mib_after:.0f} MiB/s) "
            f"eviction_appeared={evicted_hint}"
        )
    finally:
        target.unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Windows Win32 async I/O kill-gate probe for M3.2")
    parser.add_argument(
        "--dir",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "bench" / "results" / "_winio_probe_tmp",
        help="Temporary directory on target NTFS volume",
    )
    parser.add_argument("--rounds", type=int, default=ROUNDS, help="Benchmark rounds per variant")
    parser.add_argument("--child-kill-test", type=str, default=None, help=argparse.SUPPRESS)
    args = parser.parse_args()

    if args.child_kill_test is not None:
        return child_kill_test(args.child_kill_test)

    if os.name != "nt":
        print("proto/winio_probe.py is Windows-only.", file=sys.stderr)
        return 2

    work_dir: Path = args.dir
    work_dir.mkdir(parents=True, exist_ok=True)
    try:
        print(f"=== M3.2 Win32 I/O Kill-Gate Probe ===")
        print(f"work_dir={work_dir} size=1024 MiB (256 x 4 MiB) rounds={args.rounds}")
        print()

        # 1. Correctness & safety checks
        ok_kill = probe_forced_kill(work_dir)
        ok_ooo = probe_out_of_order_integrity(work_dir)
        ok_rb = probe_failed_overwrite_rollback(work_dir)
        probe_no_buffering_eviction(work_dir)
        print()

        # 2. Throughput benchmarks
        bufs = [_make_chunk_buffer(CHUNK_SIZE, i * 29 + 7) for i in range(4)]
        variants = [
            ("seq_append", lambda p: run_seq_append(p, bufs[0])),
            ("async_2t", lambda p: run_parallel_positioned(p, bufs, 2, True, True)),
            ("async_4t", lambda p: run_parallel_positioned(p, bufs, 4, True, True)),
            ("async_4t_no_prealloc", lambda p: run_parallel_positioned(p, bufs, 4, True, False)),
            ("sync_offset_2t", lambda p: run_parallel_positioned(p, bufs, 2, False, True)),
            ("sync_offset_4t", lambda p: run_parallel_positioned(p, bufs, 4, False, True)),
        ]

        results: dict[str, list[float]] = {}
        for name, fn in variants:
            samples: list[float] = []
            for r in range(args.rounds):
                out_path = work_dir / f"{name}_r{r}.bin"
                out_path.unlink(missing_ok=True)
                try:
                    dt = fn(out_path)
                    samples.append(dt)
                finally:
                    out_path.unlink(missing_ok=True)
            results[name] = samples

        seq_med = statistics.median(results["seq_append"])
        print(f"{'variant':<22} {'median_s':>9} {'MiB/s':>9} {'speedup':>8}  samples_s")
        print("-" * 78)
        for name, _ in variants:
            s = results[name]
            med = statistics.median(s)
            mib_s = (TOTAL_BYTES / (1024 * 1024)) / med
            speedup = seq_med / med
            samp_str = ", ".join(f"{x:.4f}" for x in s)
            print(f"{name:<22} {med:>9.4f} {mib_s:>9.1f} {speedup:>7.2f}x  [{samp_str}]")

        best_async_name = min(
            ("async_2t", "async_4t", "async_4t_no_prealloc"),
            key=lambda k: statistics.median(results[k]),
        )
        best_async_med = statistics.median(results[best_async_name])
        best_async_speedup = seq_med / best_async_med
        print()
        print(
            f"Best async variant: {best_async_name} "
            f"({best_async_med:.4f}s vs seq_append {seq_med:.4f}s = {best_async_speedup:.2f}x)"
        )
        if not (ok_kill and ok_ooo and ok_rb):
            print("M3.2 SAFETY CHECK: FAIL (one or more safety probes failed)")
            print("M3.2 KILL-GATE: FAIL (safety)")
            return 1
        if best_async_speedup >= KILL_GATE_SPEEDUP:
            print(f"M3.2 KILL-GATE: PASS (>= {KILL_GATE_SPEEDUP:.1f}x)")
        else:
            print(f"M3.2 KILL-GATE: FAIL (< {KILL_GATE_SPEEDUP:.1f}x)")
        return 0
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
