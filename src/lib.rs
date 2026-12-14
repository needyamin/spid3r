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
pub const LANGUAGE_VERSION: &str = "1.7.1";

// Embedding ergonomics: hosts work with `spid3r_lang::Value` (see spid3r_lang::embed).
pub use value::Value;

/// Pinned YamOS Phase-3 SEC-B runtime manifest Ed25519 public key.
pub const YAMOS_RUNTIME_TRUST_PK_HEX: &str =
    "164cde3efee9b183f93e93ff2bd8656943b751ad7184bf80f1aed2264fec0a4c";

#[cfg(not(target_arch = "wasm32"))]
static KEYRING_VERIFY_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(not(target_arch = "wasm32"))]
#[no_mangle]
pub extern "C" fn spid3r_set_keyring_verify_hook(hook: usize) {
    KEYRING_VERIFY_HOOK.store(hook, std::sync::atomic::Ordering::Release);
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_ed25519_with_os_hook(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let ptr = KEYRING_VERIFY_HOOK.load(std::sync::atomic::Ordering::Acquire);
    if ptr != 0 {
        type KeyringVerifyHook =
            unsafe extern "C" fn(*const u8, usize, *const u8, *const u8, u32) -> i32;
        // SAFETY: Registered once at process startup by YamOS PAL entry to delegate
        // Ed25519 verification into `SYS_KEYRING_VERIFY` for `[SEC-AUDIT]` logging.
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
