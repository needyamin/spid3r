//! Operating-system entropy: `random_bytes(n)` and `random_int(lo, hi)`.
//!
//! Both draw from the OS CSPRNG (see `fill` below), so they are suitable for
//! tokens, session ids, salts and nonces. The general-purpose `random_float` /
//! `random_normal` generators are still backed by the fast xorshift128 PRNG in
//! `super::next_random`, seeded from the clock, a stack address and the thread
//! id - perfectly good for sampling, shuffling and jitter, and completely
//! unsuitable for a session token or a password reset link: the state is 128
//! bits, the output function is invertible, and observing a few outputs reveals
//! the rest of the stream.
//!
//! A session store that used the PRNG would be shipping guessable session IDs,
//! which is a vulnerability rather than a limitation. So the primitives that
//! need real entropy get a real source:
//!
//!   * Unix: `/dev/urandom` (the kernel CSPRNG).
//!   * Windows: `RtlGenRandom` (`SystemFunction036` in advapi32), the same
//!     source `rand`'s `OsRng` uses there.
//!
//! There is no fallback. On a platform with neither, this returns an error -
//! silently degrading to a predictable generator is the failure mode this
//! module exists to prevent.

use super::NativeDef;
use crate::value::collections;
use crate::value::{type_name, NativeCtx, Value};

/// Refuse absurd requests: the caller wants a token, not a data blob.
const MAX_BYTES: i64 = 1024 * 1024;

/// Expose the OS CSPRNG to host modules (agent pairing, tokens).
pub fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    fill(buf)
}

pub fn native_defs() -> Vec<NativeDef> {
    vec![
        ("random_bytes", n_random_bytes),
        ("aead_aes256_gcm_seal", n_aead_aes256_gcm_seal),
        ("aead_aes256_gcm_open", n_aead_aes256_gcm_open),
    ]
}

#[cfg(unix)]
fn fill(buf: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("random_bytes: cannot open /dev/urandom: {}", e))?;
    f.read_exact(buf)
        .map_err(|e| format!("random_bytes: /dev/urandom read failed: {}", e))
}

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    /// `RtlGenRandom`. Returns non-zero on success.
    fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
}

