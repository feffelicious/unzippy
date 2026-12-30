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


def _peak_rss_windows(handle: int) -> int | None:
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
            return int(pmc.PeakWorkingSetSize)
    except Exception:
        return None
    return None


def _run_once(cmd: list[str]) -> tuple[float, int, str, int | None]:
    """Run one command, returning (elapsed_s, exit_code, stderr, peak_rss_bytes)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
    )
    peak_rss: int | None = None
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
            return elapsed, code, err_b.decode("utf-8", "replace").strip(), peak_rss
        except Exception:
            th.join(timeout=1.0)
            err_b = b"".join(chunks)
    _, rem_err = proc.communicate()
    if rem_err:
        err_b += rem_err
    elapsed = time.perf_counter() - t0
    if os.name == "nt" and hasattr(proc, "_handle"):
        try:
            peak_rss = _peak_rss_windows(int(proc._handle))
        except Exception:
            peak_rss = None
    return elapsed, proc.returncode, (err_b or b"").decode("utf-8", "replace").strip(), peak_rss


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
    med = statistics.median(samples)
    mad = statistics.median([abs(x - med) for x in samples])
    rel_sigma = (1.4826 * mad / med) if med > 0 else 0.0
    noise = (1.2533 * rel_sigma / math.sqrt(n)) if n > 0 else 0.0
    return {
        "n": n,
        "median_s": med,
        "min_s": min(samples),
        "max_s": max(samples),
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
    ap.add_argument("--cold", action="store_true", help="Require verified cold-cache eviction.")
    ap.add_argument("--no-verify", action="store_true", help="Skip SHA-256 verification.")
    ap.add_argument("--save", type=Path, help="Output JSON path (default: bench/results/<ts>.json).")
    args = ap.parse_args()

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

    args.out_root.mkdir(parents=True, exist_ok=True)
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    env = _collect_env(all_tools, tool_names)
    env["cache_mode"] = "cold" if args.cold else "warm"
    env["cold_method"] = cold_method

    results: dict[str, dict[str, object]] = {}
    return_code = 0
    print(f"Tools: {', '.join(tool_names)} | Cache: {env['cache_mode']} | Runs: {args.runs}")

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
            samples: dict[str, list[float]] = {a_name: [], b_name: []}
            rss_vals: dict[str, list[int]] = {a_name: [], b_name: []}
            errors: dict[str, str] = {}
            verified: set[str] = set()

            for t in (a_name, b_name):
                for _ in range(args.warmup):
                    if args.cold:
                        _drop_caches()
                    dest = args.out_root / f"warm-{cname}-{t}"
                    _clean_dir(dest)
                    dest.mkdir(parents=True, exist_ok=True)
                    cmd = all_tools[t]["cmd"](all_tools[t]["exe"], arc, dest)  # type: ignore[operator]
                    _, code, err, _ = _run_once(cmd)
                    if code != 0:
                        errors[t] = f"exit {code}: {err}"
                        _clean_dir(dest)
                        break
                    if not args.no_verify and all_tools[t]["writes"] and t not in verified:
                        verr = _verify_dir(dest, manifest)
                        if verr:
                            errors[t] = f"verify failed: {verr}"
                            _clean_dir(dest)
                            break
                        verified.add(t)
                    _clean_dir(dest)
                    _drain_io()

            if errors:
                print(f"[{cname}] FAILED (non-promotable): {errors}")
                results[cname] = {"verdict": "FAIL", "errors": errors}
                return_code = 1
                continue

            for pair_idx in range(args.max_runs):
                order = (a_name, b_name) if pair_idx % 2 == 0 else (b_name, a_name)
                for t in order:
                    if args.cold:
                        _drop_caches()
                    dest = args.out_root / f"ab-{cname}-{t}"
                    _clean_dir(dest)
                    dest.mkdir(parents=True, exist_ok=True)
                    cmd = all_tools[t]["cmd"](all_tools[t]["exe"], arc, dest)  # type: ignore[operator]
                    dt, code, err, peak_rss = _run_once(cmd)
                    if code != 0:
                        _clean_dir(dest)
                        errors[t] = f"exit {code}: {err}"
                        break
                    # Even with --warmup 0, verify at least one output per writing tool.
                    if not args.no_verify and all_tools[t]["writes"] and t not in verified:
                        verr = _verify_dir(dest, manifest)
                        if verr:
                            _clean_dir(dest)
                            errors[t] = f"verify failed: {verr}"
                            break
                        verified.add(t)
                    _clean_dir(dest)
                    samples[t].append(dt)
                    if peak_rss is not None:
                        rss_vals[t].append(peak_rss)
                    _drain_io()
                if errors:
                    break
                if pair_idx + 1 >= args.runs:
                    sa, sb = _stats(samples[a_name]), _stats(samples[b_name])
                    if sa["noise"] < 0.01 and sb["noise"] < 0.01:
                        break

            na, nb = len(samples[a_name]), len(samples[b_name])
            missing_verify = [
                t for t in (a_name, b_name)
                if not args.no_verify and all_tools[t]["writes"] and t not in verified
            ]
            if errors or na != nb or na < args.runs or missing_verify:
                reason = {
                    "errors": errors,
                    "n_a": na,
                    "n_b": nb,
                    "min_runs": args.runs,
                    "missing_verify": missing_verify,
                }
                print(f"[{cname:13s}] FAILED (non-promotable): {reason}")
                results[cname] = {"verdict": "FAIL", **reason}
                return_code = 1
                continue

            sa, sb = _stats(samples[a_name]), _stats(samples[b_name])
            combined_noise = math.sqrt(sa["noise"] ** 2 + sb["noise"] ** 2)
            delta = (sa["median_s"] - sb["median_s"]) / sa["median_s"] if sa["median_s"] > 0 else 0.0
            gain_thr = max(0.05, 3.0 * combined_noise)
            reg_thr = max(0.02, 2.0 * combined_noise)
            verdict = "GAIN" if delta >= gain_thr else ("REGRESS" if delta < -reg_thr else "FLAT")
            print(
                f"[{cname:13s}] n={sa['n']:2d} "
                f"{a_name}={sa['median_s']:.4f}s {b_name}={sb['median_s']:.4f}s "
                f"delta={delta*100:+.2f}% noise={combined_noise*100:.2f}% "
                f"(thr +{gain_thr*100:.1f}%/-{reg_thr*100:.1f}%) -> {verdict}"
            )
            results[cname] = {
                a_name: {**sa, "peak_rss_max": max(rss_vals[a_name]) if rss_vals[a_name] else None},
                b_name: {**sb, "peak_rss_max": max(rss_vals[b_name]) if rss_vals[b_name] else None},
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
            error_msg = None
            verified_ok = False
            for r in range(args.warmup + args.runs):
                is_warmup = r < args.warmup
                if args.cold:
                    _drop_caches()
                dest = args.out_root / f"run-{cname}-{t}"
                _clean_dir(dest)
                dest.mkdir(parents=True, exist_ok=True)
                cmd = all_tools[t]["cmd"](all_tools[t]["exe"], arc, dest)  # type: ignore[operator]
                dt, code, err, peak_rss = _run_once(cmd)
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
                _drain_io()

            if error_msg:
                print(f"  {t:14s} FAILED ({error_msg})")
                results[cname][t] = {"error": error_msg}
            else:
                st = _stats(times)
                mib_s = total_mib / st["median_s"] if st["median_s"] > 0 else 0.0
                files_s = file_count / st["median_s"] if st["median_s"] > 0 else 0.0
                rss_mib = (max(rss_vals) / (1 << 20)) if rss_vals else None
                rss_str = f"{rss_mib:6.1f} MiB" if rss_mib is not None else "     n/a  "
                print(
                    f"  {t:14s} med={st['median_s']:7.3f}s "
                    f"[{st['min_s']:.3f}..{st['max_s']:.3f}] "
                    f"{mib_s:7.1f} MiB/s  {files_s:9.0f} files/s  rss={rss_str}"
                )
                results[cname][t] = {
                    **st,
                    "mib_s": mib_s,
                    "files_s": files_s,
                    "peak_rss_max": max(rss_vals) if rss_vals else None,
                    "verified": verified_ok,
                }

    _clean_dir(args.out_root)
    ts = datetime.now().strftime("%Y%m%d-%H%M%S")
    save_path = args.save or (RESULTS_DIR / f"{ts}.json")
    save_path.parent.mkdir(parents=True, exist_ok=True)
    save_path.write_text(json.dumps({"env": env, "results": results}, indent=2), encoding="utf-8")
    print(f"\nSaved results to {save_path}")
    return return_code


if __name__ == "__main__":
    raise SystemExit(main())
