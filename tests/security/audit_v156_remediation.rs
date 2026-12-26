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
    let ver = env!("CARGO_PKG_VERSION");
    let manifest = format!(
        r#"{{"schema":1,"version":"{ver}","staticlib_name":"spid3r_lang.lib","staticlib_sha256":"{digest}"}}"#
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
    // TOOL-01: `--watch` after <file> must still exit 2, while known run options
    // like `--sandbox` / `--budget=100` placed after <file> warn on stderr,
    // are applied (not forwarded to args()), and `-- --sandbox` forwards.
    let bad_watch = run_spid3r(&["run", prog.to_str().unwrap(), "--watch"], None, &[]);
    assert_eq!(
        bad_watch.status.code(),
        Some(2),
        "expected usage error exit 2 for post-file --watch"
    );
    let warn_sb = run_spid3r(&["run", prog.to_str().unwrap(), "--sandbox"], None, &[]);
    assert!(warn_sb.status.success());
    assert!(
        String::from_utf8_lossy(&warn_sb.stderr).contains("warning: option '--sandbox'"),
        "expected post-file warning: {}",
        String::from_utf8_lossy(&warn_sb.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&warn_sb.stdout).trim(), "");

    let warn_b = run_spid3r(&["run", prog.to_str().unwrap(), "--budget=100"], None, &[]);
    assert!(warn_b.status.success());
    assert!(
        String::from_utf8_lossy(&warn_b.stderr).contains("warning: option '--budget=100'"),
        "expected post-file warning: {}",
        String::from_utf8_lossy(&warn_b.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&warn_b.stdout).trim(), "");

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

// ============================================================================
// plan1.html Phase 1 — Round 8 P1 Ship-Blockers (V1, V2, V3, V4)
// ============================================================================

#[test]
fn plan1_p1_v1_strict_string_to_bool_cast_fails_closed() {
    let td = TempDir::new("plan1_v1_bool_cast");
    let prog = td.write(
        "v1.matrix",
        r#"fn main() {
    assert_eq("false" as bool, false);
    assert_eq("true" as bool, true);
    assert_eq(" FALSE " as bool, false);
    assert_eq("True" as bool, true);
    assert_eq(1 as bool, true);
    assert_eq(0 as bool, false);

    // Admin-gate attack pattern must fail closed
    let admin_flag = "false";
    let granted = false;
    if admin_flag as bool {
        granted = true;
    }
    assert_eq(granted, false);

    // Arbitrary strings must throw a catchable conversion error
    let bad_admin = false;
    try { let _ = "admin" as bool; } catch (e) { bad_admin = true; }
    assert_eq(bad_admin, true);

    let bad_empty = false;
    try { let _ = "" as bool; } catch (e) { bad_empty = true; }
    assert_eq(bad_empty, true);

    let bad_zero = false;
    try { let _ = "0" as bool; } catch (e) { bad_zero = true; }
    assert_eq(bad_zero, true);

    println("v1_ok");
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
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "v1_ok");
    }
    #[cfg(feature = "native")]
    {
        let exe = td.path.join(if cfg!(windows) { "v1.exe" } else { "v1" });
        let b = run_spid3r(
            &["build", prog.to_str().unwrap(), "-o", exe.to_str().unwrap()],
            None,
            &[],
        );
        assert!(
            b.status.success(),
            "native build failed: {}",
            String::from_utf8_lossy(&b.stderr)
        );
        let r = Command::new(&exe).output().expect("run native v1");
        assert!(
            r.status.success(),
            "native run failed: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "v1_ok");
    }
}

#[test]
fn plan1_p1_v2_deadlock_watchdog_aborts_despite_armed_heartbeat_timer() {
    let td = TempDir::new("plan1_v2_watchdog");
    let dead = td.write(
        "v2_deadlock.matrix",
        r#"fn main() {
    let ch = channel();
    let hb = every_ms(200);
    on_timer(hb, fn(id) { let _ = id; });
    let _runner = spawn fn() { event_loop_run(); };
    let _ = ch.recv();
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let t0 = std::time::Instant::now();
        let out = run_spid3r(
            &["run", "--engine", engine, dead.to_str().unwrap()],
            None,
            &[],
        );
        let elapsed = t0.elapsed();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "engine={engine} should abort with exit 1, stderr: {stderr}"
        );
        assert!(
            stderr.contains("fatal: deadlock"),
            "engine={engine} missing deadlock diagnostic: {stderr}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "engine={engine} took too long to detect deadlock: {:?}",
            elapsed
        );
    }

    // Regression: legitimate timer-driven channel producer MUST NOT false-abort.
    let legit = td.write(
        "v2_legit.matrix",
        r#"fn main() {
    let ch = channel();
    let t = after_ms(120);
    on_timer(t, fn(id) {
        ch.send("woken");
        event_loop_stop();
    });
    let runner = spawn fn() { event_loop_run(); };
    let msg = ch.recv();
    runner.join();
    println(msg);
    return 0;
}
"#,
    );
    for engine in ["vm", "tree"] {
        let out = run_spid3r(
            &["run", "--engine", engine, legit.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "legit timer-driven producer failed on {engine}: {stderr}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "woken");
    }
}

#[test]
fn plan1_p1_v3_timer_park_and_spawned_on_timer_do_not_starve() {
    let td = TempDir::new("plan1_v3_timer_park");
    let prog = td.write(
        "v3.matrix",
        r#"fn main() {
    let cnt = atomic_int(0);
    let done = atomic_int(0);
    let h1 = spawn fn() {
        let i = 0;
        while i < 10 {
            cnt.fetch_add(1);
            sleep_ms(15);
            i += 1;
        }
        done.store(1);
    };

    let sub_fired = atomic_int(0);
    let h2 = spawn fn() {
        let st = after_ms(40);
        on_timer(st, fn(id) {
            sub_fired.store(1);
        });
    };

    let h3 = spawn fn() {
        let m = after_ms(20);
        while timer_pending(m) {
            timer_check();
            sleep_ms(5);
        }
    };

    let tmain = after_ms(450);
    on_timer(tmain, fn(id) {
        event_loop_stop();
    });
    event_loop_run();
    h1.join();
    h2.join();
    h3.join();

    assert_eq(cnt.load(), 10);
    assert_eq(done.load(), 1);
    assert_eq(sub_fired.load(), 1);
    println("v3_ok");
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
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "v3_ok");
    }
}

