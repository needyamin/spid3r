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

#[test]
fn phase0_iobuf_arenaslice_bytes_endian_bulk_and_zero_copy_digests_three_engines() {
    let dir = scratch_dir("p0_zcb");
    let src = r#"fn main() {
    // 1. Bytes extended endian (i32, u64, f64), copy_from, fill, memcmp
    let b = bytes();
    b.write_i32_be(-42);
    b.write_i32_le(-123456);
    b.write_u64_be(987654321012345);
    b.write_u64_le(-1);
    b.write_f64_be(-3.141592653589793);
    b.write_f64_le(2.718281828459045);
    assert_eq(b.read_i32_be(0), -42);
    assert_eq(b.read_i32_le(4), -123456);
    assert_eq(b.read_u64_be(8), 987654321012345);
    assert_eq(b.read_u64_le(16), -1);
    assert_eq(b.read_f64_be(24), -3.141592653589793);
    assert_eq(b.read_f64_le(32), 2.718281828459045);

    // -0.0 IEEE-754 sign bit preserved
    b.write_f64_be(24, -0.0);
    assert_eq(float_bits(b.read_f64_be(24)), float_bits(-0.0));

    // Overlapping self copy_from on bytes
    let ov = bytes([1, 2, 3, 4, 5, 6]);
    assert_eq(ov.copy_from(ov, 0, 2, 4), 4);
    assert_eq(ov.to_hex(), "010201020304");
    ov.fill(0x55, 1, 3);
    assert_eq(ov.to_hex(), "015555550304");
    assert_eq(ov.memcmp(1, bytes([0x55, 0x55, 0x55]), 0, 3), 0);
    assert_eq(ov.memcmp(0, bytes([0x55]), 0, 1), -1);
    assert_eq(ov.memcmp(5, bytes([0x01]), 0, 1), 1);

    // 2. IoBuf binary endian + bulk ops
    let ib = iobuf(256);
    ib.write_u16_be(0x1234);
    ib.write_u16_le(0x5678);
    ib.write_u32_be(0x89abcdef);
    ib.write_u32_le(0x10203040);
    ib.write_i32_be(-77);
    ib.write_i32_le(-99999);
    ib.write_i64_be(-1234567890123);
    ib.write_i64_le(1234567890123);
    ib.write_u64_be(-2);
    ib.write_u64_le(424242);
    ib.write_f64_be(1.5);
    ib.write_f64_le(-2.25);
    assert_eq(ib.len(), 2 + 2 + 4 + 4 + 4 + 4 + 8 + 8 + 8 + 8 + 8 + 8);
    assert_eq(ib.read_u16_be(0), 0x1234);
    assert_eq(ib.read_u16_le(2), 0x5678);
    assert_eq(ib.read_u32_be(4), 0x89abcdef);
    assert_eq(ib.read_u32_le(8), 0x10203040);
    assert_eq(ib.read_i32_be(12), -77);
    assert_eq(ib.read_i32_le(16), -99999);
    assert_eq(ib.read_i64_be(20), -1234567890123);
    assert_eq(ib.read_i64_le(28), 1234567890123);
    assert_eq(ib.read_u64_be(36), -2);
    assert_eq(ib.read_u64_le(44), 424242);
    assert_eq(ib.read_f64_be(52), 1.5);
    assert_eq(ib.read_f64_le(60), -2.25);

    // 3. ArenaSlice binary endian + bulk ops + zero-copy cross-slice copy_from / memcmp
    let sl = ib.slice(80, 32);
    sl.write_i32_le(0, -12345);
    sl.write_f64_be(4, 3.5);
    sl.write_u64_le(12, 999999999999);
    assert_eq(sl.read_i32_le(0), -12345);
    assert_eq(sl.read_f64_be(4), 3.5);
    assert_eq(sl.read_u64_le(12), 999999999999);

    let sl2 = ib.slice(120, 32);
    assert_eq(sl2.copy_from(sl, 0, 0, 20), 20);
    assert_eq(sl2.memcmp(0, sl, 0, 20), 0);

    // Extend bytes directly from IoBuf & ArenaSlice
    let bx = bytes();
    bx.extend(sl2.to_bytes());
    assert_eq(len(bx), 32);
    let bx2 = bytes();
    bx2.extend(sl2);
    assert_eq(bx2.memcmp(0, bx, 0, 32), 0);

    // 4. Zero-copy crc32, crc32c, adler32, deflate/inflate on IoBuf & ArenaSlice with (off, len)
    let pbuf = iobuf(128);
    pbuf.write_str("XXX123456789YYY");
    assert_eq(crc32("123456789"), 0xcbf43926);
    assert_eq(crc32(pbuf, 3, 9), 0xcbf43926);
    assert_eq(crc32c("123456789"), 0xe3069283);
    assert_eq(crc32c(pbuf, 3, 9), 0xe3069283);
    let psl = pbuf.slice(3, 9);
    assert_eq(crc32c(psl), 0xe3069283);
    assert_eq(crc32(psl), 0xcbf43926);
    assert_eq(adler32(pbuf, 3, 9), adler32("123456789"));

    let packed = deflate(pbuf, 3, 9);
    let unpacked = inflate(packed).unwrap();
    assert_eq(unpacked.utf8(), "123456789");

    // 5. Zero-copy digests + raw-binary sha256_bytes, hmac_sha256_bytes, hkdf_sha256_bytes
    let h_hex = sha256("123456789");
    assert_eq(sha256(pbuf, 3, 9), h_hex);
    assert_eq(sha256(psl), h_hex);
    let h_raw = sha256_bytes(pbuf, 3, 9);
    assert_eq(len(h_raw), 32);
    assert_eq(h_raw.to_hex(), h_hex);

    assert_eq(sha512(psl), sha512("123456789"));

    let key_buf = iobuf(64);
    key_buf.write_str("Jefe");
    let msg_buf = iobuf(64);
    msg_buf.write_str("..what do ya want for nothing?..");
    let hm_hex = hmac_sha256(key_buf, msg_buf, 2, 28);
    assert_eq(hm_hex, hmac_sha256("Jefe", "what do ya want for nothing?"));
    let hm_raw = hmac_sha256_bytes(key_buf, msg_buf, 2, 28);
    assert_eq(len(hm_raw), 32);
    assert_eq(hm_raw.to_hex(), hm_hex);

    // Same-backing-buffer aliasing in hmac_sha256_bytes must not deadlock
    let alias = iobuf(64);
    alias.write_str("keymsg");
    let _alias_hm = hmac_sha256_bytes(alias, alias, 3, 3);
    assert_eq(len(_alias_hm), 32);

    // hkdf_sha256_bytes RFC 5869 vector 1 & 3 using IoBuf/ArenaSlice
    let ikm = iobuf(32);
    ikm.fill(0x0b, 0, 22);
    let salt = bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    let info = bytes([0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9]);
    let okm = hkdf_sha256_bytes(ikm, salt, info, 42);
    assert_eq(
        okm.to_hex(),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
    );
    let okm3 = hkdf_sha256_bytes(ikm.slice(0, 22), null, null, 42);
    assert_eq(
        okm3.to_hex(),
        "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8"
    );

    // 6. Bounds & negative offset error handling (catchable)
    try { let _ = ib.read_u32_be(-1); return 1; } catch (e) {}
    try { let _ = ib.read_i64_le(ib.len()); return 2; } catch (e) {}
    try { let _ = sl.read_u16_be(31); return 3; } catch (e) {}
    try { let _ = crc32c(pbuf, 100, 10); return 4; } catch (e) {}
    try { let _ = hkdf_sha256_bytes(ikm, null, null, 0); return 5; } catch (e) {}

    // 7. zeroize wipes ArenaSlice and IoBuf
    sl.zeroize();
    let j = 0;
    while j < 20 {
        assert_eq(sl.get(j), 0);
        j += 1;
    }
    pbuf.zeroize();
    assert_eq(pbuf.len(), 0);
    assert_eq(pbuf.cursor(), 0);

    // 8. Multi-threaded FastMutex upgrade safety on IoBuf
    let shared = iobuf(64);
    shared.write_i64_le(0, 0);
    let t1 = spawn(fn() {
        shared.write_i64_le(8, 111);
        return shared.read_i64_le(8);
    });
    let t2 = spawn(fn() {
        shared.write_i64_le(16, 222);
        return shared.read_i64_le(16);
    });
    assert_eq(t1.join(), 111);
    assert_eq(t2.join(), 222);
    assert_eq(shared.read_i64_le(8), 111);
    assert_eq(shared.read_i64_le(16), 222);

    println("PHASE0_ZCB_OK");
    return 0;
}
"#;
    run_three_engines(&dir, "p0_zcb", src, "PHASE0_ZCB_OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn phase4_constant_time_eq_and_aead_aes256_gcm_three_engines() {
    let dir = scratch_dir("p4_aead");
    let ct_src = r#"fn main() {
    // Binary-safe zero-copy constant_time_eq & secure_compare across Str, Bytes, IoBuf, ArenaSlice
    let b1 = bytes([0x00, 0x01, 0xff, 0x42]);
    let b2 = bytes([0x00, 0x01, 0xff, 0x42]);
    let b3 = bytes([0x00, 0x01, 0xfe, 0x42]);
    let b_short = bytes([0x00, 0x01, 0xff]);
    let ib = iobuf(16);
    ib.copy_from(b1, 0, 4, 4);
    let sl = ib.slice(4, 4);

    assert(constant_time_eq(b1, b2));
    assert(not constant_time_eq(b1, b3));
    assert(not constant_time_eq(b1, b_short));
    assert(constant_time_eq(b1, sl));
    assert(secure_compare(sl, b2));
    assert(not secure_compare(sl, b3));
    assert(constant_time_eq("token-abc", "token-abc"));
    assert(not constant_time_eq("token-abc", "token-abd"));

    println("PHASE4_CTEQ_OK");
    return 0;
}
"#;
    run_three_engines(&dir, "p4_cteq", ct_src, "PHASE4_CTEQ_OK");

    #[cfg(feature = "tls")]
    {
        let aead_src = r#"fn main() {
    // NIST SP 800-38D Test Case 13 (empty PT, empty AAD)
    let k0 = hex_decode("0000000000000000000000000000000000000000000000000000000000000000");
    let n0 = hex_decode("000000000000000000000000");
    let ct13 = aead_aes256_gcm_seal(k0, n0, null, bytes()).unwrap();
    assert_eq(hex_encode(ct13), "530f8afbc74536b9a963b4f1c4cb738b");
    let pt13 = aead_aes256_gcm_open(k0, n0, null, ct13).unwrap();
    assert_eq(len(pt13), 0);

    // NIST SP 800-38D Test Case 16 (60B PT, 20B AAD)
    let k16 = hex_decode("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
    let n16 = hex_decode("cafebabefacedbaddecaf888");
    let aad16 = hex_decode("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    let pt16 = hex_decode("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
    let expect16 = "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f66276fc6ece0f4e1768cddf8853bb2d551b";

    // Seal via Bytes
    let ct16 = aead_aes256_gcm_seal(k16, n16, aad16, pt16).unwrap();
    assert_eq(hex_encode(ct16), expect16);

    // Seal & Open via IoBuf out_buf
    let seal_out = iobuf(128);
    let sn = aead_aes256_gcm_seal(k16, n16, aad16, pt16, seal_out).unwrap();
    assert_eq(sn, 76);
    assert_eq(hex_encode(seal_out.to_bytes()), expect16);

    let open_out = iobuf(128);
    let on = aead_aes256_gcm_open(k16, n16, aad16, seal_out, open_out).unwrap();
    assert_eq(on, 60);
    assert(constant_time_eq(open_out, pt16));

    // Tamper checks must fail closed AND leave sentinel out_buf untouched (zero partial plaintext leak)
    let sentinel = iobuf(64);
    sentinel.fill(0xa5, 0, 60);

    let bad_ct = bytes();
    bad_ct.extend(ct16);
    bad_ct[0] = bad_ct[0] ^ 1;
    assert(is_err(aead_aes256_gcm_open(k16, n16, aad16, bad_ct, sentinel)));

    let bad_tag = bytes();
    bad_tag.extend(ct16);
    bad_tag[len(bad_tag) - 1] = bad_tag[len(bad_tag) - 1] ^ 1;
    assert(is_err(aead_aes256_gcm_open(k16, n16, aad16, bad_tag, sentinel)));

    let bad_aad = bytes();
    bad_aad.extend(aad16);
    bad_aad[0] = bad_aad[0] ^ 1;
    assert(is_err(aead_aes256_gcm_open(k16, n16, bad_aad, ct16, sentinel)));

    let bad_nonce = bytes();
    bad_nonce.extend(n16);
    bad_nonce[0] = bad_nonce[0] ^ 1;
    assert(is_err(aead_aes256_gcm_open(k16, bad_nonce, aad16, ct16, sentinel)));

    let i = 0;
    while i < 60 {
        assert_eq(sentinel.get(i), 0xa5);
        i = i + 1;
    }

    // Strict length validation
    assert(is_err(aead_aes256_gcm_seal(bytes(16), n16, null, pt16)));
    assert(is_err(aead_aes256_gcm_seal(k16, bytes(8), null, pt16)));
    assert(is_err(aead_aes256_gcm_open(k16, n16, null, bytes(15))));

    println("PHASE4_AEAD_OK");
    return 0;
}
"#;
        run_three_engines(&dir, "p4_aead", aead_src, "PHASE4_AEAD_OK");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug002_bytes_index_typed_as_int_three_engines() {
    let dir = std::env::temp_dir().join(format!("spid3r_bug002_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let bad_src = r#"
fn main() {
    let b = bytes("abc");
    let s: string = b[0];
    println(s);
}
"#;
    let parsed =
        spid3r_lang::parser::parse_file(bad_src, std::sync::Arc::from("bug002_bad.matrix"))
            .expect("parse bad bytes index");
    assert!(
        spid3r_lang::semantic::check_file(&parsed, true, "bug002_bad.matrix").is_err(),
        "bytes[i] must not type-check as string"
    );

    let ok_src = r#"
fn main() {
    let b = bytes("abc");
    let c: int = b[0];
    assert_eq(c, 97);
    assert_eq(c + 1, 98);
    assert(b[1] == 98);
    let b2: bytes = bytes(4);
    let c2: int = b2[0];
    assert_eq(c2, 0);
    println("BUG002_OK:" + string(c) + ":" + string(c2));
    return 0;
}
"#;
    run_three_engines(&dir, "bug002_bytes_index", ok_src, "BUG002_OK:97:0");
    let _ = std::fs::remove_dir_all(&dir);
}
