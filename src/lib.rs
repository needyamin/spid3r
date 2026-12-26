//! Spid3r library crate: lexer, parser, AST, semantic pass, reference runner
//! (tree-walk), bytecode compiler, virtual machine, scheduler, stdlib, CLI.

#![allow(clippy::mutable_key_type)]

pub mod ast;
pub mod budget;
#[cfg(not(target_arch = "wasm32"))]
pub mod bundle;
#[cfg(not(target_arch = "wasm32"))]
pub mod bundle_fmt;
pub mod cli;
pub mod config;
// `spid3r control` CLI + the shared control-op layer. Not on the wasm target:
// it reads spid3r.ini from disk.
#[cfg(not(target_arch = "wasm32"))]
pub mod control;
pub mod diagnostics;
pub mod doc;
pub mod embed;
pub mod environment;
pub mod fmt;
pub mod icon;
pub mod interpreter;
pub mod lexer;
pub mod logging;
pub mod lower;
pub mod lsp;
pub mod modules;
pub mod oracle;
pub mod parser;
pub mod pkg;
pub mod repl;
pub mod runtime_info;
pub mod sched;
pub mod semantic;
pub mod stdlib;
/// Stdlib sources baked into the binary. Used by the wasm build (no
/// filesystem) and as the last-resort fallback on native targets, so a
/// single-file app that ships `.matrix` source can still `import "semver"`
/// on a machine with no `stdlib/` directory (see [`modules`]).
pub mod stdlib_embed;
pub mod value;
pub mod vm;
pub mod wasm;

// Native backend. `rt` (the extern "C" runtime trampolines the AOT binaries
// link against) has zero dependencies and is always compiled; `ir`/`link`
// need LLVM (inkwell) and are feature-gated behind `native`.
pub mod native;

// GUI layer: run programs in a desktop window with an embedded webview
// (tao + wry). Feature-gated behind `gui`.
#[cfg(feature = "gui")]
pub mod gui;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LANGUAGE_VERSION: &str = "1.7.5";

// Embedding ergonomics: hosts work with `spid3r_lang::Value` (see spid3r_lang::embed).
pub use value::Value;

/// Pinned YamOS Phase-3 SEC-B runtime manifest Ed25519 public key.
pub const YAMOS_RUNTIME_TRUST_PK_HEX: &str =
    "164cde3efee9b183f93e93ff2bd8656943b751ad7184bf80f1aed2264fec0a4c";

#[cfg(not(target_arch = "wasm32"))]
static KEYRING_VERIFY_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// SEC-05: the exact C ABI of an OS keyring verification hook.
///
/// `flags` is currently always `0`; a hook returns `0` when the signature is
/// valid and any non-zero value to reject. The function must be safe to call
/// from any thread for the lifetime of the process.
#[cfg(not(target_arch = "wasm32"))]
pub type KeyringVerifyHook =
    unsafe extern "C" fn(*const u8, usize, *const u8, *const u8, u32) -> i32;

/// ABI version of the typed hook registration (SEC-05).
pub const KEYRING_VERIFY_HOOK_ABI_V1: u32 = 1;

/// Versioned hook descriptor (SEC-05). Pass a pointer to a `'static` instance
/// to [`spid3r_register_keyring_verify_hook_v1`]; the descriptor itself is
/// never mutated after registration.
#[cfg(not(target_arch = "wasm32"))]
#[repr(C)]
pub struct KeyringVerifyHookV1 {
    /// Must be [`KEYRING_VERIFY_HOOK_ABI_V1`].
    pub abi_version: u32,
    /// The typed verification function.
    pub verify: KeyringVerifyHook,
}

#[cfg(not(target_arch = "wasm32"))]
static KEYRING_HOOK_V1: std::sync::atomic::AtomicPtr<KeyringVerifyHookV1> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Register a versioned keyring verification hook (SEC-05).
///
/// Returns `0` on success, or a negative value when `hook` is null or its
/// `abi_version` is not [`KEYRING_VERIFY_HOOK_ABI_V1`]. The descriptor must
/// live for the rest of the process (a `static` in the PAL entry).
///
/// # Safety
/// `hook` must be null or point to a valid, immutable `KeyringVerifyHookV1`
/// whose `verify` field is a valid `KeyringVerifyHook` for the process lifetime.
#[cfg(not(target_arch = "wasm32"))]
#[no_mangle]
pub unsafe extern "C" fn spid3r_register_keyring_verify_hook_v1(
    hook: *const KeyringVerifyHookV1,
) -> i32 {
    if hook.is_null() {
        return -1;
    }
    // SAFETY: the caller guarantees `hook` points to a readable V1 descriptor.
    if unsafe { (*hook).abi_version } != KEYRING_VERIFY_HOOK_ABI_V1 {
        return -2;
    }
    KEYRING_HOOK_V1.store(
        hook as *mut KeyringVerifyHookV1,
        std::sync::atomic::Ordering::Release,
    );
    0
}

