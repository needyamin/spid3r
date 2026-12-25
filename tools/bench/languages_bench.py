#!/usr/bin/env python3
"""Controlled interleaved multi-language benchmark harness for Spid3r.

Inspired by the external `languages` benchmark protocol:
  - Builds release AOT binaries (Stage-0 YamLLVM, Stage-1 Self-Host `spid3r-self`, Rust) outside timing.
  - Runs 1 discarded warmup round, then N rounds with all runtimes interleaved per round
    to spread thermal and OS scheduling drift evenly across peers.
  - Captures BOTH external process wall time (`wall_ms`) + exact Peak RSS AND in-process
    kernel work time (`WORK_NS=` -> `work_ms`), deriving per-run startup (`wall_ms - work_ms`).
  - Verifies cross-language `RESULT=` agreement before accepting any timing sample.
  - Writes `benchmarks/json/languages-suite.json`.

Usage:
    python tools/bench/languages_bench.py [--quick] [--full-lev] [--out benchmarks/json/languages-suite.json]
"""

from __future__ import annotations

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
DATA_DIR = BENCH / "data"
LANG_SPID3R = BENCH / "spid3r" / "languages"
OUT_JSON = JSON_DIR / "languages-suite.json"

RUNTIME_ORDER = [
    "spid3r_aot",
    "selfhost_aot",
    "spid3r_vm",
    "spid3r_vm_off",
    "spid3r_tree",
    "rust",
    "nodejs",
    "php",
    "python",
]

RUNTIME_LABELS = {
    "spid3r_aot": "Spid3r AOT",
    "selfhost_aot": "Self-Host AOT",
    "spid3r_vm": "Spid3r VM (JIT)",
    "spid3r_vm_off": "Spid3r VM (Tier-0)",
    "spid3r_tree": "Spid3r Tree",
    "rust": "Rust (-O3)",
    "nodejs": "Node.js (V8)",
    "php": "PHP 8",
    "python": "Python 3",
}


def find_spid3r_bin() -> Path:
    for name in ("spid3r.exe", "spid3r"):
        p = ROOT / "target" / "release" / name
        if p.is_file():
            return p
    sys.exit("target/release/spid3r not found - run `cargo build --release --features native` first")


