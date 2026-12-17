//! SQLite database driver (audit backlog item: persistence for CMS/ERP).
//!
//! `db_open(path)` loads the real SQLite C library at runtime with the OS
//! loader — **zero crate dependencies, nothing downloaded at build time** —
//! and returns a `Value::Database` handle with parameterized methods:
//!
//! ```text
//! let db = db_open("app.db")
//! db.exec("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
//! db.run("INSERT INTO users(name) VALUES (?)", ["ada"])
//! let rows = db.query("SELECT * FROM users WHERE id = ?", [1])
//! db.close()
//! ```
//!
//! Search order for the shared library: `SPID3R_SQLITE_PATH` (or the
//! `paths.sqlite_path` ini key), then the
//! running executable's directory (walking up to the filesystem root), then
//! `%LOCALAPPDATA%\Programs\Spid3r`, then absolute system library directories
//! (never a bare name or CWD-relative lookup). The library path is **trusted
//! input**: whoever can write to it runs code in this process. As defence in
//! depth the loaded library must export the SQLite 3.x entry points
//! (`sqlite3_libversion_number` must report 3.x), and setting the
//! `SPID3R_SQLITE_SHA256` environment variable to a 64-character hex digest
//! pins the exact library file (a mismatch skips the candidate). A failed
//! load produces a catchable error that names every location tried.
//!
//! Thread safety: every access to the connection is serialized behind the
//! handle's `Mutex`, and the connection is opened with SQLITE_OPEN_FULLMUTEX,
//! so the raw pointer inside `DbData` is sound to move across threads.

#[cfg(not(target_arch = "wasm32"))]
use crate::value::new_ref;
use crate::value::{NativeCtx, Value};
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
use std::ffi::c_void;
#[cfg(not(target_arch = "wasm32"))]
use std::ffi::CString;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------- loading

/// The loaded SQLite C API, as function pointers resolved once at load time.
#[cfg(not(target_arch = "wasm32"))]
pub struct SqliteApi {
    pub initialize: unsafe extern "C" fn() -> i32,
    pub open_v2: unsafe extern "C" fn(*const u8, *mut *mut c_void, i32, *const u8) -> i32,
    pub close_v2: unsafe extern "C" fn(*mut c_void) -> i32,
    pub prepare_v2:
        unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut *mut c_void, *mut *const u8) -> i32,
    pub step: unsafe extern "C" fn(*mut c_void) -> i32,
    pub finalize: unsafe extern "C" fn(*mut c_void) -> i32,
    pub bind_int64: unsafe extern "C" fn(*mut c_void, i32, i64) -> i32,
    pub bind_double: unsafe extern "C" fn(*mut c_void, i32, f64) -> i32,
    pub bind_text: unsafe extern "C" fn(*mut c_void, i32, *const u8, i32, isize) -> i32,
    pub bind_blob: unsafe extern "C" fn(*mut c_void, i32, *const u8, i32, isize) -> i32,
    pub bind_null: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    pub column_count: unsafe extern "C" fn(*mut c_void) -> i32,
    pub column_type: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    pub column_int64: unsafe extern "C" fn(*mut c_void, i32) -> i64,
    pub column_double: unsafe extern "C" fn(*mut c_void, i32) -> f64,
    pub column_text: unsafe extern "C" fn(*mut c_void, i32) -> *const u8,
    pub column_blob: unsafe extern "C" fn(*mut c_void, i32) -> *const u8,
    pub column_bytes: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    pub column_name: unsafe extern "C" fn(*mut c_void, i32) -> *const u8,
    pub errmsg: unsafe extern "C" fn(*mut c_void) -> *const u8,
    pub changes: unsafe extern "C" fn(*mut c_void) -> i32,
    pub last_insert_rowid: unsafe extern "C" fn(*mut c_void) -> i64,
    pub libversion_number: unsafe extern "C" fn() -> i32,
    pub libversion: unsafe extern "C" fn() -> *const std::ffi::c_char,
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "wasm32"))]
const SQLITE_OK: i32 = 0;
#[cfg(not(target_arch = "wasm32"))]
const SQLITE_ROW: i32 = 100;
#[cfg(not(target_arch = "wasm32"))]
const SQLITE_DONE: i32 = 101;
/// SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX.
#[cfg(not(target_arch = "wasm32"))]
const OPEN_FLAGS: i32 = 0x2 | 0x4 | 0x1_0000;
/// SQLITE_TRANSIENT: SQLite copies the bound buffer.
#[cfg(not(target_arch = "wasm32"))]
const TRANSIENT: isize = -1;

#[cfg(not(target_arch = "wasm32"))]
const COL_INT: i32 = 1;
#[cfg(not(target_arch = "wasm32"))]
const COL_FLOAT: i32 = 2;
#[cfg(not(target_arch = "wasm32"))]
const COL_TEXT: i32 = 3;
#[cfg(not(target_arch = "wasm32"))]
const COL_BLOB: i32 = 4;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
const COL_NULL: i32 = 5;

#[cfg(all(not(target_arch = "wasm32"), windows))]
mod loader {
    use super::*;
    pub type Handle = *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lpfilename: *const u16) -> Handle;
        fn GetProcAddress(hmodule: Handle, lpprocname: *const u8) -> Handle;
    }

    pub fn library_names() -> &'static [&'static str] {
        &["sqlite3.dll"]
    }

    pub fn open(path: &std::path::Path) -> Result<Handle, String> {
        let wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: wide is a NUL-terminated UTF-16 path passed to Win32 LoadLibraryW.
        let h = unsafe { LoadLibraryW(wide.as_ptr()) };
        if h.is_null() {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            Ok(h)
        }
    }

    pub fn symbol(h: Handle, name: &str) -> Option<*mut c_void> {
        let c = match CString::new(name) {
            Ok(c) => c,
            Err(_) => return None,
        };
        // SAFETY: h is a live module handle returned by LoadLibraryW and c is a NUL-terminated ASCII symbol name.
        let p = unsafe { GetProcAddress(h, c.as_ptr() as *const u8) };
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), unix))]
mod loader {
    use super::*;
    pub type Handle = *mut c_void;

