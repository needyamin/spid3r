//! `scrypt` (RFC 7914) — the memory-hard password KDF, alongside the existing
//! `pbkdf2_sha256`.
//!
//! Implemented from the RFC: PBKDF2-HMAC-SHA256 → ROMix (Salsa20/8 BlockMix)
//! → PBKDF2-HMAC-SHA256. Verified against CPython's `hashlib.scrypt`, which is
//! backed by OpenSSL. Deliberately not here: bcrypt and argon2 (see §3.5).

use crate::value::{NativeCtx, Value};

/// Refuse parameters whose working set would exceed this, so a bad call
/// cannot take the process down (128 * N * r bytes per lane, times p).
const MAX_MEMORY: u64 = 1024 * 1024 * 1024;

/// SEC-C3: cap on derived-key length before `Vec::with_capacity` so an
/// attacker-controlled dklen cannot trigger an uncatchable allocation abort.
const MAX_DKLEN: usize = 1024 * 1024;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    crate::stdlib::hmac_sha256_bytes(key, msg)
}

/// PBKDF2-HMAC-SHA256 with an arbitrary output length (the existing native
/// only produces one 32-byte block).
///
/// LIB-05: `dklen` is capped at [`MAX_DKLEN`] before `Vec::with_capacity`,
/// matching `scrypt_hex`, so a hostile length cannot trigger an uncatchable
/// allocation abort.
pub(crate) fn pbkdf2(pw: &[u8], salt: &[u8], iters: u32, dklen: usize) -> Result<Vec<u8>, String> {
    if dklen > MAX_DKLEN {
        return Err(format!(
            "pbkdf2: dklen {} exceeds the {} byte limit",
            dklen, MAX_DKLEN
        ));
    }
    Ok(pbkdf2_uncapped(pw, salt, iters, dklen))
}

/// Unchecked PBKDF2 core. Only call with a `dklen` the caller has already
/// bounded (scrypt derives `p * 128 * r` bytes from parameters validated
/// against [`MAX_MEMORY`], which can exceed [`MAX_DKLEN`]).
fn pbkdf2_uncapped(pw: &[u8], salt: &[u8], iters: u32, dklen: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(dklen);
    let mut block: u32 = 1;
    while out.len() < dklen {
        let mut seed = Vec::with_capacity(salt.len() + 4);
        seed.extend_from_slice(salt);
        seed.extend_from_slice(&block.to_be_bytes());
        let mut u = hmac_sha256(pw, &seed);
        let mut acc = u;
        for _ in 1..iters {
            u = hmac_sha256(pw, &u);
            for i in 0..32 {
                acc[i] ^= u[i];
            }
        }
        out.extend_from_slice(&acc);
        block += 1;
    }
    out.truncate(dklen);
    out
}