def ensure_selfhost_bin(spid3r_bin: Path, rebuild: bool = False) -> Path | None:
    exe_name = "spid3r-self.exe" if os.name == "nt" else "spid3r-self"
    out = ROOT / "target" / "release" / exe_name
    stale = False
    if out.is_file() and spid3r_bin.is_file():
        try:
            stale = out.stat().st_mtime < spid3r_bin.stat().st_mtime
        except OSError:
            stale = False
    if out.is_file() and not rebuild and not stale:
        return out
    sh_src = ROOT / "selfhost" / "main.matrix"
    if not sh_src.is_file():
        return None
    p = subprocess.run(
        [str(spid3r_bin), "build", "--release", str(sh_src), "-o", str(out)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if p.returncode == 0 and out.is_file():
        return out
    return None


def ensure_rust_bench_bin() -> Path | None:
    manifest = BENCH / "rust" / "Cargo.toml"
    if not manifest.is_file() or not shutil.which("cargo"):
        return None
    exe_name = "spid3r-bench-rust.exe" if os.name == "nt" else "spid3r-bench-rust"
    out = ROOT / "target" / "release" / exe_name
    p = subprocess.run(
        ["cargo", "build", "--release", "--manifest-path", str(manifest), "--target-dir", str(ROOT / "target")],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if p.returncode == 0 and out.is_file():
        return out
    return None


def _summarize(xs: list[float]) -> dict:
    s = sorted(xs)
    n = len(s)
    med = statistics.median(s)
    mad = statistics.median([abs(v - med) for v in s]) if n > 0 else 0.0
    return {
        "mean": round(statistics.fmean(s), 4),
        "median": round(med, 4),
        "min": round(s[0], 4),
        "max": round(s[-1], 4),
        "mad": round(mad, 4),
        "stddev": round(statistics.stdev(s), 4) if n > 1 else 0.0,
        "runs": n,
    }


def _parse_output(stdout: str, cmd: list[str]) -> tuple[str | None, float]:
    result = None
    work_ns = None
    for line in stdout.splitlines():
        if line.startswith("RESULT="):
            result = line.split("=", 1)[1].strip()
        elif line.startswith("WORK_NS="):
            work_ns = int(line.split("=", 1)[1].strip())
    if work_ns is None:
        raise RuntimeError(f"missing WORK_NS= in stdout for {cmd}:\n{stdout[:400]}")
    return result, work_ns / 1e6


def _run_once(cmd: list[str], timeout: float = 240.0) -> tuple[float, float, str | None, float | None]:
    res = rss_measure.run_subprocess_measured(cmd, cwd=ROOT, timeout=timeout)
    if res["rc"] != 0:
        raise RuntimeError(f"failed rc={res['rc']}: {cmd}\n{res['stderr'][:400]}")
    result, work_ms = _parse_output(res["stdout"], cmd)
    return res["wall_ms"], work_ms, result, res.get("peak_rss_mib")


def _cpu_name() -> str:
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
    return platform.processor() or "unknown CPU"


def _git_sha() -> str:
    try:
        p = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True)
        return p.stdout.strip() if p.returncode == 0 else "unknown"
    except OSError:
        return "unknown"


def _tool_version(cmd: list[str]) -> str | None:
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=10)
        if p.returncode != 0:
            return None
        lines = [l.strip() for l in p.stdout.splitlines() if l.strip()]
        return lines[0] if lines else None
    except OSError:
        return None


def evaluate_gates(
    data: dict,
    baseline: dict | None = None,
    max_aot_vs_vm: float = 1.10,
    max_regression_pct: float = 5.0,
) -> dict:
    """Evaluate AOT-vs-VM anomaly gate and optional regression gate vs baseline."""
    bench = data.get("bench") or {}
    aot_vs_vm: dict[str, dict] = {}
    regressions: dict[str, dict] = {}
    failures: list[str] = []

    for key, entry in bench.items():
        if key == "hello-world":
            continue
        langs = entry.get("langs") or {}
        metric = entry.get("primary_metric") or "work"
        aot_med = ((langs.get("spid3r_aot") or {}).get(metric) or {}).get("median")
        vm_med = ((langs.get("spid3r_vm") or {}).get(metric) or {}).get("median")
        if aot_med is not None and vm_med is not None and vm_med > 0:
            ratio = aot_med / vm_med
            ok = ratio <= max_aot_vs_vm
            aot_vs_vm[key] = {
                "aot_ms": round(aot_med, 4),
                "vm_ms": round(vm_med, 4),
                "ratio": round(ratio, 4),
                "pass": ok,
            }
            if not ok:
                failures.append(
                    f"AOT anomaly on {key}: AOT {aot_med:.2f}ms vs VM {vm_med:.2f}ms "
                    f"({ratio:.2f}x > {max_aot_vs_vm:.2f}x limit)"
                )

    if baseline:
        base_bench = baseline.get("bench") or {}
        for key, entry in bench.items():
            if key not in base_bench:
                continue
            metric = entry.get("primary_metric") or "work"
            cur_langs = entry.get("langs") or {}
            base_langs = base_bench[key].get("langs") or {}
            for rt in ("spid3r_aot", "spid3r_vm", "selfhost_aot"):
                cur_m = ((cur_langs.get(rt) or {}).get(metric) or {}).get("median")
                base_m = ((base_langs.get(rt) or {}).get(metric) or {}).get("median")
                if cur_m is None or base_m is None or base_m <= 0:
                    continue
                delta_pct = ((cur_m - base_m) / base_m) * 100.0
                ok = delta_pct <= max_regression_pct
                regressions[f"{key}:{rt}"] = {
                    "current_ms": round(cur_m, 4),
                    "baseline_ms": round(base_m, 4),
                    "delta_pct": round(delta_pct, 2),
                    "pass": ok,
                }
                if not ok:
                    failures.append(
                        f"regression on {key}/{rt}: {cur_m:.2f}ms vs baseline {base_m:.2f}ms "
                        f"({delta_pct:+.2f}% > +{max_regression_pct:.1f}% limit)"
                    )

    return {
        "aot_vs_vm_limit": max_aot_vs_vm,
        "aot_vs_vm": aot_vs_vm,
        "regression_limit_pct": max_regression_pct,
        "regressions": regressions,
        "baseline_git_sha": (baseline.get("meta") or {}).get("git_sha") if baseline else None,
        "status": "PASS" if not failures else "FAIL",
        "failures": failures,
    }


def measure_languages(
    quick: bool = False,
    full_lev: bool = True,
    verbose: bool = True,
    pin_core: int | None = None,
    enable_php_jit: bool = True,
    rebuild_selfhost: bool = False,
    baseline: dict | None = None,
    max_aot_vs_vm: float = 1.10,
    max_regression_pct: float = 5.0,
) -> dict:
    affinity = rss_measure.pin_process_affinity(pin_core)
    spid3r_bin = find_spid3r_bin()
    selfhost_bin = ensure_selfhost_bin(spid3r_bin, rebuild=rebuild_selfhost)
    rust_bin = ensure_rust_bench_bin()
    has_node = bool(shutil.which("node"))
    php_prefix, php_info = rss_measure.resolve_php_cli(enable_jit=enable_php_jit)
    has_php = bool(php_prefix)
    has_python = bool(shutil.which("python") or sys.executable)

    lev_file = DATA_DIR / ("lev20.txt" if quick or not full_lev else "input.txt")
    lev_words = 20 if lev_file.name == "lev20.txt" else 88
    lev_pairs = 190 if lev_file.name == "lev20.txt" else 3828
    lev_expected = "7877" if lev_file.name == "lev20.txt" else "1454164"

    # Benchmark specs: (key, label, workload_desc, primary_metric, args, expected_result, runs)
    if quick:
        specs = [
            ("hello-world", "Hello World", "1 print (wall clock)", "wall", [], "hello", 5),
            ("fibonacci", "Naive Fibonacci", "fib(32)", "work", ["32"], "2178309", 3),
            ("loops", "100M Loop Iterations", "10k x 10k, u=40, r=7919", "work", ["40"], "202919", 2),
            ("levenshtein", f"Levenshtein ({lev_words}w)", f"{lev_words} words, {lev_pairs} pairs", "work", [str(lev_file)], lev_expected, 3),
        ]
    else:
        specs = [
            ("hello-world", "Hello World", "1 print (wall clock)", "wall", [], "hello", 9),
            ("fibonacci", "Naive Fibonacci", "fib(32)", "work", ["32"], "2178309", 5),
            ("loops", "100M Loop Iterations", "10k x 10k, u=40, r=7919", "work", ["40"], "202919", 3),
            ("levenshtein", f"Levenshtein ({lev_words}w)", f"{lev_words} words, {lev_pairs:,} pairs", "work", [str(lev_file)], lev_expected, 1),
        ]

    sp_ver_raw = subprocess.run([str(spid3r_bin), "--version"], capture_output=True, text=True, encoding="utf-8", errors="replace").stdout
    sp_ver_m = re.search(r"Version\s+(\S+)", sp_ver_raw)
    sp_ver = sp_ver_m.group(1) if sp_ver_m else "1.7.4"

    meta = {
        "generated": datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "git_sha": _git_sha(),
        "os": platform.platform(),
        "cpu": _cpu_name(),
        "cores": os.cpu_count(),
        "affinity": affinity,
        "protocol": (
            "1 discarded warmup round + interleaved rounds across all runtimes "
            "(external wall clock + Peak RSS + in-process WORK_NS high-res timer)"
        ),
        "lev_input": str(lev_file.relative_to(ROOT)).replace("\\", "/"),
        "versions": {
            "spid3r": f"spid3r {sp_ver}",
            "selfhost": f"spid3r-self {sp_ver}" if selfhost_bin else None,
            "rust": _tool_version(["rustc", "--version"]),
            "nodejs": _tool_version(["node", "-v"]),
            "php": f"PHP {php_info['version']}" if php_info.get("version") else _tool_version(["php", "-r", "echo 'PHP ' . PHP_VERSION;"]),
            "python": f"Python {platform.python_version()}",
        },
        "runtime_flags": {
            "spid3r_aot": "build --release",
            "selfhost_aot": "spid3r-self build --release",
            "spid3r_vm": "run --engine vm --jit=auto",
            "spid3r_vm_off": "run --engine vm --jit=off",
            "spid3r_tree": "run --engine tree",
            "rust": "cargo build --release (-O3)",
            "nodejs": "node (default V8)",
            "php": php_info if has_php else {"available": False},
            "python": f"{Path(sys.executable).name} (default)",
        },
    }

    exe_suf = ".exe" if os.name == "nt" else ""
    bench_out: dict = {}

    with tempfile.TemporaryDirectory(prefix="spid3r_lang_bench_") as td:
        tmp = Path(td)
        aot_exes: dict[str, Path] = {}
        sh_exes: dict[str, Path] = {}
        for key, *_ in specs:
            src = LANG_SPID3R / f"{key}.matrix"
            aot_p = tmp / f"{key}_aot{exe_suf}"
            b0 = subprocess.run([str(spid3r_bin), "build", "--release", str(src), "-o", str(aot_p)],
                                cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace")
            if b0.returncode == 0 and aot_p.is_file():
                aot_exes[key] = aot_p
            if selfhost_bin:
                sh_p = tmp / f"{key}_sh{exe_suf}"
                b1 = subprocess.run([str(selfhost_bin), "build", "--release", str(src), "-o", str(sh_p)],
                                    cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace")
                if b1.returncode != 0 or not sh_p.is_file():
                    b1 = subprocess.run([str(selfhost_bin), "build", str(src), "-o", str(sh_p)],
                                        cwd=ROOT, capture_output=True, text=True, encoding="utf-8", errors="replace")
                if b1.returncode == 0 and sh_p.is_file():
                    sh_exes[key] = sh_p

        for key, label, desc, metric, args, expected, runs in specs:
            src = LANG_SPID3R / f"{key}.matrix"
            cmds: dict[str, list[str]] = {}
            if key in aot_exes:
                cmds["spid3r_aot"] = [str(aot_exes[key])] + args
            if key in sh_exes:
                cmds["selfhost_aot"] = [str(sh_exes[key])] + args
            cmds["spid3r_vm"] = [str(spid3r_bin), "run", "--engine", "vm", "--jit=auto", str(src)] + (["--"] + args if args else [])
            cmds["spid3r_vm_off"] = [str(spid3r_bin), "run", "--engine", "vm", "--jit=off", str(src)] + (["--"] + args if args else [])
            # Tree walker on 100M loops or 88-word levenshtein takes several minutes; include it where practical
            if key in ("hello-world", "fibonacci") or (key == "levenshtein" and lev_words <= 20):
                cmds["spid3r_tree"] = [str(spid3r_bin), "run", "--engine", "tree", str(src)] + (["--"] + args if args else [])
            if rust_bin:
                cmds["rust"] = [str(rust_bin), key] + args
            if has_node:
                cmds["nodejs"] = ["node", str(BENCH / "nodejs" / "languages.js"), key] + args
            if has_php:
                cmds["php"] = php_prefix + [str(BENCH / "php" / "languages.php"), key] + args
            if has_python:
                cmds["python"] = [sys.executable, str(BENCH / "python" / "languages.py"), key] + args

            active = [rt for rt in RUNTIME_ORDER if rt in cmds]
            if verbose:
                print(f"[languages] {key} ({desc}, runs={runs}) across {len(active)} runtimes...", flush=True)

            # Warmup round (discarded from stats; also verifies checksum early)
            failed_rts: dict[str, str] = {}
            for rt in active:
                try:
                    w_ms, wk_ms, res, _ = _run_once(cmds[rt])
                    if expected is not None and res != expected:
                        raise RuntimeError(f"checksum mismatch for {rt} on {key}: got {res!r}, expected {expected!r}")
                except Exception as exc:
                    failed_rts[rt] = str(exc)
                    if verbose:
                        print(f"  warmup {rt}: SKIP ({exc})", flush=True)

            wall_samples: dict[str, list[float]] = {rt: [] for rt in active if rt not in failed_rts}
            work_samples: dict[str, list[float]] = {rt: [] for rt in active if rt not in failed_rts}
            rss_samples: dict[str, list[float]] = {rt: [] for rt in active if rt not in failed_rts}
            runnable = [rt for rt in active if rt not in failed_rts]

            for r in range(runs):
                for rt in list(runnable):
                    try:
                        w_ms, wk_ms, res, rss_mib = _run_once(cmds[rt])
                        if expected is not None and res != expected:
                            raise RuntimeError(f"checksum mismatch on run {r+1} for {rt}: {res!r} != {expected!r}")
                        wall_samples[rt].append(w_ms)
                        work_samples[rt].append(wk_ms)
                        if rss_mib is not None:
                            rss_samples[rt].append(rss_mib)
                        if verbose:
                            print(f"  r{r+1}/{runs} {rt:<14} wall={w_ms:9.2f}ms work={wk_ms:9.2f}ms", flush=True)
                    except Exception as exc:
                        failed_rts[rt] = str(exc)
                        runnable.remove(rt)
                        if verbose:
                            print(f"  r{r+1}/{runs} {rt:<14} ERR: {exc}", flush=True)

            # Normalize primary baseline: spid3r_vm for relative ratios (or spid3r_aot if missing)
            langs_entry: dict[str, dict] = {}
            for rt in active:
                if rt in failed_rts or not wall_samples.get(rt):
                    langs_entry[rt] = {"label": RUNTIME_LABELS[rt], "error": failed_rts.get(rt, "skipped")}
                    continue
                ws = _summarize(wall_samples[rt])
                wks = _summarize(work_samples[rt])
                startup_ms = round(max(0.0, ws["median"] - wks["median"]), 4)
                rss_med = round(statistics.median(rss_samples[rt]), 3) if rss_samples.get(rt) else None
                langs_entry[rt] = {
                    "label": RUNTIME_LABELS[rt],
                    "wall": ws,
                    "work": wks,
                    "startup_ms": startup_ms,
                    "peak_rss_mib": rss_med,
                    "result": expected,
                }

            bench_out[key] = {
                "label": label,
                "workload": desc,
                "primary_metric": metric,
                "expected_result": expected,
                "langs": langs_entry,
            }

        # Aggregate startup latency (median across non-hello workloads where startup = wall - work)
        startup_summary: dict[str, float] = {}
        startup_workloads = [k for k in ("fibonacci", "loops", "levenshtein") if k in bench_out]
        for rt in RUNTIME_ORDER:
            vals = [
                bench_out[k]["langs"][rt]["startup_ms"]
                for k in startup_workloads
                if rt in bench_out[k]["langs"] and "startup_ms" in bench_out[k]["langs"][rt]
            ]
            if vals:
                startup_summary[rt] = round(statistics.median(vals), 3)

        # Diagnostic levs (variant 0 vs 1 vs 2 vs 3 on lev20) to quantify char-code & min3 impact on current binary
        lev_diag = {}
        diag_src = LANG_SPID3R / "lev_variants.matrix"
        diag_in = DATA_DIR / "lev20.txt"
        if diag_src.is_file() and diag_in.is_file():
            for v, name in ((0, "baseline"), (1, "inline_min"), (2, "char_codes"), (3, "char_codes_inline")):
                try:
                    w_ms, wk_ms, res, _ = _run_once(
                        [str(spid3r_bin), "run", "--engine", "vm", "--jit=auto", str(diag_src), "--", str(diag_in), str(v)]
                    )
                    lev_diag[name] = {"work_ms": round(wk_ms, 3), "wall_ms": round(w_ms, 3), "result": res}
                except Exception:
                    pass

    out = {
        "schema": "spid3r.languages.bench/1",
        "meta": meta,
        "runtime_order": RUNTIME_ORDER,
        "runtime_labels": RUNTIME_LABELS,
        "bench": bench_out,
        "startup_summary_ms": startup_summary,
        "lev_variants_lev20": lev_diag,
    }
    out["gates"] = evaluate_gates(
        out,
        baseline=baseline,
        max_aot_vs_vm=max_aot_vs_vm,
        max_regression_pct=max_regression_pct,
    )
    return out


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--quick", action="store_true", help="Run fast CI/smoke parameters (lev20, reduced rounds)")
    ap.add_argument("--lev20", action="store_true", help="Use lev20.txt instead of 88-word input.txt for levenshtein")
    ap.add_argument("--pin-core", type=int, default=None, help="Pin CPU core affinity for reproducible runs")
    ap.add_argument("--no-php-jit", action="store_true", help="Disable PHP OPcache+JIT (not recommended for fair comparison)")
    ap.add_argument("--rebuild-selfhost", action="store_true", help="Force rebuild of target/release/spid3r-self")
    ap.add_argument("--baseline", default=None, help="Prior languages-suite.json to check regressions against")
    ap.add_argument("--max-regression-pct", type=float, default=5.0, help="Fail gate if median regresses more than N%%")
    ap.add_argument("--max-aot-vs-vm", type=float, default=1.10, help="Fail gate if AOT median exceeds N * VM median")
    ap.add_argument("--check-gates", action="store_true", help="Exit 1 if AOT-vs-VM or regression gates fail")
    ap.add_argument("--in", dest="in_json", default=None, help="Evaluate gates on an existing JSON file without re-measuring")
    ap.add_argument("--out", default=str(OUT_JSON), help="Output JSON path")
    ap.add_argument("--quiet", action="store_true")
    args = ap.parse_args(argv)

    baseline = None
    if args.baseline:
        bp = Path(args.baseline)
        if not bp.is_absolute():
            bp = ROOT / bp
        baseline = json.loads(bp.read_text(encoding="utf-8"))

    if args.in_json:
        in_p = Path(args.in_json)
        if not in_p.is_absolute():
            in_p = ROOT / in_p
        data = json.loads(in_p.read_text(encoding="utf-8"))
        data["gates"] = evaluate_gates(
            data,
            baseline=baseline,
            max_aot_vs_vm=args.max_aot_vs_vm,
            max_regression_pct=args.max_regression_pct,
        )
    else:
        data = measure_languages(
            quick=args.quick,
            full_lev=not args.lev20,
            verbose=not args.quiet,
            pin_core=args.pin_core,
            enable_php_jit=not args.no_php_jit,
            rebuild_selfhost=args.rebuild_selfhost,
            baseline=baseline,
            max_aot_vs_vm=args.max_aot_vs_vm,
            max_regression_pct=args.max_regression_pct,
        )
        out_p = Path(args.out)
        if not out_p.is_absolute():
            out_p = ROOT / out_p
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
        if not args.quiet:
            print(f"wrote {out_p.relative_to(ROOT) if out_p.is_relative_to(ROOT) else out_p}")

    gates = data.get("gates") or {}
    if not args.quiet:
        print(f"LANGUAGES GATES: {gates.get('status', 'UNKNOWN')} (AOT<= {gates.get('aot_vs_vm_limit')}x VM, reg<= {gates.get('regression_limit_pct')}%)")
        for msg in gates.get("failures") or []:
            print(f"  FAIL: {msg}")
    if args.check_gates and gates.get("status") != "PASS":
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
