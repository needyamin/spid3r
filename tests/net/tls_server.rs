//! TLS server natives (`tls_listen`, `tls_accept`) across Tree and VM engines.

#![cfg(feature = "tls")]

#[path = "../common/tls_fixture.rs"]
mod tls_fixture;

use native_tls::{Certificate, TlsConnector};
use spid3r_lang::diagnostics::Diagnostic;
use spid3r_lang::interpreter::Interp;
use spid3r_lang::modules;
use spid3r_lang::parser;
use spid3r_lang::semantic;
use spid3r_lang::vm::Vm;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tls_fixture::{escape_matrix_str, TempTlsFixture, LOCALHOST_CERT_DER};

const CASE_TIMEOUT: Duration = Duration::from_secs(60);

type Runner = fn(&str, &str) -> Result<i32, Diagnostic>;

fn run_tree(src: &str, name: &str) -> Result<i32, Diagnostic> {
    let program = parser::parse_file(src, Arc::from(name))?;
    semantic::check_file(&program, true, name)?;
    let interp = Interp::new(Arc::from(name), modules::default_module_dirs());
    interp.run_program(&program)
}

fn run_vm(src: &str, name: &str) -> Result<i32, Diagnostic> {
    let program = parser::parse_file(src, Arc::from(name))?;
    semantic::check_file(&program, true, name)?;
    let dirs = modules::default_module_dirs();
    let mut vm = Vm::new(Arc::from(name), dirs);
    vm.run_program(&program)
}

fn run_both(name: &str, src: &str) {
    let cases: [(&str, Runner); 2] = [("tree", run_tree), ("vm", run_vm)];
    for (engine, run) in cases {
        let (tx, rx) = mpsc::channel();
        let src = src.to_string();
        let label = name.to_string();
        std::thread::Builder::new()
            .name(format!("{name}-{engine}"))
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                let _ = tx.send(run(&src, &label));
            })
            .expect("spawn case thread");
        match rx.recv_timeout(CASE_TIMEOUT) {
            Ok(Ok(0)) => {}
            Ok(Ok(code)) => panic!("[{name}/{engine}] exited {code}"),
            Ok(Err(e)) => panic!("[{name}/{engine}] failed: {e:?}"),
            Err(_) => panic!(
                "[{name}/{engine}] did not finish within {:?} — case is hung",
                CASE_TIMEOUT
            ),
        }
    }
}

fn run_both_with_client<F>(name: &str, make_src: impl Fn(&Path) -> String, client_fn: F)
where
    F: Fn(u16) + Send + Sync + Clone + 'static,
{
    let cases: [(&str, Runner); 2] = [("tree", run_tree), ("vm", run_vm)];
    for (engine, run) in cases {
        let fix = TempTlsFixture::new();
        let port_file = fix.dir.join(format!("port_{engine}.txt"));
        let src = make_src(&port_file);

        let port_file_client = port_file.clone();
        let cfn = client_fn.clone();
        let client_handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            let port: u16 = loop {
                if let Ok(text) = std::fs::read_to_string(&port_file_client) {
                    if let Ok(p) = text.trim().parse::<u16>() {
                        break p;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for server port file"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            cfn(port);
        });

        let (tx, rx) = mpsc::channel();
        let label = name.to_string();
        std::thread::Builder::new()
            .name(format!("{name}-{engine}"))
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                let _ = tx.send(run(&src, &label));
            })
            .expect("spawn case thread");

        match rx.recv_timeout(CASE_TIMEOUT) {
            Ok(Ok(0)) => {}
            Ok(Ok(code)) => panic!("[{name}/{engine}] exited {code}"),
            Ok(Err(e)) => panic!("[{name}/{engine}] failed: {e:?}"),
            Err(_) => panic!(
                "[{name}/{engine}] did not finish within {:?} — case is hung",
                CASE_TIMEOUT
            ),
        }
        client_handle.join().expect("client thread panicked");
    }
}

fn rust_tls_connector() -> TlsConnector {
    let cert = Certificate::from_der(LOCALHOST_CERT_DER).expect("parse der cert");
    TlsConnector::builder()
        .add_root_certificate(cert)
        .build()
        .expect("build TlsConnector")
}

