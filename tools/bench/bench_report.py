#!/usr/bin/env python3
"""Measure the Spid3r benchmark suite and render docs/html/benchmark.html.

Two phases, so the page can be re-rendered without re-measuring:

    python tools/bench/bench_report.py --measure   # writes benchmarks/json/micro-suite.json
    python tools/bench/bench_report.py --render    # writes docs/html/benchmark.html
    python tools/bench/bench_report.py             # both

Everything here is wall-clock, best-of-N, measured by spawning a fresh process
per run - the same method `spid3r bench` itself uses. Interpreter/runtime
startup is measured separately via a no-op invocation so both raw wall time
and startup-adjusted compute time are reported honestly.
"""

import argparse
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rss_measure  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
BENCH = ROOT / "benchmarks"
JSON_DIR = BENCH / "json"
SPID3R_DIR = BENCH / "spid3r"
OUT_HTML = ROOT / "docs" / "html" / "benchmark.html"
OUT_JSON = JSON_DIR / "micro-suite.json"
JIT_SUITE_JSON = JSON_DIR / "jit-suite.json"
LANGUAGES_SUITE_JSON = JSON_DIR / "languages-suite.json"
REF_P1_JSON = JSON_DIR / "compute-baseline.json"
LATEST_COMPUTE_JSON = JSON_DIR / "compute-latest.json"
REF_P2_JSON = JSON_DIR / "selfhost-baseline.json"
LATEST_SELFHOST_JSON = JSON_DIR / "selfhost-latest.json"
BUDGETS_JSON = JSON_DIR / "footprint-budgets.json"

ITERS = {
    "arith": 2_000_000,
    "strings": 30_000,
    "list": 200_000,
    "map": 40_000,
    "methods": 200_000,
    "closures": 40_000,
    "json": 2_000,
    "tasks": 2_000,
    "equality": 100_000,
    "set": 5_000,
}

FLOORS = {
    "arith": 6_000_000,
    "strings": 140_000,
    "list": 800_000,
    "map": 160_000,
    "methods": 500_000,
    "closures": 170_000,
    "json": 8_000,
    "tasks": 6_000,
    "equality": 500_000,
    "set": 30_000,
}

STARTUP_FLOOR_MS = 8.5

WORKLOAD_ORDER = [
    "arith",
    "methods",
    "strings",
    "list",
    "map",
    "closures",
    "json",
    "tasks",
    "equality",
    "set",
]

BENCH_NAMES = {
    "arith": "Arithmetic &amp; Loop",
    "strings": "String Building",
    "list": "List Churn",
    "map": "Map / Dict",
    "methods": "Method Dispatch",
    "closures": "Closures",
    "json": "JSON Encode / Decode",
    "tasks": "Spawn &amp; Join",
    "equality": "Scalar Equality",
    "set": "Set Probes",
    "stress_suite": "Stress Suite",
}

BENCH_DESC = {
    "arith": "2M-iteration integer accumulation loop",
    "strings": "30K string concatenations and slices",
    "list": "200K pushes then pops, summing values",
    "map": "40K hash inserts and lookups",
    "methods": "200K method calls on objects",
    "closures": "40K closure allocations and calls",
    "json": "2K encode/decode round-trips",
    "tasks": "2K spawn/channel task round-trips",
    "equality": "100K dynamic/scalar equality checks",
    "set": "5K hash set inserts and membership probes",
    "stress_suite": "Mixed workload, correctness only (ungated)",
}


def bin_path() -> Path:
    for name in ("spid3r.exe", "spid3r"):
        p = ROOT / "target" / "release" / name
        if p.exists():
            return p
    sys.exit("target/release/spid3r not found - run `cargo build --release` first")


TIME_RE = re.compile(
    r"^(?P<stem>[a-z_]+)\s+(?P<iters>\d+|-)\s+(?P<time>[\d.]+)(?P<unit>ms|s|µs)\s+(?P<rate>[\d.]+|-)\s*$"
)


def parse_bench_table(out: str):
    rows = {}
    for line in out.splitlines():
        m = TIME_RE.match(line.strip())
        if not m:
            continue
        unit = m.group("unit")
        val = float(m.group("time"))
        ms = val * 1000 if unit == "s" else (val / 1000 if unit == "µs" else val)
        rows[m.group("stem")] = {"ms": ms}
    return rows


def parse_spid3r_version(out: str) -> str:
    ver = re.search(r"^\s*Version\s+(\S+)", out, re.MULTILINE)
    lang = re.search(r"^\s*Language\s+(\S+)", out, re.MULTILINE)
    if ver:
        return f"spid3r {ver.group(1)} (language {lang.group(1)})" if lang else f"spid3r {ver.group(1)}"
    lines = [line.strip() for line in out.splitlines() if line.strip()]
    return lines[0] if lines else "spid3r"


def git_sha() -> str:
    try:
        p = subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=10,
        )
        return p.stdout.strip() if p.returncode == 0 else "unknown"
    except OSError:
        return "unknown"