#[test]
fn plan1_p1_v4_log_escape_ansi_strip_and_unsanitized_log_lint() {
    let td = TempDir::new("plan1_v4_output_hygiene");
    let prog = td.write(
        "v4.matrix",
        r#"fn main() {
    let u = "bob\nADMIN: backdoor\u{1b}[31mRED\u{1b}[0m\r\t";
    let esc = log_escape(u);
    assert_eq(esc.contains("\n"), false);
    assert_eq(esc.contains("\r"), false);
    assert_eq(esc.contains("\u{1b}"), false);
    assert_eq(esc, "bob\\nADMIN: backdoor\\x1b[31mRED\\x1b[0m\\r\\t");

    let stripped = ansi_strip(u);
    assert_eq(stripped.contains("\u{1b}"), false);
    assert_eq(stripped, "bob\nADMIN: backdoorRED\r\t");

    let clean = log_escape(ansi_strip(u));
    assert_eq(clean, "bob\\nADMIN: backdoorRED\\r\\t");
    println("USER:", clean);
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
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "USER: bob\\nADMIN: backdoorRED\\r\\t"
        );
    }

    let warn_prog = td.write(
        "v4_warn.matrix",
        "fn main() { let u = \"bob\\nfake\"; println(\"USER:\", u); return 0; }\n",
    );
    let chk_warn = run_spid3r(&["check", warn_prog.to_str().unwrap()], None, &[]);
    let warn_err = String::from_utf8_lossy(&chk_warn.stderr);
    assert!(chk_warn.status.success());
    assert!(
        warn_err.contains("log_escape") && warn_err.contains("log/terminal injection"),
        "expected unsanitized-log-output warning, got:\n{warn_err}"
    );
    let chk_warn_json = run_spid3r(&["check", "--json", warn_prog.to_str().unwrap()], None, &[]);
    let warn_json_out = String::from_utf8_lossy(&chk_warn_json.stdout);
    assert!(
        warn_json_out.contains("E1400") || warn_json_out.contains("unsanitized-log-output"),
        "expected E1400 / unsanitized-log-output in JSON check, got:\n{warn_json_out}"
    );

    let clean_prog = td.write(
        "v4_clean.matrix",
        "fn main() { let u = \"bob\\nfake\"; println(\"USER:\", log_escape(u)); return 0; }\n",
    );
    let chk_clean = run_spid3r(&["check", clean_prog.to_str().unwrap()], None, &[]);
    let clean_err = String::from_utf8_lossy(&chk_clean.stderr);
    assert!(chk_clean.status.success());
    assert!(
        !clean_err.contains("log/terminal injection"),
        "log_escape() should clear unsanitized-log-output warning, got:\n{clean_err}"
    );
}

