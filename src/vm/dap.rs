//! Debug Adapter Protocol (DAP) server over stdio (`spid3r debug --dap`, Phase 5 DX-02 `p5_3`).
//!
//! Speaks standard `Content-Length: N\r\n\r\n{...}` JSON-RPC DAP frames so
//! VS Code (and any DAP client) can launch Spid3r programs, set unconditional
//! or conditional breakpoints, inspect threads/stack frames/locals, evaluate
//! watch/hover expressions, and step in/over/out.
//!
//! Zero external crates, zero `unsafe`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::rc::Rc;
use std::sync::Arc;

use crate::diagnostics::{Diagnostic, Phase};
use crate::modules;
use crate::parser;
use crate::semantic;
use crate::value::{display_value, type_name, MapKey, Value};

use super::debug::{DebugState, StepMode, DEBUG_QUIT};
use super::{Vm, VmError};

fn json_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn map_get(v: &Value, key: &str) -> Option<Value> {
    let Value::Map(m) = v else {
        return None;
    };
    let g = crate::value::lock_ref(m);
    let mk = MapKey::Str(key.into());
    g.entries
        .iter()
        .find(|(k, _)| *k == mk)
        .map(|(_, val)| val.clone())
}

fn as_str(v: Option<Value>) -> Option<String> {
    match v {
        Some(Value::Str(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn as_i64(v: Option<Value>) -> Option<i64> {
    match v {
        Some(Value::Int(i)) => Some(i),
        Some(Value::Float(f)) => Some(f as i64),
        _ => None,
    }
}

fn as_bool(v: Option<Value>) -> Option<bool> {
    match v {
        Some(Value::Bool(b)) => Some(b),
        _ => None,
    }
}

struct DapTransport<R: BufRead, W: Write> {
    reader: R,
    writer: W,
    next_seq: i64,
}

impl<R: BufRead, W: Write> DapTransport<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_seq: 1,
        }
    }

    fn read_message(&mut self) -> Option<Value> {
        let mut content_len: Option<usize> = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).ok()?;
            if n == 0 {
                return None;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if content_len.is_some() {
                    break;
                }
                continue;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("Content-Length") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
        }
        let len = content_len?;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        let mut body = vec![0u8; len];
        self.reader.read_exact(&mut body).ok()?;
        let text = String::from_utf8(body).ok()?;
        crate::stdlib::json_parse_text(&text).ok()
    }

    fn write_raw(&mut self, json: &str) {
        let _ = write!(
            self.writer,
            "Content-Length: {}\r\n\r\n{}",
            json.len(),
            json
        );
        let _ = self.writer.flush();
    }

    fn send_response(&mut self, req_seq: i64, command: &str, ok: bool, body_json: &str) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let msg = if ok {
            format!(
                "{{\"seq\":{},\"type\":\"response\",\"request_seq\":{},\"success\":true,\"command\":{},\"body\":{}}}",
                seq,
                req_seq,
                json_esc(command),
                body_json
            )
        } else {
            format!(
                "{{\"seq\":{},\"type\":\"response\",\"request_seq\":{},\"success\":false,\"command\":{},\"message\":{}}}",
                seq,
                req_seq,
                json_esc(command),
                body_json
            )
        };
        self.write_raw(&msg);
    }

    fn send_event(&mut self, event: &str, body_json: &str) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let msg = format!(
            "{{\"seq\":{},\"type\":\"event\",\"event\":{},\"body\":{}}}",
            seq,
            json_esc(event),
            body_json
        );
        self.write_raw(&msg);
    }
}

fn parse_breakpoints_arg(args: &Option<Value>) -> (HashSet<u32>, HashMap<u32, String>, String) {
    let mut lines = HashSet::new();
    let mut conds = HashMap::new();
    let mut verified_json = Vec::new();
    if let Some(a) = args {
        if let Some(Value::List(list)) = map_get(a, "breakpoints") {
            let g = crate::value::lock_ref(&list);
            for item in g.as_slice() {
                if let Some(line_num) = as_i64(map_get(item, "line")) {
                    if line_num > 0 {
                        let l = line_num as u32;
                        lines.insert(l);
                        if let Some(cond) = as_str(map_get(item, "condition")) {
                            let c = cond.trim();
                            if !c.is_empty() {
                                conds.insert(l, c.to_string());
                            }
                        }
                        verified_json.push(format!("{{\"verified\":true,\"line\":{}}}", l));
                    }
                }
            }
        }
    }
    (
        lines,
        conds,
        format!("{{\"breakpoints\":[{}]}}", verified_json.join(",")),
    )
}

/// Run the DAP server over process stdin/stdout (`spid3r debug --dap`).
pub fn run_dap_stdio() -> Result<i32, Diagnostic> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_dap_io(stdin.lock(), stdout.lock())
}