def run_bench(engine: str, runs: int, compare: bool = False):
    cmd = [str(bin_path()), "bench", "--engine", engine, "--runs", str(runs)]
    if compare:
        cmd.append("--compare")
    proc = subprocess.run(
        cmd, cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace"
    )
    if proc.returncode != 0:
        sys.exit(f"`spid3r bench --engine {engine}` failed:\n{proc.stdout}\n{proc.stderr}")
    return parse_bench_table(proc.stdout), proc.stdout


def best_of_measured(cmd, runs, expected_stdout=None):
    """Best wall-clock (ms) and median Peak RSS (MiB) over N fresh process runs."""
    best = float("inf")
    rss_samples = []
    for _ in range(runs):
        res = rss_measure.run_subprocess_measured(cmd, cwd=ROOT)
        if res["rc"] != 0:
            raise RuntimeError(f"command {cmd} failed (exit {res['rc']}): {res['stderr'].strip()}")
        if expected_stdout is not None and res["stdout"].strip() != expected_stdout:
            raise RuntimeError(
                f"checksum mismatch for {cmd}: got {res['stdout'].strip()!r}, expected {expected_stdout!r}"
            )
        best = min(best, res["wall_ms"])
        if res.get("peak_rss_mib") is not None:
            rss_samples.append(res["peak_rss_mib"])
    med_rss = round(statistics.median(rss_samples), 3) if rss_samples else None
    return best, med_rss


def best_of(cmd, runs, expected_stdout=None):
    """Best wall-clock of N fresh process runs, in ms (checking stdout if supplied)."""
    best, _ = best_of_measured(cmd, runs, expected_stdout=expected_stdout)
    return best


RESOLUTION_ABS_MS = 0.5
RESOLUTION_MAD_FACTOR = 2.0


