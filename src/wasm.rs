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
use crate::value::{display_value, NativeCtx, NativeFn, Value};
use crate::vm::Vm;
use crate::{LANGUAGE_VERSION, VERSION};
use std::cell::RefCell;
use std::collections::VecDeque;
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

fn format_wasm_diag(d: &crate::diagnostics::Diagnostic, severity: &str) -> String {
    let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
    let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
    let len = d.span.as_ref().map(|s| s.len).unwrap_or(0);
    let code = format!("\"{}\"", json_escape(d.code()));
    let help = d
        .help()
        .map(|h| format!("\"{}\"", json_escape(h)))
        .unwrap_or_else(|| "null".to_string());
    let fix = d
        .fix()
        .map(|f| {
            format!(
                "{{\"title\":\"{}\",\"replacement\":\"{}\",\"line\":{},\"col\":{},\"len\":{}}}",
                json_escape(&f.title),
                json_escape(&f.replacement),
                f.span.line,
                f.span.col,
                f.span.len
            )
        })
        .unwrap_or_else(|| "null".to_string());
    format!(
        "{{\"severity\":\"{}\",\"phase\":\"{:?}\",\"code\":{},\"message\":\"{}\",\"line\":{},\"col\":{},\"len\":{},\"help\":{},\"fix\":{}}}",
        severity,
        d.phase,
        code,
        json_escape(&d.message),
        line,
        col,
        len,
        help,
        fix
    )
}

/// Lex, parse, and semantic check source code without executing.
/// Emits multi-diagnostic `diagnostics` and `warnings` arrays (with full spans,
/// `help`, and structured `fix` FixIts) while preserving top-level `ok`,
/// `phase`, `error`, `line`, `col` fields for backwards compatibility (`p4_t3`).
pub fn spid3r_check_json(src: &str) -> String {
    let file_id: Arc<str> = Arc::from("<browser>");
    let program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            let diag_json = format_wasm_diag(&d, "error");
            return format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"diagnostics\":[{}],\"warnings\":[]}}",
                d.phase,
                json_escape(&d.message),
                line,
                col,
                diag_json
            );
        }
    };

    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });

    match semantic::check_file_collect(&program, has_main, "<browser>") {
        Ok(warnings) => {
            let w_items: Vec<String> = warnings
                .iter()
                .map(|w| format_wasm_diag(w, "warning"))
                .collect();
            format!(
                "{{\"ok\":true,\"diagnostics\":[],\"warnings\":[{}]}}",
                w_items.join(",")
            )
        }
        Err(errors) => {
            let first = errors.first();
            let phase = first
                .map(|d| format!("{:?}", d.phase))
                .unwrap_or_else(|| "Semantic".to_string());
            let err_msg = first.map(|d| d.message.as_str()).unwrap_or("check failed");
            let line = first
                .and_then(|d| d.span.as_ref())
                .map(|s| s.line)
                .unwrap_or(0);
            let col = first
                .and_then(|d| d.span.as_ref())
                .map(|s| s.col)
                .unwrap_or(0);
            let d_items: Vec<String> = errors
                .iter()
                .map(|d| format_wasm_diag(d, "error"))
                .collect();
            format!(
                "{{\"ok\":false,\"phase\":\"{}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"diagnostics\":[{}],\"warnings\":[]}}",
                phase,
                json_escape(err_msg),
                line,
                col,
                d_items.join(",")
            )
        }
    }
}

