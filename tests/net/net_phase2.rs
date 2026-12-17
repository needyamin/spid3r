//! Integration tests for Phase 2 (`src/stdlib/net.rs` & `stdlib/http.matrix`):
//! - Binary TCP (`tcp_read_bytes`, `tcp_shutdown`, `tcp_set_nodelay`, `tcp_connect(addr, timeout_ms)`)
//! - Binary UDP (`udp_recv_bytes`, `udp_send_to` bytes/string, `udp_set_timeout`)
//! - Core DNS (`dns_lookup`)
//! - HTTP client extensions (`opts["timeout_ms"]`, `opts["unix_socket"]`, `opts["out_file"]`)
//! - Static HTTP `Range` (`206 Partial Content` / `416 Range Not Satisfiable` / `Accept-Ranges: bytes`)
//! - Sandbox, `Capability::Network`, `security.deny_filesystem`, and `security.basedir` enforcement
//! - Full Tree, VM, and AOT parity.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_p2_net_{}_{}", tag, std::process::id()));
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

fn run_three_engines(dir: &PathBuf, name: &str, src: &str, expected_marker: &str) {
    for engine in ["tree", "vm"] {
        let (code, stdout, stderr) = run_engine(dir, engine, name, src);
        assert_eq!(
            code, 0,
            "{} engine '{}' failed (code {}):\nstdout:\n{}\nstderr:\n{}",
            name, engine, code, stdout, stderr
        );
        assert!(
            stdout.contains(expected_marker),
            "{} engine '{}' missing marker '{}':\n{}",
            name,
            engine,
            expected_marker,
            stdout
        );
    }

    if cfg!(feature = "native") {
        let aot_src = dir.join(format!("{}_aot.matrix", name));
        std::fs::write(&aot_src, src).expect("write aot source");
        let aot_exe = dir.join(if cfg!(windows) {
            format!("{}_aot.exe", name)
        } else {
            format!("{}_aot", name)
        });
        let build_out = Command::new(bin())
            .args([
                "build",
                aot_src.to_str().unwrap(),
                "-o",
                aot_exe.to_str().unwrap(),
            ])
            .current_dir(dir)
            .output()
            .expect("build aot");
        assert_eq!(
            build_out.status.code(),
            Some(0),
            "{} AOT build failed:\n{}",
            name,
            String::from_utf8_lossy(&build_out.stderr)
        );
        let run_out = Command::new(&aot_exe)
            .current_dir(dir)
            .output()
            .expect("run aot");
        let aot_stdout = String::from_utf8_lossy(&run_out.stdout).replace("\r\n", "\n");
        assert_eq!(
            run_out.status.code(),
            Some(0),
            "{} AOT runtime failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            name,
            run_out.status.code(),
            aot_stdout,
            String::from_utf8_lossy(&run_out.stderr)
        );
        assert!(
            aot_stdout.contains(expected_marker),
            "{} AOT missing marker '{}':\n{}",
            name,
            expected_marker,
            aot_stdout
        );
    }
}