/// Legacy registration entry point kept for the YamOS PAL entry
/// (`spid3r_cli_entry.c`). SEC-05: the parameter is a typed function pointer,
/// not a bare integer — the C caller's `uintptr_t` cast is ABI-compatible on
/// the supported targets, and the contract is documented on
/// [`KeyringVerifyHook`]. New callers should prefer
/// [`spid3r_register_keyring_verify_hook_v1`].
///
/// # Safety
/// `hook` must be null or a valid `KeyringVerifyHook` for the process lifetime.
#[cfg(not(target_arch = "wasm32"))]
#[no_mangle]
pub unsafe extern "C" fn spid3r_set_keyring_verify_hook(hook: Option<KeyringVerifyHook>) {
    let raw = hook.map_or(0, |f| f as usize);
    KEYRING_VERIFY_HOOK.store(raw, std::sync::atomic::Ordering::Release);
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_ed25519_with_os_hook(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let v1 = KEYRING_HOOK_V1.load(std::sync::atomic::Ordering::Acquire);
    if !v1.is_null() {
        // SAFETY: only a validated, `'static` `KeyringVerifyHookV1` pointer is
        // stored in `KEYRING_HOOK_V1` (see `spid3r_register_keyring_verify_hook_v1`).
        let hook = unsafe { &*v1 };
        // SAFETY: `msg`, `sig` (64B), and `pk` (32B) remain valid for the synchronous FFI call.
        let rc = unsafe { (hook.verify)(msg.as_ptr(), msg.len(), sig.as_ptr(), pk.as_ptr(), 0) };
        return rc == 0;
    }
    let ptr = KEYRING_VERIFY_HOOK.load(std::sync::atomic::Ordering::Acquire);
    if ptr != 0 {
        // SAFETY: the only writer is `spid3r_set_keyring_verify_hook`, whose
        // typed `Option<KeyringVerifyHook>` parameter guarantees that `ptr` is
        // a valid `KeyringVerifyHook` for the process lifetime.
        let hook_fn: KeyringVerifyHook = unsafe { std::mem::transmute(ptr) };
        // SAFETY: `msg`, `sig` (64B), and `pk` (32B) remain valid for the synchronous FFI call.
        let rc = unsafe { hook_fn(msg.as_ptr(), msg.len(), sig.as_ptr(), pk.as_ptr(), 0) };
        return rc == 0;
    }
    crate::pkg::ed25519::verify(pk, msg, sig)
}

#[cfg(target_arch = "wasm32")]
pub fn verify_ed25519_with_os_hook(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    crate::pkg::ed25519::verify(pk, msg, sig)
}

/// C-ABI multicall CLI entrypoint used by standalone native OS ports (such as YamOS
/// `/usr/bin/spid3r` and `/usr/bin/spvm`). Dispatches `spid3r`, `spvm`, `yamc`,
/// `yamcvm`, and `spkg` via `argv[0]`.
///
/// # Safety
/// `argv` must be either null or a valid pointer to at least `argc` readable
/// NUL-terminated C string pointers valid for the duration of this call.
#[cfg(not(target_arch = "wasm32"))]
#[no_mangle]
pub unsafe extern "C" fn spid3r_cli_main(
    argc: std::ffi::c_int,
    argv: *const *const std::ffi::c_char,
) -> std::ffi::c_int {
    crate::value::enter_single_thread_process();
    let mut args = Vec::with_capacity(argc.max(0) as usize);
    if !argv.is_null() && argc > 0 {
        for i in 0..(argc as isize) {
            let p = *argv.offset(i);
            if p.is_null() {
                break;
            }
            let s = std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
            args.push(s);
        }
    }
    let code = crate::cli::run(args);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    code
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod keyring_hook_tests {
    use super::*;

    /// SEC-05: the versioned registration validates null pointers and the ABI
    /// version before any hook can be called.
    #[test]
    fn sec05_versioned_hook_registration_rejects_bad_descriptors() {
        // SAFETY: null pointer triggers immediate `-1` rejection in test without dereferencing.
        let rc = unsafe { spid3r_register_keyring_verify_hook_v1(std::ptr::null()) };
        assert_eq!(rc, -1);
        unsafe extern "C" fn dummy_verify(
            _: *const u8,
            _: usize,
            _: *const u8,
            _: *const u8,
            _: u32,
        ) -> i32 {
            0
        }
        let bad = KeyringVerifyHookV1 {
            abi_version: KEYRING_VERIFY_HOOK_ABI_V1 + 1,
            verify: dummy_verify,
        };
        // SAFETY: `bad` is a valid stack-allocated `KeyringVerifyHookV1` descriptor.
        let rc = unsafe { spid3r_register_keyring_verify_hook_v1(&bad) };
        assert_eq!(rc, -2);
    }
}