fn salsa20_8(input: &[u8; 64]) -> [u8; 64] {
    let mut x = [0u32; 16];
    for i in 0..16 {
        x[i] = u32::from_le_bytes([
            input[i * 4],
            input[i * 4 + 1],
            input[i * 4 + 2],
            input[i * 4 + 3],
        ]);
    }
    let orig = x;
    for _ in 0..4 {
        // Column round.
        x[4] ^= x[0].wrapping_add(x[12]).rotate_left(7);
        x[8] ^= x[4].wrapping_add(x[0]).rotate_left(9);
        x[12] ^= x[8].wrapping_add(x[4]).rotate_left(13);
        x[0] ^= x[12].wrapping_add(x[8]).rotate_left(18);
        x[9] ^= x[5].wrapping_add(x[1]).rotate_left(7);
        x[13] ^= x[9].wrapping_add(x[5]).rotate_left(9);
        x[1] ^= x[13].wrapping_add(x[9]).rotate_left(13);
        x[5] ^= x[1].wrapping_add(x[13]).rotate_left(18);
        x[14] ^= x[10].wrapping_add(x[6]).rotate_left(7);
        x[2] ^= x[14].wrapping_add(x[10]).rotate_left(9);
        x[6] ^= x[2].wrapping_add(x[14]).rotate_left(13);
        x[10] ^= x[6].wrapping_add(x[2]).rotate_left(18);
        x[3] ^= x[15].wrapping_add(x[11]).rotate_left(7);
        x[7] ^= x[3].wrapping_add(x[15]).rotate_left(9);
        x[11] ^= x[7].wrapping_add(x[3]).rotate_left(13);
        x[15] ^= x[11].wrapping_add(x[7]).rotate_left(18);
        // Row round.
        x[1] ^= x[0].wrapping_add(x[3]).rotate_left(7);
        x[2] ^= x[1].wrapping_add(x[0]).rotate_left(9);
        x[3] ^= x[2].wrapping_add(x[1]).rotate_left(13);
        x[0] ^= x[3].wrapping_add(x[2]).rotate_left(18);
        x[6] ^= x[5].wrapping_add(x[4]).rotate_left(7);
        x[7] ^= x[6].wrapping_add(x[5]).rotate_left(9);
        x[4] ^= x[7].wrapping_add(x[6]).rotate_left(13);
        x[5] ^= x[4].wrapping_add(x[7]).rotate_left(18);
        x[11] ^= x[10].wrapping_add(x[9]).rotate_left(7);
        x[8] ^= x[11].wrapping_add(x[10]).rotate_left(9);
        x[9] ^= x[8].wrapping_add(x[11]).rotate_left(13);
        x[10] ^= x[9].wrapping_add(x[8]).rotate_left(18);
        x[12] ^= x[15].wrapping_add(x[14]).rotate_left(7);
        x[13] ^= x[12].wrapping_add(x[15]).rotate_left(9);
        x[14] ^= x[13].wrapping_add(x[12]).rotate_left(13);
        x[15] ^= x[14].wrapping_add(x[13]).rotate_left(18);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&x[i].wrapping_add(orig[i]).to_le_bytes());
    }
    out
}

fn xor_into(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        *d ^= *s;
    }
}

/// BlockMix: 2r 64-byte blocks in, 2r out, in the even-then-odd order the
/// RFC specifies.
fn block_mix(input: &[u8], r: usize) -> Vec<u8> {
    let mut x = [0u8; 64];
    x.copy_from_slice(&input[(2 * r - 1) * 64..2 * r * 64]);
    let mut y = vec![0u8; 2 * r * 64];
    for i in 0..2 * r {
        let mut t = [0u8; 64];
        t.copy_from_slice(&input[i * 64..i * 64 + 64]);
        xor_into(&mut t, &x);
        x = salsa20_8(&t);
        y[i * 64..i * 64 + 64].copy_from_slice(&x);
    }
    let mut out = vec![0u8; 2 * r * 64];
    for i in 0..r {
        out[i * 64..i * 64 + 64].copy_from_slice(&y[2 * i * 64..2 * i * 64 + 64]);
    }
    for i in 0..r {
        out[(r + i) * 64..(r + i) * 64 + 64]
            .copy_from_slice(&y[(2 * i + 1) * 64..(2 * i + 1) * 64 + 64]);
    }
    out
}

fn romix(block: &mut Vec<u8>, n: usize, r: usize) -> Result<(), String> {
    let block_len = 128 * r;
    let mut v = vec![0u8; block_len * n];
    let mut x = block.clone();
    for i in 0..n {
        if (i & 255) == 0 {
            if let Some(msg) = crate::budget::active_wall_message() {
                wipe_bytes(&mut v);
                wipe_bytes(&mut x);
                return Err(msg);
            }
            if let Err(err) = crate::budget::charge_active_budget_work(1) {
                wipe_bytes(&mut v);
                wipe_bytes(&mut x);
                return Err(err);
            }
        }
        v[i * block_len..(i + 1) * block_len].copy_from_slice(&x);
        x = block_mix(&x, r);
    }
    for i in 0..n {
        if (i & 255) == 0 {
            if let Some(msg) = crate::budget::active_wall_message() {
                wipe_bytes(&mut v);
                wipe_bytes(&mut x);
                return Err(msg);
            }
            if let Err(err) = crate::budget::charge_active_budget_work(1) {
                wipe_bytes(&mut v);
                wipe_bytes(&mut x);
                return Err(err);
            }
        }
        let last = (2 * r - 1) * 64;
        let mut j = 0usize;
        for k in 0..8 {
            j |= (x[last + k] as usize) << (8 * k);
        }
        j &= n - 1;
        let base = j * block_len;
        for k in 0..block_len {
            x[k] ^= v[base + k];
        }
        x = block_mix(&x, r);
    }
    wipe_bytes(&mut v);
    wipe_bytes(block);
    *block = x;
    Ok(())
}

