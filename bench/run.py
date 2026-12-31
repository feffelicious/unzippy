#!/usr/bin/env python3
"""Reproducible benchmark runner for unzippy and baseline extractors.

Implements the Milestone 1/4 protocol:
- Fresh output directory per run; SHA-256 verification outside the timed window
- Write-cache drain & I/O settle outside the timed window
- Warm vs. cold cache separation (refuses to fake cold cache when unprivileged)
- Interleaved A/B comparison (--compare A B) with MAD-based noise statistics
"""
from __future__ import annotations

import argparse
import ctypes
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parent.parent
CORPORA_DIR = Path(__file__).resolve().parent / "corpora"
OUT_ROOT = Path(__file__).resolve().parent / "out"
RESULTS_DIR = Path(__file__).resolve().parent / "results"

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
    "single-huge-real",
    "zstd-multi",
]

EXTENDED_CORPORA = [
    "huge-plus-many",
    "huge-plus-many-high-ratio",
    "huge-plus-20k-small",
    "three-large-plus-20k-small",
    "equal-huge-plus-sidecars",
    "multi-huge",
    "workers-equal-huge",
    "workers-half-equal-huge",
    "single-medium-20m-100m",
    "huge-incompressible",
    "single-huge-100x",
    "stored-huge",
    "five-stored-large",
    "zstd-multiframe-huge",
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


def _find_exe(*candidates: str) -> str | None:
    for c in candidates:
        p = Path(c)
        if p.is_file():
            return str(p)
        found = shutil.which(c)
        if found:
            return found
    return None


def discover_tools() -> dict[str, dict[str, object]]:
    tools: dict[str, dict[str, object]] = {}
    seven_z = _find_exe("7z", r"C:\Program Files\7-Zip\7z.exe")
    if seven_z:
        tools["7z"] = {
            "exe": seven_z,
            "cmd": lambda exe, arc, dest: [exe, "x", str(arc), f"-o{dest}", "-y", "-bb0", "-bd"],
            "writes": True,
        }
    tar_exe = _find_exe(r"C:\WINDOWS\system32\tar.exe", "tar")
    if tar_exe:
        tools["tar"] = {
            "exe": tar_exe,
            "cmd": lambda exe, arc, dest: [exe, "-xf", str(arc), "-C", str(dest)],
            "writes": True,
        }
    unzip_exe = _find_exe("unzip", r"C:\Program Files\Git\usr\bin\unzip.exe")
    if unzip_exe:
        tools["unzip"] = {
            "exe": unzip_exe,
            "cmd": lambda exe, arc, dest: [exe, "-q", "-o", str(arc), "-d", str(dest)],
            "writes": True,
        }
    ps_exe = _find_exe("pwsh", "powershell")
    if ps_exe and os.name == "nt":
        tools["expand-archive"] = {
            "exe": ps_exe,
            "cmd": lambda exe, arc, dest: [
                exe,
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                f"Expand-Archive -LiteralPath '{arc}' -DestinationPath '{dest}' -Force",
            ],
            "writes": True,
        }
    ripunzip = _find_exe("ripunzip", str(Path.home() / ".cargo" / "bin" / "ripunzip.exe"))
    if ripunzip:
        tools["ripunzip"] = {
            "exe": ripunzip,
            "cmd": lambda exe, arc, dest: [exe, "-q", "unzip-file", "-d", str(dest), str(arc)],
            "writes": True,
        }
    unzippy_exe = _find_exe(
        str(ROOT / "target" / "release" / ("unzippy.exe" if os.name == "nt" else "unzippy"))
    )
    if unzippy_exe:
        tools["unzippy"] = {
            "exe": unzippy_exe,
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest)],
            "writes": True,
        }
        tools["unzippy-j1"] = {
            "exe": unzippy_exe,
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest), "-j", "1"],
            "writes": True,
        }
        tools["unzippy-t"] = {
            "exe": unzippy_exe,
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-t"],
            "writes": False,
        }
        tools["unzippy-t-j1"] = {
            "exe": unzippy_exe,
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-t", "-j", "1"],
            "writes": False,
        }
    base_exe = os.environ.get("UNZIPPY_BASE_EXE")
    if base_exe and Path(base_exe).is_file():
        tools["unzippy-base"] = {
            "exe": str(Path(base_exe)),
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest)],
            "writes": True,
        }
        tools["unzippy-base-j1"] = {
            "exe": str(Path(base_exe)),
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest), "-j", "1"],
            "writes": True,
        }
        tools["unzippy-base-t"] = {
            "exe": str(Path(base_exe)),
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-t"],
            "writes": False,
        }
        tools["unzippy-base-t-j1"] = {
            "exe": str(Path(base_exe)),
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-t", "-j", "1"],
            "writes": False,
        }
        tools["unzippy-base-f"] = {
            "exe": str(Path(base_exe)),
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest), "-f"],
            "writes": True,
        }
    if unzippy_exe:
        tools["unzippy-f"] = {
            "exe": unzippy_exe,
            "cmd": lambda exe, arc, dest: [exe, str(arc), "-d", str(dest), "-f"],
            "writes": True,
        }
    return tools


