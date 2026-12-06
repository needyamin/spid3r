//! WebAssembly & In-Browser execution runtime for Spid3r.
//!
//! Provides zero-dependency, C-ABI and Rust APIs to check, evaluate, and
//! format Spid3r programs in browser environments, Node.js, Deno, or Workers.

use crate::fmt;
use crate::interpreter::{Flow, Interp};
use crate::modules;
use crate::parser;
use crate::semantic;
use crate::stdlib;
use crate::value::{display_value, Value};
use crate::vm::Vm;
use crate::{LANGUAGE_VERSION, VERSION};
use std::cell::RefCell;
use std::sync::Arc;

/// Escape a string for JSON output without external crates.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Version information as a JSON string.
pub fn spid3r_version_json() -> String {
    format!(
        "{{\"version\":\"{}\",\"language_version\":\"{}\"}}",
        json_escape(VERSION),
        json_escape(LANGUAGE_VERSION)
    )
}

/// Lex, parse, and semantic check source code without executing.
pub fn spid3r_check_json(src: &str) -> String {
    let file_id: Arc<str> = Arc::from("<browser>");
    let program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            return format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{}}}",
                d.phase,
                json_escape(&d.message),
                line,
                col
            );
        }
    };

    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });

    if let Err(d) = semantic::check_file(&program, has_main, "<browser>") {
        let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
        let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
        return format!(
            "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{}}}",
            d.phase,
            json_escape(&d.message),
            line,
            col
        );
    }

    "{\"ok\":true}".to_string()
}

/// Run a program on the tree interpreter or bytecode VM and capture output.
pub fn spid3r_eval_json(src: &str, engine: &str) -> String {
    stdlib::start_capture();
    let file_id: Arc<str> = Arc::from("<browser>");

    let mut program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let stdout = stdlib::take_capture();
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            return format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                line,
                col,
                json_escape(&stdout)
            );
        }
    };

    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });
    if !has_main {
        let sp = crate::diagnostics::Span::new(file_id.clone(), 0, 0, 0);
        program
            .stmts
            .push(crate::ast::Stmt::Fn(Box::new(crate::ast::FnProto {
                vis: crate::ast::Vis::Private,
                is_async: false,
                is_extern: false,
                is_variadic: false,
                name: Some("main".to_string()),
                params: Vec::new(),
                ret: None,
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                body: crate::ast::Block {
                    stmts: Vec::new(),
                    span: sp.clone(),
                },
                span: sp,
            })));
    }

    if let Err(d) = semantic::check_file(&program, true, "<browser>") {
        let stdout = stdlib::take_capture();
        let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
        let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
        return format!(
            "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\"}}",
            d.phase,
            json_escape(&d.message),
            line,
            col,
            json_escape(&stdout)
        );
    }

    let dirs = modules::default_module_dirs();
    let result = if engine == "vm" {
        let mut vm = Vm::new(file_id, dirs);
        vm.run_program(&program)
    } else {
        let interp = Interp::new(file_id, dirs);
        interp.run_program_inline(&program)
    };

    let stdout = stdlib::take_capture();
    match result {
        Ok(code) => {
            format!(
                "{{\"ok\":true,\"exit_code\":{},\"stdout\":\"{}\"}}",
                code,
                json_escape(&stdout)
            )
        }
        Err(d) => {
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            let thrown_str = d.thrown.as_ref().map(display_value).unwrap_or_default();
            format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"thrown\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                json_escape(&thrown_str),
                line,
                col,
                json_escape(&stdout)
            )
        }
    }
}

/// Format source code canonically.
pub fn spid3r_format_json(src: &str) -> String {
    let file_id: Arc<str> = Arc::from("<browser>");
    match fmt::format_source(src, &file_id) {
        Ok(formatted) => {
            format!("{{\"ok\":true,\"code\":\"{}\"}}", json_escape(&formatted))
        }
        Err(d) => {
            format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&d.message))
        }
    }
}

/// Register an in-memory module so `import "<name>"` resolves in WASM/browser runs.
pub fn spid3r_register_module_json(name: &str, src: &str) -> String {
    if name.trim().is_empty() {
        return "{\"ok\":false,\"error\":\"module name must not be empty\"}".to_string();
    }
    modules::register_virtual_module(name, src);
    "{\"ok\":true}".to_string()
}

/// Clear all registered in-memory virtual modules.
pub fn spid3r_clear_modules_json() -> String {
    modules::clear_virtual_modules();
    "{\"ok\":true}".to_string()
}

struct WasmSession {
    engine: String,
    interp: Option<Interp>,
    vm: Option<Vm>,
    known: Vec<String>,
}