    #[cfg_attr(target_os = "linux", link(name = "dl"))]
    extern "C" {
        fn dlopen(filename: *const std::ffi::c_char, flag: i32) -> Handle;
        fn dlsym(handle: Handle, symbol: *const std::ffi::c_char) -> Handle;
    }

    pub fn library_names() -> &'static [&'static str] {
        if cfg!(target_os = "macos") {
            &["libsqlite3.dylib", "libsqlite3.0.dylib"]
        } else {
            &["libsqlite3.so.0", "libsqlite3.so"]
        }
    }

    pub fn open(path: &std::path::Path) -> Result<Handle, String> {
        let c = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "library path contains a NUL byte".to_string())?;
        // SAFETY: c is a NUL-terminated library path passed to POSIX dlopen.
        let h = unsafe { dlopen(c.as_ptr(), 2) }; // RTLD_NOW
        if h.is_null() {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            Ok(h)
        }
    }

    pub fn symbol(h: Handle, name: &str) -> Option<*mut c_void> {
        let c = CString::new(name).ok()?;
        // SAFETY: h is a live handle returned by dlopen and c is a NUL-terminated symbol name.
        let p = unsafe { dlsym(h, c.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }
}

/// Candidate locations for the SQLite shared library, in order.
///
/// The legacy `SPID3R_SQLITE_PATH` variable is checked first (process env
/// beats the INI), then `paths.sqlite_path` (the INI layer and the generic
/// `SPID3R_PATHS_SQLITE_PATH` spelling resolve through it). Note the
/// library is loaded once per process into a shared handle, so a config
/// reload cannot move it — `paths.sqlite_path` is StartupOnly.
#[cfg(not(target_arch = "wasm32"))]
fn candidate_paths() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let legacy = std::env::var("SPID3R_SQLITE_PATH")
        .ok()
        .filter(|p| !p.trim().is_empty());
    let configured = crate::config::get("paths.sqlite_path");
    add_override_candidates(&mut out, legacy.as_deref(), configured.as_deref());
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        while let Some(dir) = cur {
            for name in loader::library_names() {
                let cand = dir.join(name);
                if cand.is_file() {
                    out.push(cand);
                }
            }
            cur = dir.parent();
        }
    }
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let installed = std::path::PathBuf::from(local)
                .join("Programs")
                .join("Spid3r")
                .join("sqlite3.dll");
            if installed.is_file() {
                out.push(installed);
            }
        }
    }
    // DB-02: only absolute system directories are searched for the default
    // library — a bare `sqlite3.dll`/`libsqlite3.so` name would let the OS
    // loader consult the current working directory or a relative search path.
    for dir in system_library_dirs() {
        for name in loader::library_names() {
            let cand = dir.join(name);
            if cand.is_file() {
                out.push(cand);
            }
        }
    }
    out
}

/// Absolute directories where the OS ships SQLite (or where standard package
/// managers install it). Never relative: see `candidate_paths`.
#[cfg(not(target_arch = "wasm32"))]
fn system_library_dirs() -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        dirs.push(PathBuf::from(root).join("System32"));
        if cfg!(target_pointer_width = "32") {
            // 32-bit process on 64-bit Windows: Sysnative reaches the real
            // 64-bit System32 without WOW64 redirection.
            dirs.push(PathBuf::from("C:\\Windows\\Sysnative"));
        }
    } else if cfg!(target_os = "macos") {
        for p in [
            "/usr/lib",
            "/usr/local/lib",
            "/opt/homebrew/lib",
            "/opt/local/lib",
        ] {
            dirs.push(PathBuf::from(p));
        }
    } else {
        for p in [
            "/usr/lib",
            "/usr/lib64",
            "/lib",
            "/lib64",
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/local/lib",
        ] {
            dirs.push(PathBuf::from(p));
        }
    }
    dirs
}

/// Optional SHA-256 pin (`SPID3R_SQLITE_SHA256`, 64 hex characters). When set,
/// only a library whose file hash matches is loaded.
#[cfg(not(target_arch = "wasm32"))]
fn sqlite_sha256_pin() -> Option<String> {
    std::env::var("SPID3R_SQLITE_SHA256")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_sqlite_sha256(path: &std::path::Path, expected: &str) -> Result<(), String> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("SPID3R_SQLITE_SHA256 must be a 64-character hex SHA-256 digest".to_string());
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("cannot read library for sha256 check: {}", e))?;
    let got = crate::pkg::sha256_hex(&bytes).to_ascii_lowercase();
    if got != expected {
        return Err(format!(
            "sha256 mismatch (expected {}, got {})",
            expected, got
        ));
    }
    Ok(())
}

/// SQLite 3.x reports `sqlite3_libversion_number()` as `major*1_000_000 +
/// minor*1_000 + patch` (e.g. 3045001 for 3.45.1).
#[cfg(not(target_arch = "wasm32"))]
fn sqlite_version_supported(version: i32) -> bool {
    (3_000_000..4_000_000).contains(&version)
}

