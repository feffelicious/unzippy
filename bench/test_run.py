#!/usr/bin/env python3
"""Unit tests for bench/run.py fail-closed comparison & verification gates."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile

RUN_PY = Path(__file__).resolve().parent / "run.py"


def _make_corpus(corpora_dir: Path, name: str = "tiny-test") -> Path:
    arc = corpora_dir / f"{name}.zip"
    payload = b"hello unzippy benchmark harness\n" * 8
    with zipfile.ZipFile(arc, "w", compression=zipfile.ZIP_STORED) as zf:
        zf.writestr("a.txt", payload)
    manifest = {
        "total_bytes": len(payload),
        "file_count": 1,
        "files": {
            "a.txt": {
                "size": len(payload),
                "sha256": hashlib.sha256(payload).hexdigest(),
            }
        },
    }
    (corpora_dir / f"{name}.manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    return arc


class TestBenchRunFailClosed(unittest.TestCase):
    def _run_compare(
        self,
        tmp: Path,
        script_a: str,
        script_b: str,
        *,
        runs: int = 3,
        warmup: int = 0,
        extra_args: list[str] | None = None,
    ) -> tuple[subprocess.CompletedProcess[str], dict]:
        corpora = tmp / "corpora"
        corpora.mkdir(exist_ok=True)
        _make_corpus(corpora, "tiny-test")
        out_root = tmp / "out"
        save = tmp / "result.json"

        py_a = tmp / "tool_a.py"
        py_b = tmp / "tool_b.py"
        py_a.write_text(script_a, encoding="utf-8")
        py_b.write_text(script_b, encoding="utf-8")

        # Wrap Python tools via monkeypatch shim invoking run.py's main().
        driver = tmp / "driver.py"
        driver.write_text(
            f"""
import sys
from pathlib import Path
sys.path.insert(0, {str(RUN_PY.parent)!r})
import run as bench_run

def _fake_discover():
    return {{
        "a": {{"exe": sys.executable, "cmd": lambda exe, arc, dest: [exe, {str(py_a)!r}, str(arc), str(dest)], "writes": True}},
        "b": {{"exe": sys.executable, "cmd": lambda exe, arc, dest: [exe, {str(py_b)!r}, str(arc), str(dest)], "writes": True}},
    }}

bench_run.discover_tools = _fake_discover
bench_run._drain_io = lambda: None
sys.argv = [
    "run.py", "--corpora-dir", {str(corpora)!r}, "--out-root", {str(out_root)!r},
    "--corpora", "tiny-test", "--compare", "a", "b",
    "--runs", {str(runs)!r}, "--max-runs", {str(runs)!r}, "--warmup", {str(warmup)!r},
    "--save", {str(save)!r},
] + {extra_args or []!r}
raise SystemExit(bench_run.main())
""",
            encoding="utf-8",
        )
        proc = subprocess.run([sys.executable, str(driver)], capture_output=True, text=True)
        data = json.loads(save.read_text(encoding="utf-8")) if save.exists() else {}
        return proc, data

    def test_first_run_failure_is_non_promotable(self) -> None:
        ok = "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as z: z.extractall(sys.argv[2])\n"
        fail = "import sys\nsys.exit(1)\n"
        with tempfile.TemporaryDirectory() as td:
            proc, data = self._run_compare(Path(td), ok, fail, runs=2, warmup=0)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(data["results"]["tiny-test"]["verdict"], "FAIL")

    def test_late_failure_after_good_pairs_is_non_promotable(self) -> None:
        ok = "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as z: z.extractall(sys.argv[2])\n"
        late_fail = """
import pathlib, sys, zipfile
cnt_p = pathlib.Path(sys.argv[0]).with_suffix('.cnt')
n = int(cnt_p.read_text()) if cnt_p.exists() else 0
n += 1
cnt_p.write_text(str(n))
if n >= 3:
    sys.exit(1)
with zipfile.ZipFile(sys.argv[1]) as z:
    z.extractall(sys.argv[2])
"""
        with tempfile.TemporaryDirectory() as td:
            proc, data = self._run_compare(Path(td), ok, late_fail, runs=3, warmup=0)
            self.assertNotEqual(proc.returncode, 0)
            res = data["results"]["tiny-test"]
            self.assertEqual(res["verdict"], "FAIL")
            self.assertTrue(res["errors"])

    def test_warmup_zero_still_verifies_output(self) -> None:
        ok = "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as z: z.extractall(sys.argv[2])\n"
        bad = "import pathlib, sys\n(pathlib.Path(sys.argv[2]) / 'a.txt').write_bytes(b'corrupt')\n"
        with tempfile.TemporaryDirectory() as td:
            proc, data = self._run_compare(Path(td), ok, bad, runs=2, warmup=0)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(data["results"]["tiny-test"]["verdict"], "FAIL")

    def test_missing_requested_corpus_fails_loudly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc = subprocess.run(
                [sys.executable, str(RUN_PY), "--corpora-dir", td, "--corpora", "does-not-exist"],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0)


if __name__ == "__main__":
    unittest.main()