#[cfg(windows)]
fn fill(buf: &mut [u8]) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    // SAFETY: `buf` is a valid, uniquely borrowed slice of exactly `len` bytes.
    let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        Err(format!(
            "random_bytes: RtlGenRandom failed: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
fn fill(_buf: &mut [u8]) -> Result<(), String> {
    Err("random_bytes: no OS entropy source is available on this platform".to_string())
}

/// `random_bytes(n)` -> `ok(bytes)` with `n` bytes from the OS CSPRNG.
fn n_random_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "random_bytes";
    if args.len() != 1 {
        return Err(format!("{} expects 1 argument, got {}", WHO, args.len()));
    }
    let n = match &args[0] {
        Value::Int(i) => *i,
        other => {
            return Err(format!(
                "{} expects an int, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    if !(0..=MAX_BYTES).contains(&n) {
        return Err(format!("{}: n must be between 0 and {}", WHO, MAX_BYTES));
    }
    let mut buf = vec![0u8; n as usize];
    match fill(&mut buf) {
        Ok(()) => {
            collections::construct("ok", vec![Value::Bytes(crate::value::new_acyclic_ref(buf))])
        }
        Err(e) => collections::construct("err", vec![Value::Str(e.into())]),
    }
}

// ============================================================================
// OS-Vetted AES-256-GCM AEAD Bridge (`--features tls`)
// Zero hand-rolled symmetric cryptography: delegates strictly to OS libraries:
//   * Windows: CNG (`bcrypt.dll` — `BCryptEncrypt` / `BCryptDecrypt`)
//   * Linux / BSD / Unix: OpenSSL `libcrypto` (`EVP_aes_256_gcm`)
//   * macOS: CommonCrypto (`CCCryptorGCMOneshotEncrypt/Decrypt` via `dlsym`)
// ============================================================================

#[cfg_attr(any(not(feature = "tls"), target_arch = "wasm32"), allow(dead_code))]
const MAX_AEAD_BYTES: usize = 64 * 1024 * 1024;
#[cfg_attr(any(not(feature = "tls"), target_arch = "wasm32"), allow(dead_code))]
const AEAD_KEY_LEN: usize = 32;
#[cfg_attr(any(not(feature = "tls"), target_arch = "wasm32"), allow(dead_code))]
const AEAD_NONCE_LEN: usize = 12;
#[cfg_attr(any(not(feature = "tls"), target_arch = "wasm32"), allow(dead_code))]
const AEAD_TAG_LEN: usize = 16;

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
struct ZeroizeArr<const N: usize>([u8; N]);

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
impl<const N: usize> Drop for ZeroizeArr<N> {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
struct ZeroizeVec(Vec<u8>);

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
impl Drop for ZeroizeVec {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

#[cfg(all(feature = "tls", windows))]
mod aead_backend {
    use super::{zeroize_bytes, AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::{null, null_mut};

    const BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION: u32 = 1;
    // "AES\0"
    const BCRYPT_AES_ALGORITHM: [u16; 4] = [b'A' as u16, b'E' as u16, b'S' as u16, 0];
    // "ChainingMode\0"
    const BCRYPT_CHAINING_MODE: [u16; 13] = [
        b'C' as u16,
        b'h' as u16,
        b'a' as u16,
        b'i' as u16,
        b'n' as u16,
        b'i' as u16,
        b'n' as u16,
        b'g' as u16,
        b'M' as u16,
        b'o' as u16,
        b'd' as u16,
        b'e' as u16,
        0,
    ];
    // "ChainingModeGCM\0"
    const BCRYPT_CHAIN_MODE_GCM: [u16; 16] = [
        b'C' as u16,
        b'h' as u16,
        b'a' as u16,
        b'i' as u16,
        b'n' as u16,
        b'i' as u16,
        b'n' as u16,
        b'g' as u16,
        b'M' as u16,
        b'o' as u16,
        b'd' as u16,
        b'e' as u16,
        b'G' as u16,
        b'C' as u16,
        b'M' as u16,
        0,
    ];

    #[repr(C)]
    struct BcryptAuthenticatedCipherModeInfo {
        cb_size: u32,
        dw_info_version: u32,
        pb_nonce: *mut u8,
        cb_nonce: u32,
        pb_auth_data: *mut u8,
        cb_auth_data: u32,
        pb_tag: *mut u8,
        cb_tag: u32,
        pb_mac_context: *mut u8,
        cb_mac_context: u32,
        cb_aad: u32,
        cb_data: u64,
        dw_flags: u32,
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptOpenAlgorithmProvider(
            ph_algorithm: *mut *mut c_void,
            psz_alg_id: *const u16,
            psz_implementation: *const u16,
            dw_flags: u32,
        ) -> i32;
        fn BCryptCloseAlgorithmProvider(h_algorithm: *mut c_void, dw_flags: u32) -> i32;
        fn BCryptSetProperty(
            h_object: *mut c_void,
            psz_property: *const u16,
            pb_input: *mut u8,
            cb_input: u32,
            dw_flags: u32,
        ) -> i32;
        fn BCryptGenerateSymmetricKey(
            h_algorithm: *mut c_void,
            ph_key: *mut *mut c_void,
            pb_key_object: *mut u8,
            cb_key_object: u32,
            pb_secret: *mut u8,
            cb_secret: u32,
            dw_flags: u32,
        ) -> i32;
        fn BCryptDestroyKey(h_key: *mut c_void) -> i32;
        fn BCryptEncrypt(
            h_key: *mut c_void,
            pb_input: *mut u8,
            cb_input: u32,
            p_padding_info: *mut c_void,
            pb_iv: *mut u8,
            cb_iv: u32,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> i32;
        fn BCryptDecrypt(
            h_key: *mut c_void,
            pb_input: *mut u8,
            cb_input: u32,
            p_padding_info: *mut c_void,
            pb_iv: *mut u8,
            cb_iv: u32,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> i32;
    }

    struct AlgGuard(*mut c_void);
    impl Drop for AlgGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `BCryptOpenAlgorithmProvider`.
                unsafe {
                    BCryptCloseAlgorithmProvider(self.0, 0);
                }
            }
        }
    }

    struct KeyGuard(*mut c_void);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `BCryptGenerateSymmetricKey`.
                unsafe {
                    BCryptDestroyKey(self.0);
                }
            }
        }
    }

    fn open_aes_gcm_key(key: &mut [u8; AEAD_KEY_LEN]) -> Result<(AlgGuard, KeyGuard), String> {
        let mut alg: *mut c_void = null_mut();
        // SAFETY: `alg` is a valid out-pointer and `BCRYPT_AES_ALGORITHM` is NUL-terminated UTF-16.
        let st = unsafe {
            BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_AES_ALGORITHM.as_ptr(), null(), 0)
        };
        if st != 0 || alg.is_null() {
            return Err(format!(
                "BCryptOpenAlgorithmProvider failed (0x{:08x})",
                st as u32
            ));
        }
        let alg_guard = AlgGuard(alg);

        let mut mode = BCRYPT_CHAIN_MODE_GCM;
        let mode_bytes = (mode.len() * size_of::<u16>()) as u32;
        // SAFETY: `alg_guard.0` is valid, property name is NUL-terminated UTF-16, and `mode` holds `mode_bytes` bytes.
        let st = unsafe {
            BCryptSetProperty(
                alg_guard.0,
                BCRYPT_CHAINING_MODE.as_ptr(),
                mode.as_mut_ptr() as *mut u8,
                mode_bytes,
                0,
            )
        };
        if st != 0 {
            return Err(format!(
                "BCryptSetProperty(GCM) failed (0x{:08x})",
                st as u32
            ));
        }

        let mut hkey: *mut c_void = null_mut();
        // SAFETY: `alg_guard.0` is valid, `key` holds 32 bytes, and `hkey` is a valid out-pointer.
        let st = unsafe {
            BCryptGenerateSymmetricKey(
                alg_guard.0,
                &mut hkey,
                null_mut(),
                0,
                key.as_mut_ptr(),
                key.len() as u32,
                0,
            )
        };
        if st != 0 || hkey.is_null() {
            return Err(format!(
                "BCryptGenerateSymmetricKey failed (0x{:08x})",
                st as u32
            ));
        }
        Ok((alg_guard, KeyGuard(hkey)))
    }

    pub fn seal(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        pt: &[u8],
    ) -> Result<Vec<u8>, String> {
        let (_alg, hkey) = open_aes_gcm_key(key)?;
        let mut out = vec![0u8; pt.len() + AEAD_TAG_LEN];
        let mut tag = [0u8; AEAD_TAG_LEN];
        let mut aad_copy = aad.to_vec();
        let mut pt_copy = pt.to_vec();
        let mut info = BcryptAuthenticatedCipherModeInfo {
            cb_size: size_of::<BcryptAuthenticatedCipherModeInfo>() as u32,
            dw_info_version: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pb_nonce: nonce.as_mut_ptr(),
            cb_nonce: nonce.len() as u32,
            pb_auth_data: if aad_copy.is_empty() {
                null_mut()
            } else {
                aad_copy.as_mut_ptr()
            },
            cb_auth_data: aad_copy.len() as u32,
            pb_tag: tag.as_mut_ptr(),
            cb_tag: tag.len() as u32,
            pb_mac_context: null_mut(),
            cb_mac_context: 0,
            cb_aad: 0,
            cb_data: 0,
            dw_flags: 0,
        };
        let mut cb_result: u32 = 0;
        let (in_ptr, in_len, out_ptr, out_len) = if pt_copy.is_empty() {
            (null_mut(), 0u32, null_mut(), 0u32)
        } else {
            (
                pt_copy.as_mut_ptr(),
                pt_copy.len() as u32,
                out.as_mut_ptr(),
                pt_copy.len() as u32,
            )
        };
        // SAFETY: `hkey.0` is a valid AES-GCM key handle, `info` is properly initialized with live pointers for the duration of this call, and input/output slices match `in_len`/`out_len`.
        let st = unsafe {
            BCryptEncrypt(
                hkey.0,
                in_ptr,
                in_len,
                &mut info as *mut _ as *mut c_void,
                null_mut(),
                0,
                out_ptr,
                out_len,
                &mut cb_result,
                0,
            )
        };
        zeroize_bytes(&mut pt_copy);
        if st != 0 {
            zeroize_bytes(&mut out);
            zeroize_bytes(&mut tag);
            return Err(format!(
                "BCryptEncrypt(AES-256-GCM) failed (0x{:08x})",
                st as u32
            ));
        }
        out[pt.len()..pt.len() + AEAD_TAG_LEN].copy_from_slice(&tag);
        zeroize_bytes(&mut tag);
        Ok(out)
    }

    pub fn open(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        ct_and_tag: &[u8],
    ) -> Result<Vec<u8>, String> {
        let (_alg, hkey) = open_aes_gcm_key(key)?;
        let ct_len = ct_and_tag.len() - AEAD_TAG_LEN;
        let mut ct_copy = ct_and_tag[..ct_len].to_vec();
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&ct_and_tag[ct_len..]);
        let mut aad_copy = aad.to_vec();
        let mut pt_out = vec![0u8; ct_len];
        let mut info = BcryptAuthenticatedCipherModeInfo {
            cb_size: size_of::<BcryptAuthenticatedCipherModeInfo>() as u32,
            dw_info_version: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pb_nonce: nonce.as_mut_ptr(),
            cb_nonce: nonce.len() as u32,
            pb_auth_data: if aad_copy.is_empty() {
                null_mut()
            } else {
                aad_copy.as_mut_ptr()
            },
            cb_auth_data: aad_copy.len() as u32,
            pb_tag: tag.as_mut_ptr(),
            cb_tag: tag.len() as u32,
            pb_mac_context: null_mut(),
            cb_mac_context: 0,
            cb_aad: 0,
            cb_data: 0,
            dw_flags: 0,
        };
        let mut cb_result: u32 = 0;
        let (in_ptr, in_len, out_ptr, out_len) = if ct_copy.is_empty() {
            (null_mut(), 0u32, null_mut(), 0u32)
        } else {
            (
                ct_copy.as_mut_ptr(),
                ct_copy.len() as u32,
                pt_out.as_mut_ptr(),
                pt_out.len() as u32,
            )
        };
        // SAFETY: `hkey.0` is a valid AES-GCM key handle, `info` is properly initialized with live pointers for the duration of this call, and input/output slices match `in_len`/`out_len`.
        let st = unsafe {
            BCryptDecrypt(
                hkey.0,
                in_ptr,
                in_len,
                &mut info as *mut _ as *mut c_void,
                null_mut(),
                0,
                out_ptr,
                out_len,
                &mut cb_result,
                0,
            )
        };
        zeroize_bytes(&mut tag);
        if st != 0 {
            zeroize_bytes(&mut pt_out);
            return Err("authentication failed".to_string());
        }
        pt_out.truncate(cb_result as usize);
        Ok(pt_out)
    }
}

#[cfg(all(feature = "tls", unix, not(target_os = "macos")))]
mod aead_backend {
    use super::{zeroize_bytes, AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const EVP_CTRL_GCM_SET_IVLEN: i32 = 0x9;
    const EVP_CTRL_GCM_GET_TAG: i32 = 0x10;
    const EVP_CTRL_GCM_SET_TAG: i32 = 0x11;

    extern "C" {
        fn EVP_CIPHER_CTX_new() -> *mut c_void;
        fn EVP_CIPHER_CTX_free(ctx: *mut c_void);
        fn EVP_aes_256_gcm() -> *const c_void;
        fn EVP_EncryptInit_ex(
            ctx: *mut c_void,
            cipher: *const c_void,
            impl_: *mut c_void,
            key: *const u8,
            iv: *const u8,
        ) -> i32;
        fn EVP_EncryptUpdate(
            ctx: *mut c_void,
            out: *mut u8,
            outl: *mut i32,
            inp: *const u8,
            inl: i32,
        ) -> i32;
        fn EVP_EncryptFinal_ex(ctx: *mut c_void, out: *mut u8, outl: *mut i32) -> i32;
        fn EVP_DecryptInit_ex(
            ctx: *mut c_void,
            cipher: *const c_void,
            impl_: *mut c_void,
            key: *const u8,
            iv: *const u8,
        ) -> i32;
        fn EVP_DecryptUpdate(
            ctx: *mut c_void,
            out: *mut u8,
            outl: *mut i32,
            inp: *const u8,
            inl: i32,
        ) -> i32;
        fn EVP_DecryptFinal_ex(ctx: *mut c_void, out: *mut u8, outl: *mut i32) -> i32;
        fn EVP_CIPHER_CTX_ctrl(ctx: *mut c_void, type_: i32, arg: i32, ptr: *mut c_void) -> i32;
    }

    struct CtxGuard(*mut c_void);
    impl Drop for CtxGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `EVP_CIPHER_CTX_new`.
                unsafe {
                    EVP_CIPHER_CTX_free(self.0);
                }
            }
        }
    }

    pub fn seal(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        pt: &[u8],
    ) -> Result<Vec<u8>, String> {
        // SAFETY: allocates an OpenSSL EVP cipher context.
        let ctx = unsafe { EVP_CIPHER_CTX_new() };
        if ctx.is_null() {
            return Err("EVP_CIPHER_CTX_new failed".to_string());
        }
        let ctx = CtxGuard(ctx);
        // SAFETY: initializes AES-256-GCM context and sets 12-byte IV length.
        unsafe {
            if EVP_EncryptInit_ex(ctx.0, EVP_aes_256_gcm(), null_mut(), null(), null()) != 1 {
                return Err("EVP_EncryptInit_ex failed".to_string());
            }
            if EVP_CIPHER_CTX_ctrl(
                ctx.0,
                EVP_CTRL_GCM_SET_IVLEN,
                AEAD_NONCE_LEN as i32,
                null_mut(),
            ) != 1
            {
                return Err("EVP_CTRL_GCM_SET_IVLEN failed".to_string());
            }
            if EVP_EncryptInit_ex(ctx.0, null(), null_mut(), key.as_ptr(), nonce.as_ptr()) != 1 {
                return Err("EVP_EncryptInit_ex(key/iv) failed".to_string());
            }
        }
        let mut outl: i32 = 0;
        if !aad.is_empty() {
            // SAFETY: passing NULL `out` feeds associated data into GCM GHASH.
            let rc = unsafe {
                EVP_EncryptUpdate(ctx.0, null_mut(), &mut outl, aad.as_ptr(), aad.len() as i32)
            };
            if rc != 1 {
                return Err("EVP_EncryptUpdate(aad) failed".to_string());
            }
        }
        let mut out = vec![0u8; pt.len() + AEAD_TAG_LEN];
        let mut written = 0usize;
        if !pt.is_empty() {
            // SAFETY: `out` has capacity `pt.len() + 16`.
            let rc = unsafe {
                EVP_EncryptUpdate(
                    ctx.0,
                    out.as_mut_ptr(),
                    &mut outl,
                    pt.as_ptr(),
                    pt.len() as i32,
                )
            };
            if rc != 1 {
                zeroize_bytes(&mut out);
                return Err("EVP_EncryptUpdate failed".to_string());
            }
            written += outl.max(0) as usize;
        }
        let mut finl: i32 = 0;
        // SAFETY: `out[written..]` holds at least 16 bytes for GCM finalization.
        let rc = unsafe { EVP_EncryptFinal_ex(ctx.0, out.as_mut_ptr().add(written), &mut finl) };
        if rc != 1 {
            zeroize_bytes(&mut out);
            return Err("EVP_EncryptFinal_ex failed".to_string());
        }
        written += finl.max(0) as usize;
        let mut tag = [0u8; AEAD_TAG_LEN];
        // SAFETY: `tag` is a 16-byte writable buffer receiving the GCM tag.
        let rc = unsafe {
            EVP_CIPHER_CTX_ctrl(
                ctx.0,
                EVP_CTRL_GCM_GET_TAG,
                AEAD_TAG_LEN as i32,
                tag.as_mut_ptr() as *mut c_void,
            )
        };
        if rc != 1 {
            zeroize_bytes(&mut out);
            zeroize_bytes(&mut tag);
            return Err("EVP_CTRL_GCM_GET_TAG failed".to_string());
        }
        out[written..written + AEAD_TAG_LEN].copy_from_slice(&tag);
        out.truncate(written + AEAD_TAG_LEN);
        zeroize_bytes(&mut tag);
        Ok(out)
    }

    pub fn open(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        ct_and_tag: &[u8],
    ) -> Result<Vec<u8>, String> {
        let ct_len = ct_and_tag.len() - AEAD_TAG_LEN;
        let ct = &ct_and_tag[..ct_len];
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&ct_and_tag[ct_len..]);

        // SAFETY: allocates an OpenSSL EVP cipher context.
        let ctx = unsafe { EVP_CIPHER_CTX_new() };
        if ctx.is_null() {
            zeroize_bytes(&mut tag);
            return Err("EVP_CIPHER_CTX_new failed".to_string());
        }
        let ctx = CtxGuard(ctx);
        // SAFETY: initializes AES-256-GCM decrypt context and sets 12-byte IV length.
        unsafe {
            if EVP_DecryptInit_ex(ctx.0, EVP_aes_256_gcm(), null_mut(), null(), null()) != 1 {
                zeroize_bytes(&mut tag);
                return Err("EVP_DecryptInit_ex failed".to_string());
            }
            if EVP_CIPHER_CTX_ctrl(
                ctx.0,
                EVP_CTRL_GCM_SET_IVLEN,
                AEAD_NONCE_LEN as i32,
                null_mut(),
            ) != 1
            {
                zeroize_bytes(&mut tag);
                return Err("EVP_CTRL_GCM_SET_IVLEN failed".to_string());
            }
            if EVP_DecryptInit_ex(ctx.0, null(), null_mut(), key.as_ptr(), nonce.as_ptr()) != 1 {
                zeroize_bytes(&mut tag);
                return Err("EVP_DecryptInit_ex(key/iv) failed".to_string());
            }
        }
        let mut outl: i32 = 0;
        if !aad.is_empty() {
            // SAFETY: passing NULL `out` feeds associated data into GCM GHASH.
            let rc = unsafe {
                EVP_DecryptUpdate(ctx.0, null_mut(), &mut outl, aad.as_ptr(), aad.len() as i32)
            };
            if rc != 1 {
                zeroize_bytes(&mut tag);
                return Err("EVP_DecryptUpdate(aad) failed".to_string());
            }
        }
        let mut pt_out = vec![0u8; ct_len + AEAD_TAG_LEN];
        let mut written = 0usize;
        if !ct.is_empty() {
            // SAFETY: `pt_out` has capacity `ct_len + 16`.
            let rc = unsafe {
                EVP_DecryptUpdate(
                    ctx.0,
                    pt_out.as_mut_ptr(),
                    &mut outl,
                    ct.as_ptr(),
                    ct.len() as i32,
                )
            };
            if rc != 1 {
                zeroize_bytes(&mut tag);
                zeroize_bytes(&mut pt_out);
                return Err("authentication failed".to_string());
            }
            written += outl.max(0) as usize;
        }
        // SAFETY: `tag` is a 16-byte buffer supplying the expected GCM tag.
        let rc = unsafe {
            EVP_CIPHER_CTX_ctrl(
                ctx.0,
                EVP_CTRL_GCM_SET_TAG,
                AEAD_TAG_LEN as i32,
                tag.as_mut_ptr() as *mut c_void,
            )
        };
        zeroize_bytes(&mut tag);
        if rc != 1 {
            zeroize_bytes(&mut pt_out);
            return Err("authentication failed".to_string());
        }
        let mut finl: i32 = 0;
        // SAFETY: verifies GCM tag; `pt_out` has remaining room for any final bytes.
        let rc = unsafe { EVP_DecryptFinal_ex(ctx.0, pt_out.as_mut_ptr().add(written), &mut finl) };
        if rc <= 0 {
            zeroize_bytes(&mut pt_out);
            return Err("authentication failed".to_string());
        }
        written += finl.max(0) as usize;
        pt_out.truncate(written);
        Ok(pt_out)
    }
}