def _proc_metrics_windows(handle: int) -> tuple[int | None, int | None, float | None]:
    """Return (peak_rss_bytes, page_faults, cpu_seconds) for an exited Windows process."""
    peak_rss: int | None = None
    page_faults: int | None = None
    cpu_s: float | None = None
    try:
        class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
            _fields_ = [
                ("cb", ctypes.c_ulong),
                ("PageFaultCount", ctypes.c_ulong),
                ("PeakWorkingSetSize", ctypes.c_size_t),
                ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t),
                ("PeakPagefileUsage", ctypes.c_size_t),
            ]

        pmc = PROCESS_MEMORY_COUNTERS()
        pmc.cb = ctypes.sizeof(pmc)
        ok = ctypes.windll.psapi.GetProcessMemoryInfo(
            ctypes.c_void_p(handle), ctypes.byref(pmc), pmc.cb
        )
        if ok:
            peak_rss = int(pmc.PeakWorkingSetSize)
            page_faults = int(pmc.PageFaultCount)
    except Exception:
        pass
    try:
        class FILETIME(ctypes.Structure):
            _fields_ = [("dwLowDateTime", ctypes.c_uint32), ("dwHighDateTime", ctypes.c_uint32)]

        creation, exit_t, kernel_t, user_t = FILETIME(), FILETIME(), FILETIME(), FILETIME()
        ok = ctypes.windll.kernel32.GetProcessTimes(
            ctypes.c_void_p(handle),
            ctypes.byref(creation),
            ctypes.byref(exit_t),
            ctypes.byref(kernel_t),
            ctypes.byref(user_t),
        )
        if ok:
            k_ticks = (kernel_t.dwHighDateTime << 32) | kernel_t.dwLowDateTime
            u_ticks = (user_t.dwHighDateTime << 32) | user_t.dwLowDateTime
            cpu_s = (k_ticks + u_ticks) / 10_000_000.0
    except Exception:
        pass
    return peak_rss, page_faults, cpu_s


def _run_once(
    cmd: list[str], env_override: dict[str, str] | None = None
) -> tuple[float, int, str, int | None, int | None, float | None]:
    """Run one command, returning (elapsed_s, exit_code, stderr, peak_rss_bytes, page_faults, cpu_s)."""
    run_env = None
    if env_override:
        run_env = os.environ.copy()
        run_env.update(env_override)
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
        env=run_env,
    )
    peak_rss: int | None = None
    page_faults: int | None = None
    cpu_s: float | None = None
    err_b = b""
    if os.name == "posix" and hasattr(os, "wait4"):
        # Read stderr in parallel before wait4 to avoid pipe deadlock on large stderr output.
        assert proc.stderr is not None
        import threading

        chunks: list[bytes] = []

        def _drain() -> None:
            while data := proc.stderr.read(65536):  # type: ignore[union-attr]
                chunks.append(data)

        th = threading.Thread(target=_drain, daemon=True)
        th.start()
        try:
            _, status, rusage = os.wait4(proc.pid, 0)
            elapsed = time.perf_counter() - t0
            th.join()
            err_b = b"".join(chunks)
            code = os.waitstatus_to_exitcode(status)
            proc.returncode = code
            # macOS ru_maxrss is bytes; Linux ru_maxrss is KiB.
            raw = int(rusage.ru_maxrss)
            peak_rss = raw if sys.platform == "darwin" else raw * 1024
            page_faults = int(rusage.ru_minflt) + int(rusage.ru_majflt)
            cpu_s = float(rusage.ru_utime) + float(rusage.ru_stime)
            return elapsed, code, err_b.decode("utf-8", "replace").strip(), peak_rss, page_faults, cpu_s
        except Exception:
            th.join(timeout=1.0)
            err_b = b"".join(chunks)
    _, rem_err = proc.communicate()
    if rem_err:
        err_b += rem_err
    elapsed = time.perf_counter() - t0
    if os.name == "nt" and hasattr(proc, "_handle"):
        try:
            peak_rss, page_faults, cpu_s = _proc_metrics_windows(int(proc._handle))
        except Exception:
            pass
    return (
        elapsed,
        proc.returncode,
        (err_b or b"").decode("utf-8", "replace").strip(),
        peak_rss,
        page_faults,
        cpu_s,
    )


_KV_RE = re.compile(r"([a-zA-Z0-9_]+)=([^\s]+)")


def _parse_unzippy_diag(stderr: str) -> dict[str, object]:
    """Parse key=value metrics from unzippy --stats and UNZIPPY_PAR_DEFLATE_DEBUG=1."""
    out: dict[str, object] = {}
    par_lines: list[dict[str, object]] = []
    for raw_line in stderr.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if "par_deflate:" in line:
            part = line.split("par_deflate:", 1)[1]
            d: dict[str, object] = {}
            for k, v in _KV_RE.findall(part):
                if v in ("true", "false"):
                    d[k] = v == "true"
                else:
                    try:
                        d[k] = int(v) if "." not in v else float(v)
                    except ValueError:
                        d[k] = v
            par_lines.append(d)
        elif line.startswith("files="):
            for k, v in _KV_RE.findall(line):
                if k == "elapsed" and v.endswith("s"):
                    v = v[:-1]
                if v in ("true", "false"):
                    out[k] = v == "true"
                else:
                    try:
                        out[k] = int(v) if "." not in v else float(v)
                    except ValueError:
                        out[k] = v
    if par_lines:
        out["par_deflate_entries"] = len(par_lines)
        sum_keys = (
            "recoveries",
            "rec_overflow",
            "rec_false_split",
            "empty_stored_skipped",
            "pos_writers",
            "pos_mib",
            "hints_ok",
            "seq_mib",
            "par_mib",
            "find_cpu_ms",
            "decode_cpu_ms",
            "resolve_cpu_ms",
            "writer_wait_ms",
            "marker_mib",
            "direct_mib",
        )
        for sk in sum_keys:
            vals = [p[sk] for p in par_lines if sk in p and isinstance(p[sk], (int, float))]
            if vals:
                total = sum(vals)
                out[f"par_{sk}"] = total if isinstance(vals[0], int) else round(float(total), 3)
        if any(p.get("hint_rejected") is True for p in par_lines):
            out["par_hint_rejected"] = True
        elif any("hint_rejected" in p for p in par_lines):
            out["par_hint_rejected"] = False
        rings = [int(p["ring"]) for p in par_lines if isinstance(p.get("ring"), int)]
        if rings:
            out["par_ring"] = rings[0] if len(rings) == 1 else rings
        caps = [float(p["max_chunk_mib"]) for p in par_lines if isinstance(p.get("max_chunk_mib"), (int, float))]
        if caps:
            out["par_max_chunk_mib"] = caps[0] if len(caps) == 1 else caps
    return out