/// Run a program on the tree interpreter or bytecode VM and capture output.
pub fn spid3r_eval_json(src: &str, engine: &str) -> String {
    stdlib::start_capture_split();
    let file_id: Arc<str> = Arc::from("<browser>");

    let program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let (stdout, stderr) = stdlib::take_capture_split();
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            return format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\",\"stderr\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                line,
                col,
                json_escape(&stdout),
                json_escape(&stderr)
            );
        }
    };

    if let Err(d) = semantic::check_file(&program, true, "<browser>") {
        let (stdout, stderr) = stdlib::take_capture_split();
        let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
        let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
        return format!(
            "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\",\"stderr\":\"{}\"}}",
            d.phase,
            json_escape(&d.message),
            line,
            col,
            json_escape(&stdout),
            json_escape(&stderr)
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

    let (stdout, stderr) = stdlib::take_capture_split();
    match result {
        Ok(code) => {
            format!(
                "{{\"ok\":true,\"exit_code\":{},\"stdout\":\"{}\",\"stderr\":\"{}\"}}",
                code,
                json_escape(&stdout),
                json_escape(&stderr)
            )
        }
        Err(d) => {
            let line = d.span.as_ref().map(|s| s.line).unwrap_or(0);
            let col = d.span.as_ref().map(|s| s.col).unwrap_or(0);
            let thrown_str = d.thrown.as_ref().map(display_value).unwrap_or_default();
            format!(
                "{{\"ok\":false,\"phase\":\"{:?}\",\"error\":\"{}\",\"thrown\":\"{}\",\"line\":{},\"col\":{},\"stdout\":\"{}\",\"stderr\":\"{}\"}}",
                d.phase,
                json_escape(&d.message),
                json_escape(&thrown_str),
                line,
                col,
                json_escape(&stdout),
                json_escape(&stderr)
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

struct WasmGuiState {
    out_js: VecDeque<String>,
    title: Option<String>,
    theme: Option<String>,
    handlers: Vec<(String, Value, usize)>,
    ipc_handlers: Vec<(String, Value)>,
    inbound: VecDeque<(String, String)>,
}

impl WasmGuiState {
    const fn new() -> Self {
        Self {
            out_js: VecDeque::new(),
            title: None,
            theme: None,
            handlers: Vec::new(),
            ipc_handlers: Vec::new(),
            inbound: VecDeque::new(),
        }
    }

    fn reset(&mut self) {
        self.out_js.clear();
        self.title = None;
        self.theme = None;
        self.handlers.clear();
        self.ipc_handlers.clear();
        self.inbound.clear();
    }
}

thread_local! {
    static WASM_SESSION: RefCell<Option<WasmSession>> = const { RefCell::new(None) };
    static WASM_GUI: RefCell<WasmGuiState> = const { RefCell::new(WasmGuiState::new()) };
}

fn wasm_json_quote(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

fn wasm_callable_arity(v: &Value) -> Option<usize> {
    match v {
        Value::Function(f) => Some(f.proto.params.len()),
        Value::VFunc(f) => Some(f.arity),
        Value::Native(_) | Value::NativeClosure(_) | Value::Class(_) | Value::VClass(_) => Some(2),
        _ => None,
    }
}

fn w_gui_eval(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("gui_eval expects 1 argument, got {}", args.len()));
    }
    let Value::Str(js) = &args[0] else {
        return Err("gui_eval expects a string".to_string());
    };
    WASM_GUI.with(|g| g.borrow_mut().out_js.push_back(js.to_string()));
    Ok(Value::Null)
}

fn w_gui_set_html(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "gui_set_html expects 1 argument, got {}",
            args.len()
        ));
    }
    let Value::Str(html) = &args[0] else {
        return Err("gui_set_html expects a string".to_string());
    };
    let stmt = format!(
        "var __r=document.getElementById('spid3r-root');if(__r)__r.innerHTML={};",
        wasm_json_quote(html)
    );
    WASM_GUI.with(|g| g.borrow_mut().out_js.push_back(stmt));
    Ok(Value::Null)
}

fn w_gui_title(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("gui_title expects 1 argument, got {}", args.len()));
    }
    let Value::Str(t) = &args[0] else {
        return Err("gui_title expects a string".to_string());
    };
    let stmt = format!("document.title={};", wasm_json_quote(t));
    WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        st.title = Some(t.to_string());
        st.out_js.push_back(stmt);
    });
    Ok(Value::Null)
}

fn w_gui_theme(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("gui_theme expects 1 argument, got {}", args.len()));
    }
    let Value::Str(mode) = &args[0] else {
        return Err("gui_theme expects a string".to_string());
    };
    let norm = mode.trim().to_ascii_lowercase();
    let stmt = format!(
        "document.documentElement.dataset.theme={};",
        wasm_json_quote(&norm)
    );
    WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        st.theme = Some(norm);
        st.out_js.push_back(stmt);
    });
    Ok(Value::Null)
}

