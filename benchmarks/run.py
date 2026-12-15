#!/usr/bin/env python3
"""Unified entry point inside benchmarks/ to run all benchmarks and update docs/html/benchmark.html.

Usage:
    python benchmarks/run.py               # Measure all ecosystems (spid3r, selfhost, rust, node, php, python) + render docs/html/benchmark.html
    python benchmarks/run.py --all         # Also refresh selfhost-latest.json and compute-latest.json (Phase 0) + render
    python benchmarks/run.py --quick       # Fast run (reduced rounds + lev20) + render docs/html/benchmark.html
    python benchmarks/run.py --render      # Re-render docs/html/benchmark.html from existing benchmarks/json/*.json
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REPORT_PY = ROOT / "tools" / "bench" / "bench_report.py"


def main() -> int:
    return subprocess.run([sys.executable, str(REPORT_PY)] + sys.argv[1:], cwd=ROOT).returncode


if __name__ == "__main__":
    sys.exit(main())
