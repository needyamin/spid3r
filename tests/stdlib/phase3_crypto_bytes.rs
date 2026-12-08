//! Integration tests for Phase 3 crypto & binary secret-hygiene:
//! - `sha384(data)` (FIPS 180-4 vectors, string + bytes)
//! - `hmac_sha512(key, msg)` (RFC 4231 test cases, including >128-byte keys)
//! - `hkdf_sha256(ikm, salt, info, len)` (RFC 5869 test vectors + invalid lengths)
//! - 14 `bytes` binary protocol & secret-hygiene methods:
//!   `read_u16_be/le`, `read_u32_be/le`, `read_i64_be/le`,
//!   `write_u16_be/le`, `write_u32_be/le`, `write_i64_be/le`,
//!   `extend(other)`, and `zeroize()`
//! - Verified identically across Tree, VM, and AOT.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_p3_cb_{}_{}", tag, std::process::id()));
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
fn nist_hashes_kdf_and_bytes_binary_hygiene_three_engines() {
    let dir = scratch_dir("all");
    let src = r#"fn main() {
    // 1. FIPS 180-4 SHA-384
    assert_eq(
        sha384(""),
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b"
    );
    assert_eq(
        sha384("abc"),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
    );
    assert_eq(sha384(bytes([97, 98, 99])), sha384("abc"));

    // 2. RFC 4231 HMAC-SHA512 (including > 128-byte key hash reduction)
    assert_eq(
        hmac_sha512("Jefe", "what do ya want for nothing?"),
        "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
    );
    let long_key = bytes();
    let i = 0;
    while i < 131 {
        long_key.push(0xaa);
        i += 1;
    }
    assert_eq(
        hmac_sha512(long_key, "Test Using Larger Than Block-Size Key - Hash Key First"),
        "80b24263c7c1a3ebb71493c1dd7be8b49b46d1f41b4aeec1121b013783f8f3526b56d037e05f2598bd0fd2215d6a1e5295e64f73f63f0aec8b915a985d786598"
    );

    // 3. RFC 5869 HKDF-SHA256 Test Case 1 & 3
    let ikm1 = bytes();
    let k = 0;
    while k < 22 {
        ikm1.push(0x0b);
        k += 1;
    }
    let salt1 = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    let info1 = bytes([0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9]);
    let okm1 = hkdf_sha256(ikm1, salt1, info1, 42).unwrap();
    assert_eq(
        okm1.to_hex(),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
    );
    let okm3 = hkdf_sha256(ikm1, null, null, 42).unwrap();
    assert_eq(
        okm3.to_hex(),
        "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8"
    );
    assert(is_err(hkdf_sha256(ikm1, null, null, 0)));
    assert(is_err(hkdf_sha256(ikm1, null, null, 8161)));

    // 4. bytes endian read/write + extend + zeroize
    let buf = bytes();
    buf.write_u16_be(0x1234);
    buf.write_u16_le(0x1234);
    buf.write_u32_be(0x89abcdef);
    buf.write_u32_le(0x10203040);
    buf.write_i64_be(-1234567890123);
    buf.write_i64_le(9876543210123);
    assert_eq(len(buf), 2 + 2 + 4 + 4 + 8 + 8);

    assert_eq(buf.read_u16_be(0), 0x1234);
    assert_eq(buf.read_u16_le(2), 0x1234);
    assert_eq(buf[0], 0x12);
    assert_eq(buf[2], 0x34);
    assert_eq(buf.read_u32_be(4), 0x89abcdef);
    assert_eq(buf.read_u32_le(8), 0x10203040);
    assert_eq(buf.read_i64_be(12), -1234567890123);
    assert_eq(buf.read_i64_le(20), 9876543210123);

    // Overwrite in-place at offset
    buf.write_u16_be(0, 0xabcd);
    assert_eq(buf.read_u16_be(0), 0xabcd);
    buf.write_u32_le(8, 0x01020304);
    assert_eq(buf.read_u32_le(8), 0x01020304);
    buf.write_i64_be(12, 42);
    assert_eq(buf.read_i64_be(12), 42);

    // Bounds & range error checks
    try { let _ = buf.read_u16_be(len(buf) - 1); return 1; } catch (e) {}
    try { buf.write_u16_be(-1); return 2; } catch (e) {}
    try { buf.write_u32_le(4294967296); return 3; } catch (e) {}

    // extend (other bytes, self-aliasing extend, and UTF-8 string)
    let ext = bytes([0xde, 0xad]);
    buf.extend(ext);
    buf.extend("OK");
    let before_self = len(ext);
    ext.extend(ext);
    assert_eq(len(ext), before_self * 2);
    assert_eq(ext.to_hex(), "deaddead");
    assert_eq(buf[len(buf) - 2], 79);
    assert_eq(buf[len(buf) - 1], 75);

    // zeroize() wipes contents in place preserving length
    let n_before = len(okm1);
    okm1.zeroize();
    assert_eq(len(okm1), n_before);
    let idx = 0;
    while idx < n_before {
        assert_eq(okm1[idx], 0);
        idx += 1;
    }

    println("PHASE3_CRYPTO_BYTES_OK");
    return 0;
}
"#;
    run_three_engines(&dir, "p3_cb", src, "PHASE3_CRYPTO_BYTES_OK");
    let _ = std::fs::remove_dir_all(&dir);
}