fn w_gui_on(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("gui_on expects 2 arguments, got {}", args.len()));
    }
    let Value::Str(event) = &args[0] else {
        return Err("gui_on expects an event name string".to_string());
    };
    let Some(arity) = wasm_callable_arity(&args[1]) else {
        return Err("gui_on expects a callable handler".to_string());
    };
    WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        st.handlers.retain(|(e, _, _)| e != event.as_ref());
        st.handlers
            .push((event.to_string(), args[1].clone(), arity));
    });
    Ok(Value::Null)
}

fn w_gui_emit(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "gui_emit expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let Value::Str(event) = &args[0] else {
        return Err("gui_emit expects an event name string".to_string());
    };
    let payload = if args.len() == 2 {
        match &args[1] {
            Value::Str(s) => s.to_string(),
            other => stdlib::json_write_text(other).unwrap_or_else(|_| display_value(other)),
        }
    } else {
        String::new()
    };
    WASM_GUI.with(|g| {
        g.borrow_mut()
            .inbound
            .push_back((event.to_string(), payload));
    });
    Ok(Value::Null)
}

fn w_gui_ipc_handle(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "gui_ipc_handle expects 2 arguments, got {}",
            args.len()
        ));
    }
    let Value::Str(method) = &args[0] else {
        return Err("gui_ipc_handle expects a method name string".to_string());
    };
    if wasm_callable_arity(&args[1]).is_none() {
        return Err("gui_ipc_handle expects a callable handler".to_string());
    }
    WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        st.ipc_handlers.retain(|(m, _)| m != method.as_ref());
        st.ipc_handlers.push((method.to_string(), args[1].clone()));
    });
    Ok(Value::Null)
}

fn w_gui_send(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("gui_send expects 2 arguments, got {}", args.len()));
    }
    let Value::Str(event) = &args[0] else {
        return Err("gui_send expects an event name string".to_string());
    };
    let json = stdlib::json_write_text(&args[1])?;
    let escaped = json
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let stmt = format!(
        "window.spid3r.__dispatch({},{});",
        wasm_json_quote(event),
        escaped
    );
    WASM_GUI.with(|g| g.borrow_mut().out_js.push_back(stmt));
    Ok(Value::Null)
}

fn w_gui_ipc_handle_async(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "gui_ipc_handle_async expects 2 arguments, got {}",
            args.len()
        ));
    }
    let Value::Str(method) = &args[0] else {
        return Err("gui_ipc_handle_async expects a method name string".to_string());
    };
    if wasm_callable_arity(&args[1]).is_none() {
        return Err("gui_ipc_handle_async expects a callable handler".to_string());
    }
    WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        st.ipc_handlers.retain(|(m, _)| m != method.as_ref());
        st.ipc_handlers.push((method.to_string(), args[1].clone()));
    });
    Ok(Value::Null)
}

fn w_gui_ipc_settle(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "gui_ipc helper expects 2 arguments, got {}",
            args.len()
        ));
    }
    let Value::Int(_) = &args[0] else {
        return Err("gui_ipc helper expects an integer req_id".to_string());
    };
    Ok(Value::Bool(false))
}

fn w_gui_blob_put(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "gui_blob_put expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    if !matches!(&args[0], Value::Bytes(_) | Value::Str(_)) {
        return Err("gui_blob_put expects bytes or string".to_string());
    }
    if args.len() == 2 && !matches!(&args[1], Value::Null | Value::Str(_)) {
        return Err("gui_blob_put expects mime string".to_string());
    }
    crate::value::collections::construct(
        "err",
        vec![Value::Str("gui_blob_put: not supported on wasm32".into())],
    )
}

fn w_gui_blob_delete(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "gui_blob_delete expects 1 argument, got {}",
            args.len()
        ));
    }
    let Value::Str(_) = &args[0] else {
        return Err("gui_blob_delete expects a string".to_string());
    };
    crate::value::collections::construct(
        "err",
        vec![Value::Str(
            "gui_blob_delete: not supported on wasm32".into(),
        )],
    )
}

fn w_gui_noop(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Ok(Value::Null)
}

