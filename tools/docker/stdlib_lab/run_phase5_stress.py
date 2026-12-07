#!/usr/bin/env python3
"""Phase 5 Strict Cgroup & Live-Restart Chaos Verification Runner.

Tests:
  1. Strict 64 MiB / 2 vCPU (swap disabled) cgroup cap running AOT full-stack soak
     (HTTP + Postgres 16 + SQLite + Sessions + Middleware + 32-worker DB pool + 64 WS + 100K GC churn).
  2. Strict 64 MiB / 2 vCPU (swap disabled) cgroup cap running AOT Toxiproxy chaos + security battery.
  3. Strict 128 MiB / 4 vCPU (swap disabled) cgroup cap running VM full-stack soak.
  4. Live `docker compose restart postgres` mid-traffic DbPool auto-recovery test.
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
from pathlib import Path
import re
import subprocess
import sys
import time

LAB_DIR = Path(__file__).resolve().parent
CERTS_DIR = LAB_DIR / "certs"
RESULTS_DIR = LAB_DIR / "results"
COMPOSE_FILE = LAB_DIR / "docker-compose.yml"
REPO_ROOT = LAB_DIR.parent.parent.parent

LIVE_RESTART_SCRIPT = r'''
import "db";

fn main() {
    let dsn = "postgres://spid3r:spid3r_pass@postgres:5432/spid3r?sslmode=disable";
    let pool = db_pool(dsn, map("min_size", 2, "max_size", 4, "timeout_ms", 1500)).unwrap();
    let r0 = pool.query("SELECT 7 AS ok").unwrap();
    assert_eq(r0[0]["ok"], 7);
    write_file("/tmp/p5_restart_ready", "ready");
    println("BEFORE_OK");

    let saw_err = false;
    let recovered = false;
    let t_rec_start = 0;
    let rec_ms = -1;
    let i = 0;
    while i < 200 {
        let r = pool.query("SELECT 7 AS ok");
        if r.is_err() {
            if not saw_err {
                saw_err = true;
                t_rec_start = now_ms();
                println("SAW_TRANSIENT_ERR: " + r.unwrap_err());
            }
        } else {
            if saw_err {
                rec_ms = now_ms() - t_rec_start;
                recovered = true;
                break;
            }
        }
        sleep_ms(150);
        i = i + 1;
    }
    pool.close();
    assert_eq(saw_err, true);
    assert_eq(recovered, true);
    println("OK_LIVE_RESTART_RECOVERED (" + string(rec_ms) + "ms)");
}
'''


def run_cmd(cmd: list[str], *, cwd: Path | None = None, check: bool = True, timeout: int = 180) -> subprocess.CompletedProcess:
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


def compose(*args: str, check: bool = True, timeout: int = 180) -> subprocess.CompletedProcess:
    return run_cmd(["docker", "compose", "-f", str(COMPOSE_FILE), *args], cwd=LAB_DIR, check=check, timeout=timeout)


def parse_max_rss_kb(stderr_text: str) -> int | None:
    m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr_text)
    return int(m.group(1)) if m else None


def get_network_and_volume() -> tuple[str, str]:
    net = run_cmd(
        ["docker", "inspect", "-f", "{{range $k,$v := .NetworkSettings.Networks}}{{$k}}{{end}}",
         compose("ps", "-q", "spid3r-runner").stdout.strip()]
    ).stdout.strip()
    vol = run_cmd(
        ["docker", "inspect", "-f", "{{range .Mounts}}{{if eq .Destination \"/cargo-target\"}}{{.Name}}{{end}}{{end}}",
         compose("ps", "-q", "spid3r-runner").stdout.strip()]
    ).stdout.strip()
    return net, vol


def run_cgroup_check(name: str, mem: str, cpus: str, net: str, vol: str, inner_cmd: str) -> dict:
    t0 = time.monotonic()
    cmd = [
        "docker", "run", "--rm",
        "--network", net,
        f"--memory={mem}",
        f"--memory-swap={mem}",
        f"--cpus={cpus}",
        "-v", f"{vol}:/cargo-target:ro",
        "-v", f"{CERTS_DIR}:/certs:ro",
        "-v", f"{REPO_ROOT}:/workspace:ro",
        "-e", "SSL_CERT_FILE=/certs/ca.crt",
        "spid3r-eval-linux:latest",
        "sh", "-c", f"/usr/bin/time -v {inner_cmd}",
    ]
    proc = run_cmd(cmd, check=False, timeout=180)
    wall_ms = round((time.monotonic() - t0) * 1000.0, 1)
    rss_kb = parse_max_rss_kb(proc.stderr)
    status = "PASS" if proc.returncode == 0 else "FAIL"
    print(f"[cgroup {mem}/{cpus}vCPU] [{status}] {name} exit={proc.returncode} wall={wall_ms}ms rss={rss_kb}KB")
    if proc.returncode != 0:
        print("STDOUT:", proc.stdout[-800:])
        print("STDERR:", proc.stderr[-800:])
    return {
        "name": name,
        "memory_cap": mem,
        "cpus": cpus,
        "swap_disabled": True,
        "status": status,
        "exit_code": proc.returncode,
        "oom_killed": proc.returncode == 137,
        "wall_ms": wall_ms,
        "max_rss_kb": rss_kb,
        "stdout_tail": proc.stdout[-1000:],
        "stderr_tail": proc.stderr[-1000:],
    }


def main() -> int:
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    print("[p5] Ensuring Docker Compose lab is up...")
    compose("up", "-d")
    # Ensure Lab CA trusted inside spid3r-runner
    compose(
        "exec", "-T", "spid3r-runner", "sh", "-c",
        "cp /certs/ca.crt /usr/local/share/ca-certificates/spid3r-lab-ca.crt && update-ca-certificates >/dev/null 2>&1"
    )
    # Build AOT binaries into shared /cargo-target/p5_bins/
    print("[p5] Compiling Phase 5 AOT binaries (soak, chaos, live-restart)...")
    restart_src_host = RESULTS_DIR / "p5_live_restart.matrix"
    restart_src_host.write_text(LIVE_RESTART_SCRIPT, encoding="utf-8")
    compose(
        "exec", "-T", "spid3r-runner", "sh", "-c",
        "mkdir -p /cargo-target/p5_bins && "
        "SPID3R_LIB_DIR=/cargo-target/release /cargo-target/release/spid3r build "
        "/workspace/tools/docker/stdlib_lab/suites/12_soak_full_stack.matrix -o /cargo-target/p5_bins/soak_aot && "
        "SPID3R_LIB_DIR=/cargo-target/release /cargo-target/release/spid3r build "
        "/workspace/tools/docker/stdlib_lab/suites/13_chaos_toxiproxy_security.matrix -o /cargo-target/p5_bins/chaos_aot && "
        "SPID3R_LIB_DIR=/cargo-target/release /cargo-target/release/spid3r build "
        "/workspace/tools/docker/stdlib_lab/results/p5_live_restart.matrix -o /cargo-target/p5_bins/restart_aot"
    )

    net, vol = get_network_and_volume()
    print(f"[p5] Using network={net}, volume={vol}")

    checks: list[dict] = []
    # 1. 64 MiB / 2 vCPU (swap disabled) — AOT full-stack soak
    checks.append(run_cgroup_check(
        "aot_soak_full_stack_64m", "64m", "2", net, vol, "/cargo-target/p5_bins/soak_aot"
    ))
    # 2. 64 MiB / 2 vCPU (swap disabled) — AOT Toxiproxy chaos + security battery
    checks.append(run_cgroup_check(
        "aot_chaos_security_64m", "64m", "2", net, vol, "/cargo-target/p5_bins/chaos_aot"
    ))
    # 3. 128 MiB / 4 vCPU (swap disabled) — VM full-stack soak
    checks.append(run_cgroup_check(
        "vm_soak_full_stack_128m", "128m", "4", net, vol,
        "/cargo-target/release/spid3r run --engine vm /workspace/tools/docker/stdlib_lab/suites/12_soak_full_stack.matrix"
    ))

    # 4. Live `docker compose restart postgres` mid-traffic DbPool recovery
    print("[p5] Running live `docker compose restart postgres` mid-traffic chaos test...")
    compose("exec", "-T", "spid3r-runner", "rm", "-f", "/tmp/p5_restart_ready")
    t0 = time.monotonic()
    worker = subprocess.Popen(
        ["docker", "compose", "-f", str(COMPOSE_FILE), "exec", "-T", "spid3r-runner", "/cargo-target/p5_bins/restart_aot"],
        cwd=str(LAB_DIR),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    # Wait for worker to signal ready
    ready = False
    for _ in range(50):
        chk = compose("exec", "-T", "spid3r-runner", "test", "-f", "/tmp/p5_restart_ready", check=False)
        if chk.returncode == 0:
            ready = True
            break
        time.sleep(0.1)
    if ready:
        print("[p5] Triggering live `docker compose restart postgres` mid-traffic...")
        compose("restart", "postgres")
    stdout, stderr = worker.communicate(timeout=60)
    wall_ms = round((time.monotonic() - t0) * 1000.0, 1)
    ok_restart = worker.returncode == 0 and "OK_LIVE_RESTART_RECOVERED" in stdout
    status = "PASS" if ok_restart else "FAIL"
    print(f"[chaos live-restart] [{status}] postgres_live_restart_recovery exit={worker.returncode} wall={wall_ms}ms")
    if not ok_restart:
        print("STDOUT:", stdout)
        print("STDERR:", stderr)
    checks.append({
        "name": "postgres_live_restart_recovery",
        "memory_cap": "unbounded",
        "cpus": "default",
        "swap_disabled": False,
        "status": status,
        "exit_code": worker.returncode,
        "oom_killed": False,
        "wall_ms": wall_ms,
        "max_rss_kb": None,
        "stdout_tail": stdout[-1000:],
        "stderr_tail": stderr[-1000:],
    })

    # Clean up temporary file
    restart_src_host.unlink(missing_ok=True)
    compose("down", "--remove-orphans", check=False)

    passed = sum(1 for c in checks if c["status"] == "PASS")
    failed = len(checks) - passed
    report = {
        "generated_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "summary": {"total": len(checks), "passed": passed, "failed": failed},
        "checks": checks,
    }
    (RESULTS_DIR / "phase5_stress.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    md = [
        "# Phase 5 Strict Cgroup & Live-Restart Stress Report",
        "",
        f"- **Generated (UTC):** `{report['generated_utc']}`",
        f"- **Summary:** **{passed} / {len(checks)}** passed, **{failed}** failed",
        "",
        "| Check | Memory Cap | vCPUs | Swap Off | Status | Exit | OOMKilled | Wall (ms) | Peak RSS (KB) |",
        "|---|---|---:|---|---|---:|---|---:|---:|",
    ]
    for c in checks:
        rss = str(c["max_rss_kb"]) if c["max_rss_kb"] is not None else "-"
        md.append(
            f"| `{c['name']}` | `{c['memory_cap']}` | `{c['cpus']}` | `{c['swap_disabled']}` | "
            f"**{c['status']}** | {c['exit_code']} | `{c['oom_killed']}` | {c['wall_ms']} | {rss} |"
        )
    (RESULTS_DIR / "phase5_stress.md").write_text("\n".join(md) + "\n", encoding="utf-8")
    print(f"[p5] Stress report written ({passed}/{len(checks)} passed, {failed} failed).")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