#[cfg(not(target_arch = "wasm32"))]
fn add_override_candidates(
    out: &mut Vec<std::path::PathBuf>,
    legacy: Option<&str>,
    configured: Option<&str>,
) {
    if let Some(path) = legacy.filter(|p| !p.trim().is_empty()) {
        out.push(std::path::PathBuf::from(path));
    }
    if let Some(path) = configured.filter(|p| !p.trim().is_empty()) {
        if Some(path) != legacy {
            out.push(std::path::PathBuf::from(path));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn load_sqlite() -> Result<&'static SqliteApi, String> {
    static API: OnceLock<Result<SqliteApi, String>> = OnceLock::new();
    let result = API.get_or_init(|| {
        let mut tried: Vec<String> = Vec::new();
        let mut handle: Option<loader::Handle> = None;
        let mut loaded_path: Option<std::path::PathBuf> = None;
        let pin = sqlite_sha256_pin();
        for path in candidate_paths() {
            let is_bare = path.parent().is_none_or(|p| p.as_os_str().is_empty());
            if !is_bare && !path.exists() {
                tried.push(format!("{} (not found)", path.display()));
                continue;
            }
            if let Some(expected) = pin.as_deref() {
                if path.is_file() {
                    if let Err(e) = verify_sqlite_sha256(&path, expected) {
                        tried.push(format!("{} ({})", path.display(), e));
                        continue;
                    }
                } else {
                    tried.push(format!(
                        "{} (SPID3R_SQLITE_SHA256 pin requires a regular file path)",
                        path.display()
                    ));
                    continue;
                }
            }
            match loader::open(&path) {
                Ok(h) => {
                    loaded_path = Some(path);
                    handle = Some(h);
                    break;
                }
                Err(e) => tried.push(format!("{} (load failed: {})", path.display(), e)),
            }
        }
        let handle = match handle {
            Some(h) => h,
            None => {
                return Err(format!(
                    "cannot load the SQLite library (sqlite3). Tried: {}. \
                     Put sqlite3.dll/libsqlite3.so next to the spid3r executable, \
                     or set paths.sqlite_path in spid3r.ini (or the \
                     SPID3R_SQLITE_PATH environment variable) to its full path.",
                    if tried.is_empty() {
                        "no candidates".to_string()
                    } else {
                        tried.join("; ")
                    }
                ))
            }
        };
        let where_loaded = loaded_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        /// Resolve one symbol and transmute it to the caller-inferred type.
        fn sym_as<T>(handle: loader::Handle, name: &str) -> Result<T, String>
        where
            T: Copy,
        {
            let p = loader::symbol(handle, name)
                .ok_or_else(|| format!("SQLite library is missing symbol {}", name))?;
            // SAFETY: p is a non-null function pointer returned by dlsym/GetProcAddress matching the exact SQLite C ABI signature T.
            Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
        }
        let api = SqliteApi {
            initialize: sym_as(handle, "sqlite3_initialize")?,
            open_v2: sym_as(handle, "sqlite3_open_v2")?,
            close_v2: sym_as(handle, "sqlite3_close_v2")?,
            prepare_v2: sym_as(handle, "sqlite3_prepare_v2")?,
            step: sym_as(handle, "sqlite3_step")?,
            finalize: sym_as(handle, "sqlite3_finalize")?,
            bind_int64: sym_as(handle, "sqlite3_bind_int64")?,
            bind_double: sym_as(handle, "sqlite3_bind_double")?,
            bind_text: sym_as(handle, "sqlite3_bind_text")?,
            bind_blob: sym_as(handle, "sqlite3_bind_blob")?,
            bind_null: sym_as(handle, "sqlite3_bind_null")?,
            column_count: sym_as(handle, "sqlite3_column_count")?,
            column_type: sym_as(handle, "sqlite3_column_type")?,
            column_int64: sym_as(handle, "sqlite3_column_int64")?,
            column_double: sym_as(handle, "sqlite3_column_double")?,
            column_text: sym_as(handle, "sqlite3_column_text")?,
            column_blob: sym_as(handle, "sqlite3_column_blob")?,
            column_bytes: sym_as(handle, "sqlite3_column_bytes")?,
            column_name: sym_as(handle, "sqlite3_column_name")?,
            errmsg: sym_as(handle, "sqlite3_errmsg")?,
            changes: sym_as(handle, "sqlite3_changes")?,
            last_insert_rowid: sym_as(handle, "sqlite3_last_insert_rowid")?,
            libversion_number: sym_as(handle, "sqlite3_libversion_number")?,
            libversion: sym_as(handle, "sqlite3_libversion")?,
        };
        // DB-02: verify the loaded module identifies itself as SQLite 3.x
        // before its entry points are trusted.
        // SAFETY: libversion_number is a plain SQLite C entry point resolved from the loaded library.
        let version = unsafe { (api.libversion_number)() };
        if !sqlite_version_supported(version) {
            return Err(format!(
                "SQLite library at '{}' reports unsupported version number {} (expected SQLite 3.x)",
                where_loaded, version
            ));
        }
        // SAFETY: libversion is a plain SQLite C entry point returning a static NUL-terminated string.
        let vptr = unsafe { (api.libversion)() };
        if vptr.is_null() {
            return Err(format!(
                "SQLite library at '{}' returned a null version string",
                where_loaded
            ));
        }
        // SAFETY: vptr is non-null and NUL-terminated per the SQLite C API contract.
        let vstr = unsafe { std::ffi::CStr::from_ptr(vptr) }
            .to_string_lossy()
            .into_owned();
        if !vstr.starts_with("3.") {
            return Err(format!(
                "SQLite library at '{}' reports unexpected version '{}' (expected 3.x)",
                where_loaded, vstr
            ));
        }
        Ok(api)
    });
    let api = result.as_ref().map_err(|e| e.clone())?;
    // Explicit global initialization before the first open. sqlite3_open
    // would do this lazily, but at least one shipped SQLite build (3.53.1,
    // as shipped with CPython on Windows) faults when the lazy path runs in
    // a host process — an explicit call is documented as always safe and
    // idempotent.
    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
    let rc = unsafe { (api.initialize)() };
    if rc != SQLITE_OK {
        return Err(format!("sqlite3_initialize failed (rc={})", rc));
    }
    Ok(api)
}

// ------------------------------------------------------------- the handle

/// An open SQLite connection. `Drop` closes it; every method locks.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct DbData {
    pub path: String,
    db: *mut c_void,
    closed: bool,
}

// SAFETY: the connection is opened with SQLITE_OPEN_FULLMUTEX and all access
// is serialized behind the handle's `Arc<Mutex<DbData>>`.
unsafe impl Send for DbData {}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for DbData {
    fn drop(&mut self) {
        if !self.closed && !self.db.is_null() {
            // The API is always loaded when a handle exists; on the
            // impossible failure path there is nothing to close.
            if let Ok(api) = load_sqlite() {
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                unsafe { (api.close_v2)(self.db) };
            }
        }
        self.db = std::ptr::null_mut();
    }
}

// ------------------------------------------------------------- statements

/// One SQL statement batch's execution result.
#[cfg(not(target_arch = "wasm32"))]
struct StepOutcome {
    changes: i64,
    last_id: i64,
}

#[cfg(not(target_arch = "wasm32"))]
fn errmsg_of(api: &SqliteApi, db: *mut c_void) -> String {
    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
    let p = unsafe { (api.errmsg)(db) };
    if p.is_null() {
        "unknown SQLite error".to_string()
    } else {
        // `c_char` is `i8` on x86_64 but `u8` on aarch64 Linux — hardcoding
        // either breaks the other target, so always cast through c_char.
        String::from_utf8_lossy(
            // SAFETY: p was verified non-null and points to a SQLite-owned NUL-terminated UTF-8 string valid for the statement/db borrow.
            unsafe { std::ffi::CStr::from_ptr(p as *const std::ffi::c_char) }.to_bytes(),
        )
        .into_owned()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
enum SqlTok {
    Word(String),
    Str(String),
    Param(Option<usize>),
    Other(char),
}

#[cfg(not(target_arch = "wasm32"))]
fn tokenize_sql(text: &str) -> Result<Vec<SqlTok>, String> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        let ch = b[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `-- ... \n`
        if ch == b'-' && i + 1 < b.len() && b[i + 1] == b'-' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if ch == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        // Single- or double-quoted SQL string literal ('' / "" escapes).
        if ch == b'\'' || ch == b'"' {
            let q = ch;
            let mut j = i + 1;
            let mut lit = String::new();
            let mut closed = false;
            while j < b.len() {
                if b[j] == q {
                    if j + 1 < b.len() && b[j + 1] == q {
                        lit.push(q as char);
                        j += 2;
                        continue;
                    }
                    closed = true;
                    j += 1;
                    break;
                }
                let rest = &text[j..];
                let Some(c) = rest.chars().next() else {
                    break;
                };
                lit.push(c);
                j += c.len_utf8();
            }
            if !closed {
                return Err("sql: unterminated string literal".to_string());
            }
            out.push(SqlTok::Str(lit));
            i = j;
            continue;
        }
        // Positional bind parameter `?` or `?NNN`.
        if ch == b'?' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let idx = if j > i + 1 {
                let n = text[i + 1..j]
                    .parse::<usize>()
                    .map_err(|_| "sql: invalid parameter index".to_string())?;
                Some(n)
            } else {
                None
            };
            out.push(SqlTok::Param(idx));
            i = j;
            continue;
        }
        // Bare ASCII keyword / identifier.
        if ch.is_ascii_alphabetic() || ch == b'_' {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(SqlTok::Word(text[start..i].to_ascii_lowercase()));
            continue;
        }
        let rest = &text[i..];
        let c = rest.chars().next().unwrap();
        out.push(SqlTok::Other(c));
        i += c.len_utf8();
    }
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_sql_path_token(tok: &SqlTok, params: &[Value]) -> Result<String, String> {
    match tok {
        SqlTok::Str(s) => Ok(s.clone()),
        SqlTok::Param(opt_idx) => {
            let one_based = opt_idx.unwrap_or(1);
            if one_based == 0 {
                return Err(
                    "sql: invalid positional parameter ?0 under security.basedir".to_string(),
                );
            }
            match params.get(one_based - 1) {
                Some(Value::Str(s)) => Ok(s.to_string()),
                _ => Err(
                    "sql statement opens a database file via parameter, but no string value was bound for it; denied by security.basedir"
                        .to_string(),
                ),
            }
        }
        _ => Err(
            "sql statement opens a database file using a dynamic expression; under security.basedir only a simple string literal or positional ? parameter is allowed"
                .to_string(),
        ),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn policy_check_sql_with_checker(
    sql_text: &str,
    params: &[Value],
    checker: impl Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    // DB-01: structural scan instead of a first-token check. Every ATTACH /
    // VACUUM ... INTO / file-redirecting PRAGMA is found wherever it appears
    // in the statement stream (after WITH, EXPLAIN, inside multi-statement
    // text), outside string literals and comments (the tokenizer strips both).
    let toks = tokenize_sql(sql_text)?;
    let mut paths: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let word = match &toks[i] {
            SqlTok::Word(w) => Some(w.as_str()),
            _ => None,
        };
        match word {
            Some("attach") => {
                let mut j = i + 1;
                if matches!(toks.get(j), Some(SqlTok::Word(w)) if w == "database") {
                    j += 1;
                }
                let path_tok = toks.get(j).ok_or_else(|| {
                    "ATTACH under security.basedir requires a simple string literal or positional ? parameter"
                        .to_string()
                })?;
                let rest = &toks[j + 1..];
                if rest.len() < 2
                    || !matches!(&rest[0], SqlTok::Word(w) if w == "as")
                    || !matches!(&rest[1], SqlTok::Word(_) | SqlTok::Str(_))
                {
                    return Err(
                        "ATTACH under security.basedir requires a simple string literal or positional ? parameter"
                            .to_string(),
                    );
                }
                paths.push(resolve_sql_path_token(path_tok, params)?);
                i = j + 2;
                continue;
            }
            Some("vacuum") => {
                // `VACUUM [<schema>] INTO <path>`: look ahead within the
                // statement for INTO (stopping at ';').
                let mut j = i + 1;
                let mut into_at = None;
                while j < toks.len() && j <= i + 3 {
                    if matches!(&toks[j], SqlTok::Other(';')) {
                        break;
                    }
                    if matches!(&toks[j], SqlTok::Word(w) if w == "into") {
                        into_at = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(k) = into_at {
                    let path_tok = toks.get(k + 1).ok_or_else(|| {
                        "VACUUM INTO under security.basedir requires a simple string literal or positional ? parameter"
                            .to_string()
                    })?;
                    paths.push(resolve_sql_path_token(path_tok, params)?);
                    i = k + 1;
                    continue;
                }
            }
            Some("pragma") => {
                let mut j = i + 1;
                while j < toks.len() && !matches!(toks[j], SqlTok::Other(';')) {
                    if let SqlTok::Word(w) | SqlTok::Str(w) = &toks[j] {
                        if w.eq_ignore_ascii_case("temp_store_directory")
                            || w.eq_ignore_ascii_case("data_store_directory")
                        {
                            return Err(
                                "PRAGMA temp_store_directory/data_store_directory is denied under security.basedir"
                                    .to_string(),
                            );
                        }
                    }
                    j += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    for path in paths {
        if path == ":memory:" {
            continue;
        }
        let trimmed = path.trim_start();
        if trimmed
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file:"))
        {
            return Err(
                "SQLite URI filenames ('file:...') are denied under security.basedir".to_string(),
            );
        }
        checker(&path)?;
    }
    Ok(())
}

/// SEC-F1 / DB-01: enforce the path policy on SQL statements that open or
/// create database files (`ATTACH`, `VACUUM INTO`, directory-redirecting
/// `PRAGMA`). Enforced whenever `security.basedir` is active *or* filesystem
/// access is denied (`--sandbox` / `security.deny_filesystem`).
#[cfg(not(target_arch = "wasm32"))]
fn policy_check_sql_file_paths(sql_text: &str, params: &[Value]) -> Result<(), String> {
    let (basedir_on, denied) = {
        let pol = crate::stdlib::fs_policy::policy();
        (
            crate::stdlib::fs_policy::basedir_active(&pol),
            crate::stdlib::sandbox_armed() || pol.deny_filesystem,
        )
    };
    if !basedir_on && !denied {
        return Ok(());
    }
    if denied {
        return policy_check_sql_with_checker(sql_text, params, |p| {
            Err(format!("path outside basedir: {}", p))
        });
    }
    policy_check_sql_with_checker(sql_text, params, crate::stdlib::fs_policy::check_path)
}

/// Prepare, bind, and run every statement in `sql` (a `?`-tail loop, so
/// multi-statement DDL works without `sqlite3_exec`). `on_row` fires per
/// result row (used by `query`).
#[cfg(not(target_arch = "wasm32"))]
fn run_sql(
    db: *mut c_void,
    sql: &str,
    params: &[Value],
    on_row: &mut dyn FnMut(&SqliteApi, *mut c_void),
) -> Result<StepOutcome, String> {
    let api = load_sqlite()?;
    let sql_c = CString::new(sql.as_bytes()).map_err(|_| "SQL contains a NUL byte".to_string())?;
    let mut tail: *const u8 = sql_c.as_ptr() as *const u8;
    // SAFETY: tail points to the start of sql's byte buffer, so tail.add(sql.len()) is the exact one-past-the-end pointer.
    let end = unsafe { tail.add(sql.len()) };
    let mut total = StepOutcome {
        changes: 0,
        last_id: 0,
    };
    while tail < end {
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let mut next: *const u8 = std::ptr::null();
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        let rc = unsafe {
            (api.prepare_v2)(
                db,
                tail,
                (end as usize - tail as usize) as i32,
                &mut stmt,
                &mut next,
            )
        };
        if rc != SQLITE_OK {
            return Err(errmsg_of(api, db));
        }
        if stmt.is_null() {
            break; // only whitespace/comment remained
        }
        // SEC-F1: enforce security.basedir on ATTACH / VACUUM INTO / directory
        // PRAGMAs before stepping. Finalize `stmt` on error so no prepared
        // handle leaks.
        {
            let stmt_len = if !next.is_null()
                && (next as usize) >= (tail as usize)
                && (next as usize) <= (end as usize)
            {
                (next as usize) - (tail as usize)
            } else {
                (end as usize).saturating_sub(tail as usize)
            };
            // SAFETY: `tail..tail+stmt_len` is bounded within `tail..end`,
            // which is the valid byte buffer of `sql_c`.
            let stmt_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail, stmt_len) };
            let stmt_text = String::from_utf8_lossy(stmt_bytes);
            if let Err(e) = policy_check_sql_file_paths(&stmt_text, params) {
                // SAFETY: `stmt` is non-null and owned by this loop iteration.
                unsafe { (api.finalize)(stmt) };
                return Err(e);
            }
        }
        // Bind (1-based indices).
        for (i, p) in params.iter().enumerate() {
            let idx = (i + 1) as i32;
            let rc = match p {
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                Value::Null => unsafe { (api.bind_null)(stmt, idx) },
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                Value::Int(v) => unsafe { (api.bind_int64)(stmt, idx, *v) },
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                Value::Float(v) => unsafe { (api.bind_double)(stmt, idx, *v) },
                Value::Str(s) => {
                    // SQLite takes an i32 length; a value above 2 GB would wrap
                    // and bind a truncated (or negative-length) string.
                    let len = match i32::try_from(s.len()) {
                        Ok(l) => l,
                        Err(_) => {
                            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                            unsafe { (api.finalize)(stmt) };
                            return Err(format!(
                                "sql parameter {} is {} bytes, over the {}-byte limit",
                                idx,
                                s.len(),
                                i32::MAX
                            ));
                        }
                    };
                    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                    unsafe { (api.bind_text)(stmt, idx, s.as_ptr(), len, TRANSIENT) }
                }
                Value::Bytes(b) => {
                    let data = b.lock().unwrap().clone();
                    let len = match i32::try_from(data.len()) {
                        Ok(l) => l,
                        Err(_) => {
                            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                            unsafe { (api.finalize)(stmt) };
                            return Err(format!(
                                "sql parameter {} is {} bytes, over the {}-byte limit",
                                idx,
                                data.len(),
                                i32::MAX
                            ));
                        }
                    };
                    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                    unsafe { (api.bind_blob)(stmt, idx, data.as_ptr(), len, TRANSIENT) }
                }
                other => {
                    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                    unsafe { (api.finalize)(stmt) };
                    return Err(format!(
                        "cannot bind a {} value as a SQL parameter (use null/int/float/string/bytes)",
                        crate::value::type_name(other)
                    ));
                }
            };
            if rc != SQLITE_OK {
                let msg = errmsg_of(api, db);
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                unsafe { (api.finalize)(stmt) };
                return Err(msg);
            }
        }
        loop {
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let rc = unsafe { (api.step)(stmt) };
            if rc == SQLITE_ROW {
                on_row(api, stmt);
            } else if rc == SQLITE_DONE {
                break;
            } else {
                let msg = errmsg_of(api, db);
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                unsafe { (api.finalize)(stmt) };
                return Err(msg);
            }
        }
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        unsafe { (api.finalize)(stmt) };
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        total.changes += unsafe { (api.changes)(db) } as i64;
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        total.last_id = unsafe { (api.last_insert_rowid)(db) };
        tail = next;
        if next.is_null() {
            break;
        }
    }
    Ok(total)
}

#[cfg(not(target_arch = "wasm32"))]
fn row_value(api: &SqliteApi, stmt: *mut c_void, col: i32) -> Value {
    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
    match unsafe { (api.column_type)(stmt, col) } {
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        COL_INT => Value::Int(unsafe { (api.column_int64)(stmt, col) }),
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        COL_FLOAT => Value::Float(unsafe { (api.column_double)(stmt, col) }),
        COL_TEXT => {
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let len = unsafe { (api.column_bytes)(stmt, col) };
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let p = unsafe { (api.column_text)(stmt, col) };
            if p.is_null() || len <= 0 {
                return Value::Str(String::new().into());
            }
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let bytes = unsafe { std::slice::from_raw_parts(p, len as usize) };
            Value::Str(String::from_utf8_lossy(bytes).into_owned().into())
        }
        COL_BLOB => {
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let len = unsafe { (api.column_bytes)(stmt, col) };
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let p = unsafe { (api.column_blob)(stmt, col) };
            if p.is_null() || len <= 0 {
                return Value::Bytes(crate::value::new_acyclic_ref(Vec::new()));
            }
            // SAFETY: p was verified non-null and len > 0 as reported by sqlite3_column_bytes for the live row buffer.
            let bytes = unsafe { std::slice::from_raw_parts(p, len as usize) }.to_vec();
            Value::Bytes(crate::value::new_acyclic_ref(bytes))
        }
        _ => Value::Null,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn column_names(api: &SqliteApi, stmt: *mut c_void) -> Vec<String> {
    // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
    let n = unsafe { (api.column_count)(stmt) };
    (0..n)
        .map(|c| {
            // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
            let p = unsafe { (api.column_name)(stmt, c) };
            if p.is_null() {
                format!("col{}", c)
            } else {
                String::from_utf8_lossy(
                    // SAFETY: p was verified non-null and points to a SQLite-owned NUL-terminated UTF-8 string valid for the statement/db borrow.
                    unsafe { std::ffi::CStr::from_ptr(p as *const std::ffi::c_char) }.to_bytes(),
                )
                .into_owned()
            }
        })
        .collect()
}

// ---------------------------------------------------------------- methods

/// The `Value::Database` method table: `query`, `run`, `exec`, `close`.
#[cfg(not(target_arch = "wasm32"))]
pub fn database_method(
    d: &Arc<Mutex<DbData>>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "query" | "run" | "exec" => {
            if args.is_empty() || args.len() > 2 {
                return Err(format!("{} takes (sql) or (sql, params)", name));
            }
            let sql = match &args[0] {
                Value::Str(s) => s.clone(),
                other => {
                    return Err(format!(
                        "{} expects a SQL string, found {}",
                        name,
                        crate::value::type_name(other)
                    ))
                }
            };
            let params: Vec<Value> = match args.get(1) {
                None => Vec::new(),
                Some(Value::List(l)) => l.lock().unwrap().clone_items(),
                Some(Value::Tuple(t)) => t.lock().unwrap().0.clone(),
                Some(other) => {
                    return Err(format!(
                        "{} params must be a list, found {}",
                        name,
                        crate::value::type_name(other)
                    ))
                }
            };
            let guard = d.lock().unwrap();
            if guard.closed {
                return Err("database is closed".to_string());
            }
            let db = guard.db;
            let mut rows: Vec<Value> = Vec::new();
            let outcome = run_sql(db, &sql, &params, &mut |api, stmt| {
                let names = column_names(api, stmt);
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                let n = unsafe { (api.column_count)(stmt) };
                let mut m: HashMap<String, Value> = HashMap::with_capacity(n as usize);
                for c in 0..n {
                    m.insert(names[c as usize].clone(), row_value(api, stmt, c));
                }
                rows.push(Value::Map(new_ref(
                    crate::value::collections::MapData::from_entries(
                        m.into_iter()
                            .map(|(k, v)| (crate::value::MapKey::Str(k.into()), v))
                            .collect(),
                    ),
                )));
            })?;
            if name == "query" {
                Ok(Value::List(new_ref(
                    crate::value::collections::seq::VecData::from_items(rows),
                )))
            } else {
                Ok(Value::Map(new_ref(
                    crate::value::collections::MapData::from_entries(vec![
                        (
                            crate::value::MapKey::Str("changes".into()),
                            Value::Int(outcome.changes),
                        ),
                        (
                            crate::value::MapKey::Str("last_id".into()),
                            Value::Int(outcome.last_id),
                        ),
                    ]),
                )))
            }
        }
        "close" => {
            let mut guard = d.lock().unwrap();
            if !guard.closed {
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                unsafe { (load_sqlite()?.close_v2)(guard.db) };
                guard.db = std::ptr::null_mut();
                guard.closed = true;
            }
            Ok(Value::Null)
        }
        other => Err(format!("database has no method '{}'", other)),
    }
}

// ------------------------------------------------------------- db_open

pub(crate) fn n_db_open(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = args;
        Err("db_open is not supported on WebAssembly (no OS file system)".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::value::collections::install_database_method_hook(database_method);
        if args.len() != 1 {
            return Err(format!(
                "db_open expects 1 argument (path), got {}",
                args.len()
            ));
        }
        let path = match &args[0] {
            Value::Str(s) => s.clone(),
            other => {
                return Err(format!(
                    "db_open expects a path string, found {}",
                    crate::value::type_name(other)
                ))
            }
        };
        let api = load_sqlite()?;
        let cpath = CString::new(path.as_bytes())
            .map_err(|_| "database path contains a NUL byte".to_string())?;
        let mut db: *mut c_void = std::ptr::null_mut();
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        let rc = unsafe {
            (api.open_v2)(
                cpath.as_ptr() as *const u8,
                &mut db,
                OPEN_FLAGS,
                std::ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if db.is_null() {
                format!("cannot open database '{}' (rc={})", path, rc)
            } else {
                let m = errmsg_of(api, db);
                // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
                unsafe { (api.close_v2)(db) };
                m
            };
            return Err(msg);
        }
        // Sensible defaults for application workloads.
        let _ = run_sql(db, "PRAGMA journal_mode=WAL;", &[], &mut |_, _| {});
        let _ = run_sql(db, "PRAGMA foreign_keys=ON;", &[], &mut |_, _| {});
        Ok(Value::Database(Arc::new(Mutex::new(DbData {
            path: path.to_string(),
            db,
            closed: false,
        }))))
    }
}

/// On wasm the driver is absent: every method is a clean error.
#[cfg(target_arch = "wasm32")]
pub fn database_method(
    _d: &Arc<Mutex<DbData>>,
    name: &str,
    _args: &[Value],
) -> Result<Value, String> {
    let _ = name;
    Err("databases are not available on WebAssembly".to_string())
}

/// The `db_open` builtin (registered like every other native).
pub fn native_defs() -> Vec<crate::stdlib::NativeDef> {
    crate::value::collections::install_database_method_hook(database_method);
    vec![("db_open", n_db_open)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_library_candidates_are_absolute_system_paths() {
        let dirs = system_library_dirs();
        assert!(!dirs.is_empty());
        for dir in &dirs {
            assert!(
                dir.is_absolute(),
                "system library dir must be absolute: {}",
                dir.display()
            );
        }
        let has_override = std::env::var("SPID3R_SQLITE_PATH")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || crate::config::get("paths.sqlite_path").is_some_and(|v| !v.trim().is_empty());
        if !has_override {
            for path in candidate_paths() {
                assert!(
                    path.is_absolute(),
                    "candidate must be absolute (no bare/CWD lookup): {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn sha256_pin_accepts_matching_library_and_rejects_tampering() {
        let path =
            std::env::temp_dir().join(format!("spid3r_sqlite_pin_{}.bin", std::process::id()));
        std::fs::write(&path, b"not really sqlite").unwrap();
        let good = crate::pkg::sha256_hex(b"not really sqlite");
        assert!(verify_sqlite_sha256(&path, &good).is_ok());
        assert!(verify_sqlite_sha256(&path, &good.to_ascii_uppercase()).is_ok());
        let err = verify_sqlite_sha256(&path, &"0".repeat(64)).unwrap_err();
        assert!(err.contains("sha256 mismatch"), "unexpected: {}", err);
        let err = verify_sqlite_sha256(&path, "abc").unwrap_err();
        assert!(err.contains("64-character"), "unexpected: {}", err);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sqlite_version_gate_accepts_only_3x() {
        assert!(sqlite_version_supported(3_045_001));
        assert!(sqlite_version_supported(3_000_000));
        assert!(!sqlite_version_supported(2_999_999));
        assert!(!sqlite_version_supported(4_000_000));
        assert!(!sqlite_version_supported(0));
    }

    #[test]
    fn identical_legacy_and_configured_sqlite_paths_are_not_duplicated() {
        let mut paths = Vec::new();
        add_override_candidates(
            &mut paths,
            Some("C:/sqlite/sqlite3.dll"),
            Some("C:/sqlite/sqlite3.dll"),
        );
        assert_eq!(
            paths,
            vec![std::path::PathBuf::from("C:/sqlite/sqlite3.dll")]
        );

        let mut different = Vec::new();
        add_override_candidates(
            &mut different,
            Some("C:/legacy/sqlite3.dll"),
            Some("C:/ini/sqlite3.dll"),
        );
        assert_eq!(different.len(), 2);
    }

    /// The loader resolves symbols and a connection opens/closes cleanly.
    /// Skips (with a notice) when no SQLite library is installed — CI runners
    /// may not have one; the test must never fail because of that.
    #[test]
    fn open_and_close_direct() {
        let api = match load_sqlite() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("skipping: {}", e);
                return;
            }
        };
        let cpath = CString::new("target/db_direct_test.db").unwrap();
        let mut db: *mut c_void = std::ptr::null_mut();
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        let rc = unsafe {
            (api.open_v2)(
                cpath.as_ptr() as *const u8,
                &mut db,
                OPEN_FLAGS,
                std::ptr::null(),
            )
        };
        assert_eq!(rc, SQLITE_OK, "open_v2 failed: {}", errmsg_of(api, db));
        // Round-trip a statement through the shared run_sql path.
        let outcome = run_sql(
            db,
            "DROP TABLE IF EXISTS t; CREATE TABLE t (x INT); INSERT INTO t VALUES (42);",
            &[],
            &mut |_, _| {},
        )
        .expect("statement failed");
        assert_eq!(outcome.changes, 1);
        let mut seen: Vec<i64> = Vec::new();
        run_sql(
            db,
            "SELECT x FROM t",
            &[],
            &mut |api, stmt| match row_value(api, stmt, 0) {
                Value::Int(v) => seen.push(v),
                other => panic!("expected an int, got {:?}", crate::value::type_name(&other)),
            },
        )
        .expect("select failed");
        assert_eq!(seen, vec![42]);
        // SAFETY: SQLite C-API handle/statement pointer is valid, non-null, and serialized under the DbData mutex.
        unsafe { (api.close_v2)(db) };
    }

    #[test]
    fn attach_and_vacuum_policy_checks_enforce_allowlist_and_block_expressions() {
        let allow_in = |p: &str| -> Result<(), String> {
            if p.starts_with("allowed/") {
                Ok(())
            } else {
                Err(format!("outside basedir: {}", p))
            }
        };

        // Allowed in-scope literals & parameters (with comments/trailing semicolons).
        assert!(policy_check_sql_with_checker(
            "/* lead */ ATTACH DATABASE 'allowed/a.db' AS aux;",
            &[],
            allow_in
        )
        .is_ok());
        assert!(policy_check_sql_with_checker(
            "-- comment\nATTACH ? AS aux",
            &[Value::Str("allowed/b.db".into())],
            allow_in
        )
        .is_ok());
        assert!(policy_check_sql_with_checker(
            "ATTACH ?2 AS aux",
            &[
                Value::Str("ignored".into()),
                Value::Str("allowed/c.db".into())
            ],
            allow_in
        )
        .is_ok());
        assert!(policy_check_sql_with_checker("ATTACH ':memory:' AS mem", &[], allow_in).is_ok());
        assert!(policy_check_sql_with_checker("VACUUM", &[], allow_in).is_ok());
        assert!(policy_check_sql_with_checker("VACUUM main", &[], allow_in).is_ok());
        assert!(
            policy_check_sql_with_checker("VACUUM INTO 'allowed/snap.db'", &[], allow_in).is_ok()
        );
        assert!(policy_check_sql_with_checker(
            "VACUUM main INTO ?",
            &[Value::Str("allowed/snap2.db".into())],
            allow_in
        )
        .is_ok());

        // Denied out-of-scope paths.
        assert!(policy_check_sql_with_checker(
            "ATTACH DATABASE '../outside.db' AS aux",
            &[],
            allow_in
        )
        .is_err());
        assert!(policy_check_sql_with_checker(
            "ATTACH ? AS aux",
            &[Value::Str("../outside.db".into())],
            allow_in
        )
        .is_err());
        assert!(
            policy_check_sql_with_checker("VACUUM INTO '../outside.db'", &[], allow_in).is_err()
        );

        // Bypass attempts MUST fail closed: expressions (`||`, `char()`,
        // subqueries), bracket identifiers, `file:` URIs, directory PRAGMAs.
        for hostile in [
            "ATTACH DATABASE ('allowed/' || '../outside.db') AS aux",
            "ATTACH DATABASE substr('allowed/x', 1, 0) || char(46,46,47,120) AS aux",
            "ATTACH DATABASE (SELECT 'allowed/a.db') AS aux",
            "ATTACH DATABASE [allowed/a.db] AS aux",
            "ATTACH DATABASE 'file:../outside.db?mode=ro' AS aux",
            "VACUUM INTO ('allowed/' || '../out.db')",
            "VACUUM INTO 'file:../out.db'",
            "PRAGMA temp_store_directory = '/tmp'",
            "PRAGMA main.data_store_directory = '/tmp'",
            "PRAGMA \"temp_store_directory\" = '/tmp'",
            "PRAGMA 'TEMP_STORE_DIRECTORY' = '/tmp'",
            "PRAGMA main.\"data_store_directory\" = '/tmp'",
            "PRAGMA `temp_store_directory` = '/tmp'",
        ] {
            assert!(
                policy_check_sql_with_checker(hostile, &[], allow_in).is_err(),
                "expected hostile SQL to be denied: {}",
                hostile
            );
        }

        // UTF-8 path where byte 5 falls inside a multi-byte character
        // (`'日'` = 3 bytes, `'本'` = 3 bytes -> offset 5 is mid-char) must
        // never panic when checking the `file:` URI prefix.
        assert!(policy_check_sql_with_checker("ATTACH '日本語.db' AS aux", &[], allow_in).is_err());
        assert!(
            policy_check_sql_with_checker("ATTACH 'allowed/日本語.db' AS aux", &[], allow_in)
                .is_ok()
        );
    }

    #[test]
    fn attach_is_unrestricted_without_basedir() {
        assert_eq!(
            policy_check_sql_file_paths("ATTACH DATABASE 'whatever.db' AS x", &[]),
            Ok(())
        );
        assert_eq!(
            policy_check_sql_file_paths("VACUUM INTO 'snapshot.db'", &[]),
            Ok(())
        );
        assert_eq!(policy_check_sql_file_paths("SELECT 1", &[]), Ok(()));
    }
}
