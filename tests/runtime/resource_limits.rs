//! Functional tests for the `spid3r run` resource-limit flags, the
//! `spid3r exec --sandbox` gate, and the `spid3r disasm` command.
//!
//! Exit codes: 0 success, 1 program error (compile or runtime), 2 usage
//! error, 4 invalid bytecode.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_spid3r")
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("spawn spid3r");
    let o = (out.status.code().unwrap_or(-1), out);
    let (code, out) = o;
    (
        code,
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// A unique scratch directory per test: the tests run in parallel and must
/// not race on shared files.
fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_resource_limits_{}", tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn write_in(dir: &std::path::Path, name: &str, src: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, src).expect("write");
    p
}

// ------------------------------------------------------------- --max-steps

const RUNAWAY: &str = r#"fn main() {
    let i = 0;
    while true {
        i = i + 1;
    }
    return 0;
}
"#;

/// `--max-steps` is a documented alias of `--budget`: the same cap, either
/// spelling, on both engines.
#[test]
fn max_steps_is_an_alias_of_budget_on_both_engines() {
    let dir = scratch_dir("alias");
    let p = write_in(&dir, "runaway.matrix", RUNAWAY);
    let path = p.to_str().unwrap().to_string();
    for engine in ["tree", "vm"] {
        for flag in ["--budget", "--max-steps"] {
            let mut args = vec!["run", flag, "500"];
            if engine == "vm" {
                args.push("--engine");
                args.push("vm");
            }
            args.push(&path);
            let (code, _out, err) = run(&args);
            assert_eq!(
                code, 1,
                "[{} {}] the budget is a fatal program error: {err}",
                engine, flag
            );
            assert!(
                err.contains("execution budget exhausted"),
                "[{} {}] expected the budget diagnostic: {err}",
                engine,
                flag
            );
        }
    }
}

