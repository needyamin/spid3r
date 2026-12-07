#!/usr/bin/env python3
"""
Phase 0 / Phase 6 Automated Spid3r vs Java Containerized Benchmark & Telemetry Runner.

Builds real Docker images for:
  - Spid3r AOT (staged into bare debian:trixie-slim — 0 LLVM/Rust/Clang runtime deps)
  - Spid3r VM  (--engine vm --jit=auto)
  - Java 21 Netty (native epoll + SO_REUSEPORT)
  - Java 21 Vert.x (native epoll + SO_REUSEPORT)
  - Java 21 Undertow (XNIO)
  - Java 21 ActiveJ (MultithreadedHttpServerLauncher)
  - Java 21 Spring Boot (Tomcat)

Runs identical workloads inside an isolated Docker bridge network with identical
--cpus and --memory cgroups, captures cold-start time, container image size,
idle & under-load RSS, throughput, p50/p95/p99/max latency, error counts,
300-idle-socket health probes, debian:trixie-slim ldd audit, and Spid3r syscall profile.
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import shutil
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[3]
SUITE_DIR = Path(__file__).resolve().parent
RESULTS_DIR = SUITE_DIR / "results"
NETWORK_NAME = "spid3r-java-bench-net"
LOADGEN_IMAGE = "spid3r-bench-loadgen:latest"

STACKS = [
    ("spid3r-aot", "spid3r-bench-aot:latest"),
    ("spid3r-vm", "spid3r-bench-vm:latest"),
    ("netty", "java-bench-netty:latest"),
    ("vertx", "java-bench-vertx:latest"),
    ("undertow", "java-bench-undertow:latest"),
    ("activej", "java-bench-activej:latest"),
    ("springboot", "java-bench-springboot:latest"),
]

POST_ECHO_BODY = '{"user":"alice","score":42,"tags":["fast","safe"]}'

WORKLOADS = [
    ("plaintext_ka_c64", ["--method", "GET", "--path", "/plaintext", "--conns", "64", "--threads", "4", "--pipeline", "1"]),
    ("plaintext_ka_c128", ["--method", "GET", "--path", "/plaintext", "--conns", "128", "--threads", "4", "--pipeline", "1"]),
    ("plaintext_pipe16_c64", ["--method", "GET", "--path", "/plaintext", "--conns", "64", "--threads", "4", "--pipeline", "16"]),
    ("json_ka_c64", ["--method", "GET", "--path", "/json", "--conns", "64", "--threads", "4", "--pipeline", "1"]),
    ("users_param_c64", ["--method", "GET", "--path", "/users/42?fields=id,name,role", "--conns", "64", "--threads", "4", "--pipeline", "1"]),
    ("echo_json_post_c64", ["--method", "POST", "--path", "/echo-json", "--body", POST_ECHO_BODY, "--conns", "64", "--threads", "4", "--pipeline", "1"]),
    ("compute_fib28_c32", ["--method", "GET", "--path", "/compute?n=28", "--conns", "32", "--threads", "4", "--pipeline", "1"]),
    ("noka_c32", ["--method", "GET", "--path", "/plaintext", "--conns", "32", "--threads", "4", "--noka"]),
    ("noka_c64", ["--method", "GET", "--path", "/plaintext", "--conns", "64", "--threads", "4", "--noka"]),
]


def run(cmd: list[str], *, check: bool = True, capture: bool = True, env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        cmd,
        check=check,
        text=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        env=merged_env,
    )


def ensure_network() -> None:
    res = run(["docker", "network", "inspect", NETWORK_NAME], check=False)
    if res.returncode != 0:
        run(["docker", "network", "create", NETWORK_NAME])


def stage_spid3r_binaries(rebuild_rust: bool) -> dict[str, Any]:
    """Compile Linux release spid3r (if needed) and AOT server.matrix inside spid3r-eval-linux."""
    stage_dir = SUITE_DIR / "spid3r" / ".stage"
    stage_dir.mkdir(parents=True, exist_ok=True)

    root_posix = ROOT.as_posix()
    build_cmd = ""
    if rebuild_rust:
        build_cmd = (
            "cargo build --release --locked --lib --bin spid3r --no-default-features --features native,tls && "
        )
    else:
        build_cmd = (
            "if [ ! -x /target/release/spid3r ] || [ ! -f /target/release/libspid3r_lang.a ]; then "
            "cargo build --release --locked --lib --bin spid3r --no-default-features --features native,tls; fi && "
        )

    shell_script = (
        "set -e; "
        "export CARGO_TARGET_DIR=/target; "
        "export CARGO_HOME=/cargo; "
        "cd /work; "
        + build_cmd
        + "cp /target/release/spid3r /work/tools/bench/java_vs_spid3r/spid3r/.stage/spid3r && "
        "T0=$(date +%s%3N); "
        "SPID3R_RUNTIME_LIB=/target/release/libspid3r_lang.a "
        "/target/release/spid3r build --release /work/tools/bench/java_vs_spid3r/spid3r/server.matrix "
        "-o /work/tools/bench/java_vs_spid3r/spid3r/.stage/spid3r_bench_aot && "
        "T1=$(date +%s%3N); "
        "echo AOT_BUILD_MS=$((T1 - T0)); "
        "ls -l /work/tools/bench/java_vs_spid3r/spid3r/.stage/spid3r_bench_aot; "
        "ldd /work/tools/bench/java_vs_spid3r/spid3r/.stage/spid3r_bench_aot"
    )

    print("[build] Staging Spid3r Linux release & compiling server.matrix -> AOT ELF...")
    res = run([
        "docker", "run", "--rm",
        "-v", f"{root_posix}:/work",
        "-v", "spid3r-linux-target:/target",
        "-v", "spid3r-linux-cargo:/cargo",
        "spid3r-eval-linux:latest",
        "bash", "-c", shell_script,
    ], check=False)
    if res.returncode != 0:
        print(res.stdout)
        print(res.stderr, file=sys.stderr)
        raise RuntimeError(f"Spid3r Linux staging build failed with rc={res.returncode}")
    aot_build_ms = None
    ldd_lines = []
    for line in res.stdout.splitlines():
        if line.startswith("AOT_BUILD_MS="):
            aot_build_ms = int(line.split("=", 1)[1].strip())
        elif "=>" in line or "ld-linux" in line:
            ldd_lines.append(line.strip())
    forbidden = [l for l in ldd_lines if any(bad in l.lower() for bad in ("llvm", "z3", "clang", "rust", "xml2", "stdc++"))]
    print(f"  AOT build time: {aot_build_ms} ms | ldd libs: {len(ldd_lines)} | forbidden: {len(forbidden)}")
    if forbidden:
        raise RuntimeError(f"Forbidden runtime libraries linked into Spid3r AOT binary: {forbidden}")
    return {
        "aot_build_ms": aot_build_ms,
        "aot_bin_bytes": (stage_dir / "spid3r_bench_aot").stat().st_size,
        "ldd_lib_count": len(ldd_lines),
        "ldd_libs": ldd_lines,
        "forbidden_libs": forbidden,
    }


def build_docker_images(selected: list[str], rebuild_rust: bool) -> dict[str, Any]:
    build_meta: dict[str, Any] = {}
    env = {"DOCKER_BUILDKIT": "1"}

    print(f"[build] Building load generator image {LOADGEN_IMAGE}...")
    run(["docker", "build", "-t", LOADGEN_IMAGE, str(SUITE_DIR / "loadgen")], env=env)

    if any(s in selected for s in ("spid3r-aot", "spid3r-vm")):
        build_meta["spid3r_aot_meta"] = stage_spid3r_binaries(rebuild_rust)

    for name, tag in STACKS:
        if name not in selected:
            continue
        t0 = time.perf_counter()
        if name == "spid3r-aot":
            ctx = SUITE_DIR / "spid3r"
            df = ctx / "Dockerfile.aot"
        elif name == "spid3r-vm":
            ctx = SUITE_DIR / "spid3r"
            df = ctx / "Dockerfile.vm"
        else:
            ctx = SUITE_DIR / name
            df = ctx / "Dockerfile"
        print(f"[build] Building {name} ({tag})...")
        res = run(["docker", "build", "-f", str(df), "-t", tag, str(ctx)], check=False, env=env)
        if res.returncode != 0:
            print(res.stdout)
            print(res.stderr, file=sys.stderr)
            raise RuntimeError(f"docker build failed for {name}")
        dt_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        size_out = run(["docker", "image", "inspect", tag, "--format", "{{.Size}}"]).stdout.strip()
        build_meta[name] = {
            "image": tag,
            "docker_build_ms": dt_ms,
            "image_bytes": int(size_out),
            "image_mib": round(int(size_out) / (1024 * 1024), 2),
        }
        print(f"  Built {name}: {build_meta[name]['image_mib']} MiB in {dt_ms} ms")

    return build_meta


def container_mem_bytes(cname: str) -> int:
    # Read exact cgroup v2 memory.current (or v1 fallback) via docker stats/exec
    res = run(["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", cname], check=False)
    if res.returncode != 0 or not res.stdout.strip():
        return 0
    used = res.stdout.strip().split("/")[0].strip()
    mult = 1.0
    if used.endswith("GiB"):
        mult = 1024**3
        val = float(used[:-3])
    elif used.endswith("MiB"):
        mult = 1024**2
        val = float(used[:-3])
    elif used.endswith("KiB"):
        mult = 1024.0
        val = float(used[:-3])
    elif used.endswith("B"):
        val = float(used[:-1])
    else:
        return 0
    return int(val * mult)


def verify_endpoints(host: str) -> dict[str, Any]:
    """Verify every endpoint returns exact expected status & semantic payload."""
    py = r'''
import json, urllib.request, sys
host = sys.argv[1]
base = f"http://{host}:8080"

def req(path, data=None, headers=None):
    r = urllib.request.Request(base + path, data=data, headers=headers or {})
    with urllib.request.urlopen(r, timeout=5) as resp:
        return resp.status, resp.read().decode("utf-8")

st, body = req("/plaintext")
assert st == 200 and body == "Hello, World!", (st, body)

st, body = req("/health")
assert st == 200 and body == "ok", (st, body)

st, body = req("/json")
j = json.loads(body)
assert st == 200 and j["message"] == "Hello, World!" and j["ok"] is True and j["status"] == 200, (st, j)

st, body = req("/users/42?fields=id,name,role")
j = json.loads(body)
assert st == 200 and str(j["id"]) == "42" and j["name"] == "user_42" and j["role"] == "member" and j["fields"] == "id,name,role", (st, j)

payload = b'{"user":"alice","score":42,"tags":["fast","safe"]}'
st, body = req("/echo-json", data=payload, headers={"Content-Type": "application/json"})
j = json.loads(body)
assert st == 200 and j["echo_user"] == "alice" and j["doubled"] == 84 and j["tag_count"] == 2 and j["ok"] is True, (st, j)

st, body = req("/compute?n=28")
j = json.loads(body)
assert st == 200 and j["n"] == 28 and j["fib"] == 317811 and j["ok"] is True, (st, j)

print("ALL_ENDPOINTS_OK")
'''
    res = run([
        "docker", "run", "--rm", "--network", NETWORK_NAME,
        "--entrypoint", "python3", LOADGEN_IMAGE, "-c", py, host
    ], check=False)
    ok = res.returncode == 0 and "ALL_ENDPOINTS_OK" in res.stdout
    return {"ok": ok, "stdout": res.stdout.strip(), "stderr": res.stderr.strip()}


def wait_cold_start_ms(host: str, timeout_s: float = 30.0) -> float:
    """Poll GET /health from inside the Docker network until first HTTP 200 OK."""
    py = r'''
import time, urllib.request, sys
host = sys.argv[1]
timeout = float(sys.argv[2])
t0 = time.monotonic()
url = f"http://{host}:8080/health"
while True:
    try:
        with urllib.request.urlopen(url, timeout=0.5) as r:
            if r.status == 200:
                print(f"{(time.monotonic() - t0) * 1000.0:.2f}")
                sys.exit(0)
    except Exception:
        pass
    if time.monotonic() - t0 > timeout:
        sys.exit(1)
    time.sleep(0.005)
'''
    res = run([
        "docker", "run", "--rm", "--network", NETWORK_NAME,
        "--entrypoint", "python3", LOADGEN_IMAGE, "-c", py, host, str(timeout_s)
    ])
    return float(res.stdout.strip())


def run_loadgen(host: str, args: list[str], duration: int, warmup: int) -> dict[str, Any]:
    cmd = [
        "docker", "run", "--rm", "--network", NETWORK_NAME,
        LOADGEN_IMAGE,
        "--host", host, "--port", "8080",
        "--duration", str(duration), "--warmup", str(warmup),
    ] + args
    res = run(cmd)
    line = res.stdout.strip().splitlines()[-1]
    return json.loads(line)


def run_idle_probe(host: str, idle_conns: int = 300, probes: int = 20) -> dict[str, Any]:
    cmd = [
        "docker", "run", "--rm", "--network", NETWORK_NAME,
        LOADGEN_IMAGE,
        "--host", host, "--port", "8080",
        "--idle-probe", str(idle_conns), "--probes", str(probes),
    ]
    res = run(cmd, check=False)
    line = res.stdout.strip().splitlines()[-1] if res.stdout.strip() else "{}"
    return json.loads(line)


def benchmark_stack(name: str, tag: str, cpus: str, memory: str, duration: int, warmup: int) -> dict[str, Any]:
    cname = f"bench-srv-{name}"
    run(["docker", "rm", "-f", cname], check=False)
    print(f"\n=== Benchmarking {name} ({tag}) [cpus={cpus}, memory={memory}] ===")

    # Start server container & measure cold-start to first HTTP 200 OK
    t0 = time.perf_counter()
    run([
        "docker", "run", "-d", "--name", cname,
        "--network", NETWORK_NAME,
        f"--cpus={cpus}", f"--memory={memory}",
        "--ulimit", "nofile=65536:65536",
        tag,
    ])
    try:
        # Poll from loadgen container (note: includes loadgen container start if we wait after docker run;
        # so we measure server readiness via a tiny pre-started or host-timed probe — let's measure
        # inside-network readiness cleanly by launching poller in parallel with container start!)
        cold_ms = None
        # Do a clean dedicated cold-start measurement below after stopping; first wait ready now:
        _ = wait_cold_start_ms(cname, timeout_s=30.0)
        verify = verify_endpoints(cname)
        if not verify["ok"]:
            raise RuntimeError(f"Endpoint verification failed for {name}: {verify}")
        print(f"  Endpoints verified: OK")

        time.sleep(0.5)
        idle_rss_bytes = container_mem_bytes(cname)
        print(f"  Idle container RSS: {idle_rss_bytes / (1024*1024):.2f} MiB")

        # Dedicated warm-up pass for JIT-based stacks (Java C2 + Spid3r VM-JIT) so all engines run hot
        if name != "spid3r-aot":
            print(f"  Running 3s JIT warmup pass for {name}...")
            _ = run_loadgen(cname, ["--method", "GET", "--path", "/plaintext", "--conns", "32", "--threads", "2"], duration=2, warmup=1)
            _ = run_loadgen(cname, ["--method", "GET", "--path", "/json", "--conns", "32", "--threads", "2"], duration=1, warmup=0)

        wl_results: dict[str, Any] = {}
        peak_rss_bytes = idle_rss_bytes
        for wname, wargs in WORKLOADS:
            data = run_loadgen(cname, wargs, duration=duration, warmup=warmup)
            rss_now = container_mem_bytes(cname)
            if rss_now > peak_rss_bytes:
                peak_rss_bytes = rss_now
            data["rss_mib"] = round(rss_now / (1024 * 1024), 2)
            wl_results[wname] = data
            print(
                f"  {wname:22s}: {data['rps']:10.1f} req/s | "
                f"p50={data['p50_ms']:6.3f}ms p95={data['p95_ms']:6.3f}ms p99={data['p99_ms']:6.3f}ms | "
                f"err={data['errors']} other={data['status_other']} | RSS={data['rss_mib']:.1f} MiB"
            )

        idle_probe = run_idle_probe(cname, idle_conns=300, probes=20)
        print(
            f"  idle_300_probe        : opened={idle_probe.get('idle_opened')}/300 "
            f"probes={idle_probe.get('probes_ok')}/{idle_probe.get('probes_total')} "
            f"p50={idle_probe.get('probe_p50_ms')}ms max={idle_probe.get('probe_max_ms')}ms "
            f"wake={idle_probe.get('wake_ok')}"
        )

        # Verify debian:trixie-slim package hygiene on spid3r-aot
        slim_audit = None
        if name == "spid3r-aot":
            audit_res = run([
                "docker", "exec", cname, "sh", "-c",
                "dpkg-query -W -f='${Package}\\n' 2>/dev/null | grep -Ei 'llvm|clang|rust|cargo' || echo CLEAN_ZERO_TOOLCHAIN"
            ], check=False)
            slim_audit = audit_res.stdout.strip()
            print(f"  debian:trixie-slim audit: {slim_audit}")
    finally:
        run(["docker", "rm", "-f", cname], check=False)

    # Accurate cold-start measurement:
    # 1) container_cold_start_ms: docker run -d -> first HTTP 200 OK
    # 2) proc_start_ms: container process start (Inspect State.StartedAt) -> first HTTP 200 OK
    cold_cname = f"bench-cold-{name}"
    run(["docker", "rm", "-f", cold_cname], check=False)
    import socket
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        host_port = s.getsockname()[1]

    t_c0 = time.perf_counter()
    run([
        "docker", "run", "-d", "--name", cold_cname,
        "-p", f"127.0.0.1:{host_port}:8080",
        f"--cpus={cpus}", f"--memory={memory}",
        tag,
    ])
    t_started = time.perf_counter()
    proc_ms = None
    try:
        import urllib.request
        deadline = time.perf_counter() + 30.0
        while time.perf_counter() < deadline:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{host_port}/health", timeout=0.3) as r:
                    if r.status == 200:
                        t_ok = time.perf_counter()
                        cold_ms = round((t_ok - t_c0) * 1000.0, 1)
                        proc_ms = round((t_ok - t_started) * 1000.0, 1)
                        break
            except Exception:
                pass
            time.sleep(0.005)
    finally:
        run(["docker", "rm", "-f", cold_cname], check=False)
    print(f"  Cold-start to first HTTP 200 OK: container={cold_ms} ms | post-start={proc_ms} ms")

    return {
        "name": name,
        "image": tag,
        "cpus": cpus,
        "memory": memory,
        "cold_start_ms": cold_ms,
        "proc_start_ms": proc_ms,
        "idle_rss_mib": round(idle_rss_bytes / (1024 * 1024), 2),
        "peak_rss_mib": round(peak_rss_bytes / (1024 * 1024), 2),
        "endpoints_verified": verify["ok"],
        "slim_audit": slim_audit,
        "workloads": wl_results,
        "idle_300_probe": idle_probe,
    }


def capture_spid3r_syscall_profile(cpus: str, memory: str) -> dict[str, Any]:
    """Capture strace -f -c syscall breakdown of Spid3r AOT under KA and NO-KA load inside Docker."""
    print("\n=== Capturing Spid3r AOT Linux Syscall Profile (strace -f -c) ===")
    stage_bin = (SUITE_DIR / "spid3r" / ".stage" / "spid3r_bench_aot").as_posix()
    profile: dict[str, Any] = {}
    for mode, flags in [
        ("ka_c32", "--method GET --path /plaintext --conns 32 --threads 2 --duration 2 --warmup 1"),
        ("json_c32", "--method GET --path /json --conns 32 --threads 2 --duration 2 --warmup 1"),
        ("noka_c32", "--method GET --path /plaintext --conns 32 --threads 2 --noka --duration 2 --warmup 1"),
    ]:
        script = (
            "set -e; "
            "PORT=18080 strace -f -c -o /tmp/st.txt /tmp/srv >/dev/null 2>&1 & "
            "SPID=$!; "
            "sleep 0.4; "
            f"/usr/local/bin/bench_http --host 127.0.0.1 --port 18080 {flags} > /tmp/load.json; "
            "python3 -c \"import os, signal, glob; [os.kill(int(p.split('/')[2]), signal.SIGTERM) for p in glob.glob('/proc/[0-9]*/cmdline') if b'/tmp/srv' in open(p,'rb').read()]\" 2>/dev/null || true; "
            "wait $SPID 2>/dev/null || true; "
            "echo '===LOAD==='; cat /tmp/load.json; "
            "echo '===STRACE==='; head -n 25 /tmp/st.txt"
        )
        res = run([
            "docker", "run", "--rm",
            f"--cpus={cpus}", f"--memory={memory}",
            "--cap-add=SYS_PTRACE",
            "-v", f"{stage_bin}:/tmp/srv:ro",
            "--entrypoint", "bash",
            LOADGEN_IMAGE, "-lc", script,
        ], check=False)
        out = res.stdout
        load_data = {}
        strace_lines = []
        if "===LOAD===" in out and "===STRACE===" in out:
            part_load, part_st = out.split("===STRACE===", 1)
            load_json = part_load.split("===LOAD===", 1)[1].strip()
            try:
                load_data = json.loads(load_json)
            except Exception:
                pass
            strace_lines = [l.rstrip() for l in part_st.strip().splitlines()[:18]]
        profile[mode] = {"load": load_data, "strace_top": strace_lines}
        print(f"  [{mode}] load={load_data.get('rps', 0)} req/s | top syscalls captured: {len(strace_lines)} lines")
    return profile


def write_reports(round_name: str, report: dict[str, Any]) -> None:
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    json_path = RESULTS_DIR / f"{round_name}.json"
    csv_path = RESULTS_DIR / f"{round_name}.csv"
    md_path = RESULTS_DIR / f"{round_name}.md"

    json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    # Flat CSV
    rows = []
    for st in report["stacks"]:
        img_mib = report["build"].get(st["name"], {}).get("image_mib", 0)
        for wname, w in st["workloads"].items():
            rows.append({
                "stack": st["name"],
                "workload": wname,
                "rps": w["rps"],
                "p50_ms": w["p50_ms"],
                "p95_ms": w["p95_ms"],
                "p99_ms": w["p99_ms"],
                "max_ms": w["max_ms"],
                "errors": w["errors"],
                "rss_mib": w["rss_mib"],
                "idle_rss_mib": st["idle_rss_mib"],
                "cold_start_ms": st["cold_start_ms"],
                "image_mib": img_mib,
            })
    if rows:
        with csv_path.open("w", newline="", encoding="utf-8") as f:
            writer = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
            writer.writeheader()
            writer.writerows(rows)

    # Markdown summary table
    lines = [
        f"# Spid3r vs Java Docker Benchmark Report — `{round_name}`",
        "",
        f"- **Timestamp (UTC):** `{report['timestamp_utc']}`",
        f"- **Container Limits:** `--cpus={report['cpus']}` · `--memory={report['memory']}` · `duration={report['duration_s']}s` · `warmup={report['warmup_s']}s`",
        "",
        "## Footprint, Cold-Start & Image Size",
        "",
        "| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |",
        "|---|---:|---:|---:|---:|---:|---:|:---:|",
    ]
    for st in report["stacks"]:
        img_mib = report["build"].get(st["name"], {}).get("image_mib", 0)
        ip = st.get("idle_300_probe", {})
        lines.append(
            f"| **{st['name']}** | {img_mib:.1f} | {st.get('proc_start_ms', '-')} | {st['cold_start_ms']} | {st['idle_rss_mib']:.2f} | "
            f"{st['peak_rss_mib']:.2f} | {ip.get('probe_p50_ms', '-')} | {ip.get('wake_ok', '-')} |"
        )

    lines += [
        "",
        "## Throughput (req/s) Across All 9 Workloads",
        "",
        "| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for st in report["stacks"]:
        w = st["workloads"]
        cols = [
            f"{w[k]['rps']:,.0f}" if k in w else "-"
            for k, _ in WORKLOADS
        ]
        lines.append(f"| **{st['name']}** | " + " | ".join(cols) + " |")

    lines += [
        "",
        "## Tail Latency p99 (ms)",
        "",
        "| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    lat_keys = ["plaintext_ka_c64", "plaintext_pipe16_c64", "json_ka_c64", "users_param_c64", "echo_json_post_c64", "compute_fib28_c32", "noka_c32"]
    for st in report["stacks"]:
        w = st["workloads"]
        cols = [f"{w[k]['p99_ms']:.3f}" if k in w else "-" for k in lat_keys]
        lines.append(f"| **{st['name']}** | " + " | ".join(cols) + " |")

    if report.get("spid3r_syscall_profile"):
        lines += ["", "## Spid3r AOT Linux Syscall Profile (`strace -f -c`)", ""]
        for mode, pdata in report["spid3r_syscall_profile"].items():
            lines.append(f"### `{mode}` (`{pdata.get('load', {}).get('rps', 0):,.1f} req/s` under strace)")
            lines.append("```text")
            lines.extend(pdata.get("strace_top", []))
            lines.append("```")

    md_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"\n[report] Wrote:\n  - {json_path}\n  - {csv_path}\n  - {md_path}")


def main() -> int:
    ap = argparse.ArgumentParser(description="Run Spid3r vs Java Docker Benchmark Suite")
    ap.add_argument("--stacks", default=",".join(n for n, _ in STACKS), help="Comma-separated stack list")
    ap.add_argument("--cpus", default="8", help="Docker --cpus limit for each server container")
    ap.add_argument("--memory", default="1g", help="Docker --memory limit for each server container")
    ap.add_argument("--duration", type=int, default=5, help="Measurement duration per workload (seconds)")
    ap.add_argument("--warmup", type=int, default=1, help="Warmup duration per workload (seconds)")
    ap.add_argument("--round", default="round0_baseline", help="Result artifact base filename")
    ap.add_argument("--rebuild-rust", action="store_true", help="Force cargo rebuild of Linux spid3r binary & staticlib")
    ap.add_argument("--skip-build", action="store_true", help="Skip docker builds and reuse existing images")
    ap.add_argument("--skip-profile", action="store_true", help="Skip strace syscall profiling")
    args = ap.parse_args()

    selected = [s.strip() for s in args.stacks.split(",") if s.strip()]
    ensure_network()

    build_meta: dict[str, Any] = {}
    if not args.skip_build:
        build_meta = build_docker_images(selected, rebuild_rust=args.rebuild_rust)
    else:
        for name, tag in STACKS:
            if name in selected:
                size_out = run(["docker", "image", "inspect", tag, "--format", "{{.Size}}"]).stdout.strip()
                build_meta[name] = {
                    "image": tag,
                    "image_bytes": int(size_out),
                    "image_mib": round(int(size_out) / (1024 * 1024), 2),
                }

    stack_results = []
    for name, tag in STACKS:
        if name not in selected:
            continue
        stack_results.append(
            benchmark_stack(name, tag, cpus=args.cpus, memory=args.memory, duration=args.duration, warmup=args.warmup)
        )

    syscall_prof = None
    if not args.skip_profile and "spid3r-aot" in selected:
        syscall_prof = capture_spid3r_syscall_profile(cpus=args.cpus, memory=args.memory)

    report = {
        "round": args.round,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "cpus": args.cpus,
        "memory": args.memory,
        "duration_s": args.duration,
        "warmup_s": args.warmup,
        "build": build_meta,
        "stacks": stack_results,
        "spid3r_syscall_profile": syscall_prof,
    }
    write_reports(args.round, report)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