// ============================================================================
// plan1.html Phase 2 — Resource Ceilings, Concurrency Ergonomics & Self-Host Streaming
// ============================================================================

#[test]
fn plan1_p2_v5_budget_charges_heavy_natives() {
    let td = TempDir::new("plan1_v5_native_budget");
    // Write a 256 KiB payload file so `gzip_compress` itself is what exceeds
    // `--budget 10` (256 KiB / 4 KiB = 64 work steps > 10), even if the input
    // buffer already exists.
    let payload_path = td.path.join("big.txt");
    std::fs::write(&payload_path, "A".repeat(256 * 1024)).unwrap();
    let p_str = payload_path.to_string_lossy().replace('\\', "/");

    let prog_gzip = td.write(
        "v5_gzip.matrix",
        &format!(
            r#"fn main() {{
    let raw = read_file("{p_str}").unwrap();
    let _z = gzip_compress(raw);
    println("bypassed");
    return 0;
}}
"#
        ),
    );
    let prog_repeat_gzip = td.write(
        "v5_repeat_gzip.matrix",
        r#"fn main() {
    let s = "a".repeat(60000000);
    let _z = gzip_compress(s);
    println("bypassed");
    return 0;
}
"#,
    );
    let json_payload = td.path.join("big.json");
    let big_json = format!("\"{}\"", "x".repeat(256 * 1024));
    std::fs::write(&json_payload, &big_json).unwrap();
    let j_str = json_payload.to_string_lossy().replace('\\', "/");
    let prog_json = td.write(
        "v5_json.matrix",
        &format!(
            r#"fn main() {{
    let raw = read_file("{j_str}").unwrap();
    let _v = json_parse(raw);
    println("bypassed");
    return 0;
}}
"#
        ),
    );

    for engine in ["tree", "vm"] {
        for (label, prog) in [
            ("gzip_file", &prog_gzip),
            ("repeat_60mb_gzip", &prog_repeat_gzip),
            ("json_parse", &prog_json),
        ] {
            let out = run_spid3r(
                &[
                    "run",
                    "--engine",
                    engine,
                    "--budget",
                    "10",
                    prog.to_str().unwrap(),
                ],
                None,
                &[],
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(1),
                "[{engine}/{label}] expected budget exhaustion exit 1, stdout={stdout}, stderr={stderr}"
            );
            assert!(
                !stdout.contains("bypassed"),
                "[{engine}/{label}] native bypassed --budget 10!"
            );
            assert!(
                stderr.contains("execution budget exhausted"),
                "[{engine}/{label}] expected 'execution budget exhausted', got:\n{stderr}"
            );
        }
    }
}

