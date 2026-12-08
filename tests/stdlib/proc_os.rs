//! Integration tests for Phase 1 (`src/stdlib/proc.rs`):
//! - 11 piped child process supervision natives (`proc_spawn`..`proc_close`)
//! - 5 minimal OS identity natives (`os_name`, `os_arch`, `os_pid`, `os_hostname`, `os_cpu_count`)
//! - YamGC quiescence while blocked in `proc_read_line`
//! - Sandbox, `security.deny_process`, and `security.basedir` (`cwd`) enforcement
//! - Full parity across Tree, VM, and AOT engines.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_p1_proc_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn run_engine(dir: &PathBuf, engine: &str, name: &str, src: &str) -> (i32, String, String) {
    let path = dir.join(format!("{}_{}.matrix", name, engine));
    std::fs::write(&path, src).expect("write script");
    let out = Command::new(bin())
        .args(["run", "--engine", engine, path.to_str().unwrap()])
        .current_dir(dir)
        .output()
        .expect("spawn spid3r");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
    )
}

#[test]
fn proc_interactive_echo_and_os_identity_three_engines() {
    let dir = scratch_dir("echo_3eng");
    let echo_src = r#"fn main() {
    let tag = env("SPID3R_ECHO_TAG").unwrap_or("echo");
    let i = 0;
    while i < 100 {
        let line = read_line();
        if line == null {
            break;
        }
        println(tag + ":" + string(line));
        i = i + 1;
    }
    return 0;
}
"#;
    let child_src = dir.join("child_echo.matrix");
    std::fs::write(&child_src, echo_src).expect("write child_echo");
    let (child_cmd_lit, child_args_lit) = if cfg!(feature = "native") {
        let child_exe = dir.join(if cfg!(windows) {
            "child_echo.exe"
        } else {
            "child_echo"
        });
        let build_child = Command::new(bin())
            .args([
                "build",
                child_src.to_str().unwrap(),
                "-o",
                child_exe.to_str().unwrap(),
            ])
            .current_dir(&dir)
            .output()
            .expect("build child");
        assert_eq!(
            build_child.status.code(),
            Some(0),
            "build child failed: {}",
            String::from_utf8_lossy(&build_child.stderr)
        );
        (
            child_exe.to_str().unwrap().replace('\\', "\\\\"),
            "[]".to_string(),
        )
    } else {
        (
            bin().to_str().unwrap().replace('\\', "\\\\"),
            format!(
                "[\"run\", \"--engine\", \"vm\", \"{}\"]",
                child_src.to_str().unwrap().replace('\\', "\\\\")
            ),
        )
    };
    let parent_src = format!(
        r#"fn main() {{
    assert(os_name() == "windows" || os_name() == "linux" || os_name() == "macos");
    assert(len(os_arch()) > 0);
    assert(os_pid() > 0);
    assert(os_cpu_count() >= 1);
    let _hn = os_hostname();

    let opts = map("hidden", true, "env", map("SPID3R_ECHO_TAG", "oktag"));
    let h = proc_spawn("{exe}", {args}, opts).unwrap();
    let pid = proc_pid(h).unwrap();
    assert(pid > 0);
    assert_eq(proc_try_wait(h), ok(null));

    assert_eq(proc_write(h, "alpha\n"), ok(6));
    assert_eq(proc_write(h, bytes([98, 101, 116, 97, 10])), ok(5));

    assert_eq(proc_read_line(h, 5000), ok("oktag:alpha"));
    assert_eq(proc_read_line(h, 5000), ok("oktag:beta"));

    assert_eq(proc_close_stdin(h), ok(true));
    assert_eq(proc_read_line(h, 5000), ok(null));

    assert_eq(proc_wait(h, 5000), ok(0));
    assert_eq(proc_try_wait(h), ok(0));
    assert_eq(proc_close(h), ok(true));
    assert(is_err(proc_read(h, 16, 10)));

    println("THREE_ENGINE_OK");
    return 0;
}}
"#,
        exe = child_cmd_lit,
        args = child_args_lit
    );

    for engine in ["tree", "vm"] {
        let (code, stdout, stderr) = run_engine(&dir, engine, "parent", &parent_src);
        assert_eq!(
            code, 0,
            "{} failed (code {}): stdout={} stderr={}",
            engine, code, stdout, stderr
        );
        assert!(
            stdout.contains("THREE_ENGINE_OK"),
            "{} missing marker: {}",
            engine,
            stdout
        );
    }

    if cfg!(feature = "native") {
        // Also verify AOT (`spid3r build`)
        let parent_file = dir.join("parent_aot.matrix");
        std::fs::write(&parent_file, &parent_src).expect("write parent_aot");
        let parent_exe = dir.join(if cfg!(windows) {
            "parent_aot.exe"
        } else {
            "parent_aot"
        });
        let build_parent = Command::new(bin())
            .args([
                "build",
                parent_file.to_str().unwrap(),
                "-o",
                parent_exe.to_str().unwrap(),
            ])
            .current_dir(&dir)
            .output()
            .expect("build parent aot");
        assert_eq!(
            build_parent.status.code(),
            Some(0),
            "AOT build failed: {}",
            String::from_utf8_lossy(&build_parent.stderr)
        );
        let run_aot = Command::new(&parent_exe)
            .current_dir(&dir)
            .output()
            .expect("run aot parent");
        let aot_out = String::from_utf8_lossy(&run_aot.stdout).replace("\r\n", "\n");
        assert_eq!(
            run_aot.status.code(),
            Some(0),
            "AOT run failed: stdout={} stderr={}",
            aot_out,
            String::from_utf8_lossy(&run_aot.stderr)
        );
        assert!(
            aot_out.contains("THREE_ENGINE_OK"),
            "AOT output: {}",
            aot_out
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_lsp_content_length_framing() {
    let dir = scratch_dir("lsp");
    let child_code = r#"fn main() {
    let hdr = read_line();
    let blank = read_line();
    if hdr != null && blank != null {
        let body = "{\"id\":1,\"ok\":true}";
        let cl = string(len(body));
        print("Content-Length: " + cl + "\r\n\r\n" + body);
    }
    return 0;
}
"#;
    let child_path = dir.join("lsp_child.matrix");
    std::fs::write(&child_path, child_code).expect("write lsp child");

    let parent_code = format!(
        r#"fn main() {{
    let sp = "{sp}";
    let child = "{child}";
    let h = proc_spawn(sp, ["run", "--engine", "vm", child], map("hidden", true)).unwrap();

    assert_eq(proc_write(h, "Content-Length: 2\r\n\r\n"), ok(21));
    assert_eq(proc_read_line(h, 5000), ok("Content-Length: 18"));
    assert_eq(proc_read_line(h, 5000), ok(""));

    let raw = proc_read(h, 18, 5000).unwrap();
    assert_eq(len(raw), 18);
    let body = raw.to_string().unwrap();
    assert_eq(body, "{{\"id\":1,\"ok\":true}}");

    assert_eq(proc_read(h, 64, 5000), ok(bytes([])));
    assert_eq(proc_wait(h, 5000), ok(0));
    assert_eq(proc_close(h), ok(true));
    println("LSP_FRAMING_OK");
    return 0;
}}
"#,
        sp = bin().to_str().unwrap().replace('\\', "\\\\"),
        child = child_path.to_str().unwrap().replace('\\', "\\\\")
    );

    let (code, stdout, stderr) = run_engine(&dir, "vm", "lsp_parent", &parent_code);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("LSP_FRAMING_OK"), "stdout: {}", stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_stderr_separate_and_merged() {
    let dir = scratch_dir("stderr");
    let child_code = r#"fn main() {
    println("OUT_1");
    eprint("ERR_1\n");
    return 0;
}
"#;
    let child_path = dir.join("err_child.matrix");
    std::fs::write(&child_path, child_code).expect("write child");

    let parent_code = format!(
        r#"fn main() {{
    let sp = "{sp}";
    let child = "{child}";

    // Separate streams
    let h1 = proc_spawn(sp, ["run", "--engine", "vm", child], map("hidden", true)).unwrap();
    assert_eq(proc_read_line(h1, 5000), ok("OUT_1"));
    let ebytes = proc_read_err(h1, 1024, 5000).unwrap();
    let etext = ebytes.to_string().unwrap();
    assert(etext.contains("ERR_1"));
    assert_eq(proc_wait(h1, 5000), ok(0));
    assert_eq(proc_close(h1), ok(true));

    // Merged stderr into stdout
    let h2 = proc_spawn(sp, ["run", "--engine", "vm", child], map("hidden", true, "merge_stderr", true)).unwrap();
    assert_eq(proc_read_err(h2, 64, 100), ok(bytes([])));
    let l1 = proc_read_line(h2, 5000).unwrap();
    let l2 = proc_read_line(h2, 5000).unwrap();
    let combined = string(l1) + "|" + string(l2);
    assert(combined.contains("OUT_1") && combined.contains("ERR_1"));
    assert_eq(proc_wait(h2, 5000), ok(0));
    assert_eq(proc_close(h2), ok(true));

    println("STDERR_OK");
    return 0;
}}
"#,
        sp = bin().to_str().unwrap().replace('\\', "\\\\"),
        child = child_path.to_str().unwrap().replace('\\', "\\\\")
    );

    let (code, stdout, stderr) = run_engine(&dir, "vm", "stderr_parent", &parent_code);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("STDERR_OK"), "stdout: {}", stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_timeouts_and_kill_reap() {
    let dir = scratch_dir("kill");
    let sleeper_code = r#"fn main() {
    sleep_ms(5000);
    return 0;
}
"#;
    let sleeper_path = dir.join("sleeper.matrix");
    std::fs::write(&sleeper_path, sleeper_code).expect("write sleeper");

    let parent_code = format!(
        r#"fn main() {{
    let sp = "{sp}";
    let child = "{child}";
    let h = proc_spawn(sp, ["run", "--engine", "vm", child], map("hidden", true)).unwrap();

    assert_eq(proc_try_wait(h), ok(null));
    assert(is_err(proc_read_line(h, 40)));
    assert(is_err(proc_read(h, 64, 40)));
    assert(is_err(proc_wait(h, 40)));

    assert_eq(proc_kill(h), ok(true));
    assert(is_ok(proc_wait(h, 3000)));
    assert_eq(proc_close(h), ok(true));

    println("TIMEOUT_KILL_OK");
    return 0;
}}
"#,
        sp = bin().to_str().unwrap().replace('\\', "\\\\"),
        child = sleeper_path.to_str().unwrap().replace('\\', "\\\\")
    );

    let (code, stdout, stderr) = run_engine(&dir, "vm", "kill_parent", &parent_code);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("TIMEOUT_KILL_OK"), "stdout: {}", stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_yamgc_quiescence_while_reader_blocked() {
    let dir = scratch_dir("gc_quiesce");
    let echo_path = dir.join("echo.matrix");
    std::fs::write(
        &echo_path,
        r#"fn main() {
    let line = read_line();
    if line != null {
        println("wake:" + string(line));
    }
    return 0;
}
"#,
    )
    .expect("write echo");

    let parent_code = format!(
        r#"fn main() {{
    let sp = "{sp}";
    let child = "{child}";
    let h = proc_spawn(sp, ["run", "--engine", "vm", child], map("hidden", true)).unwrap();

    let ch = channel();
    let t = spawn(fn() {{
        let line = proc_read_line(h, 5000);
        ch.send(line);
    }});

    sleep_ms(60);
    gc_collect();
    assert_eq(proc_write(h, "ping\n"), ok(5));
    let got = ch.recv();
    t.join();
    assert_eq(got, ok("wake:ping"));
    assert_eq(proc_wait(h, 5000), ok(0));
    assert_eq(proc_close(h), ok(true));

    println("GC_QUIESCE_OK");
    return 0;
}}
"#,
        sp = bin().to_str().unwrap().replace('\\', "\\\\"),
        child = echo_path.to_str().unwrap().replace('\\', "\\\\")
    );

    let (code, stdout, stderr) = run_engine(&dir, "vm", "gc_parent", &parent_code);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("GC_QUIESCE_OK"), "stdout: {}", stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_sandbox_deny_process_and_basedir_enforcement() {
    let dir = scratch_dir("sec");
    let inside = dir.join("inside");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&inside).expect("mkdir inside");
    std::fs::create_dir_all(&outside).expect("mkdir outside");

    // 1. --sandbox denies proc_* natives
    let sb_script = dir.join("sb.matrix");
    std::fs::write(
        &sb_script,
        r#"fn main() {
    let blocked = 0;
    try { let _ = proc_spawn("echo", ["hi"]); } catch (e) { blocked = blocked + 1; }
    try { let _ = proc_pid(1); } catch (e) { blocked = blocked + 1; }
    try { let _ = proc_kill(1); } catch (e) { blocked = blocked + 1; }
    assert_eq(blocked, 3);
    assert(len(os_name()) > 0);
    println("SANDBOX_OK");
    return 0;
}
"#,
    )
    .expect("write sb");
    let out_sb = Command::new(bin())
        .args(["run", "--sandbox", sb_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run sandbox");
    assert_eq!(
        out_sb.status.code(),
        Some(0),
        "sandbox stdout={} stderr={}",
        String::from_utf8_lossy(&out_sb.stdout),
        String::from_utf8_lossy(&out_sb.stderr)
    );
    assert!(String::from_utf8_lossy(&out_sb.stdout).contains("SANDBOX_OK"));

    // 2. SPID3R_INI deny_process = true denies proc_spawn while OS identity still works
    let ini_deny = dir.join("deny_proc.ini");
    std::fs::write(&ini_deny, "[security]\ndeny_process = true\n").expect("write ini");
    let deny_script = dir.join("deny.matrix");
    std::fs::write(
        &deny_script,
        r#"fn main() {
    let caught = false;
    try { let _ = proc_spawn("echo", ["hi"]); } catch (e) { caught = true; }
    assert(caught);
    assert(os_cpu_count() >= 1);
    println("DENY_PROC_OK");
    return 0;
}
"#,
    )
    .expect("write deny");
    let out_deny = Command::new(bin())
        .env("SPID3R_INI", &ini_deny)
        .args(["run", deny_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run deny");
    assert_eq!(
        out_deny.status.code(),
        Some(0),
        "deny stderr={}",
        String::from_utf8_lossy(&out_deny.stderr)
    );
    assert!(String::from_utf8_lossy(&out_deny.stdout).contains("DENY_PROC_OK"));

    // 3. security.basedir rejects proc_spawn with outside cwd
    let ini_bd = dir.join("basedir.ini");
    std::fs::write(
        &ini_bd,
        format!("[security]\nbasedir = {}\n", inside.display()),
    )
    .expect("write basedir ini");
    let bd_script = dir.join("bd.matrix");
    std::fs::write(
        &bd_script,
        format!(
            r#"fn main() {{
    let blocked = false;
    try {{
        let _ = proc_spawn("echo", ["hi"], map("cwd", "{out}"));
    }} catch (e) {{
        blocked = true;
    }}
    assert(blocked);
    println("BASEDIR_OK");
    return 0;
}}
"#,
            out = outside.to_str().unwrap().replace('\\', "\\\\")
        ),
    )
    .expect("write bd");
    let out_bd = Command::new(bin())
        .env("SPID3R_INI", &ini_bd)
        .args(["run", bd_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run bd");
    assert_eq!(
        out_bd.status.code(),
        Some(0),
        "basedir stderr={}",
        String::from_utf8_lossy(&out_bd.stderr)
    );
    assert!(String::from_utf8_lossy(&out_bd.stdout).contains("BASEDIR_OK"));

    let _ = std::fs::remove_dir_all(&dir);
}