#[test]
fn a_small_program_runs_under_a_generous_cap() {
    let dir = scratch_dir("generous");
    let p = write_in(
        &dir,
        "ten_iterations.matrix",
        r#"fn main() {
    let i = 0;
    while i < 10 {
        i = i + 1;
    }
    println(i);
    return 0;
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    for flag in ["--budget", "--max-steps"] {
        let (code, out, err) = run(&["run", "--engine", "vm", flag, "100000", &path]);
        assert_eq!(code, 0, "[{flag}] {err}");
        assert!(out.contains("10"), "[{flag}] stdout: {out}");
    }
}

#[test]
fn both_step_spellings_are_a_usage_error() {
    let dir = scratch_dir("both_flags");
    let p = write_in(&dir, "ok.matrix", "fn main() {\n    return 0;\n}\n");
    let path = p.to_str().unwrap().to_string();
    let (code, _, err) = run(&["run", "--max-steps", "5", "--budget", "9", &path]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = run(&["run", "--max-steps=5", "--budget=9", &path]);
    assert_eq!(code, 2, "{err}");
}

#[test]
fn max_steps_rejects_bad_values_as_usage_errors() {
    let dir = scratch_dir("bad_values");
    let p = write_in(&dir, "ok.matrix", "fn main() {\n    return 0;\n}\n");
    let path = p.to_str().unwrap().to_string();
    let (code, _, err) = run(&["run", "--max-steps", "abc", &path]);
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = run(&["run", "--max-steps", &path]);
    assert_eq!(code, 2, "{err}");
}

// -------------------------------------------------------- --max-call-depth

#[test]
fn max_call_depth_names_the_limit_on_both_engines() {
    let dir = scratch_dir("deep");
    let p = write_in(
        &dir,
        "deep.matrix",
        r#"fn f(n) {
    if n <= 0 { return 0; }
    return f(n - 1);
}
fn main() {
    return f(100);
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    for engine in ["tree", "vm"] {
        let mut args = vec!["run", "--max-call-depth", "10"];
        if engine == "vm" {
            args.push("--engine");
            args.push("vm");
        }
        args.push(&path);
        let (code, _out, err) = run(&args);
        assert_eq!(
            code, 1,
            "[{}] depth overflow is a program error: {err}",
            engine
        );
        assert!(
            err.contains("stack overflow: call depth limit reached (limit 10)"),
            "[{}] the diagnostic names the limit: {err}",
            engine
        );
    }
}

#[test]
fn default_call_depth_still_reports_the_untouched_message() {
    let dir = scratch_dir("infinite_recursion");
    let p = write_in(
        &dir,
        "infinite_recursion.matrix",
        "fn f() {\n    return f();\n}\nfn main() {\n    return f();\n}\n",
    );
    let path = p.to_str().unwrap().to_string();
    for engine in ["tree", "vm"] {
        let mut args = vec!["run"];
        if engine == "vm" {
            args.push("--engine");
            args.push("vm");
        }
        args.push(&path);
        let (code, _, err) = run(&args);
        assert_eq!(code, 1, "[{engine}] {err}");
        assert!(
            err.contains("stack overflow: call depth limit reached"),
            "[{engine}] {err}"
        );
    }
}

#[test]
fn max_call_depth_rejects_zero_as_a_usage_error() {
    let dir = scratch_dir("depth_zero");
    let p = write_in(&dir, "ok2.matrix", "fn main() {\n    return 0;\n}\n");
    let path = p.to_str().unwrap().to_string();
    let (code, _, err) = run(&["run", "--max-call-depth", "0", &path]);
    assert_eq!(code, 2, "{err}");
}

// --------------------------------------------------------------- --sandbox

#[test]
fn sandbox_blocks_filesystem_on_both_engines_and_stays_catchable() {
    let dir = scratch_dir("read_attempt");
    let p = write_in(
        &dir,
        "read_attempt.matrix",
        r#"fn main() {
    try {
        let s = read_file("Cargo.toml");
        println("leaked");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    for engine in ["tree", "vm"] {
        let mut args = vec!["run", "--sandbox"];
        if engine == "vm" {
            args.push("--engine");
            args.push("vm");
        }
        args.push(&path);
        let (code, out, err) = run(&args);
        assert_eq!(code, 0, "[{engine}] the denial is catchable: {err}");
        assert!(
            out.contains("caught: sandboxed: filesystem access denied"),
            "[{engine}] stdout: {out}"
        );
    }
}

#[test]
fn sandbox_blocks_network_and_process_access() {
    let dir = scratch_dir("net_attempt");
    let p = write_in(
        &dir,
        "net_attempt.matrix",
        r#"fn main() {
    try {
        tcp_connect("127.0.0.1", 9);
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    let (code, out, err) = run(&["run", "--engine", "vm", "--sandbox", &path]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: network access denied"),
        "stdout: {out}"
    );

    let dir = scratch_dir("proc_attempt");
    let p = write_in(
        &dir,
        "proc_attempt.matrix",
        r#"fn main() {
    try {
        spawn_process("cmd", ["/c", "echo hi"]);
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    let (code, out, err) = run(&["run", "--engine", "vm", "--sandbox", &path]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: process access denied"),
        "stdout: {out}"
    );
}

#[test]
fn sandbox_reaches_into_imported_modules() {
    // The module body installs its own stdlib; the sandbox must gate there
    // too, or an import would re-arm the filesystem.
    let dir = scratch_dir("module");
    std::fs::write(
        dir.join("helper.matrix"),
        "public fn go() {\n    return read_file(\"Cargo.toml\");\n}\n",
    )
    .expect("write module");
    let p = write_in(
        &dir,
        "moduser.matrix",
        r#"import "helper" as h;
fn main() {
    try {
        let s = h.go();
        println("leaked");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    // Run in the scratch dir so `import "helper"` resolves.
    let out = Command::new(bin())
        .args(["run", "--engine", "vm", "--sandbox", &path])
        .current_dir(&dir)
        .output()
        .expect("spawn spid3r");
    assert_eq!(out.status.code().unwrap_or(-1), 0);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("caught: sandboxed: filesystem access denied"),
        "stdout: {stdout}"
    );
}

#[test]
fn sandbox_applies_to_exec_too() {
    // exec is the untrusted-bytecode distribution path: the same gate must
    // arm there, and the denial must be catchable by the bytecode program.
    let dir = scratch_dir("exec_sandbox");
    let src = write_in(
        &dir,
        "reader.matrix",
        r#"fn main() {
    try {
        let s = read_file("Cargo.toml");
        println("leaked");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let outc = dir.join("reader.matrixc");
    let outc_str = outc.to_str().unwrap().to_string();
    let (code, _, err) = run(&["compile", src.to_str().unwrap(), "-o", &outc_str]);
    assert_eq!(code, 0, "{err}");

    // Without --sandbox the native actually runs: the read succeeds (cargo
    // test's cwd is the package root, so Cargo.toml exists) and the program
    // reports the leak with its own exit code.
    let (code, out, _) = run(&["exec", &outc_str]);
    assert_eq!(code, 1, "the program's own exit code is not the CLI's");
    assert!(out.contains("leaked"), "unsandboxed exec: {out}");
    assert!(!out.contains("sandboxed"), "unsandboxed exec: {out}");

    // With --sandbox the native is denied before it can touch the disk, and
    // the denial is catchable by the bytecode program.
    let (code, out, err) = run(&["exec", "--sandbox", &outc_str]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: filesystem access denied"),
        "stdout: {out}"
    );
}

#[test]
fn sandbox_blocks_environment_access_on_run() {
    let dir = scratch_dir("env_run");
    let p = write_in(
        &dir,
        "env_attempt.matrix",
        r#"fn main() {
    try {
        let v = env("PATH");
        println("leaked env");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    let (code, out, err) = run(&["run", "--engine", "vm", "--sandbox", &path]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: environment access denied"),
        "stdout: {out}"
    );

    let dir = scratch_dir("env_set_run");
    let p = write_in(
        &dir,
        "env_set_attempt.matrix",
        r#"fn main() {
    try {
        env_set("SPID3R_SANDBOX_PROBE", "1");
        println("mutated env");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let path = p.to_str().unwrap().to_string();
    let (code, out, err) = run(&["run", "--engine", "vm", "--sandbox", &path]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: environment access denied"),
        "stdout: {out}"
    );
}

#[test]
fn sandbox_blocks_environment_access_on_exec() {
    let dir = scratch_dir("env_exec");
    let src = write_in(
        &dir,
        "env_reader.matrix",
        r#"fn main() {
    try {
        let v = env("PATH");
        println("leaked env");
        return 1;
    } catch e {
        println("caught: " + string(e));
        return 0;
    }
}
"#,
    );
    let outc = dir.join("env_reader.matrixc");
    let outc_str = outc.to_str().unwrap().to_string();
    let (code, _, err) = run(&["compile", src.to_str().unwrap(), "-o", &outc_str]);
    assert_eq!(code, 0, "{err}");

    // Without --sandbox the environment is readable (the program reports it
    // with its own exit code).
    let (code, out, _) = run(&["exec", &outc_str]);
    assert_eq!(code, 1, "the program's own exit code is not the CLI's");
    assert!(out.contains("leaked env"), "unsandboxed exec: {out}");

    // With --sandbox the read is denied before it reaches the host.
    let (code, out, err) = run(&["exec", "--sandbox", &outc_str]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("caught: sandboxed: environment access denied"),
        "stdout: {out}"
    );
}

// -------------------------------------------------------------- disasm

#[test]
fn disasm_prints_a_readable_disassembly() {
    let dir = scratch_dir("disasm_ok");
    let p = write_in(&dir, "tiny.matrix", "fn main() {\n    return 0;\n}\n");
    let path = p.to_str().unwrap().to_string();
    let out_path = dir.join("tiny.matrixc");
    let outc = out_path.to_str().unwrap().to_string();
    let (code, _, err) = run(&["compile", &path, "-o", &outc]);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = run(&["disasm", &outc]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("CONSTANT") || out.contains("Return"),
        "the disassembly lists opcodes: {out}"
    );
}

#[test]
fn disasm_exits_4_on_a_corrupt_bytecode_file() {
    let dir = scratch_dir("disasm_corrupt");
    let p = dir.join("corrupt.matrixc");
    std::fs::write(&p, b"this is not bytecode").expect("write");
    let path = p.to_str().unwrap().to_string();
    let (code, _, err) = run(&["disasm", &path]);
    assert_eq!(code, 4, "{err}");
    assert!(err.contains("error[vm]"), "{err}");
}

#[test]
fn disasm_usage_errors_exit_2() {
    let (code, _, _) = run(&["disasm"]);
    assert_eq!(code, 2);
    let (code, _, _) = run(&["disasm", "missing-file.matrixc"]);
    assert_eq!(code, 2);
}

#[test]
fn exec_also_exits_4_on_a_corrupt_bytecode_file() {
    let dir = scratch_dir("exec_corrupt");
    let p = dir.join("corrupt2.matrixc");
    std::fs::write(&p, b"truncated").expect("write");
    let path = p.to_str().unwrap().to_string();
    let (code, _, _) = run(&["exec", &path]);
    assert_eq!(code, 4);
}

// ------------------------------------------------- exit-code contract

#[test]
fn exit_code_contract() {
    let dir = scratch_dir("contract");

    // 0 — success.
    let p = write_in(
        &dir,
        "contract_ok.matrix",
        "fn main() {\n    return 0;\n}\n",
    );
    let (code, _, _) = run(&["run", p.to_str().unwrap()]);
    assert_eq!(code, 0);

    // 1 — program error (compile failure or runtime failure).
    let p = write_in(
        &dir,
        "contract_broken.matrix",
        "fn main() {\n    let x = ;\n    return 0;\n}\n",
    );
    let (code, _, _) = run(&["run", p.to_str().unwrap()]);
    assert_eq!(code, 1);

    let p = write_in(
        &dir,
        "contract_throw.matrix",
        "fn main() {\n    throw \"boom\";\n}\n",
    );
    let (code, _, _) = run(&["run", p.to_str().unwrap()]);
    assert_eq!(code, 1);

    // 2 — usage error.
    let (code, _, _) = run(&["run", "--bogus-flag"]);
    assert_eq!(code, 2);

    // 4 — invalid bytecode.
    let p = dir.join("contract_bad.matrixc");
    std::fs::write(&p, b"junk").expect("write");
    let (code, _, _) = run(&["disasm", p.to_str().unwrap()]);
    assert_eq!(code, 4);
}

#[test]
fn disasm_and_compile_dump_handle_try_catch_super_and_shipped_examples() {
    let dir = scratch_dir("disasm_try_super");
    let src = r#"class Base {
    public fn greet(self, name) {
        return "hi " + name;
    }
}

class Child extends Base {
    public fn greet(self, name) {
        try {
            if name == "" { throw "empty"; }
            return super.greet(name);
        } catch (e) {
            return "err:" + string(e);
        }
    }
}

fn main() {
    let c = Child();
    println(c.greet("spid3r"));
    return 0;
}
"#;
    let p = write_in(&dir, "super_try.matrix", src);
    let outc = dir.join("super_try.matrixc");
    let (code, dump, err) = run(&[
        "compile",
        "--dump",
        p.to_str().unwrap(),
        "-o",
        outc.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "compile --dump failed: {err}");
    assert!(dump.contains("Try"), "expected Try in dump:\n{dump}");
    assert!(
        dump.contains("SuperMethod") && dump.contains("argc"),
        "expected SuperMethod with argc in dump:\n{dump}"
    );
    let (code, dis, err) = run(&["disasm", outc.to_str().unwrap()]);
    assert_eq!(code, 0, "disasm failed: {err}");
    assert!(dis.contains("Try") && dis.contains("SuperMethod"), "{dis}");

    for ex in [
        "examples/error_handling.matrix",
        "examples/graph.matrix",
        "examples/map.matrix",
        "examples/stack.matrix",
    ] {
        let ex_out = dir.join(format!(
            "{}.matrixc",
            std::path::Path::new(ex)
                .file_stem()
                .unwrap()
                .to_string_lossy()
        ));
        let (code, _, err) = run(&["compile", "--dump", ex, "-o", ex_out.to_str().unwrap()]);
        assert_eq!(code, 0, "compile --dump {ex} failed: {err}");
        let (code, _, err) = run(&["disasm", ex_out.to_str().unwrap()]);
        assert_eq!(code, 0, "disasm {ex} failed: {err}");
    }
}

#[test]
fn exponential_string_and_list_doubling_never_aborts_under_budget() {
    let dir = scratch_dir("oom_budget");
    let str_file = write_in(
        &dir,
        "oom_str.matrix",
        r#"fn main() {
    let s = "ab";
    let i = 0;
    while i < 40 {
        s += s;
        i += 1;
    }
    return 0;
}
"#,
    );
    let list_file = write_in(
        &dir,
        "oom_list.matrix",
        r#"fn main() {
    let l = [0];
    let i = 0;
    while i < 40 {
        l.append(l);
        i += 1;
    }
    return 0;
}
"#,
    );

    for engine in ["tree", "vm"] {
        for target in [&str_file, &list_file] {
            let start = std::time::Instant::now();
            let mut args = vec!["run", "--budget", "500"];
            if engine == "vm" {
                args.push("--engine");
                args.push("vm");
            }
            args.push(target.to_str().unwrap());
            let (code, _out, err) = run(&args);
            assert_eq!(
                code,
                1,
                "[{engine} {}] expected clean exit 1 (not abort), stderr: {err}",
                target.display()
            );
            assert!(
                err.contains("out of memory") || err.contains("execution budget exhausted"),
                "[{engine} {}] expected catchable OOM or budget error, got: {err}",
                target.display()
            );
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "[{engine} {}] took {:?}",
                target.display(),
                start.elapsed()
            );
        }
    }
}

/// Audit A-2: under `--sandbox` or `security.deny_filesystem`, `import` cannot
/// probe arbitrary non-`.matrix`/`.mt` disk files and parse errors in imported
/// files do not quote raw file lines onto stderr; under `security.basedir`,
/// out-of-basedir disk imports are rejected while embedded stdlib imports work.
#[test]
fn import_hardened_under_sandbox_and_basedir() {
    let dir = scratch_dir("import_a2");
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, "TOP_SECRET_LINE_SHOULD_NOT_LEAK\n").unwrap();

    // 1. --sandbox must refuse bare non-.matrix file import (`secret.txt`).
    let p_secret = write_in(
        &dir,
        "probe_secret.matrix",
        "import \"secret.txt\";\nfn main() { return 0; }\n",
    );
    let out = Command::new(bin())
        .args(["run", "--sandbox", p_secret.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn spid3r");
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("not found"), "{err}");
    assert!(!err.contains("TOP_SECRET_LINE_SHOULD_NOT_LEAK"), "{err}");

    // 2. Parse error in an imported `.matrix` file under `--sandbox` must NOT
    //    quote raw source lines from disk.
    write_in(&dir, "broken_mod.matrix", "let SECRET_IMPORT_TOKEN = @;\n");
    let p_broken = write_in(
        &dir,
        "probe_broken.matrix",
        "import \"broken_mod\";\nfn main() { return 0; }\n",
    );
    let out_b = Command::new(bin())
        .args(["run", "--sandbox", p_broken.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn spid3r");
    assert_eq!(out_b.status.code(), Some(1));
    let err_b = String::from_utf8_lossy(&out_b.stderr);
    assert!(
        !err_b.contains("SECRET_IMPORT_TOKEN"),
        "sandboxed diagnostic leaked imported source line: {err_b}"
    );

    // 3. Under `security.basedir`, disk import outside basedir fails while
    //    in-basedir import + embedded stdlib (`semver`) succeed.
    let inside = dir.join("inside");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        outside.join("ext_mod.matrix"),
        "public fn nope() { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        inside.join("local_mod.matrix"),
        "public fn ok_val() { return 7; }\n",
    )
    .unwrap();
    let ini = dir.join("bd.ini");
    std::fs::write(
        &ini,
        format!(
            "[security]\nbasedir = {}\n",
            inside.to_str().unwrap().replace('\\', "/")
        ),
    )
    .unwrap();

    let p_out = write_in(
        &inside,
        "try_outside.matrix",
        "import \"ext_mod\";\nfn main() { return 0; }\n",
    );
    let out_bd_fail = Command::new(bin())
        .env("SPID3R_INI", &ini)
        .env("SPID3R_PATH", outside.to_str().unwrap())
        .args(["run", p_out.to_str().unwrap()])
        .current_dir(&inside)
        .output()
        .expect("spawn spid3r");
    assert_eq!(
        out_bd_fail.status.code(),
        Some(1),
        "outside basedir disk import must fail"
    );

    let p_in = write_in(
        &inside,
        "try_inside.matrix",
        "import \"local_mod\";\nimport \"semver\";\nfn main() { println(ok_val()); return 0; }\n",
    );
    let out_bd_ok = Command::new(bin())
        .env("SPID3R_INI", &ini)
        .args(["run", p_in.to_str().unwrap()])
        .current_dir(&inside)
        .output()
        .expect("spawn spid3r");
    assert_eq!(
        out_bd_ok.status.code(),
        Some(0),
        "in-basedir + embedded import failed: {}",
        String::from_utf8_lossy(&out_bd_ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_bd_ok.stdout).trim(), "7");

    // 4. Phase 4 / N-6: under `security.deny_filesystem = true`, disk imports
    //    are refused before reading/parsing (no path or token disclosure), while
    //    embedded stdlib imports (`semver`) continue to work.
    let deny_ini = dir.join("deny_fs.ini");
    std::fs::write(&deny_ini, "[security]\ndeny_filesystem = true\n").unwrap();
    write_in(&dir, "secret_mod.matrix", "let UNIQUE_LEAK_TOKEN = @;\n");
    let p_deny_disk = write_in(
        &dir,
        "try_deny_disk.matrix",
        "import \"secret_mod\";\nfn main() { return 0; }\n",
    );
    let out_deny = Command::new(bin())
        .env("SPID3R_INI", &deny_ini)
        .args(["run", p_deny_disk.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn spid3r");
    assert_eq!(out_deny.status.code(), Some(1));
    let err_deny = String::from_utf8_lossy(&out_deny.stderr);
    assert!(
        err_deny.contains("denied"),
        "deny_filesystem must refuse disk import before reading: {err_deny}"
    );
    assert!(
        !err_deny.contains("UNIQUE_LEAK_TOKEN") && !err_deny.contains("secret_mod.matrix"),
        "deny_filesystem diagnostic leaked path or token: {err_deny}"
    );

    let p_deny_emb = write_in(
        &dir,
        "try_deny_emb.matrix",
        "import \"semver\";\nfn main() { println(compare(\"1.2.3\", \"1.2.3\") == 0); return 0; }\n",
    );
    let out_emb = Command::new(bin())
        .env("SPID3R_INI", &deny_ini)
        .args(["run", p_deny_emb.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn spid3r");
    assert_eq!(
        out_emb.status.code(),
        Some(0),
        "embedded stdlib import must work under deny_filesystem: {}",
        String::from_utf8_lossy(&out_emb.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_emb.stdout).trim(), "true");

    // 5. Phase 4 / N-6: under `--sandbox`, even a parse error in a sibling
    //    `.matrix` import must not reveal its disk path or offending token text.
    assert!(
        !err_b.contains("broken_mod.matrix") && !err_b.contains('@'),
        "sandboxed import parse error leaked disk path or offending token: {err_b}"
    );
}
