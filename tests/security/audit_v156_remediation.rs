//! Phase 0 audit remediation regression suite (tracked in `plan.html`).
//!
//! - Active tests lock verified behaviors and Phase 0 fixes (`F9`, `F6`, `F16`,
//!   1-arg event-loop callbacks, capturing-closure exit drain).
//! - `#[ignore = "Phase N (...)"]` tests encode exact post-fix acceptance
//!   contracts for Phases 1–4 so each phase removes `#[ignore]` to prove
//!   RED -> fix -> GREEN (GR-4 teeth proof).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn spid3r_bin() -> &'static str {
    env!("CARGO_BIN_EXE_spid3r")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spid3r_audit_v156_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let p = self.path.join(name);
        std::fs::write(&p, content).expect("write temp file");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_spid3r(args: &[&str], cwd: Option<&Path>, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(spid3r_bin());
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn spid3r binary")
}

// ============================================================================
// Phase 0 — Active locks & F9 bench fixes
// ============================================================================

#[test]
fn p0_f9_bench_runs_outside_repo_via_embedded_suite() {
    let td = TempDir::new("f9_embedded");
    let out = run_spid3r(&["bench", "--runs", "1"], Some(&td.path), &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "spid3r bench should succeed in an empty dir via embedded fallback.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("arith"),
        "expected arith row in bench output:\n{stdout}"
    );
}

#[test]
fn p0_f9_bench_compare_strips_time_us_and_prints_engine_comparison() {
    let td = TempDir::new("f9_compare");
    let prog = td.write(
        "timed_sum.matrix",
        r#"fn main() {
    let s = 0;
    for i in 0..5000 {
        s = s + i;
    }
    println("RESULT " + string(s));
    println("TIME_US " + string(now_ns()));
    return 0;
}
"#,
    );
    let out = run_spid3r(
        &["bench", "--compare", "--runs", "2", prog.to_str().unwrap()],
        Some(&td.path),
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "bench --compare should ignore volatile TIME_US lines.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("engine comparison (vm vs tree):"),
        "expected per-engine comparison table:\n{stdout}"
    );
    assert!(
        stdout.contains("timed_sum"),
        "expected benchmark name in output:\n{stdout}"
    );
}

#[test]
fn p0_f9_bench_ignore_stdout_allows_custom_timing_lines() {
    let td = TempDir::new("f9_ignore_stdout");
    let prog = td.write(
        "noisy.matrix",
        r#"fn main() {
    println("elapsed_ns=" + string(now_ns()));
    return 0;
}
"#,
    );
    let out = run_spid3r(
        &[
            "bench",
            "--compare",
            "--ignore-stdout",
            "--runs",
            "2",
            prog.to_str().unwrap(),
        ],
        Some(&td.path),
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "bench --compare --ignore-stdout should succeed.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn p0_f6_prof_prints_opcode_table() {
    let td = TempDir::new("f6_prof");
    let prog = td.write(
        "loop.matrix",
        "fn main() { let s = 0; for i in 0..2000 { s = s + i; } println(s); return 0; }\n",
    );
    let out = run_spid3r(&["run", "--prof", prog.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("==== vm profile ====") && stderr.contains("instructions:"),
        "expected VM profile report on stderr:\n{stderr}"
    );
}

#[test]
fn p0_f16_max_call_depth_honored_from_ini() {
    let td = TempDir::new("f16_depth");
    let ini = td.write("depth.ini", "[memory]\nmax_call_depth = 2000\n");
    let prog = td.write(
        "rec.matrix",
        "fn rec(n: int) -> int { if n <= 0 { return 0; } return 1 + rec(n - 1); }\nfn main() { println(rec(1500)); return 0; }\n",
    );
    let out = run_spid3r(
        &["run", prog.to_str().unwrap()],
        None,
        &[("SPID3R_INI", ini.to_str().unwrap())],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert_eq!(stdout.trim(), "1500");
}

#[test]
fn p0_r2_r3_event_loop_1arg_timer_callbacks_fire_and_stop() {
    let td = TempDir::new("r2_r3_timer");
    let prog = td.write(
        "timer.matrix",
        r#"fn main() {
    let c = atomic_int(0);
    let id = every_ms(15);
    on_timer(id, fn(tid) {
        let n = c.fetch_add(1) + 1;
        if n >= 3 {
            timer_cancel(tid);
            event_loop_stop();
        }
    });
    event_loop_run();
    println(c.load());
    return 0;
}
"#,
    );
    let out = run_spid3r(&["run", prog.to_str().unwrap()], None, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert_eq!(stdout.trim(), "3");
}

#[test]
fn p0_r8_capturing_closure_spawn_executes_at_exit_drain() {
    let td = TempDir::new("r8_capture");
    let prog = td.write(
        "cap.matrix",
        r#"fn main() {
    let x = 42;
    spawn(fn() { println("child=" + string(x)); });
    println("main_done");
    return 0;
}
"#,
    );
    let out = run_spid3r(&["run", prog.to_str().unwrap()], None, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        stdout.contains("main_done") && stdout.contains("child=42"),
        "stdout:\n{stdout}"
    );
}

// ============================================================================
// Phase 1 — Security, Integrity & CLI Hardening (ACTIVE)
// ============================================================================

#[test]
fn phase1_f1_verify_runtime_accepts_staticlib_sha256_manifest() {
    let td = TempDir::new("f1_verify");
    let lib_bytes = b"dummy staticlib bytes for manifest sha256 verification";
    let lib_path = td.path.join("spid3r_lang.lib");
    std::fs::write(&lib_path, lib_bytes).unwrap();
    // SHA-256 of `lib_bytes`
    let digest = spid3r_lang::pkg::sha256_hex(lib_bytes);
    let manifest = format!(
        r#"{{"schema":1,"version":"1.5.6","staticlib_name":"spid3r_lang.lib","staticlib_sha256":"{digest}"}}"#
    );
    let mpath = td.write("runtime-manifest.json", &manifest);
    let out = run_spid3r(&["verify-runtime", mpath.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}: {stderr}",
        out.status.code()
    );

    // Tampered lib must fail with exit 4 and name expected vs actual hex.
    std::fs::write(&lib_path, b"tampered bytes").unwrap();
    let bad = run_spid3r(&["verify-runtime", mpath.to_str().unwrap()], None, &[]);
    assert_eq!(bad.status.code(), Some(4), "tampered runtime must exit 4");
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains(&digest) && bad_err.contains("expected"),
        "mismatch error should print expected vs actual hex:\n{bad_err}"
    );
}