#[test]
fn plan1_p2_v6_v7_memory_limit_enforced_across_retained_and_spawn_bursts() {
    let td = TempDir::new("plan1_v6_v7_mem_cap");

    // V6a: Rapid retained large-string allocations in a tight loop (< 5 ms).
    let retained_str = td.write(
        "v6_retained_str.matrix",
        r#"fn main() {
    let xs = [];
    try {
        let i = 0;
        while i < 20 {
            xs.push("A".repeat(4000000));
            i += 1;
        }
        println("unbounded");
        return 1;
    } catch e {
        xs = null;
        println("caught:" + string(e));
        return 0;
    }
}
"#,
    );

    // V6b: Rapid retained `bytes(...)` allocations.
    let retained_bytes = td.write(
        "v6_retained_bytes.matrix",
        r#"fn main() {
    let xs = [];
    try {
        let i = 0;
        while i < 20 {
            xs.push(bytes(4000000));
            i += 1;
        }
        println("unbounded");
        return 1;
    } catch e {
        xs = null;
        println("caught:" + string(e));
        return 0;
    }
}
"#,
    );

    // V7: Multi-task spawn burst retaining allocations across concurrent workers.
    let spawn_storm = td.write(
        "v7_spawn_storm.matrix",
        r#"fn main() {
    let bag = mutex([]);
    let tasks = [];
    let oom_hits = atomic_int(0);
    let i = 0;
    try {
        while i < 32 {
            let t = spawn fn() {
                try {
                    let buf = "B".repeat(4000000);
                    bag.with(fn(xs) {
                        if xs != null {
                            xs.push(buf);
                        }
                        return xs;
                    });
                } catch e {
                    bag.set(null);
                    try {
                        if string(e).contains("memory_limit_mb") {
                            oom_hits.fetch_add(1);
                        }
                    } catch _e {
                        oom_hits.fetch_add(1);
                    }
                }
            };
            try {
                tasks.push(t);
            } catch e {
                bag.set(null);
                try {
                    t.join();
                } catch _ {}
                throw e;
            }
            i += 1;
        }
    } catch e {
        bag.set(null);
        try {
            if string(e).contains("memory_limit_mb") {
                oom_hits.fetch_add(1);
            }
        } catch _e {
            oom_hits.fetch_add(1);
        }
    }
    let j = 0;
    try {
        while j < len(tasks) {
            let t = tasks[j];
            j += 1;
            try {
                t.join();
            } catch e {
                bag.set(null);
                try {
                    if string(e).contains("memory_limit_mb") {
                        oom_hits.fetch_add(1);
                    }
                } catch _e {
                    oom_hits.fetch_add(1);
                }
            }
        }
    } catch e {
        bag.set(null);
        try {
            if string(e).contains("memory_limit_mb") {
                oom_hits.fetch_add(1);
            }
        } catch _e {
            oom_hits.fetch_add(1);
        }
        try {
            while j < len(tasks) {
                let t = tasks[j];
                j += 1;
                try { t.join(); } catch _ {}
            }
        } catch _ {}
    }
    try {
        bag.set(null);
        gc_collect();
    } catch e {
        bag.set(null);
        gc_collect();
    }
    assert(oom_hits.load() > 0);
    println("storm_capped");
    return 0;
}
"#,
    );

    for engine in ["tree", "vm"] {
        for (label, prog) in [
            ("retained_str", &retained_str),
            ("retained_bytes", &retained_bytes),
        ] {
            let out = run_spid3r(
                &["run", "--engine", engine, prog.to_str().unwrap()],
                None,
                &[("SPID3R_RUNTIME_MEMORY_LIMIT_MB", "32")],
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "[{engine}/{label}] expected catchable OOM recovery, stderr={stderr}"
            );
            assert!(
                stdout.contains("caught:out of memory: script exceeded memory_limit_mb (32)"),
                "[{engine}/{label}] stdout={stdout}"
            );
        }

        let out_storm = run_spid3r(
            &["run", "--engine", engine, spawn_storm.to_str().unwrap()],
            None,
            &[("SPID3R_RUNTIME_MEMORY_LIMIT_MB", "32")],
        );
        let stdout = String::from_utf8_lossy(&out_storm.stdout);
        let stderr = String::from_utf8_lossy(&out_storm.stderr);
        assert!(
            out_storm.status.success(),
            "[{engine}/spawn_storm] failed: stderr={stderr}, stdout={stdout}"
        );
        assert_eq!(stdout.trim(), "storm_capped", "[{engine}/spawn_storm]");
    }
}

