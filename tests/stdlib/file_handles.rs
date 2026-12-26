//! Integration tests for Phase R7.1 (`src/stdlib/file.rs`) opaque integer
//! file-handle natives (`file_open`, `file_read`, `file_read_line`,
//! `file_write`, `file_seek`, `file_tell`, `file_flush`, `file_fsync`,
//! `file_lock`, `file_unlock`, `file_close`) and `security.basedir` policy
//! enforcement.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_r7_file_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn run_script(dir: &PathBuf, name: &str, src: &str) -> (i32, String, String) {
    let path = dir.join(format!("{}.matrix", name));
    std::fs::write(&path, src).expect("write script");
    let out = Command::new(bin())
        .args(["run", path.to_str().unwrap()])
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
fn file_open_modes_and_read_write_seek_tell() {
    let dir = scratch_dir("modes");
    let src = r#"fn main() {
    // 1. Write mode creates and truncates
    let h1 = file_open("data.txt", "w").unwrap();
    assert_eq(file_write(h1, "hello\r\nworld\nlast"), ok(17));
    assert_eq(file_flush(h1), ok(true));
    assert_eq(file_fsync(h1), ok(true));
    assert_eq(file_close(h1), ok(true));

    // 2. Append mode adds at the end
    let h2 = file_open("data.txt", "a").unwrap();
    assert_eq(file_write(h2, "!"), ok(1));
    assert_eq(file_close(h2), ok(true));

    // 3. Read mode + file_read_line + file_tell + file_seek
    let h3 = file_open("data.txt", "r").unwrap();
    assert_eq(file_read_line(h3), ok("hello"));
    assert_eq(file_tell(h3), ok(7));
    assert_eq(file_read_line(h3), ok("world"));
    assert_eq(file_tell(h3), ok(13));
    assert_eq(file_read_line(h3), ok("last!"));
    assert_eq(file_read_line(h3), ok(null));

    // Seek back to start, cur, end
    assert_eq(file_seek(h3, 0, "start"), ok(0));
    let b = file_read(h3, 5).unwrap();
    assert_eq(len(b), 5);
    assert_eq(file_seek(h3, 2, "cur"), ok(7));
    assert_eq(file_read_line(h3), ok("world"));
    assert_eq(file_seek(h3, -5, "end"), ok(13));
    assert_eq(file_read_line(h3), ok("last!"));

    // Negative seek before start returns err
    let bad_seek = file_seek(h3, -1, "start");
    assert(bad_seek.is_err());
    assert_eq(file_close(h3), ok(true));

    // 4. r+ mode updates in-place
    let h4 = file_open("data.txt", "r+").unwrap();
    assert_eq(file_seek(h4, 0, 0), ok(0));
    assert_eq(file_write(h4, "HELLO"), ok(5));
    assert_eq(file_seek(h4, 0, "start"), ok(0));
    assert_eq(file_read_line(h4), ok("HELLO"));
    assert_eq(file_close(h4), ok(true));

    println("MODES_OK");
    return 0;
}
"#;
    let (code, stdout, stderr) = run_script(&dir, "modes", src);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert_eq!(stdout.trim(), "MODES_OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_lock_unlock_and_double_close_error() {
    let dir = scratch_dir("lock_close");
    let src = r#"fn main() {
    let h = file_open("lockme.bin", "w+").unwrap();
    let b = bytes(4);
    b[0] = 65;
    b[1] = 66;
    b[2] = 67;
    b[3] = 68;
    assert_eq(file_write(h, b), ok(4));
    assert_eq(file_lock(h, true), ok(true));
    assert_eq(file_unlock(h), ok(true));
    assert_eq(file_lock(h, false), ok(true));
    assert_eq(file_unlock(h), ok(true));
    assert_eq(file_close(h), ok(true));

    // Double close returns a clean error Result, never panics or reuses handle
    let c2 = file_close(h);
    assert(c2.is_err());
    println(c2.unwrap_err());

    let r2 = file_read(h, 4);
    assert(r2.is_err());

    // Next handle is strictly greater than h (no handle reuse)
    let h_next = file_open("lockme.bin", "r").unwrap();
    assert(h_next > h);
    assert_eq(file_close(h_next), ok(true));
    return 0;
}
"#;
    let (code, stdout, stderr) = run_script(&dir, "lock_close", src);
    assert_eq!(code, 0, "stderr: {}", stderr);
    assert!(
        stdout.contains("is not open (already closed or invalid)"),
        "unexpected double-close message: {}",
        stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_open_honors_security_basedir() {
    let dir = scratch_dir("basedir");
    let allowed = dir.join("allowed");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&allowed).expect("mkdir allowed");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "top-secret").expect("write secret");
    let inside_file = allowed.join("ok.txt");
    std::fs::write(&inside_file, "inside-ok").expect("write ok");

    let ini = format!(
        "[security]\nbasedir = {}\n",
        allowed.to_str().unwrap().replace('\\', "/")
    );
    let ini_path = dir.join("spid3r.ini");
    std::fs::write(&ini_path, ini).expect("write ini");

    let ok_src = format!(
        "fn main() {{\n    let h = file_open({:?}, \"r\").unwrap();\n    println(file_read_line(h).unwrap());\n    file_close(h);\n    return 0;\n}}\n",
        inside_file.to_str().unwrap()
    );
    let ok_script = allowed.join("ok_prog.matrix");
    std::fs::write(&ok_script, ok_src).expect("write ok_prog");
    let out_ok = Command::new(bin())
        .args(["run", ok_script.to_str().unwrap()])
        .env("SPID3R_INI", ini_path.to_str().unwrap())
        .current_dir(&allowed)
        .output()
        .expect("spawn ok");
    assert_eq!(
        out_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_ok.stdout).trim(), "inside-ok");

    let deny_src = format!(
        "fn main() {{\n    let h = file_open({:?}, \"r\");\n    println(h);\n    return 0;\n}}\n",
        secret.to_str().unwrap()
    );
    let deny_script = allowed.join("deny_prog.matrix");
    std::fs::write(&deny_script, deny_src).expect("write deny_prog");
    let out_deny = Command::new(bin())
        .args(["run", deny_script.to_str().unwrap()])
        .env("SPID3R_INI", ini_path.to_str().unwrap())
        .current_dir(&allowed)
        .output()
        .expect("spawn deny");
    assert_ne!(out_deny.status.code(), Some(0));
    let err_text = String::from_utf8_lossy(&out_deny.stderr);
    assert!(
        err_text.contains("outside basedir"),
        "expected basedir denial, got: {}",
        err_text
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_streaming_accepts_file_open_handle() {
    let dir = scratch_dir("http_stream");
    let payload_path = dir.join("stream_payload.txt");
    std::fs::write(&payload_path, "chunk-one\nchunk-two\n").expect("write payload");
    let spid3r_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = format!(
        r#"import "http";

fn main() {{
    let f = file_open({:?}, "r").unwrap();
    let l = tcp_listen("127.0.0.1:0").unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let srv = spawn fn() {{
        let c = tcp_accept(l).unwrap();
        let _req = http_read_request(c).unwrap();
        let res = http_stream(200, map("content-type", "text/plain"), f);
        let hdrs = map("content-type", "text/plain", "transfer-encoding", "chunked");
        http_write_response(c, 200, hdrs, null, false);
        while true {{
            let r = file_read(res["stream"], 8);
            if r.is_err() {{ break; }}
            let chunk = r.unwrap();
            if len(chunk) == 0 {{ break; }}
            http_write_response_chunk(c, chunk, false);
        }}
        http_write_response_chunk(c, "", true);
        file_close(f);
        tcp_close(c);
        tcp_close(l);
        return 0;
    }};
    let resp = http_fetch("GET", "http://" + addr + "/file").unwrap();
    srv.join();
    println(resp["status"]);
    print(resp["body"]);
    return 0;
}}
"#,
        payload_path.to_str().unwrap()
    );
    let script = dir.join("stream.matrix");
    std::fs::write(&script, src).expect("write stream.matrix");
    let out = Command::new(bin())
        .args(["run", script.to_str().unwrap()])
        .env("SPID3R_PATH", spid3r_root.join("stdlib").to_str().unwrap())
        .current_dir(&dir)
        .output()
        .expect("spawn stream");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        "200\nchunk-one\nchunk-two\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_read_chunks_and_file_lines_close_deterministically() {
    let dir = scratch_dir("chunks_and_lines");
    let data_path = dir.join("chunks.bin");
    std::fs::write(&data_path, "ABCDEFGHIJ").expect("write chunks.bin");
    let lines_path = dir.join("lines.txt");
    std::fs::write(&lines_path, "first\nsecond\nthird\n").expect("write lines.txt");
    let spid3r_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let src = format!(
        r#"import "fs";

fn main() {{
    // 1. Invalid chunk_bytes returns Err cleanly
    let bad = file_read_chunks({:?}, 0);
    assert(bad.is_err());
    let missing = file_read_chunks({:?}, 4);
    assert(missing.is_err());

    // 2. Full streaming chunk iteration via `for chunk in ...`
    let sizes = [];
    let reassembled = "";
    for chunk in file_read_chunks({:?}, 4).unwrap() {{
        sizes.push(len(chunk));
        reassembled = reassembled + chunk.utf8();
    }}
    println(sizes);
    println(reassembled);

    // 3. Early break closes handle & allows immediate file removal on Windows
    for chunk in file_read_chunks({:?}, 3).unwrap() {{
        println(len(chunk));
        break;
    }}
    assert(remove_file({:?}).is_ok());

    // 4. FileLines deterministic close on collect()
    let fl = file_lines({:?}).unwrap();
    let collected = fl.collect();
    println(collected);
    assert(remove_file({:?}).is_ok());
    return 0;
}}
"#,
        data_path.to_str().unwrap(),
        dir.join("does_not_exist.bin").to_str().unwrap(),
        data_path.to_str().unwrap(),
        data_path.to_str().unwrap(),
        data_path.to_str().unwrap(),
        lines_path.to_str().unwrap(),
        lines_path.to_str().unwrap(),
    );

    let script = dir.join("chunks_test.matrix");
    std::fs::write(&script, src).expect("write chunks_test.matrix");
    let expected = "[4, 4, 2]\nABCDEFGHIJ\n3\n[first, second, third]\n";

    for engine in ["vm", "tree"] {
        std::fs::write(&data_path, "ABCDEFGHIJ").expect("rewrite chunks.bin");
        std::fs::write(&lines_path, "first\nsecond\nthird\n").expect("rewrite lines.txt");
        let out = Command::new(bin())
            .args(["run", "--engine", engine, script.to_str().unwrap()])
            .env("SPID3R_PATH", spid3r_root.join("stdlib").to_str().unwrap())
            .env("SPID3R_TASK_DRAIN_MS", "300")
            .current_dir(&dir)
            .output()
            .expect("spawn chunks_test");
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(0),
            "[{}] stderr: {}",
            engine,
            stderr
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
            expected,
            "[{}] stdout mismatch",
            engine
        );
        assert!(
            !stderr.contains("still running"),
            "[{}] leaked generator task: {}",
            engine,
            stderr
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn phase1_positional_io_truncate_fdatasync_dir_fsync_and_concurrent_workers() {
    let dir = scratch_dir("phase1_pio");
    let data_path = dir.join("pio.bin");
    let file_path_str = data_path.to_str().unwrap().replace('\\', "/");
    let dir_path_str = dir.to_str().unwrap().replace('\\', "/");

    let src = format!(
        r#"fn main() {{
    let fpath = {file_path:?};
    let dpath = {dir_path:?};

    let h = file_open(fpath, "w+").unwrap();

    // 1. file_pwrite & file_pread with IoBuf (verifying IoBuf.len() growth from 0)
    let ib_w = iobuf(64);
    ib_w.write_str("AA0123456789BB");
    assert_eq(file_pwrite(h, 0, ib_w, 2, 10), ok(10));
    assert_eq(file_pwrite(h, 16, "TAIL_XYZ", 5, 3), ok(3));
    assert_eq(file_fdatasync(h), ok(true));

    let ib_r = iobuf(32);
    assert_eq(ib_r.len(), 0);
    assert_eq(file_pread(h, 0, ib_r, 0, 10), ok(10));
    assert_eq(ib_r.len(), 10);
    assert_eq(ib_r.to_bytes().utf8(), "0123456789");

    // 2. ArenaSlice positional write/read
    let sl_w = ib_w.slice(2, 10);
    assert_eq(file_pwrite(h, 32, sl_w), ok(10));
    let sl_r = ib_r.slice(16, 10);
    assert_eq(file_pread(h, 32, sl_r), ok(10));
    assert_eq(sl_r.to_bytes().utf8(), "0123456789");

    // 3. Bytes positional write/read
    let b_src = bytes([65, 66, 67, 68, 69, 70]);
    assert_eq(file_pwrite(h, 48, b_src, 1, 4), ok(4));
    let b_dst = bytes(6);
    assert_eq(file_pread(h, 48, b_dst, 1, 4), ok(4));
    assert_eq(b_dst[0], 0);
    assert_eq(b_dst[1], 66);
    assert_eq(b_dst[4], 69);
    assert_eq(b_dst[5], 0);

    // 4. Zero-copy file_write from IoBuf & ArenaSlice with optional (off, len)
    assert_eq(file_seek(h, 64, "start"), ok(64));
    assert_eq(file_write(h, ib_w, 2, 5), ok(5));
    assert_eq(file_write(h, sl_w, 5, 5), ok(5));
    assert_eq(file_seek(h, 64, "start"), ok(64));
    assert_eq(file_read(h, 10).unwrap().utf8(), "0123456789");

    // Positional I/O leaves the sequential cursor untouched on Unix (`pread`/`pwrite`);
    // on Windows, `FileExt::seek_read`/`seek_write` updates the OS handle cursor.
    let tmp_cur = iobuf(8);
    assert_eq(file_pread(h, 16, tmp_cur, 0, 3), ok(3));
    assert_eq(tmp_cur.to_bytes().utf8(), "XYZ");
    {cursor_assert}

    // 5. file_truncate shrinks torn tail and pre-sizes cleanly
    assert_eq(file_truncate(h, 10), ok(true));
    assert_eq(file_pread(h, 0, ib_r, 0, 20), ok(10));
    assert_eq(file_truncate(h, 128), ok(true));
    assert_eq(file_fdatasync(h), ok(true));

    // 6. dir_fsync checks
    assert_eq(dir_fsync(dpath), ok(true));
    assert(dir_fsync(fpath).is_err());
    assert(dir_fsync("NUL").is_err());

    // 7. Error handling: negative offsets, bad slice bounds, non-mutable Str, negative truncate
    assert(file_pread(h, -1, b_dst).is_err());
    assert(file_pwrite(h, -1, b_src).is_err());
    assert(file_truncate(h, -5).is_err());
    try {{ let _ = file_pread(h, 0, "immutable"); return 2; }} catch (e) {{}}
    try {{ let _ = file_pread(h, 0, b_dst, 4, 10); return 3; }} catch (e) {{}}
    try {{ let _ = file_pwrite(h, 0, b_src, 4, 10); return 4; }} catch (e) {{}}

    // 8. Concurrent positional I/O: 4 spawn workers x 8 disjoint 16 KiB pages (512 KiB total)
    let page_sz = 16384;
    let pages_per_worker = 8;
    let total_pages = 4 * pages_per_worker;
    assert_eq(file_truncate(h, total_pages * page_sz), ok(true));

    let make_worker = fn(wid: int) {{
        return spawn fn() {{
            let wbuf = iobuf(page_sz);
            let rbuf = iobuf(page_sz);
            let p = 0;
            while p < pages_per_worker {{
                let gpage = wid * pages_per_worker + p;
                let off = gpage * page_sz;
                let fill_b = (gpage * 37 + 13) & 255;
                wbuf.fill(fill_b, 0, page_sz);
                wbuf.write_u32_le(0, gpage);
                wbuf.write_u32_le(4, fill_b);
                let expected_crc = crc32c(wbuf, 0, page_sz - 4);
                wbuf.write_u32_le(page_sz - 4, expected_crc);

                assert_eq(file_pwrite(h, off, wbuf, 0, page_sz), ok(page_sz));
                assert_eq(file_pread(h, off, rbuf, 0, page_sz), ok(page_sz));
                assert_eq(rbuf.read_u32_le(0), gpage);
                assert_eq(rbuf.read_u32_le(page_sz - 4), expected_crc);
                assert_eq(crc32c(rbuf, 0, page_sz - 4), expected_crc);
                p += 1;
            }}
            return wid + 1;
        }};
    }};

    let t0 = make_worker(0);
    let t1 = make_worker(1);
    let t2 = make_worker(2);
    let t3 = make_worker(3);
    assert_eq(t0.join(), 1);
    assert_eq(t1.join(), 2);
    assert_eq(t2.join(), 3);
    assert_eq(t3.join(), 4);

    assert_eq(file_fdatasync(h), ok(true));
    assert_eq(file_close(h), ok(true));

    // Closed handle returns clean err
    assert(file_pread(h, 0, b_dst).is_err());
    assert(file_pwrite(h, 0, b_src).is_err());
    assert(file_fdatasync(h).is_err());
    assert(file_truncate(h, 0).is_err());

    // Final cross-check of all 32 pages sequentially via file_pread
    let hv = file_open(fpath, "r").unwrap();
    let vbuf = iobuf(page_sz);
    let gp = 0;
    while gp < total_pages {{
        assert_eq(file_pread(hv, gp * page_sz, vbuf, 0, page_sz), ok(page_sz));
        assert_eq(vbuf.read_u32_le(0), gp);
        let fill_b = (gp * 37 + 13) & 255;
        assert_eq(vbuf.read_u32_le(4), fill_b);
        assert_eq(crc32c(vbuf, 0, page_sz - 4), vbuf.read_u32_le(page_sz - 4));
        gp += 1;
    }}
    assert_eq(file_close(hv), ok(true));

    println("PHASE1_PIO_OK");
    return 0;
}}
"#,
        file_path = file_path_str,
        dir_path = dir_path_str,
        cursor_assert = if cfg!(unix) {
            "assert_eq(file_tell(h), ok(74));"
        } else {
            "assert_eq(file_tell(h), ok(19));"
        },
    );

    let script = dir.join("p1_pio.matrix");
    std::fs::write(&script, src).expect("write p1_pio.matrix");

    for engine in ["tree", "vm"] {
        let out = Command::new(bin())
            .args(["run", "--engine", engine, script.to_str().unwrap()])
            .current_dir(&dir)
            .output()
            .expect("spawn spid3r");
        assert_eq!(
            out.status.code(),
            Some(0),
            "[{}] stderr: {}",
            engine,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "PHASE1_PIO_OK",
            "[{}] stdout mismatch",
            engine
        );
    }

    #[cfg(feature = "native")]
    {
        let exe = dir.join(if cfg!(windows) {
            "p1_pio.exe"
        } else {
            "p1_pio"
        });
        let build = Command::new(bin())
            .args([
                "build",
                script.to_str().unwrap(),
                "-o",
                exe.to_str().unwrap(),
            ])
            .current_dir(&dir)
            .output()
            .expect("build p1_pio");
        assert_eq!(
            build.status.code(),
            Some(0),
            "[aot build] stderr: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe)
            .current_dir(&dir)
            .output()
            .expect("run p1_pio");
        assert_eq!(
            run.status.code(),
            Some(0),
            "[aot run] stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            "PHASE1_PIO_OK",
            "[aot] stdout mismatch"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn phase1_sandbox_and_basedir_deny_new_file_natives() {
    let dir = scratch_dir("phase1_sec");
    let allowed = dir.join("allowed");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&allowed).expect("mkdir allowed");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let allowed_str = allowed.to_str().unwrap().replace('\\', "/");
    let outside_str = outside.to_str().unwrap().replace('\\', "/");

    let sandbox_src = format!(
        r#"fn main() {{
    let b = bytes(4);
    try {{ let _ = file_pread(1, 0, b); return 1; }} catch (e) {{ println("denied_pread"); }}
    try {{ let _ = file_pwrite(1, 0, b); return 2; }} catch (e) {{ println("denied_pwrite"); }}
    try {{ let _ = file_fdatasync(1); return 3; }} catch (e) {{ println("denied_fdatasync"); }}
    try {{ let _ = file_truncate(1, 0); return 4; }} catch (e) {{ println("denied_truncate"); }}
    try {{ let _ = dir_fsync({allowed:?}); return 5; }} catch (e) {{ println("denied_dir_fsync"); }}
    return 0;
}}
"#,
        allowed = allowed_str
    );
    let expected_sandbox =
        "denied_pread\ndenied_pwrite\ndenied_fdatasync\ndenied_truncate\ndenied_dir_fsync\n";

    // 1. CLI --sandbox
    let sb_script = dir.join("sb.matrix");
    std::fs::write(&sb_script, &sandbox_src).expect("write sb.matrix");
    let sb_out = Command::new(bin())
        .args(["run", "--sandbox", sb_script.to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn sandbox");
    assert_eq!(
        sb_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&sb_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sb_out.stdout).replace("\r\n", "\n"),
        expected_sandbox
    );

    // 2. Embedded Engine::new().deny(Capability::FileSystem)
    let engine = spid3r_lang::embed::Engine::new().deny(spid3r_lang::embed::Capability::FileSystem);
    let embed_res = engine
        .run("phase1_embed_sandbox", &sandbox_src)
        .expect("embed run");
    assert_eq!(embed_res.exit_code, 0);
    assert_eq!(embed_res.output, expected_sandbox);

    // 3. security.basedir allows dir_fsync inside basedir and refuses outside
    let ini = format!("[security]\nbasedir = {}\n", allowed_str);
    let ini_path = dir.join("spid3r.ini");
    std::fs::write(&ini_path, ini).expect("write ini");

    let basedir_src = format!(
        r#"fn main() {{
    assert_eq(dir_fsync({allowed:?}), ok(true));
    try {{
        let _ = dir_fsync({outside:?});
        return 1;
    }} catch (e) {{
        assert(string(e).contains("outside basedir"));
        println("dir_fsync_denied");
    }}
    try {{
        let _ = file_open({outside_file:?}, "r");
        return 2;
    }} catch (e) {{
        assert(string(e).contains("outside basedir"));
        println("file_open_denied");
    }}
    return 0;
}}
"#,
        allowed = allowed_str,
        outside = outside_str,
        outside_file = outside.join("x.bin").to_str().unwrap().replace('\\', "/"),
    );
    let bd_script = allowed.join("bd.matrix");
    std::fs::write(&bd_script, basedir_src).expect("write bd.matrix");
    let bd_out = Command::new(bin())
        .args(["run", bd_script.to_str().unwrap()])
        .env("SPID3R_INI", ini_path.to_str().unwrap())
        .current_dir(&allowed)
        .output()
        .expect("spawn basedir");
    assert_eq!(
        bd_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&bd_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&bd_out.stdout).replace("\r\n", "\n"),
        "dir_fsync_denied\nfile_open_denied\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