/// `scrypt(password, salt, n, r, p, dklen)` — hex digest, like `pbkdf2_sha256`.
pub fn scrypt_hex(
    password: &[u8],
    salt: &[u8],
    n: u64,
    r: u64,
    p: u64,
    dklen: usize,
) -> Result<String, String> {
    if n < 2 || !n.is_power_of_two() {
        return Err(format!(
            "scrypt: n must be a power of two greater than 1, got {}",
            n
        ));
    }
    if r == 0 || p == 0 {
        return Err("scrypt: r and p must be at least 1".to_string());
    }
    if dklen == 0 {
        return Err("scrypt: dklen must be at least 1".to_string());
    }
    if dklen > MAX_DKLEN {
        return Err(format!(
            "scrypt: dklen {} exceeds the {} byte limit",
            dklen, MAX_DKLEN
        ));
    }
    let per_lane = 128u64
        .checked_mul(n)
        .and_then(|x| x.checked_mul(r))
        .ok_or_else(|| "scrypt: parameters overflow".to_string())?;
    let total = per_lane
        .checked_mul(p)
        .ok_or_else(|| "scrypt: parameters overflow".to_string())?;
    if total > MAX_MEMORY {
        return Err(format!(
            "scrypt: parameters need {} MiB, above the 1024 MiB limit",
            total / (1024 * 1024)
        ));
    }
    let n = n as usize;
    let r = r as usize;
    let p = p as usize;
    // BUG-014: enforce memory_limit_mb / allocation_cap_mb and --budget before allocating.
    let total_bytes =
        usize::try_from(total).map_err(|_| "scrypt: parameters overflow".to_string())?;
    crate::budget::check_single_allocation(total_bytes)?;
    crate::budget::charge_active_budget_bytes(total_bytes)?;
    let mut b = pbkdf2_uncapped(password, salt, 1, p * 128 * r);
    for lane in 0..p {
        let start = lane * 128 * r;
        let mut block = b[start..start + 128 * r].to_vec();
        let mix_res = romix(&mut block, n, r);
        if let Err(err) = mix_res {
            wipe_bytes(&mut block);
            wipe_bytes(&mut b);
            return Err(err);
        }
        b[start..start + 128 * r].copy_from_slice(&block);
        wipe_bytes(&mut block);
    }
    let dk_res = pbkdf2(password, &b, 1, dklen);
    wipe_bytes(&mut b);
    let mut dk = dk_res?;
    let hex = crate::pkg::hex_encode(&dk);
    wipe_bytes(&mut dk);
    Ok(hex)
}

