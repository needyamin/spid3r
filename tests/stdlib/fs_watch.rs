//! Integration tests for Phase 4 (`src/stdlib/file.rs`):
//! - `fs_watch`, `fs_watch_poll`, `fs_watch_close`
//! - create, modify, rename (`old_path`), remove, recursive subdirs across Tree, VM, and AOT
//! - ignore filtering & debouncing
//! - `fs_watch_close` waking a blocked poller + YamGC quiescence
//! - timeout, invalid paths, Windows reserved device rejection (`CON`)
//! - `--sandbox`, `security.deny_filesystem`, and `security.basedir` enforcement.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("spid3r_p4_fswatch_{}_{}", tag, std::process::id()));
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
fn fs_watch_create_modify_rename_remove_recursive_three_engines() {
    let dir = scratch_dir("three_engines");

    for engine in ["tree", "vm", "aot"] {
        let watch_root = dir.join(format!("watched_{}", engine));
        std::fs::create_dir_all(&watch_root).expect("mkdir watch_root");
        let root_lit = watch_root.to_str().unwrap().replace('\\', "\\\\");

        let src = format!(
            r#"fn collect_until(w, want_kind, want_rel) {{
    let tries = 0;
    while tries < 25 {{
        let evs = fs_watch_poll(w, 200).unwrap();
        for ev in evs {{
            if ev["kind"] == want_kind && ev["rel"] == want_rel {{
                return ev;
            }}
        }}
        tries = tries + 1;
    }}
    assert(false, "timed out waiting for " + want_kind + " on " + want_rel);
    return null;
}}

fn main() {{
    let root = "{root}";
    let w = fs_watch(root).unwrap();

    // 1. Create file
    let p_a = path_join(root, "alpha.txt");
    write_file(p_a, "v1").unwrap();
    let e_create = collect_until(w, "create", "alpha.txt");
    assert(len(e_create["path"]) > 0);
    assert(e_create["ts_ms"] > 0);
    assert_eq(e_create["old_path"], null);

    // 2. Modify file
    write_file(p_a, "v2_updated_content").unwrap();
    let _e_mod = collect_until(w, "modify", "alpha.txt");

    // 3. Rename file (may report rename with old_path or create+remove on some backends)
    let p_b = path_join(root, "beta.txt");
    rename(p_a, p_b).unwrap();
    let tries = 0;
    let saw_beta = false;
    while tries < 25 && not saw_beta {{
        let evs = fs_watch_poll(w, 200).unwrap();
        for ev in evs {{
            if ev["rel"] == "beta.txt" && (ev["kind"] == "rename" || ev["kind"] == "create") {{
                if ev["kind"] == "rename" {{
                    assert(ev["old_path"] != null);
                }}
                saw_beta = true;
                break;
            }}
        }}
        tries = tries + 1;
    }}
    assert(saw_beta, "expected rename/create for beta.txt");

    // 4. Remove file
    remove_file(p_b).unwrap();
    let _e_rm = collect_until(w, "remove", "beta.txt");

    // 5. Recursive subdirectory creation + file write inside it
    let sub = path_join(root, "sub");
    dir_create(sub).unwrap();
    let p_sub_file = path_join(sub, "nested.txt");
    write_file(p_sub_file, "deep").unwrap();
    let _e_sub = collect_until(w, "create", "sub/nested.txt");

    assert_eq(fs_watch_close(w), ok(true));
    assert(fs_watch_close(w).is_err());
    assert(fs_watch_poll(w, 10).is_err());
    println("WATCH_OK");
    return 0;
}}
"#,
            root = root_lit
        );

        if engine == "aot" {
            if !cfg!(feature = "native") {
                continue;
            }
            let script_path = dir.join("watch_aot.matrix");
            std::fs::write(&script_path, &src).expect("write aot script");
            let exe_path = dir.join(if cfg!(windows) {
                "watch_aot.exe"
            } else {
                "watch_aot"
            });
            let b = Command::new(bin())
                .args([
                    "build",
                    script_path.to_str().unwrap(),
                    "-o",
                    exe_path.to_str().unwrap(),
                ])
                .current_dir(&dir)
                .output()
                .expect("build aot");
            assert_eq!(
                b.status.code(),
                Some(0),
                "aot build failed: {}",
                String::from_utf8_lossy(&b.stderr)
            );
            let run = Command::new(&exe_path)
                .current_dir(&dir)
                .output()
                .expect("run aot");
            assert_eq!(
                run.status.code(),
                Some(0),
                "aot run failed stderr={}",
                String::from_utf8_lossy(&run.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "WATCH_OK");
        } else {
            let (code, stdout, stderr) = run_engine(&dir, engine, "watch", &src);
            assert_eq!(code, 0, "{} failed stderr={}", engine, stderr);
            assert_eq!(stdout.trim(), "WATCH_OK", "{} stdout={}", engine, stdout);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fs_watch_ignore_filtering_and_debounce() {
    let dir = scratch_dir("ignore_debounce");
    let watch_root = dir.join("proj");
    std::fs::create_dir_all(watch_root.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(watch_root.join("target")).expect("mkdir target");
    std::fs::create_dir_all(watch_root.join("skipdir")).expect("mkdir skipdir");
    let root_lit = watch_root.to_str().unwrap().replace('\\', "\\\\");

    let src = format!(
        r#"fn main() {{
    let root = "{root}";
    let opts = map("recursive", true, "ignore", [".git", "target", "*.tmp", "skipdir"], "debounce_ms", 40);
    let w = fs_watch(root, opts).unwrap();

    // Ignored paths must produce zero events
    write_file(path_join(root, ".git/HEAD"), "ref: refs/heads/main").unwrap();
    write_file(path_join(root, "target/out.bin"), "ignored").unwrap();
    write_file(path_join(root, "scratch.tmp"), "tmp").unwrap();
    write_file(path_join(root, "skipdir/inner.txt"), "skip").unwrap();

    // Burst writes on real file should coalesce under debounce_ms = 40
    let keep_p = path_join(root, "main.matrix");
    write_file(keep_p, "1").unwrap();
    write_file(keep_p, "12").unwrap();
    write_file(keep_p, "123").unwrap();

    let kept = [];
    let tries = 0;
    while tries < 10 {{
        let evs = fs_watch_poll(w, 120).unwrap();
        for ev in evs {{
            assert(not ev["rel"].contains(".git"));
            assert(not ev["rel"].contains("target"));
            assert(not ev["rel"].ends_with(".tmp"));
            assert(not ev["rel"].contains("skipdir"));
            kept.push(ev["rel"]);
        }}
        if len(kept) > 0 && tries >= 2 {{
            break;
        }}
        tries = tries + 1;
    }}
    assert(len(kept) >= 1 && len(kept) <= 2, "expected coalesced main.matrix events, got " + string(len(kept)));
    assert_eq(kept[0], "main.matrix");

    assert_eq(fs_watch_close(w), ok(true));
    println("IGNORE_DEBOUNCE_OK");
    return 0;
}}
"#,
        root = root_lit
    );

    for engine in ["tree", "vm"] {
        let (code, stdout, stderr) = run_engine(&dir, engine, "ign", &src);
        assert_eq!(code, 0, "{} stderr={}", engine, stderr);
        assert_eq!(stdout.trim(), "IGNORE_DEBOUNCE_OK");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fs_watch_close_wakes_poll_and_yamgc_quiescence() {
    let dir = scratch_dir("quiescence");
    let watch_root = dir.join("quiet_dir");
    std::fs::create_dir_all(&watch_root).expect("mkdir quiet_dir");
    let root_lit = watch_root.to_str().unwrap().replace('\\', "\\\\");

    let src = format!(
        r#"fn main() {{
    let w = fs_watch("{root}").unwrap();

    // Task 1 blocks indefinitely inside fs_watch_poll(w) until closed
    let poller = spawn fn() {{
        let res = fs_watch_poll(w);
        assert(res.is_ok() || res.is_err());
        return 1;
    }};

    // Task 2 forces GC collection while Task 1 is blocked (verifies enter_blocked quiescence)
    let gc_task = spawn fn() {{
        sleep_ms(30);
        let trash = [];
        let i = 0;
        while i < 200 {{
            trash.push([i, i + 1, "yamgc_probe"]);
            i = i + 1;
        }}
        gc_collect();
        return len(trash);
    }};

    assert_eq(gc_task.join(), 200);
    assert_eq(fs_watch_close(w), ok(true));
    assert_eq(poller.join(), 1);
    println("QUIESCENCE_OK");
    return 0;
}}
"#,
        root = root_lit
    );

    for engine in ["tree", "vm"] {
        let (code, stdout, stderr) = run_engine(&dir, engine, "quiesce", &src);
        assert_eq!(code, 0, "{} stderr={}", engine, stderr);
        assert_eq!(stdout.trim(), "QUIESCENCE_OK");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fs_watch_timeout_invalid_paths_and_reserved_device() {
    let dir = scratch_dir("errors");
    let watch_root = dir.join("quiet");
    let regular_file = dir.join("plain.txt");
    std::fs::create_dir_all(&watch_root).expect("mkdir quiet");
    std::fs::write(&regular_file, "file").expect("write plain");

    let src = format!(
        r#"fn main() {{
    // 1. Timeout on quiet directory returns ok([])
    let w = fs_watch("{root}").unwrap();
    let empty = fs_watch_poll(w, 30).unwrap();
    assert_eq(len(empty), 0);

    // 2. Negative timeout / negative debounce return clean runtime error
    let neg_t = false;
    try {{ let _ = fs_watch_poll(w, -1); }} catch (e) {{ neg_t = true; }}
    assert(neg_t);

    let neg_d = false;
    try {{ let _ = fs_watch("{root}", map("debounce_ms", -5)); }} catch (e) {{ neg_d = true; }}
    assert(neg_d);

    assert_eq(fs_watch_close(w), ok(true));

    // 3. Nonexistent path, regular file path, and reserved Windows device name return err(...)
    assert(fs_watch("{missing}").is_err());
    assert(fs_watch("{file}").is_err());
    assert(fs_watch("CON").is_err());
    assert(fs_watch("nul.txt").is_err());

    println("ERRORS_OK");
    return 0;
}}
"#,
        root = watch_root.to_str().unwrap().replace('\\', "\\\\"),
        missing = dir
            .join("does_not_exist")
            .to_str()
            .unwrap()
            .replace('\\', "\\\\"),
        file = regular_file.to_str().unwrap().replace('\\', "\\\\"),
    );

    let (code, stdout, stderr) = run_engine(&dir, "vm", "err", &src);
    assert_eq!(code, 0, "stderr={}", stderr);
    assert_eq!(stdout.trim(), "ERRORS_OK");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fs_watch_sandbox_deny_filesystem_and_basedir() {
    let dir = scratch_dir("security");
    let inside = dir.join("inside");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&inside).expect("mkdir inside");
    std::fs::create_dir_all(&outside).expect("mkdir outside");

    let inside_lit = inside.to_str().unwrap().replace('\\', "\\\\");
    let outside_lit = outside.to_str().unwrap().replace('\\', "\\\\");

    // 1. --sandbox blocks fs_watch, fs_watch_poll, fs_watch_close
    let sb_script = dir.join("sandbox.matrix");
    std::fs::write(
        &sb_script,
        format!(
            r#"fn main() {{
    let blocked = 0;
    try {{ let _ = fs_watch("{inside}"); }} catch (e) {{ blocked = blocked + 1; }}
    try {{ let _ = fs_watch_poll(1, 10); }} catch (e) {{ blocked = blocked + 1; }}
    try {{ let _ = fs_watch_close(1); }} catch (e) {{ blocked = blocked + 1; }}
    assert_eq(blocked, 3);
    println("SANDBOX_OK");
    return 0;
}}
"#,
            inside = inside_lit
        ),
    )
    .expect("write sandbox.matrix");

    let out_sb = Command::new(bin())
        .args(["run", "--sandbox", sb_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run --sandbox");
    assert_eq!(
        out_sb.status.code(),
        Some(0),
        "sandbox stderr={}",
        String::from_utf8_lossy(&out_sb.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_sb.stdout).trim(), "SANDBOX_OK");

    // 2. [security] deny_filesystem = true blocks fs_watch
    let ini_deny = dir.join("deny_fs.ini");
    std::fs::write(&ini_deny, "[security]\ndeny_filesystem = true\n").expect("write deny ini");
    let deny_script = dir.join("deny_fs.matrix");
    std::fs::write(
        &deny_script,
        format!(
            r#"fn main() {{
    let caught = false;
    try {{ let _ = fs_watch("{inside}"); }} catch (e) {{ caught = true; }}
    assert(caught);
    println("DENY_FS_OK");
    return 0;
}}
"#,
            inside = inside_lit
        ),
    )
    .expect("write deny_fs.matrix");

    let out_deny = Command::new(bin())
        .env("SPID3R_INI", &ini_deny)
        .args(["run", deny_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("run deny_fs");
    assert_eq!(
        out_deny.status.code(),
        Some(0),
        "deny_fs stderr={}",
        String::from_utf8_lossy(&out_deny.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_deny.stdout).trim(),
        "DENY_FS_OK"
    );

    // 3. [security] basedir allows inside and denies outside
    let ini_bd = dir.join("basedir.ini");
    std::fs::write(
        &ini_bd,
        format!("[security]\nbasedir = {}\n", inside.display()),
    )
    .expect("write basedir ini");
    let bd_script = dir.join("basedir.matrix");
    std::fs::write(
        &bd_script,
        format!(
            r#"fn main() {{
    let w = fs_watch("{inside}").unwrap();
    assert_eq(fs_watch_close(w), ok(true));
    let outside_blocked = false;
    try {{ let _ = fs_watch("{outside}"); }} catch (e) {{ outside_blocked = true; }}
    assert(outside_blocked);
    println("BASEDIR_OK");
    return 0;
}}
"#,
            inside = inside_lit,
            outside = outside_lit
        ),
    )
    .expect("write basedir.matrix");

    let out_bd = Command::new(bin())
        .env("SPID3R_INI", &ini_bd)
        .args(["run", bd_script.to_str().unwrap()])
        .current_dir(&inside)
        .output()
        .expect("run basedir");
    assert_eq!(
        out_bd.status.code(),
        Some(0),
        "basedir stderr={}",
        String::from_utf8_lossy(&out_bd.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_bd.stdout).trim(), "BASEDIR_OK");

    let _ = std::fs::remove_dir_all(&dir);
}
