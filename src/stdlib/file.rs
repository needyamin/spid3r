//! Opaque integer file-handle natives (`file_open`, `file_read`,
//! `file_read_line`, `file_write`, `file_pread`, `file_pwrite`, `file_seek`,
//! `file_tell`, `file_flush`, `file_fsync`, `file_fdatasync`, `file_truncate`,
//! `file_lock`, `file_unlock`, `file_close`), `dir_fsync`, and native
//! filesystem watcher builtins (`fs_watch`, `fs_watch_poll`, `fs_watch_close`).
//!
//! Mirrors the `Sock` handle table in `src/stdlib/net.rs` (Phase R7.1):
//! monotonic `i64` handle IDs (never reused), a cap on simultaneously open
//! handles, and `Result` (`ok(...)` / `err(...)`) returns for all I/O errors.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{want_int, want_str, NativeDef};
use crate::value::{collections, type_name, NativeCtx, Value};

const MAX_OPEN_FILES: usize = 1024;
const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

struct FileHandle {
    file: File,
    seq_lock: Mutex<()>,
    #[allow(dead_code)]
    path: String,
}

static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

fn table() -> &'static Mutex<HashMap<i64, Arc<FileHandle>>> {
    static T: OnceLock<Mutex<HashMap<i64, Arc<FileHandle>>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup(id: i64, who: &str) -> Result<Arc<FileHandle>, String> {
    table().lock().unwrap().get(&id).cloned().ok_or_else(|| {
        format!(
            "{}: handle {} is not open (already closed or invalid)",
            who, id
        )
    })
}

fn ok(v: Value) -> Result<Value, String> {
    collections::construct("ok", vec![v])
}

fn err(msg: impl Into<String>) -> Result<Value, String> {
    collections::construct("err", vec![Value::Str(msg.into().into())])
}

fn arity(who: &str, args: &[Value], n: usize) -> Result<(), String> {
    if args.len() != n {
        Err(format!(
            "{} expects {} argument(s), got {}",
            who,
            n,
            args.len()
        ))
    } else {
        Ok(())
    }
}

pub fn native_defs() -> Vec<NativeDef> {
    vec![
        ("file_open", n_file_open),
        ("file_read", n_file_read),
        ("file_read_line", n_file_read_line),
        ("file_write", n_file_write),
        ("file_pread", n_file_pread),
        ("file_pwrite", n_file_pwrite),
        ("file_seek", n_file_seek),
        ("file_tell", n_file_tell),
        ("file_flush", n_file_flush),
        ("file_fsync", n_file_fsync),
        ("file_fdatasync", n_file_fdatasync),
        ("file_truncate", n_file_truncate),
        ("dir_fsync", n_dir_fsync),
        ("file_lock", n_file_lock),
        ("file_unlock", n_file_unlock),
        ("file_close", n_file_close),
        ("fs_watch", n_fs_watch),
        ("fs_watch_poll", n_fs_watch_poll),
        ("fs_watch_close", n_fs_watch_close),
    ]
}

/// Reject Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`–`COM9`, `LPT1`–`LPT9`, `CONIN$`, `CONOUT$`) anywhere in `path` (case-
/// insensitive, ignoring trailing spaces/dots, extensions like `com1.txt`, and
/// NTFS ADS suffixes like `nul:stream`), so `write_file("com1", ...)` returns a
/// clean `err(...)` instead of silently discarding data or hanging (V10).
pub(crate) fn check_reserved_windows_device(path: &str, who: &str) -> Result<(), String> {
    for raw_comp in path.split(['/', '\\']) {
        if raw_comp.is_empty() {
            continue;
        }
        // Strip Windows drive prefix (e.g. `C:`) or NTFS alternate data stream (`name:ads`).
        let no_ads = match raw_comp.find(':') {
            Some(1) if raw_comp.as_bytes()[0].is_ascii_alphabetic() => {
                // Drive letter prefix like `C:` or `C:con`
                let rest = &raw_comp[2..];
                rest.split(':').next().unwrap_or("")
            }
            Some(pos) => &raw_comp[..pos],
            None => raw_comp,
        };
        let trimmed = no_ads.trim_end_matches([' ', '.']);
        let stem = trimmed.split('.').next().unwrap_or("");
        if is_windows_device_stem(stem) {
            return Err(format!(
                "{} '{}': reserved Windows device name is not allowed",
                who, path
            ));
        }
    }
    Ok(())
}

fn is_windows_device_stem(stem: &str) -> bool {
    match stem.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            let b = stem.as_bytes();
            let last = b[3];
            (b'1'..=b'9').contains(&last)
                && (stem[..3].eq_ignore_ascii_case("COM") || stem[..3].eq_ignore_ascii_case("LPT"))
        }
        6 => stem.eq_ignore_ascii_case("CONIN$"),
        7 => stem.eq_ignore_ascii_case("CONOUT$"),
        _ => false,
    }
}

/// `file_open(path, mode?)` -> `ok(handle)` / `err(msg)`.
/// Supported modes: `"r"`, `"w"`, `"a"`, `"r+"`, `"w+"`, `"a+"` (and `"b"` variants).
pub(crate) fn n_file_open(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_open";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let path = want_str(&args[0], WHO)?;
    if let Err(msg) = check_reserved_windows_device(&path, WHO) {
        return err(msg);
    }
    let mode = match args.get(1) {
        None | Some(Value::Null) => "r".to_string(),
        Some(v) => want_str(v, WHO)?,
    };
    let mut opts = OpenOptions::new();
    match mode.as_str() {
        "r" | "rb" => {
            opts.read(true);
        }
        "w" | "wb" => {
            opts.write(true).create(true).truncate(true);
        }
        "a" | "ab" => {
            opts.append(true).create(true);
        }
        "r+" | "rb+" | "r+b" => {
            opts.read(true).write(true);
        }
        "w+" | "wb+" | "w+b" => {
            opts.read(true).write(true).create(true).truncate(true);
        }
        "a+" | "ab+" | "a+b" => {
            opts.read(true).append(true).create(true);
        }
        other => {
            return err(format!(
                "{}: unsupported mode {:?} (expected r, w, a, r+, w+, a+)",
                WHO, other
            ));
        }
    }
    {
        let t = table().lock().unwrap();
        if t.len() >= MAX_OPEN_FILES {
            return err(format!(
                "{}: too many open file handles (limit {})",
                WHO, MAX_OPEN_FILES
            ));
        }
    }
    match opts.open(&path) {
        Ok(file) => {
            let mut t = table().lock().unwrap();
            if t.len() >= MAX_OPEN_FILES {
                return err(format!(
                    "{}: too many open file handles (limit {})",
                    WHO, MAX_OPEN_FILES
                ));
            }
            let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
            t.insert(
                id,
                Arc::new(FileHandle {
                    file,
                    seq_lock: Mutex::new(()),
                    path,
                }),
            );
            ok(Value::Int(id))
        }
        Err(e) => err(format!("{} '{}': {}", WHO, path, e)),
    }
}

/// Internal helper for `yamring_rt` host fallback to detect an open Spid3r file handle.
#[cfg_attr(any(unix, target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn has_handle(id: i64) -> bool {
    table().lock().unwrap().contains_key(&id)
}

/// Internal helper for `yamring_rt` on Unix/YamOS to extract the raw fd of an open file handle.
#[cfg(unix)]
pub(crate) fn raw_fd_of_file(id: i64) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    table().lock().unwrap().get(&id).map(|h| h.file.as_raw_fd())
}

/// Internal helper for `yamring_rt` positional read directly into a caller-provided slice.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn pread_handle_into(id: i64, dst: &mut [u8], offset: u64) -> Result<usize, String> {
    #[cfg(any(unix, windows))]
    {
        let h = lookup(id, "yamring_submit_pread_iobuf")?;
        if offset.checked_add(dst.len() as u64).is_none() {
            return Err("yamring_submit_pread_iobuf: file offset overflow".into());
        }
        pread_at(&h.file, offset, dst).map_err(|e| format!("yamring_submit_pread_iobuf: {}", e))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (id, dst, offset);
        Err("yamring_submit_pread_iobuf: not supported on this platform".into())
    }
}

/// Internal helper for `yamring_rt` positional write directly from a caller-provided slice.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn pwrite_handle_from(id: i64, src: &[u8], offset: u64) -> Result<usize, String> {
    #[cfg(any(unix, windows))]
    {
        let h = lookup(id, "yamring_submit_pwrite_iobuf")?;
        if offset.checked_add(src.len() as u64).is_none() {
            return Err("yamring_submit_pwrite_iobuf: file offset overflow".into());
        }
        pwrite_all_at(&h.file, offset, src)
            .map_err(|e| format!("yamring_submit_pwrite_iobuf: {}", e))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (id, src, offset);
        Err("yamring_submit_pwrite_iobuf: not supported on this platform".into())
    }
}

/// Internal helper for `yamring_rt` data-only durable flush (`fdatasync` / `FlushFileBuffers`).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn fdatasync_handle(id: i64) -> Result<(), String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let h = lookup(id, "yamring_submit_fsync")?;
        h.file
            .sync_data()
            .map_err(|e| format!("yamring_submit_fsync: {}", e))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        Err("yamring_submit_fsync: not supported on wasm32".into())
    }
}

/// Internal helper for streaming an open file handle into an HTTP chunked response (`NET-02`).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn read_handle_bytes(id: i64, max_n: usize) -> Result<Vec<u8>, String> {
    let h = lookup(id, "file_read")?;
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    let mut buf = vec![0u8; max_n.min(MAX_READ_BYTES)];
    match f.read(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            Ok(buf)
        }
        Err(e) => Err(format!("file_read: {}", e)),
    }
}

/// `file_read(id, max_bytes)` -> `ok(bytes)` / `err(msg)`.
fn n_file_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_read";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let max_n = want_int(&args[1], WHO)?;
    if max_n < 0 || (max_n as usize) > MAX_READ_BYTES {
        return err(format!(
            "{}: max_bytes must be between 0 and {}, got {}",
            WHO, MAX_READ_BYTES, max_n
        ));
    }
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    let mut buf = vec![0u8; max_n as usize];
    match f.read(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            ok(Value::Bytes(crate::value::new_acyclic_ref(buf)))
        }
        Err(e) => err(format!("{}: {}", WHO, e)),
    }
}