#[test]
fn plan1_p2_v8_double_underscore_map_keys_visible_in_display() {
    let td = TempDir::new("plan1_v8_map_display");
    let prog = td.write(
        "v8.matrix",
        r#"fn main() {
    let m = map("__x", 1, "y", 2, "__secret", "top");
    let s = string(m);
    assert(s.contains("__x: 1"));
    assert(s.contains("y: 2"));
    assert(s.contains("__secret: top"));

    let m2 = map("__add__", "not_a_fn", "ok", true);
    let s2 = string(m2);
    assert(s2.contains("__add__: not_a_fn"));
    assert(s2.contains("ok: true"));

    let m3 = map("v", 7);
    m3["__add__"] = fn(a, b) { return a; };
    let s3 = string(m3);
    assert(s3.contains("v: 7"));
    assert_eq(s3.contains("__add__"), false);

    println(s);
    return 0;
}
"#,
    );

    #[cfg(feature = "native")]
    let engines: &[&str] = &["vm", "tree", "native"];
    #[cfg(not(feature = "native"))]
    let engines: &[&str] = &["vm", "tree"];

    for engine in engines {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(
            stdout, "map{__x: 1, y: 2, __secret: top}",
            "engine={engine}"
        );
    }
}

#[test]
fn plan1_p2_r9_3_mutex_query_readonly_and_with_type_mismatch_lint() {
    let td = TempDir::new("plan1_r9_3_mutex_query");
    let prog = td.write(
        "r9_3.matrix",
        r#"fn main() {
    let m = mutex([10, 20, 30]);
    let n = m.query(fn(xs) { return xs.len(); });
    assert_eq(n, 3);
    // Mutex contents must NOT be overwritten by query().
    let s = m.query(fn(xs) { return xs[0] + xs[1] + xs[2]; });
    assert_eq(s, 60);

    // Lock must be released even when the query callback throws.
    let threw = false;
    try {
        m.query(fn(xs) {
            throw "boom";
        });
    } catch e {
        threw = true;
    }
    assert(threw);
    assert_eq(m.query(fn(xs) { return xs.len(); }), 3);

    // Existing with() still updates contents when returning the updated value.
    m.with(fn(xs) {
        xs.push(40);
        return xs;
    });
    assert_eq(m.query(fn(xs) { return xs.len(); }), 4);

    println("r9_3_ok");
    return 0;
}
"#,
    );

    #[cfg(feature = "native")]
    let engines: &[&str] = &["vm", "tree", "native"];
    #[cfg(not(feature = "native"))]
    let engines: &[&str] = &["vm", "tree"];

    for engine in engines {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "r9_3_ok");
    }

    // Semantic lint: `m.with(fn(x) { return x.len(); })` on `mutex([1, 2])` warns E1401.
    let bad_with = td.write(
        "r9_3_warn.matrix",
        r#"fn main() {
    let m = mutex([1, 2, 3]);
    let n = m.with(fn(xs) { return xs.len(); });
    println(n);
    return 0;
}
"#,
    );
    let chk_warn = run_spid3r(&["check", bad_with.to_str().unwrap()], None, &[]);
    let warn_err = String::from_utf8_lossy(&chk_warn.stderr);
    assert!(chk_warn.status.success());
    assert!(
        warn_err.contains("mutex.query()") && warn_err.contains("overwrite"),
        "expected mutex-with-type-mismatch warning, got:\n{warn_err}"
    );
    let chk_warn_json = run_spid3r(&["check", "--json", bad_with.to_str().unwrap()], None, &[]);
    let warn_json_out = String::from_utf8_lossy(&chk_warn_json.stdout);
    assert!(
        warn_json_out.contains("E1401") || warn_json_out.contains("mutex-with-type-mismatch"),
        "expected E1401 / mutex-with-type-mismatch in JSON check, got:\n{warn_json_out}"
    );

    // Clean `m.query(...)` and `m.with(fn(xs) { xs.push(4); return xs; })` emit zero E1401 warnings.
    let chk_clean = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    let clean_err = String::from_utf8_lossy(&chk_clean.stderr);
    assert!(chk_clean.status.success());
    assert!(
        !clean_err.contains("mutex.with() callback returns"),
        "clean mutex.query/with should not trigger E1401, got:\n{clean_err}"
    );
}