impl WasmSession {
    fn new(engine: &str) -> Self {
        let file_id: Arc<str> = Arc::from("<browser>");
        let dirs = modules::default_module_dirs();
        if engine == "vm" {
            Self {
                engine: "vm".to_string(),
                interp: None,
                vm: Some(Vm::new(file_id, dirs)),
                known: Vec::new(),
            }
        } else {
            Self {
                engine: "tree".to_string(),
                interp: Some(Interp::new(file_id, dirs)),
                vm: None,
                known: Vec::new(),
            }
        }
    }
}

thread_local! {
    static WASM_SESSION: RefCell<Option<WasmSession>> = const { RefCell::new(None) };
}

/// Evaluate Spid3r source in a persistent browser session (preserving top-level
/// bindings, functions, and imports across calls).
pub fn spid3r_session_eval_json(src: &str, engine: &str) -> String {
    stdlib::start_capture();
    let file_id: Arc<str> = Arc::from("<browser>");
    let program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let stdout = stdlib::take_capture();
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            return format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                line,
                col,
                json_escape(&stdout)
            );
        }
    };
    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });
    let norm_engine = if engine == "vm" { "vm" } else { "tree" };

    let result: Result<i32, crate::diagnostics::Diagnostic> = WASM_SESSION.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_none_or(|s| s.engine != norm_engine) {
            *slot = Some(WasmSession::new(norm_engine));
        }
        let sess = slot.as_mut().unwrap();
        semantic::check_repl_in(&program, &sess.known, "<browser>")?;
        let code = if let Some(vm) = sess.vm.as_mut() {
            vm.run_chunk(&program, has_main)?
        } else if let Some(interp) = sess.interp.as_ref() {
            let lowered = crate::lower::lower(&program);
            let env = interp.globals.clone();
            for stmt in &lowered.as_ref().stmts {
                match interp.exec_stmt(stmt, &env) {
                    Flow::Value(_) | Flow::Return(_) => {}
                    Flow::Error(d) | Flow::Fatal(d) => return Err(*d),
                    other => return Err(interp.invalid_flow(&other, stmt.span())),
                }
            }
            if has_main {
                if let Some(Value::Function(fd)) = crate::environment::get(&interp.globals, "main")
                {
                    let sp = crate::diagnostics::Span::new(file_id.clone(), 0, 0, 0);
                    match interp.call_function(&fd, Vec::new(), &sp) {
                        Ok(Value::Int(i)) => i as i32,
                        Ok(_) => 0,
                        Err(Flow::Return(Value::Int(i))) => i as i32,
                        Err(Flow::Return(_)) => 0,
                        Err(Flow::Error(d)) | Err(Flow::Fatal(d)) => return Err(*d),
                        Err(_) => 0,
                    }
                } else {
                    0
                }
            } else {
                0
            }
        } else {
            0
        };
        for name in semantic::declared_names(&program) {
            if !sess.known.contains(&name) {
                sess.known.push(name);
            }
        }
        Ok(code)
    });

    let stdout = stdlib::take_capture();
    match result {
        Ok(code) => format!(
            "{{\"ok\":true,\"exit_code\":{},\"stdout\":\"{}\"}}",
            code,
            json_escape(&stdout)
        ),
        Err(d) => {
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            let thrown_str = d.thrown.as_ref().map(display_value).unwrap_or_default();
            format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"thrown\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                json_escape(&thrown_str),
                line,
                col,
                json_escape(&stdout)
            )
        }
    }
}

/// Reset the persistent WASM session state.
pub fn spid3r_session_reset_json() -> String {
    WASM_SESSION.with(|cell| {
        *cell.borrow_mut() = None;
    });
    "{\"ok\":true}".to_string()
}

// ---------------------------------------------------------------- C-ABI API
// Zero-dependency C-ABI interface for WebAssembly:
// All returned buffers are prepended with a 4-byte little-endian length.

fn alloc_payload(json: String) -> *mut u8 {
    let bytes = json.into_bytes();
    let len = bytes.len() as u32;
    let mut buf = Vec::with_capacity(4 + bytes.len());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&bytes);
    // `into_boxed_slice` is the one constructor that guarantees capacity ==
    // len, which is what makes the matching `spid3r_wasm_free` sound.
    let boxed = buf.into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