fn n_scrypt(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() < 5 || args.len() > 6 {
        return Err(format!(
            "scrypt expects 5 or 6 arguments (password, salt, n, r, p, dklen=32), got {}",
            args.len()
        ));
    }
    let mut password = match &args[0] {
        Value::Str(s) => s.as_bytes().to_vec(),
        Value::Bytes(b) => b.lock().unwrap().clone(),
        other => {
            return Err(format!(
                "scrypt: password must be a string or bytes, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let salt = match &args[1] {
        Value::Str(s) => s.as_bytes().to_vec(),
        Value::Bytes(b) => b.lock().unwrap().clone(),
        other => {
            return Err(format!(
                "scrypt: salt must be a string or bytes, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let int_arg = |i: usize, name: &str| -> Result<u64, String> {
        match &args[i] {
            Value::Int(v) if *v > 0 => Ok(*v as u64),
            Value::Int(v) => Err(format!("scrypt: {} must be positive, got {}", name, v)),
            other => Err(format!(
                "scrypt: {} must be an int, found {}",
                name,
                crate::value::type_name(other)
            )),
        }
    };
    let n = int_arg(2, "n")?;
    let r = int_arg(3, "r")?;
    let p = int_arg(4, "p")?;
    let dklen = if args.len() == 6 {
        let raw = int_arg(5, "dklen")?;
        usize::try_from(raw)
            .map_err(|_| format!("scrypt: dklen {} exceeds the {} byte limit", raw, MAX_DKLEN))?
    } else {
        32
    };
    let res = scrypt_hex(&password, &salt, n, r, p, dklen);
    wipe_bytes(&mut password);
    let hex = res?;
    Ok(Value::Str(hex.into()))
}

pub fn native_defs() -> Vec<crate::stdlib::NativeDef> {
    vec![
        ("scrypt", n_scrypt),
        ("hkdf_sha256", n_hkdf_sha256),
        ("hkdf_sha256_bytes", n_hkdf_sha256_bytes),
    ]
}

/// RFC 5869 §2.3 maximum output length for HKDF-SHA256 (`255 * HashLen`).
pub const HKDF_SHA256_MAX_LEN: usize = 255 * 32;

#[inline]
fn wipe_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// RFC 5869 HKDF-SHA256 Extract-then-Expand, returning raw derived bytes (`out_len`).
pub fn hkdf_sha256_bytes(
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, String> {
    if out_len == 0 || out_len > HKDF_SHA256_MAX_LEN {
        return Err(format!(
            "hkdf_sha256: len must be between 1 and {}, got {}",
            HKDF_SHA256_MAX_LEN, out_len
        ));
    }
    let zero_salt = [0u8; 32];
    let effective_salt = if salt.is_empty() { &zero_salt } else { salt };
    let mut prk = hmac_sha256(effective_salt, ikm);

    let blocks = out_len.div_ceil(32);
    let mut okm = Vec::with_capacity(blocks * 32);
    let mut prev: Vec<u8> = Vec::new();
    let mut input = Vec::with_capacity(32 + info.len() + 1);
    for counter in 1..=blocks {
        input.clear();
        input.extend_from_slice(&prev);
        input.extend_from_slice(info);
        input.push(counter as u8);
        let t = hmac_sha256(&prk, &input);
        okm.extend_from_slice(&t);
        prev.clear();
        prev.extend_from_slice(&t);
    }
    okm.truncate(out_len);
    wipe_bytes(&mut prk);
    wipe_bytes(&mut prev);
    wipe_bytes(&mut input);
    Ok(okm)
}

fn want_hkdf_bytes(v: &Value, who: &str, field: &str, allow_null: bool) -> Result<Vec<u8>, String> {
    match v {
        Value::Null if allow_null => Ok(Vec::new()),
        Value::Str(s) => Ok(s.as_bytes().to_vec()),
        Value::Bytes(b) => Ok(b.lock().unwrap().clone()),
        Value::IoBuf(d) => {
            let g = d.inner.lock().unwrap();
            Ok(g.slab.as_slice()[..g.len].to_vec())
        }
        Value::ArenaSlice(s) => {
            let g = s.buf.inner.lock().unwrap();
            Ok(g.slab.as_slice()[s.offset..s.offset + s.len].to_vec())
        }
        other => Err(format!(
            "{}: {} must be a string{} bytes, iobuf, or arena_slice, found {}",
            who,
            field,
            if allow_null { ", null," } else { "" },
            crate::value::type_name(other)
        )),
    }
}

/// `hkdf_sha256_bytes(ikm, salt, info, len)` -> raw `bytes` (RFC 5869).
/// Throws on invalid length or budget exhaustion and wipes temporary key buffers.
fn n_hkdf_sha256_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "hkdf_sha256_bytes";
    if args.len() != 4 {
        return Err(format!(
            "{} expects 4 arguments (ikm, salt, info, len), got {}",
            WHO,
            args.len()
        ));
    }
    let mut ikm = want_hkdf_bytes(&args[0], WHO, "ikm", false)?;
    let mut salt = want_hkdf_bytes(&args[1], WHO, "salt", true)?;
    let info = want_hkdf_bytes(&args[2], WHO, "info", true)?;
    let out_len_i = match &args[3] {
        Value::Int(n) => *n,
        other => {
            wipe_bytes(&mut ikm);
            wipe_bytes(&mut salt);
            return Err(format!(
                "{}: len must be an int, found {}",
                WHO,
                crate::value::type_name(other)
            ));
        }
    };
    if out_len_i <= 0 || (out_len_i as usize) > HKDF_SHA256_MAX_LEN {
        wipe_bytes(&mut ikm);
        wipe_bytes(&mut salt);
        return Err(format!(
            "{}: len must be between 1 and {}, got {}",
            WHO, HKDF_SHA256_MAX_LEN, out_len_i
        ));
    }
    let out_len = out_len_i as usize;
    let charge_res = crate::budget::charge_active_budget_bytes(
        ikm.len()
            .saturating_add(salt.len())
            .saturating_add(info.len())
            .saturating_add(out_len),
    );
    if let Err(e) = charge_res {
        wipe_bytes(&mut ikm);
        wipe_bytes(&mut salt);
        return Err(e);
    }
    let okm = hkdf_sha256_bytes(&ikm, &salt, &info, out_len);
    wipe_bytes(&mut ikm);
    wipe_bytes(&mut salt);
    Ok(Value::Bytes(crate::value::new_acyclic_ref(okm?)))
}

/// `hkdf_sha256(ikm, salt, info, len)` -> `ok(bytes)` / `err(msg)` (RFC 5869).
fn n_hkdf_sha256(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "hkdf_sha256";
    if args.len() != 4 {
        return Err(format!(
            "{} expects 4 arguments (ikm, salt, info, len), got {}",
            WHO,
            args.len()
        ));
    }
    let mut ikm = want_hkdf_bytes(&args[0], WHO, "ikm", false)?;
    let mut salt = want_hkdf_bytes(&args[1], WHO, "salt", true)?;
    let info = want_hkdf_bytes(&args[2], WHO, "info", true)?;
    let out_len_i = match &args[3] {
        Value::Int(n) => *n,
        other => {
            wipe_bytes(&mut ikm);
            wipe_bytes(&mut salt);
            return Err(format!(
                "{}: len must be an int, found {}",
                WHO,
                crate::value::type_name(other)
            ));
        }
    };
    if out_len_i <= 0 || (out_len_i as usize) > HKDF_SHA256_MAX_LEN {
        wipe_bytes(&mut ikm);
        wipe_bytes(&mut salt);
        return crate::value::collections::construct(
            "err",
            vec![Value::Str(
                format!(
                    "{}: len must be between 1 and {}, got {}",
                    WHO, HKDF_SHA256_MAX_LEN, out_len_i
                )
                .into(),
            )],
        );
    }
    let out_len = out_len_i as usize;
    crate::budget::charge_active_budget_bytes(
        ikm.len()
            .saturating_add(salt.len())
            .saturating_add(info.len())
            .saturating_add(out_len),
    )?;
    let okm = hkdf_sha256_bytes(&ikm, &salt, &info, out_len);
    wipe_bytes(&mut ikm);
    wipe_bytes(&mut salt);
    match okm {
        Ok(b) => crate::value::collections::construct(
            "ok",
            vec![Value::Bytes(crate::value::new_acyclic_ref(b))],
        ),
        Err(msg) => crate::value::collections::construct("err", vec![Value::Str(msg.into())]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7914 §12: scrypt("", "", N=16, r=1, p=1, dkLen=64).
    #[test]
    fn rfc7914_vector_1() {
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let got = scrypt_hex(b"", b"", 16, 1, 1, 64).unwrap();
        assert_eq!(
            got,
            "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
             fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906"
        );
    }

    /// RFC 7914 §12: scrypt("password", "NaCl", N=1024, r=8, p=16, dkLen=64).
    #[test]
    fn rfc7914_vector_2() {
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let got = scrypt_hex(b"password", b"NaCl", 1024, 8, 16, 64).unwrap();
        assert_eq!(
            got,
            "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
             2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640"
        );
    }

    #[test]
    fn rejects_bad_parameters() {
        assert!(scrypt_hex(b"p", b"s", 15, 1, 1, 32).is_err()); // not a power of two
        assert!(scrypt_hex(b"p", b"s", 1, 1, 1, 32).is_err()); // n < 2
        assert!(scrypt_hex(b"p", b"s", 1024, 0, 1, 32).is_err()); // r = 0
        assert!(scrypt_hex(b"p", b"s", 1 << 40, 8, 1, 32).is_err()); // too much memory
    }

    /// SEC-C3: hostile dklen must return a clean error rather than aborting in
    /// `Vec::with_capacity`.
    #[test]
    fn hostile_dklen_is_a_clean_error() {
        let err = scrypt_hex(b"a", b"b", 16, 1, 1, 4_000_000_000).unwrap_err();
        assert!(err.contains("dklen"), "unexpected error: {}", err);
    }

    /// LIB-05: the library-level `pbkdf2` enforces the same dklen cap as
    /// `scrypt_hex` before it touches `Vec::with_capacity`.
    #[test]
    fn pbkdf2_caps_dklen() {
        let err = pbkdf2(b"p", b"s", 1, usize::MAX).unwrap_err();
        assert!(err.contains("dklen") && err.contains("limit"), "got: {err}");
        let err = pbkdf2(b"p", b"s", 1, MAX_DKLEN + 1).unwrap_err();
        assert!(err.contains("dklen"), "got: {err}");
        // At the cap it still derives the requested length.
        let out = pbkdf2(b"p", b"s", 1, 64).unwrap();
        assert_eq!(out.len(), 64);
    }

    #[test]
    fn rfc5869_hkdf_sha256_vectors() {
        // Test Case 1 (RFC 5869 Appendix A.1)
        let ikm1 = vec![0x0bu8; 22];
        let salt1: Vec<u8> = (0x00..=0x0c).collect();
        let info1: Vec<u8> = (0xf0..=0xf9).collect();
        let okm1 = hkdf_sha256_bytes(&ikm1, &salt1, &info1, 42).unwrap();
        assert_eq!(
            crate::pkg::hex_encode(&okm1),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );

        // Test Case 2 (RFC 5869 Appendix A.2, longer inputs/outputs)
        let ikm2: Vec<u8> = (0x00u8..0x50).collect();
        let salt2: Vec<u8> = (0x60u8..0xb0).collect();
        let info2: Vec<u8> = (0xb0u8..=0xffu8).collect();
        let okm2 = hkdf_sha256_bytes(&ikm2, &salt2, &info2, 82).unwrap();
        assert_eq!(
            crate::pkg::hex_encode(&okm2),
            "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c\
             59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71\
             cc30c58179ec3e87c14c01d5c1f3434f1d87"
        );

        // Test Case 3 (RFC 5869 Appendix A.3, zero-length salt & info)
        let ikm3 = vec![0x0bu8; 22];
        let okm3 = hkdf_sha256_bytes(&ikm3, &[], &[], 42).unwrap();
        assert_eq!(
            crate::pkg::hex_encode(&okm3),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8"
        );

        assert!(hkdf_sha256_bytes(b"ikm", b"salt", b"info", 0).is_err());
        assert!(hkdf_sha256_bytes(b"ikm", b"salt", b"info", HKDF_SHA256_MAX_LEN + 1).is_err());
    }

    #[test]
    fn bug014_scrypt_enforces_memory_and_budget_limits() {
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let mem = crate::budget::MemLimit::new(8);
        let _guard = crate::budget::ActiveLimitGuard::enter(None, None, Some(&mem));
        let err = scrypt_hex(b"password", b"salt", 65536, 8, 1, 32).unwrap_err();
        assert!(err.to_lowercase().contains("memory"), "unexpected: {err}");
        drop(_guard);

        let b = crate::budget::Budget::new(10);
        let _guard2 = crate::budget::ActiveLimitGuard::enter(Some(b), None, None);
        let err2 = scrypt_hex(b"password", b"salt", 1024, 8, 1, 32).unwrap_err();
        assert!(err2.to_lowercase().contains("budget"), "unexpected: {err2}");
    }
}
