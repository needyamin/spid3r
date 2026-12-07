#!/usr/bin/env python3
"""Orchestrator for Spid3r Stdlib Real-Server Docker Lab (Phase 0-7).

Builds Spid3r inside the Linux container, brings up the real server topology
(PostgreSQL 16, MySQL 8.4, MariaDB 11, Nginx, Mailpit, vsftpd, Caddy, PHP 8.3,
Toxiproxy), executes every .matrix suite across tree / vm / aot, and captures
exit codes, wall time, Peak RSS, stdout/stderr into JSON + Markdown reports.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

LAB_DIR = Path(__file__).resolve().parent
CERTS_DIR = LAB_DIR / "certs"
SUITES_DIR = LAB_DIR / "suites"
RESULTS_DIR = LAB_DIR / "results"
COMPOSE_FILE = LAB_DIR / "docker-compose.yml"


def run_cmd(cmd: list[str], *, cwd: Path | None = None, env: dict | None = None, check: bool = True) -> subprocess.CompletedProcess:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def check_docker_daemon() -> str:
    proc = run_cmd(["docker", "info", "--format", "{{.ServerVersion}} ({{.OSType}}/{{.Architecture}})"], check=False)
    if proc.returncode != 0:
        raise SystemExit(
            "ERROR: Docker Linux daemon is not reachable. Start Docker Desktop first.\n"
            f"Detail: {proc.stderr.strip() or proc.stdout.strip()}"
        )
    return proc.stdout.strip()


def ensure_certs(force: bool = False) -> None:
    CERTS_DIR.mkdir(parents=True, exist_ok=True)
    if not force and (CERTS_DIR / "ca.crt").is_file() and (CERTS_DIR / "vsftpd.pem").is_file():
        print("[lab] Using existing ephemeral TLS certs in certs/")
        return
    force_flag = "1" if force else "0"
    if os.name == "posix" and shutil.which("openssl") and shutil.which("sh"):
        print("[lab] Generating ephemeral TLS PKI via host openssl...")
        run_cmd(["sh", str(CERTS_DIR / "gen_certs.sh"), str(CERTS_DIR), force_flag])
        return
    print("[lab] Generating ephemeral TLS PKI via alpine:3.20 + openssl...")
    run_cmd([
        "docker", "run", "--rm",
        "-v", f"{CERTS_DIR}:/certs",
        "alpine:3.20",
        "sh", "-c", f"apk add --no-cache openssl >/dev/null && sh /certs/gen_certs.sh /certs {force_flag}",
    ])


def compose_cmd(*args: str, env: dict | None = None, check: bool = True) -> subprocess.CompletedProcess:
    return run_cmd(
        ["docker", "compose", "-f", str(COMPOSE_FILE), *args],
        cwd=LAB_DIR,
        env=env,
        check=check,
    )


def ensure_spid3r_built(engines: list[str], skip_build: bool = False) -> None:
    # Trust ephemeral Lab CA inside spid3r-runner so OS native-tls verifies real certs
    compose_cmd(
        "exec", "-T", "spid3r-runner", "sh", "-c",
        "cp /certs/ca.crt /usr/local/share/ca-certificates/spid3r-lab-ca.crt && update-ca-certificates >/dev/null 2>&1"
    )
    if skip_build:
        chk = compose_cmd("exec", "-T", "spid3r-runner", "test", "-x", "/usr/local/bin/spid3r", check=False)
        if chk.returncode == 0:
            print("[lab] Reusing existing /usr/local/bin/spid3r inside spid3r-runner.")
            return

    features = "native,tls" if "aot" in engines else "tls"
    targets = "--lib --bin spid3r" if "aot" in engines else "--bin spid3r"
    print(f"[lab] Building spid3r inside Linux container (--no-default-features --features {features} {targets})...")
    t0 = time.monotonic()
    compose_cmd(
        "exec", "-T", "spid3r-runner", "sh", "-c",
        f"cargo build --release --no-default-features --features {features} {targets} "
        "&& cp /cargo-target/release/spid3r /usr/local/bin/spid3r.new "
        "&& chmod +x /usr/local/bin/spid3r.new "
        "&& mv -f /usr/local/bin/spid3r.new /usr/local/bin/spid3r"
    )
    print(f"[lab] Built /usr/local/bin/spid3r in {time.monotonic() - t0:.1f}s.")


def parse_max_rss_kb(stderr_text: str) -> int | None:
    m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr_text)
    return int(m.group(1)) if m else None


def run_suite_engine(suite_file: Path, engine: str) -> dict:
    rel_suite = f"/workspace/tools/docker/stdlib_lab/suites/{suite_file.name}"
    stem = suite_file.stem
    if engine in ("tree", "vm"):
        inner_cmd = f"/usr/bin/time -v /usr/local/bin/spid3r run --engine {engine} {rel_suite}"
    elif engine == "aot":
        bin_path = f"/tmp/aot_{stem}"
        inner_cmd = (
            f"rm -f {bin_path} && "
            f"SPID3R_LIB_DIR=/cargo-target/release /usr/local/bin/spid3r build {rel_suite} -o {bin_path} && "
            f"/usr/bin/time -v {bin_path}"
        )
    else:
        raise ValueError(f"Unsupported engine: {engine}")

    t0 = time.monotonic()
    proc = compose_cmd(
        "exec", "-T", "spid3r-runner", "sh", "-c", inner_cmd,
        check=False,
    )
    wall_ms = round((time.monotonic() - t0) * 1000.0, 1)
    max_rss_kb = parse_max_rss_kb(proc.stderr)

    # Strip /usr/bin/time verbose block from concise error preview
    err_lines = [
        line for line in proc.stderr.splitlines()
        if not line.startswith("\t") and "Command exited with non-zero status" not in line
    ]
    return {
        "suite": suite_file.name,
        "engine": engine,
        "passed": proc.returncode == 0,
        "exit_code": proc.returncode,
        "wall_ms": wall_ms,
        "max_rss_kb": max_rss_kb,
        "stdout": proc.stdout.strip(),
        "stderr": "\n".join(err_lines).strip(),
    }


def write_failures_markdown(report: dict, out_path: Path) -> None:
    lines = [
        "# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)",
        "",
        f"- **Generated (UTC):** `{report['timestamp_utc']}`",
        f"- **Docker Engine:** `{report['docker']}`",
        f"- **Engines Tested:** `{', '.join(report['engines'])}`",
        f"- **Summary:** **{report['passed']} / {report['total']}** passed, **{report['failed']}** failed",
        "",
        "## Per-Suite Results",
        "",
        "| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |",
        "|---|---|---|---:|---:|---:|---|",
    ]
    for r in report["results"]:
        status = "PASS" if r["passed"] else "FAIL"
        rss = str(r["max_rss_kb"]) if r["max_rss_kb"] is not None else "-"
        detail_src = r["stdout"] if r["passed"] else (r["stderr"] or r["stdout"])
        first_line = (detail_src.splitlines()[-1] if detail_src else "").replace("|", "\\|")[:120]
        lines.append(
            f"| `{r['suite']}` | `{r['engine']}` | **{status}** | {r['exit_code']} | {r['wall_ms']} | {rss} | `{first_line}` |"
        )

    failures = [r for r in report["results"] if not r["passed"]]
    if failures:
        lines.extend(["", "## Exact Recorded Real-Server Failures", ""])
        for f in failures:
            lines.append(f"### `{f['suite']}` (`{f['engine']}`, exit `{f['exit_code']}`)")
            lines.append("```text")
            if f["stdout"]:
                lines.append("STDOUT:")
                lines.append(f["stdout"])
            if f["stderr"]:
                lines.append("STDERR:")
                lines.append(f["stderr"])
            lines.append("```")
            lines.append("")

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Run Spid3r Stdlib Real-Server Docker Lab suites.")
    parser.add_argument("--engines", default="tree,vm,aot", help="Comma-separated engines (tree,vm,aot)")
    parser.add_argument("--suite", default="", help="Optional substring filter for suite filename")
    parser.add_argument("--out", default=str(RESULTS_DIR / "baseline.json"), help="JSON output report path")
    parser.add_argument("--failures-md", default=str(RESULTS_DIR / "baseline_failures.md"), help="Markdown report path")
    parser.add_argument("--regen-certs", action="store_true", help="Force regenerate ephemeral TLS certs")
    parser.add_argument("--skip-build", action="store_true", help="Reuse existing /usr/local/bin/spid3r in container")
    parser.add_argument("--keep-up", action="store_true", help="Leave Docker Compose stack running after test")
    parser.add_argument("--ci", action="store_true", help="CI mode: non-interactive logs, GitHub error annotations, guaranteed compose teardown")
    parser.add_argument("--down", action="store_true", help="Tear down Docker Compose stack and exit")
    args = parser.parse_args()

    if args.ci:
        os.environ["COMPOSE_ANSI"] = "never"

    docker_info = check_docker_daemon()
    if args.down:
        compose_cmd("down", "-v", check=False)
        print("[lab] Stack torn down.")
        return 0

    engines = [e.strip() for e in args.engines.split(",") if e.strip()]
    ensure_certs(force=args.regen_certs)

    env = os.environ.copy()
    env["SPID3R_DOCKERFILE"] = "Dockerfile.spid3r-aot" if "aot" in engines else "Dockerfile.spid3r-vm"
    if args.ci:
        env["COMPOSE_ANSI"] = "never"

    try:
        print("[lab] Starting Docker Compose real-server topology (waiting for healthchecks)...")
        compose_cmd("up", "-d", "--build", "--wait", env=env)
        ensure_spid3r_built(engines, skip_build=args.skip_build)

        suites = sorted(SUITES_DIR.glob("*.matrix"))
        if args.suite:
            suites = [s for s in suites if args.suite in s.name]
        if not suites:
            raise SystemExit(f"No matching .matrix suites found in {SUITES_DIR}")

        results: list[dict] = []
        for suite in suites:
            for eng in engines:
                res = run_suite_engine(suite, eng)
                tag = "PASS" if res["passed"] else "FAIL"
                print(f"[{tag}] {suite.name} ({eng}) exit={res['exit_code']} wall={res['wall_ms']}ms rss={res['max_rss_kb']}KB")
                if args.ci and not res["passed"]:
                    tail = (res["stderr"] or res["stdout"] or "failed").strip().splitlines()[-1]
                    print(f"::error file=tools/docker/stdlib_lab/suites/{suite.name}::[{eng}] exit={res['exit_code']}: {tail}")
                results.append(res)

        passed = sum(1 for r in results if r["passed"])
        failed = len(results) - passed
        report = {
            "timestamp_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "docker": docker_info,
            "engines": engines,
            "total": len(results),
            "passed": passed,
            "failed": failed,
            "results": results,
        }

        out_json = Path(args.out)
        out_json.parent.mkdir(parents=True, exist_ok=True)
        out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.failures_md:
            write_failures_markdown(report, Path(args.failures_md))

        print(f"[lab] Report written to {out_json} ({passed}/{len(results)} passed, {failed} failed).")
        return 0 if failed == 0 else 1
    finally:
        if not args.keep_up:
            compose_cmd("down", "-v" if args.ci else "--remove-orphans", check=False)


if __name__ == "__main__":
    sys.exit(main())