#[test]
fn tls_echo_and_binary_roundtrip_on_tree_and_vm() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);

    run_both_with_client(
        "tls_echo_and_binary_roundtrip",
        move |port_file| {
            let pf = escape_matrix_str(port_file);
            format!(
                r#"
fn main() {{
    let l = tls_listen("{p12}", "", 0).unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let parts = addr.split(":");
    let port = parts[len(parts) - 1];
    write_file_atomic("{pf}", port);

    let conn = tls_accept(l, 10000).unwrap();
    assert(conn != null);
    let msg = tcp_read(conn, 1024).unwrap();
    assert_eq(msg, "hello tls");
    tcp_write(conn, "ECHO:" + msg).unwrap();

    let raw = tcp_read_exact(conn, 5).unwrap();
    assert_eq(raw, bytes([0, 1, 254, 255, 128]));
    tcp_write_bytes(conn, raw).unwrap();

    tcp_close(conn);
    tcp_close(l);
    return 0;
}}
"#
            )
        },
        |port| {
            let connector = rust_tls_connector();
            let tcp = TcpStream::connect(("127.0.0.1", port)).expect("tcp connect");
            let mut tls = connector.connect("localhost", tcp).expect("tls handshake");
            tls.write_all(b"hello tls").unwrap();
            tls.flush().unwrap();

            let mut buf = [0u8; 14];
            tls.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ECHO:hello tls");

            let payload = [0u8, 1, 254, 255, 128];
            tls.write_all(&payload).unwrap();
            tls.flush().unwrap();

            let mut reply = [0u8; 5];
            tls.read_exact(&mut reply).unwrap();
            assert_eq!(reply, payload);
        },
    );
}

#[test]
fn tls_accept_timeout_and_non_tls_peer_do_not_wedge() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);

    run_both_with_client(
        "tls_accept_timeout_and_non_tls_peer",
        move |port_file| {
            let pf = escape_matrix_str(port_file);
            format!(
                r#"
fn main() {{
    let l = tls_listen("{p12}", null, "127.0.0.1:0").unwrap();
    let timed_out = tls_accept(l, 50);
    assert_eq(timed_out, null);

    let addr = tcp_local_addr(l).unwrap();
    let parts = addr.split(":");
    let port = parts[len(parts) - 1];
    write_file_atomic("{pf}", port);

    // First peer speaks plaintext HTTP instead of TLS ClientHello.
    let bad = tls_accept(l, 10000);
    assert(is_err(bad));

    // Listener must remain healthy for the subsequent valid TLS client.
    let conn = tls_accept(l, 10000).unwrap();
    assert(conn != null);
    let msg = tcp_read(conn, 1024).unwrap();
    assert_eq(msg, "after-bad");
    tcp_write(conn, "OK:" + msg).unwrap();

    tcp_close(conn);
    tcp_close(l);
    return 0;
}}
"#
            )
        },
        |port| {
            // Peer 1: plain HTTP without TLS handshake.
            {
                let mut plain = TcpStream::connect(("127.0.0.1", port)).expect("plain connect");
                let _ = plain.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
                let _ = plain.flush();
            }

            // Peer 2: real TLS client.
            let connector = rust_tls_connector();
            let tcp = TcpStream::connect(("127.0.0.1", port)).expect("tls tcp connect");
            let mut tls = connector.connect("localhost", tcp).expect("tls handshake");
            tls.write_all(b"after-bad").unwrap();
            tls.flush().unwrap();

            let mut buf = [0u8; 12];
            tls.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"OK:after-bad");
        },
    );
}

#[test]
fn tls_http_read_request_and_write_response_on_tree_and_vm() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);

    run_both_with_client(
        "tls_http_read_request_and_write_response",
        move |port_file| {
            let pf = escape_matrix_str(port_file);
            format!(
                r#"
fn main() {{
    let l = tls_listen("{p12}", "", "127.0.0.1:0").unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let parts = addr.split(":");
    let port = parts[len(parts) - 1];
    write_file_atomic("{pf}", port);

    let conn = tls_accept(l, 10000).unwrap();
    assert(conn != null);

    // Poll before reading to exercise kernel_poll / conn.pending interaction.
    let ready = tcp_poll([conn], 5000).unwrap();
    assert(len(ready["readable"]) >= 0);

    let req = http_read_request(conn).unwrap();
    assert_eq(req["method"], "POST");
    assert_eq(req["path"], "/tls/echo");
    assert_eq(req["query"]["a"], "1");
    assert_eq(req["headers"]["x-client"], "spid3r");
    assert_eq(req["body"], "secret");

    http_write_response(conn, 200, map("x-tls", "ok"), "{{\"ok\":true}}").unwrap();
    tcp_close(conn);
    tcp_close(l);
    return 0;
}}
"#
            )
        },
        |port| {
            let connector = rust_tls_connector();
            let tcp = TcpStream::connect(("127.0.0.1", port)).expect("tcp connect");
            let mut tls = connector.connect("localhost", tcp).expect("tls handshake");
            let req = b"POST /tls/echo?a=1 HTTP/1.1\r\nhost: localhost\r\nx-client: spid3r\r\ncontent-length: 6\r\n\r\nsecret";
            tls.write_all(req).unwrap();
            tls.flush().unwrap();

            let mut resp = Vec::new();
            tls.read_to_end(&mut resp).unwrap();
            let resp_str = String::from_utf8(resp).expect("utf8 response");
            assert!(
                resp_str.starts_with("HTTP/1.1 200 OK\r\n"),
                "unexpected status: {resp_str}"
            );
            assert!(
                resp_str.to_ascii_lowercase().contains("x-tls: ok\r\n"),
                "missing x-tls header: {resp_str}"
            );
            assert!(
                resp_str.ends_with("\r\n\r\n{\"ok\":true}"),
                "unexpected body: {resp_str}"
            );
        },
    );
}