#[cfg(all(feature = "tls", target_os = "macos"))]
mod aead_backend {
    use super::{zeroize_bytes, AEAD_KEY_LEN, AEAD_NONCE_LEN, AEAD_TAG_LEN};
    use std::ffi::{c_char, c_void};

    const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
    const K_CC_ALGORITHM_AES: u32 = 0;

    type CcGcmEncryptFn = extern "C" fn(
        alg: u32,
        key: *const c_void,
        key_len: usize,
        iv: *const c_void,
        iv_len: usize,
        a_data: *const c_void,
        a_data_len: usize,
        data_in: *const c_void,
        data_in_len: usize,
        cipher_out: *mut c_void,
        tag_out: *mut c_void,
        tag_len: usize,
    ) -> i32;

    type CcGcmDecryptFn = extern "C" fn(
        alg: u32,
        key: *const c_void,
        key_len: usize,
        iv: *const c_void,
        iv_len: usize,
        a_data: *const c_void,
        a_data_len: usize,
        data_in: *const c_void,
        data_in_len: usize,
        data_out: *mut c_void,
        tag_in: *const c_void,
        tag_len: usize,
    ) -> i32;

    extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    pub fn seal(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        pt: &[u8],
    ) -> Result<Vec<u8>, String> {
        // SAFETY: looks up macOS CommonCrypto symbol in `libSystem`.
        let sym = unsafe { dlsym(RTLD_DEFAULT, c"CCCryptorGCMOneshotEncrypt".as_ptr()) };
        if sym.is_null() {
            return Err("CCCryptorGCMOneshotEncrypt unavailable".to_string());
        }
        // SAFETY: `sym` is the resolved `CCCryptorGCMOneshotEncrypt` function pointer.
        let func: CcGcmEncryptFn = unsafe { std::mem::transmute(sym) };
        let mut out = vec![0u8; pt.len() + AEAD_TAG_LEN];
        let mut tag = [0u8; AEAD_TAG_LEN];
        let rc = func(
            K_CC_ALGORITHM_AES,
            key.as_ptr() as *const c_void,
            key.len(),
            nonce.as_ptr() as *const c_void,
            nonce.len(),
            aad.as_ptr() as *const c_void,
            aad.len(),
            pt.as_ptr() as *const c_void,
            pt.len(),
            out.as_mut_ptr() as *mut c_void,
            tag.as_mut_ptr() as *mut c_void,
            tag.len(),
        );
        if rc != 0 {
            zeroize_bytes(&mut out);
            zeroize_bytes(&mut tag);
            return Err(format!("CCCryptorGCMOneshotEncrypt failed ({})", rc));
        }
        out[pt.len()..pt.len() + AEAD_TAG_LEN].copy_from_slice(&tag);
        zeroize_bytes(&mut tag);
        Ok(out)
    }