def _fadvise_dontneed(path: Path) -> tuple[bool, str]:
    if os.name != "posix" or not hasattr(os, "posix_fadvise") or not hasattr(os, "POSIX_FADV_DONTNEED"):
        return False, "POSIX_FADV_DONTNEED unavailable on this platform"
    fd = os.open(path, os.O_RDONLY)
    try:
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    finally:
        os.close(fd)
    return True, "posix_fadvise(POSIX_FADV_DONTNEED)"


def _parse_env_list(items: list[str] | None) -> dict[str, str]:
    res: dict[str, str] = {}
    for item in items or []:
        if "=" not in item:
            raise ValueError(f"invalid env override '{item}' (expected KEY=VAL)")
        k, v = item.split("=", 1)
        res[k] = v
    return res


def _verify_dir(dest: Path, manifest: dict[str, object]) -> str | None:
    expected: dict[str, dict[str, object]] = manifest["files"]  # type: ignore[assignment]
    found_count = 0
    for root, _, files in os.walk(dest):
        for fname in files:
            found_count += 1
            full = Path(root) / fname
            rel = full.relative_to(dest).as_posix()
            exp = expected.get(rel)
            if exp is None:
                return f"unexpected file: {rel}"
            st = full.stat()
            if st.st_size != exp["size"]:
                return f"size mismatch for {rel}: got {st.st_size}, expected {exp['size']}"
            h = hashlib.sha256()
            with open(full, "rb", buffering=1 << 20) as f:
                while chunk := f.read(1 << 20):
                    h.update(chunk)
            if h.hexdigest() != exp["sha256"]:
                return f"sha256 mismatch for {rel}"
    if found_count != len(expected):
        return f"file count mismatch: got {found_count}, expected {len(expected)}"
    return None


def _drain_io() -> None:
    if os.name == "posix":
        subprocess.run(["sync"], check=False)
    time.sleep(0.25)


def _is_elevated() -> bool:
    if os.name == "nt":
        try:
            return bool(ctypes.windll.shell32.IsUserAnAdmin())
        except Exception:
            return False
    return os.geteuid() == 0


def _drop_caches() -> tuple[bool, str]:
    if os.name == "posix":
        if sys.platform == "darwin":
            purge = shutil.which("purge")
            if not _is_elevated() or not purge:
                return False, "cold-cache eviction unavailable (requires elevated `purge` on macOS)"
            subprocess.run(["sync"], check=True)
            subprocess.run([purge], check=True)
            return True, "sync && purge"
        if not _is_elevated():
            return False, "unprivileged Linux host: cannot write /proc/sys/vm/drop_caches"
        subprocess.run(["sync"], check=True)
        Path("/proc/sys/vm/drop_caches").write_text("3\n", encoding="ascii")
        return True, "sync && drop_caches=3"
    rammap = shutil.which("RAMMap") or shutil.which("RAMMap64")
    if _is_elevated() and rammap:
        subprocess.run([rammap, "-Et"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return True, f"{rammap} -Et"
    return False, "cold-cache eviction unavailable (requires elevated RAMMap -Et on Windows)"


def _stats(samples: list[float]) -> dict[str, float]:
    n = len(samples)
    ordered = sorted(samples)
    med = statistics.median(ordered)
    mad = statistics.median([abs(x - med) for x in ordered])
    rel_sigma = (1.4826 * mad / med) if med > 0 else 0.0
    noise = (1.2533 * rel_sigma / math.sqrt(n)) if n > 0 else 0.0
    p95_idx = min(n - 1, max(0, math.ceil(0.95 * n) - 1)) if n > 0 else 0
    p95 = ordered[p95_idx] if n > 0 else 0.0
    return {
        "n": n,
        "median_s": med,
        "p95_s": p95,
        "min_s": ordered[0] if n > 0 else 0.0,
        "max_s": ordered[-1] if n > 0 else 0.0,
        "mad_s": mad,
        "rel_sigma": rel_sigma,
        "noise": noise,
    }


def _collect_env(tools: dict[str, dict[str, object]], tool_names: list[str]) -> dict[str, object]:
    env: dict[str, object] = {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "os": platform.platform(),
        "python": platform.python_version(),
        "cpu_count_logical": os.cpu_count(),
    }
    if os.name == "nt":
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name); "
                    "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; "
                    "$mp = Get-MpComputerStatus; "
                    "\"DefenderRT=$($mp.RealTimeProtectionEnabled) OnAccess=$($mp.OnAccessProtectionEnabled)\"; "
                    "try { $e = (Get-MpPreference).ExclusionPath -join ','; \"Excl=$e\" } catch { \"Excl=unreadable\" }",
                ],
                text=True,
                stderr=subprocess.DEVNULL,
            ).strip()
            env["windows_info"] = out.splitlines()
        except Exception as exc:
            env["windows_info_error"] = str(exc)
    versions: dict[str, str] = {}
    for t in tool_names:
        exe = str(tools[t]["exe"])
        try:
            if t == "7z":
                r = subprocess.run([exe, "i"], capture_output=True, text=True)
                versions[t] = next((ln.strip() for ln in r.stdout.splitlines() if ln.strip()), "")
            elif t == "tar":
                r = subprocess.run([exe, "--version"], capture_output=True, text=True)
                versions[t] = r.stdout.splitlines()[0].strip() if r.stdout else ""
            elif t == "unzip":
                r = subprocess.run([exe, "-v"], capture_output=True, text=True)
                versions[t] = r.stdout.splitlines()[0].strip() if r.stdout else ""
            elif t == "ripunzip":
                r = subprocess.run([exe, "--version"], capture_output=True, text=True)
                out = (r.stdout or r.stderr or "").strip()
                versions[t] = out.splitlines()[0].strip() if out else exe
            elif t.startswith("unzippy"):
                r = subprocess.run([exe, "--version"], capture_output=True, text=True)
                out = (r.stdout or "").strip()
                versions[t] = out.splitlines()[0].strip() if r.returncode == 0 and out else exe
            else:
                versions[t] = exe
        except Exception as exc:
            versions[t] = f"error: {exc}"
    env["tool_versions"] = versions
    return env


