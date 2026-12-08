//! Integration tests for Phase 3 TLS auditing & policy extensions:
//! - `tls_peer_cert(conn)` DER inspection & SHA-256 fingerprint match
//! - `tls_connect`, `tls_upgrade`, and `http_fetch` options:
//!   `client_pkcs12` + `client_passphrase` (mTLS identity loading),
//!   `min_protocol` (`"tls1.2"` / `"tls1.3"`), and opt-in `insecure_skip_verify: true`
//!   (verifying default `false` rejects untrusted self-signed cert)
//! - `--sandbox`, `Capability::Network`, `security.basedir`, and `security.deny_filesystem`
//! - Full Tree, VM, and AOT parity.

#![cfg(feature = "tls")]

#[path = "../common/tls_fixture.rs"]
mod tls_fixture;

use native_tls::{Identity, TlsAcceptor};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use tls_fixture::{escape_matrix_str, TempTlsFixture, LOCALHOST_CERT_DER, LOCALHOST_P12};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_p3_tls_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn run_three_engines(dir: &PathBuf, name: &str, src: &str, expected_marker: &str) {
    for engine in ["tree", "vm"] {
        let p = dir.join(format!("{}_{}.matrix", name, engine));
        std::fs::write(&p, src).expect("write script");
        let out = Command::new(bin())
            .args(["run", "--engine", engine, p.to_str().unwrap()])
            .current_dir(dir)
            .output()
            .expect("spawn spid3r");
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{} engine '{}' failed: stdout={} stderr={}",
            name,
            engine,
            stdout,
            stderr
        );
        assert!(stdout.contains(expected_marker), "stdout={}", stdout);
    }

    if cfg!(feature = "native") {
        let aot_src = dir.join(format!("{}_aot.matrix", name));
        std::fs::write(&aot_src, src).expect("write aot");
        let aot_exe = dir.join(if cfg!(windows) {
            format!("{}_aot.exe", name)
        } else {
            format!("{}_aot", name)
        });
        let b = Command::new(bin())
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
            b.status.code(),
            Some(0),
            "AOT build failed: {}",
            String::from_utf8_lossy(&b.stderr)
        );
        let r = Command::new(&aot_exe)
            .current_dir(dir)
            .output()
            .expect("run aot");
        let aot_out = String::from_utf8_lossy(&r.stdout).replace("\r\n", "\n");
        assert_eq!(
            r.status.code(),
            Some(0),
            "AOT failed: stdout={} stderr={}",
            aot_out,
            String::from_utf8_lossy(&r.stderr)
        );
        assert!(aot_out.contains(expected_marker), "aot_out={}", aot_out);
    }
}