#[test]
fn tls_wss_handshake_via_ws_accept_on_tree_and_vm() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);
    let cert_pem = escape_matrix_str(&fix.cert_pem_path);

    let src = format!(
        r#"
fn main() {{
    let l = tls_listen("{p12}", "", "127.0.0.1:0").unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let parts = addr.split(":");
    let port = parts[len(parts) - 1];

    let done = channel();
    spawn fn() {{
        // Connection 1: untrusted wss client rejects the self-signed cert.
        // Depending on TLS 1.2 vs 1.3 timing, server tls_accept may fail the
        // handshake directly or return a stream whose client immediately closes.
        let r1 = tls_accept(l, 5000);
        if is_ok(r1) {{
            let c1 = r1.unwrap();
            try {{
                let _ = ws_accept(c1);
            }} catch _e {{}}
            tcp_close(c1);
        }}

        // Connection 2: trusted wss client upgrades and exchanges text + binary frames.
        let conn = tls_accept(l, 5000).unwrap();
        let ws = ws_accept(conn).unwrap();
        let msg = ws_recv(ws).unwrap();
        assert_eq(msg, "ping");
        ws_send(ws, "wss:" + msg).unwrap();

        let bin = ws_recv(ws).unwrap();
        assert_eq(bin, bytes([0, 1, 254, 255]));
        ws_send_bytes(ws, bin).unwrap();

        sleep_ms(100);
        ws_close(ws);
        done.send("ok");
    }};

    // Without ca_cert, default OS trust store must reject the self-signed cert.
    let untrusted_threw = false;
    try {{
        let _bad = ws_connect("wss://localhost:" + port);
    }} catch e {{
        untrusted_threw = true;
    }}
    assert(untrusted_threw);

    // With explicit ca_cert, wss handshake and text/binary frames succeed.
    let ws = ws_connect("wss://localhost:" + port, map("ca_cert", "{cert_pem}")).unwrap();
    ws_send(ws, "ping").unwrap();
    assert_eq(ws_recv(ws).unwrap(), "wss:ping");

    let payload = bytes([0, 1, 254, 255]);
    ws_send_bytes(ws, payload).unwrap();
    assert_eq(ws_recv(ws).unwrap(), payload);

    ws_close(ws);
    assert_eq(done.recv(), "ok");
    tcp_close(l);
    return 0;
}}
"#
    );

    run_both("tls_wss_handshake_via_ws_accept", &src);
}

#[test]
fn tls_listen_rejects_pem_and_invalid_inputs_on_tree_and_vm() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);
    let cert_pem = escape_matrix_str(&fix.cert_pem_path);
    let dummy_key = escape_matrix_str(&fix.dummy_key_path);
    let missing = escape_matrix_str(&fix.dir.join("does_not_exist.p12"));

    let src = format!(
        r#"
fn main() {{
    // PEM certificate + key rejected cleanly with PKCS#12 guidance.
    let pem_res = tls_listen("{cert_pem}", "{dummy_key}", "127.0.0.1:0");
    assert(is_err(pem_res));

    // Wrong passphrase for valid PKCS#12 rejected cleanly.
    let bad_pass = tls_listen("{p12}", "wrong-passphrase", "127.0.0.1:0");
    assert(is_err(bad_pass));

    // Missing file rejected cleanly.
    let missing_res = tls_listen("{missing}", "", "127.0.0.1:0");
    assert(is_err(missing_res));

    // Plain TCP listener cannot be passed to tls_accept.
    let plain = tcp_listen("127.0.0.1:0").unwrap();
    let threw_plain = false;
    try {{
        let _ = tls_accept(plain, 50);
    }} catch e {{
        threw_plain = true;
    }}
    assert(threw_plain);
    tcp_close(plain);

    // TLS listener cannot be passed to tcp_accept_timeout.
    let tl = tls_listen("{p12}", "", "127.0.0.1:0").unwrap();
    let threw_tls = false;
    try {{
        let _ = tcp_accept_timeout(tl, 50);
    }} catch e {{
        threw_tls = true;
    }}
    assert(threw_tls);
    tcp_close(tl);

    return 0;
}}
"#
    );

    run_both("tls_listen_rejects_pem_and_invalid_inputs", &src);
}