    pub fn open(
        key: &mut [u8; AEAD_KEY_LEN],
        nonce: &mut [u8; AEAD_NONCE_LEN],
        aad: &[u8],
        ct_and_tag: &[u8],
    ) -> Result<Vec<u8>, String> {
        // SAFETY: looks up macOS CommonCrypto symbol in `libSystem`.
        let sym = unsafe { dlsym(RTLD_DEFAULT, c"CCCryptorGCMOneshotDecrypt".as_ptr()) };
        if sym.is_null() {
            return Err("CCCryptorGCMOneshotDecrypt unavailable".to_string());
        }
        // SAFETY: `sym` is the resolved `CCCryptorGCMOneshotDecrypt` function pointer.
        let func: CcGcmDecryptFn = unsafe { std::mem::transmute(sym) };
        let ct_len = ct_and_tag.len() - AEAD_TAG_LEN;
        let ct = &ct_and_tag[..ct_len];
        let tag = &ct_and_tag[ct_len..];
        let mut pt_out = vec![0u8; ct_len];
        let rc = func(
            K_CC_ALGORITHM_AES,
            key.as_ptr() as *const c_void,
            key.len(),
            nonce.as_ptr() as *const c_void,
            nonce.len(),
            aad.as_ptr() as *const c_void,
            aad.len(),
            ct.as_ptr() as *const c_void,
            ct.len(),
            pt_out.as_mut_ptr() as *mut c_void,
            tag.as_ptr() as *const c_void,
            tag.len(),
        );
        if rc != 0 {
            zeroize_bytes(&mut pt_out);
            return Err("authentication failed".to_string());
        }
        Ok(pt_out)
    }
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn copy_exact_key_nonce(
    key_v: &Value,
    nonce_v: &Value,
    who: &str,
) -> Result<(ZeroizeArr<AEAD_KEY_LEN>, ZeroizeArr<AEAD_NONCE_LEN>), String> {
    let mut key = ZeroizeArr([0u8; AEAD_KEY_LEN]);
    let mut nonce = ZeroizeArr([0u8; AEAD_NONCE_LEN]);
    let k_ok = collections::with_byte_slice(key_v, None, None, who, |s| {
        if s.len() != AEAD_KEY_LEN {
            return Ok(false);
        }
        key.0.copy_from_slice(s);
        Ok(true)
    })?;
    if !k_ok {
        return Err(format!(
            "{}: key must be exactly {} bytes",
            who, AEAD_KEY_LEN
        ));
    }
    let n_ok = collections::with_byte_slice(nonce_v, None, None, who, |s| {
        if s.len() != AEAD_NONCE_LEN {
            return Ok(false);
        }
        nonce.0.copy_from_slice(s);
        Ok(true)
    })?;
    if !n_ok {
        return Err(format!(
            "{}: nonce must be exactly {} bytes",
            who, AEAD_NONCE_LEN
        ));
    }
    Ok((key, nonce))
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn read_aead_aad(v: &Value, who: &str) -> Result<ZeroizeVec, String> {
    if matches!(v, Value::Null) {
        return Ok(ZeroizeVec(Vec::new()));
    }
    collections::with_byte_slice(v, None, None, who, |s| {
        if s.len() > MAX_AEAD_BYTES {
            return Err(format!(
                "{}: aad exceeds {} byte limit",
                who, MAX_AEAD_BYTES
            ));
        }
        Ok(ZeroizeVec(s.to_vec()))
    })
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn write_aead_result(
    out_buf: Option<&Value>,
    mut data: ZeroizeVec,
    who: &str,
) -> Result<Value, String> {
    match out_buf {
        None | Some(Value::Null) => {
            let owned = std::mem::take(&mut data.0);
            collections::construct(
                "ok",
                vec![Value::Bytes(crate::value::new_acyclic_ref(owned))],
            )
        }
        Some(buf) => {
            let n = data.0.len();
            collections::with_byte_slice_mut(buf, None, Some(&Value::Int(n as i64)), who, |dst| {
                dst.copy_from_slice(&data.0);
                Ok((n, ()))
            })?;
            collections::construct("ok", vec![Value::Int(n as i64)])
        }
    }
}

/// `aead_aes256_gcm_seal(key32, nonce12, aad, plaintext, out_buf?)` -> `ok(bytes_or_len) / err(msg)`.
fn n_aead_aes256_gcm_seal(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "aead_aes256_gcm_seal";
    if !(4..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 4 or 5 arguments (key32, nonce12, aad, plaintext, out_buf?), got {}",
            WHO,
            args.len()
        ));
    }
    #[cfg(target_arch = "wasm32")]
    {
        collections::construct(
            "err",
            vec![Value::Str(
                format!("{}: not supported on wasm32", WHO).into(),
            )],
        )
    }
    #[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
    {
        return Err(
            "aead_aes256_gcm_seal needs the `tls` feature (rebuild the toolchain with --features tls); \
             the zero-dependency core ships without OS crypto linkage"
                .to_string(),
        );
    }
    #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
    {
        let (mut key, mut nonce) = match copy_exact_key_nonce(&args[0], &args[1], WHO) {
            Ok(pair) => pair,
            Err(e) => return collections::construct("err", vec![Value::Str(e.into())]),
        };
        let aad = match read_aead_aad(&args[2], WHO) {
            Ok(a) => a,
            Err(e) => return collections::construct("err", vec![Value::Str(e.into())]),
        };
        let pt = collections::with_byte_slice(&args[3], None, None, WHO, |s| {
            if s.len() > MAX_AEAD_BYTES {
                return Err(format!(
                    "{}: plaintext exceeds {} byte limit",
                    WHO, MAX_AEAD_BYTES
                ));
            }
            Ok(ZeroizeVec(s.to_vec()))
        })?;
        crate::budget::charge_active_budget_bytes(aad.0.len().saturating_add(pt.0.len()))?;
        let sealed = match aead_backend::seal(&mut key.0, &mut nonce.0, &aad.0, &pt.0) {
            Ok(out) => ZeroizeVec(out),
            Err(e) => {
                return collections::construct(
                    "err",
                    vec![Value::Str(format!("{}: {}", WHO, e).into())],
                )
            }
        };
        write_aead_result(args.get(4), sealed, WHO)
    }
}

/// `aead_aes256_gcm_open(key32, nonce12, aad, ct_and_tag, out_buf?)` -> `ok(bytes_or_len) / err(msg)`.
fn n_aead_aes256_gcm_open(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "aead_aes256_gcm_open";
    if !(4..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 4 or 5 arguments (key32, nonce12, aad, ct_and_tag, out_buf?), got {}",
            WHO,
            args.len()
        ));
    }
    #[cfg(target_arch = "wasm32")]
    {
        collections::construct(
            "err",
            vec![Value::Str(
                format!("{}: not supported on wasm32", WHO).into(),
            )],
        )
    }
    #[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
    {
        return Err(
            "aead_aes256_gcm_open needs the `tls` feature (rebuild the toolchain with --features tls); \
             the zero-dependency core ships without OS crypto linkage"
                .to_string(),
        );
    }
    #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
    {
        let (mut key, mut nonce) = match copy_exact_key_nonce(&args[0], &args[1], WHO) {
            Ok(pair) => pair,
            Err(e) => return collections::construct("err", vec![Value::Str(e.into())]),
        };
        let aad = match read_aead_aad(&args[2], WHO) {
            Ok(a) => a,
            Err(e) => return collections::construct("err", vec![Value::Str(e.into())]),
        };
        let ct = collections::with_byte_slice(&args[3], None, None, WHO, |s| {
            if s.len() > MAX_AEAD_BYTES + AEAD_TAG_LEN {
                return Err(format!(
                    "{}: ciphertext+tag exceeds {} byte limit",
                    WHO,
                    MAX_AEAD_BYTES + AEAD_TAG_LEN
                ));
            }
            Ok(ZeroizeVec(s.to_vec()))
        })?;
        if ct.0.len() < AEAD_TAG_LEN {
            return collections::construct(
                "err",
                vec![Value::Str(
                    format!(
                        "{}: ciphertext+tag must be at least {} bytes",
                        WHO, AEAD_TAG_LEN
                    )
                    .into(),
                )],
            );
        }
        crate::budget::charge_active_budget_bytes(aad.0.len().saturating_add(ct.0.len()))?;
        let opened = match aead_backend::open(&mut key.0, &mut nonce.0, &aad.0, &ct.0) {
            Ok(out) => ZeroizeVec(out),
            Err(e) => {
                return collections::construct(
                    "err",
                    vec![Value::Str(format!("{}: {}", WHO, e).into())],
                )
            }
        };
        write_aead_result(args.get(4), opened, WHO)
    }
}