/// Testable DAP server over arbitrary `BufRead`/`Write` streams.
pub fn run_dap_io<R: BufRead + 'static, W: Write + 'static>(
    reader: R,
    writer: W,
) -> Result<i32, Diagnostic> {
    let transport = Rc::new(RefCell::new(DapTransport::new(reader, writer)));
    let mut program_path: Option<String> = None;
    let mut stop_on_entry = false;
    let mut breakpoints: HashSet<u32> = HashSet::new();
    let mut conditions: HashMap<u32, String> = HashMap::new();

    // Phase 1: pre-launch DAP handshake (`initialize`, `launch`, `setBreakpoints`, `configurationDone`).
    loop {
        let msg = { transport.borrow_mut().read_message() };
        let Some(msg) = msg else {
            return Ok(0);
        };
        let req_seq = as_i64(map_get(&msg, "seq")).unwrap_or(0);
        let cmd = as_str(map_get(&msg, "command")).unwrap_or_default();
        let args = map_get(&msg, "arguments");
        match cmd.as_str() {
            "initialize" => {
                let mut t = transport.borrow_mut();
                t.send_response(
                    req_seq,
                    "initialize",
                    true,
                    "{\"supportsConfigurationDoneRequest\":true,\"supportsConditionalBreakpoints\":true,\"supportsEvaluateForHovers\":true,\"supportsTerminateRequest\":true}",
                );
                t.send_event("initialized", "{}");
            }
            "launch" => {
                if let Some(ref a) = args {
                    program_path = as_str(map_get(a, "program"));
                    stop_on_entry = as_bool(map_get(a, "stopOnEntry")).unwrap_or(false);
                }
                if program_path.is_none() {
                    transport.borrow_mut().send_response(
                        req_seq,
                        "launch",
                        false,
                        &json_esc("launch request missing 'program' path"),
                    );
                } else {
                    transport
                        .borrow_mut()
                        .send_response(req_seq, "launch", true, "{}");
                }
            }
            "setBreakpoints" => {
                let (bps, conds, body) = parse_breakpoints_arg(&args);
                breakpoints = bps;
                conditions = conds;
                transport
                    .borrow_mut()
                    .send_response(req_seq, "setBreakpoints", true, &body);
            }
            "configurationDone" => {
                transport
                    .borrow_mut()
                    .send_response(req_seq, "configurationDone", true, "{}");
                break;
            }
            "disconnect" | "terminate" => {
                transport
                    .borrow_mut()
                    .send_response(req_seq, &cmd, true, "{}");
                return Ok(0);
            }
            other => {
                transport
                    .borrow_mut()
                    .send_response(req_seq, other, true, "{}");
            }
        }
    }

    let Some(prog_file) = program_path else {
        return Err(Diagnostic::new(
            Phase::Usage,
            "DAP session ended before launch specified a program",
        ));
    };
    let src = std::fs::read_to_string(&prog_file).map_err(|e| {
        Diagnostic::new(
            Phase::Usage,
            format!("DAP cannot read '{}': {}", prog_file, e),
        )
    })?;
    let file_arc: Arc<str> = Arc::from(prog_file.as_str());
    let program = parser::parse_file(&src, file_arc.clone())?;
    semantic::check_file(&program, true, &prog_file)?;

    let cfg = crate::config::snapshot();
    let run_limits = crate::budget::run_limits(&cfg);
    let dirs = modules::default_module_dirs();
    let mut vm = Vm::new(file_arc, dirs);
    vm.set_budget(crate::budget::configured_max_steps(&cfg).map(crate::budget::Budget::new));
    if let Some(n) = crate::budget::configured_max_call_depth(&cfg) {
        vm.set_max_call_depth(n);
    }
    vm.set_wall_clock(run_limits.0.clone());
    vm.set_mem_limit(run_limits.1.clone());

    let source_lines: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    let mut state = DebugState::new(source_lines, breakpoints, Vec::new());
    state.conditions = conditions;
    state.interactive = false;
    if stop_on_entry {
        state.mode = StepMode::Step;
    }

    let tr_for_cb = Rc::clone(&transport);
    let prog_file_for_cb = prog_file.clone();
    state.dap_handler = Some(Box::new(move |vm: &mut Vm, reason: &str| {
        let dap_reason = match reason {
            "breakpoint" => "breakpoint",
            "step" | "next" | "finish" => "step",
            _ => "pause",
        };
        tr_for_cb.borrow_mut().send_event(
            "stopped",
            &format!(
                "{{\"reason\":{},\"threadId\":1,\"allThreadsStopped\":true}}",
                json_esc(dap_reason)
            ),
        );
        loop {
            let msg = { tr_for_cb.borrow_mut().read_message() };
            let Some(msg) = msg else {
                if let Some(s) = vm.debug.as_mut() {
                    s.mode = StepMode::Run;
                }
                return Ok(());
            };
            let req_seq = as_i64(map_get(&msg, "seq")).unwrap_or(0);
            let cmd = as_str(map_get(&msg, "command")).unwrap_or_default();
            let args = map_get(&msg, "arguments");
            match cmd.as_str() {
                "threads" => {
                    tr_for_cb.borrow_mut().send_response(
                        req_seq,
                        "threads",
                        true,
                        "{\"threads\":[{\"id\":1,\"name\":\"main\"}]}",
                    );
                }
                "stackTrace" => {
                    let mut frames_json = Vec::new();
                    for (idx, frame) in vm.frames.iter().enumerate().rev() {
                        let span = frame.func.chunk.span_at(frame.ip);
                        let fname = frame
                            .func
                            .name
                            .clone()
                            .unwrap_or_else(|| "<script>".to_string());
                        let src_path = if span.file.as_str().is_empty() {
                            prog_file_for_cb.as_str()
                        } else {
                            span.file.as_str()
                        };
                        frames_json.push(format!(
                            "{{\"id\":{},\"name\":{},\"source\":{{\"path\":{}}},\"line\":{},\"column\":{}}}",
                            idx + 1,
                            json_esc(&fname),
                            json_esc(src_path),
                            span.line.max(1),
                            span.col.max(1)
                        ));
                    }
                    let body = format!(
                        "{{\"stackFrames\":[{}],\"totalFrames\":{}}}",
                        frames_json.join(","),
                        frames_json.len()
                    );
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "stackTrace", true, &body);
                }
                "scopes" => {
                    let frame_id = args
                        .as_ref()
                        .and_then(|a| as_i64(map_get(a, "frameId")))
                        .unwrap_or(vm.frames.len() as i64)
                        .max(1);
                    let body = format!(
                        "{{\"scopes\":[{{\"name\":\"Locals\",\"variablesReference\":{},\"expensive\":false}}]}}",
                        frame_id
                    );
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "scopes", true, &body);
                }
                "variables" => {
                    let var_ref = args
                        .as_ref()
                        .and_then(|a| as_i64(map_get(a, "variablesReference")))
                        .unwrap_or(vm.frames.len() as i64);
                    let frame_idx = (var_ref.max(1) as usize) - 1;
                    let locals = vm.debug_live_locals_in_frame(frame_idx);
                    let mut vars_json = Vec::new();
                    for (name, val) in locals {
                        vars_json.push(format!(
                            "{{\"name\":{},\"value\":{},\"type\":{},\"variablesReference\":0}}",
                            json_esc(&name),
                            json_esc(&display_value(&val)),
                            json_esc(type_name(&val))
                        ));
                    }
                    let body = format!("{{\"variables\":[{}]}}", vars_json.join(","));
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "variables", true, &body);
                }
                "evaluate" => {
                    let expr = args
                        .as_ref()
                        .and_then(|a| as_str(map_get(a, "expression")))
                        .unwrap_or_default();
                    match vm.debug_eval(&expr) {
                        Ok(val) => {
                            let body = format!(
                                "{{\"result\":{},\"type\":{},\"variablesReference\":0}}",
                                json_esc(&display_value(&val)),
                                json_esc(type_name(&val))
                            );
                            tr_for_cb
                                .borrow_mut()
                                .send_response(req_seq, "evaluate", true, &body);
                        }
                        Err(err) => {
                            tr_for_cb.borrow_mut().send_response(
                                req_seq,
                                "evaluate",
                                false,
                                &json_esc(&err),
                            );
                        }
                    }
                }
                "setBreakpoints" => {
                    let (bps, conds, body) = parse_breakpoints_arg(&args);
                    if let Some(s) = vm.debug.as_mut() {
                        s.breakpoints = bps;
                        s.conditions = conds;
                    }
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "setBreakpoints", true, &body);
                }
                "continue" => {
                    if let Some(s) = vm.debug.as_mut() {
                        s.mode = StepMode::Run;
                    }
                    tr_for_cb.borrow_mut().send_response(
                        req_seq,
                        "continue",
                        true,
                        "{\"allThreadsContinued\":true}",
                    );
                    return Ok(());
                }
                "next" => {
                    let depth = vm.frames.len();
                    if let Some(s) = vm.debug.as_mut() {
                        s.mode = StepMode::Over { depth };
                    }
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "next", true, "{}");
                    return Ok(());
                }
                "stepIn" => {
                    if let Some(s) = vm.debug.as_mut() {
                        s.mode = StepMode::Step;
                    }
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "stepIn", true, "{}");
                    return Ok(());
                }
                "stepOut" => {
                    let depth = vm.frames.len();
                    if let Some(s) = vm.debug.as_mut() {
                        s.mode = StepMode::Finish { depth };
                    }
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, "stepOut", true, "{}");
                    return Ok(());
                }
                "disconnect" | "terminate" => {
                    if let Some(s) = vm.debug.as_mut() {
                        s.quit = true;
                    }
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, &cmd, true, "{}");
                    return Err(VmError {
                        thrown: None,
                        message: DEBUG_QUIT.to_string(),
                        span: vm.cur_span(),
                        trace: Vec::new(),
                        fatal: false,
                    });
                }
                other => {
                    tr_for_cb
                        .borrow_mut()
                        .send_response(req_seq, other, true, "{}");
                }
            }
        }
    }));

    vm.enable_debug(state);
    let run_res = vm.run_program(&program);
    let exit_code = match &run_res {
        Ok(c) => *c,
        Err(_) if vm.debug_quit() => 0,
        Err(_) => 1,
    };
    {
        let mut t = transport.borrow_mut();
        t.send_event("exited", &format!("{{\"exitCode\":{}}}", exit_code));
        t.send_event("terminated", "{}");
    }
    // Drain optional final disconnect cleanly.
    let final_msg = transport.borrow_mut().read_message();
    if let Some(msg) = final_msg {
        let req_seq = as_i64(map_get(&msg, "seq")).unwrap_or(0);
        let cmd = as_str(map_get(&msg, "command")).unwrap_or_default();
        transport
            .borrow_mut()
            .send_response(req_seq, &cmd, true, "{}");
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dap_frame(json: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
    }

    #[test]
    fn dap_conditional_breakpoint_stack_variables_and_evaluate() {
        let dir = std::env::temp_dir().join(format!("spid3r_dap_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prog = dir.join("loop.matrix");
        std::fs::write(
            &prog,
            "fn main() -> int {\n    let total = 0;\n    let i = 1;\n    while (i <= 5) {\n        total = total + i;\n        i = i + 1;\n    }\n    return total;\n}\n",
        )
        .unwrap();
        let prog_str = prog.to_string_lossy().replace('\\', "/");

        let mut input = String::new();
        input.push_str(&dap_frame(
            r#"{"seq":1,"type":"request","command":"initialize","arguments":{"adapterID":"spid3r"}}"#,
        ));
        input.push_str(&dap_frame(&format!(
            r#"{{"seq":2,"type":"request","command":"launch","arguments":{{"program":{}}}}}"#,
            json_esc(&prog_str)
        )));
        // Conditional breakpoint on line 5 (`total = total + i;`) ONLY when `i == 4`!
        input.push_str(&dap_frame(
            r#"{"seq":3,"type":"request","command":"setBreakpoints","arguments":{"breakpoints":[{"line":5,"condition":"i == 4"}]}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":4,"type":"request","command":"configurationDone"}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":5,"type":"request","command":"threads"}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":6,"type":"request","command":"stackTrace","arguments":{"threadId":1}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":7,"type":"request","command":"scopes","arguments":{"frameId":1}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":8,"type":"request","command":"variables","arguments":{"variablesReference":1}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":9,"type":"request","command":"evaluate","arguments":{"expression":"total + i"}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":10,"type":"request","command":"continue","arguments":{"threadId":1}}"#,
        ));
        input.push_str(&dap_frame(
            r#"{"seq":11,"type":"request","command":"disconnect"}"#,
        ));

        #[derive(Clone)]
        struct SharedBuf(Rc<RefCell<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let out_buf = SharedBuf(Rc::new(RefCell::new(Vec::new())));
        let reader = std::io::Cursor::new(input.into_bytes());
        let code = run_dap_io(reader, out_buf.clone()).expect("DAP run");
        assert_eq!(code, 15);

        let transcript = String::from_utf8(out_buf.0.borrow().clone()).unwrap();
        assert!(
            transcript.contains("\"event\":\"initialized\""),
            "{transcript}"
        );
        assert!(
            transcript.contains("\"event\":\"stopped\"")
                && transcript.contains("\"reason\":\"breakpoint\""),
            "{transcript}"
        );
        // When `i == 4` hits line 5 before `total = total + i`, `total == 6` and `i == 4`, so `total + i == 10`!
        assert!(
            transcript.contains("\"name\":\"i\",\"value\":\"4\""),
            "{transcript}"
        );
        assert!(
            transcript.contains("\"name\":\"total\",\"value\":\"6\""),
            "{transcript}"
        );
        assert!(transcript.contains("\"result\":\"10\""), "{transcript}");
        assert!(
            transcript.contains("\"event\":\"exited\",\"body\":{\"exitCode\":15}"),
            "{transcript}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