#[no_mangle]
pub extern "C" fn spid3r_wasm_alloc(len: usize) -> *mut u8 {
    // Same exact-capacity guarantee as `alloc_payload`: the buffer is freed by
    // `spid3r_wasm_free` as a boxed slice of exactly `len` bytes.
    let boxed = vec![0u8; len].into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

/// Free a heap-allocated buffer previously allocated by `spid3r_wasm_alloc` or returned by a WebAssembly entrypoint.
///
/// # Safety
/// `ptr` must point to a buffer allocated by **this** module and `len` must be
/// the **exact** length that was allocated — a mismatch is undefined behaviour
/// (it rebuilds a `Box<[u8]>` with a different layout), so a host must not
/// guess. The two shapes are:
///
/// * a buffer returned by an entrypoint — `4 + payload_len`, where the first
///   four bytes are the little-endian payload length, so
///   `len = 4 + u32::from_le_bytes(ptr[0..4])`;
/// * a buffer from `spid3r_wasm_alloc(len)` — exactly the `len` that was
///   requested, which the host already knows because it asked for it.
///
/// ```js
/// const len = new DataView(memory.buffer).getUint32(ptr, true); // payload
/// const text = new TextDecoder().decode(new Uint8Array(memory.buffer, ptr + 4, len));
/// exports.spid3r_wasm_free(ptr, 4 + len);
/// ```
///
/// `web/spid3r.js` is the reference implementation of this contract. A
/// null pointer or a zero length is a no-op.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        // Rebuild the boxed slice exactly as allocated. Both allocation
        // paths go through `into_boxed_slice`, so the layout (align 1,
        // size `len`) always matches and the deallocation is sound.
        // `slice_from_raw_parts_mut` yields the `*mut [u8]` fat pointer
        // directly, so `Box::from_raw` rebuilds the very same `Box<[u8]>`.
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
    }
}

/// Evaluate Spid3r source code and return a pointer to JSON results.
///
/// # Safety
/// `src_ptr` must point to `src_len` readable bytes and `eng_ptr` to `eng_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_eval(
    src_ptr: *const u8,
    src_len: usize,
    eng_ptr: *const u8,
    eng_len: usize,
) -> *mut u8 {
    let src = if src_ptr.is_null() || src_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(src_ptr, src_len)).unwrap_or("")
    };
    let eng = if eng_ptr.is_null() || eng_len == 0 {
        "tree"
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(eng_ptr, eng_len)).unwrap_or("tree")
    };
    alloc_payload(spid3r_eval_json(src, eng))
}

/// Check Spid3r source code for syntax and semantic errors.
///
/// # Safety
/// `src_ptr` must point to `src_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_check(src_ptr: *const u8, src_len: usize) -> *mut u8 {
    let src = if src_ptr.is_null() || src_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(src_ptr, src_len)).unwrap_or("")
    };
    alloc_payload(spid3r_check_json(src))
}

/// Format Spid3r source code canonically.
///
/// # Safety
/// `src_ptr` must point to `src_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_format(src_ptr: *const u8, src_len: usize) -> *mut u8 {
    let src = if src_ptr.is_null() || src_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(src_ptr, src_len)).unwrap_or("")
    };
    alloc_payload(spid3r_format_json(src))
}

#[no_mangle]
pub extern "C" fn spid3r_wasm_version() -> *mut u8 {
    alloc_payload(spid3r_version_json())
}

/// Register an in-memory virtual module for `import "<name>"`.
///
/// # Safety
/// `name_ptr` must point to `name_len` readable bytes and `src_ptr` to `src_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_register_module(
    name_ptr: *const u8,
    name_len: usize,
    src_ptr: *const u8,
    src_len: usize,
) -> *mut u8 {
    let name = if name_ptr.is_null() || name_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(name_ptr, name_len)).unwrap_or("")
    };
    let src = if src_ptr.is_null() || src_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(src_ptr, src_len)).unwrap_or("")
    };
    alloc_payload(spid3r_register_module_json(name, src))
}

#[no_mangle]
pub extern "C" fn spid3r_wasm_clear_modules() -> *mut u8 {
    alloc_payload(spid3r_clear_modules_json())
}

/// Evaluate Spid3r source in the persistent WASM session.
///
/// # Safety
/// `src_ptr` must point to `src_len` readable bytes and `eng_ptr` to `eng_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_session_eval(
    src_ptr: *const u8,
    src_len: usize,
    eng_ptr: *const u8,
    eng_len: usize,
) -> *mut u8 {
    let src = if src_ptr.is_null() || src_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(src_ptr, src_len)).unwrap_or("")
    };
    let eng = if eng_ptr.is_null() || eng_len == 0 {
        "tree"
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(eng_ptr, eng_len)).unwrap_or("tree")
    };
    alloc_payload(spid3r_session_eval_json(src, eng))
}

#[no_mangle]
pub extern "C" fn spid3r_wasm_session_reset() -> *mut u8 {
    alloc_payload(spid3r_session_reset_json())
}

/// Seed the wall-clock epoch time (milliseconds since 1970-01-01T00:00:00Z,
/// e.g. JavaScript `Date.now()`) for `unix_time()` and `unix_ms()` in WASM.
#[no_mangle]
pub extern "C" fn spid3r_wasm_set_epoch_ms(ms: f64) {
    #[cfg(target_arch = "wasm32")]
    {
        if ms.is_finite() {
            crate::stdlib::datetime::set_wasm_epoch_ms(ms as i64);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ms;
    }
}