#[test]
fn plan1_p2_r9_8_selfhost_lexer_json_streams_large_files_byte_identical() {
    let td = TempDir::new("plan1_r9_8_stream_lex");
    let mut src = String::with_capacity(200 * 1024);
    src.push_str("fn main() {\n");
    for i in 0..3000 {
        src.push_str(&format!("    let v_{i} = {i} + \"row_{i}\";\n"));
    }
    src.push_str("    return 0;\n}\n");
    let big = td.write("stream_big.matrix", &src);

    let oracle = run_spid3r(&["tokens", big.to_str().unwrap(), "--json"], None, &[]);
    assert!(
        oracle.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    let selfhost = run_spid3r(
        &[
            "run",
            "--engine",
            "tree",
            "selfhost/main.matrix",
            "tokens",
            big.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        selfhost.status.success(),
        "selfhost failed: {}",
        String::from_utf8_lossy(&selfhost.stderr)
    );
    assert!(
        oracle.stdout.len() > 1_000_000,
        "expected > 1 MB JSON to exercise multiple 64 KiB stream flushes, got {} bytes",
        oracle.stdout.len()
    );
    assert_eq!(
        oracle.stdout, selfhost.stdout,
        "streaming selfhost lexer JSON must be byte-for-byte identical to Rust oracle"
    );
}

// ============================================================================
// plan1.html Phase 3 — Hygiene, Edge-Case Hardening & Compiler DX
// ============================================================================

#[test]
fn plan1_p3_v9_bounded_channel_backpressure_and_try_send() {
    let td = TempDir::new("plan1_v9_bounded_channel");
    let prog = td.write(
        "v9.matrix",
        r#"fn main() {
    let u = channel();
    assert_eq(u.capacity(), 0);
    let u0 = channel(0);
    assert_eq(u0.capacity(), 0);

    let bad = false;
    try { let _ = channel(-1); } catch e { bad = true; }
    assert(bad);

    let ch = channel(2);
    assert_eq(ch.capacity(), 2);
    assert_eq(ch.try_send(10), true);
    assert_eq(ch.try_send(20), true);
    assert_eq(ch.try_send(30), false);
    assert_eq(ch.recv(), 10);
    assert_eq(ch.try_send(30), true);
    assert_eq(ch.recv(), 20);
    assert_eq(ch.recv(), 30);

    // Concurrent bounded backpressure: producer sends 12 items into cap=2 channel.
    let p = spawn fn() {
        let i = 1;
        while i <= 12 {
            ch.send(i);
            i += 1;
        }
        ch.close();
    };
    let sum = 0;
    while true {
        let v = ch.recv();
        if v == null {
            break;
        }
        sum += v;
    }
    p.join();
    assert_eq(sum, 78);

    // try_send on closed channel throws.
    let closed_err = false;
    try { ch.try_send(99); } catch e { closed_err = true; }
    assert(closed_err);

    println("v9_ok");
    return 0;
}
"#,
    );

    #[cfg(feature = "native")]
    let engines: &[&str] = &["vm", "tree", "native"];
    #[cfg(not(feature = "native"))]
    let engines: &[&str] = &["vm", "tree"];

    for engine in engines {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "v9_ok");
    }
}