#[test]
fn tls_listen_and_ca_cert_enforce_security_policy() {
    let fix = TempTlsFixture::new();
    let allowed_dir = fix.dir.join("allowed");
    let outside_dir = fix.dir.join("outside");
    std::fs::create_dir_all(&allowed_dir).expect("mkdir allowed");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside");

    let inside_p12 = allowed_dir.join("inside.p12");
    let outside_p12 = outside_dir.join("outside.p12");
    let outside_cert = outside_dir.join("outside_cert.pem");
    std::fs::copy(&fix.p12_path, &inside_p12).expect("copy inside p12");
    std::fs::copy(&fix.p12_path, &outside_p12).expect("copy outside p12");
    std::fs::copy(&fix.cert_pem_path, &outside_cert).expect("copy outside cert");

    let ini_path = fix.dir.join("spid3r.ini");
    std::fs::write(
        &ini_path,
        format!(
            "[security]\nbasedir = {}\n",
            escape_matrix_str(&allowed_dir)
        ),
    )
    .expect("write ini");

    let script_path = allowed_dir.join("policy_check.matrix");
    let inside_p12_s = escape_matrix_str(&inside_p12);
    let outside_p12_s = escape_matrix_str(&outside_p12);
    let outside_cert_s = escape_matrix_str(&outside_cert);
    std::fs::write(
        &script_path,
        format!(
            r#"
fn main() {{
    // Inside basedir succeeds.
    let l = tls_listen("{inside_p12_s}", "", "127.0.0.1:0").unwrap();
    tcp_close(l);

    // Outside basedir is rejected by fs_policy guard on tls_listen.
    let denied_listen = false;
    try {{
        let _ = tls_listen("{outside_p12_s}", "", "127.0.0.1:0");
    }} catch e {{
        assert(string(e).contains("path outside basedir"));
        denied_listen = true;
    }}
    assert(denied_listen);

    // Outside basedir is rejected by check_path on http_fetch ca_cert.
    let fetch_res = http_fetch("GET", "https://localhost:1/", null, null, map("ca_cert", "{outside_cert_s}"));
    assert(is_err(fetch_res));
    println("POLICY_OK");
    return 0;
}}
"#
        ),
    )
    .expect("write policy script");

    let bin = env!("CARGO_BIN_EXE_spid3r");
    for engine in ["tree", "vm"] {
        let out = std::process::Command::new(bin)
            .env("SPID3R_INI", &ini_path)
            .args(["run", "--engine", engine, script_path.to_str().unwrap()])
            .output()
            .expect("run spid3r basedir policy test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "[{engine}] basedir test failed: {stderr}\nstdout: {stdout}"
        );
        assert!(stdout.contains("POLICY_OK"), "[{engine}] stdout: {stdout}");
    }

    // --sandbox denies tls_listen as a Network capability.
    let sandbox_script = fix.dir.join("sandbox_check.matrix");
    let p12_s = escape_matrix_str(&fix.p12_path);
    std::fs::write(
        &sandbox_script,
        format!(
            r#"
fn main() {{
    let denied = false;
    try {{
        let _ = tls_listen("{p12_s}", "", "127.0.0.1:0");
    }} catch e {{
        assert(string(e).contains("sandboxed: network access denied"));
        denied = true;
    }}
    assert(denied);
    println("SANDBOX_OK");
    return 0;
}}
"#
        ),
    )
    .expect("write sandbox script");

    for engine in ["tree", "vm"] {
        let out = std::process::Command::new(bin)
            .args([
                "run",
                "--sandbox",
                "--engine",
                engine,
                sandbox_script.to_str().unwrap(),
            ])
            .output()
            .expect("run spid3r sandbox test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "[{engine}] sandbox test failed: {stderr}\nstdout: {stdout}"
        );
        assert!(stdout.contains("SANDBOX_OK"), "[{engine}] stdout: {stdout}");
    }
}