/// `file_read_line(id)` -> `ok(string_or_null)` / `err(msg)`.
/// Reads up to `\n` (stripping trailing `\n` / `\r\n`) without over-buffering
/// past the newline so `file_tell` / `file_seek` stay exact. Returns `ok(null)`
/// at EOF.
fn n_file_read_line(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_read_line";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match f.read(&mut byte) {
            Ok(0) => {
                if buf.is_empty() {
                    return ok(Value::Null);
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_LINE_BYTES {
                    return err(format!(
                        "{}: line exceeds {} byte limit",
                        WHO, MAX_LINE_BYTES
                    ));
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return err(format!("{}: {}", WHO, e)),
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let s = String::from_utf8_lossy(&buf).into_owned();
    ok(Value::Str(s.into()))
}

/// `file_write(id, data, off?, len?)` -> `ok(bytes_written)` / `err(msg)`.
/// Accepts `string`, `bytes`, `iobuf`, or `arena_slice` with optional zero-copy
/// `(off, len)` sub-slice selection.
fn n_file_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_write";
    if !(2..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 2 to 4 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    collections::with_byte_slice(&args[1], args.get(2), args.get(3), WHO, |slice| {
        let _seq = h.seq_lock.lock().unwrap();
        let mut f = &h.file;
        match f.write_all(slice) {
            Ok(()) => ok(Value::Int(slice.len() as i64)),
            Err(e) => err(format!("{}: {}", WHO, e)),
        }
    })
}

#[cfg(any(unix, windows))]
fn pread_at(file: &File, offset: u64, dst: &mut [u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;

    let mut total = 0usize;
    while total < dst.len() {
        let pos = offset.checked_add(total as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset overflow")
        })?;
        #[cfg(unix)]
        let res = file.read_at(&mut dst[total..], pos);
        #[cfg(windows)]
        let res = file.seek_read(&mut dst[total..], pos);
        match res {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(any(unix, windows))]
fn pwrite_all_at(file: &File, offset: u64, src: &[u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;

    let mut total = 0usize;
    while total < src.len() {
        let pos = offset.checked_add(total as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "offset overflow")
        })?;
        #[cfg(unix)]
        let res = file.write_at(&src[total..], pos);
        #[cfg(windows)]
        let res = file.seek_write(&src[total..], pos);
        match res {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// `file_pread(id, offset, buf, buf_off?, len?)` -> `ok(bytes_read)` / `err(msg)`.
/// Lock-free positional read directly into `bytes`, `iobuf`, or `arena_slice`.
///
/// Platform cursor note: on Unix/YamOS (`read_at`), the sequential file cursor
/// is untouched. On Windows (`seek_read`), the OS updates the handle's current
/// byte offset, so callers mixing positional and sequential I/O on the same
/// handle should call `file_seek` or use separate handles.
fn n_file_pread(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_pread";
    if !(3..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 to 5 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let offset = want_int(&args[1], WHO)?;
    if offset < 0 {
        return err(format!("{}: negative file offset {}", WHO, offset));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        collections::with_byte_slice_mut(&args[2], args.get(3), args.get(4), WHO, |_slice| {
            Ok((0, err(format!("{}: not supported on wasm32", WHO))?))
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        collections::with_byte_slice_mut(&args[2], args.get(3), args.get(4), WHO, |slice| {
            if slice.len() > MAX_READ_BYTES {
                return Ok((
                    0,
                    err(format!(
                        "{}: read length {} exceeds {} byte limit",
                        WHO,
                        slice.len(),
                        MAX_READ_BYTES
                    ))?,
                ));
            }
            if (offset as u64).checked_add(slice.len() as u64).is_none() {
                return Ok((0, err(format!("{}: file offset overflow", WHO))?));
            }
            if slice.is_empty() {
                return Ok((0, ok(Value::Int(0))?));
            }
            #[cfg(any(unix, windows))]
            {
                match pread_at(&h.file, offset as u64, slice) {
                    Ok(n) => Ok((n, ok(Value::Int(n as i64))?)),
                    Err(e) => Ok((0, err(format!("{}: {}", WHO, e))?)),
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = &h;
                Ok((0, err(format!("{}: not supported on this platform", WHO))?))
            }
        })
    }
}

/// `file_pwrite(id, offset, data, src_off?, len?)` -> `ok(bytes_written)` / `err(msg)`.
/// Lock-free positional write directly from `string`, `bytes`, `iobuf`, or `arena_slice`.
///
/// Platform cursor note: on Unix/YamOS (`write_at`), the sequential file cursor
/// is untouched. On Windows (`seek_write`), the OS updates the handle's current
/// byte offset, so callers mixing positional and sequential I/O on the same
/// handle should call `file_seek` or use separate handles.
fn n_file_pwrite(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_pwrite";
    if !(3..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 to 5 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let offset = want_int(&args[1], WHO)?;
    if offset < 0 {
        return err(format!("{}: negative file offset {}", WHO, offset));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        collections::with_byte_slice(&args[2], args.get(3), args.get(4), WHO, |_slice| {
            err(format!("{}: not supported on wasm32", WHO))
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        collections::with_byte_slice(&args[2], args.get(3), args.get(4), WHO, |slice| {
            if (offset as u64).checked_add(slice.len() as u64).is_none() {
                return err(format!("{}: file offset overflow", WHO));
            }
            #[cfg(any(unix, windows))]
            {
                match pwrite_all_at(&h.file, offset as u64, slice) {
                    Ok(n) => ok(Value::Int(n as i64)),
                    Err(e) => err(format!("{}: {}", WHO, e)),
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = &h;
                err(format!("{}: not supported on this platform", WHO))
            }
        })
    }
}

/// `file_fdatasync(id)` -> `ok(true)` / `err(msg)` (data-only durable flush;
/// `fdatasync` on Unix/YamOS, `FlushFileBuffers` via `File::sync_data` on Windows).
fn n_file_fdatasync(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_fdatasync";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        err(format!("{}: not supported on wasm32", WHO))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        match h.file.sync_data() {
            Ok(()) => ok(Value::Bool(true)),
            Err(e) => err(format!("{}: {}", WHO, e)),
        }
    }
}

/// `file_truncate(id, len)` -> `ok(true)` / `err(msg)`.
fn n_file_truncate(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_truncate";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let len = want_int(&args[1], WHO)?;
    if len < 0 {
        return err(format!("{}: negative length {}", WHO, len));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        err(format!("{}: not supported on wasm32", WHO))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let h = match lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };
        match h.file.set_len(len as u64) {
            Ok(()) => ok(Value::Bool(true)),
            Err(e) => err(format!("{}: {}", WHO, e)),
        }
    }
}

/// `dir_fsync(path)` -> `ok(true)` / `err(msg)`.
/// On Unix, opens the directory and calls `sync_all()`. On Windows, validates
/// the path exists and is a directory (NTFS journals directory entries
/// atomically and unprivileged `FlushFileBuffers` on directory handles fails).
pub(crate) fn n_dir_fsync(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "dir_fsync";
    arity(WHO, &args, 1)?;
    let path = want_str(&args[0], WHO)?;
    if let Err(msg) = check_reserved_windows_device(&path, WHO) {
        return err(msg);
    }
    #[cfg(target_arch = "wasm32")]
    {
        err(format!("{}: not supported on wasm32", WHO))
    }
    #[cfg(all(not(target_arch = "wasm32"), unix))]
    {
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) => return err(format!("{} '{}': {}", WHO, path, e)),
        };
        match f.metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return err(format!("{} '{}': not a directory", WHO, path)),
            Err(e) => return err(format!("{} '{}': {}", WHO, path, e)),
        }
        match f.sync_all() {
            Ok(()) => ok(Value::Bool(true)),
            Err(e) => err(format!("{} '{}': {}", WHO, path, e)),
        }
    }
    #[cfg(all(not(target_arch = "wasm32"), windows))]
    {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => ok(Value::Bool(true)),
            Ok(_) => err(format!("{} '{}': not a directory", WHO, path)),
            Err(e) => err(format!("{} '{}': {}", WHO, path, e)),
        }
    }
    #[cfg(not(any(target_arch = "wasm32", unix, windows)))]
    {
        err(format!("{}: not supported on this platform", WHO))
    }
}

/// `file_seek(id, pos, whence?)` -> `ok(new_pos)` / `err(msg)`.
/// `whence`: `"start"` / `0` (default), `"cur"` / `1`, or `"end"` / `2`.
fn n_file_seek(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_seek";
    if !(2..=3).contains(&args.len()) {
        return Err(format!(
            "{} expects 2 or 3 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let pos = want_int(&args[1], WHO)?;
    let target = match args.get(2) {
        None | Some(Value::Null) | Some(Value::Int(0)) => {
            if pos < 0 {
                return err(format!("{}: negative seek offset {} from start", WHO, pos));
            }
            SeekFrom::Start(pos as u64)
        }
        Some(Value::Int(1)) => SeekFrom::Current(pos),
        Some(Value::Int(2)) => SeekFrom::End(pos),
        Some(Value::Str(s)) => match s.as_ref() {
            "start" | "set" | "SEEK_SET" => {
                if pos < 0 {
                    return err(format!("{}: negative seek offset {} from start", WHO, pos));
                }
                SeekFrom::Start(pos as u64)
            }
            "cur" | "current" | "SEEK_CUR" => SeekFrom::Current(pos),
            "end" | "SEEK_END" => SeekFrom::End(pos),
            other => {
                return err(format!(
                    "{}: unknown whence {:?} (expected start, cur, or end)",
                    WHO, other
                ))
            }
        },
        Some(other) => {
            return Err(format!(
                "{} expects a string or int whence, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    match f.seek(target) {
        Ok(new_pos) => ok(Value::Int(new_pos as i64)),
        Err(e) => err(format!("{}: {}", WHO, e)),
    }
}

/// `file_tell(id)` -> `ok(pos)` / `err(msg)`.
fn n_file_tell(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_tell";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    match f.stream_position() {
        Ok(pos) => ok(Value::Int(pos as i64)),
        Err(e) => err(format!("{}: {}", WHO, e)),
    }
}

/// `file_flush(id)` -> `ok(true)` / `err(msg)`.
fn n_file_flush(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_flush";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let _seq = h.seq_lock.lock().unwrap();
    let mut f = &h.file;
    match f.flush() {
        Ok(()) => ok(Value::Bool(true)),
        Err(e) => err(format!("{}: {}", WHO, e)),
    }
}

/// `file_fsync(id)` -> `ok(true)` / `err(msg)` (R7.1b: `FlushFileBuffers` on
/// Windows, `fsync` on Unix).
fn n_file_fsync(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_fsync";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let f = &h.file;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn FlushFileBuffers(hfile: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: `f` is an open `std::fs::File`, so `as_raw_handle()` is a valid OS handle.
        let rc = unsafe { FlushFileBuffers(f.as_raw_handle()) };
        if rc != 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn fsync(fd: i32) -> i32;
        }
        // SAFETY: `f` is an open `std::fs::File`, so `as_raw_fd()` is a valid fd.
        let rc = unsafe { fsync(f.as_raw_fd()) };
        if rc == 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        match f.sync_all() {
            Ok(()) => ok(Value::Bool(true)),
            Err(e) => err(format!("{}: {}", WHO, e)),
        }
    }
}

#[cfg(windows)]
mod win_lock {
    #[repr(C)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub hevent: *mut std::ffi::c_void,
    }

    pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn LockFileEx(
            hfile: *mut std::ffi::c_void,
            dwflags: u32,
            dwreserved: u32,
            nnumberofbytestolocklow: u32,
            nnumberofbytestolockhigh: u32,
            lpoverlapped: *mut Overlapped,
        ) -> i32;
        pub fn UnlockFileEx(
            hfile: *mut std::ffi::c_void,
            dwreserved: u32,
            nnumberofbytestounlocklow: u32,
            nnumberofbytestounlockhigh: u32,
            lpoverlapped: *mut Overlapped,
        ) -> i32;
    }
}

/// `file_lock(id, exclusive?)` -> `ok(true)` / `err(msg)` (R7.1b: `LockFileEx`
/// on Windows, `flock` on Unix).
fn n_file_lock(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_lock";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let exclusive = match args.get(1) {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            return Err(format!(
                "{} expects a boolean exclusive flag, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let f = &h.file;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let mut ov = win_lock::Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            hevent: std::ptr::null_mut(),
        };
        let flags = if exclusive {
            win_lock::LOCKFILE_EXCLUSIVE_LOCK
        } else {
            0
        };
        // SAFETY: `f` is an open file handle and `ov` is a valid zeroed OVERLAPPED struct.
        let rc = unsafe {
            win_lock::LockFileEx(f.as_raw_handle(), flags, 0, u32::MAX, u32::MAX, &mut ov)
        };
        if rc != 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        const LOCK_SH: i32 = 1;
        const LOCK_EX: i32 = 2;
        extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        let op = if exclusive { LOCK_EX } else { LOCK_SH };
        // SAFETY: `f` is an open file descriptor.
        let rc = unsafe { flock(f.as_raw_fd(), op) };
        if rc == 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (f, exclusive);
        err(format!("{}: not supported on this platform", WHO))
    }
}

/// `file_unlock(id)` -> `ok(true)` / `err(msg)`.
fn n_file_unlock(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_unlock";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let h = match lookup(id, WHO) {
        Ok(h) => h,
        Err(m) => return err(m),
    };
    let f = &h.file;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let mut ov = win_lock::Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            hevent: std::ptr::null_mut(),
        };
        // SAFETY: `f` is an open file handle and `ov` is a valid zeroed OVERLAPPED struct.
        let rc =
            unsafe { win_lock::UnlockFileEx(f.as_raw_handle(), 0, u32::MAX, u32::MAX, &mut ov) };
        if rc != 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        const LOCK_UN: i32 = 8;
        extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        // SAFETY: `f` is an open file descriptor.
        let rc = unsafe { flock(f.as_raw_fd(), LOCK_UN) };
        if rc == 0 {
            ok(Value::Bool(true))
        } else {
            err(format!("{}: {}", WHO, std::io::Error::last_os_error()))
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = f;
        err(format!("{}: not supported on this platform", WHO))
    }
}

/// `file_close(id)` -> `ok(true)` / `err(msg)`.
fn n_file_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "file_close";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let removed = table().lock().unwrap().remove(&id);
    match removed {
        Some(_) => ok(Value::Bool(true)),
        None => err(format!(
            "{}: handle {} is not open (already closed or invalid)",
            WHO, id
        )),
    }
}

// ============================================================================
// Native Filesystem Watcher (`fs_watch`, `fs_watch_poll`, `fs_watch_close`)
// ============================================================================

#[cfg(target_arch = "wasm32")]
pub(crate) fn n_fs_watch(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "fs_watch";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let _path = want_str(&args[0], WHO)?;
    if args.len() == 2 && !matches!(&args[1], Value::Null | Value::Map(_)) {
        return Err(format!(
            "{}: opts must be a map, found {}",
            WHO,
            type_name(&args[1])
        ));
    }
    err(format!("{}: not supported on wasm32", WHO))
}

#[cfg(target_arch = "wasm32")]
fn n_fs_watch_poll(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "fs_watch_poll";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let _id = want_int(&args[0], WHO)?;
    if args.len() == 2 && !matches!(&args[1], Value::Null) {
        let ms = want_int(&args[1], WHO)?;
        if ms < 0 {
            return Err(format!("{}: timeout_ms must be >= 0, got {}", WHO, ms));
        }
    }
    err(format!("{}: not supported on wasm32", WHO))
}

#[cfg(target_arch = "wasm32")]
fn n_fs_watch_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "fs_watch_close";
    arity(WHO, &args, 1)?;
    let _id = want_int(&args[0], WHO)?;
    err(format!("{}: not supported on wasm32", WHO))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn n_fs_watch(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    fs_watch_impl::n_fs_watch(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_fs_watch_poll(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    fs_watch_impl::n_fs_watch_poll(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
fn n_fs_watch_close(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    fs_watch_impl::n_fs_watch_close(ctx, args)
}

#[cfg(not(target_arch = "wasm32"))]
mod fs_watch_impl {
    use super::{check_reserved_windows_device, err, ok};
    use crate::stdlib::{want_int, want_str};
    use crate::value::{collections, new_ref, type_name, MapKey, NativeCtx, Value};
    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const MAX_FS_WATCHERS: usize = 64;

    #[derive(Clone, Debug)]
    struct WatchEvent {
        kind: &'static str,
        path: String,
        rel: String,
        old_path: Option<String>,
        ts_ms: u64,
    }

    struct PendingEvent {
        last_updated: Instant,
        event: WatchEvent,
    }

    struct WatchState {
        queue: VecDeque<WatchEvent>,
        pending: Vec<PendingEvent>,
        closed: bool,
        backend_err: Option<String>,
    }

    trait StopSignal: Send + Sync {
        fn signal_stop(&self);
    }

    struct WatchShared {
        root_display: PathBuf,
        ignore: Vec<String>,
        debounce_ms: u64,
        state: Mutex<WatchState>,
        cv: Condvar,
    }

    struct WatchHandle {
        shared: Arc<WatchShared>,
        stopper: Box<dyn StopSignal>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    static NEXT_WATCH_HANDLE: AtomicI64 = AtomicI64::new(1);

    fn watch_table() -> &'static Mutex<HashMap<i64, Arc<WatchHandle>>> {
        static T: OnceLock<Mutex<HashMap<i64, Arc<WatchHandle>>>> = OnceLock::new();
        T.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn watch_lookup(id: i64, who: &str) -> Result<Arc<WatchHandle>, String> {
        watch_table()
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "{}: watcher {} is not open (already closed or invalid)",
                    who, id
                )
            })
    }

    fn now_epoch_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn strip_verbatim_prefix(s: String) -> String {
        #[cfg(windows)]
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{}", rest);
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
        s
    }

    fn normalize_rel(raw: &str) -> String {
        let mut s = raw.replace('\\', "/");
        while let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        }
        s.trim_start_matches('/').to_string()
    }

    fn glob_match(pattern: &str, text: &str) -> bool {
        let p: Vec<char> = pattern.chars().collect();
        let t: Vec<char> = text.chars().collect();
        let (mut pi, mut ti) = (0usize, 0usize);
        let (mut star_p, mut star_t) = (None, 0usize);
        while ti < t.len() {
            if pi < p.len() && p[pi] == t[ti] {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star_p = Some(pi);
                star_t = ti;
                pi += 1;
            } else if let Some(sp) = star_p {
                pi = sp + 1;
                star_t += 1;
                ti = star_t;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }

    fn matches_ignore(rel: &str, ignore: &[String]) -> bool {
        if rel.is_empty() {
            return false;
        }
        let file_name = rel.rsplit('/').next().unwrap_or(rel);
        for raw_pat in ignore {
            let pat = raw_pat.replace('\\', "/");
            let pat = pat.trim_matches('/');
            if pat.is_empty() {
                continue;
            }
            if pat.contains('*') {
                if glob_match(pat, rel) || glob_match(pat, file_name) {
                    return true;
                }
                if rel.split('/').any(|seg| glob_match(pat, seg)) {
                    return true;
                }
            } else if rel == pat
                || (rel.starts_with(pat) && rel.as_bytes().get(pat.len()) == Some(&b'/'))
                || rel.split('/').any(|seg| seg == pat)
            {
                return true;
            }
        }
        false
    }

    impl WatchShared {
        fn full_path_for(&self, rel: &str) -> String {
            if rel.is_empty() {
                strip_verbatim_prefix(self.root_display.to_string_lossy().into_owned())
            } else {
                let mut pb = self.root_display.clone();
                for seg in rel.split('/') {
                    if !seg.is_empty() {
                        pb.push(seg);
                    }
                }
                strip_verbatim_prefix(pb.to_string_lossy().into_owned())
            }
        }

        fn push_event(&self, kind: &'static str, rel_raw: &str, old_rel_raw: Option<&str>) {
            let rel = normalize_rel(rel_raw);
            let old_rel = old_rel_raw.map(normalize_rel);
            let rel_ignored = matches_ignore(&rel, &self.ignore);
            let old_ignored = old_rel
                .as_deref()
                .map(|r| matches_ignore(r, &self.ignore))
                .unwrap_or(true);
            if rel_ignored && old_ignored {
                return;
            }
            let full_path = self.full_path_for(&rel);
            let old_path = old_rel.as_deref().map(|r| self.full_path_for(r));
            let ev = WatchEvent {
                kind,
                path: full_path,
                rel,
                old_path,
                ts_ms: now_epoch_ms(),
            };

            let mut st = self.state.lock().unwrap();
            if st.closed {
                return;
            }
            if self.debounce_ms == 0 {
                if let Some(back) = st.queue.back_mut() {
                    if back.rel == ev.rel && back.kind == ev.kind && back.old_path == ev.old_path {
                        back.ts_ms = ev.ts_ms;
                        return;
                    }
                }
                st.queue.push_back(ev);
            } else {
                let now = Instant::now();
                if let Some(pos) = st.pending.iter().position(|p| p.event.rel == ev.rel) {
                    let prev_kind = st.pending[pos].event.kind;
                    st.pending[pos].last_updated = now;
                    match (prev_kind, ev.kind) {
                        ("create", "modify") => {
                            st.pending[pos].event.ts_ms = ev.ts_ms;
                        }
                        _ => {
                            st.pending[pos].event = ev;
                        }
                    }
                } else {
                    st.pending.push(PendingEvent {
                        last_updated: now,
                        event: ev,
                    });
                }
            }
            self.cv.notify_all();
        }

        #[allow(dead_code)]
        fn set_backend_error(&self, msg: String) {
            let mut st = self.state.lock().unwrap();
            if !st.closed && st.backend_err.is_none() {
                st.backend_err = Some(msg);
                self.cv.notify_all();
            }
        }
    }

    fn flush_mature_pending(
        st: &mut WatchState,
        debounce: Duration,
        now: Instant,
    ) -> Option<Instant> {
        if st.pending.is_empty() {
            return None;
        }
        let mut next_ready: Option<Instant> = None;
        let mut remaining = Vec::with_capacity(st.pending.len());
        for p in st.pending.drain(..) {
            let ready_at = p.last_updated + debounce;
            if now >= ready_at {
                st.queue.push_back(p.event);
            } else {
                next_ready = Some(match next_ready {
                    Some(cur) if cur <= ready_at => cur,
                    _ => ready_at,
                });
                remaining.push(p);
            }
        }
        st.pending = remaining;
        next_ready
    }

    fn event_to_value(ev: WatchEvent) -> Value {
        let entries = vec![
            (
                MapKey::Str(collections::intern_key("kind")),
                Value::Str(ev.kind.into()),
            ),
            (
                MapKey::Str(collections::intern_key("path")),
                Value::Str(ev.path.into()),
            ),
            (
                MapKey::Str(collections::intern_key("rel")),
                Value::Str(ev.rel.into()),
            ),
            (
                MapKey::Str(collections::intern_key("old_path")),
                match ev.old_path {
                    Some(op) => Value::Str(op.into()),
                    None => Value::Null,
                },
            ),
            (
                MapKey::Str(collections::intern_key("ts_ms")),
                Value::Int(ev.ts_ms as i64),
            ),
        ];
        Value::Map(new_ref(collections::MapData::from_entries(entries)))
    }

    struct WatchOpts {
        recursive: bool,
        ignore: Vec<String>,
        debounce_ms: u64,
    }

    fn parse_watch_opts(args: &[Value], who: &str) -> Result<WatchOpts, String> {
        let mut recursive = true;
        let mut ignore = vec![
            ".git".to_string(),
            "target".to_string(),
            "node_modules".to_string(),
        ];
        let mut debounce_ms = 0u64;

        if args.len() == 2 && !matches!(&args[1], Value::Null) {
            let Value::Map(opts) = &args[1] else {
                return Err(format!(
                    "{}: opts must be a map, found {}",
                    who,
                    type_name(&args[1])
                ));
            };
            let entries = opts.lock().unwrap().clone_entries();
            for (k, v) in entries {
                match k.display().as_str() {
                    "recursive" => match v {
                        Value::Bool(b) => recursive = b,
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "{}: 'recursive' must be a bool, found {}",
                                who,
                                type_name(&other)
                            ));
                        }
                    },
                    "ignore" => match v {
                        Value::List(list_ref) | Value::VecDyn(list_ref) => {
                            let guard = list_ref.lock().unwrap();
                            let mut parsed = Vec::with_capacity(guard.len());
                            for item in guard.iter_values() {
                                parsed.push(want_str(&item, who)?);
                            }
                            ignore = parsed;
                        }
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "{}: 'ignore' must be a list<string>, found {}",
                                who,
                                type_name(&other)
                            ));
                        }
                    },
                    "debounce_ms" => match v {
                        Value::Null => {}
                        other => {
                            let ms = want_int(&other, who)?;
                            if ms < 0 {
                                return Err(format!(
                                    "{}: 'debounce_ms' must be >= 0, got {}",
                                    who, ms
                                ));
                            }
                            debounce_ms = ms as u64;
                        }
                    },
                    other => {
                        return Err(format!("{}: unknown option '{}'", who, other));
                    }
                }
            }
        }

        Ok(WatchOpts {
            recursive,
            ignore,
            debounce_ms,
        })
    }

    pub(crate) fn n_fs_watch(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "fs_watch";
        if !(1..=2).contains(&args.len()) {
            return Err(format!(
                "{} expects 1 or 2 arguments, got {}",
                WHO,
                args.len()
            ));
        }
        let path_str = want_str(&args[0], WHO)?;
        if let Err(msg) = check_reserved_windows_device(&path_str, WHO) {
            return err(msg);
        }
        let opts = parse_watch_opts(&args, WHO)?;

        let root_input = PathBuf::from(&path_str);
        let meta = match std::fs::metadata(&root_input) {
            Ok(m) => m,
            Err(e) => return err(format!("{}: cannot watch '{}': {}", WHO, path_str, e)),
        };
        if !meta.is_dir() {
            return err(format!("{}: '{}' is not a directory", WHO, path_str));
        }
        let root_canon = std::fs::canonicalize(&root_input).unwrap_or(root_input);

        {
            let tbl = watch_table().lock().unwrap();
            if tbl.len() >= MAX_FS_WATCHERS {
                return err(format!(
                    "{}: too many open watchers (max {})",
                    WHO, MAX_FS_WATCHERS
                ));
            }
        }

        let shared = Arc::new(WatchShared {
            root_display: PathBuf::from(strip_verbatim_prefix(
                root_canon.to_string_lossy().into_owned(),
            )),
            ignore: opts.ignore,
            debounce_ms: opts.debounce_ms,
            state: Mutex::new(WatchState {
                queue: VecDeque::new(),
                pending: Vec::new(),
                closed: false,
                backend_err: None,
            }),
            cv: Condvar::new(),
        });

        let (stopper, thread) = match start_backend(&root_canon, opts.recursive, &shared) {
            Ok(pair) => pair,
            Err(msg) => return err(format!("{}: {}", WHO, msg)),
        };

        let id = NEXT_WATCH_HANDLE.fetch_add(1, Ordering::Relaxed);
        let handle = Arc::new(WatchHandle {
            shared,
            stopper,
            thread: Mutex::new(Some(thread)),
        });

        {
            let mut tbl = watch_table().lock().unwrap();
            if tbl.len() >= MAX_FS_WATCHERS {
                drop(tbl);
                handle.stopper.signal_stop();
                if let Some(jh) = handle.thread.lock().unwrap().take() {
                    let _ = jh.join();
                }
                return err(format!(
                    "{}: too many open watchers (max {})",
                    WHO, MAX_FS_WATCHERS
                ));
            }
            tbl.insert(id, handle);
        }

        ok(Value::Int(id))
    }

    pub(crate) fn n_fs_watch_poll(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "fs_watch_poll";
        if !(1..=2).contains(&args.len()) {
            return Err(format!(
                "{} expects 1 or 2 arguments, got {}",
                WHO,
                args.len()
            ));
        }
        let id = want_int(&args[0], WHO)?;
        let timeout_ms: Option<u64> = match args.get(1) {
            None | Some(Value::Null) => None,
            Some(v) => {
                let ms = want_int(v, WHO)?;
                if ms < 0 {
                    return Err(format!("{}: timeout_ms must be >= 0, got {}", WHO, ms));
                }
                Some(ms as u64)
            }
        };

        let handle = match watch_lookup(id, WHO) {
            Ok(h) => h,
            Err(m) => return err(m),
        };

        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let debounce = Duration::from_millis(handle.shared.debounce_ms);
        let mut st = handle.shared.state.lock().unwrap();

        loop {
            let now = Instant::now();
            let next_pending = if handle.shared.debounce_ms > 0 {
                flush_mature_pending(&mut st, debounce, now)
            } else {
                None
            };

            if !st.queue.is_empty() {
                let events: Vec<Value> = st.queue.drain(..).map(event_to_value).collect();
                drop(st);
                return ok(collections::make_list(events));
            }

            if let Some(ref e) = st.backend_err {
                let msg = format!("{}: {}", WHO, e);
                drop(st);
                return err(msg);
            }

            if st.closed {
                drop(st);
                return ok(collections::make_list(Vec::new()));
            }

            if let Some(dl) = deadline {
                if now >= dl {
                    drop(st);
                    return ok(collections::make_list(Vec::new()));
                }
                let wake_at = match next_pending {
                    Some(pr) if pr < dl => pr,
                    _ => dl,
                };
                let wait_dur = wake_at.saturating_duration_since(now);
                let _blocked = crate::sched::enter_blocked();
                let (guard, _) = handle.shared.cv.wait_timeout(st, wait_dur).unwrap();
                drop(_blocked);
                st = guard;
            } else if let Some(wake_at) = next_pending {
                let wait_dur = wake_at.saturating_duration_since(now);
                let _blocked = crate::sched::enter_blocked();
                let (guard, _) = handle.shared.cv.wait_timeout(st, wait_dur).unwrap();
                drop(_blocked);
                st = guard;
            } else {
                let _blocked = crate::sched::enter_blocked();
                st = handle.shared.cv.wait(st).unwrap();
                drop(_blocked);
            }
        }
    }

    pub(crate) fn n_fs_watch_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
        const WHO: &str = "fs_watch_close";
        if args.len() != 1 {
            return Err(format!("{} expects 1 argument(s), got {}", WHO, args.len()));
        }
        let id = want_int(&args[0], WHO)?;
        let removed = watch_table().lock().unwrap().remove(&id);
        match removed {
            Some(handle) => {
                {
                    let mut st = handle.shared.state.lock().unwrap();
                    st.closed = true;
                    handle.shared.cv.notify_all();
                }
                handle.stopper.signal_stop();
                let jh = handle.thread.lock().unwrap().take();
                if let Some(jh) = jh {
                    let _blocked = crate::sched::enter_blocked();
                    let _ = jh.join();
                }
                ok(Value::Bool(true))
            }
            None => err(format!(
                "{}: watcher {} is not open (already closed or invalid)",
                WHO, id
            )),
        }
    }

    // ------------------------------------------------------------------------
    // Windows Backend: ReadDirectoryChangesW + Overlapped + CancelIoEx
    // ------------------------------------------------------------------------
    #[cfg(windows)]
    fn start_backend(
        root: &Path,
        recursive: bool,
        shared: &Arc<WatchShared>,
    ) -> Result<(Box<dyn StopSignal>, JoinHandle<()>), String> {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        const INVALID_HANDLE_VALUE: isize = -1;
        const FILE_LIST_DIRECTORY: u32 = 0x0001;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
        const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
        const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
        const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
        const WAIT_OBJECT_0: u32 = 0;
        const INFINITE: u32 = 0xFFFF_FFFF;
        const ERROR_IO_PENDING: i32 = 997;
        const ERROR_OPERATION_ABORTED: i32 = 995;
        const FILE_ACTION_ADDED: u32 = 1;
        const FILE_ACTION_REMOVED: u32 = 2;
        const FILE_ACTION_MODIFIED: u32 = 3;
        const FILE_ACTION_RENAMED_OLD_NAME: u32 = 4;
        const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;

        #[repr(C)]
        struct Overlapped {
            internal: usize,
            internal_high: usize,
            offset: u32,
            offset_high: u32,
            hevent: isize,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileW(
                lp_file_name: *const u16,
                dw_desired_access: u32,
                dw_share_mode: u32,
                lp_security_attributes: *const c_void,
                dw_creation_disposition: u32,
                dw_flags_and_attributes: u32,
                h_template_file: isize,
            ) -> isize;
            fn CreateEventW(
                lp_event_attributes: *const c_void,
                b_manual_reset: i32,
                b_initial_state: i32,
                lp_name: *const u16,
            ) -> isize;
            fn SetEvent(h_event: isize) -> i32;
            fn ResetEvent(h_event: isize) -> i32;
            fn ReadDirectoryChangesW(
                h_directory: isize,
                lp_buffer: *mut c_void,
                n_buffer_length: u32,
                b_watch_subtree: i32,
                dw_notify_filter: u32,
                lp_bytes_returned: *mut u32,
                lp_overlapped: *mut Overlapped,
                lp_completion_routine: *const c_void,
            ) -> i32;
            fn WaitForMultipleObjects(
                n_count: u32,
                lp_handles: *const isize,
                b_wait_all: i32,
                dw_milliseconds: u32,
            ) -> u32;
            fn GetOverlappedResult(
                h_file: isize,
                lp_overlapped: *mut Overlapped,
                lp_number_of_bytes_transferred: *mut u32,
                b_wait: i32,
            ) -> i32;
            fn CancelIoEx(h_file: isize, lp_overlapped: *mut Overlapped) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }

        struct WinEventHandle(isize);
        // SAFETY: Win32 Event HANDLEs are thread-safe kernel objects for SetEvent/WaitForMultipleObjects/CloseHandle.
        unsafe impl Send for WinEventHandle {}
        // SAFETY: Win32 Event HANDLEs are thread-safe kernel objects for SetEvent/WaitForMultipleObjects/CloseHandle.
        unsafe impl Sync for WinEventHandle {}
        impl Drop for WinEventHandle {
            fn drop(&mut self) {
                if self.0 != 0 {
                    // SAFETY: `self.0` was created by `CreateEventW` and is closed once on final Drop.
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        struct WinStopSignal(Arc<WinEventHandle>);
        impl StopSignal for WinStopSignal {
            fn signal_stop(&self) {
                // SAFETY: `self.0.0` is kept alive by the Arc until after all holders drop.
                unsafe {
                    SetEvent(self.0 .0);
                }
            }
        }

        struct WinRawHandle(isize);
        impl Drop for WinRawHandle {
            fn drop(&mut self) {
                if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                    // SAFETY: `self.0` is an owned Win32 HANDLE closed once on exit.
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        // SAFETY: Created cleanly with CreateEventW(manualReset=1, initialState=0).
        let stop_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if stop_raw == 0 {
            return Err(format!(
                "CreateEventW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let stop_arc = Arc::new(WinEventHandle(stop_raw));
        let stop_arc_thread = Arc::clone(&stop_arc);
        let shared_thread = Arc::clone(shared);
        let wide_root: Vec<u16> = root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let jh = std::thread::Builder::new()
            .name("spid3r-fs-watch".into())
            .spawn(move || {
                // SAFETY: `wide_root` is nul-terminated UTF-16 pointing to an existing directory.
                let dir_raw = unsafe {
                    CreateFileW(
                        wide_root.as_ptr(),
                        FILE_LIST_DIRECTORY,
                        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                        std::ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                        0,
                    )
                };
                if dir_raw == 0 || dir_raw == INVALID_HANDLE_VALUE {
                    let _ = ready_tx.send(Err(format!(
                        "CreateFileW failed: {}",
                        std::io::Error::last_os_error()
                    )));
                    return;
                }
                let dir = WinRawHandle(dir_raw);

                // SAFETY: Creates a manual-reset event for overlapped directory change I/O.
                let io_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
                if io_raw == 0 {
                    let _ = ready_tx.send(Err(format!(
                        "CreateEventW failed: {}",
                        std::io::Error::last_os_error()
                    )));
                    return;
                }
                let io_ev = WinEventHandle(io_raw);

                let mut buf = vec![0u32; 16384];
                let filter = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;
                let mut ov = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    hevent: io_ev.0,
                };

                let arm = |ov: &mut Overlapped, buf: &mut Vec<u32>| -> Result<(), i32> {
                    // SAFETY: `io_ev.0` is a valid manual-reset event handle.
                    unsafe {
                        ResetEvent(io_ev.0);
                    }
                    ov.internal = 0;
                    ov.internal_high = 0;
                    ov.offset = 0;
                    ov.offset_high = 0;
                    ov.hevent = io_ev.0;
                    // SAFETY: `dir.0` is an overlapped directory handle and `buf`/`ov` remain live
                    // until `GetOverlappedResult` completes or `CancelIoEx`+`GetOverlappedResult` finishes.
                    let ok_call = unsafe {
                        ReadDirectoryChangesW(
                            dir.0,
                            buf.as_mut_ptr() as *mut c_void,
                            (buf.len() * std::mem::size_of::<u32>()) as u32,
                            if recursive { 1 } else { 0 },
                            filter,
                            std::ptr::null_mut(),
                            ov as *mut Overlapped,
                            std::ptr::null(),
                        )
                    };
                    if ok_call != 0 {
                        Ok(())
                    } else {
                        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if code == ERROR_IO_PENDING {
                            Ok(())
                        } else {
                            Err(code)
                        }
                    }
                };

                if let Err(code) = arm(&mut ov, &mut buf) {
                    let _ = ready_tx.send(Err(format!(
                        "ReadDirectoryChangesW failed (os error {})",
                        code
                    )));
                    return;
                }
                let _ = ready_tx.send(Ok(()));

                let handles = [io_ev.0, stop_arc_thread.0];
                loop {
                    // SAFETY: Both handles in `handles` are valid live event HANDLEs.
                    let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if w != WAIT_OBJECT_0 {
                        // Stop signaled or wait aborted: cancel pending overlapped I/O before dropping buf/ov.
                        // SAFETY: `dir.0` and `ov` are valid and must finish cancellation before dropping `buf`.
                        unsafe {
                            CancelIoEx(dir.0, &mut ov);
                            let mut ignored: u32 = 0;
                            let _ = GetOverlappedResult(dir.0, &mut ov, &mut ignored, 1);
                        }
                        break;
                    }

                    let mut bytes: u32 = 0;
                    // SAFETY: `dir.0` and `ov` are live and `io_ev.0` was just signaled.
                    let res = unsafe { GetOverlappedResult(dir.0, &mut ov, &mut bytes, 1) };
                    if res == 0 {
                        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if code != ERROR_OPERATION_ABORTED {
                            shared_thread.set_backend_error(format!(
                                "GetOverlappedResult failed (os error {})",
                                code
                            ));
                        }
                        break;
                    }

                    if bytes >= 12 {
                        let byte_len = (bytes as usize).min(buf.len() * std::mem::size_of::<u32>());
                        // SAFETY: `buf` is initialized with `u32` elements and covers at least `byte_len` bytes.
                        let slice = unsafe {
                            std::slice::from_raw_parts(buf.as_ptr() as *const u8, byte_len)
                        };
                        let mut off = 0usize;
                        let mut pending_old: Option<String> = None;
                        loop {
                            if off + 12 > slice.len() {
                                break;
                            }
                            let next_off =
                                u32::from_le_bytes(slice[off..off + 4].try_into().unwrap())
                                    as usize;
                            let action =
                                u32::from_le_bytes(slice[off + 4..off + 8].try_into().unwrap());
                            let name_bytes =
                                u32::from_le_bytes(slice[off + 8..off + 12].try_into().unwrap())
                                    as usize;
                            let name_end = (off + 12 + name_bytes).min(slice.len());
                            let utf16: Vec<u16> = slice[off + 12..name_end]
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|c| u16::from_le_bytes(*c))
                                .collect();
                            let rel = String::from_utf16_lossy(&utf16);

                            match action {
                                FILE_ACTION_ADDED => {
                                    if let Some(old) = pending_old.take() {
                                        shared_thread.push_event("remove", &old, None);
                                    }
                                    shared_thread.push_event("create", &rel, None);
                                }
                                FILE_ACTION_REMOVED => {
                                    if let Some(old) = pending_old.take() {
                                        shared_thread.push_event("remove", &old, None);
                                    }
                                    shared_thread.push_event("remove", &rel, None);
                                }
                                FILE_ACTION_MODIFIED => {
                                    if let Some(old) = pending_old.take() {
                                        shared_thread.push_event("remove", &old, None);
                                    }
                                    shared_thread.push_event("modify", &rel, None);
                                }
                                FILE_ACTION_RENAMED_OLD_NAME => {
                                    if let Some(prev_old) = pending_old.take() {
                                        shared_thread.push_event("remove", &prev_old, None);
                                    }
                                    pending_old = Some(rel);
                                }
                                FILE_ACTION_RENAMED_NEW_NAME => {
                                    if let Some(old) = pending_old.take() {
                                        shared_thread.push_event("rename", &rel, Some(&old));
                                    } else {
                                        shared_thread.push_event("create", &rel, None);
                                    }
                                }
                                _ => {}
                            }

                            if next_off == 0
                                || off + next_off <= off
                                || off + next_off >= slice.len()
                            {
                                break;
                            }
                            off += next_off;
                        }
                        if let Some(dangling_old) = pending_old.take() {
                            shared_thread.push_event("remove", &dangling_old, None);
                        }
                    }

                    if let Err(code) = arm(&mut ov, &mut buf) {
                        shared_thread.set_backend_error(format!(
                            "ReadDirectoryChangesW failed (os error {})",
                            code
                        ));
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn watcher thread: {}", e))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok((Box::new(WinStopSignal(stop_arc)), jh)),
            Ok(Err(msg)) => {
                let _ = jh.join();
                Err(msg)
            }
            Err(_) => {
                let _ = jh.join();
                Err("watcher thread exited before initialization".to_string())
            }
        }
    }

    // ------------------------------------------------------------------------
    // Linux Backend: inotify_init1 + pipe2 + poll(2)
    // ------------------------------------------------------------------------
    #[cfg(target_os = "linux")]
    fn start_backend(
        root: &Path,
        recursive: bool,
        shared: &Arc<WatchShared>,
    ) -> Result<(Box<dyn StopSignal>, JoinHandle<()>), String> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        const IN_NONBLOCK: i32 = 0o4000;
        const IN_CLOEXEC: i32 = 0o200_0000;
        const O_NONBLOCK: i32 = 0o4000;
        const O_CLOEXEC: i32 = 0o200_0000;
        const IN_MODIFY: u32 = 0x0000_0002;
        const IN_ATTRIB: u32 = 0x0000_0004;
        const IN_CLOSE_WRITE: u32 = 0x0000_0008;
        const IN_MOVED_FROM: u32 = 0x0000_0040;
        const IN_MOVED_TO: u32 = 0x0000_0080;
        const IN_CREATE: u32 = 0x0000_0100;
        const IN_DELETE: u32 = 0x0000_0200;
        const IN_ISDIR: u32 = 0x4000_0000;
        const IN_Q_OVERFLOW: u32 = 0x0000_4000;
        const POLLIN: i16 = 0x0001;

        #[repr(C)]
        struct PollFd {
            fd: i32,
            events: i16,
            revents: i16,
        }

        extern "C" {
            fn inotify_init1(flags: i32) -> i32;
            fn inotify_add_watch(fd: i32, pathname: *const std::os::raw::c_char, mask: u32) -> i32;
            fn pipe2(fds: *mut i32, flags: i32) -> i32;
            fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
            fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
            fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
            fn close(fd: i32) -> i32;
        }

        struct FdCloser(i32);
        impl Drop for FdCloser {
            fn drop(&mut self) {
                if self.0 >= 0 {
                    // SAFETY: `self.0` is an open owned file descriptor.
                    unsafe {
                        close(self.0);
                    }
                }
            }
        }

        struct PipeStop(Mutex<Option<FdCloser>>);
        impl StopSignal for PipeStop {
            fn signal_stop(&self) {
                let guard = self.0.lock().unwrap();
                if let Some(ref wfd) = *guard {
                    let b: [u8; 1] = [1];
                    // SAFETY: `wfd.0` is the write end of our nonblocking wake pipe.
                    unsafe {
                        let _ = write(wfd.0, b.as_ptr() as *const std::ffi::c_void, 1);
                    }
                }
            }
        }

        // SAFETY: Standard Linux syscall with fixed kernel flags.
        let ino_fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if ino_fd < 0 {
            return Err(format!(
                "inotify_init1 failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let ino = FdCloser(ino_fd);

        let mut pipe_fds = [-1i32; 2];
        // SAFETY: `pipe_fds` points to a valid 2-element i32 buffer.
        if unsafe { pipe2(pipe_fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC) } != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        let wake_r = FdCloser(pipe_fds[0]);
        let wake_w = Arc::new(PipeStop(Mutex::new(Some(FdCloser(pipe_fds[1])))));

        struct ArcPipeStop(Arc<PipeStop>);
        impl StopSignal for ArcPipeStop {
            fn signal_stop(&self) {
                self.0.signal_stop();
            }
        }

        let mask = IN_CREATE
            | IN_DELETE
            | IN_MODIFY
            | IN_CLOSE_WRITE
            | IN_MOVED_FROM
            | IN_MOVED_TO
            | IN_ATTRIB;

        let add_dir_watch = |dir_path: &Path,
                             rel: &Path,
                             wd_map: &mut HashMap<i32, PathBuf>|
         -> Result<(), String> {
            let cstr = CString::new(dir_path.as_os_str().as_bytes())
                .map_err(|_| "invalid path with interior NUL".to_string())?;
            // SAFETY: `ino.0` is an open inotify fd and `cstr` is NUL-terminated.
            let wd = unsafe { inotify_add_watch(ino.0, cstr.as_ptr(), mask) };
            if wd < 0 {
                return Err(format!(
                    "inotify_add_watch('{}') failed: {}",
                    dir_path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            wd_map.insert(wd, rel.to_path_buf());
            Ok(())
        };

        let mut wd_map: HashMap<i32, PathBuf> = HashMap::new();
        add_dir_watch(root, Path::new(""), &mut wd_map)?;
        if recursive {
            let mut stack: Vec<(PathBuf, PathBuf)> = vec![(root.to_path_buf(), PathBuf::new())];
            while let Some((cur_abs, cur_rel)) = stack.pop() {
                if let Ok(entries) = std::fs::read_dir(&cur_abs) {
                    for entry in entries.flatten() {
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_dir() && !ft.is_symlink() {
                                let name = entry.file_name();
                                let next_abs = cur_abs.join(&name);
                                let next_rel = cur_rel.join(&name);
                                let rel_str = next_rel.to_string_lossy();
                                if super::fs_watch_impl::matches_ignore(&rel_str, &shared.ignore) {
                                    continue;
                                }
                                let _ = add_dir_watch(&next_abs, &next_rel, &mut wd_map);
                                stack.push((next_abs, next_rel));
                            }
                        }
                    }
                }
            }
        }

        let root_buf = root.to_path_buf();
        let shared_thread = Arc::clone(shared);
        let attach_new_dir_and_scan =
            move |ino_fd: i32,
                  root_buf: &Path,
                  sub_rel: &Path,
                  wd_map: &mut HashMap<i32, PathBuf>,
                  shared: &Arc<WatchShared>| {
                let mut stack = vec![(root_buf.join(sub_rel), sub_rel.to_path_buf())];
                while let Some((cur_abs, cur_rel)) = stack.pop() {
                    let rel_str = cur_rel.to_string_lossy().replace('\\', "/");
                    if matches_ignore(&rel_str, &shared.ignore) {
                        continue;
                    }
                    if let Ok(cstr) = CString::new(cur_abs.as_os_str().as_bytes()) {
                        // SAFETY: `ino_fd` is live inotify fd and `cstr` is NUL-terminated.
                        let sub_wd = unsafe { inotify_add_watch(ino_fd, cstr.as_ptr(), mask) };
                        if sub_wd >= 0 {
                            wd_map.insert(sub_wd, cur_rel.clone());
                        }
                    }
                    if let Ok(entries) = std::fs::read_dir(&cur_abs) {
                        for entry in entries.flatten() {
                            let child_rel = cur_rel.join(entry.file_name());
                            let child_rel_str = child_rel.to_string_lossy().replace('\\', "/");
                            if matches_ignore(&child_rel_str, &shared.ignore) {
                                continue;
                            }
                            if let Ok(ft) = entry.file_type() {
                                shared.push_event("create", &child_rel_str, None);
                                if ft.is_dir() && !ft.is_symlink() {
                                    stack.push((cur_abs.join(entry.file_name()), child_rel));
                                }
                            }
                        }
                    }
                }
            };
        let jh = std::thread::Builder::new()
            .name("spid3r-fs-watch".into())
            .spawn(move || {
                let _ino_guard = ino;
                let _wake_r_guard = wake_r;
                let mut buf = vec![0u8; 32768];
                let mut moves: HashMap<u32, String> = HashMap::new();

                loop {
                    let mut pfds = [
                        PollFd {
                            fd: _ino_guard.0,
                            events: POLLIN,
                            revents: 0,
                        },
                        PollFd {
                            fd: _wake_r_guard.0,
                            events: POLLIN,
                            revents: 0,
                        },
                    ];
                    let timeout = if moves.is_empty() { -1 } else { 50 };
                    // SAFETY: `pfds` is valid with 2 live file descriptors.
                    let rc = unsafe { poll(pfds.as_mut_ptr(), 2, timeout) };
                    if rc < 0 {
                        let e = std::io::Error::last_os_error();
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        shared_thread.set_backend_error(format!("poll failed: {}", e));
                        break;
                    }
                    if pfds[1].revents != 0 {
                        break;
                    }
                    if rc == 0 {
                        for (_, old_rel) in moves.drain() {
                            shared_thread.push_event("remove", &old_rel, None);
                        }
                        continue;
                    }
                    // SAFETY: Reading up to `buf.len()` bytes into `buf` from nonblocking inotify fd.
                    let n = unsafe {
                        read(
                            _ino_guard.0,
                            buf.as_mut_ptr() as *mut std::ffi::c_void,
                            buf.len(),
                        )
                    };
                    if n <= 0 {
                        continue;
                    }
                    let bytes = &buf[..n as usize];
                    let mut off = 0usize;
                    while off + 16 <= bytes.len() {
                        let wd = i32::from_ne_bytes(bytes[off..off + 4].try_into().unwrap());
                        let emask = u32::from_ne_bytes(bytes[off + 4..off + 8].try_into().unwrap());
                        let cookie =
                            u32::from_ne_bytes(bytes[off + 8..off + 12].try_into().unwrap());
                        let name_len =
                            u32::from_ne_bytes(bytes[off + 12..off + 16].try_into().unwrap())
                                as usize;
                        off += 16;
                        let name_slice = if name_len > 0 && off + name_len <= bytes.len() {
                            let s = &bytes[off..off + name_len];
                            off += name_len;
                            let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
                            String::from_utf8_lossy(&s[..end]).into_owned()
                        } else {
                            String::new()
                        };

                        if emask & IN_Q_OVERFLOW != 0 {
                            continue;
                        }
                        let Some(dir_rel) = wd_map.get(&wd).cloned() else {
                            continue;
                        };
                        let rel_path = if name_slice.is_empty() {
                            dir_rel.clone()
                        } else {
                            dir_rel.join(&name_slice)
                        };
                        let rel_str = rel_path.to_string_lossy().replace('\\', "/");

                        if emask & IN_MOVED_FROM != 0 {
                            if let Some(prev) = moves.insert(cookie, rel_str) {
                                shared_thread.push_event("remove", &prev, None);
                            }
                        } else if emask & IN_MOVED_TO != 0 {
                            if let Some(old_rel) = moves.remove(&cookie) {
                                shared_thread.push_event("rename", &rel_str, Some(&old_rel));
                            } else {
                                shared_thread.push_event("create", &rel_str, None);
                            }
                            if recursive
                                && (emask & IN_ISDIR != 0)
                                && !matches_ignore(&rel_str, &shared_thread.ignore)
                            {
                                attach_new_dir_and_scan(
                                    _ino_guard.0,
                                    &root_buf,
                                    &rel_path,
                                    &mut wd_map,
                                    &shared_thread,
                                );
                            }
                        } else if emask & IN_CREATE != 0 {
                            shared_thread.push_event("create", &rel_str, None);
                            if recursive
                                && (emask & IN_ISDIR != 0)
                                && !matches_ignore(&rel_str, &shared_thread.ignore)
                            {
                                attach_new_dir_and_scan(
                                    _ino_guard.0,
                                    &root_buf,
                                    &rel_path,
                                    &mut wd_map,
                                    &shared_thread,
                                );
                            }
                        } else if emask & IN_DELETE != 0 {
                            shared_thread.push_event("remove", &rel_str, None);
                        } else if emask & (IN_MODIFY | IN_CLOSE_WRITE | IN_ATTRIB) != 0 {
                            shared_thread.push_event("modify", &rel_str, None);
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn watcher thread: {}", e))?;

        Ok((Box::new(ArcPipeStop(wake_w)), jh))
    }

    // ------------------------------------------------------------------------
    // macOS / BSD Backend: kqueue + EVFILT_VNODE + wake pipe
    // ------------------------------------------------------------------------
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn start_backend(
        root: &Path,
        recursive: bool,
        shared: &Arc<WatchShared>,
    ) -> Result<(Box<dyn StopSignal>, JoinHandle<()>), String> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::time::UNIX_EPOCH;

        const O_RDONLY: i32 = 0;
        const O_EVTONLY: i32 = 0x8000;
        const EVFILT_READ: i16 = -1;
        const EVFILT_VNODE: i16 = -4;
        const EV_ADD: u16 = 0x0001;
        const EV_CLEAR: u16 = 0x0020;
        const NOTE_DELETE: u32 = 0x0001;
        const NOTE_WRITE: u32 = 0x0002;
        const NOTE_EXTEND: u32 = 0x0004;
        const NOTE_ATTRIB: u32 = 0x0008;
        const NOTE_RENAME: u32 = 0x0020;

        #[cfg(target_os = "macos")]
        use crate::stdlib::eventloop::kqueue_sys::{kevent, kqueue, Kevent as KEvent};

        #[cfg(not(target_os = "macos"))]
        #[allow(dead_code)]
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct KEvent {
            ident: usize,
            filter: i16,
            flags: u16,
            fflags: u32,
            data: isize,
            udata: *mut std::ffi::c_void,
        }

        #[cfg(not(target_os = "macos"))]
        #[allow(dead_code)]
        #[repr(C)]
        struct Timespec {
            tv_sec: isize,
            tv_nsec: isize,
        }

        #[cfg(not(target_os = "macos"))]
        extern "C" {
            fn kqueue() -> i32;
            fn kevent(
                kq: i32,
                changelist: *const KEvent,
                nchanges: i32,
                eventlist: *mut KEvent,
                nevents: i32,
                timeout: *const Timespec,
            ) -> i32;
        }

        extern "C" {
            fn open(
                path: *const std::os::raw::c_char,
                oflag: std::os::raw::c_int,
                ...
            ) -> std::os::raw::c_int;
            fn pipe(fds: *mut i32) -> i32;
            fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
            fn close(fd: i32) -> i32;
        }

        struct FdCloser(i32);
        impl Drop for FdCloser {
            fn drop(&mut self) {
                if self.0 >= 0 {
                    // SAFETY: `self.0` is an owned file descriptor.
                    unsafe {
                        close(self.0);
                    }
                }
            }
        }

        struct PipeStop(Mutex<Option<FdCloser>>);
        impl StopSignal for PipeStop {
            fn signal_stop(&self) {
                let guard = self.0.lock().unwrap();
                if let Some(ref wfd) = *guard {
                    let b: [u8; 1] = [1];
                    // SAFETY: `wfd.0` is the write end of our wake pipe.
                    unsafe {
                        let _ = write(wfd.0, b.as_ptr() as *const std::ffi::c_void, 1);
                    }
                }
            }
        }
        struct ArcPipeStop(Arc<PipeStop>);
        impl StopSignal for ArcPipeStop {
            fn signal_stop(&self) {
                self.0.signal_stop();
            }
        }

        #[derive(Clone)]
        struct EntryMeta {
            is_dir: bool,
            len: u64,
            mtime_ns: u128,
            ino: u64,
        }

        fn scan_tree(
            root: &Path,
            recursive: bool,
            ignore: &[String],
        ) -> HashMap<String, EntryMeta> {
            let mut map = HashMap::new();
            let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
            while let Some((cur_abs, cur_rel)) = stack.pop() {
                if let Ok(entries) = std::fs::read_dir(&cur_abs) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let next_abs = cur_abs.join(&name);
                        let next_rel = cur_rel.join(&name);
                        let rel_str = next_rel.to_string_lossy().replace('\\', "/");
                        if matches_ignore(&rel_str, ignore) {
                            continue;
                        }
                        if let Ok(md) = entry.metadata() {
                            let mtime_ns = md
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_nanos())
                                .unwrap_or(0);
                            let is_dir = md.is_dir();
                            map.insert(
                                rel_str,
                                EntryMeta {
                                    is_dir,
                                    len: md.len(),
                                    mtime_ns,
                                    ino: md.ino(),
                                },
                            );
                            if recursive && is_dir {
                                stack.push((next_abs, next_rel));
                            }
                        }
                    }
                }
            }
            map
        }

        // SAFETY: Creates a new kqueue instance.
        let kq_fd = unsafe { kqueue() };
        if kq_fd < 0 {
            return Err(format!(
                "kqueue failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let kq = FdCloser(kq_fd);

        let mut pipe_fds = [-1i32; 2];
        // SAFETY: `pipe_fds` has length 2.
        if unsafe { pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
        }
        let wake_r = FdCloser(pipe_fds[0]);
        let wake_w = Arc::new(PipeStop(Mutex::new(Some(FdCloser(pipe_fds[1])))));

        let wake_ev = KEvent {
            ident: wake_r.0 as usize,
            filter: EVFILT_READ,
            flags: EV_ADD | EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: Registers `wake_r` read event on valid `kq`.
        unsafe {
            kevent(kq.0, &wake_ev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        }

        let open_flag = if cfg!(target_os = "macos") {
            O_EVTONLY
        } else {
            O_RDONLY
        };
        let register_vnode = move |kq_raw: i32, p: &Path| -> Option<FdCloser> {
            let cstr = CString::new(p.as_os_str().as_bytes()).ok()?;
            // SAFETY: `cstr` is NUL-terminated and opens node for vnode event monitoring.
            let fd = unsafe { open(cstr.as_ptr(), open_flag) };
            if fd < 0 {
                return None;
            }
            let kev = KEvent {
                ident: fd as usize,
                filter: EVFILT_VNODE,
                flags: EV_ADD | EV_CLEAR,
                fflags: NOTE_DELETE | NOTE_WRITE | NOTE_EXTEND | NOTE_ATTRIB | NOTE_RENAME,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: `kq_raw` and `fd` are valid open descriptors.
            unsafe {
                kevent(kq_raw, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null());
            }
            Some(FdCloser(fd))
        };

        let root_buf = root.to_path_buf();
        let mut watched_fds: HashMap<String, FdCloser> = HashMap::new();
        if let Some(rf) = register_vnode(kq.0, &root_buf) {
            watched_fds.insert(String::new(), rf);
        }
        let prev = scan_tree(&root_buf, recursive, &shared.ignore);
        for rel in prev.keys() {
            if let Some(fd) = register_vnode(kq.0, &root_buf.join(rel)) {
                watched_fds.insert(rel.clone(), fd);
            }
        }

        let shared_thread = Arc::clone(shared);
        let jh = std::thread::Builder::new()
            .name("spid3r-fs-watch".into())
            .spawn(move || {
                let _kq_guard = kq;
                let _wake_r_guard = wake_r;
                let mut watched_fds = watched_fds;
                let mut prev = prev;

                let mut events = [KEvent {
                    ident: 0,
                    filter: 0,
                    flags: 0,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                }; 64];

                loop {
                    // SAFETY: `_kq_guard.0` is live and `events` can hold 64 KEvents.
                    let n = unsafe {
                        kevent(
                            _kq_guard.0,
                            std::ptr::null(),
                            0,
                            events.as_mut_ptr(),
                            events.len() as i32,
                            std::ptr::null(),
                        )
                    };
                    if n <= 0 {
                        let e = std::io::Error::last_os_error();
                        if n < 0 && e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if n < 0 {
                            shared_thread.set_backend_error(format!("kevent failed: {}", e));
                        }
                        break;
                    }
                    let mut stop = false;
                    for ev in &events[..n as usize] {
                        if ev.ident == _wake_r_guard.0 as usize {
                            stop = true;
                            break;
                        }
                    }
                    if stop {
                        break;
                    }

                    let mut pending_events: Vec<(&'static str, String, Option<String>)> =
                        Vec::new();
                    for _ in 0..8 {
                        let curr = scan_tree(&root_buf, recursive, &shared_thread.ignore);
                        let mut created: Vec<String> = Vec::new();
                        let mut removed: Vec<String> = Vec::new();

                        for (rel, meta) in &curr {
                            match prev.get(rel) {
                                None => created.push(rel.clone()),
                                Some(old) => {
                                    if !meta.is_dir
                                        && (meta.len != old.len || meta.mtime_ns != old.mtime_ns)
                                    {
                                        pending_events.push(("modify", rel.clone(), None));
                                    }
                                }
                            }
                        }
                        for rel in prev.keys() {
                            if !curr.contains_key(rel) {
                                removed.push(rel.clone());
                            }
                        }

                        let mut used_removed = vec![false; removed.len()];
                        let mut registered_new = false;
                        for c_rel in &created {
                            let c_ino = curr[c_rel].ino;
                            if let Some(r_idx) = removed
                                .iter()
                                .enumerate()
                                .position(|(i, r_rel)| !used_removed[i] && prev[r_rel].ino == c_ino)
                            {
                                used_removed[r_idx] = true;
                                pending_events.push((
                                    "rename",
                                    c_rel.clone(),
                                    Some(removed[r_idx].clone()),
                                ));
                            } else {
                                pending_events.push(("create", c_rel.clone(), None));
                            }
                            if let Some(fd) = register_vnode(_kq_guard.0, &root_buf.join(c_rel)) {
                                watched_fds.insert(c_rel.clone(), fd);
                                registered_new = true;
                            }
                        }
                        for (i, r_rel) in removed.into_iter().enumerate() {
                            if !used_removed[i] {
                                pending_events.push(("remove", r_rel.clone(), None));
                            }
                            watched_fds.remove(&r_rel);
                        }
                        prev = curr;
                        if !registered_new {
                            break;
                        }
                    }

                    for (kind, rel, old) in pending_events {
                        shared_thread.push_event(kind, &rel, old.as_deref());
                    }
                }
            })
            .map_err(|e| format!("failed to spawn watcher thread: {}", e))?;

        Ok((Box::new(ArcPipeStop(wake_w)), jh))
    }

    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn start_backend(
        _root: &Path,
        _recursive: bool,
        _shared: &Arc<WatchShared>,
    ) -> Result<(Box<dyn StopSignal>, JoinHandle<()>), String> {
        Err("fs_watch: unsupported platform".to_string())
    }
}

// ============================================================================
// Pseudo-Terminal (PTY) Host Backend (`pty: true` / `proc_resize`)
//
// Confined inside already-allowlisted `src/stdlib/file.rs` so `src/stdlib/proc.rs`
// stays 100% `unsafe`-free (`AGENTS.md §3`).
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod pty_os {
    use std::io::{Read, Write};
    use std::sync::Arc;

    pub(crate) struct PtySpawnConfig<'a> {
        pub cmd: &'a str,
        pub argv: &'a [String],
        pub cwd: Option<&'a str>,
        pub clear_env: bool,
        pub env_pairs: &'a [(String, String)],
        pub cols: u16,
        pub rows: u16,
    }

    pub(crate) struct PtySpawned {
        pub pid: i64,
        pub writer: Box<dyn Write + Send>,
        pub reader: Box<dyn Read + Send>,
        pub controller: Arc<PtyController>,
        pub child: PtyChild,
    }

    #[cfg(windows)]
    pub(crate) use win_pty::{spawn_pty, PtyChild, PtyController};

    #[cfg(unix)]
    pub(crate) use unix_pty::{spawn_pty, PtyChild, PtyController};

    #[cfg(not(any(windows, unix)))]
    pub(crate) struct PtyController;
    #[cfg(not(any(windows, unix)))]
    impl PtyController {
        pub(crate) fn resize(&self, _cols: u16, _rows: u16) -> Result<(), String> {
            Err("PTY not supported on this platform".to_string())
        }
        pub(crate) fn close_pty(&self) {}
    }

    #[cfg(not(any(windows, unix)))]
    pub(crate) struct PtyChild;
    #[cfg(not(any(windows, unix)))]
    impl PtyChild {
        pub(crate) fn try_wait(&mut self) -> Result<Option<i64>, String> {
            Err("PTY not supported on this platform".to_string())
        }
        pub(crate) fn kill(&mut self) -> Result<(), String> {
            Err("PTY not supported on this platform".to_string())
        }
        pub(crate) fn wait(&mut self) -> Result<i64, String> {
            Err("PTY not supported on this platform".to_string())
        }
    }

    #[cfg(not(any(windows, unix)))]
    pub(crate) fn spawn_pty(_cfg: &PtySpawnConfig<'_>) -> Result<PtySpawned, String> {
        Err("PTY not supported on this platform".to_string())
    }

    // ------------------------------------------------------------------------
    // Windows ConPTY Backend
    // ------------------------------------------------------------------------
    #[cfg(windows)]
    mod win_pty {
        use super::{PtySpawnConfig, PtySpawned};
        use std::collections::BTreeMap;
        use std::ffi::c_void;
        use std::fs::File;
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;
        use std::sync::{Arc, Mutex};

        const INFINITE: u32 = 0xFFFF_FFFF;
        const WAIT_OBJECT_0: u32 = 0;
        const STILL_ACTIVE: u32 = 259;
        const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
        const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
        const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
        const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
        const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
        const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Coord {
            x: i16,
            y: i16,
        }

        #[repr(C)]
        struct SecurityAttributes {
            n_length: u32,
            lp_security_descriptor: *mut c_void,
            b_inherit_handle: i32,
        }

        #[repr(C)]
        struct StartupInfoW {
            cb: u32,
            lp_reserved: *mut u16,
            lp_desktop: *mut u16,
            lp_title: *mut u16,
            dw_x: u32,
            dw_y: u32,
            dw_x_size: u32,
            dw_y_size: u32,
            dw_x_count_chars: u32,
            dw_y_count_chars: u32,
            dw_fill_attribute: u32,
            dw_flags: u32,
            w_show_window: u16,
            cb_reserved2: u16,
            lp_reserved2: *mut u8,
            h_std_input: isize,
            h_std_output: isize,
            h_std_error: isize,
        }

        #[repr(C)]
        struct StartupInfoExW {
            startup_info: StartupInfoW,
            lp_attribute_list: *mut c_void,
        }

        #[repr(C)]
        struct ProcessInformation {
            h_process: isize,
            h_thread: isize,
            dw_process_id: u32,
            dw_thread_id: u32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
            fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
            fn CreatePipe(
                h_read_pipe: *mut isize,
                h_write_pipe: *mut isize,
                lp_pipe_attributes: *const SecurityAttributes,
                n_size: u32,
            ) -> i32;
            fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
            fn InitializeProcThreadAttributeList(
                lp_attribute_list: *mut c_void,
                dw_attribute_count: u32,
                dw_flags: u32,
                lp_size: *mut usize,
            ) -> i32;
            fn UpdateProcThreadAttribute(
                lp_attribute_list: *mut c_void,
                dw_flags: u32,
                attribute: usize,
                lp_value: *mut c_void,
                cb_size: usize,
                lp_previous_value: *mut c_void,
                lp_return_size: *mut usize,
            ) -> i32;
            fn DeleteProcThreadAttributeList(lp_attribute_list: *mut c_void);
            fn CreateProcessW(
                lp_application_name: *const u16,
                lp_command_line: *mut u16,
                lp_process_attributes: *const SecurityAttributes,
                lp_thread_attributes: *const SecurityAttributes,
                b_inherit_handles: i32,
                dw_creation_flags: u32,
                lp_environment: *const u16,
                lp_current_directory: *const u16,
                lp_startup_info: *const StartupInfoExW,
                lp_process_information: *mut ProcessInformation,
            ) -> i32;
            fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
            fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
            fn TerminateProcess(h_process: isize, u_exit_code: u32) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }

        type FnCreatePseudoConsole =
            unsafe extern "system" fn(Coord, isize, isize, u32, *mut isize) -> i32;
        type FnResizePseudoConsole = unsafe extern "system" fn(isize, Coord) -> i32;
        type FnClosePseudoConsole = unsafe extern "system" fn(isize);

        struct ConPtyApi {
            create: FnCreatePseudoConsole,
            resize: FnResizePseudoConsole,
            close: FnClosePseudoConsole,
        }

        fn load_conpty_api() -> Result<ConPtyApi, String> {
            let k32_name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
            // SAFETY: `k32_name` is a static NUL-terminated UTF-16 module name.
            let k32 = unsafe { GetModuleHandleW(k32_name.as_ptr()) };
            if k32.is_null() {
                return Err("ConPTY unavailable: kernel32.dll module not found".to_string());
            }
            // SAFETY: `k32` is kernel32.dll and the symbol names are NUL-terminated ASCII;
            // each transmute matches the exact documented Win32 ConPTY ABI signature.
            unsafe {
                let p_create = GetProcAddress(k32, c"CreatePseudoConsole".as_ptr().cast::<u8>());
                let p_resize = GetProcAddress(k32, c"ResizePseudoConsole".as_ptr().cast::<u8>());
                let p_close = GetProcAddress(k32, c"ClosePseudoConsole".as_ptr().cast::<u8>());
                if p_create.is_null() || p_resize.is_null() || p_close.is_null() {
                    return Err("ConPTY API unavailable (requires Windows 10 1809+)".to_string());
                }
                Ok(ConPtyApi {
                    create: std::mem::transmute::<*mut c_void, FnCreatePseudoConsole>(p_create),
                    resize: std::mem::transmute::<*mut c_void, FnResizePseudoConsole>(p_resize),
                    close: std::mem::transmute::<*mut c_void, FnClosePseudoConsole>(p_close),
                })
            }
        }

        struct WinHandle(isize);
        impl WinHandle {
            fn into_raw(mut self) -> isize {
                let h = self.0;
                self.0 = 0;
                h
            }
        }
        impl Drop for WinHandle {
            fn drop(&mut self) {
                if self.0 != 0 {
                    // SAFETY: `self.0` is an owned Win32 HANDLE closed once on drop.
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        struct AttrListGuard(*mut c_void);
        impl Drop for AttrListGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` was initialized by `InitializeProcThreadAttributeList`.
                    unsafe {
                        DeleteProcThreadAttributeList(self.0);
                    }
                }
            }
        }

        struct WinProcHandle(isize);
        // SAFETY: Win32 process HANDLEs are thread-safe kernel handles.
        unsafe impl Send for WinProcHandle {}
        // SAFETY: Win32 process HANDLEs are thread-safe kernel handles.
        unsafe impl Sync for WinProcHandle {}
        impl Drop for WinProcHandle {
            fn drop(&mut self) {
                if self.0 != 0 {
                    // SAFETY: `self.0` is an owned child process HANDLE closed once.
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        pub(crate) struct PtyController {
            hpc: Mutex<Option<isize>>,
            resize_fn: FnResizePseudoConsole,
            close_fn: FnClosePseudoConsole,
        }
        // SAFETY: `HPCON` is an opaque Win32 handle protected by `Mutex<Option<isize>>`.
        unsafe impl Send for PtyController {}
        // SAFETY: `HPCON` is an opaque Win32 handle protected by `Mutex<Option<isize>>`.
        unsafe impl Sync for PtyController {}

        impl PtyController {
            pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
                let guard = self.hpc.lock().unwrap();
                let Some(h) = *guard else {
                    return Err("proc_resize: pseudo-console is already closed".to_string());
                };
                let size = Coord {
                    x: cols.min(i16::MAX as u16) as i16,
                    y: rows.min(i16::MAX as u16) as i16,
                };
                // SAFETY: `h` is a live HPCON and `self.resize_fn` points to kernel32!ResizePseudoConsole.
                let hr = unsafe { (self.resize_fn)(h, size) };
                if hr == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "ResizePseudoConsole failed (HRESULT 0x{:08x})",
                        hr as u32
                    ))
                }
            }

            pub(crate) fn close_pty(&self) {
                let h_opt = {
                    let mut guard = self.hpc.lock().unwrap();
                    guard.take()
                };
                if let Some(h) = h_opt {
                    // SAFETY: `h` is a valid HPCON taken cleanly once under mutex.
                    unsafe {
                        (self.close_fn)(h);
                    }
                }
            }
        }

        impl Drop for PtyController {
            fn drop(&mut self) {
                self.close_pty();
            }
        }

        pub(crate) struct PtyChild {
            proc_handle: Arc<WinProcHandle>,
            controller: Arc<PtyController>,
            exit_code: Option<i64>,
        }

        impl PtyChild {
            pub(crate) fn try_wait(&mut self) -> Result<Option<i64>, String> {
                if let Some(code) = self.exit_code {
                    return Ok(Some(code));
                }
                // SAFETY: `self.proc_handle.0` is a live Win32 process handle.
                let w = unsafe { WaitForSingleObject(self.proc_handle.0, 0) };
                if w == WAIT_OBJECT_0 {
                    let mut code: u32 = 0;
                    // SAFETY: `self.proc_handle.0` has signaled completion.
                    let ok = unsafe { GetExitCodeProcess(self.proc_handle.0, &mut code) };
                    if ok == 0 {
                        return Err(format!(
                            "GetExitCodeProcess failed: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                    let c = if code == STILL_ACTIVE {
                        -1
                    } else {
                        code as i32 as i64
                    };
                    self.exit_code = Some(c);
                    Ok(Some(c))
                } else {
                    Ok(None)
                }
            }

            pub(crate) fn kill(&mut self) -> Result<(), String> {
                if self.exit_code.is_some() {
                    return Ok(());
                }
                // SAFETY: `self.proc_handle.0` is a live process HANDLE.
                let ok = unsafe { TerminateProcess(self.proc_handle.0, 1) };
                // SAFETY: Wait briefly for process termination to register cleanly.
                let _ = unsafe { WaitForSingleObject(self.proc_handle.0, 5000) };
                self.controller.close_pty();
                let mut code: u32 = 1;
                // SAFETY: Query exit code after wait.
                let _ = unsafe { GetExitCodeProcess(self.proc_handle.0, &mut code) };
                self.exit_code = Some(if ok != 0 { 1 } else { code as i32 as i64 });
                Ok(())
            }
        }

        fn push_quoted_win_arg(cmd: &mut String, arg: &str) {
            let needs_quotes =
                arg.is_empty() || arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"'));
            if !needs_quotes {
                cmd.push_str(arg);
                return;
            }
            cmd.push('"');
            let mut backslashes = 0usize;
            for ch in arg.chars() {
                if ch == '\\' {
                    backslashes += 1;
                } else if ch == '"' {
                    for _ in 0..(backslashes * 2 + 1) {
                        cmd.push('\\');
                    }
                    cmd.push('"');
                    backslashes = 0;
                } else {
                    for _ in 0..backslashes {
                        cmd.push('\\');
                    }
                    backslashes = 0;
                    cmd.push(ch);
                }
            }
            for _ in 0..(backslashes * 2) {
                cmd.push('\\');
            }
            cmd.push('"');
        }

        fn build_win_cmdline(prog: &str, argv: &[String]) -> Vec<u16> {
            let mut s = String::new();
            push_quoted_win_arg(&mut s, prog);
            for a in argv {
                s.push(' ');
                push_quoted_win_arg(&mut s, a);
            }
            std::ffi::OsStr::new(&s)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }

        fn build_win_env_block(clear_env: bool, overrides: &[(String, String)]) -> Vec<u16> {
            let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
            if !clear_env {
                for (k, v) in std::env::vars() {
                    map.insert(k.to_ascii_uppercase(), (k, v));
                }
            }
            for (k, v) in overrides {
                map.insert(k.to_ascii_uppercase(), (k.clone(), v.clone()));
            }
            map.entry("TERM".to_string())
                .or_insert_with(|| ("TERM".to_string(), "xterm-256color".to_string()));

            let mut wide = Vec::new();
            for (_, (k, v)) in map {
                let entry = format!("{}={}", k, v);
                wide.extend(std::ffi::OsStr::new(&entry).encode_wide());
                wide.push(0);
            }
            if wide.is_empty() {
                wide.push(0);
            }
            wide.push(0);
            wide
        }

        pub(crate) fn spawn_pty(cfg: &PtySpawnConfig<'_>) -> Result<PtySpawned, String> {
            let api = load_conpty_api()?;

            let sa = SecurityAttributes {
                n_length: std::mem::size_of::<SecurityAttributes>() as u32,
                lp_security_descriptor: std::ptr::null_mut(),
                b_inherit_handle: 0,
            };

            let (mut in_r, mut in_w, mut out_r, mut out_w) = (0isize, 0isize, 0isize, 0isize);
            // SAFETY: Pointers receive freshly created pipe HANDLEs.
            if unsafe { CreatePipe(&mut in_r, &mut in_w, &sa, 0) } == 0 {
                return Err(format!(
                    "CreatePipe failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let in_r_guard = WinHandle(in_r);
            let in_w_guard = WinHandle(in_w);

            // SAFETY: Pointers receive freshly created pipe HANDLEs.
            if unsafe { CreatePipe(&mut out_r, &mut out_w, &sa, 0) } == 0 {
                return Err(format!(
                    "CreatePipe failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let out_r_guard = WinHandle(out_r);
            let out_w_guard = WinHandle(out_w);

            // Ensure parent ends are non-inheritable.
            // SAFETY: `in_w` and `out_r` are valid owned pipe HANDLEs.
            unsafe {
                let _ = SetHandleInformation(in_w_guard.0, HANDLE_FLAG_INHERIT, 0);
                let _ = SetHandleInformation(out_r_guard.0, HANDLE_FLAG_INHERIT, 0);
            }

            let size = Coord {
                x: cfg.cols.min(i16::MAX as u16) as i16,
                y: cfg.rows.min(i16::MAX as u16) as i16,
            };
            let mut hpc: isize = 0;
            // SAFETY: `in_r_guard.0` and `out_w_guard.0` are open pipe handles for ConPTY.
            let hr = unsafe { (api.create)(size, in_r_guard.0, out_w_guard.0, 0, &mut hpc) };
            if hr != 0 || hpc == 0 {
                return Err(format!(
                    "CreatePseudoConsole failed (HRESULT 0x{:08x})",
                    hr as u32
                ));
            }
            // ConPTY duplicated the child-side pipe ends internally; close ours so EOF works cleanly.
            drop(in_r_guard);
            drop(out_w_guard);

            let controller = Arc::new(PtyController {
                hpc: Mutex::new(Some(hpc)),
                resize_fn: api.resize,
                close_fn: api.close,
            });

            let mut attr_size: usize = 0;
            // SAFETY: Standard Win32 two-step query for attribute list size.
            unsafe {
                let _ =
                    InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size);
            }
            if attr_size == 0 {
                return Err(format!(
                    "InitializeProcThreadAttributeList size query failed (os error {:?})",
                    std::io::Error::last_os_error().raw_os_error()
                ));
            }
            let words = attr_size.div_ceil(std::mem::size_of::<usize>());
            let mut attr_buf = vec![0usize; words];
            let attr_ptr = attr_buf.as_mut_ptr() as *mut c_void;
            // SAFETY: `attr_buf` is `usize`-aligned and sized >= `attr_size`.
            if unsafe { InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut attr_size) } == 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
                    return Err(format!("InitializeProcThreadAttributeList failed: {}", err));
                }
            }
            let _attr_guard = AttrListGuard(attr_ptr);

            // SAFETY: `UpdateProcThreadAttribute` with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`
            // takes the `HPCON` value directly as `lp_value`.
            if unsafe {
                UpdateProcThreadAttribute(
                    attr_ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                    hpc as *mut c_void,
                    std::mem::size_of::<isize>(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(format!(
                    "UpdateProcThreadAttribute failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let mut cmdline_w = build_win_cmdline(cfg.cmd, cfg.argv);
            let cwd_w: Option<Vec<u16>> = cfg.cwd.map(|d| {
                std::ffi::OsStr::new(d)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect()
            });
            let env_w = build_win_env_block(cfg.clear_env, cfg.env_pairs);

            let si_ex = StartupInfoExW {
                startup_info: StartupInfoW {
                    cb: std::mem::size_of::<StartupInfoExW>() as u32,
                    lp_reserved: std::ptr::null_mut(),
                    lp_desktop: std::ptr::null_mut(),
                    lp_title: std::ptr::null_mut(),
                    dw_x: 0,
                    dw_y: 0,
                    dw_x_size: 0,
                    dw_y_size: 0,
                    dw_x_count_chars: 0,
                    dw_y_count_chars: 0,
                    dw_fill_attribute: 0,
                    dw_flags: STARTF_USESTDHANDLES,
                    w_show_window: 0,
                    cb_reserved2: 0,
                    lp_reserved2: std::ptr::null_mut(),
                    h_std_input: 0,
                    h_std_output: 0,
                    h_std_error: 0,
                },
                lp_attribute_list: attr_ptr,
            };
            let mut pi = ProcessInformation {
                h_process: 0,
                h_thread: 0,
                dw_process_id: 0,
                dw_thread_id: 0,
            };

            // SAFETY: All pointers (`cmdline_w`, `env_w`, `cwd_w`, `si_ex`, `pi`) are valid and live.
            let ok = unsafe {
                CreateProcessW(
                    std::ptr::null(),
                    cmdline_w.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    env_w.as_ptr(),
                    cwd_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                    &si_ex,
                    &mut pi,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "CreateProcessW '{}' failed: {}",
                    cfg.cmd,
                    std::io::Error::last_os_error()
                ));
            }
            if pi.h_thread != 0 {
                // SAFETY: Child primary thread handle is no longer needed.
                unsafe {
                    CloseHandle(pi.h_thread);
                }
            }

            let proc_handle = Arc::new(WinProcHandle(pi.h_process));
            let reap_proc = Arc::clone(&proc_handle);
            let reap_ctrl = Arc::clone(&controller);
            let _ = std::thread::Builder::new()
                .name("spid3r-pty-reap".into())
                .spawn(move || {
                    // SAFETY: `reap_proc.0` is kept alive by `Arc<WinProcHandle>`.
                    unsafe {
                        WaitForSingleObject(reap_proc.0, INFINITE);
                    }
                    // Close ConPTY once child exits so queued VT output flushes and reader sees EOF.
                    reap_ctrl.close_pty();
                });

            let writer_raw = in_w_guard.into_raw();
            let reader_raw = out_r_guard.into_raw();
            // SAFETY: `writer_raw` and `reader_raw` are uniquely owned valid Win32 pipe HANDLEs.
            let writer_file = unsafe { File::from_raw_handle(writer_raw as *mut c_void) };
            // SAFETY: `reader_raw` is a uniquely owned valid Win32 pipe HANDLE.
            let reader_file = unsafe { File::from_raw_handle(reader_raw as *mut c_void) };

            Ok(PtySpawned {
                pid: pi.dw_process_id as i64,
                writer: Box::new(writer_file),
                reader: Box::new(reader_file),
                controller: Arc::clone(&controller),
                child: PtyChild {
                    proc_handle,
                    controller,
                    exit_code: None,
                },
            })
        }
    }

    // ------------------------------------------------------------------------
    // POSIX PTY Backend (Linux / macOS / BSD)
    // ------------------------------------------------------------------------
    #[cfg(unix)]
    mod unix_pty {
        use super::{PtySpawnConfig, PtySpawned};
        use std::ffi::{CStr, CString};
        use std::fs::File;
        use std::io::{self, Read};
        use std::os::raw::{c_char, c_int, c_ulong, c_void};
        use std::os::unix::io::{FromRawFd, RawFd};
        use std::sync::{Arc, Mutex};

        const O_RDWR: c_int = 2;
        #[cfg(target_os = "linux")]
        const O_NOCTTY: c_int = 0x100;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const O_NOCTTY: c_int = 0x20000;
        const F_SETFD: c_int = 2;
        const FD_CLOEXEC: c_int = 1;
        const WNOHANG: c_int = 1;
        const SIGHUP: c_int = 1;
        const SIGKILL: c_int = 9;
        const EIO_ERRNO: i32 = 5;

        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const TIOCSWINSZ: c_ulong = 0x8008_7467;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        const TIOCSWINSZ: c_ulong = 0x5414;

        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const TIOCSCTTY: c_ulong = 0x2000_7461;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        const TIOCSCTTY: c_ulong = 0x540E;

        #[repr(C)]
        struct Winsize {
            ws_row: u16,
            ws_col: u16,
            ws_xpixel: u16,
            ws_ypixel: u16,
        }

        extern "C" {
            #[cfg(target_os = "macos")]
            fn _NSGetEnviron() -> *mut *mut *mut c_char;
            #[cfg(not(target_os = "macos"))]
            static mut environ: *mut *mut c_char;
            fn posix_openpt(flags: c_int) -> c_int;
            fn grantpt(fd: c_int) -> c_int;
            fn unlockpt(fd: c_int) -> c_int;
            fn ptsname(fd: c_int) -> *const c_char;
            fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
            fn dup(oldfd: c_int) -> c_int;
            fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
            fn close(fd: c_int) -> c_int;
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
            fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
            fn fork() -> c_int;
            fn setsid() -> c_int;
            fn chdir(path: *const c_char) -> c_int;
            fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
            fn _exit(status: c_int) -> !;
            fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
            fn kill(pid: c_int, sig: c_int) -> c_int;
        }

        static PTSNAME_LOCK: Mutex<()> = Mutex::new(());

        struct FdGuard(RawFd);
        impl FdGuard {
            fn into_raw(mut self) -> RawFd {
                let fd = self.0;
                self.0 = -1;
                fd
            }
        }
        impl Drop for FdGuard {
            fn drop(&mut self) {
                if self.0 >= 0 {
                    // SAFETY: `self.0` is a uniquely owned open fd.
                    unsafe {
                        close(self.0);
                    }
                }
            }
        }

        pub(crate) struct PtyController {
            master_fd: Mutex<Option<RawFd>>,
        }

        impl PtyController {
            pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
                let guard = self.master_fd.lock().unwrap();
                let Some(fd) = *guard else {
                    return Err("proc_resize: pseudo-terminal master fd is closed".to_string());
                };
                let ws = Winsize {
                    ws_row: rows,
                    ws_col: cols,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                // SAFETY: `fd` is a valid PTY master fd and `ws` is initialized.
                let rc = unsafe { ioctl(fd, TIOCSWINSZ, &ws as *const Winsize as *const c_void) };
                if rc == 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "proc_resize ioctl(TIOCSWINSZ) failed: {}",
                        io::Error::last_os_error()
                    ))
                }
            }

            pub(crate) fn close_pty(&self) {
                let fd_opt = {
                    let mut guard = self.master_fd.lock().unwrap();
                    guard.take()
                };
                if let Some(fd) = fd_opt {
                    // SAFETY: `fd` is an owned master PTY fd closed once.
                    unsafe {
                        close(fd);
                    }
                }
            }
        }

        impl Drop for PtyController {
            fn drop(&mut self) {
                self.close_pty();
            }
        }

        struct UnixPtyReader(File);
        impl Read for UnixPtyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.read(buf) {
                    Ok(n) => Ok(n),
                    Err(e) if e.raw_os_error() == Some(EIO_ERRNO) => Ok(0),
                    Err(e) => Err(e),
                }
            }
        }

        pub(crate) struct PtyChild {
            pid: c_int,
            controller: Arc<PtyController>,
            exit_code: Option<i64>,
        }

        fn decode_wait_status(status: c_int) -> i64 {
            let sig = status & 0x7f;
            if sig == 0 {
                ((status >> 8) & 0xff) as i64
            } else {
                128 + (sig as i64)
            }
        }

        impl PtyChild {
            pub(crate) fn try_wait(&mut self) -> Result<Option<i64>, String> {
                if let Some(code) = self.exit_code {
                    return Ok(Some(code));
                }
                let mut status: c_int = 0;
                // SAFETY: Non-blocking `waitpid` on owned child pid.
                let rc = unsafe { waitpid(self.pid, &mut status, WNOHANG) };
                if rc == 0 {
                    Ok(None)
                } else if rc == self.pid {
                    let c = decode_wait_status(status);
                    self.exit_code = Some(c);
                    Ok(Some(c))
                } else {
                    Err(format!("waitpid failed: {}", io::Error::last_os_error()))
                }
            }

            pub(crate) fn kill(&mut self) -> Result<(), String> {
                if self.exit_code.is_some() {
                    return Ok(());
                }
                // SAFETY: Send SIGHUP then SIGKILL to child process group and pid.
                unsafe {
                    let _ = kill(-self.pid, SIGHUP);
                    let _ = kill(-self.pid, SIGKILL);
                    let _ = kill(self.pid, SIGKILL);
                }
                self.controller.close_pty();
                let mut status: c_int = 0;
                // SAFETY: Reap child after SIGKILL.
                let rc = unsafe { waitpid(self.pid, &mut status, 0) };
                self.exit_code = Some(if rc == self.pid {
                    decode_wait_status(status)
                } else {
                    137
                });
                Ok(())
            }
        }

        pub(crate) fn spawn_pty(cfg: &PtySpawnConfig<'_>) -> Result<PtySpawned, String> {
            // SAFETY: Standard POSIX PTY allocation.
            let master_raw = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
            if master_raw < 0 {
                return Err(format!(
                    "posix_openpt failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let master = FdGuard(master_raw);
            // SAFETY: `master.0` is an open PTY master descriptor.
            unsafe {
                let _ = fcntl(master.0, F_SETFD, FD_CLOEXEC);
                if grantpt(master.0) != 0 {
                    return Err(format!("grantpt failed: {}", io::Error::last_os_error()));
                }
                if unlockpt(master.0) != 0 {
                    return Err(format!("unlockpt failed: {}", io::Error::last_os_error()));
                }
            }

            let slave_cpath = {
                let _pts_lock = PTSNAME_LOCK.lock().unwrap();
                // SAFETY: Serialized via `PTSNAME_LOCK`; copies returned NUL-terminated slave name.
                let ptr = unsafe { ptsname(master.0) };
                if ptr.is_null() {
                    return Err(format!("ptsname failed: {}", io::Error::last_os_error()));
                }
                // SAFETY: `ptsname` returned non-null C string for live PTY master.
                unsafe { CStr::from_ptr(ptr).to_owned() }
            };

            // SAFETY: `slave_cpath` is a valid PTY slave path.
            let slave_raw = unsafe { open(slave_cpath.as_ptr(), O_RDWR | O_NOCTTY) };
            if slave_raw < 0 {
                return Err(format!(
                    "open slave PTY failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let slave = FdGuard(slave_raw);
            // SAFETY: `slave.0` is an open fd.
            unsafe {
                let _ = fcntl(slave.0, F_SETFD, FD_CLOEXEC);
            }

            let ws = Winsize {
                ws_row: cfg.rows,
                ws_col: cfg.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: Sets initial terminal size on `master.0`.
            unsafe {
                let _ = ioctl(master.0, TIOCSWINSZ, &ws as *const Winsize as *const c_void);
            }

            let cmd_c = CString::new(cfg.cmd)
                .map_err(|_| "proc_spawn: command contains interior NUL".to_string())?;
            let mut argv_c = Vec::with_capacity(cfg.argv.len() + 1);
            argv_c.push(cmd_c.clone());
            for a in cfg.argv {
                argv_c.push(
                    CString::new(a.as_str())
                        .map_err(|_| "proc_spawn: argv contains interior NUL".to_string())?,
                );
            }
            let mut argv_ptrs: Vec<*const c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
            argv_ptrs.push(std::ptr::null());

            let cwd_c = match cfg.cwd {
                Some(d) => Some(
                    CString::new(d)
                        .map_err(|_| "proc_spawn: cwd contains interior NUL".to_string())?,
                ),
                None => None,
            };

            let mut env_map = std::collections::BTreeMap::<String, String>::new();
            if !cfg.clear_env {
                for (k, v) in std::env::vars() {
                    env_map.insert(k, v);
                }
            }
            for (k, v) in cfg.env_pairs {
                env_map.insert(k.clone(), v.clone());
            }
            env_map
                .entry("TERM".to_string())
                .or_insert_with(|| "xterm-256color".to_string());
            let mut env_c = Vec::with_capacity(env_map.len());
            for (k, v) in env_map {
                if let Ok(cs) = CString::new(format!("{}={}", k, v)) {
                    env_c.push(cs);
                }
            }
            let mut env_ptrs: Vec<*mut c_char> =
                env_c.iter().map(|c| c.as_ptr() as *mut c_char).collect();
            env_ptrs.push(std::ptr::null_mut());

            // SAFETY: Duplicating `master.0` for independent writer & reader streams before fork.
            let write_fd_raw = unsafe { dup(master.0) };
            if write_fd_raw < 0 {
                return Err(format!(
                    "dup(master) failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let writer_guard = FdGuard(write_fd_raw);
            // SAFETY: Duplicating `master.0` for reader stream.
            let read_fd_raw = unsafe { dup(master.0) };
            if read_fd_raw < 0 {
                return Err(format!(
                    "dup(master) failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let reader_guard = FdGuard(read_fd_raw);
            // SAFETY: Mark duplicated fds CLOEXEC so child doesn't inherit them.
            unsafe {
                let _ = fcntl(writer_guard.0, F_SETFD, FD_CLOEXEC);
                let _ = fcntl(reader_guard.0, F_SETFD, FD_CLOEXEC);
            }

            // SAFETY: Forking child process with all allocations (`cmd_c`, `argv_ptrs`, `cwd_c`, `env_ptrs`) prepared beforehand.
            let pid = unsafe { fork() };
            if pid < 0 {
                return Err(format!("fork failed: {}", io::Error::last_os_error()));
            }
            if pid == 0 {
                // Child process: async-signal-safe calls only, then execvp / _exit.
                // SAFETY: Inside freshly forked child process before `execvp`.
                unsafe {
                    if setsid() < 0 {
                        _exit(127);
                    }
                    let _ = ioctl(slave.0, TIOCSCTTY, 0 as c_int);
                    let _ = dup2(slave.0, 0);
                    let _ = dup2(slave.0, 1);
                    let _ = dup2(slave.0, 2);
                    if slave.0 > 2 {
                        let _ = close(slave.0);
                    }
                    let _ = close(master.0);
                    if let Some(ref c) = cwd_c {
                        if chdir(c.as_ptr()) != 0 {
                            _exit(127);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    {
                        *_NSGetEnviron() = env_ptrs.as_mut_ptr();
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        environ = env_ptrs.as_mut_ptr();
                    }
                    execvp(cmd_c.as_ptr(), argv_ptrs.as_ptr());
                    _exit(127);
                }
            }

            drop(slave);
            let master_fd = master.into_raw();
            let controller = Arc::new(PtyController {
                master_fd: Mutex::new(Some(master_fd)),
            });
            // SAFETY: `writer_guard` and `reader_guard` are uniquely owned valid fds.
            let writer_file = unsafe { File::from_raw_fd(writer_guard.into_raw()) };
            // SAFETY: `reader_guard` is a uniquely owned valid fd.
            let reader_file = unsafe { File::from_raw_fd(reader_guard.into_raw()) };

            Ok(PtySpawned {
                pid: pid as i64,
                writer: Box::new(writer_file),
                reader: Box::new(UnixPtyReader(reader_file)),
                controller: Arc::clone(&controller),
                child: PtyChild {
                    pid,
                    controller,
                    exit_code: None,
                },
            })
        }
    }
}
