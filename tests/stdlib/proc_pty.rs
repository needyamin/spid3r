//! Integration tests for Phase 6 (`src/stdlib/proc.rs` + `src/stdlib/file.rs::pty_os`):
//! - Pseudo-terminal (`pty: true`, `cols`, `rows`) extension to `proc_spawn`
//! - `proc_resize(h, cols, rows)` live resize & error handling
//! - Interactive shell echo, ANSI escape sequences, clean teardown (Tree, VM, AOT)
//! - `--sandbox`, `security.deny_process`, and `security.basedir` enforcement.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_p6_pty_{}_{}", tag, std::process::id()));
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
fn proc_pty_interactive_shell_ansi_resize_and_exit_three_engines() {
    let dir = scratch_dir("three_engines");

    let (shell_cmd, line_sep, ansi_cmd) = if cfg!(windows) {
        ("cmd.exe", r"\r\n", "echo PTY_ONE")
    } else {
        ("/bin/sh", r"\n", r"printf '\\033[32mPTY_ONE\\033[0m'")
    };

    let src = format!(
        r#"fn drain_until(h, marker) {{
    let acc = bytes([]);
    let tries = 0;
    while tries < 40 {{
        let r = proc_read(h, 8192, 250);
        if r.is_ok() {{
            let b = r.unwrap();
            if len(b) == 0 {{
                break;
            }}
            acc = bytes_concat([acc, b]);
            let txt = acc.to_string().unwrap_or("");
            if txt.contains(marker) {{
                return acc;
            }}
        }}
        tries = tries + 1;
    }}
    assert(false, "timed out waiting for PTY output marker: " + marker);
    return acc;
}}