#[test]
fn phase1_r1_post_file_toolchain_flags_and_double_dash() {
    let td = TempDir::new("r1_sandbox");
    let prog = td.write(
        "echo_args.matrix",
        "fn main() { println(args().join(\",\")); return 0; }\n",
    );
    // Known toolchain flag after <file> without `--` must exit 2.
    let bad = run_spid3r(&["run", prog.to_str().unwrap(), "--sandbox"], None, &[]);
    assert_eq!(bad.status.code(), Some(2), "expected usage error exit 2");
    let bad2 = run_spid3r(&["run", prog.to_str().unwrap(), "--budget=100"], None, &[]);
    assert_eq!(bad2.status.code(), Some(2), "expected usage error exit 2");

    // Passing `--` forwards `--sandbox` as a real script argument.
    let ok_dd = run_spid3r(
        &["run", prog.to_str().unwrap(), "--", "--sandbox"],
        None,
        &[],
    );
    assert!(
        ok_dd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_dd.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_dd.stdout).trim(), "--sandbox");

    // Arbitrary script flags (e.g. --port 8080) keep working without `--`.
    let ok_user = run_spid3r(
        &["run", prog.to_str().unwrap(), "--port", "8080"],
        None,
        &[],
    );
    assert!(
        ok_user.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_user.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ok_user.stdout).trim(),
        "--port,8080"
    );

    // `check` accepts `--json` both before and after the file path.
    let err_prog = td.write(
        "bad.matrix",
        "fn main() { let x: int = \"oops\"; return 0; }\n",
    );
    let c1 = run_spid3r(&["check", "--json", err_prog.to_str().unwrap()], None, &[]);
    let c2 = run_spid3r(&["check", err_prog.to_str().unwrap(), "--json"], None, &[]);
    assert_eq!(c1.status.code(), Some(1));
    assert_eq!(c2.status.code(), Some(1));
    assert_eq!(
        c1.stdout, c2.stdout,
        "check --json must work in both positions"
    );
}