/// Audit A-9: `security.deny_filesystem = true` (even without `deny_network`)
/// denies `tls_listen` cert paths and `http_fetch` `ca_cert` paths identically
/// for existing and non-existing files so no existence/PEM oracle remains.
#[test]
fn deny_filesystem_closes_tls_listen_and_http_fetch_ca_cert_oracles() {
    let fix = TempTlsFixture::new();
    let ini_path = fix.dir.join("deny_fs.ini");
    std::fs::write(&ini_path, "[security]\ndeny_filesystem = true\n").expect("write ini");

    let existing_p12 = escape_matrix_str(&fix.p12_path);
    let existing_pem = escape_matrix_str(&fix.cert_pem_path);
    let missing_p12 = escape_matrix_str(&fix.dir.join("missing.p12"));
    let missing_pem = escape_matrix_str(&fix.dir.join("missing.pem"));

    let script = fix.dir.join("a9_oracle.matrix");
    std::fs::write(
        &script,
        format!(
            r#"
fn main() {{
    let cases = 0;
    try {{ let _ = tls_listen("{existing_p12}", "", "127.0.0.1:0"); }} catch e {{
        assert(string(e).contains("sandboxed: filesystem access denied"));
        cases = cases + 1;
    }}
    try {{ let _ = tls_listen("{missing_p12}", "", "127.0.0.1:0"); }} catch e {{
        assert(string(e).contains("sandboxed: filesystem access denied"));
        cases = cases + 1;
    }}
    let r_existing = http_fetch("GET", "https://127.0.0.1:1/", null, null, map("ca_cert", "{existing_pem}"));
    assert(is_err(r_existing));
    assert(string(r_existing).contains("sandboxed: filesystem access denied"));
    cases = cases + 1;

    let r_missing = http_fetch("GET", "https://127.0.0.1:1/", null, null, map("ca_cert", "{missing_pem}"));
    assert(is_err(r_missing));
    assert(string(r_missing).contains("sandboxed: filesystem access denied"));
    assert_eq(string(r_existing), string(r_missing));
    cases = cases + 1;
    assert(cases == 4);
    println("A9_OK");
    return 0;
}}
"#
        ),
    )
    .expect("write script");

    let bin = env!("CARGO_BIN_EXE_spid3r");
    for engine in ["tree", "vm"] {
        let out = std::process::Command::new(bin)
            .env("SPID3R_INI", &ini_path)
            .args(["run", "--engine", engine, script.to_str().unwrap()])
            .output()
            .expect("run spid3r A-9 test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "[{engine}] A-9 test failed: {stderr}\nstdout: {stdout}"
        );
        assert!(stdout.contains("A9_OK"), "[{engine}] stdout: {stdout}");
    }
}

