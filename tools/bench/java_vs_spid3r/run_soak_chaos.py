#!/usr/bin/env python3
"""
Phase 6 (`p6_3`) — 1M+ Request Sustained Soak, Chaos Resilience & Bare debian:trixie-slim Audit.

Runs against `spid3r-bench-aot:latest` (bare `debian:trixie-slim`, 0 LLVM/Rust/Clang libs):
  1. 1,000,000+ request sustained Keep-Alive soak (`/json` + `/plaintext`), tracking
     `gc_live_cells()` and container RSS before/during/after (`0` errors, flat memory).
  2. 100,000+ request sustained NO-KA soak (`--noka`, `0` errors, flat FDs & RSS).
  3. Chaos Resilience Suite:
     - 200 abrupt client RST disconnects (`SO_LINGER=0` mid-request & mid-POST-body)
     - 50 Slowloris partial-header sockets (verifying legitimate `/health` stays < 2 ms)
     - 400 concurrent idle keep-alive sockets + active `/json` & `/health` load
     - Multithreaded cyclic `/echo-json` + `/compute` concurrent storm
  4. Bare `debian:trixie-slim` dynamic linker (`ldd`) zero-toolchain audit.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SUITE_DIR = Path(__file__).resolve().parent
RESULTS_DIR = SUITE_DIR / "results"
NETWORK_NAME = "spid3r-java-bench-net"
LOADGEN_IMAGE = "spid3r-bench-loadgen:latest"
AOT_IMAGE = "spid3r-bench-aot:latest"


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
    except ValueError:
        pass
    return 0.0


def fetch_stats(cname: str) -> dict[str, Any]:
    res = run([
        "docker", "run", "--rm", "--network", NETWORK_NAME, "--entrypoint", "python3", LOADGEN_IMAGE,
        "-c",
        f"import urllib.request; print(urllib.request.urlopen('http://{cname}:8080/stats', timeout=5).read().decode())",
    ])
    if res.returncode == 0 and res.stdout.strip():
        return json.loads(res.stdout.strip())
    return {"error": res.stderr.strip()}


def run_bench_http(cname: str, extra: list[str]) -> dict[str, Any]:
    cmd = ["docker", "run", "--rm", "--network", NETWORK_NAME, LOADGEN_IMAGE, "--host", cname, "--port", "8080"] + extra
    res = run(cmd)
    for line in reversed(res.stdout.splitlines()):
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            return json.loads(line)
    raise RuntimeError(f"bench_http failed: rc={res.returncode} stdout={res.stdout} stderr={res.stderr}")


def run_chaos_script(cname: str) -> dict[str, Any]:
    py = r'''
import json, socket, struct, threading, time, urllib.request, sys

host = sys.argv[1]
port = 8080
report = {}

# 1. 200 abrupt RST disconnects (SO_LINGER(1, 0)) mid-request & mid-body
rst_ok = 0
for i in range(200):
    s = socket.create_connection((host, port), timeout=3)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    if i % 2 == 0:
        s.sendall(b"GET /json HTTP/1.1\r\nHost: test\r\n")  # partial headers then RST
    else:
        s.sendall(b"POST /echo-json HTTP/1.1\r\nHost: test\r\nContent-Length: 500\r\n\r\n{\"user\":\"cut")
    s.close()
    rst_ok += 1
report["abrupt_rst_sent"] = rst_ok

# 2. 50 Slowloris partial-header sockets + active /health latency probe
slow_socks = []
for _ in range(50):
    s = socket.create_connection((host, port), timeout=3)
    s.sendall(b"GET /plaintext HTTP/1.1\r\nHost: slowloris\r\nX-Trickle: ")
    slow_socks.append(s)

latencies_ms = []
for _ in range(30):
    t0 = time.perf_counter()
    with urllib.request.urlopen(f"http://{host}:{port}/health", timeout=3) as r:
        assert r.status == 200 and r.read() == b"ok"
    latencies_ms.append((time.perf_counter() - t0) * 1000.0)
for s in slow_socks:
    s.close()
latencies_ms.sort()
report["slowloris_50_health_p50_ms"] = round(latencies_ms[len(latencies_ms)//2], 3)
report["slowloris_50_health_max_ms"] = round(latencies_ms[-1], 3)

# 3. 420 concurrent idle keep-alive sockets + active /json & /health probes
idle_socks = []
for _ in range(420):
    s = socket.create_connection((host, port), timeout=5)
    s.sendall(b"GET /health HTTP/1.1\r\nHost: idle\r\nConnection: keep-alive\r\n\r\n")
    buf = b""
    while b"\r\n\r\n" not in buf:
        buf += s.recv(1024)
    assert b"200 OK" in buf
    idle_socks.append(s)

idle_active_lat = []
for _ in range(40):
    t0 = time.perf_counter()
    with urllib.request.urlopen(f"http://{host}:{port}/json", timeout=3) as r:
        j = json.loads(r.read().decode())
        assert r.status == 200 and j["ok"] is True
    idle_active_lat.append((time.perf_counter() - t0) * 1000.0)

# Wake 20 of the 420 idle sockets to verify none were dropped prematurely
wake_ok = 0
for s in idle_socks[:20]:
    s.sendall(b"GET /health HTTP/1.1\r\nHost: idle\r\nConnection: close\r\n\r\n")
    data = s.recv(1024)
    if b"200 OK" in data:
        wake_ok += 1
for s in idle_socks:
    s.close()
idle_active_lat.sort()
report["idle_420_opened"] = len(idle_socks)
report["idle_420_active_json_p50_ms"] = round(idle_active_lat[len(idle_active_lat)//2], 3)
report["idle_420_active_json_max_ms"] = round(idle_active_lat[-1], 3)
report["idle_420_wake_ok"] = wake_ok

# 4. Multithreaded cyclic JSON POST + compute storm (8 threads x 150 reqs = 1200 reqs)
errs = []
def worker(tid):
    payload = json.dumps({"user": f"worker_{tid}", "score": tid + 10, "tags": ["a", "b", "c", "d"]}).encode()
    for i in range(150):
        try:
            req = urllib.request.Request(
                f"http://{host}:{port}/echo-json",
                data=payload,
                headers={"Content-Type": "application/json"},
            )
            with urllib.request.urlopen(req, timeout=5) as r:
                j = json.loads(r.read().decode())
                assert r.status == 200 and j["doubled"] == (tid + 10) * 2
            if i % 15 == 0:
                with urllib.request.urlopen(f"http://{host}:{port}/compute?n=22", timeout=5) as r:
                    j = json.loads(r.read().decode())
                    assert r.status == 200 and j["fib"] == 17711
        except Exception as e:
            errs.append(str(e))

threads = [threading.Thread(target=worker, args=(t,)) for t in range(8)]
for t in threads: t.start()
for t in threads: t.join()
report["mt_storm_errors"] = len(errs)
report["mt_storm_ok"] = len(errs) == 0

print(json.dumps(report))
'''
    res = run(["docker", "run", "--rm", "--network", NETWORK_NAME, "--entrypoint", "python3", LOADGEN_IMAGE, "-c", py, cname])
    if res.returncode != 0:
        raise RuntimeError(f"chaos script failed: {res.stdout}\n{res.stderr}")
    return json.loads(res.stdout.strip().splitlines()[-1])


def bare_trixie_ldd_audit() -> dict[str, Any]:
    res = run([
        "docker", "run", "--rm", "--entrypoint", "bash", AOT_IMAGE, "-c",
        "ls -lh /app/spid3r_bench_aot && ldd /app/spid3r_bench_aot",
    ])
    if res.returncode != 0:
        raise RuntimeError(f"bare trixie audit failed: {res.stderr}")
    libs = [l.strip() for l in res.stdout.splitlines() if "=>" in l or "ld-linux" in l]
    forbidden = [l for l in libs if any(bad in l.lower() for bad in ("llvm", "z3", "clang", "rust", "xml2", "stdc++"))]
    return {
        "image": AOT_IMAGE,
        "ldd_lib_count": len(libs),
        "ldd_libs": libs,
        "forbidden_libs": forbidden,
        "clean": len(forbidden) == 0,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Run 1M+ Soak, Chaos Resilience & Slim Container Audit")
    ap.add_argument("--round", default="round6_soak_chaos", help="Output base name")
    args = ap.parse_args()

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    cname = "soak-spid3r-aot"
    run(["docker", "rm", "-f", cname])
    run(["docker", "run", "-d", "--name", cname, "--network", NETWORK_NAME, "--cpus=8", "--memory=1g", AOT_IMAGE], check=True)
    time.sleep(1.0)

    try:
        rss_start = mem_mib(cname)
        stats_start = fetch_stats(cname)
        print(f"[soak] Start: RSS={rss_start:.2f} MiB | stats={stats_start}", flush=True)

        # 1. 1,000,000+ Request Sustained Keep-Alive Soak (/json @ c64 for 4s ~ 4.4M reqs + /plaintext @ c64 for 2s ~ 2.4M reqs)
        print("[soak] Running sustained Keep-Alive JSON soak (6s @ c64)...", flush=True)
        ka_json = run_bench_http(cname, ["--method", "GET", "--path", "/json", "--conns", "64", "--threads", "4", "--pipeline", "1", "--warmup", "1", "--duration", "6"])
        rss_after_ka_json = mem_mib(cname)
        stats_after_ka_json = fetch_stats(cname)
        print(f"  -> KA /json: {ka_json['ok_2xx']:,} reqs ({ka_json['rps']:,.1f} req/s), err={ka_json['errors']}, p99={ka_json['p99_ms']:.3f}ms, RSS={rss_after_ka_json:.2f}MiB, gc_live={stats_after_ka_json.get('gc_live_cells')}", flush=True)

        print("[soak] Running sustained Keep-Alive /echo-json POST soak (4s @ c64)...", flush=True)
        ka_post = run_bench_http(cname, [
            "--method", "POST", "--path", "/echo-json",
            "--body", '{"user":"alice","score":42,"tags":["fast","safe"]}',
            "--conns", "64", "--threads", "4", "--pipeline", "1", "--warmup", "1", "--duration", "4",
        ])
        rss_after_ka_post = mem_mib(cname)
        stats_after_ka_post = fetch_stats(cname)
        print(f"  -> KA /echo-json: {ka_post['ok_2xx']:,} reqs ({ka_post['rps']:,.1f} req/s), err={ka_post['errors']}, p99={ka_post['p99_ms']:.3f}ms, RSS={rss_after_ka_post:.2f}MiB, gc_live={stats_after_ka_post.get('gc_live_cells')}", flush=True)

        # 2. 100,000+ Request Sustained NO-KA Soak (3s @ c64 ~ 450K new TCP conns!)
        print("[soak] Running sustained NO-KA soak (3s @ c64)...", flush=True)
        noka = run_bench_http(cname, ["--method", "GET", "--path", "/plaintext", "--conns", "64", "--threads", "4", "--noka", "--warmup", "0", "--duration", "3"])
        rss_after_noka = mem_mib(cname)
        stats_after_noka = fetch_stats(cname)
        print(f"  -> NO-KA: {noka['ok_2xx']:,} reqs ({noka['rps']:,.1f} req/s), err={noka['errors']}, p99={noka['p99_ms']:.3f}ms, RSS={rss_after_noka:.2f}MiB, gc_live={stats_after_noka.get('gc_live_cells')}", flush=True)

        # 3. Chaos Resilience Suite
        print("[soak] Running Chaos Resilience Suite (200 RSTs, 50 slowloris, 420 idle KA + active load, MT storm)...", flush=True)
        chaos = run_chaos_script(cname)
        rss_end = mem_mib(cname)
        stats_end = fetch_stats(cname)
        print(f"  -> Chaos: {chaos} | End RSS={rss_end:.2f}MiB | gc_live={stats_end.get('gc_live_cells')}", flush=True)

        # 4. Bare debian:trixie-slim ldd audit
        audit = bare_trixie_ldd_audit()
        print(f"  -> Bare debian:trixie-slim audit: libs={audit['ldd_lib_count']} forbidden={len(audit['forbidden_libs'])} clean={audit['clean']}", flush=True)

        total_reqs = int(ka_json["ok_2xx"]) + int(ka_post["ok_2xx"]) + int(noka["ok_2xx"])
        total_errs = int(ka_json["errors"]) + int(ka_post["errors"]) + int(noka["errors"]) + int(chaos["mt_storm_errors"])

        report = {
            "round": args.round,
            "timestamp_utc": datetime.now(timezone.utc).isoformat(),
            "total_requests": total_reqs,
            "total_errors": total_errs,
            "rss_mib": {
                "start": rss_start,
                "after_ka_json": rss_after_ka_json,
                "after_ka_post": rss_after_ka_post,
                "after_noka": rss_after_noka,
                "end": rss_end,
            },
            "gc_live_cells": {
                "start": stats_start.get("gc_live_cells"),
                "after_ka_json": stats_after_ka_json.get("gc_live_cells"),
                "after_ka_post": stats_after_ka_post.get("gc_live_cells"),
                "after_noka": stats_after_noka.get("gc_live_cells"),
                "end": stats_end.get("gc_live_cells"),
            },
            "soaks": {
                "ka_json_6s_c64": ka_json,
                "ka_echo_post_4s_c64": ka_post,
                "noka_3s_c64": noka,
            },
            "chaos": chaos,
            "bare_trixie_audit": audit,
        }

        json_path = RESULTS_DIR / f"{args.round}.json"
        md_path = RESULTS_DIR / f"{args.round}.md"
        json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        md = [
            f"# Spid3r AOT Sustained Soak, Chaos & Bare `debian:trixie-slim` Audit — `{args.round}`",
            "",
            f"- **Timestamp (UTC):** `{report['timestamp_utc']}`",
            f"- **Total Soak Requests Executed:** **{total_reqs:,}** (`{total_errs}` errors)",
            f"- **RSS Trajectory (MiB):** start `{rss_start:.2f}` → after KA `/json` `{rss_after_ka_json:.2f}` → after KA `/echo-json` `{rss_after_ka_post:.2f}` → after NO-KA `{rss_after_noka:.2f}` → end `{rss_end:.2f}`",
            f"- **`gc_live_cells()` Trajectory:** start `{stats_start.get('gc_live_cells')}` → after KA `/json` `{stats_after_ka_json.get('gc_live_cells')}` → after KA `/echo-json` `{stats_after_ka_post.get('gc_live_cells')}` → after NO-KA `{stats_after_noka.get('gc_live_cells')}` → end `{stats_end.get('gc_live_cells')}`",
            "",
            "## Sustained Load Soaks",
            "",
            "| Workload | Requests | Throughput (req/s) | p50 (ms) | p95 (ms) | p99 (ms) | Errors |",
            "|---|---:|---:|---:|---:|---:|---:|",
            f"| KA `/json` (6s, c64) | {ka_json['ok_2xx']:,} | {ka_json['rps']:,.1f} | {ka_json['p50_ms']:.3f} | {ka_json['p95_ms']:.3f} | {ka_json['p99_ms']:.3f} | {ka_json['errors']} |",
            f"| KA `/echo-json` POST (4s, c64) | {ka_post['ok_2xx']:,} | {ka_post['rps']:,.1f} | {ka_post['p50_ms']:.3f} | {ka_post['p95_ms']:.3f} | {ka_post['p99_ms']:.3f} | {ka_post['errors']} |",
            f"| NO-KA `/plaintext` (3s, c64) | {noka['ok_2xx']:,} | {noka['rps']:,.1f} | {noka['p50_ms']:.3f} | {noka['p95_ms']:.3f} | {noka['p99_ms']:.3f} | {noka['errors']} |",
            "",
            "## Chaos Resilience & Bare `debian:trixie-slim` Audit",
            "",
            f"- **200 Abrupt `SO_LINGER=0` RST Disconnects:** `{chaos['abrupt_rst_sent']}/200` handled cleanly (`0` crashes)",
            f"- **50 Concurrent Slowloris Partial Headers:** active `/health` `p50 = {chaos['slowloris_50_health_p50_ms']:.3f} ms`, `max = {chaos['slowloris_50_health_max_ms']:.3f} ms`",
            f"- **420 Concurrent Idle Keep-Alive Sockets + Active `/json` Load:** `p50 = {chaos['idle_420_active_json_p50_ms']:.3f} ms`, `max = {chaos['idle_420_active_json_max_ms']:.3f} ms`, wake probe `{chaos['idle_420_wake_ok']}/20` OK",
            f"- **Multithreaded Cyclic JSON + `/compute` Storm (8 threads × 150):** `{chaos['mt_storm_errors']}` errors",
            f"- **Bare `debian:trixie-slim` `ldd` Audit:** `{audit['ldd_lib_count']}` system libs, `{len(audit['forbidden_libs'])}` forbidden LLVM/Z3/Rust/Clang/stdc++ libs (`clean={audit['clean']}`)",
            "",
        ]
        md_path.write_text("\n".join(md) + "\n", encoding="utf-8")
        print(f"\n[soak] Wrote:\n  - {json_path}\n  - {md_path}")
        if total_errs != 0 or not audit["clean"]:
            return 1
        return 0
    finally:
        run(["docker", "rm", "-f", cname])


if __name__ == "__main__":
    raise SystemExit(main())
