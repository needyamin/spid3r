//! Piped & PTY child process supervision (`proc_spawn`, `proc_write`, `proc_close_stdin`,
//! `proc_read`, `proc_read_err`, `proc_read_line`, `proc_resize`, `proc_try_wait`, `proc_wait`,
//! `proc_kill`, `proc_pid`, `proc_close`) and minimal OS identity natives
//! (`os_name`, `os_arch`, `os_pid`, `os_hostname`, `os_cpu_count`).
//!
//! Zero `unsafe` blocks and zero new Cargo dependencies (`Phase 1`, `PROC-1`).

use super::NativeDef;
use crate::value::{NativeCtx, Value};

#[cfg(not(target_arch = "wasm32"))]
use std::collections::{HashMap, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::process::{Child, Command, Stdio};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicI64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

#[cfg(not(target_arch = "wasm32"))]
use super::{apply_spawn_flags, argv_list, want_int, want_str};
#[cfg(not(target_arch = "wasm32"))]
use crate::value::{collections, type_name, MapKey};

/// All 12 piped/PTY child process supervision builtins (`fs` group / `Capability::Process`).
pub fn proc_native_defs() -> Vec<NativeDef> {
    vec![
        ("proc_spawn", n_proc_spawn),
        ("proc_write", n_proc_write),
        ("proc_close_stdin", n_proc_close_stdin),
        ("proc_read", n_proc_read),
        ("proc_read_err", n_proc_read_err),
        ("proc_read_line", n_proc_read_line),
        ("proc_resize", n_proc_resize),
        ("proc_try_wait", n_proc_try_wait),
        ("proc_wait", n_proc_wait),
        ("proc_kill", n_proc_kill),
        ("proc_pid", n_proc_pid),
        ("proc_close", n_proc_close),
    ]
}

/// All 5 minimal OS identity builtins (`core_defs`).
pub fn os_native_defs() -> Vec<NativeDef> {
    vec![
        ("os_name", n_os_name),
        ("os_arch", n_os_arch),
        ("os_pid", n_os_pid),
        ("os_hostname", n_os_hostname),
        ("os_cpu_count", n_os_cpu_count),
    ]
}

fn check_arity_exact(who: &str, args: &[Value], expected: usize) -> Result<(), String> {
    if args.len() != expected {
        Err(format!(
            "{} expects {} argument(s), got {}",
            who,
            expected,
            args.len()
        ))
    } else {
        Ok(())
    }
}

fn check_arity_range(who: &str, args: &[Value], min: usize, max: usize) -> Result<(), String> {
    if args.len() < min || args.len() > max {
        Err(format!(
            "{} expects {} or {} arguments, got {}",
            who,
            min,
            max,
            args.len()
        ))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Minimal OS identity builtins (`os_*`, always pure & policy-safe)
// ---------------------------------------------------------------------------

fn n_os_name(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("os_name", &args, 0)?;
    #[cfg(target_arch = "wasm32")]
    {
        Ok(Value::Str("wasm".into()))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Ok(Value::Str(std::env::consts::OS.into()))
    }
}

fn n_os_arch(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("os_arch", &args, 0)?;
    Ok(Value::Str(std::env::consts::ARCH.into()))
}

fn n_os_pid(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("os_pid", &args, 0)?;
    #[cfg(target_arch = "wasm32")]
    {
        Ok(Value::Int(0))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Ok(Value::Int(std::process::id() as i64))
    }
}

fn n_os_hostname(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("os_hostname", &args, 0)?;
    Ok(Value::Str(read_hostname().into()))
}

fn n_os_cpu_count(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("os_cpu_count", &args, 0)?;
    #[cfg(target_arch = "wasm32")]
    {
        Ok(Value::Int(1))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let n = std::thread::available_parallelism()
            .map(|p| p.get() as i64)
            .unwrap_or(1);
        Ok(Value::Int(n.max(1)))
    }
}

fn read_hostname() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        String::new()
    }
    #[cfg(all(not(target_arch = "wasm32"), windows))]
    {
        for key in ["COMPUTERNAME", "HOSTNAME"] {
            if let Ok(v) = std::env::var(key) {
                let t = v.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
        String::new()
    }
    #[cfg(all(not(target_arch = "wasm32"), not(windows)))]
    {
        for path in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
            if let Ok(text) = std::fs::read_to_string(path) {
                let t = text.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
        if let Ok(v) = std::env::var("HOSTNAME") {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        String::new()
    }
}

// ---------------------------------------------------------------------------
// wasm32 stubs (arity-checked, returning err(...))
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
fn wasm_err(who: &str) -> Result<Value, String> {
    crate::value::collections::construct(
        "err",
        vec![Value::Str(
            format!("{}: not supported on wasm32", who).into(),
        )],
    )
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn n_proc_spawn(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_range("proc_spawn", &args, 2, 3)?;
    wasm_err("proc_spawn")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_write", &args, 2)?;
    wasm_err("proc_write")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_close_stdin(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_close_stdin", &args, 1)?;
    wasm_err("proc_close_stdin")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_range("proc_read", &args, 2, 3)?;
    wasm_err("proc_read")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_read_err(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_range("proc_read_err", &args, 2, 3)?;
    wasm_err("proc_read_err")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_read_line(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_range("proc_read_line", &args, 1, 2)?;
    wasm_err("proc_read_line")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_try_wait(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_try_wait", &args, 1)?;
    wasm_err("proc_try_wait")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_wait(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_range("proc_wait", &args, 1, 2)?;
    wasm_err("proc_wait")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_kill(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_kill", &args, 1)?;
    wasm_err("proc_kill")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_pid(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_pid", &args, 1)?;
    wasm_err("proc_pid")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_close", &args, 1)?;
    wasm_err("proc_close")
}

#[cfg(target_arch = "wasm32")]
fn n_proc_resize(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    check_arity_exact("proc_resize", &args, 3)?;
    let _id = super::want_int(&args[0], "proc_resize")?;
    let _cols = super::want_int(&args[1], "proc_resize")?;
    let _rows = super::want_int(&args[2], "proc_resize")?;
    wasm_err("proc_resize")
}

// ---------------------------------------------------------------------------
// Host implementation (`proc_spawn`..`proc_close`)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
mod host {
    use super::*;

    const MAX_OPEN_PROCS: usize = 256;
    const MAX_STREAM_BUFFER_BYTES: usize = 64 * 1024 * 1024;
    const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
    const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
    const READER_CHUNK_BYTES: usize = 8192;

    struct StreamInner {
        buf: VecDeque<u8>,
        writers_alive: usize,
        err: Option<String>,
        closed_by_parent: bool,
    }

    struct StreamBuf {
        inner: Mutex<StreamInner>,
        cv_data: Condvar,
        cv_space: Condvar,
    }

    impl StreamBuf {
        fn new(writers_alive: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(StreamInner {
                    buf: VecDeque::new(),
                    writers_alive,
                    err: None,
                    closed_by_parent: false,
                }),
                cv_data: Condvar::new(),
                cv_space: Condvar::new(),
            })
        }

        fn close_by_parent(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.closed_by_parent = true;
            self.cv_data.notify_all();
            self.cv_space.notify_all();
        }
    }

    enum ProcChild {
        Pipe(Child),
        Pty(crate::stdlib::file::pty_os::PtyChild),
    }

    impl ProcChild {
        fn try_wait(&mut self) -> Result<Option<i64>, String> {
            match self {
                ProcChild::Pipe(c) => match c.try_wait() {
                    Ok(Some(st)) => Ok(Some(st.code().unwrap_or(-1) as i64)),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e.to_string()),
                },
                ProcChild::Pty(p) => p.try_wait(),
            }
        }

        fn kill_and_wait(&mut self) -> Result<i64, String> {
            match self {
                ProcChild::Pipe(c) => {
                    let k_res = c.kill();
                    let _blocked = crate::sched::enter_blocked();
                    let code = c
                        .wait()
                        .map(|st| st.code().unwrap_or(-1) as i64)
                        .unwrap_or(-1);
                    drop(_blocked);
                    match k_res {
                        Ok(()) => Ok(code),
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(code),
                        Err(e) => Err(e.to_string()),
                    }
                }
                ProcChild::Pty(p) => {
                    let _blocked = crate::sched::enter_blocked();
                    let k_res = p.kill();
                    drop(_blocked);
                    let code = p.try_wait().ok().flatten().unwrap_or(-1);
                    k_res.map(|_| code)
                }
            }
        }
    }

    struct ChildState {
        child: Option<ProcChild>,
        exit_code: Option<i64>,
    }

    struct ProcHandle {
        pid: i64,
        stdin: Mutex<Option<Box<dyn Write + Send>>>,
        stdout: Arc<StreamBuf>,
        stderr: Option<Arc<StreamBuf>>,
        pty: Option<Arc<crate::stdlib::file::pty_os::PtyController>>,
        state: Mutex<ChildState>,
        state_cv: Condvar,
    }

    static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

    fn table() -> &'static Mutex<HashMap<i64, Arc<ProcHandle>>> {
        static T: OnceLock<Mutex<HashMap<i64, Arc<ProcHandle>>>> = OnceLock::new();
        T.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn ok(v: Value) -> Result<Value, String> {
        collections::construct("ok", vec![v])
    }

    fn err(msg: impl Into<String>) -> Result<Value, String> {
        collections::construct("err", vec![Value::Str(msg.into().into())])
    }

    fn lookup(id: i64, who: &str) -> Result<Arc<ProcHandle>, String> {
        table().lock().unwrap().get(&id).cloned().ok_or_else(|| {
            format!(
                "{}: process handle {} is not open (already closed or invalid)",
                who, id
            )
        })
    }

    fn parse_opt_timeout_ms(v: Option<&Value>, who: &str) -> Result<Option<u64>, String> {
        match v {
            None | Some(Value::Null) => Ok(None),
            Some(other) => {
                let ms = want_int(other, who)?;
                if ms < 0 {
                    Err(format!("{}: timeout_ms must be >= 0, got {}", who, ms))
                } else {
                    Ok(Some(ms as u64))
                }
            }
        }
    }

    fn spawn_pipe_reader<R: Read + Send + 'static>(
        mut reader: R,
        stream: Arc<StreamBuf>,
        thread_name: &'static str,
    ) {
        let _ = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let mut tmp = [0u8; READER_CHUNK_BYTES];
                loop {
                    match reader.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut inner = stream.inner.lock().unwrap();
                            while inner.buf.len() >= MAX_STREAM_BUFFER_BYTES
                                && !inner.closed_by_parent
                            {
                                inner = stream.cv_space.wait(inner).unwrap();
                            }
                            if inner.closed_by_parent {
                                break;
                            }
                            let space = MAX_STREAM_BUFFER_BYTES.saturating_sub(inner.buf.len());
                            let take = n.min(space);
                            inner.buf.extend(&tmp[..take]);
                            stream.cv_data.notify_all();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            let mut inner = stream.inner.lock().unwrap();
                            if inner.err.is_none() {
                                inner.err = Some(e.to_string());
                            }
                            break;
                        }
                    }
                }
                let mut inner = stream.inner.lock().unwrap();
                inner.writers_alive = inner.writers_alive.saturating_sub(1);
                stream.cv_data.notify_all();
            });
    }

    fn read_stream_chunk(
        stream: &StreamBuf,
        max_bytes: usize,
        timeout_ms: Option<u64>,
        who: &str,
    ) -> Result<Value, String> {
        if max_bytes == 0 {
            return ok(Value::Bytes(crate::value::new_acyclic_ref(Vec::new())));
        }
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut inner = stream.inner.lock().unwrap();

        while inner.buf.is_empty() && inner.writers_alive > 0 && !inner.closed_by_parent {
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    drop(inner);
                    return err(format!("{}: timed out", who));
                }
                let _blocked = crate::sched::enter_blocked();
                let (guard, res) = stream
                    .cv_data
                    .wait_timeout(inner, dl.saturating_duration_since(now))
                    .unwrap();
                drop(_blocked);
                inner = guard;
                if res.timed_out()
                    && inner.buf.is_empty()
                    && inner.writers_alive > 0
                    && !inner.closed_by_parent
                {
                    drop(inner);
                    return err(format!("{}: timed out", who));
                }
            } else {
                let _blocked = crate::sched::enter_blocked();
                inner = stream.cv_data.wait(inner).unwrap();
                drop(_blocked);
            }
        }

        if !inner.buf.is_empty() {
            let take = inner.buf.len().min(max_bytes);
            let mut out = Vec::with_capacity(take);
            for _ in 0..take {
                if let Some(b) = inner.buf.pop_front() {
                    out.push(b);
                }
            }
            stream.cv_space.notify_all();
            drop(inner);
            return ok(Value::Bytes(crate::value::new_acyclic_ref(out)));
        }

        if let Some(ref e) = inner.err {
            let msg = format!("{}: {}", who, e);
            drop(inner);
            return err(msg);
        }

        drop(inner);
        ok(Value::Bytes(crate::value::new_acyclic_ref(Vec::new())))
    }

    fn read_stream_line(
        stream: &StreamBuf,
        timeout_ms: Option<u64>,
        who: &str,
    ) -> Result<Value, String> {
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut inner = stream.inner.lock().unwrap();

        loop {
            if let Some(nl_pos) = inner.buf.iter().position(|&b| b == b'\n') {
                if nl_pos > MAX_LINE_BYTES {
                    drop(inner);
                    return err(format!(
                        "{}: line exceeds {} byte limit",
                        who, MAX_LINE_BYTES
                    ));
                }
                let mut line_bytes = Vec::with_capacity(nl_pos);
                for _ in 0..nl_pos {
                    if let Some(b) = inner.buf.pop_front() {
                        line_bytes.push(b);
                    }
                }
                let _ = inner.buf.pop_front(); // consume '\n'
                stream.cv_space.notify_all();
                drop(inner);
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let text = String::from_utf8_lossy(&line_bytes).into_owned();
                return ok(Value::Str(text.into()));
            }

            if inner.buf.len() >= MAX_LINE_BYTES {
                drop(inner);
                return err(format!(
                    "{}: line exceeds {} byte limit",
                    who, MAX_LINE_BYTES
                ));
            }

            if inner.writers_alive == 0 || inner.closed_by_parent {
                if inner.buf.is_empty() {
                    if let Some(ref e) = inner.err {
                        let msg = format!("{}: {}", who, e);
                        drop(inner);
                        return err(msg);
                    }
                    drop(inner);
                    return ok(Value::Null);
                }
                let len = inner.buf.len();
                let mut line_bytes = Vec::with_capacity(len);
                while let Some(b) = inner.buf.pop_front() {
                    line_bytes.push(b);
                }
                stream.cv_space.notify_all();
                drop(inner);
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let text = String::from_utf8_lossy(&line_bytes).into_owned();
                return ok(Value::Str(text.into()));
            }

            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    drop(inner);
                    return err(format!("{}: timed out", who));
                }
                let _blocked = crate::sched::enter_blocked();
                let (guard, res) = stream
                    .cv_data
                    .wait_timeout(inner, dl.saturating_duration_since(now))
                    .unwrap();
                drop(_blocked);
                inner = guard;
                if res.timed_out()
                    && !inner.buf.contains(&b'\n')
                    && inner.writers_alive > 0
                    && !inner.closed_by_parent
                {
                    drop(inner);
                    return err(format!("{}: timed out", who));
                }
            } else {
                let _blocked = crate::sched::enter_blocked();
                inner = stream.cv_data.wait(inner).unwrap();
                drop(_blocked);
            }
        }
    }

    pub(crate) fn n_proc_spawn(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_spawn";
        check_arity_range(WHO, &args, 2, 3)?;
        let cmd = want_str(&args[0], WHO)?;
        let argv = argv_list(&args[1], WHO)?;

        let mut hidden = false;
        let mut merge_stderr = false;
        let mut clear_env = false;
        let mut use_pty = false;
        let mut cols: u16 = 80;
        let mut rows: u16 = 24;
        let mut cwd_opt: Option<String> = None;
        let mut env_pairs: Vec<(String, String)> = Vec::new();

        if args.len() == 3 {
            if let Value::Map(opts) = &args[2] {
                let entries = opts.lock().unwrap().entries.clone();
                for (k, v) in entries {
                    match k.display().as_str() {
                        "hidden" => match v {
                            Value::Bool(b) => hidden = b,
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'hidden' must be a bool, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        "merge_stderr" => match v {
                            Value::Bool(b) => merge_stderr = b,
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'merge_stderr' must be a bool, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        "clear_env" => match v {
                            Value::Bool(b) => clear_env = b,
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'clear_env' must be a bool, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        "pty" => match v {
                            Value::Bool(b) => use_pty = b,
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'pty' must be a bool, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        "cols" => match v {
                            Value::Null => {}
                            other => {
                                let c = want_int(&other, WHO)?;
                                if !(1..=65535).contains(&c) {
                                    return Err(format!(
                                        "{}: 'cols' must be between 1 and 65535, got {}",
                                        WHO, c
                                    ));
                                }
                                cols = c as u16;
                            }
                        },
                        "rows" => match v {
                            Value::Null => {}
                            other => {
                                let r = want_int(&other, WHO)?;
                                if !(1..=65535).contains(&r) {
                                    return Err(format!(
                                        "{}: 'rows' must be between 1 and 65535, got {}",
                                        WHO, r
                                    ));
                                }
                                rows = r as u16;
                            }
                        },
                        "cwd" => match v {
                            Value::Str(s) => {
                                let s_str = s.to_string();
                                crate::stdlib::fs_policy::check_path(&s_str)?;
                                cwd_opt = Some(s_str);
                            }
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'cwd' must be a string, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        "env" => match v {
                            Value::Map(em) => {
                                let em_entries = em.lock().unwrap().entries.clone();
                                for (ek, ev) in em_entries {
                                    let k_str = match ek {
                                        MapKey::Str(s) => s,
                                        other => {
                                            return Err(format!(
                                                "{}: 'env' keys must be strings, found {}",
                                                WHO,
                                                other.display()
                                            ));
                                        }
                                    };
                                    let v_str = match ev {
                                        Value::Str(s) => s.to_string(),
                                        other => {
                                            return Err(format!(
                                                "{}: 'env' value for '{}' must be a string, found {}",
                                                WHO,
                                                k_str,
                                                type_name(&other)
                                            ));
                                        }
                                    };
                                    env_pairs.push((k_str.to_string(), v_str));
                                }
                            }
                            Value::Null => {}
                            other => {
                                return Err(format!(
                                    "{}: 'env' must be a map, found {}",
                                    WHO,
                                    type_name(&other)
                                ));
                            }
                        },
                        _ => {}
                    }
                }
            } else if !matches!(&args[2], Value::Null) {
                return Err(format!(
                    "{}: options must be a map or null, found {}",
                    WHO,
                    type_name(&args[2])
                ));
            }
        }

        {
            let t = table().lock().unwrap();
            if t.len() >= MAX_OPEN_PROCS {
                return err(format!(
                    "{}: too many open process handles (limit {})",
                    WHO, MAX_OPEN_PROCS
                ));
            }
        }

        let handle = if use_pty {
            let pty_cfg = crate::stdlib::file::pty_os::PtySpawnConfig {
                cmd: &cmd,
                argv: &argv,
                cwd: cwd_opt.as_deref(),
                clear_env,
                env_pairs: &env_pairs,
                cols,
                rows,
            };
            let spawned = match crate::stdlib::file::pty_os::spawn_pty(&pty_cfg) {
                Ok(s) => s,
                Err(e) => return err(format!("{} '{}': {}", WHO, cmd, e)),
            };
            let out_buf = StreamBuf::new(1);
            spawn_pipe_reader(spawned.reader, Arc::clone(&out_buf), "spid3r-proc-out");
            Arc::new(ProcHandle {
                pid: spawned.pid,
                stdin: Mutex::new(Some(spawned.writer)),
                stdout: out_buf,
                stderr: None,
                pty: Some(spawned.controller),
                state: Mutex::new(ChildState {
                    child: Some(ProcChild::Pty(spawned.child)),
                    exit_code: None,
                }),
                state_cv: Condvar::new(),
            })
        } else {
            let mut command = Command::new(&cmd);
            command.args(&argv);
            if let Some(ref dir) = cwd_opt {
                command.current_dir(dir);
            }
            if clear_env {
                command.env_clear();
            }
            if !env_pairs.is_empty() {
                command.envs(env_pairs);
            }
            apply_spawn_flags(&mut command, hidden);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => return err(format!("{} '{}': {}", WHO, cmd, e)),
            };

            let pid = child.id() as i64;
            let stdin_pipe: Option<Box<dyn Write + Send>> = child
                .stdin
                .take()
                .map(|s| Box::new(s) as Box<dyn Write + Send>);
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();

            let (stdout_buf, stderr_buf) = if merge_stderr {
                let writer_count =
                    usize::from(stdout_pipe.is_some()) + usize::from(stderr_pipe.is_some());
                let merged = StreamBuf::new(writer_count);
                if let Some(out) = stdout_pipe {
                    spawn_pipe_reader(out, Arc::clone(&merged), "spid3r-proc-out");
                }
                if let Some(err_p) = stderr_pipe {
                    spawn_pipe_reader(err_p, Arc::clone(&merged), "spid3r-proc-err");
                }
                (merged, None)
            } else {
                let out_buf = StreamBuf::new(usize::from(stdout_pipe.is_some()));
                if let Some(out) = stdout_pipe {
                    spawn_pipe_reader(out, Arc::clone(&out_buf), "spid3r-proc-out");
                }
                let err_buf = StreamBuf::new(usize::from(stderr_pipe.is_some()));
                if let Some(err_p) = stderr_pipe {
                    spawn_pipe_reader(err_p, Arc::clone(&err_buf), "spid3r-proc-err");
                }
                (out_buf, Some(err_buf))
            };

            Arc::new(ProcHandle {
                pid,
                stdin: Mutex::new(stdin_pipe),
                stdout: stdout_buf,
                stderr: stderr_buf,
                pty: None,
                state: Mutex::new(ChildState {
                    child: Some(ProcChild::Pipe(child)),
                    exit_code: None,
                }),
                state_cv: Condvar::new(),
            })
        };

        let id = {
            let mut t = table().lock().unwrap();
            if t.len() >= MAX_OPEN_PROCS {
                drop(t);
                handle.stdout.close_by_parent();
                if let Some(ref e) = handle.stderr {
                    e.close_by_parent();
                }
                if let Some(ref pty) = handle.pty {
                    pty.close_pty();
                }
                if let Some(mut c) = handle.state.lock().unwrap().child.take() {
                    let _ = c.kill_and_wait();
                }
                return err(format!(
                    "{}: too many open process handles (limit {})",
                    WHO, MAX_OPEN_PROCS
                ));
            }
            let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
            t.insert(id, handle);
            id
        };

        ok(Value::Int(id))
    }

    pub(crate) fn n_proc_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_write";
        check_arity_exact(WHO, &args, 2)?;
        let id = want_int(&args[0], WHO)?;
        let data: Vec<u8> = match &args[1] {
            Value::Str(s) => s.as_bytes().to_vec(),
            Value::Bytes(b) => b.lock().unwrap().clone(),
            other => {
                return Err(format!(
                    "{} expects a string or bytes, found {}",
                    WHO,
                    type_name(other)
                ));
            }
        };
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        let n = data.len() as i64;
        let write_res = {
            let mut stdin_guard = h.stdin.lock().unwrap();
            match stdin_guard.as_mut() {
                None => Err(format!("{}: stdin is already closed", WHO)),
                Some(stdin) => {
                    let _blocked = crate::sched::enter_blocked();
                    stdin
                        .write_all(&data)
                        .and_then(|_| stdin.flush())
                        .map_err(|e| format!("{}: {}", WHO, e))
                }
            }
        };
        match write_res {
            Ok(()) => ok(Value::Int(n)),
            Err(m) => err(m),
        }
    }

    pub(crate) fn n_proc_close_stdin(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_close_stdin";
        check_arity_exact(WHO, &args, 1)?;
        let id = want_int(&args[0], WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        drop(h.stdin.lock().unwrap().take());
        ok(Value::Bool(true))
    }

    pub(crate) fn n_proc_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_read";
        check_arity_range(WHO, &args, 2, 3)?;
        let id = want_int(&args[0], WHO)?;
        let max_n = want_int(&args[1], WHO)?;
        if max_n < 0 || (max_n as usize) > MAX_READ_BYTES {
            return err(format!(
                "{}: max_bytes must be between 0 and {}, got {}",
                WHO, MAX_READ_BYTES, max_n
            ));
        }
        let timeout_ms = parse_opt_timeout_ms(args.get(2), WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        read_stream_chunk(&h.stdout, max_n as usize, timeout_ms, WHO)
    }

    pub(crate) fn n_proc_read_err(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_read_err";
        check_arity_range(WHO, &args, 2, 3)?;
        let id = want_int(&args[0], WHO)?;
        let max_n = want_int(&args[1], WHO)?;
        if max_n < 0 || (max_n as usize) > MAX_READ_BYTES {
            return err(format!(
                "{}: max_bytes must be between 0 and {}, got {}",
                WHO, MAX_READ_BYTES, max_n
            ));
        }
        let timeout_ms = parse_opt_timeout_ms(args.get(2), WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        match h.stderr {
            Some(ref err_stream) => read_stream_chunk(err_stream, max_n as usize, timeout_ms, WHO),
            None => ok(Value::Bytes(crate::value::new_acyclic_ref(Vec::new()))),
        }
    }

    pub(crate) fn n_proc_read_line(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_read_line";
        check_arity_range(WHO, &args, 1, 2)?;
        let id = want_int(&args[0], WHO)?;
        let timeout_ms = parse_opt_timeout_ms(args.get(1), WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        read_stream_line(&h.stdout, timeout_ms, WHO)
    }

    pub(crate) fn n_proc_try_wait(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_try_wait";
        check_arity_exact(WHO, &args, 1)?;
        let id = want_int(&args[0], WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        let status_res = {
            let mut st = h.state.lock().unwrap();
            if let Some(code) = st.exit_code {
                Ok(Some(code))
            } else if let Some(child) = st.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(code)) => {
                        st.exit_code = Some(code);
                        st.child = None;
                        h.state_cv.notify_all();
                        Ok(Some(code))
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(format!("{}: {}", WHO, e)),
                }
            } else {
                Ok(st.exit_code)
            }
        };
        match status_res {
            Ok(Some(code)) => ok(Value::Int(code)),
            Ok(None) => ok(Value::Null),
            Err(m) => err(m),
        }
    }

    pub(crate) fn n_proc_wait(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_wait";
        check_arity_range(WHO, &args, 1, 2)?;
        let id = want_int(&args[0], WHO)?;
        let timeout_ms = parse_opt_timeout_ms(args.get(1), WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };

        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut poll_step = Duration::from_millis(1);
        let max_step = Duration::from_millis(15);

        let wait_res = loop {
            let mut st = h.state.lock().unwrap();
            if let Some(code) = st.exit_code {
                break Ok(code);
            }
            if let Some(child) = st.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(code)) => {
                        st.exit_code = Some(code);
                        st.child = None;
                        h.state_cv.notify_all();
                        break Ok(code);
                    }
                    Ok(None) => {}
                    Err(e) => break Err(format!("{}: {}", WHO, e)),
                }
            } else if let Some(code) = st.exit_code {
                break Ok(code);
            } else {
                break Ok(-1);
            }

            let step = if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    break Err(format!("{}: timed out", WHO));
                }
                poll_step.min(dl.saturating_duration_since(now))
            } else {
                poll_step
            };

            let _blocked = crate::sched::enter_blocked();
            let (guard, _timeout_res) = h.state_cv.wait_timeout(st, step).unwrap();
            drop(_blocked);
            drop(guard);
            if poll_step < max_step {
                poll_step = (poll_step * 2).min(max_step);
            }
        };

        match wait_res {
            Ok(code) => ok(Value::Int(code)),
            Err(m) => err(m),
        }
    }

    pub(crate) fn n_proc_kill(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_kill";
        check_arity_exact(WHO, &args, 1)?;
        let id = want_int(&args[0], WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        let kill_res = {
            let mut st = h.state.lock().unwrap();
            if st.exit_code.is_some() {
                Ok(())
            } else if let Some(mut child) = st.child.take() {
                drop(st);
                let res = child.kill_and_wait();
                let mut st2 = h.state.lock().unwrap();
                match res {
                    Ok(code) => {
                        st2.exit_code = Some(code);
                        h.state_cv.notify_all();
                        Ok(())
                    }
                    Err(msg) => {
                        if st2.exit_code.is_none() {
                            st2.exit_code = Some(-1);
                        }
                        h.state_cv.notify_all();
                        Err(format!("{}: {}", WHO, msg))
                    }
                }
            } else {
                Ok(())
            }
        };
        match kill_res {
            Ok(()) => ok(Value::Bool(true)),
            Err(m) => err(m),
        }
    }

    pub(crate) fn n_proc_resize(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_resize";
        check_arity_exact(WHO, &args, 3)?;
        let id = want_int(&args[0], WHO)?;
        let cols = want_int(&args[1], WHO)?;
        let rows = want_int(&args[2], WHO)?;
        if !(1..=65535).contains(&cols) || !(1..=65535).contains(&rows) {
            return err(format!(
                "{}: cols and rows must be between 1 and 65535, got {}x{}",
                WHO, cols, rows
            ));
        }
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        let Some(ref pty) = h.pty else {
            return err(format!(
                "{}: process handle {} was not spawned with pty: true",
                WHO, id
            ));
        };
        match pty.resize(cols as u16, rows as u16) {
            Ok(()) => ok(Value::Bool(true)),
            Err(msg) => err(format!("{}: {}", WHO, msg)),
        }
    }

    pub(crate) fn n_proc_pid(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_pid";
        check_arity_exact(WHO, &args, 1)?;
        let id = want_int(&args[0], WHO)?;
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        ok(Value::Int(h.pid))
    }

    pub(crate) fn n_proc_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "proc_close";
        check_arity_exact(WHO, &args, 1)?;
        let id = want_int(&args[0], WHO)?;
        let removed = table().lock().unwrap().remove(&id);
        let Some(h) = removed else {
            return err(format!(
                "{}: process handle {} is not open (already closed or invalid)",
                WHO, id
            ));
        };
        drop(h.stdin.lock().unwrap().take());
        h.stdout.close_by_parent();
        if let Some(ref e) = h.stderr {
            e.close_by_parent();
        }
        let child_opt = {
            let mut st = h.state.lock().unwrap();
            st.child.take()
        };
        if let Some(mut child) = child_opt {
            if let Ok(None) = child.try_wait() {
                let _ = child.kill_and_wait();
            }
            let mut st = h.state.lock().unwrap();
            if st.exit_code.is_none() {
                st.exit_code = Some(-1);
            }
            h.state_cv.notify_all();
        }
        if let Some(ref pty) = h.pty {
            pty.close_pty();
        }
        ok(Value::Bool(true))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn n_proc_spawn(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_spawn(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_write(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_write(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_close_stdin(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_close_stdin(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_read(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_read(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_read_err(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_read_err(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_read_line(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_read_line(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_try_wait(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_try_wait(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_wait(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_wait(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_kill(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_kill(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_pid(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_pid(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_close(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_close(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_proc_resize(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    host::n_proc_resize(ctx, args)
}