#[test]
fn phase1_f2_exec_enforces_budget_depth_and_untrusted() {
    let td = TempDir::new("f2_exec_budget");
    let inf_prog = td.write("inf.matrix", "fn main() { while true {} return 0; }\n");
    let inf_bc = td.path.join("inf.matrixc");
    let c = run_spid3r(
        &[
            "compile",
            inf_prog.to_str().unwrap(),
            "-o",
            inf_bc.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(c.status.success());
    let out = run_spid3r(
        &["exec", "--budget", "500", inf_bc.to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("budget"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `--max-call-depth` on `exec`
    let rec_prog = td.write(
        "rec.matrix",
        "fn f(n: int) -> int { if n <= 0 { return 0; } return 1 + f(n - 1); }\nfn main() { println(f(40)); return 0; }\n",
    );
    let rec_bc = td.path.join("rec.matrixc");
    assert!(run_spid3r(
        &[
            "compile",
            rec_prog.to_str().unwrap(),
            "-o",
            rec_bc.to_str().unwrap(),
        ],
        None,
        &[],
    )
    .status
    .success());
    let depth_out = run_spid3r(
        &["exec", "--max-call-depth=10", rec_bc.to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(depth_out.status.code(), Some(1));

    // `--untrusted` preset arms sandbox + caps on both `run` and `exec`, and forbids `--native`.
    let fs_prog = td.write(
        "fs.matrix",
        "fn main() { write_file(\"blocked.txt\", \"x\"); return 0; }\n",
    );
    let fs_bc = td.path.join("fs.matrixc");
    assert!(run_spid3r(
        &[
            "compile",
            fs_prog.to_str().unwrap(),
            "-o",
            fs_bc.to_str().unwrap(),
        ],
        None,
        &[],
    )
    .status
    .success());
    let run_untrusted = run_spid3r(
        &["run", "--untrusted", fs_prog.to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(run_untrusted.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run_untrusted.stderr).contains("sandboxed"));
    let exec_untrusted = run_spid3r(&["exec", "--untrusted", fs_bc.to_str().unwrap()], None, &[]);
    assert_eq!(exec_untrusted.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&exec_untrusted.stderr).contains("sandboxed"));
    let native_untrusted = run_spid3r(
        &["run", "--untrusted", "--native", fs_prog.to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(native_untrusted.status.code(), Some(2));
}

#[cfg(feature = "gui")]
#[test]
fn phase1_r7_gui_dry_run_denies_filesystem_side_effects() {
    let td = TempDir::new("r7_gui_dry");
    let target = td.path.join("touched.txt");
    let prog = td.write(
        "sideeffect.matrix",
        &format!(
            "fn main() {{\n    write_file(\"{}\", \"pwn\");\n    return 0;\n}}\n",
            target.to_string_lossy().replace('\\', "/")
        ),
    );
    let out = run_spid3r(&["gui", "--dry-run", prog.to_str().unwrap()], None, &[]);
    assert!(
        !out.status.success(),
        "gui --dry-run must deny write_file side effects"
    );
    assert!(
        !target.exists(),
        "gui --dry-run must not write files to disk"
    );
}

#[test]
fn phase1_f4_r10_info_redacts_secrets_and_sandbox_blocks_spid3rinfo() {
    let out = run_spid3r(
        &["info", "--json"],
        None,
        &[
            ("APP_DB_DSN", "postgres://user:pass@db.internal/prod"),
            ("OAUTH_BEARER_HEADER", "opaque-secret-value-12345"),
            ("MY_NPM_VAR", "npm_1234567890abcdefghij"),
        ],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("postgres://user:pass@db.internal/prod"),
        "DSN must be redacted"
    );
    assert!(
        !stdout.contains("opaque-secret-value-12345"),
        "bearer key must be redacted"
    );
    assert!(
        !stdout.contains("npm_1234567890abcdefghij"),
        "npm_ secret prefix must be redacted"
    );

    let td = TempDir::new("r10_sandbox_info");
    let prog = td.write(
        "info.matrix",
        "fn main() { let x = spid3rinfo(); println(x); return 0; }\n",
    );
    for engine in ["vm", "tree"] {
        let res = run_spid3r(
            &[
                "run",
                "--sandbox",
                "--engine",
                engine,
                prog.to_str().unwrap(),
            ],
            None,
            &[],
        );
        assert_eq!(
            res.status.code(),
            Some(1),
            "engine={engine} must deny spid3rinfo()"
        );
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("sandboxed"),
            "engine={engine} stderr: {}",
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[test]
fn phase1_f7_f8_r16_malformed_and_missing_pinned_ini_fail_closed() {
    let td = TempDir::new("f7_ini");
    let bad = td.write("bad.ini", "[broken\n");
    let missing = td.path.join("does_not_exist.ini");
    let prog = td.write("ok.matrix", "fn main() { println(1); return 0; }\n");

    for pin in [&bad, &missing] {
        for cmd in [
            vec!["config", "list"],
            vec!["config", "reload"],
            vec!["run", prog.to_str().unwrap()],
        ] {
            let out = run_spid3r(&cmd, None, &[("SPID3R_INI", pin.to_str().unwrap())]);
            assert_eq!(
                out.status.code(),
                Some(1),
                "cmd={cmd:?} pin={} should fail closed with exit 1; stdout={} stderr={}",
                pin.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // Valid pinned INI works for `config get` and `config_reload()`.
    let good = td.write("good.ini", "[spid3r]\nenv = staging\n");
    let get_out = run_spid3r(
        &["config", "get", "spid3r.env"],
        None,
        &[("SPID3R_INI", good.to_str().unwrap())],
    );
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "staging");

    let reload_prog = td.write(
        "reload.matrix",
        "fn main() { println(config_get(\"spid3r.env\")); let p = config_reload(); println(p.len() > 0); return 0; }\n",
    );
    let rel_out = run_spid3r(
        &["run", reload_prog.to_str().unwrap()],
        None,
        &[("SPID3R_INI", good.to_str().unwrap())],
    );
    assert!(
        rel_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rel_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&rel_out.stdout)
            .trim()
            .replace("\r\n", "\n"),
        "staging\ntrue"
    );
}

#[test]
fn phase1_s1_forged_enum_tag_map_rejected_statically_and_dynamically() {
    let td = TempDir::new("s1_enum");
    // 1. Static check: annotated enum parameter rejects plain map.
    let static_prog = td.write(
        "spoof_static.matrix",
        r#"enum Shape { Circle(r: float), Square(s: float) }
fn area(s: Shape) -> float {
    match (s) {
        Shape.Circle(r) => { return 3.14 * r * r; },
        Shape.Square(x) => { return x * x; },
    }
}
fn main() {
    let forged = {"__tag": "Circle", "__fields": ["r"], "r": 2.0};
    println(area(forged));
    return 0;
}
"#,
    );
    let out = run_spid3r(&["check", static_prog.to_str().unwrap()], None, &[]);
    assert!(
        !out.status.success(),
        "forged map must be rejected statically for enum Shape parameter"
    );

    // 2. Runtime unforgeability: unannotated function + json_parse() + map literal must NEVER match enum arms,
    //    real variants + clone() MUST match, and mutating a real variant's __tag MUST fail!
    let dyn_prog = td.write(
        "spoof_dyn.matrix",
        r#"enum Shape { Circle(r: float), Square(s: float) }
fn classify(s) -> string {
    match (s) {
        Shape.Circle(r) => { return "circle:" + string(r); },
        Shape.Square(x) => { return "square:" + string(x); },
        _ => { return "other"; }
    }
}
fn main() {
    let real = Shape.Circle(2.0);
    let cloned = real.clone();
    let forged = {"__tag": "Circle", "__fields": ["r"], "r": 2.0};
    let parsed = json_parse("{\"__tag\":\"Circle\",\"__fields\":[\"r\"],\"r\":2.0}");
    let mut_blocked = false;
    try { real["__tag"] = "Square"; } catch e { mut_blocked = true; }
    println(classify(real));
    println(classify(cloned));
    println(classify(forged));
    println(classify(parsed));
    println(classify(42));
    println(mut_blocked);
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let res = run_spid3r(
            &["run", "--engine", engine, dyn_prog.to_str().unwrap()],
            None,
            &[],
        );
        let stdout = String::from_utf8_lossy(&res.stdout)
            .trim()
            .replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(res.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(
            stdout, "circle:2.0\ncircle:2.0\nother\nother\nother\ntrue",
            "engine={engine} mismatch"
        );
    }

    // 3. User code cannot call internal `__spid3r_seal_enum` method.
    let seal_prog = td.write(
        "seal_abuse.matrix",
        "fn main() { let m = {\"__tag\": \"Circle\"}; m.__spid3r_seal_enum(); return 0; }\n",
    );
    let seal_res = run_spid3r(&["check", seal_prog.to_str().unwrap()], None, &[]);
    assert!(
        !seal_res.status.success(),
        "user code must not be allowed to call __spid3r_seal_enum"
    );
}

// ============================================================================
// Phase 2 — Time, Concurrency & Packaging Runtime (ACTIVE)
// ============================================================================

#[test]
fn phase2_r5_format_datetime_and_datetime_parts_normalize_unix_ms() {
    let td = TempDir::new("r5_time");
    let prog = td.write(
        "time_check.matrix",
        r#"fn main() {
    let s = unix_time();
    let ms = unix_ms();
    let y_sec = format_datetime(s, "%Y-%m-%d");
    let y_ms = format_datetime(ms, "%Y-%m-%d");
    assert_eq(y_sec, y_ms);
    assert_eq(datetime_parts(s)["year"], datetime_parts(ms)["year"]);
    assert_eq(format_datetime(0, "%Y-%m-%d"), "1970-01-01");
    assert_eq(format_datetime(1761000000, "%F %T"), "2025-10-20 22:40:00");
    assert_eq(format_datetime(1761000000000, "%F %T"), "2025-10-20 22:40:00");
    println("ok");
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }
}

#[test]
fn phase2_r4_deadlock_abort_fires_on_spawned_recv_and_join() {
    let td = TempDir::new("r4_deadlock");
    let ini = td.write("deadlock.ini", "[spid3r]\ndeadlock_abort = true\n");
    let prog = td.write(
        "deadlock.matrix",
        r#"fn main() {
    let ch = channel();
    println("before_deadlock");
    let t = spawn(fn() {
        let v = ch.recv();
        println(v);
    });
    t.join();
    println("unreachable");
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let started = std::time::Instant::now();
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[("SPID3R_INI", ini.to_str().unwrap())],
        );
        let elapsed = started.elapsed();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "engine={engine} expected exit 1; stdout={stdout} stderr={stderr}"
        );
        assert!(
            stderr.contains("deadlock"),
            "engine={engine} expected deadlock diagnostic on stderr:\n{stderr}"
        );
        assert!(
            stdout.contains("before_deadlock"),
            "engine={engine} expected stdout flushed before deadlock abort:\n{stdout}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "engine={engine} deadlock abort took too long: {elapsed:?}"
        );
    }
}

#[test]
fn phase2_n4_unjoined_task_throw_reported_to_stderr() {
    let td = TempDir::new("n4_throw");
    let prog = td.write(
        "unjoined.matrix",
        "fn main() { spawn(fn() { throw \"boom\"; }); println(\"main_done\"); return 0; }\n",
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("boom") && stderr.contains("unhandled error in unjoined task"),
            "engine={engine} expected unjoined throw on stderr, got: {stderr}"
        );
    }

    // A task whose error IS observed via try/catch around t.join() must NOT
    // trigger an unhandled unjoined-task message.
    let joined_prog = td.write(
        "joined.matrix",
        r#"fn main() {
    let t = spawn(fn() { throw "handled_boom"; });
    try { t.join(); } catch e { println("caught:" + string(e)); }
    return 0;
}
"#,
    );
    let out = run_spid3r(&["run", joined_prog.to_str().unwrap()], None, &[]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("unhandled error in unjoined task"),
        "joined task error must not be reported as unhandled:\n{stderr}"
    );
}

#[test]
fn phase2_r2_r3_event_loop_supports_zero_arg_and_rejects_bad_arity() {
    let td = TempDir::new("r2_r3_zero_arg");
    let prog = td.write(
        "zero_arg_timer.matrix",
        r#"fn main() {
    let c = atomic_int(0);
    let id = after_ms(10);
    on_timer(id, fn() {
        c.fetch_add(1);
        event_loop_stop();
    });
    event_loop_run();
    println(c.load());
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
    }

    // 2-arg callback must fail loudly at registration time instead of silently failing later.
    let bad_prog = td.write(
        "two_arg_timer.matrix",
        r#"fn main() {
    let id = after_ms(10);
    on_timer(id, fn(a, b) { println(a); println(b); });
    event_loop_run();
    return 0;
}
"#,
    );
    let bad_out = run_spid3r(&["run", bad_prog.to_str().unwrap()], None, &[]);
    assert_eq!(bad_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_out.stderr).contains("0 or 1 argument"),
        "stderr: {}",
        String::from_utf8_lossy(&bad_out.stderr)
    );
}

#[test]
fn phase2_r18_spawn_shared_mutable_capture_lint() {
    let td = TempDir::new("r18_lint");
    let racy = td.write(
        "racy.matrix",
        r#"fn main() {
    let m = {"n": 0};
    let t = spawn(fn() {
        m["n"] = m["n"] + 1;
    });
    t.join();
    println(m["n"]);
    return 0;
}
"#,
    );
    let warn_out = run_spid3r(
        &["check", "--deny-warnings", racy.to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(
        warn_out.status.code(),
        Some(1),
        "racy spawn capture must trigger shared-mutable-capture warning under --deny-warnings"
    );
    let warn_err = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        warn_err.contains("mutated inside 'spawn'") && warn_err.contains("atomic_int()"),
        "stderr: {warn_err}"
    );

    // Suppressible via `--allow shared-mutable-capture`.
    let allowed = run_spid3r(
        &[
            "check",
            "--deny-warnings",
            "--allow",
            "shared-mutable-capture",
            racy.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        allowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );

    // Synchronized primitives (`atomic_int`, `mutex`, `channel`) must NOT trigger the warning.
    let safe = td.write(
        "safe.matrix",
        r#"fn main() {
    let a = atomic_int(0);
    let mu = mutex(0);
    let ch = channel();
    let t = spawn(fn() {
        a.fetch_add(1);
        mu.set(1);
        ch.send(42);
    });
    t.join();
    println(a.load() + mu.lock() + ch.recv());
    mu.unlock();
    return 0;
}
"#,
    );
    let safe_out = run_spid3r(
        &["check", "--deny-warnings", safe.to_str().unwrap()],
        None,
        &[],
    );
    assert!(
        safe_out.status.success(),
        "synchronized primitives must not warn:\n{}",
        String::from_utf8_lossy(&safe_out.stderr)
    );
}

#[cfg(feature = "native")]
#[test]
fn phase2_r13b_build_bytecode_rejects_flag_as_value() {
    let td = TempDir::new("r13b_flag");
    let prog = td.write("hi.matrix", "fn main() { println(1); return 0; }\n");
    let out = run_spid3r(
        &[
            "build",
            prog.to_str().unwrap(),
            "--bytecode",
            "--bundle-runtime",
        ],
        None,
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("got flag '--bundle-runtime'"),
        "expected clear flag-value guard error:\n{stderr}"
    );
}

#[test]
fn phase2_r9_exec_payload_runs_embedded_console_bytecode() {
    let td = TempDir::new("r9_exec_payload");
    let prog = td.write(
        "cli_app.matrix",
        "fn main() { println(\"payload_ok:\" + args().join(\",\")); return 0; }\n",
    );
    let bc = td.path.join("cli_app.matrixc");
    let c = run_spid3r(
        &[
            "compile",
            prog.to_str().unwrap(),
            "-o",
            bc.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(c.status.success());

    // Build a synthetic host file with an embedded `.matrixc` payload trailer
    // and verify `spid3r exec --payload` executes it cleanly with arg forwarding.
    let fake_exe = td.path.join("cli_app.exe");
    std::fs::write(&fake_exe, b"MZ_STUB_HOST").unwrap();
    let bc_bytes = std::fs::read(&bc).unwrap();
    spid3r_lang::native::payload::append(&fake_exe, &[("main.matrixc".to_string(), bc_bytes)])
        .unwrap();

    let out = run_spid3r(
        &[
            "exec",
            "--payload",
            fake_exe.to_str().unwrap(),
            "--",
            "alpha",
            "beta",
        ],
        None,
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "payload_ok:alpha,beta"
    );
}

// ============================================================================
// Phase 3 — Tier-1 JIT Stability & Cross-Engine Performance (ACTIVE)
// ============================================================================

#[cfg(feature = "native")]
#[test]
fn phase3_j1_jit_while_k_sq_mod_101_does_not_abort() {
    let td = TempDir::new("j1_jit");
    let prog = td.write(
        "j1.matrix",
        r#"fn main() {
    let s = 0;
    let k = 0;
    while k < 5000000 {
        s = s + (k * k) % 101;
        k = k + 1;
    }
    println(s);
    return 0;
}
"#,
    );
    let out = run_spid3r(
        &["run", "--jit=eager", prog.to_str().unwrap()],
        None,
        &[("SPID3R_JIT_TRACE", "1")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert_eq!(stdout.trim(), "250000195");
    assert!(
        stderr.contains("[jit]"),
        "expected JIT trace output when SPID3R_JIT_TRACE=1:\n{stderr}"
    );
}

#[test]
fn phase3_j2_run_help_documents_jit_flag() {
    let out = run_spid3r(&["run", "--help"], None, &[]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--jit[=off|auto|eager]"),
        "expected --jit option in `spid3r run --help`:\n{stdout}"
    );
}

#[cfg(feature = "native")]
#[test]
fn phase3_op1_aot_unboxed_list_get_set_parity_and_bounds() {
    let td = TempDir::new("op1_list_get_set");
    let prog = td.write(
        "list_get_set.matrix",
        r#"fn sum_boxed(xs: list<int>) -> int {
    let s = 0;
    let i = 0;
    while i < xs.len() {
        s = s + xs.get(i);
        i = i + 1;
    }
    return s;
}
fn main() {
    let xs = [];
    for i in 0..10 {
        xs.push(i * 2);
    }
    xs.set(3, 99);
    let u_sum = 0;
    for i in 0..xs.len() {
        u_sum = u_sum + xs.get(i);
    }
    let neg_err = false;
    try { let _ = xs.get(-1); } catch e { neg_err = true; }
    let oob_err = false;
    try { let _ = xs.get(99); } catch e { oob_err = true; }
    let set_neg_err = false;
    try { xs.set(-1, 5); } catch e { set_neg_err = true; }

    let fs = [1.5, 2.5, 3.0];
    fs.set(1, 4.5);
    let f_sum = fs.get(0) + fs.get(1) + fs.get(2);

    let bx = [10, 20, 30];
    bx.set(1, 25);
    let b_sum = sum_boxed(bx);

    println(string(u_sum) + "|" + string(f_sum) + "|" + string(b_sum) + "|" + string(neg_err) + "|" + string(oob_err) + "|" + string(set_neg_err));
    return 0;
}
"#,
    );
    let expected = "183|9.0|65|true|true|true";
    for engine in ["vm", "tree", "native"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(stdout, expected, "engine={engine} mismatch");
    }
}

#[test]
fn phase3_r15_ifft_accepts_fft_map_and_save_npy_accepts_lists() {
    let td = TempDir::new("r15_signal_npy");
    let npy1 = td.path.join("vec1d.npy");
    let npy2 = td.path.join("mat2d.npy");
    let prog = td.write(
        "signal_npy.matrix",
        &format!(
            r#"fn main() {{
    let x = [1.0, 2.0, 3.0, 4.0];
    let f = fft(x);
    let inv = ifft(f);
    assert(abs(inv["re"][0] - 1.0) < 0.0001);
    assert(abs(inv["re"][1] - 2.0) < 0.0001);
    assert(abs(inv["re"][2] - 3.0) < 0.0001);
    assert(abs(inv["re"][3] - 4.0) < 0.0001);

    let r1 = save_npy("{p1}", [1, 2.5, 3]);
    assert(r1.is_ok());
    let l1 = load_npy("{p1}").unwrap();
    assert_eq(l1.len(), 3);

    let r2 = save_npy("{p2}", [[1, 2], [3, 4]]);
    assert(r2.is_ok());
    let l2 = load_npy("{p2}").unwrap();
    assert_eq(l2.rows(), 2);
    assert_eq(l2.cols(), 2);

    println("ok");
    return 0;
}}
"#,
            p1 = npy1.to_string_lossy().replace('\\', "/"),
            p2 = npy2.to_string_lossy().replace('\\', "/")
        ),
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }
}

// ============================================================================
// Phase 4 — Semantic Checker, CLI Parity & Non-Breaking DX
// ============================================================================

#[test]
fn phase4_n12_class_extends_interface_fails_check() {
    let td = TempDir::new("n12_iface");
    let prog = td.write(
        "iface.matrix",
        "interface G { public fn greet(self) -> string; }\nclass C extends G { public fn greet(self) -> string { return \"hi\"; } }\nfn main() { return 0; }\n",
    );
    let out = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("cannot extend interface") && stderr.contains("implements G"),
        "expected implements hint, got: {stderr}"
    );
}

#[test]
fn phase4_n10_for_in_non_iterable_fails_check() {
    let td = TempDir::new("n10_forin");
    let prog = td.write(
        "forin.matrix",
        "fn main() { for i in 10 { println(i); } return 0; }\n",
    );
    let out = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("non-iterable"),
        "expected non-iterable diagnostic, got: {stderr}"
    );
}

#[test]
fn phase4_n25_unused_self_not_warned() {
    let td = TempDir::new("n25_self");
    let prog = td.write(
        "self_warn.matrix",
        "class C { public fn greet(self) -> string { return \"hi\"; } }\nfn main() { return 0; }\n",
    );
    let out = run_spid3r(
        &["check", "--deny-warnings", prog.to_str().unwrap()],
        None,
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "unexpected warning: {stderr}");
}

#[test]
fn phase4_n24_result_in_interpolation_and_println_warns() {
    let td = TempDir::new("n24_res");
    let p_interp = td.write(
        "interp.matrix",
        "fn main() {\n    let r = cwd();\n    let s = \"dir={r}\";\n    println(s);\n    return 0;\n}\n",
    );
    let out1 = run_spid3r(
        &["check", "--deny-warnings", p_interp.to_str().unwrap()],
        None,
        &[],
    );
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert_eq!(out1.status.code(), Some(1), "expected warning: {err1}");
    assert!(
        err1.contains("interpolating a result"),
        "expected interpolation warning, got: {err1}"
    );

    let p_print = td.write(
        "print_res.matrix",
        "fn main() {\n    let r = cwd();\n    println(r);\n    return 0;\n}\n",
    );
    let out2 = run_spid3r(
        &["check", "--deny-warnings", p_print.to_str().unwrap()],
        None,
        &[],
    );
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert_eq!(out2.status.code(), Some(1), "expected warning: {err2}");
    assert!(
        err2.contains("passing a result directly to println()"),
        "expected println result warning, got: {err2}"
    );
}

#[test]
fn phase4_n18_check_json_clean_emits_valid_json() {
    let td = TempDir::new("n18_json");
    let prog = td.write("clean.matrix", "fn main() { return 0; }\n");
    let out = run_spid3r(&["check", "--json", prog.to_str().unwrap()], None, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(
        stdout.trim().starts_with('{') && stdout.contains("\"ok\""),
        "expected JSON document on stdout, got: {stdout:?}"
    );
}

#[test]
fn phase4_f14b_binary_file_exits_compile_error_code_1() {
    let td = TempDir::new("f14b_bin");
    let bin_path = td.path.join("garbage.matrix");
    std::fs::write(&bin_path, [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
    let out = run_spid3r(&["check", bin_path.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "non-UTF-8 source should exit 1 (lexer error), stderr: {stderr}"
    );
    assert!(stderr.contains("not valid UTF-8"), "stderr: {stderr}");
}

#[test]
fn phase4_lang_dx_diagnostics_and_features() {
    let td = TempDir::new("p4_lang");

    // 1. Levenshtein "did you mean" suggestion on unknown name
    let typo = td.write("typo.matrix", "fn main() { printlne(\"hi\"); return 0; }\n");
    let out_typo = run_spid3r(&["check", typo.to_str().unwrap()], None, &[]);
    let err_typo = String::from_utf8_lossy(&out_typo.stderr);
    assert_eq!(out_typo.status.code(), Some(1));
    assert!(
        err_typo.contains("did you mean 'println'?"),
        "expected Levenshtein hint, got: {err_typo}"
    );

    // 2. spawn work() hint when calling non-callable return type
    let bad_spawn = td.write(
        "bad_spawn.matrix",
        "fn work() -> int { return 1; }\nfn main() { let t = spawn work(); t.join(); return 0; }\n",
    );
    let out_spawn = run_spid3r(&["check", bad_spawn.to_str().unwrap()], None, &[]);
    let err_spawn = String::from_utf8_lossy(&out_spawn.stderr);
    assert_eq!(out_spawn.status.code(), Some(1));
    assert!(
        err_spawn.contains("spawn expects a function or closure")
            && err_spawn.contains("spawn fn()"),
        "expected spawn closure hint, got: {err_spawn}"
    );

    // 3. channel.close() / is_closed(), bigint type_of + CBOR/MsgPack,
    //    write_file append, and recursive let fn — verified across VM & tree
    let append_path = td.path.join("log.txt");
    let prog = td.write(
        "dx_rt.matrix",
        &format!(
            r#"import "bigint" as bi;
fn main() {{
    // channel.close() & is_closed()
    let ch = channel();
    assert_eq(ch.is_closed(), false);
    ch.send(42);
    ch.close();
    assert_eq(ch.is_closed(), true);
    assert_eq(ch.recv(), 42);
    assert_eq(ch.recv(), null);
    let send_failed = false;
    try {{
        ch.send(99);
    }} catch (e) {{
        send_failed = true;
    }}
    assert(send_failed);

    // bigint type_of + CBOR / MsgPack encoding
    let n = bi.from_string("12345678901234567890");
    assert_eq(type_of(n), "bigint");
    let cb = cbor_encode(n);
    assert(len(cb) > 0);
    let mp = msgpack_encode(n);
    assert(len(mp) > 0);

    // write_file append option
    assert(write_file("{p}", "a\n").is_ok());
    assert(write_file("{p}", "b\n", map("append", true)).is_ok());
    assert_eq(read_file("{p}").unwrap(), "a\nb\n");

    // recursive let fn
    let fact = fn(k) {{
        if k <= 1 {{ return 1; }}
        return k * fact(k - 1);
    }};
    assert_eq(fact(5), 120);

    println("ok");
    return 0;
}}
"#,
            p = append_path.to_string_lossy().replace('\\', "/")
        ),
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }
}