const WASM_GUI_NATIVES: &[stdlib::NativeDef] = &[
    ("gui_eval", w_gui_eval),
    ("gui_set_html", w_gui_set_html),
    ("gui_on", w_gui_on),
    ("gui_emit", w_gui_emit),
    ("gui_title", w_gui_title),
    ("gui_theme", w_gui_theme),
    ("gui_ipc_handle", w_gui_ipc_handle),
    ("gui_ipc_handle_async", w_gui_ipc_handle_async),
    ("gui_ipc_reply", w_gui_ipc_settle),
    ("gui_ipc_reject", w_gui_ipc_settle),
    ("gui_send", w_gui_send),
    ("gui_blob_put", w_gui_blob_put),
    ("gui_blob_delete", w_gui_blob_delete),
    ("gui_icon", w_gui_noop),
    ("gui_size", w_gui_noop),
    ("gui_min_size", w_gui_noop),
    ("gui_maximize", w_gui_noop),
    ("gui_fullscreen", w_gui_noop),
    ("gui_resizable", w_gui_noop),
    ("gui_decorations", w_gui_noop),
    ("gui_bg_color", w_gui_noop),
    ("gui_devtools", w_gui_noop),
    ("gui_cancel_close", w_gui_noop),
    ("gui_close", w_gui_noop),
    ("gui_minimize", w_gui_noop),
    ("gui_position", w_gui_noop),
    ("gui_center", w_gui_noop),
    ("gui_always_on_top", w_gui_noop),
];

fn install_wasm_gui_vm(vm: &mut Vm) {
    vm.define_natives(WASM_GUI_NATIVES);
}

fn install_wasm_gui_interp(interp: &Interp) {
    for &(name, func) in WASM_GUI_NATIVES {
        crate::environment::define(
            &interp.globals,
            name,
            Value::Native(Arc::new(NativeFn { name, func })),
        );
    }
}

fn format_wasm_gui_envelope(ok: bool, exit_code: i32, stdout: &str, err: Option<&str>) -> String {
    let (js_list, title, theme) = WASM_GUI.with(|g| {
        let mut st = g.borrow_mut();
        let js: Vec<String> = st.out_js.drain(..).collect();
        (js, st.title.clone(), st.theme.clone())
    });
    let mut js_arr = String::from("[");
    for (i, snippet) in js_list.iter().enumerate() {
        if i > 0 {
            js_arr.push(',');
        }
        js_arr.push_str(&wasm_json_quote(snippet));
    }
    js_arr.push(']');
    let title_json = title
        .as_deref()
        .map(wasm_json_quote)
        .unwrap_or_else(|| "null".to_string());
    let theme_json = theme
        .as_deref()
        .map(wasm_json_quote)
        .unwrap_or_else(|| "null".to_string());
    if let Some(e) = err {
        format!(
            "{{\"ok\":false,\"exit_code\":{},\"error\":\"{}\",\"stdout\":\"{}\",\"js\":{},\"title\":{},\"theme\":{}}}",
            exit_code,
            json_escape(e),
            json_escape(stdout),
            js_arr,
            title_json,
            theme_json
        )
    } else {
        format!(
            "{{\"ok\":{},\"exit_code\":{},\"stdout\":\"{}\",\"js\":{},\"title\":{},\"theme\":{}}}",
            ok,
            exit_code,
            json_escape(stdout),
            js_arr,
            title_json,
            theme_json
        )
    }
}

fn dispatch_wasm_gui_events(sess: &mut WasmSession) -> Result<(), String> {
    let sp = crate::diagnostics::Span::new(Arc::from("<browser>"), 0, 0, 0);
    for _ in 0..128 {
        let queued: Vec<(String, String)> =
            WASM_GUI.with(|g| g.borrow_mut().inbound.drain(..).collect());
        if queued.is_empty() {
            break;
        }
        for (event, payload) in queued {
            let entry = WASM_GUI.with(|g| {
                g.borrow()
                    .handlers
                    .iter()
                    .find(|(e, _, _)| e == &event)
                    .map(|(_, h, ar)| (h.clone(), *ar))
            });
            let Some((handler, arity)) = entry else {
                continue;
            };
            let args = if arity == 1 {
                vec![Value::Str(payload.into())]
            } else {
                vec![Value::Str(event.into()), Value::Str(payload.into())]
            };
            if let Some(vm) = sess.vm.as_mut() {
                vm.call_value_diag(&handler, args).map_err(|d| d.message)?;
            } else if let Some(interp) = sess.interp.as_ref() {
                match interp.call_value(handler, args, &sp) {
                    Ok(_) => {}
                    Err(Flow::Error(d)) | Err(Flow::Fatal(d)) => return Err(d.message),
                    Err(_) => {}
                }
            }
        }
    }
    Ok(())
}

