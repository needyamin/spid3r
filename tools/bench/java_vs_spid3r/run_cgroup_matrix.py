#!/usr/bin/env python3
"""
Phase 6 (`p6_2`) — Resource-Constrained Cloud / Microservice Cgroup Matrix.

Benchmarks Spid3r (AOT + VM-JIT) against all 5 Java 21 stacks (ActiveJ, Netty,
Vert.x, Undertow, Spring Boot) inside tight Docker cgroups:
  - 64 MiB RAM / 2 vCPUs  (edge/microservice density showdown)
  - 256 MiB RAM / 4 vCPUs (standard container microservice tier)

Captures container startup / OOM survival, cold-start latency, idle & peak RSS,
throughput (req/s), p95/p99 latency, and error counts on `/plaintext` and `/json`.
"""

from __future__ import annotations

import argparse
import csv
import json
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SUITE_DIR = Path(__file__).resolve().parent
RESULTS_DIR = SUITE_DIR / "results"
NETWORK_NAME = "spid3r-java-bench-net"
LOADGEN_IMAGE = "spid3r-bench-loadgen:latest"

STACKS = [
    ("spid3r-aot", "spid3r-bench-aot:latest"),
    ("spid3r-vm", "spid3r-bench-vm:latest"),
    ("activej", "java-bench-activej:latest"),
    ("netty", "java-bench-netty:latest"),
    ("undertow", "java-bench-undertow:latest"),
    ("vertx", "java-bench-vertx:latest"),
    ("springboot", "java-bench-springboot:latest"),
]

TIERS = [
    ("64m_2cpu", "2", "64m", "64m"),
    ("256m_4cpu", "4", "256m", "256m"),
]


def run(cmd: list[str], *, check: bool = False) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, check=check, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def mem_mib(cname: str) -> float:
    res = run(["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", cname])
    if res.returncode != 0 or not res.stdout.strip():
        return 0.0
    used = res.stdout.strip().split("/")[0].strip()
    try:
        if used.endswith("GiB"):
            return round(float(used[:-3]) * 1024.0, 2)
        if used.endswith("MiB"):
            return round(float(used[:-3]), 2)
        if used.endswith("KiB"):
            return round(float(used[:-3]) / 1024.0, 2)
        if used.endswith("B"):
            return round(float(used[:-1]) / (1024.0 * 1024.0), 4)
    except ValueError:
        pass
    return 0.0


def inspect_oom(cname: str) -> tuple[bool, int, bool]:
    res = run(["docker", "inspect", cname, "--format", "{{.State.Running}} {{.State.OOMKilled}} {{.State.ExitCode}}"])
    if res.returncode != 0:
        return False, -1, False
    parts = res.stdout.strip().split()
    if len(parts) != 3:
        return False, -1, False
    return parts[0].lower() == "true", int(parts[2]), parts[1].lower() == "true"


def wait_ready(cname: str, timeout_s: float = 15.0) -> tuple[bool, float, str]:
    """Poll /health from inside the Docker network until HTTP 200 or container exit/OOM."""
    t0 = time.perf_counter()
    probe = (
        f"python3 -c 'import time,urllib.request,sys; "
        f"t0=time.perf_counter(); "
        f"end=t0+{timeout_s}; "
        f"while time.perf_counter()<end: "
        f"  try: "
        f"    r=urllib.request.urlopen(\"http://{cname}:8080/health\", timeout=1); "
        f"    assert r.status==200; "
        f"    print(f\"READY {{(time.perf_counter()-t0)*1000:.1f}}\"); sys.exit(0) "
        f"  except Exception: time.sleep(0.05); "
        f"sys.exit(1)'"
    )
    res = run(["docker", "run", "--rm", "--network", NETWORK_NAME, LOADGEN_IMAGE, "bash", "-c", probe])
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 1)
    running, exit_code, oom = inspect_oom(cname)
    if res.returncode == 0 and running:
        for line in res.stdout.splitlines():
            if line.startswith("READY "):
                return True, float(line.split()[1]), "ok"
        return True, elapsed_ms, "ok"
    if oom or exit_code == 137:
        return False, elapsed_ms, f"OOMKilled (exit {exit_code})"
    if not running:
        logs = run(["docker", "logs", "--tail", "6", cname]).stderr.strip() or run(["docker", "logs", "--tail", "6", cname]).stdout.strip()
        if "OutOfMemoryError" in logs or "Insufficient memory" in logs or "Cannot allocate memory" in logs:
            return False, elapsed_ms, f"JVM OOM (exit {exit_code})"
        return False, elapsed_ms, f"exited({exit_code})"
    return False, elapsed_ms, "timeout"


