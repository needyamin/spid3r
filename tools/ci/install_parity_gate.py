#!/usr/bin/env python3
"""16-point install-parity acceptance gate (plan1.html Phase 4 / H0).

Runs identically against a repository build (`target/debug/spid3r` or
`target/release/spid3r`) and against a freshly installed/extracted release
binary. Prints a structured pass/fail report with ISO-8601 UTC timestamp and
binary SHA-256 so release sign-off has an auditable install-verified receipt.

Usage:
    python3 tools/ci/install_parity_gate.py --bin /path/to/spid3r
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


class Gate:
    def __init__(self, bin_path: Path, scratch: Path) -> None:
        self.bin = str(bin_path)
        self.scratch = scratch
        self.isolated_ini = scratch / "isolated_spid3r.ini"
        self.isolated_ini.write_text("; isolated install-parity config\n", encoding="utf-8")
        self.results: list[tuple[str, bool, str]] = []

    def write(self, name: str, src: str) -> str:
        p = self.scratch / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(src, encoding="utf-8", newline="\n")
        return str(p)

    def run(
        self,
        args: list[str],
        *,
        env_extra: dict[str, str] | None = None,
        timeout: float = 20.0,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env["SPID3R_INI"] = str(self.isolated_ini)
        if env_extra:
            env.update(env_extra)
        return subprocess.run(
            [self.bin, *args],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            timeout=timeout,
        )

    def check(self, label: str, fn) -> None:
        t0 = time.monotonic()
        try:
            detail = fn() or "ok"
            dt = (time.monotonic() - t0) * 1000.0
            self.results.append((label, True, f"{detail} ({dt:.0f} ms)"))
        except Exception as exc:
            dt = (time.monotonic() - t0) * 1000.0
            self.results.append((label, False, f"{exc} ({dt:.0f} ms)"))


def run_16_point_matrix(g: Gate) -> None:
    # 1. Version & exit code contract
    def c01():
        r = g.run(["--version"])
        assert r.returncode == 0, f"rc={r.returncode} err={r.stderr}"
        ver_line = next(
            (ln.strip() for ln in r.stdout.splitlines() if ln.strip().startswith("Version")),
            r.stdout.strip().splitlines()[0] if r.stdout.strip() else "",
        )
        assert "spid3r" in r.stdout.lower(), f"unexpected version: {r.stdout!r}"
        return ver_line

    # 2. V1: strict string-to-bool cast across vm and tree
    def c02():
        p = g.write(
            "c02_v1.matrix",
            'fn main() {\n'
            '    assert_eq(bool("false"), false);\n'
            '    assert_eq(bool("TRUE"), true);\n'
            '    let threw = false;\n'
            '    try { let _ = bool("yes"); } catch e { threw = true; }\n'
            '    assert(threw);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        for eng in ("vm", "tree"):
            r = g.run(["run", "--engine", eng, p])
            assert r.returncode == 0 and r.stdout.strip() == "ok", f"{eng}: {r.stderr}"
        return "vm+tree strict bool(s)"

    # 3. V2: deadlock watchdog aborts despite armed repeating heartbeat timer
    def c03():
        p = g.write(
            "c03_v2.matrix",
            'fn main() {\n'
            '    let t = every_ms(50);\n'
            '    on_timer(t, fn(id) { let _ = id; });\n'
            '    let ch = channel();\n'
            '    ch.recv();\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p], timeout=12.0)
        assert r.returncode != 0, "expected deadlock abort"
        assert "deadlock" in r.stderr.lower(), f"expected deadlock msg: {r.stderr}"
        return "deadlock aborted despite timer"

    # 4. V3: spawned event_loop_run + on_timer fires without starvation
    def c04():
        p = g.write(
            "c04_v3.matrix",
            'fn main() {\n'
            '    let fired = atomic_int(0);\n'
            '    let h = spawn fn() {\n'
            '        let t = after_ms(20);\n'
            '        on_timer(t, fn(id) {\n'
            '            fired.fetch_add(1);\n'
            '            event_loop_stop();\n'
            '        });\n'
            '        event_loop_run();\n'
            '    };\n'
            '    h.join();\n'
            '    assert_eq(fired.load(), 1);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        for eng in ("vm", "tree"):
            r = g.run(["run", "--engine", eng, p])
            assert r.returncode == 0 and r.stdout.strip() == "ok", f"{eng}: {r.stderr}"
        return "vm+tree spawned event loop"

    # 5. V4: log_escape + ansi_strip + unsanitized-log-output lint (E1400)
    def c05():
        p = g.write(
            "c05_v4.matrix",
            'fn main() {\n'
            '    let raw = "a\\nb\\u{1b}[31mR\\u{1b}[0m";\n'
            '    assert_eq(log_escape(ansi_strip(raw)), "a\\\\nbR");\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        w = g.write("c05_warn.matrix", 'fn main() { let u = "x"; println("USER:", u); return 0; }\n')
        c = g.run(["check", "--json", w])
        assert c.returncode == 0 and ("E1400" in c.stdout or "unsanitized-log-output" in c.stdout), c.stdout
        return "log_escape + ansi_strip + E1400"

    # 6. V5: --budget charges heavy natives fatally
    def c06():
        p = g.write(
            "c06_v5.matrix",
            'fn main() {\n'
            '    let s = "a".repeat(60000000);\n'
            '    let _z = gzip_compress(s);\n'
            '    println("bypassed");\n'
            '    return 0;\n'
            '}\n',
        )
        for eng in ("vm", "tree"):
            r = g.run(["run", "--engine", eng, "--budget", "10", p])
            assert r.returncode == 1 and "execution budget exhausted" in r.stderr, f"{eng}: {r.stderr}"
        return "vm+tree budget enforced"

    # 7. V6: runtime.memory_limit_mb catches rapid retained allocations
    def c07():
        p = g.write(
            "c07_v6.matrix",
            'fn main() {\n'
            '    let xs = [];\n'
            '    try {\n'
            '        let i = 0;\n'
            '        while i < 20 { xs.push("A".repeat(4000000)); i += 1; }\n'
            '        return 1;\n'
            '    } catch e {\n'
            '        xs = null;\n'
            '        assert(string(e).contains("memory_limit_mb (32)"));\n'
            '        println("ok");\n'
            '        return 0;\n'
            '    }\n'
            '}\n',
        )
        for eng in ("vm", "tree"):
            r = g.run(
                ["run", "--engine", eng, p],
                env_extra={"SPID3R_RUNTIME_MEMORY_LIMIT_MB": "32"},
            )
            assert r.returncode == 0 and r.stdout.strip() == "ok", f"{eng}: {r.stderr}"
        return "vm+tree retained cap=32MB"

    # 8. V7: multi-task spawn burst capped under runtime.memory_limit_mb
    def c08():
        p = g.write(
            "c08_v7.matrix",
            'fn main() {\n'
            '    let bag = mutex([]);\n'
            '    let tasks = [];\n'
            '    let hits = atomic_int(0);\n'
            '    let i = 0;\n'
            '    try {\n'
            '        while i < 24 {\n'
            '            tasks.push(spawn fn() {\n'
            '                try {\n'
            '                    let b = "B".repeat(4000000);\n'
            '                    bag.with(fn(xs) { xs.push(b); return xs; });\n'
            '                } catch e {\n'
            '                    if string(e).contains("memory_limit_mb") { hits.fetch_add(1); }\n'
            '                }\n'
            '            });\n'
            '            i += 1;\n'
            '        }\n'
            '    } catch e {\n'
            '        bag.set(null);\n'
            '        if string(e).contains("memory_limit_mb") { hits.fetch_add(1); }\n'
            '    }\n'
            '    for t in tasks {\n'
            '        try { t.join(); } catch e { bag.set(null); if string(e).contains("memory_limit_mb") { hits.fetch_add(1); } }\n'
            '    }\n'
            '    bag.set(null);\n'
            '    assert(hits.load() > 0);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(
            ["run", "--engine", "vm", p],
            env_extra={"SPID3R_RUNTIME_MEMORY_LIMIT_MB": "32"},
        )
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "spawn burst capped"

    # 9. V8: __-prefixed map keys visible in display()/string()
    def c09():
        p = g.write(
            "c09_v8.matrix",
            'fn main() {\n'
            '    let s = string(map("__x", 1, "y", 2, "__secret", "top"));\n'
            '    assert_eq(s, "map{__x: 1, y: 2, __secret: top}");\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        for eng in ("vm", "tree"):
            r = g.run(["run", "--engine", eng, p])
            assert r.returncode == 0 and r.stdout.strip() == "ok", f"{eng}: {r.stderr}"
        return "vm+tree __keys visible"

    # 10. V9: bounded channel(n) backpressure & try_send
    def c10():
        p = g.write(
            "c10_v9.matrix",
            'fn main() {\n'
            '    let ch = channel(2);\n'
            '    assert_eq(ch.capacity(), 2);\n'
            '    assert_eq(ch.try_send(1), true);\n'
            '    assert_eq(ch.try_send(2), true);\n'
            '    assert_eq(ch.try_send(3), false);\n'
            '    assert_eq(ch.recv(), 1);\n'
            '    assert_eq(ch.try_send(3), true);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "bounded channel(2) + try_send"

    # 11. V10: Windows reserved DOS device names rejected as err(...)
    def c11():
        p = g.write(
            "c11_v10.matrix",
            'fn main() {\n'
            '    assert(write_file("com1", "x").is_err());\n'
            '    assert(write_file("CON.txt", "x").is_err());\n'
            '    assert(file_open("nul", "w").is_err());\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "com1/CON.txt/nul rejected"

    # 12. V11: write_csv formula sanitization opt-in
    def c12():
        out_csv = str((g.scratch / "c12.csv")).replace("\\", "/")
        p = g.write(
            "c12_v11.matrix",
            f'fn main() {{\n'
            f'    assert(write_csv("{out_csv}", ["a", "n"], [["=SUM(A1)", -5]], map("sanitize", true)).is_ok());\n'
            f'    let txt = read_file("{out_csv}").unwrap();\n'
            f'    assert(txt.contains("\'=SUM(A1),-5"));\n'
            f'    println("ok");\n'
            f'    return 0;\n'
            f'}}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "CSV sanitize=true"

    # 13. R9-3: mutex.query(fn) read-only & E1401 lint
    def c13():
        p = g.write(
            "c13_r9_3.matrix",
            'fn main() {\n'
            '    let m = mutex([1, 2, 3]);\n'
            '    assert_eq(m.query(fn(xs) { return xs.len(); }), 3);\n'
            '    assert_eq(m.query(fn(xs) { return xs[2]; }), 3);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        w = g.write(
            "c13_warn.matrix",
            'fn main() { let m = mutex([1, 2]); let _ = m.with(fn(xs) { return xs.len(); }); return 0; }\n',
        )
        c = g.run(["check", "--json", w])
        assert c.returncode == 0 and ("E1401" in c.stdout or "mutex-with-type-mismatch" in c.stdout), c.stdout
        return "mutex.query + E1401"

    # 14. R9-5 + LANG-F3: ring_buffer cap & str.byte_len()
    def c14():
        p = g.write(
            "c14_r9_5.matrix",
            'fn main() {\n'
            '    let err = false;\n'
            '    try { let _ = ring_buffer(9223372036854775807); } catch e { err = true; }\n'
            '    assert(err);\n'
            '    assert_eq(len("hi🚀"), 3);\n'
            '    assert_eq("hi🚀".byte_len(), 6);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "ring_buffer cap + byte_len"

    # 15. BUG-37 + BUG-42 + BUG-43 + LANG-F2
    def c15():
        chain = "".join(f'\n        .handler("/r{i}", fn(x) {{ return x; }})' for i in range(40))
        lib = g.write("LibMod.matrix", "public fn list() { return [1]; }\n")
        p = g.write(
            "c15_compiler.matrix",
            'import "LibMod" as lm;\n'
            'class App {\n'
            '    public fn handler(self, _path, _cb) { return self; }\n'
            '    public fn ping(self) -> string { return "ok"; }\n'
            '}\n'
            'fn main() {\n'
            '    let app = App()' + chain + ';\n'
            '    let v = if true { if false { "no" } else { app.ping() } } else { "bad" };\n'
            '    assert_eq(v, "ok");\n'
            '    assert_eq(lm.list().len(), 1);\n'
            '    println("ok");\n'
            '    return 0;\n'
            '}\n',
        )
        c1 = g.run(["check", "--deny-warnings", lib])
        assert c1.returncode == 0, c1.stderr
        c2 = g.run(["check", "--deny-warnings", p])
        assert c2.returncode == 0, c2.stderr
        r = g.run(["run", "--engine", "vm", p])
        assert r.returncode == 0 and r.stdout.strip() == "ok", r.stderr
        return "40-chain + self + lib shadow + nested if"

    # 16. check --json always-emit + sandbox denial + exit code contract
    def c16():
        p = g.write("c16_clean.matrix", 'fn main() { println("hi"); return 0; }\n')
        c = g.run(["check", "--json", p])
        assert c.returncode == 0, c.stderr
        parsed = json.loads(c.stdout)
        assert isinstance(parsed, dict) and parsed.get("ok") is True, c.stdout
        sb = g.write("c16_sb.matrix", 'fn main() { let _ = read_file("nope.txt"); return 0; }\n')
        sr = g.run(["run", "--sandbox", sb])
        assert sr.returncode == 1 and "sandboxed" in sr.stderr.lower(), sr.stderr
        bad = g.run(["run", "--nonexistent-flag-xyz"])
        assert bad.returncode == 2, f"expected usage exit 2, got {bad.returncode}"
        return "check --json + sandbox + exit codes"

    checks = [
        ("01 version", c01),
        ("02 V1 strict bool(s)", c02),
        ("03 V2 deadlock watchdog", c03),
        ("04 V3 spawned event loop", c04),
        ("05 V4 log_escape/E1400", c05),
        ("06 V5 native --budget", c06),
        ("07 V6 memory_limit_mb", c07),
        ("08 V7 spawn-storm cap", c08),
        ("09 V8 __map key display", c09),
        ("10 V9 bounded channel", c10),
        ("11 V10 Windows devices", c11),
        ("12 V11 CSV sanitize", c12),
        ("13 R9-3 mutex.query/E1401", c13),
        ("14 R9-5/F3 ring+byte_len", c14),
        ("15 BUG-37/42/43/LANG-F2", c15),
        ("16 JSON/sandbox/exit-code", c16),
    ]
    for label, fn in checks:
        g.check(label, fn)


def main() -> int:
    ap = argparse.ArgumentParser(description="Spid3r 16-point install-parity acceptance gate")
    ap.add_argument("--bin", required=True, help="Path to spid3r binary to verify")
    args = ap.parse_args()

    bin_path = Path(args.bin).resolve()
    if not bin_path.is_file():
        print(f"FAIL: binary not found: {bin_path}", file=sys.stderr)
        return 2

    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    digest = sha256_file(bin_path)
    scratch = Path(tempfile.mkdtemp(prefix="spid3r_install_parity_"))
    try:
        gate = Gate(bin_path, scratch)
        run_16_point_matrix(gate)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    passed = sum(1 for _, ok, _ in gate.results if ok)
    total = len(gate.results)
    print(f"=== Spid3r 16-Point Install-Parity Gate ===")
    print(f"timestamp_utc : {ts}")
    print(f"binary        : {bin_path}")
    print(f"binary_sha256 : {digest}")
    print(f"score         : {passed}/{total}")
    for label, ok, detail in gate.results:
        status = "PASS" if ok else "FAIL"
        print(f"  [{status}] {label:26s} — {detail}")
    if passed != total:
        print(f"INSTALL-PARITY GATE FAILED ({total - passed} failing checks)", file=sys.stderr)
        return 1
    print("INSTALL-PARITY GATE: ALL 16 CHECKS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