#[cfg(all(test, feature = "tls", not(target_arch = "wasm32")))]
mod aead_tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len() / 2);
        let b = s.as_bytes();
        let mut i = 0;
        while i + 1 < b.len() {
            let hi = (b[i] as char).to_digit(16).unwrap() as u8;
            let lo = (b[i + 1] as char).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    #[test]
    fn nist_sp800_38d_aes256_gcm_kat_vectors() {
        // Test Cases 13, 14, 15, 16 from NIST GCMVS gcmEncryptExtIV256.rsp.
        let cases: &[(&str, &str, &str, &str, &str, &str)] = &[
            // TC 13: empty PT, empty AAD
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                "000000000000000000000000",
                "",
                "",
                "",
                "530f8afbc74536b9a963b4f1c4cb738b",
            ),
            // TC 14: 16B PT, empty AAD
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                "000000000000000000000000",
                "",
                "00000000000000000000000000000000",
                "cea7403d4d606b6e074ec5d3baf39d18",
                "d0d1c8a799996bf0265b98b5d48ab919",
            ),
            // TC 15: 64B PT, empty AAD
            (
                "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308",
                "cafebabefacedbaddecaf888",
                "",
                "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255",
                "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad",
                "b094dac5d93471bdec1a502270e3cc6c",
            ),
            // TC 16: 60B PT, 20B AAD
            (
                "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308",
                "cafebabefacedbaddecaf888",
                "feedfacedeadbeeffeedfacedeadbeefabaddad2",
                "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
                "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
                "76fc6ece0f4e1768cddf8853bb2d551b",
            ),
        ];

        for (idx, &(k_hex, n_hex, aad_hex, pt_hex, ct_hex, tag_hex)) in cases.iter().enumerate() {
            let mut key: [u8; 32] = unhex(k_hex).try_into().unwrap();
            let mut nonce: [u8; 12] = unhex(n_hex).try_into().unwrap();
            let aad = unhex(aad_hex);
            let pt = unhex(pt_hex);
            let mut expected = unhex(ct_hex);
            expected.extend_from_slice(&unhex(tag_hex));

            let sealed = aead_backend::seal(&mut key, &mut nonce, &aad, &pt)
                .unwrap_or_else(|e| panic!("TC{} seal failed: {}", idx + 13, e));
            assert_eq!(sealed, expected, "TC{} ciphertext+tag mismatch", idx + 13);

            let opened = aead_backend::open(&mut key, &mut nonce, &aad, &sealed)
                .unwrap_or_else(|e| panic!("TC{} open failed: {}", idx + 13, e));
            assert_eq!(opened, pt, "TC{} plaintext mismatch", idx + 13);

            // Tamper tag
            let mut bad_tag = sealed.clone();
            bad_tag[sealed.len() - 1] ^= 0x01;
            assert!(
                aead_backend::open(&mut key, &mut nonce, &aad, &bad_tag).is_err(),
                "TC{} tag tamper must fail",
                idx + 13
            );

            // Tamper nonce
            let mut bad_nonce = nonce;
            bad_nonce[0] ^= 0x01;
            assert!(
                aead_backend::open(&mut key, &mut bad_nonce, &aad, &sealed).is_err(),
                "TC{} nonce tamper must fail",
                idx + 13
            );

            if !pt.is_empty() {
                let mut bad_ct = sealed.clone();
                bad_ct[0] ^= 0x01;
                assert!(
                    aead_backend::open(&mut key, &mut nonce, &aad, &bad_ct).is_err(),
                    "TC{} ciphertext tamper must fail",
                    idx + 13
                );
            }
            if !aad.is_empty() {
                let mut bad_aad = aad.clone();
                bad_aad[0] ^= 0x01;
                assert!(
                    aead_backend::open(&mut key, &mut nonce, &bad_aad, &sealed).is_err(),
                    "TC{} aad tamper must fail",
                    idx + 13
                );
            }
        }
    }
}