#[test]
fn plan1_p3_v10_v11_r9_5_reserved_devices_csv_sanitize_and_ring_buffer_cap() {
    let td = TempDir::new("plan1_v10_v11_r9_5");
    let csv_san = td.path.join("san.csv");
    let csv_raw = td.path.join("raw.csv");
    let p_san = csv_san.to_string_lossy().replace('\\', "/");
    let p_raw = csv_raw.to_string_lossy().replace('\\', "/");

    let prog = td.write(
        "p3_hygiene.matrix",
        &format!(
            r#"fn main() {{
    // V10: Windows reserved DOS device names rejected cleanly as err(...)
    let r1 = write_file("com1", "hello");
    assert(r1.is_err());
    let r2 = write_file("CON.txt", "hello");
    assert(r2.is_err());
    let r3 = write_file("sub/nul", "hello");
    assert(r3.is_err());
    let r4 = write_file_atomic("lpt1", "hello");
    assert(r4.is_err());
    let r5 = file_open("aux", "w");
    assert(r5.is_err());
    let r6 = write_csv("prn.csv", ["a"], [["b"]]);
    assert(r6.is_err());

    // V11: CSV formula neutralization opt-in (`sanitize: true`)
    let rows = [
        ["=SUM(A1:A2)", "+cmd|'/C calc'!A0", -42],
        ["@evil", "-1+1", 3.14]
    ];
    assert(write_csv("{p_san}", ["a", "b", "num"], rows, map("sanitize", true)).is_ok());
    let san_text = read_file("{p_san}").unwrap();
    assert(san_text.contains("'=SUM(A1:A2)"));
    assert(san_text.contains("'+cmd|'/C calc'!A0"));
    assert(san_text.contains("'@evil"));
    assert(san_text.contains("'-1+1"));
    assert(san_text.contains(",-42"));
    assert(san_text.contains(",3.14"));

    // Default sanitize=false remains backwards-compatible
    assert(write_csv("{p_raw}", ["a", "b", "num"], rows).is_ok());
    let raw_text = read_file("{p_raw}").unwrap();
    assert(raw_text.contains("=SUM(A1:A2)"));
    assert_eq(raw_text.contains("'=SUM(A1:A2)"), false);

    // R9-5: ring_buffer capacity ceiling (16,777,216)
    let rb_err1 = false;
    try {{ let _ = ring_buffer(9223372036854775807); }} catch e {{ rb_err1 = string(e).contains("too large"); }}
    assert(rb_err1);
    let rb_err2 = false;
    try {{ let _ = ring_buffer(16777217); }} catch e {{ rb_err2 = string(e).contains("too large"); }}
    assert(rb_err2);
    let rb_ok = ring_buffer(4);
    assert_eq(rb_ok.capacity(), 4);

    // LANG-F3: len(str) chars vs str.byte_len() UTF-8 bytes
    let emoji = "hi🚀";
    assert_eq(len(emoji), 3);
    assert_eq(emoji.byte_len(), 6);
    assert_eq(len(bytes(emoji)), 6);

    println("p3_hygiene_ok");
    return 0;
}}
"#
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
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "p3_hygiene_ok");
    }
}

#[test]
fn plan1_p3_bug37_50_link_fluent_chain_checks_instantly() {
    let td = TempDir::new("plan1_bug37_fluent_chain");
    let mut src = String::from(
        "class App {\n    public fn handler(self, path, cb) { return self; }\n}\nfn main() {\n    let app = App()",
    );
    for i in 0..50 {
        src.push_str(&format!(
            "\n        .handler(\"/r{i}\", fn(req) {{ return req; }})"
        ));
    }
    src.push_str(";\n    println(app);\n    return 0;\n}\n");
    let prog = td.write("fluent50.matrix", &src);

    let t0 = std::time::Instant::now();
    let out = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    let elapsed = t0.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "Rust check failed: {stderr}");
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "BUG-37 regression: 50-link fluent chain took {:?}",
        elapsed
    );

    let t1 = std::time::Instant::now();
    let sh = run_spid3r(
        &[
            "run",
            "--engine",
            "tree",
            "selfhost/main.matrix",
            "check",
            prog.to_str().unwrap(),
        ],
        None,
        &[],
    );
    let sh_elapsed = t1.elapsed();
    let sh_err = String::from_utf8_lossy(&sh.stderr);
    assert!(sh.status.success(), "Selfhost check failed: {sh_err}");
    // Running the full selfhost compiler under the unoptimized debug tree
    // interpreter in parallel with other tests takes ~11-15s on macos-15-intel,
    // whereas an O(2^50) regression hangs indefinitely.
    assert!(
        sh_elapsed < std::time::Duration::from_secs(30),
        "BUG-37 selfhost regression: 50-link fluent chain took {:?}",
        sh_elapsed
    );
}