#[test]
fn tcp_binary_and_socket_controls_three_engines() {
    let dir = scratch_dir("tcp_bin");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().unwrap().to_string();

    let server = thread::spawn(move || {
        // Expect 3 sequential connections (tree, vm, aot) or 2 without `native`
        let expected_conns = if cfg!(feature = "native") { 3 } else { 2 };
        for _ in 0..expected_conns {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut received = Vec::new();
            let mut buf = [0u8; 256];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break, // cleanly triggered by tcp_shutdown(c, "write")
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(e) => panic!("server read error: {}", e),
                }
            }
            // Reply with reversed non-UTF-8 bytes after client half-closed write side.
            received.reverse();
            stream.write_all(&received).expect("server write");
            let _ = stream.flush();
        }
    });

    let src = format!(
        r#"fn main() {{
    let ips = dns_lookup("localhost").unwrap();
    assert(len(ips) >= 1);
    assert(ips.contains("127.0.0.1") or ips.contains("::1"));
    // Deduplicated deterministic ordering check
    let i = 0;
    while i < len(ips) {{
        let j = i + 1;
        while j < len(ips) {{
            assert(ips[i] != ips[j]);
            j += 1;
        }}
        i += 1;
    }}
    assert(is_err(dns_lookup("")));

    let c = tcp_connect("{addr}", 3000).unwrap();
    tcp_set_nodelay(c, true).unwrap();
    tcp_set_nodelay(c, false).unwrap();

    let payload = bytes([255, 0, 254, 128, 65, 0, 127, 253]);
    assert_eq(tcp_write_bytes(c, payload).unwrap(), 8);
    // Half-close write so server observes EOF and still sends response.
    tcp_shutdown(c, "write").unwrap();

    let got = [];
    while len(got) < 8 {{
        let chunk = tcp_read_bytes(c, 64).unwrap();
        if len(chunk) == 0 {{
            break;
        }}
        let k = 0;
        while k < len(chunk) {{
            got.push(chunk[k]);
            k += 1;
        }}
    }}
    // Wait for EOF cleanly
    assert_eq(len(tcp_read_bytes(c, 16).unwrap()), 0);
    assert_eq(got, [253, 127, 0, 65, 128, 254, 0, 255]);
    tcp_close(c);

    println("TCP_BIN_DNS_OK");
    return 0;
}}
"#,
        addr = addr
    );

    run_three_engines(&dir, "tcp_bin", &src, "TCP_BIN_DNS_OK");
    server.join().expect("server thread");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn udp_binary_and_timeout() {
    let dir = scratch_dir("udp_bin");
    let src = r#"fn main() {
    let srv = udp_bind("127.0.0.1:0").unwrap();
    let cli = udp_bind("127.0.0.1:0").unwrap();
    let srv_addr = udp_local_addr(srv).unwrap();
    let cli_addr = udp_local_addr(cli).unwrap();

    // 1. Timeout should trigger an error instead of permanent hang.
    udp_set_timeout(cli, 120).unwrap();
    let timed = udp_recv_bytes(cli, 64);
    assert(is_err(timed));

    // Reset timeout to 5s for active test.
    udp_set_timeout(cli, 5000).unwrap();
    udp_set_timeout(srv, 5000).unwrap();

    // 2. Binary bytes round-trip (non-UTF-8 0xFF 0x00 ... must not corrupt).
    let pkt = bytes([255, 0, 128, 200, 1, 2, 3, 254]);
    assert_eq(udp_send_to(cli, srv_addr, pkt).unwrap(), 8);
    let r1 = udp_recv_bytes(srv, 512).unwrap();
    let recv_b = r1[0];
    let peer = r1[1];
    assert_eq(peer, cli_addr);
    assert_eq(len(recv_b), 8);
    assert_eq(recv_b[0], 255);
    assert_eq(recv_b[1], 0);
    assert_eq(recv_b[2], 128);
    assert_eq(recv_b[7], 254);

    // 3. String payload via udp_send_to remains supported.
    assert_eq(udp_send_to(srv, cli_addr, "pong!").unwrap(), 5);
    let r2 = udp_recv_bytes(cli, 512).unwrap();
    assert_eq(r2[1], srv_addr);
    assert_eq(len(r2[0]), 5);
    assert_eq(r2[0][0], 112);

    udp_close(cli);
    udp_close(srv);
    println("UDP_BIN_OK");
    return 0;
}
"#;
    run_three_engines(&dir, "udp_bin", src, "UDP_BIN_OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_fetch_timeout_and_out_file_streaming() {
    let dir = scratch_dir("http_ext");

    // Local test HTTP server serving:
    // - /slow -> sleeps 600ms before responding (triggers timeout_ms: 150)
    // - /redirect -> 302 to /binary with HTML redirect body (must not pollute out_file)
    // - /binary -> 140 KiB non-UTF-8 bytes (0xFF 0x00 ... cycling)
    // - /chunked -> chunked non-UTF-8 bytes
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    let addr = listener.local_addr().unwrap().to_string();

    let mut binary_payload = Vec::with_capacity(140 * 1024);
    for i in 0..(140 * 1024) {
        binary_payload.push(((i * 31 + 255) & 0xff) as u8);
    }
    let expected_bin = binary_payload.clone();
    let expected_chunked: Vec<u8> = [0xFF, 0x00, 0xFE, 0x80, 0x41, 0x42, 0x00, 0x99].repeat(200);
    let chunked_clone = expected_chunked.clone();

    let server = thread::spawn(move || {
        // 4 requests * 3 engines = 12 requests (or 8 without `native`)
        let expected_reqs = if cfg!(feature = "native") { 12 } else { 8 };
        for _ in 0..expected_reqs {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let bin_clone = binary_payload.clone();
            let ch_clone = chunked_clone.clone();
            thread::spawn(move || {
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_s = String::from_utf8_lossy(&req_buf[..n]);
                let path = req_s
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/slow" {
                    thread::sleep(Duration::from_millis(600));
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nslow");
                } else if path == "/redirect" {
                    let body = b"redirecting";
                    let head = format!(
                        "HTTP/1.1 302 Found\r\nlocation: /binary\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                } else if path == "/binary" {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        bin_clone.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&bin_clone);
                } else if path == "/chunked" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                    );
                    for piece in ch_clone.chunks(333) {
                        let hdr = format!("{:x}\r\n", piece.len());
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(piece);
                        let _ = stream.write_all(b"\r\n");
                    }
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
                let _ = stream.flush();
            });
        }
    });

    for (idx, engine) in ["tree", "vm", "aot"].iter().enumerate() {
        if *engine == "aot" && !cfg!(feature = "native") {
            continue;
        }
        let bin_out = dir.join(format!("out_bin_{}.dat", idx));
        let chk_out = dir.join(format!("out_chk_{}.dat", idx));
        let bin_lit = bin_out.to_str().unwrap().replace('\\', "\\\\");
        let chk_lit = chk_out.to_str().unwrap().replace('\\', "\\\\");
        let src = format!(
            r#"import "http";
fn main() {{
    let slow_res = http_fetch("GET", "http://{addr}/slow", null, null, map("timeout_ms", 150));
    assert(is_err(slow_res));

    let dl1 = http_fetch("GET", "http://{addr}/redirect", null, null, map("out_file", "{bin_lit}", "timeout_ms", 5000)).unwrap();
    assert_eq(dl1["status"], 200);
    assert_eq(dl1["bytes_written"], {bin_len});
    assert_eq(dl1["body"], "");
    assert_eq(len(dl1["body_bytes"]), 0);

    let dl2 = http_fetch("GET", "http://{addr}/chunked", null, null, map("out_file", "{chk_lit}", "timeout_ms", 5000)).unwrap();
    assert_eq(dl2["status"], 200);
    assert_eq(dl2["bytes_written"], {chk_len});

    println("HTTP_EXT_OK");
    return 0;
}}
"#,
            addr = addr,
            bin_lit = bin_lit,
            chk_lit = chk_lit,
            bin_len = expected_bin.len(),
            chk_len = expected_chunked.len(),
        );

        let started = Instant::now();
        if *engine == "aot" {
            let aot_src = dir.join("http_ext_aot.matrix");
            std::fs::write(&aot_src, &src).unwrap();
            let aot_exe = dir.join(if cfg!(windows) {
                "http_ext_aot.exe"
            } else {
                "http_ext_aot"
            });
            let b = Command::new(bin())
                .args([
                    "build",
                    aot_src.to_str().unwrap(),
                    "-o",
                    aot_exe.to_str().unwrap(),
                ])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert_eq!(
                b.status.code(),
                Some(0),
                "AOT build failed: {}",
                String::from_utf8_lossy(&b.stderr)
            );
            let r = Command::new(&aot_exe).current_dir(&dir).output().unwrap();
            assert_eq!(
                r.status.code(),
                Some(0),
                "AOT failed: {}",
                String::from_utf8_lossy(&r.stderr)
            );
            assert!(String::from_utf8_lossy(&r.stdout).contains("HTTP_EXT_OK"));
        } else {
            let (code, stdout, stderr) = run_engine(&dir, engine, "http_ext", &src);
            assert_eq!(code, 0, "{} failed: {}", engine, stderr);
            assert!(stdout.contains("HTTP_EXT_OK"));
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{} took too long: {:?}",
            engine,
            started.elapsed()
        );

        assert_eq!(
            std::fs::read(&bin_out).expect("read out_bin"),
            expected_bin,
            "streamed binary file mismatch"
        );
        assert_eq!(
            std::fs::read(&chk_out).expect("read out_chk"),
            expected_chunked,
            "streamed chunked file mismatch"
        );
    }

    let _ = server.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_fetch_unix_socket() {
    let dir = scratch_dir("http_uds");
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixListener;
        let sock_path = dir.join("docker.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix listener");
        let server = thread::spawn(move || {
            let expected_conns = if cfg!(feature = "native") { 3 } else { 2 };
            for _ in 0..expected_conns {
                let (mut stream, _) = listener.accept().expect("accept uds");
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /containers/json HTTP/1.1"));
                let body = br#"[{"Id":"abc"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                let _ = stream.flush();
            }
        });
        let sock_lit = sock_path.to_str().unwrap().replace('\\', "\\\\");
        let src = format!(
            r#"import "http";
fn main() {{
    let res = http_fetch("GET", "http://localhost/containers/json", null, null,
        map("unix_socket", "{sock}", "timeout_ms", 3000)).unwrap();
    assert_eq(res["status"], 200);
    assert(res["body"].contains("abc"));
    println("UDS_FETCH_OK");
    return 0;
}}
"#,
            sock = sock_lit
        );
        run_three_engines(&dir, "uds_http", &src, "UDS_FETCH_OK");
        server.join().expect("uds server");
    }
    #[cfg(not(unix))]
    {
        let sock_lit = dir
            .join("docker.sock")
            .to_str()
            .unwrap()
            .replace('\\', "\\\\");
        let src = format!(
            r#"import "http";
fn main() {{
    let res = http_fetch("GET", "http://localhost/containers/json", null, null,
        map("unix_socket", "{sock}", "timeout_ms", 1000));
    assert(is_err(res));
    println("UDS_NON_UNIX_ERR_OK");
    return 0;
}}
"#,
            sock = sock_lit
        );
        run_three_engines(&dir, "uds_http_win", &src, "UDS_NON_UNIX_ERR_OK");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_serve_static_range_206_and_416() {
    let dir = scratch_dir("http_range");
    let root = dir.join("www");
    std::fs::create_dir_all(&root).expect("mkdir www");

    // 1024-byte deterministic binary asset containing invalid UTF-8 bytes
    let mut asset = Vec::with_capacity(1024);
    for i in 0..1024 {
        asset.push(((i * 7 + 128) & 0xff) as u8);
    }
    std::fs::write(root.join("blob.bin"), &asset).expect("write blob.bin");

    let root_lit = root.to_str().unwrap().replace('\\', "\\\\");
    let src = format!(
        r#"import "http";

fn main() {{
    // 1. Direct unit checks on http_serve_static
    let full = http_serve_static("{root}", "/blob.bin", null);
    assert_eq(full["status"], 200);
    assert_eq(full["headers"]["accept-ranges"], "bytes");
    assert_eq(len(full["body"]), 1024);

    let r1 = http_serve_static("{root}", "/blob.bin", map("range", "bytes=10-25"));
    assert_eq(r1["status"], 206);
    assert_eq(r1["headers"]["content-range"], "bytes 10-25/1024");
    assert_eq(r1["headers"]["accept-ranges"], "bytes");
    assert_eq(len(r1["body"]), 16);
    assert_eq(r1["body"][0], full["body"][10]);
    assert_eq(r1["body"][15], full["body"][25]);

    let r_open = http_serve_static("{root}", "/blob.bin", map("Range", "bytes=1000-"));
    assert_eq(r_open["status"], 206);
    assert_eq(r_open["headers"]["content-range"], "bytes 1000-1023/1024");
    assert_eq(len(r_open["body"]), 24);

    let r_suf = http_serve_static("{root}", "/blob.bin", map("range", "bytes=-16"));
    assert_eq(r_suf["status"], 206);
    assert_eq(r_suf["headers"]["content-range"], "bytes 1008-1023/1024");
    assert_eq(len(r_suf["body"]), 16);
    assert_eq(r_suf["body"][0], full["body"][1008]);

    let r_clamp = http_serve_static("{root}", "/blob.bin", map("range", "bytes=1010-99999"));
    assert_eq(r_clamp["status"], 206);
    assert_eq(r_clamp["headers"]["content-range"], "bytes 1010-1023/1024");
    assert_eq(len(r_clamp["body"]), 14);

    let r_bad = http_serve_static("{root}", "/blob.bin", map("range", "bytes=2000-2010"));
    assert_eq(r_bad["status"], 416);
    assert_eq(r_bad["headers"]["content-range"], "bytes */1024");

    let r_rev = http_serve_static("{root}", "/blob.bin", map("range", "bytes=50-10"));
    assert_eq(r_rev["status"], 416);

    // 2. Live HTTP loopback server test
    let srv = new HttpServer();
    srv.logging = false;
    srv.opts["reactor"] = false;
    srv.get("/files/*", fn(req) {{
        return http_serve_static("{root}", "/" + req["params"]["*"], req["headers"]);
    }});
    let addr = srv.bind("127.0.0.1:0");
    let t = spawn(fn() {{
        return srv.serve(3);
    }});

    let h1 = http_fetch("GET", "http://" + addr + "/files/blob.bin", map("Range", "bytes=100-115")).unwrap();
    assert_eq(h1["status"], 206);
    assert_eq(h1["headers"]["content-range"], "bytes 100-115/1024");
    assert_eq(len(h1["body_bytes"]), 16);
    assert_eq(h1["body_bytes"][0], full["body"][100]);

    let h2 = http_fetch("GET", "http://" + addr + "/files/blob.bin", map("Range", "bytes=5000-6000")).unwrap();
    assert_eq(h2["status"], 416);
    assert_eq(h2["headers"]["content-range"], "bytes */1024");

    let h3 = http_fetch("GET", "http://" + addr + "/files/blob.bin").unwrap();
    assert_eq(h3["status"], 200);
    assert_eq(h3["headers"]["accept-ranges"], "bytes");
    assert_eq(len(h3["body_bytes"]), 1024);

    t.join();
    srv.shutdown();
    println("STATIC_RANGE_OK");
    return 0;
}}
"#,
        root = root_lit
    );
    run_three_engines(&dir, "range", &src, "STATIC_RANGE_OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn net_phase2_sandbox_and_basedir_enforcement() {
    let dir = scratch_dir("sandbox_policy");
    let allowed_dir = dir.join("allowed");
    let outside_dir = dir.join("outside");
    std::fs::create_dir_all(&allowed_dir).expect("mkdir allowed");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside");

    // 1. --sandbox rejects dns_lookup & new socket natives
    let sandbox_script = dir.join("sb.matrix");
    std::fs::write(
        &sandbox_script,
        r#"fn main() {
    try { let _ = dns_lookup("localhost"); return 1; } catch (e) { println("sb_dns"); }
    try { let _ = tcp_read_bytes(1, 8); return 2; } catch (e) { println("sb_tcp_rb"); }
    try { let _ = tcp_shutdown(1, "write"); return 3; } catch (e) { println("sb_tcp_sd"); }
    try { let _ = tcp_set_nodelay(1, true); return 4; } catch (e) { println("sb_tcp_nd"); }
    try { let _ = udp_recv_bytes(1, 8); return 5; } catch (e) { println("sb_udp_rb"); }
    try { let _ = udp_set_timeout(1, 10); return 6; } catch (e) { println("sb_udp_to"); }
    return 0;
}
"#,
    )
    .unwrap();
    for engine in ["tree", "vm"] {
        let out = Command::new(bin())
            .args([
                "run",
                "--sandbox",
                "--engine",
                engine,
                sandbox_script.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "sandbox {} failed: {}",
            engine,
            String::from_utf8_lossy(&out.stderr)
        );
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(
            s.contains("sb_dns") && s.contains("sb_udp_to"),
            "stdout={}",
            s
        );
    }

    // 2. Engine::deny(Capability::Network) blocks dns_lookup cleanly
    let denied = spid3r_lang::embed::Engine::new()
        .deny(spid3r_lang::embed::Capability::Network)
        .run(
            "deny_net_p2",
            r#"fn main() {
                try { let _ = dns_lookup("localhost"); return 1; } catch (e) { println("embed_denied"); }
                return 0;
            }"#,
        )
        .unwrap();
    assert_eq!(denied.exit_code, 0);
    assert_eq!(denied.output.trim(), "embed_denied");

    // 3. security.basedir blocks http_fetch out_file outside basedir while allowing inside
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    let addr = listener.local_addr().unwrap().to_string();
    let srv = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello");
        }
    });

    let ini_path = dir.join("basedir.ini");
    std::fs::write(
        &ini_path,
        format!("[security]\nbasedir = {}\n", allowed_dir.to_str().unwrap()),
    )
    .unwrap();
    let out_outside = outside_dir.join("escape.dat");
    let out_inside = allowed_dir.join("ok.dat");
    let bd_script = dir.join("bd.matrix");
    std::fs::write(
        &bd_script,
        format!(
            r#"import "http";
fn main() {{
    try {{
        let _ = http_fetch("GET", "http://{addr}/", null, null, map("out_file", "{outside}"));
        return 1;
    }} catch (e) {{
        println("basedir_blocked_outside");
    }}
    let okr = http_fetch("GET", "http://{addr}/", null, null, map("out_file", "{inside}")).unwrap();
    assert_eq(okr["bytes_written"], 5);
    return 0;
}}
"#,
            addr = addr,
            outside = out_outside.to_str().unwrap().replace('\\', "\\\\"),
            inside = out_inside.to_str().unwrap().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let bd_run = Command::new(bin())
        .args(["run", "--engine", "vm", bd_script.to_str().unwrap()])
        .env("SPID3R_INI", &ini_path)
        .output()
        .unwrap();
    assert_eq!(
        bd_run.status.code(),
        Some(0),
        "basedir run failed: {}",
        String::from_utf8_lossy(&bd_run.stderr)
    );
    assert!(String::from_utf8_lossy(&bd_run.stdout).contains("basedir_blocked_outside"));
    assert!(!out_outside.exists());
    assert_eq!(std::fs::read(&out_inside).unwrap(), b"hello");

    // 4. security.deny_filesystem = true blocks http_fetch out_file
    let deny_fs_ini = dir.join("deny_fs.ini");
    std::fs::write(&deny_fs_ini, "[security]\ndeny_filesystem = true\n").unwrap();
    let dfs_script = dir.join("dfs.matrix");
    std::fs::write(
        &dfs_script,
        format!(
            r#"import "http";
fn main() {{
    try {{
        let _ = http_fetch("GET", "http://127.0.0.1:9/", null, null, map("out_file", "{inside}"));
        return 1;
    }} catch (e) {{
        println("deny_fs_blocked");
    }}
    return 0;
}}
"#,
            inside = out_inside.to_str().unwrap().replace('\\', "\\\\"),
        ),
    )
    .unwrap();
    let dfs_run = Command::new(bin())
        .args(["run", "--engine", "vm", dfs_script.to_str().unwrap()])
        .env("SPID3R_INI", &deny_fs_ini)
        .output()
        .unwrap();
    assert_eq!(
        dfs_run.status.code(),
        Some(0),
        "deny_filesystem run failed: {}",
        String::from_utf8_lossy(&dfs_run.stderr)
    );
    assert!(String::from_utf8_lossy(&dfs_run.stdout).contains("deny_fs_blocked"));

    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
}

/// MOD-09: `http_serve_static` streams files above `STATIC_INLINE_MAX` from the
/// file handle (both the buffered and the reactor server paths) while small
/// files and small ranges stay inline.
#[test]
fn mod09_http_serve_static_streams_large_files() {
    let dir = scratch_dir("http_stream_static");
    let root = dir.join("www");
    std::fs::create_dir_all(&root).expect("mkdir www");

    let size: usize = 1_572_864; // 1.5 MiB > STATIC_INLINE_MAX (1 MiB)
    let mut large = Vec::with_capacity(size);
    for i in 0..size {
        large.push(((i * 13 + 7) & 0xff) as u8);
    }
    std::fs::write(root.join("large.bin"), &large).expect("write large.bin");

    let mut small = Vec::with_capacity(16);
    for i in 0..16 {
        small.push(((i * 13 + 7) & 0xff) as u8);
    }
    std::fs::write(root.join("small.bin"), &small).expect("write small.bin");

    let root_lit = root.to_str().unwrap().replace('\\', "\\\\");
    let range_end: usize = 1_300_000;
    let range_len: usize = range_end - 10 + 1;
    let last: usize = size - 1;
    let src = format!(
        r#"import "http";

fn expect_byte(i) {{
    return (i * 13 + 7) % 256;
}}

fn main() {{
    // Direct call: a file above STATIC_INLINE_MAX returns a streaming response.
    let big = http_serve_static("{root}", "/large.bin", null);
    assert_eq(big["status"], 200);
    assert_eq(big["headers"]["accept-ranges"], "bytes");
    assert(big["body"] == null, "large file must stream, not inline");
    assert(big.has("stream"), "large file response carries a stream source");
    assert(string(big["headers"]["etag"]).starts_with("W/"), "large file etag is weak");

    let cond = http_serve_static("{root}", "/large.bin", map("if-none-match", big["headers"]["etag"]));
    assert_eq(cond["status"], 304);
    assert_eq(len(cond["body"]), 0);

    // Large range streams too; a small range on the same file stays inline.
    let rng = http_serve_static("{root}", "/large.bin", map("range", "bytes=10-{range_end}"));
    assert_eq(rng["status"], 206);
    assert_eq(rng["headers"]["content-range"], "bytes 10-{range_end}/{size}");
    assert(rng["body"] == null, "large range must stream");
    assert(rng.has("stream"), "large range response carries a stream source");
    let small_rng = http_serve_static("{root}", "/large.bin", map("range", "bytes=10-25"));
    assert_eq(small_rng["status"], 206);
    assert_eq(len(small_rng["body"]), 16);
    assert_eq(small_rng["body"][0], expect_byte(10));

    // Files at or below the threshold still come back inline.
    let small = http_serve_static("{root}", "/small.bin", null);
    assert_eq(small["status"], 200);
    assert_eq(len(small["body"]), 16);
    assert(small["body"][0] == expect_byte(0));

    // Live server, buffered path (reactor off).
    let srv = new HttpServer();
    srv.logging = false;
    srv.opts["reactor"] = false;
    srv.get("/files/*", fn(req) {{
        return http_serve_static("{root}", "/" + req["params"]["*"], req["headers"]);
    }});
    let addr = srv.bind("127.0.0.1:0");
    let t = spawn(fn() {{
        return srv.serve(2);
    }});
    let h1 = http_fetch("GET", "http://" + addr + "/files/large.bin").unwrap();
    assert_eq(h1["status"], 200);
    assert_eq(len(h1["body_bytes"]), {size});
    assert_eq(h1["body_bytes"][0], expect_byte(0));
    assert_eq(h1["body_bytes"][{last}], expect_byte({last}));
    let h2 = http_fetch("GET", "http://" + addr + "/files/large.bin", map("Range", "bytes=10-{range_end}")).unwrap();
    assert_eq(h2["status"], 206);
    assert_eq(len(h2["body_bytes"]), {range_len});
    assert_eq(h2["body_bytes"][0], expect_byte(10));
    assert_eq(h2["body_bytes"][{range_len_minus_1}], expect_byte({range_end}));
    t.join();
    srv.shutdown();

    // Live server, default reactor path.
    let srv2 = new HttpServer();
    srv2.logging = false;
    srv2.get("/files/*", fn(req) {{
        return http_serve_static("{root}", "/" + req["params"]["*"], req["headers"]);
    }});
    let addr2 = srv2.bind("127.0.0.1:0");
    let t2 = spawn(fn() {{
        return srv2.serve(1);
    }});
    let h3 = http_fetch("GET", "http://" + addr2 + "/files/large.bin").unwrap();
    assert_eq(h3["status"], 200);
    assert_eq(len(h3["body_bytes"]), {size});
    assert_eq(h3["body_bytes"][{last}], expect_byte({last}));
    t2.join();
    srv2.shutdown();

    println("STATIC_STREAM_OK");
    return 0;
}}
"#,
        root = root_lit,
        size = size,
        last = last,
        range_end = range_end,
        range_len = range_len,
        range_len_minus_1 = range_len - 1
    );
    run_three_engines(&dir, "static_stream", &src, "STATIC_STREAM_OK");
    let _ = std::fs::remove_dir_all(&dir);
}