def _clean_dir(p: Path) -> None:
    if p.exists():
        shutil.rmtree(p)


def main() -> int:
    ap = argparse.ArgumentParser(description="Benchmark unzippy and baseline extractors.")
    ap.add_argument("--corpora-dir", type=Path, default=CORPORA_DIR)
    ap.add_argument("--out-root", type=Path, default=OUT_ROOT)
    ap.add_argument("--corpora", help="Comma-separated corpora (default: all present).")
    ap.add_argument("--archive", type=Path, help="Benchmark a single external archive without committing it.")
    ap.add_argument("--require-all", action="store_true", help="Fail loudly if any default ALL_CORPORA entry is missing.")
    ap.add_argument("--tools", help="Comma-separated tools (default: all detected except expand-archive).")
    ap.add_argument("--runs", type=int, default=7, help="Timed runs (or starting A/B pairs).")
    ap.add_argument("--max-runs", type=int, default=25, help="Max A/B pairs for --compare.")
    ap.add_argument("--warmup", type=int, default=1, help="Untimed warmup runs per tool.")
    ap.add_argument("--compare", nargs=2, metavar=("TOOL_A", "TOOL_B"), help="Interleaved A/B mode.")
    ap.add_argument("--env", action="append", help="Global KEY=VAL env override (repeatable).")
    ap.add_argument("--env-a", action="append", help="KEY=VAL env override for TOOL_A (repeatable).")
    ap.add_argument("--env-b", action="append", help="KEY=VAL env override for TOOL_B (repeatable).")
    ap.add_argument("--args-a", default="", help="Extra CLI args appended to TOOL_A in --compare.")
    ap.add_argument("--args-b", default="", help="Extra CLI args appended to TOOL_B in --compare.")
    ap.add_argument(
        "--lane",
        choices=("normal", "seek-build", "seek-reuse"),
        default="normal",
        help="Execution lane: normal, cold --seek-index build, or immutable --seek-index reuse.",
    )
    ap.add_argument(
        "--collect-stats",
        action="store_true",
        help="Run one untimed diagnostic pass per tool with --stats & UNZIPPY_PAR_DEFLATE_DEBUG=1.",
    )
    ap.add_argument(
        "--require-mechanism",
        choices=("none", "path-change", "dos-time", "empty-stored", "hints", "positioned"),
        default="none",
        help="Scoped mechanism-exercise gate for --compare across target corpora.",
    )
    ap.add_argument("--cold", action="store_true", help="Require verified full cold-cache eviction.")
    ap.add_argument(
        "--cold-fadvise",
        action="store_true",
        help="Unprivileged Linux cold-input lane via POSIX_FADV_DONTNEED on the archive before each run.",
    )
    ap.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification.")
    ap.add_argument("--save", type=Path, help="Output JSON path (default: bench/results/<ts>.json).")
    args = ap.parse_args()

    try:
        global_env = _parse_env_list(args.env)
        env_a_only = {**global_env, **_parse_env_list(args.env_a)}
        env_b_only = {**global_env, **_parse_env_list(args.env_b)}
    except ValueError as exc:
        ap.error(str(exc))
    extra_args_a = shlex.split(args.args_a) if args.args_a else []
    extra_args_b = shlex.split(args.args_b) if args.args_b else []

    if args.cold and args.cold_fadvise:
        ap.error("--cold and --cold-fadvise are mutually exclusive")

    all_tools = discover_tools()
    if args.compare:
        tool_names = list(args.compare)
        for t in tool_names:
            if t not in all_tools:
                ap.error(f"tool '{t}' not found; detected: {', '.join(all_tools)}")
    elif args.tools:
        tool_names = [t.strip() for t in args.tools.split(",") if t.strip()]
        for t in tool_names:
            if t not in all_tools:
                ap.error(f"tool '{t}' not found; detected: {', '.join(all_tools)}")
    else:
        tool_names = [t for t in all_tools if t != "expand-archive"]

    if args.archive:
        if not args.archive.is_file():
            ap.error(f"archive not found: {args.archive}")
        corpora = [args.archive.stem]
    elif args.corpora:
        corpora = [c.strip() for c in args.corpora.split(",") if c.strip()]
        missing = [c for c in corpora if not (args.corpora_dir / f"{c}.zip").exists()]
        if missing:
            ap.error(f"missing requested corpora in {args.corpora_dir}: {', '.join(missing)}")
    else:
        missing = [c for c in ALL_CORPORA if not (args.corpora_dir / f"{c}.zip").exists()]
        if args.require_all and missing:
            ap.error(f"missing required gate corpora in {args.corpora_dir}: {', '.join(missing)}")
        corpora = [c for c in ALL_CORPORA if (args.corpora_dir / f"{c}.zip").exists()]
    if not corpora:
        ap.error(f"no corpora found in {args.corpora_dir}; run bench/generate.py first")

    cold_method = "none (warm cache)"
    if args.cold:
        ok, msg = _drop_caches()
        if not ok:
            print(f"[cold-cache] unmeasured: {msg}", file=sys.stderr)
            return 2
        cold_method = msg
    elif args.cold_fadvise:
        if os.name != "posix" or not hasattr(os, "posix_fadvise") or not hasattr(os, "POSIX_FADV_DONTNEED"):
            print("[cold-fadvise] unmeasured: POSIX_FADV_DONTNEED requires Linux", file=sys.stderr)
            return 2
        cold_method = "posix_fadvise(POSIX_FADV_DONTNEED)"

    args.out_root.mkdir(parents=True, exist_ok=True)
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    env = _collect_env(all_tools, tool_names)
    env["cache_mode"] = "cold" if args.cold else ("cold-fadvise" if args.cold_fadvise else "warm")
    env["cold_method"] = cold_method
    env["lane"] = args.lane
    if global_env:
        env["env_global"] = global_env
    if args.compare:
        if args.env_a:
            env["env_a"] = env_a_only
        if args.env_b:
            env["env_b"] = env_b_only
        if extra_args_a:
            env["args_a"] = extra_args_a
        if extra_args_b:
            env["args_b"] = extra_args_b

    def _evict_if_cold(arc_path: Path) -> None:
        if args.cold:
            _drop_caches()
        elif args.cold_fadvise:
            _fadvise_dontneed(arc_path)

    def _build_cmd(
        tool_name: str,
        arc_path: Path,
        dest_path: Path,
        extra: list[str],
        seek_path: Path | None,
        with_stats: bool = False,
    ) -> list[str]:
        cmd = list(all_tools[tool_name]["cmd"](all_tools[tool_name]["exe"], arc_path, dest_path))  # type: ignore[operator]
        if extra:
            cmd.extend(extra)
        if seek_path is not None and tool_name.startswith("unzippy"):
            cmd.extend(["--seek-index", str(seek_path)])
        if with_stats and tool_name.startswith("unzippy"):
            cmd.append("--stats")
        return cmd

    def _run_diag_probe(
        tool_name: str,
        arc_path: Path,
        extra: list[str],
        env_ov: dict[str, str],
        seek_path: Path | None,
    ) -> tuple[dict[str, object], str | None]:
        if not tool_name.startswith("unzippy"):
            return {}, None
        dest = args.out_root / f"diag-{arc_path.stem}-{tool_name}"
        _clean_dir(dest)
        dest.mkdir(parents=True, exist_ok=True)
        run_seek = seek_path
        if args.lane == "seek-build" and run_seek is not None and run_seek.exists():
            run_seek.unlink()
        elif args.lane == "seek-reuse" and seek_path is not None:
            run_seek = args.out_root / f"diag-idx-{arc_path.stem}-{tool_name}.uzpx"
            shutil.copyfile(seek_path, run_seek)
        cmd = _build_cmd(tool_name, arc_path, dest, extra, run_seek, with_stats=True)
        diag_env = {**env_ov, "UNZIPPY_PAR_DEFLATE_DEBUG": "1"}
        _, code, err, _, _, _ = _run_once(cmd, diag_env)
        _clean_dir(dest)
        if args.lane == "seek-reuse" and run_seek is not None and run_seek.exists():
            run_seek.unlink()
        if code != 0:
            return {}, f"diag probe exit {code}: {err}"
        return _parse_unzippy_diag(err), None

    results: dict[str, dict[str, object]] = {}
    return_code = 0
    mechanism_exercised = False
    need_diag = args.collect_stats or args.require_mechanism != "none" or args.lane == "seek-reuse"
    print(
        f"Tools: {', '.join(tool_names)} | Lane: {args.lane} | "
        f"Cache: {env['cache_mode']} | Runs: {args.runs}"
    )

    for cname in corpora:
        if args.archive:
            arc = args.archive
            manifest: dict[str, object] = {"total_bytes": 0, "file_count": 0, "files": {}}
            args.no_verify = True
        else:
            arc = args.corpora_dir / f"{cname}.zip"
            manifest = json.loads((args.corpora_dir / f"{cname}.manifest.json").read_text(encoding="utf-8"))
        total_mib = float(manifest["total_bytes"]) / (1 << 20)  # type: ignore[arg-type]
        file_count = int(manifest["file_count"])  # type: ignore[arg-type]
        results[cname] = {}

        if args.compare:
            a_name, b_name = args.compare
            a_key = f"{a_name}#A" if a_name == b_name else a_name
            b_key = f"{b_name}#B" if a_name == b_name else b_name
            side_tool = {a_key: a_name, b_key: b_name}
            side_env = {a_key: env_a_only, b_key: env_b_only}
            side_args = {a_key: extra_args_a, b_key: extra_args_b}
            samples: dict[str, list[float]] = {a_key: [], b_key: []}
            rss_vals: dict[str, list[int]] = {a_key: [], b_key: []}
            pf_vals: dict[str, list[int]] = {a_key: [], b_key: []}
            cpu_vals: dict[str, list[float]] = {a_key: [], b_key: []}
            diag_data: dict[str, dict[str, object]] = {a_key: {}, b_key: {}}
            seek_meta: dict[str, dict[str, object]] = {a_key: {}, b_key: {}}
            base_seek: dict[str, Path | None] = {a_key: None, b_key: None}
            errors: dict[str, str] = {}
            verified: set[str] = set()

            if args.lane == "seek-reuse":
                for sk in (a_key, b_key):
                    t = side_tool[sk]
                    if not t.startswith("unzippy"):
                        continue
                    safe_sk = sk.replace("#", "_")
                    idx_p = args.out_root / f"immutable-{cname}-{safe_sk}.uzpx"
                    if idx_p.exists():
                        idx_p.unlink()
                    dest = args.out_root / f"seek-setup-{cname}-{safe_sk}"
                    _clean_dir(dest)
                    dest.mkdir(parents=True, exist_ok=True)
                    cmd = _build_cmd(t, arc, dest, side_args[sk], idx_p)
                    b_dt, b_code, b_err, _, _, _ = _run_once(cmd, side_env[sk])
                    _clean_dir(dest)
                    if b_code != 0 or not idx_p.exists():
                        errors[sk] = f"seek-reuse setup failed (exit {b_code}): {b_err}"
                        break
                    base_seek[sk] = idx_p
                    seek_meta[sk] = {
                        "seek_build_s": b_dt,
                        "seek_index_bytes": idx_p.stat().st_size,
                    }

            if not errors and need_diag:
                for sk in (a_key, b_key):
                    t = side_tool[sk]
                    safe_sk = sk.replace("#", "_")
                    sp = (
                        (args.out_root / f"diag-build-{cname}-{safe_sk}.uzpx")
                        if args.lane == "seek-build"
                        else base_seek[sk]
                    )
                    d_info, d_err = _run_diag_probe(t, arc, side_args[sk], side_env[sk], sp)
                    if args.lane == "seek-build" and sp is not None and sp.exists():
                        seek_meta[sk]["seek_index_bytes"] = sp.stat().st_size
                        sp.unlink()
                    if d_err:
                        errors[sk] = d_err
                        break
                    diag_data[sk] = d_info
                    if args.lane == "seek-reuse" and t.startswith("unzippy"):
                        hints_ok = int(d_info.get("hints_ok", d_info.get("par_hints_ok", 0)) or 0)
                        if hints_ok <= 0:
                            errors[sk] = f"seek-reuse assertion failed: hints_ok={hints_ok} (expected > 0)"
                            break

            if not errors:
                for sk in (a_key, b_key):
                    t = side_tool[sk]
                    safe_sk = sk.replace("#", "_")
                    for _ in range(args.warmup):
                        _evict_if_cold(arc)
                        dest = args.out_root / f"warm-{cname}-{safe_sk}"
                        _clean_dir(dest)
                        dest.mkdir(parents=True, exist_ok=True)
                        run_seek: Path | None = None
                        if args.lane == "seek-build":
                            run_seek = args.out_root / f"warm-idx-{cname}-{safe_sk}.uzpx"
                            if run_seek.exists():
                                run_seek.unlink()
                        elif args.lane == "seek-reuse" and base_seek[sk] is not None:
                            run_seek = args.out_root / f"warm-idx-{cname}-{safe_sk}.uzpx"
                            shutil.copyfile(base_seek[sk], run_seek)
                        cmd = _build_cmd(t, arc, dest, side_args[sk], run_seek)
                        _, code, err, _, _, _ = _run_once(cmd, side_env[sk])
                        if run_seek is not None and run_seek.exists():
                            run_seek.unlink()
                        if code != 0:
                            errors[sk] = f"exit {code}: {err}"
                            _clean_dir(dest)
                            break
                        if not args.no_verify and all_tools[t]["writes"] and sk not in verified:
                            verr = _verify_dir(dest, manifest)
                            if verr:
                                errors[sk] = f"verify failed: {verr}"
                                _clean_dir(dest)
                                break
                            verified.add(sk)
                        _clean_dir(dest)
                        _drain_io()

            if errors:
                print(f"[{cname}] FAILED (non-promotable): {errors}")
                results[cname] = {"verdict": "FAIL", "errors": errors, "diag": diag_data}
                return_code = 1
                continue

            for pair_idx in range(args.max_runs):
                order = (a_key, b_key) if pair_idx % 2 == 0 else (b_key, a_key)
                for sk in order:
                    t = side_tool[sk]
                    safe_sk = sk.replace("#", "_")
                    _evict_if_cold(arc)
                    dest = args.out_root / f"ab-{cname}-{safe_sk}"
                    _clean_dir(dest)
                    dest.mkdir(parents=True, exist_ok=True)
                    run_seek = None
                    if args.lane == "seek-build":
                        run_seek = args.out_root / f"ab-idx-{cname}-{safe_sk}.uzpx"
                        if run_seek.exists():
                            run_seek.unlink()
                    elif args.lane == "seek-reuse" and base_seek[sk] is not None:
                        run_seek = args.out_root / f"ab-idx-{cname}-{safe_sk}.uzpx"
                        shutil.copyfile(base_seek[sk], run_seek)
                    cmd = _build_cmd(t, arc, dest, side_args[sk], run_seek)
                    dt, code, err, peak_rss, pf, cpu_s = _run_once(cmd, side_env[sk])
                    if run_seek is not None and run_seek.exists():
                        if args.lane == "seek-build":
                            seek_meta[sk]["seek_index_bytes"] = run_seek.stat().st_size
                        run_seek.unlink()
                    if code != 0:
                        _clean_dir(dest)
                        errors[sk] = f"exit {code}: {err}"
                        break
                    # Even with --warmup 0, verify at least one output per writing tool.
                    if not args.no_verify and all_tools[t]["writes"] and sk not in verified:
                        verr = _verify_dir(dest, manifest)
                        if verr:
                            _clean_dir(dest)
                            errors[sk] = f"verify failed: {verr}"
                            break
                        verified.add(sk)
                    _clean_dir(dest)
                    samples[sk].append(dt)
                    if peak_rss is not None:
                        rss_vals[sk].append(peak_rss)
                    if pf is not None:
                        pf_vals[sk].append(pf)
                    if cpu_s is not None:
                        cpu_vals[sk].append(cpu_s)
                    _drain_io()
                if errors:
                    break
                if pair_idx + 1 >= args.runs:
                    sa, sb = _stats(samples[a_key]), _stats(samples[b_key])
                    if sa["noise"] < 0.01 and sb["noise"] < 0.01:
                        break

            for sp in base_seek.values():
                if sp is not None and sp.exists():
                    sp.unlink()

            na, nb = len(samples[a_key]), len(samples[b_key])
            missing_verify = [
                sk for sk in (a_key, b_key)
                if not args.no_verify and all_tools[side_tool[sk]]["writes"] and sk not in verified
            ]
            if errors or na != nb or na < args.runs or missing_verify:
                reason = {
                    "errors": errors,
                    "n_a": na,
                    "n_b": nb,
                    "min_runs": args.runs,
                    "missing_verify": missing_verify,
                }
                print(f"[{cname:20s}] FAILED (non-promotable): {reason}")
                results[cname] = {"verdict": "FAIL", **reason}
                return_code = 1
                continue

            if args.require_mechanism != "none":
                da, db = diag_data[a_key], diag_data[b_key]
                if args.require_mechanism == "path-change":
                    if (
                        da.get("whole"),
                        da.get("stream"),
                        int(da.get("par_deflate_entries", 0) or 0),
                    ) != (
                        db.get("whole"),
                        db.get("stream"),
                        int(db.get("par_deflate_entries", 0) or 0),
                    ):
                        mechanism_exercised = True
                elif args.require_mechanism == "dos-time":
                    if int(db.get("dos_time_os", 0) or 0) < int(da.get("dos_time_os", 0) or 0):
                        mechanism_exercised = True
                elif args.require_mechanism == "empty-stored":
                    if int(db.get("par_empty_stored_skipped", 0) or 0) > 0 or (
                        float(db.get("par_seq_mib", 0.0) or 0.0)
                        < float(da.get("par_seq_mib", 0.0) or 0.0)
                    ):
                        mechanism_exercised = True
                elif args.require_mechanism == "hints":
                    if int(db.get("hints_ok", db.get("par_hints_ok", 0)) or 0) > 0:
                        mechanism_exercised = True
                elif args.require_mechanism == "positioned":
                    if (
                        int(db.get("par_pos_writers", 0) or 0) > 0
                        and float(db.get("par_pos_mib", 0.0) or 0.0) > 0.0
                    ):
                        mechanism_exercised = True

            sa, sb = _stats(samples[a_key]), _stats(samples[b_key])
            combined_noise = math.sqrt(sa["noise"] ** 2 + sb["noise"] ** 2)
            delta = (sa["median_s"] - sb["median_s"]) / sa["median_s"] if sa["median_s"] > 0 else 0.0
            gain_thr = max(0.05, 3.0 * combined_noise)
            reg_thr = max(0.02, 2.0 * combined_noise)
            verdict = "GAIN" if delta >= gain_thr else ("REGRESS" if delta < -reg_thr else "FLAT")
            print(
                f"[{cname:20s}] n={sa['n']:2d} "
                f"{a_key}={sa['median_s']:.4f}s (p95={sa['p95_s']:.4f}s max={sa['max_s']:.4f}s) "
                f"{b_key}={sb['median_s']:.4f}s (p95={sb['p95_s']:.4f}s max={sb['max_s']:.4f}s) "
                f"delta={delta*100:+.2f}% noise={combined_noise*100:.2f}% "
                f"(thr +{gain_thr*100:.1f}%/-{reg_thr*100:.1f}%) -> {verdict}"
            )
            results[cname] = {
                a_key: {
                    **sa,
                    "peak_rss_max": max(rss_vals[a_key]) if rss_vals[a_key] else None,
                    "page_faults_med": statistics.median(pf_vals[a_key]) if pf_vals[a_key] else None,
                    "cpu_s_med": statistics.median(cpu_vals[a_key]) if cpu_vals[a_key] else None,
                    **({"diag": diag_data[a_key]} if diag_data[a_key] else {}),
                    **({"seek": seek_meta[a_key]} if seek_meta[a_key] else {}),
                },
                b_key: {
                    **sb,
                    "peak_rss_max": max(rss_vals[b_key]) if rss_vals[b_key] else None,
                    "page_faults_med": statistics.median(pf_vals[b_key]) if pf_vals[b_key] else None,
                    "cpu_s_med": statistics.median(cpu_vals[b_key]) if cpu_vals[b_key] else None,
                    **({"diag": diag_data[b_key]} if diag_data[b_key] else {}),
                    **({"seek": seek_meta[b_key]} if seek_meta[b_key] else {}),
                },
                "delta": delta,
                "combined_noise": combined_noise,
                "gain_threshold": gain_thr,
                "regress_threshold": reg_thr,
                "verdict": verdict,
                "errors": errors,
            }
            continue

        print(f"\n=== {cname} ({file_count} files, {total_mib:.1f} MiB) ===")
        for t in tool_names:
            times: list[float] = []
            rss_vals = []
            pf_vals = []
            cpu_vals = []
            diag_info: dict[str, object] = {}
            seek_info: dict[str, object] = {}
            base_idx: Path | None = None
            error_msg = None
            verified_ok = False

            if args.lane == "seek-reuse" and t.startswith("unzippy"):
                base_idx = args.out_root / f"immutable-{cname}-{t}.uzpx"
                if base_idx.exists():
                    base_idx.unlink()
                dest = args.out_root / f"seek-setup-{cname}-{t}"
                _clean_dir(dest)
                dest.mkdir(parents=True, exist_ok=True)
                cmd = _build_cmd(t, arc, dest, [], base_idx)
                b_dt, b_code, b_err, _, _, _ = _run_once(cmd, global_env)
                _clean_dir(dest)
                if b_code != 0 or not base_idx.exists():
                    error_msg = f"seek-reuse setup failed (exit {b_code}): {b_err}"
                else:
                    seek_info["seek_build_s"] = b_dt
                    seek_info["seek_index_bytes"] = base_idx.stat().st_size

            if error_msg is None and need_diag:
                sp = (
                    (args.out_root / f"diag-build-{cname}-{t}.uzpx")
                    if args.lane == "seek-build"
                    else base_idx
                )
                diag_info, d_err = _run_diag_probe(t, arc, [], global_env, sp)
                if args.lane == "seek-build" and sp is not None and sp.exists():
                    seek_info["seek_index_bytes"] = sp.stat().st_size
                    sp.unlink()
                if d_err:
                    error_msg = d_err
                elif args.lane == "seek-reuse" and t.startswith("unzippy"):
                    hints_ok = int(diag_info.get("hints_ok", diag_info.get("par_hints_ok", 0)) or 0)
                    if hints_ok <= 0:
                        error_msg = f"seek-reuse assertion failed: hints_ok={hints_ok} (expected > 0)"

            if error_msg is None:
                for r in range(args.warmup + args.runs):
                    is_warmup = r < args.warmup
                    _evict_if_cold(arc)
                    dest = args.out_root / f"run-{cname}-{t}"
                    _clean_dir(dest)
                    dest.mkdir(parents=True, exist_ok=True)
                    run_seek = None
                    if args.lane == "seek-build":
                        run_seek = args.out_root / f"run-idx-{cname}-{t}.uzpx"
                        if run_seek.exists():
                            run_seek.unlink()
                    elif args.lane == "seek-reuse" and base_idx is not None:
                        run_seek = args.out_root / f"run-idx-{cname}-{t}.uzpx"
                        shutil.copyfile(base_idx, run_seek)
                    cmd = _build_cmd(t, arc, dest, [], run_seek)
                    dt, code, err, peak_rss, pf, cpu_s = _run_once(cmd, global_env)
                    if run_seek is not None and run_seek.exists():
                        if args.lane == "seek-build":
                            seek_info["seek_index_bytes"] = run_seek.stat().st_size
                        run_seek.unlink()
                    if code != 0:
                        error_msg = f"exit {code}: {err}"
                        _clean_dir(dest)
                        break
                    if not verified_ok and not args.no_verify and all_tools[t]["writes"]:
                        verr = _verify_dir(dest, manifest)
                        if verr:
                            error_msg = f"verify failed: {verr}"
                            _clean_dir(dest)
                            break
                        verified_ok = True
                    _clean_dir(dest)
                    if not is_warmup:
                        times.append(dt)
                        if peak_rss is not None:
                            rss_vals.append(peak_rss)
                        if pf is not None:
                            pf_vals.append(pf)
                        if cpu_s is not None:
                            cpu_vals.append(cpu_s)
                    _drain_io()

            if base_idx is not None and base_idx.exists():
                base_idx.unlink()

            if error_msg:
                print(f"  {t:14s} FAILED ({error_msg})")
                results[cname][t] = {"error": error_msg}
                return_code = 1
            else:
                st = _stats(times)
                mib_s = total_mib / st["median_s"] if st["median_s"] > 0 else 0.0
                files_s = file_count / st["median_s"] if st["median_s"] > 0 else 0.0
                rss_mib = (max(rss_vals) / (1 << 20)) if rss_vals else None
                rss_str = f"{rss_mib:6.1f} MiB" if rss_mib is not None else "     n/a  "
                print(
                    f"  {t:14s} med={st['median_s']:7.3f}s p95={st['p95_s']:7.3f}s "
                    f"[{st['min_s']:.3f}..{st['max_s']:.3f}] "
                    f"{mib_s:7.1f} MiB/s  {files_s:9.0f} files/s  rss={rss_str}"
                )
                results[cname][t] = {
                    **st,
                    "mib_s": mib_s,
                    "files_s": files_s,
                    "peak_rss_max": max(rss_vals) if rss_vals else None,
                    "page_faults_med": statistics.median(pf_vals) if pf_vals else None,
                    "cpu_s_med": statistics.median(cpu_vals) if cpu_vals else None,
                    "verified": verified_ok,
                    **({"diag": diag_info} if diag_info else {}),
                    **({"seek": seek_info} if seek_info else {}),
                }

    if args.compare and args.require_mechanism != "none" and not mechanism_exercised:
        print(
            f"[gate] FAILED: required mechanism '{args.require_mechanism}' was never exercised across compared corpora",
            file=sys.stderr,
        )
        return_code = 1

    _clean_dir(args.out_root)
    ts = datetime.now().strftime("%Y%m%d-%H%M%S")
    save_path = args.save or (RESULTS_DIR / f"{ts}.json")
    save_path.parent.mkdir(parents=True, exist_ok=True)
    save_path.write_text(json.dumps({"env": env, "results": results}, indent=2), encoding="utf-8")
    print(f"\nSaved results to {save_path}")
    return return_code


if __name__ == "__main__":
    raise SystemExit(main())
