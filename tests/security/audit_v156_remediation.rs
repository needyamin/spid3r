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
// Phase 2 — Runtime & Concurrency (un-ignore as fixed)
// ============================================================================

#[test]
#[ignore = "Phase 2 (N4): unjoined throwing task error silently swallowed"]
fn phase2_n4_unjoined_task_throw_reported_to_stderr() {
    let td = TempDir::new("n4_throw");
    let prog = td.write(
        "unjoined.matrix",
        "fn main() { spawn(fn() { throw \"boom\"; }); println(\"main_done\"); return 0; }\n",
    );
    let out = run_spid3r(&["run", prog.to_str().unwrap()], None, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("boom"),
        "expected unjoined throw on stderr, got: {stderr}"
    );
}

// ============================================================================
// Phase 3 — Tier-1 JIT Stability (un-ignore as fixed)
// ============================================================================

#[cfg(feature = "native")]
#[test]
#[ignore = "Phase 3 (J1): LLVM instcombine fixpoint abort on while (k*k)%101 under --jit=eager"]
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
    let out = run_spid3r(&["run", "--jit=eager", prog.to_str().unwrap()], None, &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert_eq!(stdout.trim(), "250000195");
}

// ============================================================================
// Phase 4 — Semantic Checker & CLI Parity (un-ignore as fixed)
// ============================================================================

#[test]
#[ignore = "Phase 4 (N12): class extends Interface passes check"]
fn phase4_n12_class_extends_interface_fails_check() {
    let td = TempDir::new("n12_iface");
    let prog = td.write(
        "iface.matrix",
        "interface G { public fn greet(self) -> string; }\nclass C extends G { public fn greet(self) -> string { return \"hi\"; } }\nfn main() { return 0; }\n",
    );
    let out = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
#[ignore = "Phase 4 (N10): for-in over int passes check"]
fn phase4_n10_for_in_non_iterable_fails_check() {
    let td = TempDir::new("n10_forin");
    let prog = td.write(
        "forin.matrix",
        "fn main() { for i in 10 { println(i); } return 0; }\n",
    );
    let out = run_spid3r(&["check", prog.to_str().unwrap()], None, &[]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
#[ignore = "Phase 4 (N25): unused variable 'self' false positive on methods"]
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
#[ignore = "Phase 4 (N18): check --json prints empty stdout on clean file"]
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
