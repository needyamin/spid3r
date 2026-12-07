#!/usr/bin/env python3
"""Phase 6 Head-to-Head Full-Stack Docker Benchmark (Same Cgroups, Statistical Rigor).

Benchmarks an identical REST endpoint:
  GET /item?name=precision-check
  -> Postgres 16 parameterized SELECT -> JSON serialize -> gzip

Across 5 runtimes under identical cgroup caps (--memory=256m --memory-swap=256m --cpus=2):
  1. spid3r-aot       (native compiled LLVM AOT binary)
  2. spid3r-vm        (bytecode VM + auto Tier-1 ORC JIT)
  3. php-8.3-fpm      (Nginx 1.27 + PHP 8.3-FPM static pool + persistent PDO_PGSQL)
  4. nodejs           (Node.js http + pg.Pool + zlib.gzipSync)
  5. python-uvicorn   (Uvicorn 2 workers + psycopg2 ThreadedConnectionPool + gzip)

Outputs:
  - tools/docker/stdlib_lab/results/head_to_head_benchmark.json
  - tools/docker/stdlib_lab/results/head_to_head_benchmark.md
  - benchmarks/json/stdlib-docker-latest.json  (consolidated Phase 1-6 archive)
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

LAB_DIR = Path(__file__).resolve().parent
BENCH_DIR = LAB_DIR / "bench"
RESULTS_DIR = LAB_DIR / "results"
COMPOSE_FILE = LAB_DIR / "docker-compose.yml"
REPO_ROOT = LAB_DIR.parent.parent.parent
ARCHIVE_PATH = REPO_ROOT / "benchmarks" / "json" / "stdlib-docker-latest.json"

LOADGEN_IMAGE = "spid3r-bench-loadgen:latest"
CGROUP_MEM = "256m"
CGROUP_CPUS = "2"
CONNS = 16
THREADS = 2
WARMUP_S = 3
PASS_DURATION_S = 5
PASSES = 5


def run_cmd(cmd: list[str], *, cwd: Path | None = None, check: bool = True, timeout: int = 240) -> subprocess.CompletedProcess:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def compose(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    return run_cmd(["docker", "compose", "-f", str(COMPOSE_FILE), *args], cwd=LAB_DIR, check=check)


def get_net_and_vol() -> tuple[str, str]:
    cid = compose("ps", "-q", "spid3r-runner").stdout.strip()
    net = run_cmd(["docker", "inspect", "-f", "{{range $k,$v := .NetworkSettings.Networks}}{{$k}}{{end}}", cid]).stdout.strip()
    vol = run_cmd(["docker", "inspect", "-f", "{{range .Mounts}}{{if eq .Destination \"/cargo-target\"}}{{.Name}}{{end}}{{end}}", cid]).stdout.strip()
    return net, vol


def parse_mem_mib(raw: str) -> float:
    part = raw.split("/")[0].strip()
    m = re.match(r"([0-9.]+)\s*([A-Za-z]+)", part)
    if not m:
        return 0.0
    val = float(m.group(1))
    unit = m.group(2).lower()
    if unit.startswith("g"):
        return round(val * 1024.0, 2)
    if unit.startswith("m"):
        return round(val, 2)
    if unit.startswith("k"):
        return round(val / 1024.0, 2)
    return round(val / (1024.0 * 1024.0), 2)


def sample_rss_mib(cname: str) -> float:
    proc = run_cmd(["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", cname], check=False)
    if proc.returncode != 0 or not proc.stdout.strip():
        return 0.0
    return parse_mem_mib(proc.stdout.strip())


def wait_ready_and_verify(host: str, net: str) -> tuple[float, dict]:
    py = r'''
import gzip, json, sys, time, urllib.request
host = sys.argv[1]
t0 = time.monotonic()
deadline = t0 + 30.0
while True:
    try:
        with urllib.request.urlopen(f"http://{host}:8080/health", timeout=1.0) as r:
            if r.status == 200:
                cold_ms = (time.monotonic() - t0) * 1000.0
                break
    except Exception:
        if time.monotonic() > deadline:
            print("TIMEOUT_HEALTH", file=sys.stderr)
            sys.exit(2)
        time.sleep(0.05)

req = urllib.request.Request(f"http://{host}:8080/item?name=precision-check", headers={"Accept-Encoding": "gzip"})
with urllib.request.urlopen(req, timeout=5.0) as r:
    assert r.status == 200, f"bad status {r.status}"
    ce = r.headers.get("Content-Encoding", "")
    assert "gzip" in ce.lower(), f"missing gzip header: {ce!r}"
    raw = r.read()
    body = json.loads(gzip.decompress(raw).decode("utf-8"))
    assert body["name"] == "precision-check", body
    assert body["amount"] == "12345678901234567890.123456", body
    assert body["active"] is True, body
    print(json.dumps({"cold_start_ms": round(cold_ms, 1), "sample_body": body, "gzip_bytes": len(raw)}))
'''
    proc = run_cmd([
        "docker", "run", "--rm", "--network", net,
        "--entrypoint", "python3", LOADGEN_IMAGE, "-c", py, host,
    ])
    return json.loads(proc.stdout.strip().splitlines()[-1])


def run_loadgen_pass(host: str, net: str, duration_s: int) -> dict:
    proc = run_cmd([
        "docker", "run", "--rm", "--network", net,
        LOADGEN_IMAGE,
        "--host", host, "--port", "8080",
        "--method", "GET", "--path", "/item?name=precision-check",
        "--conns", str(CONNS), "--threads", str(THREADS),
        "--duration", str(duration_s), "--warmup", "0", "--pipeline", "1",
    ])
    line = proc.stdout.strip().splitlines()[-1]
    return json.loads(line)


def mad_pct(vals: list[float]) -> float:
    med = statistics.median(vals)
    if med == 0:
        return 0.0
    mad = statistics.median([abs(v - med) for v in vals])
    return round((mad / med) * 100.0, 2)


def two_pass_diff_pct(vals: list[float]) -> float:
    half = len(vals) // 2
    if half == 0:
        return 0.0
    m1 = statistics.median(vals[:half])
    m2 = statistics.median(vals[half:])
    avg = (m1 + m2) / 2.0
    if avg == 0:
        return 0.0
    return round((abs(m1 - m2) / avg) * 100.0, 2)


def benchmark_stack(name: str, docker_args: list[str], net: str) -> dict:
    cname = f"p6-bench-{name}"
    run_cmd(["docker", "rm", "-f", cname], check=False)
    print(f"\n[bench] Starting {name} (cgroup: {CGROUP_MEM} / {CGROUP_CPUS} vCPU, swap disabled)...")
    run_cmd([
        "docker", "run", "-d", "--name", cname,
        "--network", net,
        f"--memory={CGROUP_MEM}",
        f"--memory-swap={CGROUP_MEM}",
        f"--cpus={CGROUP_CPUS}",
        *docker_args,
    ])
    try:
        preflight = wait_ready_and_verify(cname, net)
        print(f"  [preflight] OK cold_start={preflight['cold_start_ms']}ms gzip_bytes={preflight['gzip_bytes']} runtime={preflight['sample_body']['runtime']}")

        # Warmup pass (discarded)
        _ = run_loadgen_pass(cname, net, WARMUP_S)

        passes = []
        peak_rss_mib = sample_rss_mib(cname)
        for idx in range(1, PASSES + 1):
            res = run_loadgen_pass(cname, net, PASS_DURATION_S)
            rss = sample_rss_mib(cname)
            if rss > peak_rss_mib:
                peak_rss_mib = rss
            passes.append(res)
            print(
                f"  [pass {idx}/{PASSES}] rps={res['rps']:.1f} ok={res['ok_2xx']} "
                f"err={res['errors']} p50={res['p50_ms']:.2f}ms p99={res['p99_ms']:.2f}ms rss={rss:.1f}MiB"
            )

        rps_list = [p["rps"] for p in passes]
        p50_list = [p["p50_ms"] for p in passes]
        p95_list = [p["p95_ms"] for p in passes]
        p99_list = [p["p99_ms"] for p in passes]
        total_ok = sum(p["ok_2xx"] for p in passes)
        total_err = sum(p["errors"] + p["status_other"] for p in passes)

        summary = {
            "runtime": name,
            "cgroup_memory": CGROUP_MEM,
            "cgroup_cpus": CGROUP_CPUS,
            "swap_disabled": True,
            "cold_start_ms": preflight["cold_start_ms"],
            "gzip_response_bytes": preflight["gzip_bytes"],
            "median_rps": round(statistics.median(rps_list), 1),
            "mad_over_median_pct": mad_pct(rps_list),
            "two_pass_agreement_pct": two_pass_diff_pct(rps_list),
            "median_p50_ms": round(statistics.median(p50_list), 3),
            "median_p95_ms": round(statistics.median(p95_list), 3),
            "median_p99_ms": round(statistics.median(p99_list), 3),
            "peak_rss_mib": round(peak_rss_mib, 2),
            "total_ok_2xx": total_ok,
            "total_errors": total_err,
            "passes": passes,
        }
        print(
            f"  ==> {name}: median={summary['median_rps']} req/s | p99={summary['median_p99_ms']}ms | "
            f"Peak RSS={summary['peak_rss_mib']} MiB | MAD={summary['mad_over_median_pct']}% | "
            f"2-pass diff={summary['two_pass_agreement_pct']}% | errors={total_err}"
        )
        return summary
    finally:
        run_cmd(["docker", "rm", "-f", cname], check=False)


def main() -> int:
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    print("[p6] Starting Postgres 16 + spid3r-runner...")
    compose("up", "-d", "postgres", "spid3r-runner")
    net, vol = get_net_and_vol()

    print("[p6] Compiling Spid3r AOT release benchmark binary...")
    compose(
        "exec", "-T", "spid3r-runner", "sh", "-c",
        "mkdir -p /cargo-target/p6_bench && "
        "SPID3R_LIB_DIR=/cargo-target/release /cargo-target/release/spid3r build --release "
        "/workspace/tools/docker/stdlib_lab/bench/spid3r/server.matrix -o /cargo-target/p6_bench/spid3r_bench_aot"
    )

    print("[p6] Building comparison Docker images (PHP 8.3-FPM+Nginx, Node.js, Python Uvicorn)...")
    run_cmd(["docker", "build", "-t", "stdlib-bench-php:latest", str(BENCH_DIR / "php")])
    run_cmd(["docker", "build", "-t", "stdlib-bench-node:latest", str(BENCH_DIR / "node")])
    run_cmd(["docker", "build", "-t", "stdlib-bench-python:latest", str(BENCH_DIR / "python")])

    stacks = [
        ("spid3r-aot", [
            "-v", f"{vol}:/cargo-target:ro",
            "-e", "BENCH_RUNTIME=spid3r-aot",
            "spid3r-eval-linux:latest",
            "/cargo-target/p6_bench/spid3r_bench_aot",
        ]),
        ("spid3r-vm", [
            "-v", f"{vol}:/cargo-target:ro",
            "-v", f"{REPO_ROOT}:/workspace:ro",
            "-e", "BENCH_RUNTIME=spid3r-vm",
            "spid3r-eval-linux:latest",
            "/cargo-target/release/spid3r", "run", "--engine", "vm", "--jit=auto",
            "/workspace/tools/docker/stdlib_lab/bench/spid3r/server.matrix",
        ]),
        ("php-8.3-fpm", ["stdlib-bench-php:latest"]),
        ("nodejs", ["stdlib-bench-node:latest"]),
        ("python-uvicorn", ["stdlib-bench-python:latest"]),
    ]

    results = []
    for name, args in stacks:
        results.append(benchmark_stack(name, args, net))

    compose("down", "--remove-orphans", check=False)

    bench_report = {
        "schema": "spid3r-stdlib-head-to-head-v1",
        "generated_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "endpoint": "GET /item?name=precision-check (HTTP -> Postgres 16 parameterized SELECT -> JSON -> gzip)",
        "methodology": {
            "cgroup_memory": CGROUP_MEM,
            "cgroup_cpus": CGROUP_CPUS,
            "swap_disabled": True,
            "connections": CONNS,
            "loadgen_threads": THREADS,
            "warmup_s": WARMUP_S,
            "pass_duration_s": PASS_DURATION_S,
            "passes": PASSES,
            "loadgen_image": LOADGEN_IMAGE,
        },
        "runtimes": results,
    }

    (RESULTS_DIR / "head_to_head_benchmark.json").write_text(
        json.dumps(bench_report, indent=2), encoding="utf-8"
    )

    md = [
        "# Phase 6 Head-to-Head Full-Stack Docker Benchmark (HTTP + Postgres 16 + JSON + Gzip)",
        "",
        f"- **Generated (UTC):** `{bench_report['generated_utc']}`",
        f"- **Workload:** `{bench_report['endpoint']}`",
        f"- **Cgroup Cap (identical for every runtime):** `{CGROUP_MEM}` RAM (swap disabled) / `{CGROUP_CPUS}` vCPU",
        f"- **Protocol:** {WARMUP_S}s warmup + {PASSES} x {PASS_DURATION_S}s timed passes (`{CONNS}` concurrent keep-alive connections via `{LOADGEN_IMAGE}`)",
        "",
        "| Runtime | Median req/s | p50 (ms) | p95 (ms) | p99 (ms) | Peak RSS (MiB) | Cold Start (ms) | MAD/Med (%) | 2-Pass Diff (%) | Errors |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in sorted(results, key=lambda x: x["median_rps"], reverse=True):
        md.append(
            f"| **{r['runtime']}** | **{r['median_rps']:.1f}** | {r['median_p50_ms']:.2f} | "
            f"{r['median_p95_ms']:.2f} | {r['median_p99_ms']:.2f} | **{r['peak_rss_mib']:.1f}** | "
            f"{r['cold_start_ms']:.1f} | {r['mad_over_median_pct']:.2f}% | {r['two_pass_agreement_pct']:.2f}% | {r['total_errors']} |"
        )
    (RESULTS_DIR / "head_to_head_benchmark.md").write_text("\n".join(md) + "\n", encoding="utf-8")

    # Archive consolidated JSON into benchmarks/json/stdlib-docker-latest.json
    suitability = json.loads((RESULTS_DIR / "suitability_report.json").read_text(encoding="utf-8"))
    phase5 = json.loads((RESULTS_DIR / "phase5.json").read_text(encoding="utf-8"))
    stress = json.loads((RESULTS_DIR / "phase5_stress.json").read_text(encoding="utf-8"))
    consolidated = {
        "schema": "spid3r-stdlib-docker-latest-v1",
        "generated_utc": bench_report["generated_utc"],
        "suitability_scorecard": suitability,
        "head_to_head_fullstack_benchmark": bench_report,
        "real_server_lab_summary": {
            "total": phase5["total"],
            "passed": phase5["passed"],
            "failed": phase5["failed"],
            "engines": phase5["engines"],
            "docker": phase5["docker"],
        },
        "cgroup_and_chaos_stress": stress,
    }
    ARCHIVE_PATH.parent.mkdir(parents=True, exist_ok=True)
    ARCHIVE_PATH.write_text(json.dumps(consolidated, indent=2), encoding="utf-8")
    print(f"\n[p6] Consolidated archive written to {ARCHIVE_PATH}")

    any_err = any(r["total_errors"] > 0 or r["total_ok_2xx"] == 0 for r in results)
    return 1 if any_err else 0


if __name__ == "__main__":
    sys.exit(main())