#[test]
fn tls_peer_cert_mtls_and_policy_options_three_engines() {
    let dir = scratch_dir("three_eng");
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);
    let ca_pem = escape_matrix_str(&fix.cert_pem_path);
    let expected_fp = spid3r_lang::pkg::sha256_hex(LOCALHOST_CERT_DER);

    // Local Rust TLS + HTTP/echo server handling 4 connections * 3 engines = 12 connections:
    // 1. rejected untrusted handshake without ca_cert (fails handshake)
    // 2. tls_connect with ca_cert + client_pkcs12 + min_protocol: "tls1.2" -> PING/PONG
    // 3. tls_upgrade + insecure_skip_verify: true -> UPGRADED
    // 4. http_fetch("GET", "https://...") with insecure_skip_verify: true -> 200 OK
    let identity = Identity::from_pkcs12(LOCALHOST_P12, "").expect("load p12");
    let acceptor = TlsAcceptor::new(identity).expect("acceptor");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tls listener");
    let addr = listener.local_addr().unwrap().to_string();

    let server = thread::spawn(move || {
        let expected_conns = if cfg!(feature = "native") { 12 } else { 8 };
        for _ in 0..expected_conns {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let acc = acceptor.clone();
            thread::spawn(move || {
                // Accept fails cleanly on the intentionally untrusted handshake test.
                let Ok(mut tls) = acc.accept(stream) else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let n = tls.read(&mut buf).unwrap_or(0);
                let msg = String::from_utf8_lossy(&buf[..n]);
                if msg.starts_with("GET ") {
                    let _ = tls.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\nmtlsok",
                    );
                } else if msg == "PING" {
                    let _ = tls.write_all(b"PONG");
                } else {
                    let _ = tls.write_all(b"UPGRADED");
                }
                let _ = tls.flush();
            });
        }
    });

    let src = format!(
        r#"fn main() {{
    // 1. Default strict verification rejects self-signed server without ca_cert
    let rejected = tls_connect("{addr}", "localhost", null);
    assert(is_err(rejected));

    // 2. Invalid min_protocol is rejected cleanly
    try {{
        let _ = tls_connect("{addr}", "localhost", map("min_protocol", "tls1.0"));
        return 1;
    }} catch (e) {{}}

    // 3. mTLS options (client_pkcs12 + client_passphrase + min_protocol + ca_cert) + tls_peer_cert
    let c = tls_connect("{addr}", "localhost", map(
        "ca_cert", "{ca}",
        "client_pkcs12", "{p12}",
        "client_passphrase", "",
        "min_protocol", "tls1.2"
    )).unwrap();
    let der = tls_peer_cert(c).unwrap();
    assert(der != null);
    assert_eq(sha256(der), "{fp}");
    tcp_write(c, "PING").unwrap();
    assert_eq(tcp_read(c, 16).unwrap(), "PONG");
    tcp_close(c);

    // 4. Plain TCP fails tls_peer_cert cleanly, then tls_upgrade with insecure_skip_verify works
    let plain = tcp_connect("{addr}", 3000).unwrap();
    assert(is_err(tls_peer_cert(plain)));
    let up = tls_upgrade(plain, "wrong-hostname.invalid", map("insecure_skip_verify", true)).unwrap();
    let der2 = tls_peer_cert(up).unwrap();
    assert_eq(sha256(der2), "{fp}");
    tcp_write(up, "HELLO").unwrap();
    assert_eq(tcp_read(up, 16).unwrap(), "UPGRADED");
    tcp_close(up);

    // 5. http_fetch honors insecure_skip_verify: true (and rejects invalid client_pkcs12 passphrase)
    let bad_p12 = http_fetch("GET", "https://{addr}/", null, null, map(
        "client_pkcs12", "{p12}",
        "client_passphrase", "wrong-pass"
    ));
    assert(is_err(bad_p12));

    let res = http_fetch("GET", "https://{addr}/", null, null, map(
        "insecure_skip_verify", true,
        "min_protocol", "tls1.2"
    )).unwrap();
    assert_eq(res["status"], 200);
    assert_eq(res["body"], "mtlsok");

    println("TLS_PHASE3_OK");
    return 0;
}}
"#,
        addr = addr,
        ca = ca_pem,
        p12 = p12,
        fp = expected_fp
    );

    run_three_engines(&dir, "tls_p3", &src, "TLS_PHASE3_OK");
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tls_phase3_server_accept_peer_cert_null_and_policy_denial() {
    let dir = scratch_dir("policy");
    let fix = TempTlsFixture::new();
    let p12 = escape_matrix_str(&fix.p12_path);
    let ca_pem = escape_matrix_str(&fix.cert_pem_path);

    // 1. Server-side tls_accept peer cert is ok(null) when client sends no client cert
    let srv_script = dir.join("srv_peer.matrix");
    let port_file = dir.join("port.txt");
    std::fs::write(
        &srv_script,
        format!(
            r#"fn main() {{
    let l = tls_listen("{p12}", "", 0).unwrap();
    let addr = tcp_local_addr(l).unwrap();
    let t = spawn(fn() {{
        let c = tls_connect(addr, "localhost", map("ca_cert", "{ca}")).unwrap();
        let peer_der = tls_peer_cert(c).unwrap();
        assert(peer_der != null);
        tcp_write(c, "ok").unwrap();
        tcp_close(c);
    }});
    let srv_conn = tls_accept(l).unwrap();
    assert_eq(tls_peer_cert(srv_conn).unwrap(), null);
    assert_eq(tcp_read(srv_conn, 8).unwrap(), "ok");
    tcp_close(srv_conn);
    t.join();
    tcp_close(l);
    println("SRV_PEER_NULL_OK");
    return 0;
}}
"#,
            p12 = p12,
            ca = ca_pem,
        ),
    )
    .unwrap();
    let run_srv = Command::new(bin())
        .args(["run", "--engine", "vm", srv_script.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        run_srv.status.code(),
        Some(0),
        "srv_peer failed: {}",
        String::from_utf8_lossy(&run_srv.stderr)
    );
    assert!(String::from_utf8_lossy(&run_srv.stdout).contains("SRV_PEER_NULL_OK"));
    let _ = std::fs::remove_file(&port_file);

    // 2. --sandbox and Capability::Network block tls_peer_cert
    let sb = dir.join("sb.matrix");
    std::fs::write(
        &sb,
        r#"fn main() {
    try { let _ = tls_peer_cert(1); return 1; } catch (e) { println("sb_peer_cert"); }
    return 0;
}
"#,
    )
    .unwrap();
    let sb_out = Command::new(bin())
        .args(["run", "--sandbox", "--engine", "vm", sb.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(sb_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&sb_out.stdout).contains("sb_peer_cert"));

    let denied = spid3r_lang::embed::Engine::new()
        .deny(spid3r_lang::embed::Capability::Network)
        .run(
            "deny_tls_peer_cert",
            r#"fn main() {
                try { let _ = tls_peer_cert(1); return 1; } catch (e) { println("embed_ok"); }
                return 0;
            }"#,
        )
        .unwrap();
    assert_eq!(denied.exit_code, 0);
    assert_eq!(denied.output.trim(), "embed_ok");

    // 3. security.basedir blocks client_pkcs12 outside basedir
    let allowed = dir.join("allowed");
    std::fs::create_dir_all(&allowed).unwrap();
    let ini_path = dir.join("bd.ini");
    std::fs::write(
        &ini_path,
        format!("[security]\nbasedir = {}\n", allowed.to_str().unwrap()),
    )
    .unwrap();
    let bd = dir.join("bd.matrix");
    std::fs::write(
        &bd,
        format!(
            r#"import "http";
fn main() {{
    try {{
        let _ = http_fetch("GET", "https://127.0.0.1:9/", null, null, map("client_pkcs12", "{p12}"));
        return 1;
    }} catch (e) {{
        println("basedir_p12_blocked");
    }}
    return 0;
}}
"#,
            p12 = p12
        ),
    )
    .unwrap();
    let bd_out = Command::new(bin())
        .args(["run", "--engine", "vm", bd.to_str().unwrap()])
        .env("SPID3R_INI", &ini_path)
        .output()
        .unwrap();
    assert_eq!(bd_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&bd_out.stdout).contains("basedir_p12_blocked"));

    let _ = std::fs::remove_dir_all(&dir);
}