#[test]
fn phase2_pg_sslrequest_tls_accept_upgrade_and_iobuf_frames() {
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);
    let missing_p12 = escape_matrix_str(&fix.dir.join("missing.p12"));

    let make_src = |port_file: &Path| {
        let pf = escape_matrix_str(port_file);
        format!(
            r#"
fn main() {{
    let l = tcp_listen("127.0.0.1:0").unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let parts = addr.split(":");
    let port = parts[len(parts) - 1];
    write_file_atomic("{pf}", port);

    // --- Connection 1: blocking SSLRequest -> 'S' -> tls_accept_upgrade -> IoBuf framing ---
    let conn = tcp_accept(l).unwrap();
    let ib = iobuf(64);
    assert_eq(tcp_read_into(conn, ib, 0, 8), ok(8));
    assert_eq(ib.read_u32_be(0), 8);
    assert_eq(ib.read_u32_be(4), 80877103);

    // Atomicity check: failed upgrade (missing cert) leaves plain handle intact
    let bad_cert = tls_accept_upgrade(conn, "{missing_p12}", "", null);
    assert(is_err(bad_cert));

    // client_ca / require_client_cert must fail closed on OS native-tls 0.2
    try {{
        let _ = tls_accept_upgrade(conn, "{p12}", "", map("require_client_cert", true));
        return 1;
    }} catch (e) {{
        assert(string(e).contains("not supported"));
    }}

    // Reply 'S' (0x53) via tcp_write_from and upgrade in-place
    let reply = iobuf(8);
    reply.set(0, 0x53);
    assert_eq(tcp_write_from(conn, reply, 0, 1), ok(1));
    assert_eq(tls_accept_upgrade(conn, "{p12}", "", map("min_protocol", "tls1.2")), ok(conn));

    // Exchange binary framed payload via IoBuf & ArenaSlice
    let rx = iobuf(128);
    let got = 0;
    while got < 8 {{
        let n = tcp_read_into(conn, rx, got, 8 - got).unwrap();
        assert(n > 0);
        got = got + n;
    }}
    assert_eq(rx.read_u32_be(0), 0xdeadbeef);
    assert_eq(rx.read_u32_be(4), 424242);

    let sl = rx.slice(16, 12);
    sl.write_u32_be(0, 0xcafebabe);
    sl.write_i64_le(4, -987654321);
    assert_eq(tcp_write_from(conn, sl), ok(12));
    tcp_close(conn);

    // --- Connection 2: non-blocking TLS handshake returns would_block before ClientHello ---
    let conn2 = tcp_accept(l).unwrap();
    let r2 = iobuf(8);
    assert_eq(tcp_read_into(conn2, r2, 0, 8), ok(8));
    assert_eq(r2.read_u32_be(4), 80877103);
    assert_eq(tcp_write_from(conn2, reply, 0, 1), ok(1));

    let hs = tls_accept_upgrade(conn2, "{p12}", "", map("nonblocking", true));
    assert(is_err(hs));
    assert_eq(hs.unwrap_err(), "would_block");

    // Signal client to send ClientHello via 2nd control connection
    let ctrl = tcp_accept(l).unwrap();
    let p = poller_open().unwrap();
    assert_eq(poller_add(p, conn2, "r"), ok(true));
    let done = false;
    let tries = 0;
    while (not done) && tries < 200 {{
        let _evs = poller_wait(p, 25).unwrap();
        let step = tls_accept_upgrade(conn2, "{p12}", "", map("nonblocking", true));
        if is_ok(step) {{
            done = true;
        }} else {{
            assert_eq(step.unwrap_err(), "would_block");
        }}
        tries = tries + 1;
    }}
    assert(done);
    assert_eq(poller_close(p), ok(true));

    let ping = iobuf(16);
    assert_eq(tcp_read_into(conn2, ping, 0, 4), ok(4));
    assert_eq(ping.to_bytes().utf8(), "PING");
    assert_eq(tcp_write_from(conn2, "PONG"), ok(4));

    tcp_close(ctrl);
    tcp_close(conn2);
    tcp_close(l);
    println("PHASE2_SSL_UPGRADE_OK");
    return 0;
}}
"#
        )
    };

    let client_fn = |port: u16| {
        // --- Connection 1 ---
        let mut s1 = TcpStream::connect(("127.0.0.1", port)).expect("connect c1");
        s1.set_nodelay(true).ok();
        s1.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
            .expect("send SSLRequest 1");
        let mut ack = [0u8; 1];
        s1.read_exact(&mut ack).expect("read 'S' 1");
        assert_eq!(ack[0], b'S');

        let mut tls1 = rust_tls_connector()
            .connect("localhost", s1)
            .expect("tls connect c1");
        let mut tx = [0u8; 8];
        tx[0..4].copy_from_slice(&0xdeadbeefu32.to_be_bytes());
        tx[4..8].copy_from_slice(&424242u32.to_be_bytes());
        tls1.write_all(&tx).expect("write frame c1");
        tls1.flush().expect("flush frame c1");

        let mut rx = [0u8; 12];
        tls1.read_exact(&mut rx).expect("read frame c1");
        assert_eq!(u32::from_be_bytes(rx[0..4].try_into().unwrap()), 0xcafebabe);
        assert_eq!(
            i64::from_le_bytes(rx[4..12].try_into().unwrap()),
            -987654321
        );
        drop(tls1);

        // --- Connection 2: pause before ClientHello to prove non-blocking would_block ---
        let mut s2 = TcpStream::connect(("127.0.0.1", port)).expect("connect c2");
        s2.set_nodelay(true).ok();
        s2.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
            .expect("send SSLRequest 2");
        let mut ack2 = [0u8; 1];
        s2.read_exact(&mut ack2).expect("read 'S' 2");
        assert_eq!(ack2[0], b'S');

        // Give server time to hit `would_block`, then open control connection so it starts polling.
        std::thread::sleep(Duration::from_millis(60));
        let ctrl = TcpStream::connect(("127.0.0.1", port)).expect("connect ctrl");
        std::thread::sleep(Duration::from_millis(20));
        let mut tls2 = rust_tls_connector()
            .connect("localhost", s2)
            .expect("tls connect c2");
        tls2.write_all(b"PING").expect("write PING");
        tls2.flush().expect("flush PING");
        let mut pong = [0u8; 4];
        tls2.read_exact(&mut pong).expect("read PONG");
        assert_eq!(&pong, b"PONG");
        drop(ctrl);
        drop(tls2);
    };

    run_both_with_client("phase2_pg_sslrequest", make_src, client_fn);

    // Also run the native AOT leg via `spid3r build`.
    let aot_fix = TempTlsFixture::new();
    let aot_port_file = aot_fix.dir.join("port_aot.txt");
    let aot_src = make_src(&aot_port_file);
    let aot_script = aot_fix.dir.join("phase2_ssl_aot.matrix");
    std::fs::write(&aot_script, &aot_src).expect("write aot script");
    let aot_exe = aot_fix.dir.join(if cfg!(windows) {
        "phase2_ssl_aot.exe"
    } else {
        "phase2_ssl_aot"
    });
    let bin = env!("CARGO_BIN_EXE_spid3r");
    let build = std::process::Command::new(bin)
        .args([
            "build",
            aot_script.to_str().unwrap(),
            "-o",
            aot_exe.to_str().unwrap(),
        ])
        .current_dir(&aot_fix.dir)
        .output()
        .expect("build aot");
    assert!(
        build.status.success(),
        "[aot build] stderr: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let pf_client = aot_port_file.clone();
    let client_handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        let port: u16 = loop {
            if let Ok(text) = std::fs::read_to_string(&pf_client) {
                if let Ok(p) = text.trim().parse::<u16>() {
                    break p;
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for aot port");
            std::thread::sleep(Duration::from_millis(10));
        };
        client_fn(port);
    });
    let run = std::process::Command::new(&aot_exe)
        .current_dir(&aot_fix.dir)
        .output()
        .expect("run aot");
    client_handle.join().expect("aot client panicked");
    assert!(
        run.status.success(),
        "[aot run] stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("PHASE2_SSL_UPGRADE_OK"),
        "[aot] stdout: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn phase2_poller_1024_sockets_o_ready_and_zero_leak() {
    let src = r#"
fn main() {
    let l = tcp_listen("127.0.0.1:0").unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let p = poller_open().unwrap();

    // Empty poller wait returns [] cleanly (no WSAEINVAL on Windows).
    assert_eq(len(poller_wait(p, 5).unwrap()), 0);

    // 512 client + 512 server = 1,024 live loopback sockets in one poller.
    let pairs = 512;
    let clients = [];
    let servers = [];
    let i = 0;
    while i < pairs {
        let c = tcp_connect(addr).unwrap();
        let s = tcp_accept(l).unwrap();
        assert_eq(poller_add(p, c, "r"), ok(true));
        assert_eq(poller_add(p, s, "r"), ok(true));
        clients.push(c);
        servers.push(s);
        i = i + 1;
    }

    // All 1,024 sockets are idle -> 0 ready events.
    assert_eq(len(poller_wait(p, 10).unwrap()), 0);

    // Wake exactly 3 server sockets.
    let targets = [0, 255, 511];
    let target_ids = [servers[0], servers[255], servers[511]];
    assert_eq(tcp_write_from(clients[0], "A"), ok(1));
    assert_eq(tcp_write_from(clients[255], "B"), ok(1));
    assert_eq(tcp_write_from(clients[511], "C"), ok(1));

    let seen = map();
    let ib = iobuf(16);
    let rounds = 0;
    while len(seen) < 3 && rounds < 200 {
        let evs = poller_wait(p, 50, 16).unwrap();
        assert(len(evs) <= 3);
        let j = 0;
        while j < len(evs) {
            let ev = evs[j];
            assert(ev["readable"]);
            let sid = ev["id"];
            assert(sid == target_ids[0] || sid == target_ids[1] || sid == target_ids[2]);
            let n = tcp_read_into(sid, ib, 0, 1).unwrap();
            assert_eq(n, 1);
            seen[sid] = ib.get(0);
            j = j + 1;
        }
        rounds = rounds + 1;
    }
    assert_eq(len(seen), 3);
    assert_eq(seen[servers[0]], 65);
    assert_eq(seen[servers[255]], 66);
    assert_eq(seen[servers[511]], 67);

    // poller_mod("rw") reports writability immediately on an idle connected socket.
    assert_eq(poller_mod(p, servers[10], "rw"), ok(true));
    let w_evs = poller_wait(p, 200, 16).unwrap();
    let found_w = false;
    let k = 0;
    while k < len(w_evs) {
        if w_evs[k]["id"] == servers[10] && w_evs[k]["writable"] {
            found_w = true;
        }
        k = k + 1;
    }
    assert(found_w);
    assert_eq(poller_del(p, servers[10]), ok(true));

    // Double add / delete-missing return clean errors.
    assert(is_err(poller_add(p, servers[0], "r")));
    assert(is_err(poller_del(p, servers[10])));

    // Close all 1,024 sockets, listener, and poller (double close fails cleanly).
    let m = 0;
    while m < pairs {
        tcp_close(clients[m]);
        tcp_close(servers[m]);
        m = m + 1;
    }
    tcp_close(l);
    assert_eq(poller_close(p), ok(true));
    assert(is_err(poller_close(p)));
    return 0;
}
"#;
    run_both("phase2_poller_1024", src);
}

#[test]
fn phase2_sandbox_and_basedir_deny_new_net_natives() {
    let fix = TempTlsFixture::new();
    let allowed = fix.dir.join("allowed");
    let outside = fix.dir.join("outside");
    std::fs::create_dir_all(&allowed).expect("mkdir allowed");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let outside_p12 = outside.join("secret.p12");
    std::fs::copy(&fix.p12_path, &outside_p12).expect("copy p12");

    let p12_str = escape_matrix_str(&outside_p12);
    let sandbox_src = format!(
        r#"fn main() {{
    let b = bytes(4);
    try {{ let _ = tls_accept_upgrade(1, "{p12_str}", "", null); return 1; }} catch (e) {{ println("denied_tls_accept_upgrade"); }}
    try {{ let _ = tcp_read_into(1, b); return 2; }} catch (e) {{ println("denied_tcp_read_into"); }}
    try {{ let _ = tcp_write_from(1, b); return 3; }} catch (e) {{ println("denied_tcp_write_from"); }}
    try {{ let _ = poller_open(); return 4; }} catch (e) {{ println("denied_poller_open"); }}
    try {{ let _ = poller_add(1, 1, "r"); return 5; }} catch (e) {{ println("denied_poller_add"); }}
    try {{ let _ = poller_mod(1, 1, "rw"); return 6; }} catch (e) {{ println("denied_poller_mod"); }}
    try {{ let _ = poller_del(1, 1); return 7; }} catch (e) {{ println("denied_poller_del"); }}
    try {{ let _ = poller_wait(1, 0); return 8; }} catch (e) {{ println("denied_poller_wait"); }}
    try {{ let _ = poller_close(1); return 9; }} catch (e) {{ println("denied_poller_close"); }}
    return 0;
}}
"#
    );
    let expected = "\
denied_tls_accept_upgrade
denied_tcp_read_into
denied_tcp_write_from
denied_poller_open
denied_poller_add
denied_poller_mod
denied_poller_del
denied_poller_wait
denied_poller_close
";

    let engine = spid3r_lang::embed::Engine::new().deny(spid3r_lang::embed::Capability::Network);
    let embed_res = engine
        .run("phase2_embed_sandbox", &sandbox_src)
        .expect("embed sandbox run");
    assert_eq!(embed_res.exit_code, 0);
    assert_eq!(embed_res.output, expected);

    let bin = env!("CARGO_BIN_EXE_spid3r");
    let sb_script = fix.dir.join("p2_sb.matrix");
    std::fs::write(&sb_script, &sandbox_src).expect("write sb script");
    let sb_out = std::process::Command::new(bin)
        .args(["run", "--sandbox", sb_script.to_str().unwrap()])
        .output()
        .expect("run cli sandbox");
    assert!(
        sb_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sb_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&sb_out.stdout).replace("\r\n", "\n"),
        expected
    );

    // security.basedir must refuse tls_accept_upgrade when cert_path is outside basedir.
    let ini_path = fix.dir.join("spid3r.ini");
    std::fs::write(
        &ini_path,
        format!("[security]\nbasedir = {}\n", escape_matrix_str(&allowed)),
    )
    .expect("write ini");
    let bd_src = format!(
        r#"fn main() {{
    try {{
        let _ = tls_accept_upgrade(1, "{p12_str}", "", null);
        return 1;
    }} catch (e) {{
        assert(string(e).contains("outside basedir"));
        println("basedir_denied");
    }}
    return 0;
}}
"#
    );
    let bd_script = allowed.join("p2_bd.matrix");
    std::fs::write(&bd_script, bd_src).expect("write bd script");
    let bd_out = std::process::Command::new(bin)
        .env("SPID3R_INI", &ini_path)
        .args(["run", bd_script.to_str().unwrap()])
        .current_dir(&allowed)
        .output()
        .expect("run cli basedir");
    assert!(
        bd_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bd_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&bd_out.stdout).trim(),
        "basedir_denied"
    );
}