/// Start a browser GUI app from `.matrix` source in the active WASM session.
pub fn spid3r_gui_start_json(src: &str, engine: &str) -> String {
    stdlib::start_capture();
    WASM_GUI.with(|g| g.borrow_mut().reset());
    let file_id: Arc<str> = Arc::from("<browser>");
    let program = match parser::parse_file(src, file_id.clone()) {
        Ok(p) => p,
        Err(d) => {
            let stdout = stdlib::take_capture();
            return format_wasm_gui_envelope(false, 1, &stdout, Some(&d.message));
        }
    };
    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });
    let gui_ext = semantic::Externals {
        names: crate::stdlib::GUI_NATIVE_NAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        module_dirs: Vec::new(),
        strict_types: false,
    };
    if let Err(d) = semantic::check_file_with(&program, has_main, "<browser>", &gui_ext) {
        let stdout = stdlib::take_capture();
        return format_wasm_gui_envelope(false, 1, &stdout, Some(&d.message));
    }
    let norm_engine = if engine == "tree" { "tree" } else { "vm" };
    let res: Result<i32, String> = WASM_SESSION.with(|cell| {
        let mut sess = WasmSession::new(norm_engine);
        let code = if let Some(vm) = sess.vm.as_mut() {
            install_wasm_gui_vm(vm);
            vm.run_program(&program).map_err(|d| d.message)?
        } else if let Some(interp) = sess.interp.as_ref() {
            install_wasm_gui_interp(interp);
            interp.run_program_inline(&program).map_err(|d| d.message)?
        } else {
            0
        };
        WASM_GUI.with(|g| {
            g.borrow_mut()
                .inbound
                .push_back(("ready".to_string(), String::new()));
        });
        dispatch_wasm_gui_events(&mut sess)?;
        *cell.borrow_mut() = Some(sess);
        Ok(code)
    });
    let stdout = stdlib::take_capture();
    match res {
        Ok(code) => format_wasm_gui_envelope(true, code, &stdout, None),
        Err(msg) => format_wasm_gui_envelope(false, 1, &stdout, Some(&msg)),
    }
}

/// Start a browser/Android GUI app directly from compiled `.matrixc` bytecode.
pub fn spid3r_gui_start_bytecode_json(bytes: &[u8]) -> String {
    stdlib::start_capture();
    WASM_GUI.with(|g| g.borrow_mut().reset());
    let func = match crate::vm::bytecode::deserialize_vmfunc(bytes) {
        Ok(f) => f,
        Err(e) => {
            let stdout = stdlib::take_capture();
            return format_wasm_gui_envelope(false, 1, &stdout, Some(&e.message));
        }
    };
    let res: Result<i32, String> = WASM_SESSION.with(|cell| {
        let mut sess = WasmSession::new("vm");
        let code = if let Some(vm) = sess.vm.as_mut() {
            install_wasm_gui_vm(vm);
            vm.run_compiled(Arc::new(func)).map_err(|d| d.message)?
        } else {
            0
        };
        WASM_GUI.with(|g| {
            g.borrow_mut()
                .inbound
                .push_back(("ready".to_string(), String::new()));
        });
        dispatch_wasm_gui_events(&mut sess)?;
        *cell.borrow_mut() = Some(sess);
        Ok(code)
    });
    let stdout = stdlib::take_capture();
    match res {
        Ok(code) => format_wasm_gui_envelope(true, code, &stdout, None),
        Err(msg) => format_wasm_gui_envelope(false, 1, &stdout, Some(&msg)),
    }
}

/// Dispatch a UI event (`window.spid3r.emit(event, payload)`) into the active WASM GUI session.
pub fn spid3r_gui_emit_json(event: &str, payload: &str) -> String {
    stdlib::start_capture();
    WASM_GUI.with(|g| {
        g.borrow_mut()
            .inbound
            .push_back((event.to_string(), payload.to_string()));
    });
    let res: Result<(), String> = WASM_SESSION.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(sess) = slot.as_mut() else {
            return Err("no active WASM GUI session".to_string());
        };
        dispatch_wasm_gui_events(sess)
    });
    let stdout = stdlib::take_capture();
    match res {
        Ok(()) => format_wasm_gui_envelope(true, 0, &stdout, None),
        Err(msg) => format_wasm_gui_envelope(false, 1, &stdout, Some(&msg)),
    }
}