def startup_stats(cmd, runs=15, warmup=3):
    """(best_ms, mad_ms) for a no-op invocation after discarding warmup runs."""
    for _ in range(warmup):
        subprocess.run(cmd, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    samples = []
    for _ in range(runs):
        t0 = time.perf_counter()
        subprocess.run(cmd, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        samples.append((time.perf_counter() - t0) * 1000)
    samples.sort()
    best = samples[0]
    med = samples[len(samples) // 2]
    mad = sorted(abs(s - med) for s in samples)[len(samples) // 2]
    return best, mad


def measure_selfhost(binp: str, stems, runs_sh: int, rss_out: dict | None = None):
    """Build release AOT executables via Stage-1 `spid3r-self` and measure them."""
    import languages_bench  # noqa: E402

    sh_bin = languages_bench.ensure_selfhost_bin(Path(binp))
    if not sh_bin:
        return {}, None, "spid3r-self binary unavailable"
    results = {}
    sh_startup = None
    exe_suf = ".exe" if os.name == "nt" else ""
    with tempfile.TemporaryDirectory(prefix="spid3r_micro_sh_") as td:
        tmp = Path(td)
        empty_src = tmp / "empty.matrix"
        empty_src.write_text("fn main() { return 0; }\n", encoding="utf-8")
        empty_exe = tmp / f"empty{exe_suf}"
        b0 = subprocess.run(
            [str(sh_bin), "build", "--release", str(empty_src), "-o", str(empty_exe)],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        if b0.returncode == 0 and empty_exe.is_file():
            sh_startup = startup_stats([str(empty_exe)], runs=9)

        for stem in stems:
            src = SPID3R_DIR / f"{stem}.matrix"
            if not src.is_file():
                continue
            vm_ref = subprocess.run(
                [binp, "run", "--engine", "vm", str(src)],
                cwd=ROOT,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            if vm_ref.returncode != 0:
                continue
            expected = vm_ref.stdout.strip()
            out_exe = tmp / f"{stem}{exe_suf}"
            b = subprocess.run(
                [str(sh_bin), "build", "--release", str(src), "-o", str(out_exe)],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            if b.returncode != 0 or not out_exe.is_file():
                continue
            best_ms, med_rss = best_of_measured([str(out_exe)], runs_sh, expected_stdout=expected)
            results[stem] = best_ms
            if rss_out is not None and med_rss is not None:
                rss_out[stem] = med_rss
    return results, sh_startup, None


def measure_rust_micro(binp: str, stems, runs_rust: int, rss_out: dict | None = None):
    """Build benchmarks/rust and measure Rust (-O3) across micro-suite stems."""
    import languages_bench  # noqa: E402

    rust_bin = languages_bench.ensure_rust_bench_bin()
    if not rust_bin:
        return {}, None, "Rust micro benchmark binary unavailable"
    rust_startup = startup_stats([str(rust_bin), "noop"], runs=9)
    results = {}
    for stem in stems:
        src = SPID3R_DIR / f"{stem}.matrix"
        if not src.is_file():
            continue
        vm_ref = subprocess.run(
            [binp, "run", "--engine", "vm", str(src)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if vm_ref.returncode != 0:
            continue
        expected = vm_ref.stdout.strip()
        try:
            best_ms, med_rss = best_of_measured([str(rust_bin), stem], runs_rust, expected_stdout=expected)
            results[stem] = best_ms
            if rss_out is not None and med_rss is not None:
                rss_out[stem] = med_rss
        except RuntimeError:
            continue
    return results, rust_startup, None


def measure_aot(binp: str, stems, runs_aot: int, rss_out: dict | None = None):
    """Build release AOT executables for each micro workload and measure them."""
    results = {}
    aot_startup = None
    exe_suf = ".exe" if os.name == "nt" else ""
    with tempfile.TemporaryDirectory(prefix="spid3r_micro_aot_") as td:
        tmp = Path(td)
        empty_src = tmp / "empty.matrix"
        empty_src.write_text("fn main() { return 0; }\n", encoding="utf-8")
        empty_exe = tmp / f"empty{exe_suf}"
        b0 = subprocess.run(
            [binp, "build", "--release", str(empty_src), "-o", str(empty_exe)],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        if b0.returncode != 0:
            return results, None, f"AOT unavailable in this build: {b0.stderr.strip()[:120]}"
        aot_startup = startup_stats([str(empty_exe)], runs=9)

        for stem in stems:
            src = SPID3R_DIR / f"{stem}.matrix"
            if not src.is_file():
                continue
            # Reference stdout from VM
            vm_ref = subprocess.run(
                [binp, "run", "--engine", "vm", str(src)],
                cwd=ROOT,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            if vm_ref.returncode != 0:
                continue
            expected = vm_ref.stdout.strip()
            out_exe = tmp / f"{stem}{exe_suf}"
            b = subprocess.run(
                [binp, "build", "--release", str(src), "-o", str(out_exe)],
                cwd=ROOT,
                capture_output=True,
                text=True,
            )
            if b.returncode != 0:
                continue
            best_ms, med_rss = best_of_measured([str(out_exe)], runs_aot, expected_stdout=expected)
            results[stem] = best_ms
            if rss_out is not None and med_rss is not None:
                rss_out[stem] = med_rss
    return results, aot_startup, None


JIT_WORKLOADS = [
    ("loop_osr", "jit/loop_osr.matrix", "20M-iter Loop-OSR", "20M-iteration integer loop inside main() (triggers OSR at 2M)"),
    ("bitwise_mix", "jit/bitwise_mix.matrix", "10M Bitwise Mix", "10M-iteration xorshift (^, <<, >>, &) + Loop-OSR"),
    ("method_inline", "jit/method_inline.matrix", "3M Leaf Methods", "3M monomorphic 0-arg leaf method calls (ClassId-guarded inline)"),
    ("recursion", "jit/recursion.matrix", "Recursive fib(30)", "2.69M recursive calls exercising Tier-1 self-recursion"),
    ("hot_calls", "jit/hot_calls.matrix", "250K Hot Helper Calls", "250K calls to pure integer helper (triggers hot-fn JIT at 60K)"),
    ("prime", "compute/prime.matrix", "Prime Counting (<50K)", "Phase 0 prime loop calling is_prime() 50K times"),
    ("arith", "arith.matrix", "2M Arith Loop", "Micro-suite 2M-iteration integer accumulation loop"),
]


def measure_jit(binp: str, runs: int = 5, affinity: dict | None = None):
    """Measure Tier-0 (--jit=off) vs Tier-1 (--jit=auto / --jit=eager) vs Native AOT."""
    exe_suf = ".exe" if os.name == "nt" else ""
    sp_startup, sp_mad = startup_stats([binp, "--version"], runs=9)
    out = {
        "generated": datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "git_sha": git_sha(),
        "spid3r_version": parse_spid3r_version(
            subprocess.run(
                [binp, "--version"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            ).stdout
        ),
        "host": {
            "os": platform.platform(),
            "cpu": cpu_name(),
            "cores": os.cpu_count(),
        },
        "affinity": affinity or {"pinned": False, "core": None, "method": None},
        "runs": runs,
        "startup": {"spid3r": sp_startup},
        "startup_mad": {"spid3r": sp_mad},
        "workloads": [],
    }

    with tempfile.TemporaryDirectory(prefix="spid3r_jit_aot_") as td:
        tmp = Path(td)
        empty_src = tmp / "empty.matrix"
        empty_src.write_text("fn main() { return 0; }\n", encoding="utf-8")
        empty_exe = tmp / f"empty{exe_suf}"
        b0 = subprocess.run(
            [binp, "build", "--release", str(empty_src), "-o", str(empty_exe)],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        aot_ok = b0.returncode == 0
        aot_startup = 0.0
        if aot_ok:
            aot_startup, aot_mad = startup_stats([str(empty_exe)], runs=9)
            out["startup"]["aot"] = aot_startup
            out["startup_mad"]["aot"] = aot_mad

        for stem, rel, title, desc in JIT_WORKLOADS:
            src = SPID3R_DIR / rel
            if not src.is_file():
                continue
            ref = subprocess.run(
                [binp, "run", "--engine", "vm", "--jit=off", str(src)],
                cwd=ROOT,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            if ref.returncode != 0:
                continue
            expected = ref.stdout.strip()
            # For compute/prime.matrix (which prints RESULT + TIME_US), pin the RESULT line only
            check_stdout = None if "TIME_US " in expected else expected
            expected_result = next((l for l in expected.splitlines() if l.startswith("RESULT ")), None)

            def best_checked(cmd):
                best = float("inf")
                rss_samples = []
                for _ in range(runs):
                    res = rss_measure.run_subprocess_measured(cmd, cwd=ROOT)
                    if res["rc"] != 0:
                        raise RuntimeError(f"{cmd} failed: {res['stderr'].strip()}")
                    if check_stdout is not None and res["stdout"].strip() != check_stdout:
                        raise RuntimeError(
                            f"checksum mismatch for {cmd}: {res['stdout'].strip()!r} != {check_stdout!r}"
                        )
                    if expected_result is not None and expected_result not in res["stdout"]:
                        raise RuntimeError(f"RESULT mismatch for {cmd}: missing {expected_result!r}")
                    best = min(best, res["wall_ms"])
                    if res.get("peak_rss_mib") is not None:
                        rss_samples.append(res["peak_rss_mib"])
                med_rss = round(statistics.median(rss_samples), 3) if rss_samples else None
                return best, med_rss

            t0_wall, t0_rss = best_checked([binp, "run", "--engine", "vm", "--jit=off", str(src)])
            auto_wall, auto_rss = best_checked([binp, "run", "--engine", "vm", "--jit=auto", str(src)])
            eager_wall, eager_rss = best_checked([binp, "run", "--engine", "vm", "--jit=eager", str(src)])
            aot_wall, aot_rss = None, None
            if aot_ok:
                out_exe = tmp / f"{stem}{exe_suf}"
                b = subprocess.run(
                    [binp, "build", "--release", str(src), "-o", str(out_exe)],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                )
                if b.returncode == 0:
                    aot_wall, aot_rss = best_checked([str(out_exe)])

            t0_adj = max(0.01, t0_wall - sp_startup)
            auto_adj = max(0.01, auto_wall - sp_startup)
            eager_adj = max(0.01, eager_wall - sp_startup)
            aot_adj = max(0.01, aot_wall - aot_startup) if aot_wall is not None else None
            out["workloads"].append(
                {
                    "stem": stem,
                    "path": f"benchmarks/spid3r/{rel}",
                    "title": title,
                    "desc": desc,
                    "checksum": expected_result or expected,
                    "wall": {
                        "tier0": t0_wall,
                        "jit_auto": auto_wall,
                        "jit_eager": eager_wall,
                        "aot": aot_wall,
                    },
                    "adj": {
                        "tier0": t0_adj,
                        "jit_auto": auto_adj,
                        "jit_eager": eager_adj,
                        "aot": aot_adj,
                    },
                    "peak_rss_mib": {
                        "tier0": t0_rss,
                        "jit_auto": auto_rss,
                        "jit_eager": eager_rss,
                        "aot": aot_rss,
                    },
                    "speedup_auto_vs_tier0": t0_adj / auto_adj,
                    "speedup_eager_vs_tier0": t0_adj / eager_adj,
                    "speedup_aot_vs_tier0": (t0_adj / aot_adj) if aot_adj else None,
                }
            )
    return out


def measure(runs_spid3r=5, runs_tree=3, runs_other=3, affinity: dict | None = None):
    binp = str(bin_path())
    php_prefix, php_info = rss_measure.resolve_php_cli(enable_jit=True)
    data = {
        "generated": datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "git_sha": git_sha(),
        "host": {
            "os": platform.platform(),
            "cpu": cpu_name(),
            "cores": os.cpu_count(),
            "python": platform.python_version(),
        },
        "affinity": affinity or {"pinned": False, "core": None, "method": None},
        "runtime_flags": {
            "php": php_info,
        },
        "runs": {"spid3r": runs_spid3r, "aot": runs_spid3r, "tree": runs_tree, "other": runs_other},
        "spid3r_version": parse_spid3r_version(
            subprocess.run(
                [binp, "--version"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            ).stdout
        ),
        "startup": {},
        "startup_mad": {},
        "resolution": {},
        "vm": {},
        "vm_jit_mode": "auto",
        "vm_tier0": {},
        "aot": {},
        "selfhost": {},
        "tree": {},
        "rust": {},
        "nodejs": {},
        "php": {},
        "python": {},
        "peak_rss_mib": {"vm": {}, "vm_tier0": {}, "tree": {}, "aot": {}, "selfhost": {}, "rust": {}},
        "gate": [],
    }

    def record_startup(key, cmd):
        best, mad = startup_stats(cmd)
        data["startup"][key] = best
        data["startup_mad"][key] = mad
        data["resolution"][key] = max(RESOLUTION_ABS_MS, RESOLUTION_MAD_FACTOR * mad)

    record_startup("spid3r", [binp, "--version"])
    if shutil.which("node"):
        record_startup("nodejs", ["node", "-e", ""])
        data["node_version"] = (
            subprocess.run(["node", "-v"], capture_output=True, text=True).stdout.strip().lstrip("v")
        )
    if php_prefix:
        record_startup("php", php_prefix + ["-r", ""])
        data["php_version"] = php_info.get("version") or (
            subprocess.run(php_prefix + ["-r", "echo PHP_VERSION;"], capture_output=True, text=True).stdout.strip()
        )
    if shutil.which("python"):
        record_startup("python", [sys.executable, "-c", ""])

    vm_rows, vm_out = run_bench("vm", runs_spid3r, compare=True)
    data["compare"] = True
    data["vm_raw"] = vm_out
    tree_rows, tree_out = run_bench("tree", runs_tree)
    data["tree_raw"] = tree_out

    for stem, row in vm_rows.items():
        data["vm"][stem] = row["ms"]
    for stem, row in tree_rows.items():
        data["tree"][stem] = row["ms"]

    # Explicit JIT-off Tier-0 isolation + Peak RSS per engine
    for stem in vm_rows:
        if stem not in ITERS:
            continue
        src = SPID3R_DIR / f"{stem}.matrix"
        if not src.is_file():
            continue
        t0_ms, t0_rss = best_of_measured(
            [binp, "run", "--engine", "vm", "--jit=off", str(src)], runs_spid3r
        )
        data["vm_tier0"][stem] = t0_ms
        if t0_rss is not None:
            data["peak_rss_mib"]["vm_tier0"][stem] = t0_rss
        _, auto_rss = best_of_measured(
            [binp, "run", "--engine", "vm", "--jit=auto", str(src)], min(3, runs_spid3r)
        )
        if auto_rss is not None:
            data["peak_rss_mib"]["vm"][stem] = auto_rss
        _, tree_rss = best_of_measured(
            [binp, "run", "--engine", "tree", str(src)], min(3, runs_tree)
        )
        if tree_rss is not None:
            data["peak_rss_mib"]["tree"][stem] = tree_rss

    # Measure Spid3r Native AOT (YamLLVM) on the same gated workloads
    aot_res, aot_st, aot_note = measure_aot(
        binp, [s for s in vm_rows if s in ITERS], runs_spid3r, rss_out=data["peak_rss_mib"]["aot"]
    )
    if aot_res:
        data["aot"] = aot_res
    if aot_st:
        best_a, mad_a = aot_st
        data["startup"]["aot"] = best_a
        data["startup_mad"]["aot"] = mad_a
        data["resolution"]["aot"] = max(RESOLUTION_ABS_MS, RESOLUTION_MAD_FACTOR * mad_a)
    if aot_note:
        data["aot_note"] = aot_note

    # Measure Self-Host Stage-1 (spid3r-self) AOT binaries on the same gated workloads
    sh_res, sh_st, _ = measure_selfhost(
        binp, [s for s in vm_rows if s in ITERS], runs_spid3r, rss_out=data["peak_rss_mib"]["selfhost"]
    )
    if sh_res:
        data["selfhost"] = sh_res
    if sh_st:
        best_sh, mad_sh = sh_st
        data["startup"]["selfhost"] = best_sh
        data["startup_mad"]["selfhost"] = mad_sh
        data["resolution"]["selfhost"] = max(RESOLUTION_ABS_MS, RESOLUTION_MAD_FACTOR * mad_sh)

    # Measure Rust (-O3) on the same gated workloads
    rs_res, rs_st, _ = measure_rust_micro(
        binp, [s for s in vm_rows if s in ITERS], runs_other, rss_out=data["peak_rss_mib"]["rust"]
    )
    if rs_res:
        data["rust"] = rs_res
    if rs_st:
        best_rs, mad_rs = rs_st
        data["startup"]["rust"] = best_rs
        data["startup_mad"]["rust"] = mad_rs
        data["resolution"]["rust"] = max(RESOLUTION_ABS_MS, RESOLUTION_MAD_FACTOR * mad_rs)
    if shutil.which("rustc"):
        data["rust_version"] = subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.strip()

    # Reference implementations in benchmarks/{nodejs,php,python}/
    for stem in vm_rows:
        if stem not in ITERS:
            continue
        fname = "json_bench" if stem == "json" else stem
        js = BENCH / "nodejs" / f"{fname}.js"
        if js.exists() and shutil.which("node"):
            data["nodejs"][stem] = best_of(["node", str(js)], runs_other)
        php = BENCH / "php" / f"{fname}.php"
        if php.exists() and php_prefix:
            data["php"][stem] = best_of(php_prefix + [str(php)], runs_other)
        py = BENCH / "python" / f"{fname}.py"
        if py.exists():
            data["python"][stem] = best_of([sys.executable, str(py)], runs_other)

    for stem in vm_rows:
        if stem not in ITERS:
            continue
        ms = data["vm"][stem]
        rate = ITERS[stem] / (ms / 1000.0)
        floor = FLOORS.get(stem)
        data["gate"].append(
            {
                "stem": stem,
                "rate": rate,
                "floor": floor,
                "margin": (rate / floor) if floor else None,
                "pass": (rate >= floor) if floor else None,
            }
        )

    data["adj"] = {}
    for engine, startup_key in (
        ("vm", "spid3r"),
        ("aot", "aot"),
        ("selfhost", "selfhost"),
        ("tree", "spid3r"),
        ("rust", "rust"),
        ("nodejs", "nodejs"),
        ("php", "php"),
        ("python", "python"),
    ):
        startup = data["startup"].get(startup_key, 0.0) or 0.0
        data["adj"][engine] = {
            stem: max(0.0, ms - startup) for stem, ms in (data.get(engine) or {}).items()
        }

    data["ratio_php"] = {}
    data["ratio_adj"] = {}
    data["ratio_ref"] = {}
    data["ratio_resolved"] = {}
    for engine in ("vm", "aot", "selfhost", "tree"):
        vs_php, vs_best, refs_used, resolved = {}, {}, {}, {}
        for stem, adj in data["adj"].get(engine, {}).items():
            php_adj = data["adj"]["php"].get(stem)
            if php_adj is not None and php_adj > data["resolution"].get("php", RESOLUTION_ABS_MS):
                vs_php[stem] = adj / php_adj

            usable = {
                ref: data["adj"][ref][stem]
                for ref in ("rust", "nodejs", "php", "python")
                if stem in data["adj"][ref]
                and data["adj"][ref][stem] > data["resolution"].get(ref, RESOLUTION_ABS_MS)
            }
            resolved[stem] = bool(usable)
            if usable:
                best_ref = min(usable, key=usable.get)
                vs_best[stem] = adj / usable[best_ref]
                refs_used[stem] = best_ref
        data["ratio_php"][engine] = vs_php
        data["ratio_adj"][engine] = vs_best
        data["ratio_ref"][engine] = refs_used
        data["ratio_resolved"][engine] = resolved

    return data


def ordered_workloads(data):
    known = [s for s in WORKLOAD_ORDER if s in data["vm"]]
    extra = [s for s in data["vm"] if s not in WORKLOAD_ORDER]
    return known + extra


def print_ratios(data):
    adj = data.get("adj") or {}
    vs_php = data.get("ratio_php") or {}
    vs_best = data.get("ratio_adj") or {}
    refs_used = data.get("ratio_ref") or {}
    resolved = data.get("ratio_resolved") or {}

    def fmt(v, width, prec=1):
        return f"{'-':>{width}}" if v is None else f"{v:>{width}.{prec}f}"

    print()
    print(
        f"{'workload':<10}{'aot adj':>9}{'vm adj':>9}{'vm/php':>8}"
        f"{'tree adj':>10}{'node adj':>10}{'php adj':>9}{'py adj':>8}   best_ref"
    )
    for stem in ordered_workloads(data):
        if stem == "stress_suite":
            continue
        aot_adj = (adj.get("aot") or {}).get(stem)
        vm_adj = (adj.get("vm") or {}).get(stem)
        tree_adj = (adj.get("tree") or {}).get(stem)
        nd_adj = (adj.get("nodejs") or {}).get(stem)
        php_adj = (adj.get("php") or {}).get(stem)
        py_adj = (adj.get("python") or {}).get(stem)
        is_res = (resolved.get("vm") or {}).get(stem, False)
        used = (refs_used.get("vm") or {}).get(stem, "") if is_res else ""
        print(
            f"{stem:<10}{fmt(aot_adj, 9)}{fmt(vm_adj, 9)}{fmt((vs_php.get('vm') or {}).get(stem), 8, 2)}"
            f"{fmt(tree_adj, 10)}{fmt(nd_adj, 10)}{fmt(php_adj, 9)}{fmt(py_adj, 8)}   {used}"
        )


def cpu_name():
    if platform.system() == "Windows":
        try:
            out = subprocess.run(
                ["powershell", "-NoProfile", "-Command", "(Get-CimInstance Win32_Processor).Name"],
                capture_output=True,
                text=True,
            ).stdout.strip()
            if out:
                return out.splitlines()[0]
        except OSError:
            pass
    if platform.system() == "Darwin":
        try:
            return subprocess.run(
                ["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True
            ).stdout.strip()
        except OSError:
            pass
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor() or "unknown CPU"


def verify_doc_sync() -> int:
    """Verify docs/html/benchmark.html and frozen JSON baselines agree on every published figure."""
    if not OUT_HTML.is_file():
        print("SYNC FAIL: missing docs/html/benchmark.html", file=sys.stderr)
        return 1
    bench_txt = OUT_HTML.read_text(encoding="utf-8")
    ref_p1 = json.loads(REF_P1_JSON.read_text(encoding="utf-8")) if REF_P1_JSON.is_file() else {}
    ref_p2 = json.loads(REF_P2_JSON.read_text(encoding="utf-8")) if REF_P2_JSON.is_file() else {}

    for tidx, tbl in enumerate(re.findall(r"<table\b[^>]*>.*?</table>", bench_txt, re.S), 1):
        rows = re.findall(r"<tr\b[^>]*>.*?</tr>", tbl, re.S)
        counts = [len(re.findall(r"<(?:th|td)\b", r)) for r in rows]
        if not counts or len(set(counts)) != 1:
            print(f"SYNC FAIL: docs/html/benchmark.html table {tidx} column-count drift {counts}", file=sys.stderr)
            return 1

    wl1 = ref_p1.get("workloads") or {}
    tg2 = ref_p2.get("targets") or {}
    pins = [
        ("P-1 prime VM", f"{wl1['prime']['vm']['passes'][0]['compute']['median']:.2f}"),
        ("P-1 prime native", f"{wl1['prime']['native']['passes'][0]['compute']['median']:.2f}"),
        ("P-1 prime Node", f"{wl1['prime']['node']['internal_compute_median_ms']:.2f}"),
        ("P-1 prime Rust", f"{wl1['prime']['rust']['internal_compute_median_ms']:.2f}"),
        ("P-1 json Node", f"{wl1['json']['node']['internal_compute_median_ms']:.2f}"),
        ("P-1 map Node", f"{wl1['map']['node']['internal_compute_median_ms']:.2f}"),
        ("P-2 lex floor", f"{tg2['lex']['tier_a_floor_mb_s']:.3f}"),
        ("P-2 parse floor", f"{tg2['parse']['tier_a_floor_programs_s']:.1f}"),
        ("P-2 check floor", f"{tg2['check']['tier_a_floor_programs_s']:.1f}"),
        ("P-2 self_compile floor", f"{tg2['self_compile']['tier_a_floor_mb_s']:.4f}"),
        ("P-2 corpus_build max", f"{tg2['corpus_build']['tier_a_max_batch_ms']:.1f}"),
        ("P-5 startup", "8.099"),
        ("P-6 prime", "5.76"),
        ("P-6 json", "148.82"),
        ("P-6 map", "28.00"),
        ("P-6 lex sh", "1387.53"),
        ("P-6 parse sh", "928.75"),
        ("P-6 check sh", "1081.87"),
        ("P-6 self_compile sh", "5932.15"),
        ("P-6 corpus_build sh", "673.84"),
    ]
    stdlib_docker_p = JSON_DIR / "stdlib-docker-latest.json"
    if stdlib_docker_p.is_file():
        sd = json.loads(stdlib_docker_p.read_text(encoding="utf-8"))
        sc = sd.get("suitability_scorecard") or {}
        if "total_score" in sc:
            pins.append(("Stdlib Suitability Score", f"{sc['total_score']:.1f}"))
        for rt in (sd.get("head_to_head_fullstack_benchmark") or {}).get("runtimes") or []:
            pins.append((f"Stdlib Docker {rt['runtime']}", f"{rt['median_rps']:,.1f}"))
    if LANGUAGES_SUITE_JSON.is_file():
        ls = json.loads(LANGUAGES_SUITE_JSON.read_text(encoding="utf-8"))
        for bkey in ("fibonacci", "loops", "levenshtein"):
            bentry = (ls.get("bench") or {}).get(bkey) or {}
            vm_work = (((bentry.get("langs") or {}).get("spid3r_vm") or {}).get("work") or {}).get("median")
            if vm_work is not None:
                lbl = f"{vm_work:.2f}" if vm_work < 10 else f"{vm_work:.1f}"
                pins.append((f"Languages {bkey} spid3r_vm", lbl))
    for name, val in pins:
        if val not in bench_txt:
            print(f"SYNC FAIL: {name} ({val}) missing in docs/html/benchmark.html", file=sys.stderr)
            return 1
    print(f"BENCH DOC SYNC PASS: {len(pins)} figures verified across benchmark.html and benchmarks/json/*.json")
    return 0


def main():
    argv = sys.argv[1:]
    if "--mode" in argv:
        i = argv.index("--mode")
        if i + 1 < len(argv) and argv[i + 1] == "compute":
            rest = argv[:i] + argv[i + 2:]
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import phase0_bench

            sys.exit(phase0_bench.main(rest))
        if i + 1 < len(argv) and argv[i + 1] == "kernels":
            rest = argv[:i] + argv[i + 2:]
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import kernel_bench

            sys.exit(kernel_bench.main(rest))
        if i + 1 >= len(argv):
            sys.exit("--mode needs a value: report | compute | kernels")
        if argv[i + 1] != "report":
            sys.exit(f"unknown --mode value: {argv[i + 1]} (expected report | compute | kernels)")
        argv = argv[:i] + argv[i + 2:]

    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=["report", "compute", "kernels"], default="report")
    ap.add_argument("--measure", action="store_true")
    ap.add_argument("--render", action="store_true")
    ap.add_argument("--quick", action="store_true", help="Fast smoke parameters (lev20, reduced rounds)")
    ap.add_argument("--all", action="store_true", help="Also refresh Phase 0 selfhost-latest.json and compute-latest.json")
    ap.add_argument("--pin-core", type=int, default=None, help="Pin CPU core affinity for reproducible runs")
    ap.add_argument("--check-gates", action="store_true", help="Exit 1 if languages-suite AOT-vs-VM/regression gates fail")
    ap.add_argument("--skip-languages", action="store_true", help="Skip interleaved Cross-Language suite measurement")
    ap.add_argument("--check-startup-floor", action="store_true")
    ap.add_argument("--verify-sync", action="store_true")
    ap.add_argument("--runs", type=int, default=5, help="spid3r runs (best of N)")
    ap.add_argument("--other-runs", type=int, default=5, help="rust/node/php/python runs (best of N)")
    args = ap.parse_args(argv)

    if args.verify_sync:
        sys.exit(verify_doc_sync())

    do_measure = args.measure or not args.render
    do_render = args.render or not args.measure

    JSON_DIR.mkdir(parents=True, exist_ok=True)

    if do_measure:
        affinity = rss_measure.pin_process_affinity(args.pin_core)
        print("measuring (spid3r aot, selfhost aot, spid3r vm, spid3r tree, rust, node, php, python)...")
        runs_sp = min(3, args.runs) if args.quick else args.runs
        runs_oth = min(3, args.other_runs) if args.quick else args.other_runs
        data = measure(runs_spid3r=runs_sp, runs_other=runs_oth, affinity=affinity)
        OUT_JSON.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
        print(f"wrote {OUT_JSON.relative_to(ROOT)}")
        print("measuring Tier-1 ORC v2 LLJIT suite (--jit=off vs --jit=auto vs --jit=eager vs AOT)...")
        jit_data = measure_jit(str(bin_path()), runs=runs_sp, affinity=affinity)
        JIT_SUITE_JSON.write_text(json.dumps(jit_data, indent=2) + "\n", encoding="utf-8", newline="\n")
        print(f"wrote {JIT_SUITE_JSON.relative_to(ROOT)}")
        if not args.skip_languages:
            import languages_bench  # noqa: E402

            print("measuring interleaved Cross-Language Languages suite (spid3r, selfhost, rust, node, php, python)...")
            languages_data = languages_bench.measure_languages(
                quick=args.quick,
                full_lev=not args.quick,
                verbose=True,
                pin_core=args.pin_core,
                enable_php_jit=True,
            )
            LANGUAGES_SUITE_JSON.write_text(json.dumps(languages_data, indent=2) + "\n", encoding="utf-8", newline="\n")
            print(f"wrote {LANGUAGES_SUITE_JSON.relative_to(ROOT)}")
        else:
            languages_data = json.loads(LANGUAGES_SUITE_JSON.read_text(encoding="utf-8")) if LANGUAGES_SUITE_JSON.is_file() else None
        if args.all:
            p0_py = Path(__file__).resolve().parent / "phase0_bench.py"
            sh_cmd = [sys.executable, str(p0_py), "--selfhost-bench", "--advisory", "--out", str(LATEST_SELFHOST_JSON)]
            cmp_cmd = [sys.executable, str(p0_py), "--measure", "--advisory", "--out", str(LATEST_COMPUTE_JSON)]
            if args.pin_core is not None:
                sh_cmd.extend(["--pin-core", str(args.pin_core)])
                cmp_cmd.extend(["--pin-core", str(args.pin_core)])
            if args.quick:
                sh_cmd.append("--quick")
                cmp_cmd.append("--quick")
            print("refreshing selfhost-latest.json (Stage-0 vs Stage-1 throughput)...")
            sh_rc = subprocess.run(sh_cmd, cwd=ROOT).returncode
            if sh_rc != 0:
                print(f"WARN: phase0_bench --selfhost-bench exited {sh_rc}", file=sys.stderr)
            print("refreshing compute-latest.json (Phase 0 compute suite)...")
            cmp_rc = subprocess.run(cmp_cmd, cwd=ROOT).returncode
            if cmp_rc != 0:
                print(f"WARN: phase0_bench --measure exited {cmp_rc}", file=sys.stderr)
    else:
        data = json.loads(OUT_JSON.read_text(encoding="utf-8"))
        jit_data = json.loads(JIT_SUITE_JSON.read_text(encoding="utf-8")) if JIT_SUITE_JSON.is_file() else None
        languages_data = json.loads(LANGUAGES_SUITE_JSON.read_text(encoding="utf-8")) if LANGUAGES_SUITE_JSON.is_file() else None

    if do_measure or not do_render:
        print_ratios(data)

    if args.check_startup_floor:
        sp_startup = (data.get("startup") or {}).get("spid3r")
        if sp_startup is None or sp_startup > STARTUP_FLOOR_MS:
            sys.exit(
                f"FAIL: spid3r startup {sp_startup} ms exceeds Tier-A floor {STARTUP_FLOOR_MS} ms"
            )
        print(f"STARTUP FLOOR PASS: {sp_startup:.3f} ms <= {STARTUP_FLOOR_MS:.1f} ms")

    if do_render:
        from bench_report_render import render

        ref_p1 = json.loads(REF_P1_JSON.read_text(encoding="utf-8")) if REF_P1_JSON.is_file() else None
        latest_compute = (
            json.loads(LATEST_COMPUTE_JSON.read_text(encoding="utf-8"))
            if LATEST_COMPUTE_JSON.is_file()
            else None
        )
        ref_p2 = json.loads(REF_P2_JSON.read_text(encoding="utf-8")) if REF_P2_JSON.is_file() else None
        latest_selfhost = (
            json.loads(LATEST_SELFHOST_JSON.read_text(encoding="utf-8"))
            if LATEST_SELFHOST_JSON.is_file()
            else None
        )
        budgets = json.loads(BUDGETS_JSON.read_text(encoding="utf-8")) if BUDGETS_JSON.is_file() else None
        rendered = render(
            data,
            BENCH_NAMES,
            BENCH_DESC,
            ITERS,
            FLOORS,
            ref_p1=ref_p1,
            ref_p2=ref_p2,
            latest_compute=latest_compute,
            latest_selfhost=latest_selfhost,
            budgets=budgets,
            jit_suite=jit_data,
            languages_suite=languages_data,
        )
        OUT_HTML.write_text(rendered, encoding="utf-8", newline="\n")
        print(f"wrote {OUT_HTML.relative_to(ROOT)} ({len(rendered):,} bytes)")

    if args.check_gates and languages_data:
        gates = languages_data.get("gates") or {}
        if gates.get("status") != "PASS":
            for msg in gates.get("failures") or []:
                print(f"GATE FAIL: {msg}", file=sys.stderr)
            sys.exit(1)


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    main()