def run_bench_http(cname: str, path: str, conns: int, duration: int, warmup: int) -> dict[str, Any]:
    cmd = [
        "docker", "run", "--rm", "--network", NETWORK_NAME, LOADGEN_IMAGE,
        "bench_http", "--host", cname, "--port", "8080",
        "--method", "GET", "--path", path,
        "--conns", str(conns), "--threads", "4", "--pipeline", "1",
        "--warmup", str(warmup), "--duration", str(duration),
    ]
    res = run(cmd)
    if res.returncode != 0:
        return {"rps": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "errors": -1, "ok_2xx": 0}
    for line in reversed(res.stdout.splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                pass
    return {"rps": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "errors": -1, "ok_2xx": 0}


def benchmark_tier_stack(tier_name: str, cpus: str, memory: str, mem_swap: str, stack: str, image: str, duration: int) -> dict[str, Any]:
    cname = f"cgroup-{tier_name}-{stack}"
    run(["docker", "rm", "-f", cname])
    print(f"  [{tier_name}] {stack} ({image}) cpus={cpus} mem={memory} swap={mem_swap}...", flush=True)
    # Disable swap (`--memory-swap == --memory`) so OOM limits reflect real container cgroup caps!
    start = run([
        "docker", "run", "-d", "--name", cname,
        "--network", NETWORK_NAME,
        "--cpus", cpus,
        "--memory", memory,
        "--memory-swap", mem_swap,
        image,
    ])
    if start.returncode != 0:
        return {
            "tier": tier_name, "cpus": cpus, "memory": memory, "stack": stack,
            "status": "docker_start_failed", "ready_ms": None,
            "idle_rss_mib": 0.0, "peak_rss_mib": 0.0,
            "plaintext_rps": 0.0, "plaintext_p99_ms": 0.0, "plaintext_err": -1,
            "json_rps": 0.0, "json_p99_ms": 0.0, "json_err": -1,
        }
    try:
        ready, ready_ms, reason = wait_ready(cname, timeout_s=15.0)
        if not ready:
            print(f"    -> FAILED TO START: {reason}", flush=True)
            return {
                "tier": tier_name, "cpus": cpus, "memory": memory, "stack": stack,
                "status": reason, "ready_ms": ready_ms,
                "idle_rss_mib": 0.0, "peak_rss_mib": 0.0,
                "plaintext_rps": 0.0, "plaintext_p99_ms": 0.0, "plaintext_err": -1,
                "json_rps": 0.0, "json_p99_ms": 0.0, "json_err": -1,
            }
        idle_rss = mem_mib(cname)
        pt = run_bench_http(cname, "/plaintext", conns=64, duration=duration, warmup=1)
        rss1 = mem_mib(cname)
        running_after_pt, ec1, oom1 = inspect_oom(cname)
        if not running_after_pt:
            st = f"OOMKilled_under_load (exit {ec1})" if oom1 or ec1 == 137 else f"crashed_under_load({ec1})"
            print(f"    -> {st}", flush=True)
            return {
                "tier": tier_name, "cpus": cpus, "memory": memory, "stack": stack,
                "status": st, "ready_ms": ready_ms,
                "idle_rss_mib": idle_rss, "peak_rss_mib": max(idle_rss, rss1),
                "plaintext_rps": pt.get("rps", 0.0), "plaintext_p99_ms": pt.get("p99_ms", 0.0), "plaintext_err": pt.get("errors", -1),
                "json_rps": 0.0, "json_p99_ms": 0.0, "json_err": -1,
            }
        js = run_bench_http(cname, "/json", conns=64, duration=duration, warmup=1)
        rss2 = mem_mib(cname)
        running_after_js, ec2, oom2 = inspect_oom(cname)
        status = "OK" if running_after_js else (f"OOMKilled_under_load (exit {ec2})" if oom2 or ec2 == 137 else f"crashed({ec2})")
        peak_rss = max(idle_rss, rss1, rss2)
        print(
            f"    -> {status} | ready={ready_ms:.1f}ms | idle={idle_rss:.2f}MiB peak={peak_rss:.2f}MiB | "
            f"plaintext={pt.get('rps', 0):,.0f} req/s (p99={pt.get('p99_ms', 0):.3f}ms) | "
            f"json={js.get('rps', 0):,.0f} req/s (p99={js.get('p99_ms', 0):.3f}ms)",
            flush=True,
        )
        return {
            "tier": tier_name, "cpus": cpus, "memory": memory, "stack": stack,
            "status": status, "ready_ms": ready_ms,
            "idle_rss_mib": idle_rss, "peak_rss_mib": peak_rss,
            "plaintext_rps": round(pt.get("rps", 0.0), 1),
            "plaintext_p99_ms": round(pt.get("p99_ms", 0.0), 3),
            "plaintext_err": int(pt.get("errors", 0)),
            "json_rps": round(js.get("rps", 0.0), 1),
            "json_p99_ms": round(js.get("p99_ms", 0.0), 3),
            "json_err": int(js.get("errors", 0)),
        }
    finally:
        run(["docker", "rm", "-f", cname])


def main() -> int:
    ap = argparse.ArgumentParser(description="Run Spid3r vs Java Cgroup Matrix (64MiB/2cpu & 256MiB/4cpu)")
    ap.add_argument("--duration", type=int, default=4, help="Seconds per workload")
    ap.add_argument("--round", default="round6_cgroup_matrix", help="Output base name")
    args = ap.parse_args()

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    rows: list[dict[str, Any]] = []
    for tier_name, cpus, mem, swap in TIERS:
        print(f"\n=== Cgroup Tier: {tier_name} (--cpus={cpus}, --memory={mem}, swap=0) ===")
        for stack, image in STACKS:
            rows.append(benchmark_tier_stack(tier_name, cpus, mem, swap, stack, image, args.duration))

    report = {
        "round": args.round,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "duration_s": args.duration,
        "rows": rows,
    }
    json_path = RESULTS_DIR / f"{args.round}.json"
    csv_path = RESULTS_DIR / f"{args.round}.csv"
    md_path = RESULTS_DIR / f"{args.round}.md"

    json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    with csv_path.open("w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)

    lines = [
        f"# Spid3r vs Java Microservice Cgroup Matrix — `{args.round}`",
        "",
        f"- **Timestamp (UTC):** `{report['timestamp_utc']}`",
        f"- **Swap Disabled:** `--memory-swap == --memory` (strict production OOM enforcement)",
        "",
    ]
    for tier_name, cpus, mem, _ in TIERS:
        lines += [
            f"## Tier `{tier_name}` (`--cpus={cpus}`, `--memory={mem}`, swap disabled)",
            "",
            "| Stack | Status | Ready (ms) | Idle RSS (MiB) | Peak RSS (MiB) | Plaintext KA c64 (req/s) | p99 (ms) | JSON KA c64 (req/s) | p99 (ms) |",
            "|---|---|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for r in [x for x in rows if x["tier"] == tier_name]:
            pt = f"{r['plaintext_rps']:,.0f}" if r["plaintext_rps"] > 0 else "—"
            js = f"{r['json_rps']:,.0f}" if r["json_rps"] > 0 else "—"
            pt99 = f"{r['plaintext_p99_ms']:.3f}" if r["plaintext_rps"] > 0 else "—"
            js99 = f"{r['json_p99_ms']:.3f}" if r["json_rps"] > 0 else "—"
            lines.append(
                f"| **{r['stack']}** | `{r['status']}` | {r['ready_ms']} | {r['idle_rss_mib']:.2f} | {r['peak_rss_mib']:.2f} | {pt} | {pt99} | {js} | {js99} |"
            )
        lines.append("")

    md_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"\n[cgroup] Wrote:\n  - {json_path}\n  - {csv_path}\n  - {md_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