/// Dispatch a bidirectional RPC call (`await window.spid3r.invoke(method, args)`)
/// into the active WASM GUI session, returning `{ ok, result, error, stdout, js }`.
pub fn spid3r_gui_invoke_json(method: &str, args_json: &str) -> String {
    stdlib::start_capture();
    let arg_val = if args_json.trim().is_empty() {
        Value::Null
    } else {
        stdlib::json_parse_text(args_json).unwrap_or_else(|_| Value::Str(args_json.into()))
    };
    let sp = crate::diagnostics::Span::new(Arc::from("<browser>"), 0, 0, 0);
    let res: Result<String, String> = WASM_SESSION.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(sess) = slot.as_mut() else {
            return Err("no active WASM GUI session".to_string());
        };
        let handler = WASM_GUI.with(|g| {
            g.borrow()
                .ipc_handlers
                .iter()
                .find(|(m, _)| m == method)
                .map(|(_, h)| h.clone())
        });
        let Some(handler) = handler else {
            return Err(format!("no IPC handler registered for '{}'", method));
        };
        let arity = wasm_callable_arity(&handler).unwrap_or(1);
        let call_args = if arity == 0 {
            Vec::new()
        } else {
            vec![arg_val]
        };
        let val = if let Some(vm) = sess.vm.as_mut() {
            vm.call_value_diag(&handler, call_args)
                .map_err(|d| d.message)?
        } else if let Some(interp) = sess.interp.as_ref() {
            match interp.call_value(handler, call_args, &sp) {
                Ok(v) => v,
                Err(Flow::Return(v)) => v,
                Err(Flow::Error(d)) | Err(Flow::Fatal(d)) => return Err(d.message),
                Err(_) => Value::Null,
            }
        } else {
            Value::Null
        };
        dispatch_wasm_gui_events(sess)?;
        stdlib::json_write_text(&val)
    });
    let stdout = stdlib::take_capture();
    let js_list: Vec<String> = WASM_GUI.with(|g| g.borrow_mut().out_js.drain(..).collect());
    let mut js_arr = String::from("[");
    for (i, snippet) in js_list.iter().enumerate() {
        if i > 0 {
            js_arr.push(',');
        }
        js_arr.push_str(&wasm_json_quote(snippet));
    }
    js_arr.push(']');
    match res {
        Ok(result_json) => format!(
            "{{\"ok\":true,\"result\":{},\"stdout\":\"{}\",\"js\":{}}}",
            result_json,
            json_escape(&stdout),
            js_arr
        ),
        Err(msg) => format!(
            "{{\"ok\":false,\"error\":\"{}\",\"stdout\":\"{}\",\"js\":{}}}",
            json_escape(&msg),
            json_escape(&stdout),
            js_arr
        ),
    }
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

/// Start a browser GUI app from Spid3r source.
///
/// # Safety
/// `src_ptr` and `eng_ptr` must point to readable buffers of `src_len` and `eng_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_gui_start(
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
        "vm"
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(eng_ptr, eng_len)).unwrap_or("vm")
    };
    alloc_payload(spid3r_gui_start_json(src, eng))
}

/// Start a browser/Android GUI app from precompiled `.matrixc` bytecode bytes.
///
/// # Safety
/// `bc_ptr` must point to `bc_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_gui_start_bytecode(
    bc_ptr: *const u8,
    bc_len: usize,
) -> *mut u8 {
    let bytes = if bc_ptr.is_null() || bc_len == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(bc_ptr, bc_len)
    };
    alloc_payload(spid3r_gui_start_bytecode_json(bytes))
}

/// Dispatch a UI event (`window.spid3r.emit`) into the active WASM GUI session.
///
/// # Safety
/// `ev_ptr` and `pay_ptr` must point to readable UTF-8 buffers of `ev_len` and `pay_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_gui_emit(
    ev_ptr: *const u8,
    ev_len: usize,
    pay_ptr: *const u8,
    pay_len: usize,
) -> *mut u8 {
    let ev = if ev_ptr.is_null() || ev_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(ev_ptr, ev_len)).unwrap_or("")
    };
    let pay = if pay_ptr.is_null() || pay_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(pay_ptr, pay_len)).unwrap_or("")
    };
    alloc_payload(spid3r_gui_emit_json(ev, pay))
}