fn main() {{
    let opts = map("pty", true, "cols", 100, "rows", 30);
    let h = proc_spawn("{shell}", [], opts).unwrap();
    let pid = proc_pid(h).unwrap();
    assert(pid > 0);
    assert_eq(proc_try_wait(h), ok(null));

    // Send first interactive command and wait for output
    assert(proc_write(h, "{ansi_cmd}{nl}").is_ok());
    let first = drain_until(h, "PTY_ONE");

    // Live resize while interactive child is running
    assert_eq(proc_resize(h, 120, 36), ok(true));

    // Send second command and exit 0
    assert(proc_write(h, "echo PTY_TWO{nl}exit 0{nl}").is_ok());
    let second = drain_until(h, "PTY_TWO");

    // Drain to clean EOF and confirm exact exit code 0
    let tries = 0;
    let combined = bytes_concat([first, second]);
    while tries < 20 {{
        let r = proc_read(h, 8192, 250);
        if r.is_err() {{
            break;
        }}
        let b = r.unwrap();
        if len(b) == 0 {{
            break;
        }}
        combined = bytes_concat([combined, b]);
        tries = tries + 1;
    }}

    // Verify ESC (27) ANSI VT sequences were emitted across PTY (ConPTY or ANSI printf)
    let has_esc = false;
    let i = 0;
    while i < len(combined) {{
        if combined[i] == 27 {{
            has_esc = true;
            break;
        }}
        i = i + 1;
    }}
    assert(has_esc, "expected ANSI ESC (0x1B) sequence in PTY stream");

    assert_eq(proc_wait(h, 5000), ok(0));
    assert_eq(proc_close(h), ok(true));
    println("PTY_3ENG_OK");
    return 0;
}}
"#,
        shell = shell_cmd,
        ansi_cmd = ansi_cmd,
        nl = line_sep,
    );

    for engine in ["tree", "vm"] {
        let (code, stdout, stderr) = run_engine(&dir, engine, "pty", &src);
        assert_eq!(
            code, 0,
            "{} failed (code {}): stdout={} stderr={}",
            engine, code, stdout, stderr
        );
        assert!(
            stdout.contains("PTY_3ENG_OK"),
            "{} missing marker: {}",
            engine,
            stdout
        );
    }

    if cfg!(feature = "native") {
        // AOT (`spid3r build`)
        let aot_src = dir.join("pty_aot.matrix");
        std::fs::write(&aot_src, &src).expect("write pty_aot");
        let aot_exe = dir.join(if cfg!(windows) {
            "pty_aot.exe"
        } else {
            "pty_aot"
        });
        let build = Command::new(bin())
            .args([
                "build",
                aot_src.to_str().unwrap(),
                "-o",
                aot_exe.to_str().unwrap(),
            ])
            .current_dir(&dir)
            .output()
            .expect("build pty aot");
        assert_eq!(
            build.status.code(),
            Some(0),
            "AOT build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&aot_exe)
            .current_dir(&dir)
            .output()
            .expect("run pty aot");
        let aot_out = String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n");
        assert_eq!(
            run.status.code(),
            Some(0),
            "AOT failed: stdout={} stderr={}",
            aot_out,
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(aot_out.contains("PTY_3ENG_OK"), "AOT stdout={}", aot_out);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_pty_resize_errors_and_clean_kill_teardown() {
    let dir = scratch_dir("errors_kill");
    let (shell_cmd, sp_flag, sleep_args) = if cfg!(windows) {
        ("cmd.exe", "true", r#"["/C", "echo piped"]"#)
    } else {
        ("/bin/sh", "false", r#"["-c", "echo piped"]"#)
    };
    let _ = sp_flag;

    let src = format!(
        r#"fn main() {{
    // 1. Non-PTY piped process rejects proc_resize
    let piped = proc_spawn("{shell}", {piped_args}, map("hidden", true)).unwrap();
    let r_non_pty = proc_resize(piped, 80, 24);
    assert(r_non_pty.is_err());
    assert_eq(proc_close(piped), ok(true));

    // 2. Live PTY rejects invalid resize dimensions & unknown handle
    let pty = proc_spawn("{shell}", [], map("pty", true, "cols", 80, "rows", 24)).unwrap();
    assert(proc_resize(pty, 0, 24).is_err());
    assert(proc_resize(pty, 80, -1).is_err());
    assert(proc_resize(pty, 70000, 24).is_err());
    assert(proc_resize(999999, 80, 24).is_err());

    // 3. proc_close kills live PTY shell immediately with zero hang
    assert_eq(proc_close(pty), ok(true));
    assert(proc_resize(pty, 80, 24).is_err());

    // 4. Invalid option types raise runtime errors without panicking
    let bad_cols = false;
    try {{ let _ = proc_spawn("{shell}", [], map("pty", true, "cols", 0)); }} catch (e) {{ bad_cols = true; }}
    assert(bad_cols);

    println("ERRORS_KILL_OK");
    return 0;
}}
"#,
        shell = shell_cmd,
        piped_args = sleep_args
    );

    let t0 = std::time::Instant::now();
    let (code, stdout, stderr) = run_engine(&dir, "vm", "err_kill", &src);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(stdout.contains("ERRORS_KILL_OK"), "stdout: {}", stdout);
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(10),
        "teardown took {:?}",
        t0.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proc_pty_respects_sandbox_deny_process_and_basedir() {
    let dir = scratch_dir("security");
    let inside = dir.join("inside");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&inside).expect("mkdir inside");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let shell_cmd = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };

    // 1. --sandbox blocks proc_spawn(pty: true) and proc_resize
    let sb = dir.join("sb.matrix");
    std::fs::write(
        &sb,
        format!(
            r#"fn main() {{
    let blocked = 0;
    try {{ let _ = proc_spawn("{shell}", [], map("pty", true)); }} catch (e) {{ blocked = blocked + 1; }}
    try {{ let _ = proc_resize(1, 80, 24); }} catch (e) {{ blocked = blocked + 1; }}
    assert_eq(blocked, 2);
    println("SB_OK");
    return 0;
}}
"#,
            shell = shell_cmd
        ),
    )
    .expect("write sb");
    let out_sb = Command::new(bin())
        .args(["run", "--sandbox", sb.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run sandbox");
    assert_eq!(
        out_sb.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_sb.stderr)
    );
    assert!(String::from_utf8_lossy(&out_sb.stdout).contains("SB_OK"));

    // 2. [security] deny_process = true blocks proc_resize + proc_spawn
    let ini_deny = dir.join("deny.ini");
    std::fs::write(&ini_deny, "[security]\ndeny_process = true\n").expect("write deny ini");
    let out_deny = Command::new(bin())
        .env("SPID3R_INI", &ini_deny)
        .args(["run", sb.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run deny");
    assert_eq!(
        out_deny.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_deny.stderr)
    );
    assert!(String::from_utf8_lossy(&out_deny.stdout).contains("SB_OK"));

    // 3. [security] basedir rejects proc_spawn(pty: true, cwd: outside)
    let ini_bd = dir.join("bd.ini");
    std::fs::write(
        &ini_bd,
        format!("[security]\nbasedir = {}\n", inside.display()),
    )
    .expect("write bd ini");
    let bd = dir.join("bd.matrix");
    std::fs::write(
        &bd,
        format!(
            r#"fn main() {{
    let blocked = false;
    try {{
        let _ = proc_spawn("{shell}", [], map("pty", true, "cwd", "{out}"));
    }} catch (e) {{
        blocked = true;
    }}
    assert(blocked);
    println("BD_OK");
    return 0;
}}
"#,
            shell = shell_cmd,
            out = outside.to_str().unwrap().replace('\\', "\\\\")
        ),
    )
    .expect("write bd");
    let out_bd = Command::new(bin())
        .env("SPID3R_INI", &ini_bd)
        .args(["run", bd.to_str().unwrap()])
        .current_dir(&inside)
        .output()
        .expect("run bd");
    assert_eq!(
        out_bd.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_bd.stderr)
    );
    assert!(String::from_utf8_lossy(&out_bd.stdout).contains("BD_OK"));

    let _ = std::fs::remove_dir_all(&dir);
}
