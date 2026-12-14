#!/usr/bin/env python3
"""Internal regression kernel harness for Spid3r (CPU + Peak RSS across 5 modes).

    python tools/bench/kernel_bench.py --verify --bin target/release/spid3r.exe
    python tools/bench/kernel_bench.py --measure --bin target/release/spid3r.exe --pin-core 4
    python tools/bench/kernel_bench.py --measure --quick --bin target/release/spid3r.exe

Cleanly separates all 5 execution modes:
  - tree     : spid3r run --engine tree
  - vm_off   : spid3r run --engine vm --jit=off
  - vm_auto  : spid3r run --engine vm --jit=auto
  - vm_eager : spid3r run --engine vm --jit=eager
  - aot      : spid3r build --release (compiled once outside timing)

Stdlib only. Fixed argv lists, no shell, no interpolation.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
try:
    import phase0_bench as p0  # noqa: E402
    import rss_measure  # noqa: E402
except ImportError as exc:
    sys.exit(f"KERNEL_BENCH: FAIL-CLOSED - missing helper module: {exc}")

ROOT = Path(__file__).resolve().parents[2]
KERNELS_DIR = ROOT / "benchmarks" / "spid3r" / "kernels"
CAL_SRC = ROOT / "benchmarks" / "spid3r" / "compute" / "phase0_calibration.matrix"
DEFAULT_OUT = ROOT / "benchmarks" / "json" / "kernel-baseline.json"

KERNEL_ORDER = ["matmul", "loops_unhoisted", "levenshtein", "quicksort"]
MODES = ["tree", "vm_off", "vm_auto", "vm_eager", "aot"]

# Verified deterministic checksums for benchmarks/spid3r/kernels/*.matrix
KERNEL_PINS = {
    "matmul": "1668396",
    "loops_unhoisted": "56469",
    "levenshtein": "3680",
    "quicksort": "24992779124",
}


def _mode_cmd(binp: Path, mode: str, src: Path, aot_exe: Path | None = None) -> list[str]:
    if mode == "tree":
        return [str(binp), "run", "--engine", "tree", str(src)]
    if mode == "vm_off":
        return [str(binp), "run", "--engine", "vm", "--jit=off", str(src)]
    if mode == "vm_auto":
        return [str(binp), "run", "--engine", "vm", "--jit=auto", str(src)]
    if mode == "vm_eager":
        return [str(binp), "run", "--engine", "vm", "--jit=eager", str(src)]
    if mode == "aot":
        if aot_exe is None:
            raise ValueError("aot_exe required for aot mode")
        return [str(aot_exe)]
    raise ValueError(f"unknown mode: {mode}")


def _cal_cmd(binp: Path, mode: str, cal_src: Path, aot_cal_exe: Path | None = None) -> list[str]:
    if mode == "tree":
        return [str(binp), "run", "--engine", "tree", str(cal_src)]
    if mode in ("vm_off", "vm_auto", "vm_eager"):
        # Calibrate pure Tier-0 VM process startup so LLVM DLL load / JIT compile
        # overhead remains attributed to the workload rather than subtracted out.
        return [str(binp), "run", "--engine", "vm", "--jit=off", str(cal_src)]
    if mode == "aot":
        if aot_cal_exe is None:
            raise ValueError("aot_cal_exe required for aot calibration")
        return [str(aot_cal_exe)]
    raise ValueError(f"unknown mode: {mode}")


def _build_aot(binp: Path, src: Path, out_exe: Path, timeout: float) -> None:
    p = subprocess.run(
        [str(binp), "build", "--release", str(src), "-o", str(out_exe)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    if p.returncode != 0 or not out_exe.is_file():
        raise p0.GateError(f"AOT build failed for {src.name}: {(p.stderr or p.stdout).strip()[:240]}")


def _check_single_output(stdout: str, rc: int, expected: str, label: str) -> str:
    if rc != 0:
        raise p0.GateError(f"{label}: exited with non-zero code {rc}")
    got = stdout.strip()
    if got != expected:
        raise p0.GateError(f"{label}: checksum mismatch got {got!r}, expected {expected!r}")
    return got


def verify_all(binp: Path, kernels: list[str], modes: list[str], timeout: float, verbose: bool = True) -> dict:
    """Checksum-first verification across every kernel and mode."""
    errors: list[str] = []
    verified: dict[str, dict] = {}
    exe_suf = ".exe" if platform.system() == "Windows" else ""
    with tempfile.TemporaryDirectory(prefix="spid3r_kverify_") as td:
        tmp = Path(td)
        for k in kernels:
            src = KERNELS_DIR / f"{k}.matrix"
            if not src.is_file():
                errors.append(f"missing kernel source: {src}")
                continue
            expected = KERNEL_PINS.get(k)
            if not expected or expected.startswith("__PENDING"):
                errors.append(f"missing pinned checksum for kernel {k!r}")
                continue
            aot_exe = None
            if "aot" in modes:
                aot_exe = tmp / f"{k}{exe_suf}"
                try:
                    _build_aot(binp, src, aot_exe, max(timeout, 300.0))
                except (p0.GateError, subprocess.TimeoutExpired) as exc:
                    errors.append(str(exc))
                    continue

            mode_outputs: dict[str, str] = {}
            for m in modes:
                cmd = _mode_cmd(binp, m, src, aot_exe=aot_exe)
                try:
                    res = rss_measure.run_subprocess_measured(cmd, cwd=ROOT, timeout=timeout)
                    _check_single_output(res["stdout"], res["rc"], expected, f"{k}/{m}")
                    mode_outputs[m] = expected
                    if verbose:
                        rss_str = f"{res['peak_rss_mib']:.2f} MiB" if res.get("peak_rss_mib") is not None else "n/a"
                        print(f"OK   {k:<16} {m:<9} checksum={expected}  wall={res['wall_ms']:7.2f} ms  rss={rss_str}")
                except (p0.GateError, subprocess.TimeoutExpired, OSError) as exc:
                    errors.append(f"{k}/{m}: {exc}")
            if len(mode_outputs) == len(modes):
                verified[k] = {"checksum": expected, "modes": mode_outputs}

    return {"errors": errors, "verified": verified}


def _measure_pass(
    cmd: list[str],
    cal_cmd: list[str],
    expected: str,
    warmup: int,
    repeats: int,
    timeout: float,
    label: str,
) -> dict:
    for _ in range(warmup):
        rss_measure.run_subprocess_measured(cal_cmd, cwd=ROOT, timeout=timeout)
        w = rss_measure.run_subprocess_measured(cmd, cwd=ROOT, timeout=timeout)
        _check_single_output(w["stdout"], w["rc"], expected, f"{label}/warmup")

    walls: list[float] = []
    cals: list[float] = []
    rss_bytes: list[int] = []
    rss_method: str | None = None
    for _ in range(repeats):
        c = rss_measure.run_subprocess_measured(cal_cmd, cwd=ROOT, timeout=timeout)
        if c["rc"] != 0:
            raise p0.GateError(f"{label}: calibration exited {c['rc']}")
        cals.append(c["wall_ms"])
        w = rss_measure.run_subprocess_measured(cmd, cwd=ROOT, timeout=timeout)
        _check_single_output(w["stdout"], w["rc"], expected, label)
        walls.append(w["wall_ms"])
        if w.get("peak_rss_bytes") is not None:
            rss_bytes.append(int(w["peak_rss_bytes"]))
        if rss_method is None and w.get("rss_method"):
            rss_method = w["rss_method"]

    cal_med = statistics.median(cals)
    cal_mad = p0.stats(cals)["mad"]
    compute = [max(0.01, x - cal_med) for x in walls]
    return {
        "wall_ms": walls,
        "wall": p0.stats(walls),
        "calibration_ms": cals,
        "startup_baseline_ms": round(cal_med, 4),
        "startup_mad_ms": round(cal_mad, 4),
        "compute_ms": compute,
        "compute": p0.stats(compute),
        "peak_rss_bytes": rss_bytes,
        "peak_rss_bytes_median": int(round(statistics.median(rss_bytes))) if rss_bytes else None,
        "peak_rss_mib_median": round(statistics.median(rss_bytes) / (1024.0 * 1024.0), 3) if rss_bytes else None,
        "peak_rss_mib_max": round(max(rss_bytes) / (1024.0 * 1024.0), 3) if rss_bytes else None,
        "rss_method": rss_method,
    }


def measure_kernels(args) -> dict:
    binp = p0.find_binary(args.bin)
    pin = p0.pin_core(args.pin_core)
    kernels = [k.strip() for k in args.kernels.split(",") if k.strip()]
    modes = [m.strip() for m in args.modes.split(",") if m.strip()]

    v_res = verify_all(binp, kernels, modes, args.timeout, verbose=False)
    if v_res["errors"]:
        raise p0.GateError(f"pre-measure checksum/parity verification failed: {v_res['errors']}")

    exe_suf = ".exe" if platform.system() == "Windows" else ""
    with tempfile.TemporaryDirectory(prefix="spid3r_kbench_") as td:
        tmp = Path(td)
        cal_src = tmp / "phase0_calibration.matrix"
        cal_src.write_text(CAL_SRC.read_text(encoding="utf-8"), encoding="utf-8")

        aot_cal_exe = None
        if "aot" in modes:
            aot_cal_exe = tmp / f"phase0_calibration{exe_suf}"
            _build_aot(binp, cal_src, aot_cal_exe, max(args.timeout, 300.0))

        aot_exes: dict[str, Path] = {}
        if "aot" in modes:
            for k in kernels:
                exe = tmp / f"{k}{exe_suf}"
                _build_aot(binp, KERNELS_DIR / f"{k}.matrix", exe, max(args.timeout, 300.0))
                aot_exes[k] = exe

        results: dict[str, dict] = {}
        worst_band = "PASS"
        for k in kernels:
            src = KERNELS_DIR / f"{k}.matrix"
            expected = KERNEL_PINS[k]
            results[k] = {}
            for m in modes:
                cmd = _mode_cmd(binp, m, src, aot_exe=aot_exes.get(k))
                cal_cmd = _cal_cmd(binp, m, cal_src, aot_cal_exe=aot_cal_exe)
                passes = []
                for pno in range(1, args.passes + 1):
                    passes.append(
                        _measure_pass(
                            cmd,
                            cal_cmd,
                            expected,
                            args.warmup,
                            args.repeats,
                            args.timeout,
                            f"{k}/{m}/pass{pno}",
                        )
                    )
                if len(passes) > 1:
                    rel, band = p0.agreement_band(
                        passes[0]["compute"]["median"],
                        passes[-1]["compute"]["median"],
                    )
                else:
                    rel, band = 0.0, "SINGLE_PASS"
                mad_ok = all(p["compute"]["mad_over_median"] <= p0.MAD_GATE for p in passes)
                startup_ok = all(p["startup_mad_ms"] <= p0.STARTUP_MAD_GATE_MS for p in passes)
                if band == "BLOCK" or not mad_ok or not startup_ok:
                    verdict = "BLOCK"
                    worst_band = "BLOCK"
                elif band == "INVALID_RERUN":
                    verdict = "INVALID_RERUN"
                    if worst_band == "PASS":
                        worst_band = "INVALID_RERUN"
                else:
                    verdict = "PASS"

                p0_data = passes[0]
                rss_meds = [p["peak_rss_mib_median"] for p in passes if p["peak_rss_mib_median"] is not None]
                rss_maxs = [p["peak_rss_mib_max"] for p in passes if p["peak_rss_mib_max"] is not None]
                rss_b_meds = [p["peak_rss_bytes_median"] for p in passes if p["peak_rss_bytes_median"] is not None]
                results[k][m] = {
                    "checksum": expected,
                    "wall_median_ms": round(p0_data["wall"]["median"], 4),
                    "wall_mad_ms": round(p0_data["wall"]["mad"], 4),
                    "startup_baseline_ms": p0_data["startup_baseline_ms"],
                    "compute_median_ms": round(p0_data["compute"]["median"], 4),
                    "compute_mad_ms": round(p0_data["compute"]["mad"], 4),
                    "compute_p95_ms": round(p0_data["compute"]["p95"], 4),
                    "mad_over_median_pct": round(p0_data["compute"]["mad_over_median"] * 100.0, 4),
                    "median_agreement_pct": round(rel * 100.0, 4),
                    "mad_ok": mad_ok,
                    "startup_mad_ok": startup_ok,
                    "peak_rss_bytes_median": int(round(statistics.median(rss_b_meds))) if rss_b_meds else None,
                    "peak_rss_mib_median": round(statistics.median(rss_meds), 3) if rss_meds else None,
                    "peak_rss_mib_max": round(max(rss_maxs), 3) if rss_maxs else None,
                    "rss_method": p0_data["rss_method"],
                    "verdict": verdict,
                    "passes": passes,
                }

        return {
            "schema": "spid3r.kernels/1",
            "generated_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "commit_sha": p0.git_sha(),
            "protocol": {
                "warmup": args.warmup,
                "repeats": args.repeats,
                "passes": args.passes,
                "mad_gate": p0.MAD_GATE,
                "agreement_pass_band": p0.PASS_BAND,
                "startup_mad_gate_ms": p0.STARTUP_MAD_GATE_MS,
            },
            "host": p0.host_info(),
            "toolchain": p0.toolchain_info(binp),
            "fairness": {"cpu_pinning": pin},
            "checksums": {k: KERNEL_PINS[k] for k in kernels},
            "kernels": results,
            "verdict": {
                "status": "ADVISORY_ONLY" if not (pin["pinned"] and args.dedicated_pinned_host) else worst_band,
                "numeric_band": worst_band,
                "frozen": bool(pin["pinned"] and args.dedicated_pinned_host and worst_band == "PASS"),
            },
        }


def print_summary(data: dict) -> None:
    print()
    hdr = f"{'kernel':<17}" + "".join(f"{m + ' (ms/MiB)':>18}" for m in MODES)
    print(hdr)
    print("-" * len(hdr))
    for k, mdata in data["kernels"].items():
        row = f"{k:<17}"
        for m in MODES:
            entry = mdata.get(m)
            if not entry:
                row += f"{'-':>18}"
            else:
                ms = entry["compute_median_ms"]
                rss = entry.get("peak_rss_mib_median")
                rss_s = f"{rss:.1f}M" if rss is not None else "n/a"
                row += f"{f'{ms:.2f}/{rss_s}':>18}"
        print(row)


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--verify", action="store_true", help="verify 5-engine checksum parity and exit")
    ap.add_argument("--measure", action="store_true", help="measure 2-pass CPU + Peak RSS baselines (default)")
    ap.add_argument("--quick", action="store_true", help="warmup=1 repeats=3 passes=1")
    ap.add_argument("--bin", help="path to spid3r binary")
    ap.add_argument("--pin-core", type=int, help="best-effort CPU affinity core")
    ap.add_argument("--dedicated-pinned-host", action="store_true")
    ap.add_argument("--warmup", type=int, default=3)
    ap.add_argument("--repeats", type=int, default=9)
    ap.add_argument("--passes", type=int, default=2)
    ap.add_argument("--timeout", type=float, default=120.0)
    ap.add_argument("--kernels", default=",".join(KERNEL_ORDER))
    ap.add_argument("--modes", default=",".join(MODES))
    ap.add_argument("--out", default=str(DEFAULT_OUT))
    ap.add_argument("--quiet", action="store_true")
    args = ap.parse_args(argv)

    if args.quick:
        args.warmup, args.repeats, args.passes = 1, 3, 1

    if args.verify:
        try:
            binp = p0.find_binary(args.bin)
            kernels = [k.strip() for k in args.kernels.split(",") if k.strip()]
            modes = [m.strip() for m in args.modes.split(",") if m.strip()]
            res = verify_all(binp, kernels, modes, args.timeout, verbose=not args.quiet)
        except (RuntimeError, p0.GateError) as exc:
            print(f"KERNEL VERIFY: FAIL ({exc})")
            return 1
        for err in res["errors"]:
            print(f"FAIL {err}")
        ok = not res["errors"]
        print("KERNEL VERIFY: PASS" if ok else "KERNEL VERIFY: FAIL")
        return 0 if ok else 1

    try:
        data = measure_kernels(args)
    except (RuntimeError, p0.GateError, subprocess.TimeoutExpired, OSError) as exc:
        print(f"KERNEL MEASURE: FAIL ({exc})")
        return 1

    out = Path(args.out) if Path(args.out).is_absolute() else (ROOT / args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    if not args.quiet:
        print_summary(data)
        print(f"\nwrote {out.relative_to(ROOT)} (numeric_band={data['verdict']['numeric_band']})")
    print("KERNEL MEASURE: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