/// Invoke a registered `gui_ipc_handle` method in the active WASM GUI session.
///
/// # Safety
/// `m_ptr` and `a_ptr` must point to readable UTF-8 buffers of `m_len` and `a_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn spid3r_wasm_gui_invoke(
    m_ptr: *const u8,
    m_len: usize,
    a_ptr: *const u8,
    a_len: usize,
) -> *mut u8 {
    let method = if m_ptr.is_null() || m_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(m_ptr, m_len)).unwrap_or("")
    };
    let args = if a_ptr.is_null() || a_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(a_ptr, a_len)).unwrap_or("")
    };
    alloc_payload(spid3r_gui_invoke_json(method, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_gui_bytecode_and_events_roundtrip() {
        let src = r#"
fn main() -> int {
    gui_title("Wasm App");
    gui_theme("dark");
    gui_set_html("<h1>Hello</h1>");
    gui_on("ping", fn(ev, payload) {
        gui_set_html("pong:" + payload);
    });
    return 0;
}
"#;
        let prog = parser::parse_file(src, Arc::from("wasm_gui.matrix")).unwrap();
        let (vfunc, _) = crate::vm::compile_program(&prog, "wasm_gui.matrix", &[]).unwrap();
        let bc = crate::vm::bytecode::serialize_vmfunc(&vfunc);

        let start = spid3r_gui_start_bytecode_json(&bc);
        assert!(start.contains("\"ok\":true"), "{start}");
        assert!(start.contains("\"title\":\"Wasm App\""), "{start}");
        assert!(start.contains("\"theme\":\"dark\""), "{start}");
        assert!(start.contains("Hello"), "{start}");

        let emitted = spid3r_gui_emit_json("ping", "42");
        assert!(emitted.contains("\"ok\":true"), "{emitted}");
        assert!(emitted.contains("pong:42"), "{emitted}");

        // Also test bidirectional `gui_ipc_handle` / `spid3r_gui_invoke_json` in WASM!
        let rpc_src = r#"
fn main() -> int {
    gui_ipc_handle("double", fn(x) {
        return x * 2;
    });
    return 0;
}
"#;
        let s2 = spid3r_gui_start_json(rpc_src, "vm");
        assert!(s2.contains("\"ok\":true"), "{s2}");
        let inv = spid3r_gui_invoke_json("double", "21");
        assert!(
            inv.contains("\"ok\":true") && inv.contains("\"result\":42"),
            "{inv}"
        );
        let miss = spid3r_gui_invoke_json("nope", "null");
        assert!(miss.contains("\"ok\":false"), "{miss}");
    }

    #[test]
    fn p4_t3_wasm_check_json_emits_multi_diagnostics_warnings_and_fixits() {
        let multi_err = r#"
fn main() {
    let counter = 1;
    println(countr);
    println(unknown_two);
}
"#;
        let out = spid3r_check_json(multi_err);
        assert!(out.contains("\"ok\":false"), "{out}");
        assert!(out.contains("\"diagnostics\":["), "{out}");
        assert!(
            out.contains("countr") && out.contains("unknown_two"),
            "{out}"
        );
        assert!(
            out.contains("\"fix\":{"),
            "expected FixIt for countr: {out}"
        );

        let warn_src = r#"
fn main() {
    let unused_val = 42;
}
"#;
        let out_ok = spid3r_check_json(warn_src);
        assert!(out_ok.contains("\"ok\":true"), "{out_ok}");
        assert!(out_ok.contains("\"warnings\":[{"), "{out_ok}");
        assert!(out_ok.contains("unused_val"), "{out_ok}");
    }

    #[test]
    fn issue005_wasm_eval_splits_stdout_and_stderr() {
        let src = r#"
fn main() {
    println("out_line");
    eprint("err_msg");
    return 0;
}
"#;
        for eng in ["tree", "vm"] {
            let res = spid3r_eval_json(src, eng);
            assert!(
                res.contains("\"stdout\":\"out_line\\n\""),
                "[{eng}] expected clean stdout: {res}"
            );
            assert!(
                res.contains("\"stderr\":\"err_msg\""),
                "[{eng}] expected separate stderr: {res}"
            );
        }
    }
}