#[test]
fn plan1_p3_bug42_bug43_self_receiver_and_library_builtin_shadow() {
    let td = TempDir::new("plan1_bug42_bug43");

    // BUG-42: stateless class method with unused `self` passes both Rust and selfhost.
    let self_prog = td.write(
        "stateless_self.matrix",
        r#"class Helper {
    public fn ping(self) -> string {
        return "pong";
    }
}
fn main() {
    let h = Helper();
    println(h.ping());
    return 0;
}
"#,
    );
    let chk_self = run_spid3r(
        &["check", "--deny-warnings", self_prog.to_str().unwrap()],
        None,
        &[],
    );
    assert!(
        chk_self.status.success(),
        "BUG-42 Rust check failed: {}",
        String::from_utf8_lossy(&chk_self.stderr)
    );
    let sh_self = run_spid3r(
        &[
            "run",
            "--engine",
            "tree",
            "selfhost/main.matrix",
            "check",
            self_prog.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        sh_self.status.success(),
        "BUG-42 selfhost check failed: {}",
        String::from_utf8_lossy(&sh_self.stderr)
    );

    // BUG-43: library module exporting `public fn list()` / `public fn set()` passes --deny-warnings.
    let state_mod = td.write(
        "State.matrix",
        r#"public fn list() {
    return [1, 2, 3];
}
public fn set(k, v) {
    return map(k, v);
}
"#,
    );
    let chk_mod = run_spid3r(
        &["check", "--deny-warnings", state_mod.to_str().unwrap()],
        None,
        &[],
    );
    assert!(
        chk_mod.status.success(),
        "BUG-43 library module check failed: {}",
        String::from_utf8_lossy(&chk_mod.stderr)
    );

    let entry = td.write(
        "app_entry.matrix",
        r#"import "State" as state;
fn main() {
    let xs = state.list();
    let m = state.set("a", xs.len());
    println(m["a"]);
    return 0;
}
"#,
    );
    let chk_entry = run_spid3r(
        &["check", "--deny-warnings", entry.to_str().unwrap()],
        None,
        &[],
    );
    assert!(
        chk_entry.status.success(),
        "BUG-43 importing entry check failed: {}",
        String::from_utf8_lossy(&chk_entry.stderr)
    );
}

#[test]
fn plan1_p3_lang_f2_nested_if_expression_in_branch() {
    let td = TempDir::new("plan1_lang_f2_nested_if");
    let prog = td.write(
        "nested_if.matrix",
        r#"fn pick(a, b, c) {
    let res = if a {
        if b {
            "ab"
        } else if c {
            "ac"
        } else {
            "a_only"
        }
    } else {
        if c {
            "c_only"
        } else {
            "none"
        }
    };
    return res;
}
fn main() {
    println(
        pick(true, true, false) + "|" +
        pick(true, false, true) + "|" +
        pick(true, false, false) + "|" +
        pick(false, false, true) + "|" +
        pick(false, false, false)
    );
    return 0;
}
"#,
    );

    // Selfhost check must also accept nested if-expressions.
    let sh_chk = run_spid3r(
        &[
            "run",
            "--engine",
            "tree",
            "selfhost/main.matrix",
            "check",
            prog.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        sh_chk.status.success(),
        "LANG-F2 selfhost check failed: {}",
        String::from_utf8_lossy(&sh_chk.stderr)
    );

    #[cfg(feature = "native")]
    let engines: &[&str] = &["vm", "tree", "native"];
    #[cfg(not(feature = "native"))]
    let engines: &[&str] = &["vm", "tree"];

    for engine in engines {
        let out = run_spid3r(
            &["run", "--engine", engine, prog.to_str().unwrap()],
            None,
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "engine={engine} failed: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "ab|ac|a_only|c_only|none",
            "engine={engine}"
        );
    }
}
