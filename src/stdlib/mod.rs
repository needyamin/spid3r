//! Standard library: console, files, time, env, process, conversions, and
//! networking (`net`: TCP sockets + HTTP framing). Every call that touches
//! the operating system is explicit; there is no implicit shell.

pub mod argon2;
pub mod bcrypt;
pub mod compress;
pub mod csv;
pub mod datetime;
pub mod db;
pub(crate) mod deflate;
pub mod digest;
pub mod entropy;
pub mod eventloop;
pub mod file;
pub mod fs_policy;
pub mod kdf;
pub mod media;
pub mod multipart;
pub mod mysql;
pub mod net;
pub mod postgres;
pub mod proc;
pub mod regex;
pub mod serialize;
pub mod shutdown;
pub mod signal;
pub(crate) mod swar;
pub mod timer;
pub mod tz;
pub mod unicode;
mod unicode_tables;

use std::cell::Cell;
use std::sync::{Arc, OnceLock};

use crate::environment::Env;
use crate::pkg::{sha256_bytes, sha256_hex};
use crate::sched::Scheduler;
use crate::value::collections;
use crate::value::{
    display_value, new_ref, truthy, values_equal, MapKey, NativeCtx, NativeFn, Value,
};

/// Signature of a native builtin.
pub type NativeDef = (
    &'static str,
    fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
);

/// Canonical `string` implementation. The VM inlines this native in its
/// `Call` dispatch, and must compare the *installed function pointer* rather
/// than the name: `native_defs()` may have replaced it with a configuration
/// stub (`security.disable_natives`, pin failure) or a host-registered
/// function of the same name. Comparing the pointer keeps the fast path on
/// the single policy funnel instead of bypassing it (Phase 2 security fix).
pub(crate) fn inline_string_impl() -> crate::vm::NativeImpl {
    n_string
}

/// Returns `true` when `func` is one of the canonical console-printing natives
/// (`print`, `println`, `eprint`), matched by function pointer rather than name.
pub(crate) fn is_print_native(func: crate::vm::NativeImpl) -> bool {
    std::ptr::fn_addr_eq(func, n_print as crate::vm::NativeImpl)
        || std::ptr::fn_addr_eq(func, n_println as crate::vm::NativeImpl)
        || std::ptr::fn_addr_eq(func, n_eprint as crate::vm::NativeImpl)
}

/// Canonical `len` implementation; see [`inline_string_impl`].
pub(crate) fn inline_len_impl() -> crate::vm::NativeImpl {
    n_len
}

/// Canonical `ord` implementation; see [`inline_string_impl`].
pub(crate) fn inline_ord_impl() -> crate::vm::NativeImpl {
    n_ord
}

/// Canonical bitwise builtin implementations for zero-alloc inline dispatch (`SH-2`).
pub(crate) fn inline_bit_and_impl() -> crate::vm::NativeImpl {
    n_bit_and
}
pub(crate) fn inline_bit_or_impl() -> crate::vm::NativeImpl {
    n_bit_or
}
pub(crate) fn inline_bit_xor_impl() -> crate::vm::NativeImpl {
    n_bit_xor
}
pub(crate) fn inline_shl_impl() -> crate::vm::NativeImpl {
    n_shl
}
pub(crate) fn inline_shr_impl() -> crate::vm::NativeImpl {
    n_shr
}

/// Freestanding-only subset (`spid3r build --freestanding`).
pub fn freestanding_defs() -> Vec<NativeDef> {
    vec![
        ("print", n_print),
        ("println", n_println),
        ("eprint", n_eprint),
        ("string", n_string),
        ("len", n_len),
        ("type_of", n_type_of),
    ]
}

/// Minimal CLI I/O + core pure scalar builtins (`spid3r_reg_io`) so pure-compute
/// slim AOT binaries avoid linking heavy stdlib subsystems (`P4-4`).
pub fn io_defs() -> Vec<NativeDef> {
    vec![
        ("print", n_print),
        ("println", n_println),
        ("eprint", n_eprint),
        ("string", n_string),
        ("int", n_int),
        ("float", n_float),
        ("bool", n_bool),
        ("len", n_len),
        ("type_of", n_type_of),
        ("assert", n_assert),
        ("assert_eq", n_assert_eq),
        ("ord", n_ord),
        ("chr", n_chr),
        ("bit_and", n_bit_and),
        ("bit_or", n_bit_or),
        ("bit_xor", n_bit_xor),
        ("shl", n_shl),
        ("shr", n_shr),
        ("abs", n_abs),
        ("min", n_min),
        ("max", n_max),
        ("is_ok", n_is_ok),
        ("is_err", n_is_err),
        ("is_failure", n_is_failure),
    ]
}

/// Math and PRNG builtins (`spid3r_reg_math`) registered only when used (`P4-4`).
pub fn math_defs() -> Vec<NativeDef> {
    vec![
        ("sqrt", n_sqrt),
        ("pow", n_pow),
        ("clamp", n_clamp),
        ("floor", n_floor),
        ("ceil", n_ceil),
        ("round", n_round),
        ("trunc", n_trunc),
        ("sign", n_sign),
        ("exp", n_exp),
        ("ln", n_ln),
        ("log10", n_log10),
        ("log2", n_log2),
        ("sin", n_sin),
        ("cos", n_cos),
        ("tan", n_tan),
        ("asin", n_asin),
        ("acos", n_acos),
        ("atan", n_atan),
        ("atan2", n_atan2),
        ("hypot", n_hypot),
        ("is_nan", n_is_nan),
        ("is_inf", n_is_inf),
        ("nan", n_nan),
        ("inf", n_inf),
        ("float_or", n_float_or),
        ("random_float", n_random_float),
        ("random_normal", n_random_normal),
        ("random_int", n_random_int),
        ("float_bits", n_float_bits),
        ("bits_float", n_bits_float),
        ("float32_bits", n_float32_bits),
        ("bits_float32", n_bits_float32),
    ]
}

/// Core language builtins always registered in slim AOT builds (`spid3r_reg_core`).
pub fn core_defs() -> Vec<NativeDef> {
    let mut defs: Vec<NativeDef> = vec![
        ("weak", n_weak),
        ("deref", n_deref),
        ("read_line", n_read_line),
        ("env_set", n_env_set),
        ("sleep_ms", n_sleep_ms),
        ("now", n_now),
        ("env", n_env),
        ("args", n_args),
        ("gui_args", n_args),
        ("yield", n_yield),
        ("task_count", n_task_count),
        ("gc_collect", n_gc_collect),
        ("gc_live_cells", n_gc_live_cells),
        ("gc_stats", n_gc_stats),
        ("iobuf", n_iobuf),
        ("arena_slice", n_arena_slice),
        ("bytes_concat", n_bytes_concat),
        ("unix_time", n_unix_time),
        ("now_ms", n_now_ms),
        ("now_us", n_now_us),
        ("now_ns", n_now_ns),
        ("elapsed_ms", n_now_ms),
        ("unix_ms", n_unix_ms),
        ("join", n_join),
        ("range", n_range),
        ("view_of", n_view_of),
        ("format", n_format),
        ("to_fixed", n_to_fixed),
        ("to_sci", n_to_sci),
        ("log_escape", n_log_escape),
        ("ansi_strip", n_ansi_strip),
    ];
    defs.extend(proc::os_native_defs());
    defs
}

pub fn json_defs() -> Vec<NativeDef> {
    vec![
        ("json_parse", n_json_parse),
        ("json_write", n_json_write),
        ("json_stringify", n_json_write),
    ]
}

pub fn fs_defs() -> Vec<NativeDef> {
    let mut defs = vec![
        (
            "read_file",
            n_read_file as fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
        ),
        ("write_file", n_write_file),
        ("write_file_atomic", n_write_file_atomic),
        ("file_exists", n_file_exists),
        ("file_delete", n_file_delete),
        ("remove_file", n_file_delete),
        ("rename", n_rename),
        ("copy_file", n_copy_file),
        ("list_dir", n_list_dir),
        ("is_dir", n_is_dir),
        ("is_file", n_is_file),
        ("file_size", n_file_size),
        ("file_mtime", n_file_mtime),
        ("fs_stat", n_fs_stat),
        ("cwd", n_cwd),
        ("chdir", n_chdir),
        ("exe_path", n_exe_path),
        ("path_join", n_path_join),
        ("basename", n_basename),
        ("dirname", n_dirname),
        ("path_ext", n_path_ext),
        ("dir_create", n_dir_create),
        ("dir_remove", n_dir_remove),
        ("read_bytes", n_read_bytes),
        ("write_bytes", n_write_bytes),
        ("spawn_process", n_spawn_process),
        ("run_payload", n_run_payload),
        ("run_payload_strict", n_run_payload_strict),
        ("exec_capture", n_exec_capture),
        ("exec_shell", n_exec_shell),
    ];
    defs.extend(file::native_defs());
    defs.extend(proc::proc_native_defs());
    defs
}

pub fn net_defs() -> Vec<NativeDef> {
    let mut defs = net::native_defs();
    defs.extend(multipart::native_defs());
    defs.extend(shutdown::native_defs());
    defs.extend(timer::native_defs());
    defs.extend(eventloop::native_defs());
    defs
}

pub fn db_defs() -> Vec<NativeDef> {
    let mut defs = db::native_defs();
    defs.extend(postgres::native_defs());
    defs.extend(mysql::native_defs());
    defs
}

pub fn media_defs() -> Vec<NativeDef> {
    media::native_defs()
}

pub fn tz_defs() -> Vec<NativeDef> {
    let mut defs = vec![
        (
            "datetime_parts",
            n_datetime_parts as fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
        ),
        ("datetime_from_parts", n_datetime_from_parts),
        ("format_datetime", n_format_datetime),
    ];
    defs.extend(tz::native_defs());
    defs
}

pub fn unicode_defs() -> Vec<NativeDef> {
    unicode::native_defs()
}

pub fn crypto_defs() -> Vec<NativeDef> {
    let mut defs = vec![
        (
            "sha256",
            n_sha256 as fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
        ),
        ("sha256_bytes", n_sha256_bytes),
        ("sha384", n_sha384),
        ("sha512", n_sha512),
        ("ed25519_keypair", n_ed25519_keypair),
        ("ed25519_sign", n_ed25519_sign),
        ("ed25519_verify", n_ed25519_verify),
        ("hmac_sha256", n_hmac_sha256),
        ("hmac_sha256_bytes", n_hmac_sha256_bytes),
        ("hmac_sha512", n_hmac_sha512),
        ("pbkdf2_sha256", n_pbkdf2_sha256),
        ("secure_compare", n_secure_compare),
        ("constant_time_eq", n_constant_time_eq),
        ("base64_encode", n_base64_encode),
        ("base64_decode", n_base64_decode),
        ("base64_url_encode", n_base64_url_encode),
        ("base64_url_decode", n_base64_url_decode),
        ("hex_encode", n_hex_encode),
        ("hex_decode", n_hex_decode),
        ("base32_encode", n_base32_encode),
        ("base32_decode", n_base32_decode),
    ];
    defs.extend(kdf::native_defs());
    defs.extend(argon2::native_defs());
    defs.extend(bcrypt::native_defs());
    defs.extend(entropy::native_defs());
    defs
}

pub fn data_defs() -> Vec<NativeDef> {
    let mut defs = vec![
        (
            "save_npy",
            n_save_npy as fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
        ),
        ("load_npy", n_load_npy),
        ("read_csv", n_read_csv),
        ("parse_csv", n_parse_csv),
        ("write_csv", n_write_csv),
        ("regex_match", n_regex_match),
        ("regex_find", n_regex_find),
        ("regex_find_all", n_regex_find_all),
        ("regex_replace", n_regex_replace),
        ("regex_split", n_regex_split),
        ("regex_captures", n_regex_captures),
    ];
    defs.extend(compress::native_defs());
    defs.extend(signal::native_defs());
    defs.extend(serialize::native_defs());
    defs
}

pub fn info_defs() -> Vec<NativeDef> {
    vec![
        ("spid3rinfo", n_spid3rinfo),
        ("config_get", n_config_get),
        ("config_set", n_config_set),
        ("config_reload", n_config_reload),
    ]
}

/// Pure string mapping from an optional native name to its slim AOT group.
/// Contains zero function pointers so linker dead-stripping drops unused groups.
pub fn stdlib_group_for_name(name: &str) -> Option<&'static str> {
    match name {
        "json_parse" | "json_write" | "json_stringify" => Some("json"),
        "read_file" | "write_file" | "write_file_atomic" | "file_exists" | "file_delete"
        | "remove_file" | "rename" | "copy_file" | "list_dir" | "is_dir" | "is_file"
        | "file_size" | "file_mtime" | "fs_stat" | "cwd" | "chdir" | "exe_path" | "path_join"
        | "basename" | "dirname" | "path_ext" | "dir_create" | "dir_remove" | "read_bytes"
        | "write_bytes" | "spawn_process" | "run_payload" | "run_payload_strict"
        | "exec_capture" | "exec_shell" | "file_open" | "file_read" | "file_read_line"
        | "file_write" | "file_pread" | "file_pwrite" | "file_seek" | "file_tell"
        | "file_flush" | "file_fsync" | "file_fdatasync" | "file_truncate" | "dir_fsync"
        | "file_lock" | "file_unlock" | "file_close" | "fs_watch" | "fs_watch_poll"
        | "fs_watch_close" | "proc_spawn" | "proc_write" | "proc_close_stdin" | "proc_read"
        | "proc_read_err" | "proc_read_line" | "proc_try_wait" | "proc_wait" | "proc_kill"
        | "proc_pid" | "proc_close" | "proc_resize" => Some("fs"),
        "tcp_listen"
        | "tcp_listen_opts"
        | "tcp_accept"
        | "tcp_accept_timeout"
        | "tls_listen"
        | "tls_accept"
        | "tls_accept_upgrade"
        | "tls_connect"
        | "tls_upgrade"
        | "tls_peer_cert"
        | "uds_listen"
        | "uds_connect"
        | "tcp_connect"
        | "tcp_read"
        | "tcp_read_bytes"
        | "tcp_read_into"
        | "tcp_write"
        | "tcp_write_from"
        | "tcp_close"
        | "tcp_shutdown"
        | "tcp_set_nodelay"
        | "tcp_local_addr"
        | "tcp_peer_addr"
        | "tcp_set_timeout"
        | "tcp_poll"
        | "poller_open"
        | "poller_add"
        | "poller_mod"
        | "poller_del"
        | "poller_wait"
        | "poller_close"
        | "tcp_read_exact"
        | "tcp_write_bytes"
        | "tcp_recv_to_file"
        | "tcp_send_file"
        | "yamring_open"
        | "yamring_submit_poll"
        | "yamring_submit_send_iobuf"
        | "yamring_submit_recv_iobuf"
        | "yamring_submit_pread_iobuf"
        | "yamring_submit_pwrite_iobuf"
        | "yamring_submit_fsync"
        | "yamring_enter"
        | "yamring_drain_cqe"
        | "yamring_close"
        | "dns_lookup"
        | "ws_connect"
        | "ws_accept"
        | "ws_send"
        | "ws_send_bytes"
        | "ws_recv"
        | "ws_close"
        | "udp_bind"
        | "udp_join_multicast"
        | "udp_leave_multicast"
        | "udp_set_multicast_ttl"
        | "udp_set_broadcast"
        | "udp_set_timeout"
        | "udp_local_addr"
        | "udp_send_to"
        | "udp_recv_from"
        | "udp_recv_bytes"
        | "udp_close"
        | "http_read_request"
        | "http_write_response"
        | "http_write_response_chunk"
        | "http_respond_json"
        | "__http_text"
        | "__http_json"
        | "__http_serve_reactor"
        | "http_fetch"
        | "__http_fetch"
        | "url_decode"
        | "url_encode"
        | "multipart_parse"
        | "__multipart_parse"
        | "multipart_build"
        | "__multipart_build"
        | "shutdown_requested"
        | "request_shutdown"
        | "reset_shutdown"
        | "signal_requested"
        | "after_ms"
        | "every_ms"
        | "timer_cancel"
        | "timer_pending"
        | "timer_check"
        | "event_loop_run"
        | "event_loop_stop"
        | "on_readable"
        | "on_writable"
        | "on_timer"
        | "event_loop_unwatch" => Some("net"),
        "db_open" | "pg_connect" | "pg_query" | "pg_exec" | "pg_close" | "mysql_connect"
        | "mysql_query" | "mysql_exec" | "mysql_close" => Some("db"),
        "png_decode" | "png_encode" | "wav_decode" | "wav_encode" | "pdf_write" | "pdf_escape" => {
            Some("media")
        }
        "datetime_parts"
        | "datetime_from_parts"
        | "format_datetime"
        | "tz_names"
        | "tz_info"
        | "tz_parts"
        | "tz_from_parts"
        | "tz_format"
        | "tz_version" => Some("tz"),
        "unicode_normalize"
        | "unicode_is_normalized"
        | "unicode_casefold"
        | "unicode_strip_marks"
        | "unicode_combining_class"
        | "unicode_version" => Some("unicode"),
        "sha256"
        | "sha256_bytes"
        | "sha384"
        | "sha512"
        | "ed25519_keypair"
        | "ed25519_sign"
        | "ed25519_verify"
        | "hmac_sha256"
        | "hmac_sha256_bytes"
        | "hmac_sha512"
        | "pbkdf2_sha256"
        | "hkdf_sha256"
        | "hkdf_sha256_bytes"
        | "secure_compare"
        | "constant_time_eq"
        | "aead_aes256_gcm_seal"
        | "aead_aes256_gcm_open"
        | "base64_encode"
        | "base64_decode"
        | "base64_url_encode"
        | "base64_url_decode"
        | "hex_encode"
        | "hex_decode"
        | "base32_encode"
        | "base32_decode"
        | "scrypt"
        | "argon2"
        | "bcrypt_hash"
        | "bcrypt_verify"
        | "random_bytes" => Some("crypto"),
        "save_npy" | "load_npy" | "read_csv" | "parse_csv" | "write_csv" | "regex_match"
        | "regex_find" | "regex_find_all" | "regex_replace" | "regex_split" | "regex_captures"
        | "crc32" | "crc32c" | "adler32" | "deflate" | "inflate" | "gzip_compress" | "gunzip"
        | "zlib_compress" | "unzlib" | "zip_create" | "zip_read" | "zip_list" | "fft" | "ifft"
        | "msgpack_encode" | "msgpack_decode" | "cbor_encode" | "cbor_decode" | "pb_encode"
        | "pb_decode" => Some("data"),
        "spid3rinfo" | "config_get" | "config_set" | "config_reload" => Some("info"),
        "print" | "println" | "eprint" | "string" | "int" | "float" | "bool" | "len"
        | "type_of" | "assert" | "assert_eq" | "ord" | "chr" | "bit_and" | "bit_or" | "bit_xor"
        | "shl" | "shr" | "abs" | "min" | "max" | "is_ok" | "is_err" | "is_failure" => Some("io"),
        "sqrt" | "pow" | "clamp" | "floor" | "ceil" | "round" | "trunc" | "sign" | "exp" | "ln"
        | "log10" | "log2" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2"
        | "hypot" | "is_nan" | "is_inf" | "nan" | "inf" | "float_or" | "random_float"
        | "random_normal" | "random_int" | "float_bits" | "bits_float" | "float32_bits"
        | "bits_float32" => Some("math"),
        _ => None,
    }
}

/// Pure string check for whether `name` is a built-in native.
/// Contains zero function pointers so `config::schema::normalize_lists`
/// does not anchor the entire stdlib into slim AOT binaries.
pub fn is_known_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "println"
            | "assert"
            | "assert_eq"
            | "weak"
            | "deref"
            | "eprint"
            | "read_line"
            | "env_set"
            | "is_ok"
            | "is_err"
            | "sleep_ms"
            | "now"
            | "env"
            | "args"
            | "gui_args"
            | "yield"
            | "task_count"
            | "len"
            | "abs"
            | "sqrt"
            | "pow"
            | "min"
            | "max"
            | "clamp"
            | "floor"
            | "ceil"
            | "round"
            | "trunc"
            | "sign"
            | "exp"
            | "ln"
            | "log10"
            | "log2"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "is_nan"
            | "is_inf"
            | "atan2"
            | "hypot"
            | "float_or"
            | "nan"
            | "inf"
            | "random_float"
            | "random_normal"
            | "chr"
            | "ord"
            | "int"
            | "float"
            | "string"
            | "bool"
            | "bit_and"
            | "bit_or"
            | "bit_xor"
            | "shl"
            | "shr"
            | "random_int"
            | "type_of"
            | "is_failure"
            | "gc_collect"
            | "gc_live_cells"
            | "gc_stats"
            | "iobuf"
            | "arena_slice"
            | "bytes_concat"
            | "unix_time"
            | "now_ms"
            | "now_us"
            | "now_ns"
            | "elapsed_ms"
            | "unix_ms"
            | "join"
            | "range"
            | "view_of"
            | "format"
            | "to_fixed"
            | "to_sci"
            | "float_bits"
            | "bits_float"
            | "float32_bits"
            | "bits_float32"
            | "log_escape"
            | "ansi_strip"
            | "os_name"
            | "os_arch"
            | "os_pid"
            | "os_hostname"
            | "os_cpu_count"
    ) || stdlib_group_for_name(name).is_some()
}

/// The builtin natives only — no plugin functions.
///
/// Separate from [`native_defs`] so the plugin registry can check a plugin's
/// function names against the builtins without recursing into itself.
fn build_builtin_defs() -> Vec<NativeDef> {
    let mut defs = core_defs();
    defs.extend(io_defs());
    defs.extend(math_defs());
    defs.extend(json_defs());
    defs.extend(fs_defs());
    defs.extend(net_defs());
    defs.extend(db_defs());
    defs.extend(media_defs());
    defs.extend(tz_defs());
    defs.extend(unicode_defs());
    defs.extend(crypto_defs());
    defs.extend(data_defs());
    defs.extend(info_defs());
    defs
}

/// Apply the active process security policy and `--sandbox` stubs to a subset of defs
/// without pulling in unrelated filesystem guard tables.
pub fn policy_checked_defs(mut defs: Vec<NativeDef>) -> Vec<NativeDef> {
    apply_policy_to_defs(&mut defs, sandbox_armed(), None);
    defs
}

/// Apply the active process security policy and `--sandbox` stubs using a group-scoped
/// basedir guard lookup function.
pub fn policy_checked_defs_with_guard(
    mut defs: Vec<NativeDef>,
    guard_lookup: fn(&str) -> Option<crate::vm::NativeImpl>,
) -> Vec<NativeDef> {
    apply_policy_to_defs(&mut defs, sandbox_armed(), Some(guard_lookup));
    defs
}

static BUILTIN_DEFS: OnceLock<Vec<NativeDef>> = OnceLock::new();

fn builtin_defs_slice() -> &'static [NativeDef] {
    BUILTIN_DEFS.get_or_init(build_builtin_defs).as_slice()
}

/// The builtin natives only — no plugin functions.
///
/// Separate from [`native_defs`] so the plugin registry can check a plugin's
/// function names against the builtins without recursing into itself.
pub fn builtin_defs() -> Vec<NativeDef> {
    builtin_defs_slice().to_vec()
}

/// Apply the per-process Phase-3 security policy (`security.basedir`,
/// `security.disable_natives`, pin refusal) and `--sandbox` stubs in one
/// shared funnel.
pub(crate) fn apply_policy_to_defs(
    defs: &mut [NativeDef],
    sandboxed: bool,
    guard_lookup: Option<fn(&str) -> Option<crate::vm::NativeImpl>>,
) {
    // Phase-3 security policy, baked once per process from the resolved
    // config: `security.basedir` wraps every path-taking native with the
    // allowlist guard, and `security.disable_natives` replaces named natives
    // with the configuration stub.
    let pol = fs_policy::policy();
    if pol.pin_failed_at_initialization {
        for (_, func) in defs.iter_mut() {
            *func = fs_policy::pin_failure_stub;
        }
    }
    if let Some(lookup) = guard_lookup {
        if fs_policy::basedir_active(&pol) {
            for (name, func) in defs.iter_mut() {
                if let Some(guarded) = lookup(name) {
                    *func = guarded;
                }
            }
        }
    }
    if !pol.disabled_natives.is_empty() {
        for (name, func) in defs.iter_mut() {
            // SEC-08: exact names and trailing-`*` prefix patterns (`http_*`).
            if fs_policy::native_disabled(&pol, name) {
                *func = fs_policy::disabled_stub_fn();
            }
        }
    }
    let deny_fs = sandboxed || pol.deny_filesystem;
    let deny_net = sandboxed || pol.deny_network;
    let deny_proc = sandboxed || pol.deny_process;
    let deny_env = sandboxed || pol.deny_environment;
    // GUI-02: host-level GUI actions (clipboard, URL handler, dialogs,
    // notifications, icon-from-disk) follow the same sandbox/deny policy as
    // the filesystem/process surface. `gui_policy_defs` additionally applies
    // `bridge::is_explicit_sandbox()` and overrides the specific stubs.
    let deny_gui = sandboxed || pol.deny_filesystem || pol.deny_process;
    if deny_fs || deny_net || deny_proc || deny_env || deny_gui {
        for (name, func) in defs.iter_mut() {
            if let Some(stub) =
                capability_stub(name, deny_fs, deny_net, deny_proc, deny_env, deny_gui)
            {
                *func = stub;
            }
        }
    }
}

fn build_native_map(sandboxed: bool) -> std::collections::HashMap<&'static str, Arc<NativeFn>> {
    let mut defs = builtin_defs();
    apply_policy_to_defs(&mut defs, sandboxed, Some(fs_policy::guarded));
    let mut map = std::collections::HashMap::with_capacity(defs.len());
    for (name, func) in defs {
        map.insert(name, Arc::new(NativeFn { name, func }));
    }
    map
}

static NORMAL_NATIVE_MAP: OnceLock<std::collections::HashMap<&'static str, Arc<NativeFn>>> =
    OnceLock::new();
static SANDBOX_NATIVE_MAP: OnceLock<std::collections::HashMap<&'static str, Arc<NativeFn>>> =
    OnceLock::new();

/// Resolve pure core builtins directly without constructing the full 344-entry
/// `NORMAL_NATIVE_MAP` when default unrestricted policy is active (`Speed Move 07`).
fn resolve_core_fast(name: &str) -> Option<Arc<NativeFn>> {
    macro_rules! fast_core {
        ($static_name:ident, $lit:literal, $func:expr) => {{
            static $static_name: OnceLock<Arc<NativeFn>> = OnceLock::new();
            Some(
                $static_name
                    .get_or_init(|| {
                        Arc::new(NativeFn {
                            name: $lit,
                            func: $func,
                        })
                    })
                    .clone(),
            )
        }};
    }
    match name {
        "print" => fast_core!(F_PRINT, "print", n_print),
        "println" => fast_core!(F_PRINTLN, "println", n_println),
        "eprint" => fast_core!(F_EPRINT, "eprint", n_eprint),
        "string" => fast_core!(F_STRING, "string", n_string),
        "int" => fast_core!(F_INT, "int", n_int),
        "float" => fast_core!(F_FLOAT, "float", n_float),
        "bool" => fast_core!(F_BOOL, "bool", n_bool),
        "len" => fast_core!(F_LEN, "len", n_len),
        "type_of" => fast_core!(F_TYPE_OF, "type_of", n_type_of),
        "abs" => fast_core!(F_ABS, "abs", n_abs),
        "min" => fast_core!(F_MIN, "min", n_min),
        "max" => fast_core!(F_MAX, "max", n_max),
        "ord" => fast_core!(F_ORD, "ord", n_ord),
        "chr" => fast_core!(F_CHR, "chr", n_chr),
        "bit_and" => fast_core!(F_BIT_AND, "bit_and", n_bit_and),
        "bit_or" => fast_core!(F_BIT_OR, "bit_or", n_bit_or),
        "bit_xor" => fast_core!(F_BIT_XOR, "bit_xor", n_bit_xor),
        "shl" => fast_core!(F_SHL, "shl", n_shl),
        "shr" => fast_core!(F_SHR, "shr", n_shr),
        "assert" => fast_core!(F_ASSERT, "assert", n_assert),
        "assert_eq" => fast_core!(F_ASSERT_EQ, "assert_eq", n_assert_eq),
        _ => None,
    }
}

/// Lazily resolve a policy-checked builtin native on first access. Plain
/// programs that call no builtins never construct or insert these entries
/// into engine global maps (P-5 startup & lightness budget).
pub(crate) fn resolve_builtin_native(name: &str) -> Option<Arc<NativeFn>> {
    if !sandbox_armed() {
        let pol = fs_policy::policy();
        if !pol.pin_failed_at_initialization && pol.disabled_natives.is_empty() {
            if let Some(entry) = resolve_core_fast(name) {
                return Some(entry);
            }
        }
    }
    let table = if sandbox_armed() {
        SANDBOX_NATIVE_MAP.get_or_init(|| build_native_map(true))
    } else {
        NORMAL_NATIVE_MAP.get_or_init(|| build_native_map(false))
    };
    let entry = table.get(name)?.clone();
    // SEC-04: once `config_reload` has tightened the live policy, re-apply it
    // on every subsequent name lookup. Already-captured native references
    // (`let f = read_file`) keep the authority they had when resolved; the
    // reload only gates names looked up after it.
    if fs_policy::policy_reloaded() {
        if let Some(func) = live_policy_override(name) {
            return Some(Arc::new(NativeFn {
                name: entry.name,
                func,
            }));
        }
    }
    Some(entry)
}

/// Live-policy view of a builtin native after a `config_reload` (SEC-04).
/// Returns `None` when the live policy leaves the name untouched.
fn live_policy_override(name: &str) -> Option<crate::vm::NativeImpl> {
    let pol = fs_policy::policy();
    if fs_policy::native_disabled(&pol, name) {
        return Some(fs_policy::disabled_stub_fn());
    }
    let deny_fs = sandbox_armed() || pol.deny_filesystem;
    let deny_net = sandbox_armed() || pol.deny_network;
    let deny_proc = sandbox_armed() || pol.deny_process;
    let deny_env = sandbox_armed() || pol.deny_environment;
    let deny_gui = sandbox_armed() || pol.deny_filesystem || pol.deny_process;
    if deny_fs || deny_net || deny_proc || deny_env || deny_gui {
        if let Some(stub) = capability_stub(name, deny_fs, deny_net, deny_proc, deny_env, deny_gui)
        {
            return Some(stub);
        }
    }
    if fs_policy::basedir_active(&pol) {
        if let Some(guarded) = fs_policy::guarded(name) {
            return Some(guarded);
        }
    }
    None
}

/// Whether the lazy builtin-native lookup map has been initialized yet.
pub fn builtin_table_initialized() -> bool {
    NORMAL_NATIVE_MAP.get().is_some() || SANDBOX_NATIVE_MAP.get().is_some()
}

/// Every builtin native a script can call, with the active security policy applied.
pub fn native_defs() -> Vec<NativeDef> {
    let mut defs = builtin_defs();
    apply_policy_to_defs(&mut defs, sandbox_armed(), Some(fs_policy::guarded));
    defs
}

/// Builtin natives resolve lazily on demand via [`resolve_builtin_native`] so
/// plain runs do not eagerly allocate environment slots.
pub fn install(_globals: &Env, _sched: Arc<Scheduler>) {}

fn one(name: &str, args: &[Value]) -> Result<Value, String> {
    if args.len() == 1 {
        Ok(args[0].clone())
    } else {
        Err(format!("{} expects 1 argument, got {}", name, args.len()))
    }
}

fn want_num(v: &Value, who: &str) -> Result<f64, String> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Float(f) => Ok(*f),
        other => Err(format!(
            "{} expects a number, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn want_str(v: &Value, who: &str) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        other => Err(format!(
            "{} expects a string, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn want_int(v: &Value, who: &str) -> Result<i64, String> {
    match v {
        Value::Int(i) => Ok(*i),
        other => Err(format!(
            "{} expects an int, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn join_display(args: &[Value]) -> String {
    args.iter()
        .map(crate::value::display_value)
        .collect::<Vec<_>>()
        .join(" ")
}

// --------------------------------------------------------------- console

thread_local! {
    static CAPTURE_OUTPUT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static CAPTURE_STDERR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Begin capturing stdout/stderr into an in-memory buffer (used by WASM and embedded callers).
/// Pre-allocates 4 KiB to avoid repeated doubling reallocations on print-heavy scripts (Track 6 WASM-4).
pub fn start_capture() {
    CAPTURE_OUTPUT.with(|c| {
        *c.borrow_mut() = Some(String::with_capacity(4096));
    });
    CAPTURE_STDERR.with(|c| {
        *c.borrow_mut() = None;
    });
}

/// Take the captured output string and reset the buffer.
pub fn take_capture() -> String {
    CAPTURE_STDERR.with(|c| {
        *c.borrow_mut() = None;
    });
    CAPTURE_OUTPUT.with(|c| c.borrow_mut().take().unwrap_or_default())
}

/// Begin capturing stdout and stderr into separate in-memory buffers (used by WASM `spid3r_eval_json`).
pub fn start_capture_split() {
    CAPTURE_OUTPUT.with(|c| {
        *c.borrow_mut() = Some(String::with_capacity(4096));
    });
    CAPTURE_STDERR.with(|c| {
        *c.borrow_mut() = Some(String::new());
    });
}

/// Take the separately captured `(stdout, stderr)` strings and reset both buffers.
pub fn take_capture_split() -> (String, String) {
    let out = CAPTURE_OUTPUT.with(|c| c.borrow_mut().take().unwrap_or_default());
    let err = CAPTURE_STDERR.with(|c| c.borrow_mut().take().unwrap_or_default());
    (out, err)
}

/// Format `args` space-separated directly into `buf` without intermediate
/// `Vec<String>` allocations (Track 6 WASM-4).
fn write_display_args(buf: &mut String, args: &[Value], newline: bool) {
    use std::fmt::Write;
    for (i, v) in args.iter().enumerate() {
        if i > 0 {
            buf.push(' ');
        }
        match v {
            Value::Str(s) => buf.push_str(s),
            Value::Int(n) => {
                let _ = write!(buf, "{}", n);
            }
            Value::Bool(b) => buf.push_str(if *b { "true" } else { "false" }),
            Value::Null => buf.push_str("null"),
            other => buf.push_str(&crate::value::display_value(other)),
        }
    }
    if newline {
        buf.push('\n');
    }
}

fn emit_args(args: &[Value], newline: bool) {
    let captured = CAPTURE_OUTPUT.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            write_display_args(buf, args, newline);
            true
        } else {
            false
        }
    });
    if !captured {
        let mut s = String::new();
        write_display_args(&mut s, args, newline);
        print!("{}", s);
    }
}

/// Same capture semantics as [`emit_output`], but the uncaptured destination is
/// standard error: `eprint` is documented as "print to standard error", and an
/// embedding host reads the captured buffer for both streams anyway.
fn emit_err(s: &str) {
    let captured_err = CAPTURE_STDERR.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.push_str(s);
            true
        } else {
            false
        }
    });
    if captured_err {
        return;
    }
    let captured = CAPTURE_OUTPUT.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.push_str(s);
            true
        } else {
            false
        }
    });
    if !captured {
        eprint!("{}", s);
    }
}

fn n_print(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    emit_args(&args, false);
    Ok(Value::Null)
}

fn n_println(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    emit_args(&args, true);
    Ok(Value::Null)
}

/// `weak(x)` — a weak reference to a container/instance. Weak references do
/// not keep their target alive, so they are the tool for back-edges that would
/// otherwise form an uncollectable reference cycle (e.g. `node.prev`).
fn n_weak(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("weak expects 1 argument, got {}", args.len()));
    }
    crate::value::make_weak(&args[0])
}

/// `deref(w)` — the value a weak reference points at, or `null` when the
/// target has been freed. Errors on a non-weak argument.
fn n_deref(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("deref expects 1 argument, got {}", args.len()));
    }
    match crate::value::weak_upgrade(&args[0])? {
        Some(v) => Ok(v),
        None => Ok(Value::Null),
    }
}

/// `assert(cond, message?)` — throw when `cond` is falsy. The backbone of
/// project tests (`spid3r test` runs every `tests/*.matrix` and requires
/// exit 0).
///
/// With `modules.assert_active = false` the check is skipped and the call
/// becomes a no-op returning `true` (the zend.assertions analog): shipped
/// code keeps its `assert` calls without paying for them at run time.
fn n_assert(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    match args.len() {
        1 | 2 => {}
        n => return Err(format!("assert expects 1 or 2 arguments, got {}", n)),
    }
    if !fs_policy::assert_active() {
        return Ok(Value::Bool(true));
    }
    if truthy(&args[0]) {
        return Ok(Value::Null);
    }
    match args.get(1) {
        Some(msg) => Err(format!("assertion failed: {}", display_value(msg))),
        None => Err("assertion failed".to_string()),
    }
}

/// `assert_eq(actual, expected, message?)` — throw when the values differ.
/// The message shows both sides, so a failing test explains itself.
/// Honors `modules.assert_active` like [`n_assert`].
fn n_assert_eq(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    match args.len() {
        2 | 3 => {}
        n => return Err(format!("assert_eq expects 2 or 3 arguments, got {}", n)),
    }
    if !fs_policy::assert_active() {
        return Ok(Value::Bool(true));
    }
    if values_equal(&args[0], &args[1]) {
        return Ok(Value::Null);
    }
    let mut msg = format!(
        "assertion failed: {} != {}",
        display_value(&args[0]),
        display_value(&args[1])
    );
    if let Some(extra) = args.get(2) {
        msg.push_str(&format!(" — {}", display_value(extra)));
    }
    Err(msg)
}

fn n_eprint(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    emit_err(&join_display(&args));
    Ok(Value::Null)
}

fn n_read_line(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("read_line", &args, 0)?;
    use std::io::BufRead;
    let stdin = std::io::stdin();
    let mut line = String::new();
    match stdin.lock().read_line(&mut line) {
        Ok(0) => Ok(Value::Null),
        Ok(_) => {
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            Ok(Value::Str(line.into()))
        }
        Err(e) => Err(format!("read_line failed: {}", e)),
    }
}

// ------------------------------------------------------------------ files

/// Resolve a synthetic `<stdlib>/<name>.matrix` marker path to the embedded
/// stdlib source table. Rejects empty names, subpaths, and `..` segments so
/// traversal or crafted paths can never match.
fn embedded_stdlib_source(path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix(crate::modules::EMBEDDED_PREFIX)?;
    if rest.is_empty() || rest.contains('/') || rest.contains('\\') || rest.contains("..") {
        return None;
    }
    crate::stdlib_embed::source(rest)
}

fn n_read_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("read_file", &args)?, "read_file")?;
    if path.starts_with(crate::modules::EMBEDDED_PREFIX) {
        return match embedded_stdlib_source(&path) {
            Some(src) => collections::construct("ok", vec![Value::Str(src.into())]),
            None => collections::construct(
                "err",
                vec![Value::Str(
                    format!("read_file '{}': embedded stdlib module not found", path).into(),
                )],
            ),
        };
    }
    if let Err(msg) = file::check_reserved_windows_device(&path, "read_file") {
        return collections::construct("err", vec![Value::Str(msg.into())]);
    }
    // Documented contract (docs/STANDARD_LIBRARY.md): file operations return
    // a `result` (`ok(text)` / `err(msg)`) instead of throwing, so callers
    // can branch on `is_ok`/`is_err` without a `try` block.
    match read_file_string_capped(&path, "read_file") {
        Ok(s) => collections::construct("ok", vec![Value::Str(s.into())]),
        Err(e) => collections::construct("err", vec![Value::Str(e.into())]),
    }
}

/// Optional write options for `write_file` / `write_file_atomic` (`LB-54` / `P4-LANG`):
/// `{ "eol": "crlf" | "lf" | "native", "executable": true | false, "append": true | false }`.
struct WriteFileOpts {
    eol: Option<String>,
    executable: bool,
    append: bool,
}

fn parse_write_file_opts(opt: Option<&Value>, who: &str) -> Result<WriteFileOpts, String> {
    let mut out = WriteFileOpts {
        eol: None,
        executable: false,
        append: false,
    };
    let Some(v) = opt else {
        return Ok(out);
    };
    match v {
        Value::Null => Ok(out),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            for (k, val) in guard.iter_entries() {
                match k.display().as_str() {
                    "eol" => match val {
                        Value::Null => {}
                        Value::Str(s) => {
                            let mode = s.to_ascii_lowercase();
                            if !matches!(mode.as_str(), "crlf" | "lf" | "native") {
                                return Err(format!(
                                    "{}: opts['eol'] must be 'crlf', 'lf', or 'native', got '{}'",
                                    who, s
                                ));
                            }
                            out.eol = Some(mode);
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['eol'] must be a string, found {}",
                                who,
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    "executable" => match val {
                        Value::Bool(b) => out.executable = *b,
                        other => {
                            return Err(format!(
                                "{}: opts['executable'] must be a bool, found {}",
                                who,
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    "append" => match val {
                        Value::Bool(b) => out.append = *b,
                        other => {
                            return Err(format!(
                                "{}: opts['append'] must be a bool, found {}",
                                who,
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    other => {
                        return Err(format!("{}: unknown write option '{}'", who, other));
                    }
                }
            }
            Ok(out)
        }
        other => Err(format!(
            "{} expects an options map as 3rd argument, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn normalize_eol(text: String, eol: Option<&str>) -> String {
    let Some(mode) = eol else {
        return text;
    };
    let target = match mode {
        "crlf" => "\r\n",
        "lf" => "\n",
        "native" => {
            if cfg!(windows) {
                "\r\n"
            } else {
                "\n"
            }
        }
        _ => return text,
    };
    let lf = text.replace("\r\n", "\n");
    if target == "\n" {
        lf
    } else {
        lf.replace('\n', "\r\n")
    }
}

fn apply_executable_bit(path: &str, executable: bool) -> std::io::Result<()> {
    if !executable {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        let mut perms = meta.permissions();
        let mode = perms.mode();
        perms.set_mode(mode | 0o111);
        std::fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn n_write_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(2..=3).contains(&args.len()) {
        return Err(format!(
            "write_file expects 2 or 3 arguments, got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "write_file")?;
    let contents = want_str(&args[1], "write_file")?;
    let opts = parse_write_file_opts(args.get(2), "write_file")?;
    if let Err(msg) = file::check_reserved_windows_device(&path, "write_file") {
        return collections::construct("err", vec![Value::Str(msg.into())]);
    }
    let payload = normalize_eol(contents, opts.eol.as_deref());
    // Documented contract: returns `ok(null)` / `err(msg)` rather than
    // throwing or returning a bare null.
    let write_res = if opts.append {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(payload.as_bytes()))
    } else {
        std::fs::write(&path, payload)
    };
    match write_res.and_then(|()| apply_executable_bit(&path, opts.executable)) {
        Ok(()) => collections::construct("ok", vec![Value::Null]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(format!("write_file '{}': {}", path, e).into())],
        ),
    }
}

fn n_file_exists(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("file_exists", &args)?, "file_exists")?;
    if path.starts_with(crate::modules::EMBEDDED_PREFIX) {
        return Ok(Value::Bool(embedded_stdlib_source(&path).is_some()));
    }
    // Docs promise "true if the path exists": directories count too, not
    // only regular files.
    Ok(Value::Bool(std::path::Path::new(&path).exists()))
}

/// `rename(from, to)` — atomically move/rename a file or directory, replacing
/// an existing target. POSIX `rename(2)` and Windows
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` both give replace-on-rename, so
/// the durable "write to temp, then swap" pattern is one call. A missing
/// source is an `err`, never a throw.
fn n_rename(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("rename expects 2 arguments, got {}", args.len()));
    }
    let from = want_str(&args[0], "rename")?;
    let to = want_str(&args[1], "rename")?;
    if let Err(msg) = file::check_reserved_windows_device(&from, "rename")
        .and_then(|()| file::check_reserved_windows_device(&to, "rename"))
    {
        return collections::construct("err", vec![Value::Str(msg.into())]);
    }
    match std::fs::rename(&from, &to) {
        Ok(()) => collections::construct("ok", vec![Value::Null]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(
                format!("rename '{}' -> '{}': {}", from, to, e).into(),
            )],
        ),
    }
}

/// `copy_file(from, to)` — copy a file, replacing an existing target. Same
/// `result` contract as the rest of the filesystem family.
fn n_copy_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("copy_file expects 2 arguments, got {}", args.len()));
    }
    let from = want_str(&args[0], "copy_file")?;
    let to = want_str(&args[1], "copy_file")?;
    if let Err(msg) = file::check_reserved_windows_device(&from, "copy_file")
        .and_then(|()| file::check_reserved_windows_device(&to, "copy_file"))
    {
        return collections::construct("err", vec![Value::Str(msg.into())]);
    }
    match std::fs::copy(&from, &to) {
        Ok(_) => collections::construct("ok", vec![Value::Null]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(
                format!("copy_file '{}' -> '{}': {}", from, to, e).into(),
            )],
        ),
    }
}

/// `write_file_atomic(path, text)` — durable save: write to a temp file in
/// the same directory, then `rename` it over `path`. A crash or power loss
/// mid-write leaves the ORIGINAL content intact instead of a truncated or
/// empty file (plain `write_file` truncates in place).
fn n_write_file_atomic(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(2..=3).contains(&args.len()) {
        return Err(format!(
            "write_file_atomic expects 2 or 3 arguments, got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "write_file_atomic")?;
    let contents = want_str(&args[1], "write_file_atomic")?;
    let opts = parse_write_file_opts(args.get(2), "write_file_atomic")?;
    if let Err(msg) = file::check_reserved_windows_device(&path, "write_file_atomic") {
        return collections::construct("err", vec![Value::Str(msg.into())]);
    }
    if opts.append {
        return Err("write_file_atomic: 'append' is only supported on write_file".to_string());
    }
    let payload = normalize_eol(contents, opts.eol.as_deref());
    let tmp = format!("{}.tmp", path);
    let fail = |what: String, e: std::io::Error| {
        collections::construct(
            "err",
            vec![Value::Str(format!("{} '{}': {}", what, path, e).into())],
        )
    };
    if let Err(e) = std::fs::write(&tmp, payload.as_bytes())
        .and_then(|()| apply_executable_bit(&tmp, opts.executable))
    {
        return fail("write_file_atomic (temp write)".into(), e);
    }
    match std::fs::rename(&tmp, &path) {
        Ok(()) => collections::construct("ok", vec![Value::Null]),
        Err(e) => {
            // Best-effort cleanup of the temp file; the original error wins.
            let _ = std::fs::remove_file(&tmp);
            fail("write_file_atomic (swap)".into(), e)
        }
    }
}

// ------------------------------------------------------- directory & stat

/// `list_dir(path)` — names of a directory's entries as an `ok(list)`:
/// sorted lexicographically (deterministic across platforms and runs),
/// excluding `.` and `..`. A missing path, or one that is not a directory,
/// is an `err(msg)` — the filesystem family never throws.
fn n_list_dir(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("list_dir", &args)?, "list_dir")?;
    let entries = match std::fs::read_dir(&path) {
        Ok(it) => it,
        Err(e) => {
            return collections::construct(
                "err",
                vec![Value::Str(format!("list_dir '{}': {}", path, e).into())],
            )
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
            Err(e) => {
                return collections::construct(
                    "err",
                    vec![Value::Str(format!("list_dir '{}': {}", path, e).into())],
                )
            }
        }
    }
    names.sort();
    let items: Vec<Value> = names.into_iter().map(|n| Value::Str(n.into())).collect();
    collections::construct(
        "ok",
        vec![Value::List(crate::value::new_ref(
            crate::value::collections::seq::VecData::from_items(items),
        ))],
    )
}

/// `is_dir(path)` — `true` when the path exists and is a directory
/// (symlinks are followed). Every other outcome — missing path, a regular
/// file, a permission error — is `false`, never a throw: the same contract
/// as `file_exists`.
fn n_is_dir(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("is_dir", &args)?, "is_dir")?;
    Ok(Value::Bool(std::path::Path::new(&path).is_dir()))
}

/// `is_file(path)` — `true` when the path exists and is a regular file
/// (symlinks are followed). Same false-not-throw contract as `is_dir`.
fn n_is_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("is_file", &args)?, "is_file")?;
    Ok(Value::Bool(std::path::Path::new(&path).is_file()))
}

/// `file_size(path)` — size in bytes as `ok(int)`; `err(msg)` when the path
/// is missing or is a directory.
fn n_file_size(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("file_size", &args)?, "file_size")?;
    match std::fs::metadata(&path) {
        Ok(md) => {
            if md.is_dir() {
                return collections::construct(
                    "err",
                    vec![Value::Str(
                        format!("file_size '{}': is a directory", path).into(),
                    )],
                );
            }
            let size = md.len();
            // u64 -> i64: a >8 EiB file cannot exist on any supported
            // filesystem; fail closed instead of wrapping if one ever does.
            match i64::try_from(size) {
                Ok(n) => collections::construct("ok", vec![Value::Int(n)]),
                Err(_) => collections::construct(
                    "err",
                    vec![Value::Str(
                        format!("file_size '{}': size {} exceeds i64", path, size).into(),
                    )],
                ),
            }
        }
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(format!("file_size '{}': {}", path, e).into())],
        ),
    }
}

/// `file_mtime(path)` — last modification time as `ok(float)` Unix seconds
/// (fractional where the platform provides sub-second precision);
/// `err(msg)` on a missing path. Pairs with `unix_time()`.
fn n_file_mtime(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("file_mtime", &args)?, "file_mtime")?;
    match std::fs::metadata(&path).map(|md| md.modified()) {
        Ok(Ok(t)) => {
            let secs = t
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                // A pre-epoch timestamp (clock set before 1970) reads as a
                // negative number of seconds instead of an error.
                .unwrap_or_else(|e| -(e.duration().as_secs_f64()));
            collections::construct("ok", vec![Value::Float(secs)])
        }
        Ok(Err(e)) => collections::construct(
            "err",
            vec![Value::Str(format!("file_mtime '{}': {}", path, e).into())],
        ),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(format!("file_mtime '{}': {}", path, e).into())],
        ),
    }
}

/// `fs_stat(path)` — return `ok(map(...))` with filesystem metadata
/// (`size`, `mtime`, `is_file`, `is_dir`, `is_symlink`, `readonly`, `mode`,
/// `canonical_path`) or `err(msg)` when `path` does not exist. Uses
/// `symlink_metadata` so symlinks are detected accurately without dereferencing
/// broken targets.
fn n_fs_stat(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("fs_stat", &args)?, "fs_stat")?;
    let lmd = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => {
            return collections::construct(
                "err",
                vec![Value::Str(format!("fs_stat '{}': {}", path, e).into())],
            );
        }
    };
    let is_symlink = lmd.file_type().is_symlink();
    // Target metadata when following symlinks (falls back to link metadata on broken links).
    let md = if is_symlink {
        std::fs::metadata(&path).unwrap_or(lmd)
    } else {
        lmd
    };
    let size = i64::try_from(md.len()).unwrap_or(i64::MAX);
    let mtime = md
        .modified()
        .ok()
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or_else(|e| -(e.duration().as_secs_f64()))
        })
        .unwrap_or(0.0);
    let readonly = md.permissions().readonly();
    #[cfg(unix)]
    let mode: i64 = {
        use std::os::unix::fs::PermissionsExt;
        (md.permissions().mode() & 0o7777) as i64
    };
    #[cfg(not(unix))]
    let mode: i64 = if readonly { 0o444 } else { 0o666 };
    let canonical = std::fs::canonicalize(&path)
        .ok()
        .map(|p| Value::Str(p.to_string_lossy().into_owned().into()))
        .unwrap_or(Value::Null);
    let entries = vec![
        (MapKey::Str("size".into()), Value::Int(size)),
        (MapKey::Str("mtime".into()), Value::Float(mtime)),
        (MapKey::Str("is_file".into()), Value::Bool(md.is_file())),
        (MapKey::Str("is_dir".into()), Value::Bool(md.is_dir())),
        (MapKey::Str("is_symlink".into()), Value::Bool(is_symlink)),
        (MapKey::Str("readonly".into()), Value::Bool(readonly)),
        (MapKey::Str("mode".into()), Value::Int(mode)),
        (MapKey::Str("canonical_path".into()), canonical),
    ];
    collections::construct(
        "ok",
        vec![Value::Map(crate::value::collections::seq::make_map_ref(
            entries,
        ))],
    )
}

// ------------------------------------------------------ process context

/// `cwd()` — the process working directory as `ok(string)` / `err(msg)`.
///
/// Process-global: it is shared with spawned tasks and any other engine in
/// the same process (same rationale as `args()`). Script-facing file
/// natives resolve relative paths against it.
fn n_cwd(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("cwd expects 0 arguments, got {}", args.len()));
    }
    match std::env::current_dir() {
        Ok(d) => collections::construct(
            "ok",
            vec![Value::Str(d.to_string_lossy().into_owned().into())],
        ),
        Err(e) => collections::construct("err", vec![Value::Str(format!("cwd: {}", e).into())]),
    }
}

/// `exe_path()` — absolute path of the running program, as `ok(string)` /
/// `err(msg)`.
///
/// A launcher needs this because relative paths resolve against the *working
/// directory*, which is not the program's own folder when it is started from a
/// shortcut, a scheduled task, a service, or `Start-Process`. Combine it with
/// `dirname()` to find the files shipped beside the executable.
fn n_exe_path(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("exe_path expects 0 arguments, got {}", args.len()));
    }
    match std::env::current_exe() {
        Ok(p) => collections::construct(
            "ok",
            vec![Value::Str(p.to_string_lossy().into_owned().into())],
        ),
        Err(e) => {
            collections::construct("err", vec![Value::Str(format!("exe_path: {}", e).into())])
        }
    }
}

/// `chdir(path)` — change the process working directory. `ok(null)` on
/// success, `err(msg)` when the path is missing or is not a directory.
///
/// Process-global and NOT synchronized with concurrently running tasks:
/// library embedders running several engines in one process should treat
/// `chdir` as a startup-time call (the same discipline as `set_script_args`).
fn n_chdir(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("chdir", &args)?, "chdir")?;
    match std::env::set_current_dir(&path) {
        Ok(()) => collections::construct("ok", vec![Value::Null]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(format!("chdir '{}': {}", path, e).into())],
        ),
    }
}

/// `env_set(name, value)` — set a process environment variable, visible to
/// `env()` and to processes spawned afterwards. `ok(null)` on success.
///
/// Process-global (like `chdir`); host-embedders that must not touch the
/// host environment should deny the Environment capability, which stubs
/// this native along with `env` and `spawn_process`.
fn n_env_set(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("env_set expects 2 arguments, got {}", args.len()));
    }
    let name = want_str(&args[0], "env_set")?;
    let value = want_str(&args[1], "env_set")?;
    // A name containing '=' or a NUL cannot be represented in the
    // environment block; refuse it cleanly instead of corrupting the block.
    if name.is_empty() || name.contains('=') || name.contains('\0') || value.contains('\0') {
        return collections::construct(
            "err",
            vec![Value::Str(
                "env_set: name must be non-empty without '=' or NUL; value without NUL".into(),
            )],
        );
    }
    std::env::set_var(&name, &value);
    collections::construct("ok", vec![Value::Null])
}

// ------------------------------------------------------------ path lexing

/// Both `/` and `\` are treated as component separators by the lexical path
/// helpers, on every platform: scripts written on one OS keep behaving the
/// same on the others (Windows accepts `/` in its file APIs, so a
/// `/`-normalized path stays directly usable).
fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Split a path into components: the leading root (`/`, `\`, `C:`, `\\`...)
/// plus one entry per separator-delimited piece, with separators and empty
/// pieces dropped. `["a//b"]` and `["a", "b"]` therefore agree.
fn split_components(path: &str) -> (Option<String>, Vec<String>) {
    let chars: Vec<char> = path.chars().collect();
    if chars.is_empty() {
        return (None, Vec::new());
    }
    let mut idx = 0usize;
    let mut root: Option<String> = None;
    // UNC (`\\server\share`): keep the whole prefix as the root. The two
    // leading separators must be followed by a real component somewhere —
    // an all-separator path (`///`) is a plain root, not a UNC prefix.
    if chars.len() >= 2
        && is_sep(chars[0])
        && is_sep(chars[1])
        && chars[2..].iter().any(|&c| !is_sep(c))
    {
        let mut j = 2;
        let mut pieces = 0;
        while j < chars.len() {
            if is_sep(chars[j]) {
                pieces += 1;
                if pieces == 2 {
                    break;
                }
            }
            j += 1;
        }
        root = Some(chars[..j].iter().collect());
        idx = j;
    } else if is_sep(chars[0]) {
        root = Some(chars[0].to_string());
        idx = 1;
    } else if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic() {
        // Windows drive (`C:` optionally followed by a separator).
        if chars.len() >= 3 && is_sep(chars[2]) {
            root = Some(chars[..3].iter().collect());
            idx = 3;
        } else {
            root = Some(chars[..2].iter().collect());
            idx = 2;
        }
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    for &c in &chars[idx..] {
        if is_sep(c) {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    (root, parts)
}

/// `path_join(a, b, ...)` — join path components with `/`. An absolute
/// later component resets the join (`path_join("a", "/b")` = `"/b"`), empty
/// components are skipped, and a trailing separator is preserved only when
/// the last non-empty component had one (`path_join("a/", "b")` = `"a/b"`).
fn n_path_join(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() {
        return Err("path_join expects at least 1 argument, got 0".to_string());
    }
    let mut parts: Vec<String> = Vec::with_capacity(args.len());
    for a in &args {
        parts.push(want_str(a, "path_join")?.to_string());
    }
    let trailing_sep = parts
        .iter()
        .rev()
        .find(|p| !p.is_empty())
        .map(|p| p.chars().last().map(is_sep).unwrap_or(false))
        .unwrap_or(false);
    let mut out = String::new();
    let mut had_any = false;
    for p in &parts {
        if p.is_empty() {
            continue;
        }
        let (root, comps) = split_components(p);
        if let Some(r) = root {
            // An absolute component discards everything before it.
            out.clear();
            out.push_str(&r.replace('\\', "/"));
            had_any = true;
        }
        for c in comps {
            if had_any && !out.ends_with('/') {
                out.push('/');
            }
            out.push_str(&c);
            had_any = true;
        }
    }
    if trailing_sep && !out.is_empty() && !out.ends_with('/') {
        out.push('/');
    }
    Ok(Value::Str(out.into()))
}

/// `basename(path)` — the final component (`"/a/b/c"` -> `"c"`, `"a/b/"`
/// -> `"b"`); `"."` for a path that is only separators or empty.
fn n_basename(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("basename", &args)?, "basename")?;
    let trimmed: &str = path.trim_end_matches(is_sep);
    if trimmed.is_empty() {
        // Only separators (or empty): the root itself on POSIX (`/`), `.`
        // for the empty path — `basename("")` is `.` by the same
        // convention `dirname("x")` uses.
        let root = split_components(&path).0;
        return Ok(Value::Str(match root {
            Some(r) => r.replace('\\', "/").into(),
            None => ".".into(),
        }));
    }
    match trimmed.rfind(is_sep) {
        Some(i) => Ok(Value::Str(trimmed[i + 1..].into())),
        None => Ok(Value::Str(trimmed.into())),
    }
}

/// `dirname(path)` — everything before the final component
/// (`"/a/b/c"` -> `"/a/b"`, `"c"` -> `"."`, `"/c"` -> `"/"`, `"a/b/"` ->
/// `"a"`); separators collapse to `/`.
fn n_dirname(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("dirname", &args)?, "dirname")?;
    let trimmed: &str = path.trim_end_matches(is_sep);
    if trimmed.is_empty() {
        // Only separators (or empty): the parent of a root is the root
        // itself (POSIX `dirname /` = `/`); an empty path has no parent.
        let root = split_components(&path).0;
        return Ok(Value::Str(match root {
            Some(r) => r.replace('\\', "/").into(),
            None => ".".into(),
        }));
    }
    let (root, comps) = split_components(trimmed);
    let root_str = root.as_deref().map(|r| r.replace('\\', "/"));
    if comps.is_empty() {
        // Only a root (`/`, `C:`) or an empty path.
        return Ok(Value::Str(match root_str {
            Some(r) => r.into(),
            None => ".".into(),
        }));
    }
    if comps.len() == 1 && root_str.is_none() {
        return Ok(Value::Str(".".into()));
    }
    let parent = comps[..comps.len() - 1].join("/");
    let out = match root_str {
        // A root that already ends in a separator (`/`, `C:/`) must not
        // grow a second one before the parent path.
        Some(r) if r.ends_with('/') => format!("{}{}", r, parent),
        // A single component under a root (`/c`, `//srv/share/f`): the
        // parent is the root itself, without a dangling separator.
        Some(r) if parent.is_empty() => r,
        Some(r) => format!("{}/{}", r, parent),
        None => parent,
    };
    Ok(Value::Str(out.into()))
}

/// `path_ext(path)` — the extension after the final dot of the last
/// component, without the dot (`"a.tar.gz"` -> `"gz"`); empty when there is
/// none, and a leading dot does not count (`".gitignore"` -> `""`).
fn n_path_ext(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("path_ext", &args)?, "path_ext")?;
    // Operate on the basename only: dots in directories are not extensions.
    let base: String = {
        let trimmed = path.trim_end_matches(is_sep);
        match trimmed.rfind(is_sep) {
            Some(i) => trimmed[i + 1..].to_string(),
            None => trimmed.to_string(),
        }
    };
    // A leading dot is part of the name, not an extension marker.
    match base.rfind('.') {
        Some(i) if i > 0 => Ok(Value::Str(base[i + 1..].into())),
        _ => Ok(Value::Str("".into())),
    }
}

// ------------------------------------------------------------------- time

fn n_sleep_ms(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let ms = match one("sleep_ms", &args)? {
        Value::Int(i) => i,
        other => {
            return Err(format!(
                "sleep_ms expects an int, found {}",
                crate::value::type_name(&other)
            ))
        }
    };
    crate::sched::sleep_ms(ms)?;
    Ok(Value::Null)
}

fn n_now(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("now", &args, 0)?;
    // Docs promise a MONOTONIC timestamp; wall-clock time can jump backwards
    // under NTP or a manual clock change. Report milliseconds since the
    // process's first monotonic call instead. This reads the SAME process-wide
    // origin as `now_ms()`/`elapsed_ms()` (`sched::now_ms`), so the builtins
    // are directly comparable — each used to initialise its own start instant,
    // which made `now()` disagree with `now_ms()` at the same moment.
    // `now()` is NOT a clock: use `unix_time()`/`unix_ms()` for the date.
    Ok(Value::Int(crate::sched::now_ms()))
}

// -------------------------------------------------------------------- env

fn n_env(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let name = want_str(&one("env", &args)?, "env")?;
    match std::env::var(&name) {
        Ok(v) => Ok(Value::some(Value::Str(v.into()))),
        Err(_) => Ok(Value::Option(None)),
    }
}

/// Script argument vector for `args()`: the CLI installs everything after
/// the script path, so a program sees its own arguments, not the
/// interpreter's argv. Every subcommand installs a default (empty) vector at
/// dispatch time; `run` replaces it with the real script arguments. Library/
/// REPL use without a CLI keeps the empty default.
static SCRIPT_ARGS: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());
static SCRIPT_ARGS_LAZY_ENV: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

thread_local! {
    /// Per-thread `args()` override for embedded `Engine::run()` threads so
    /// concurrent CLI/GUI/embed executions never race on process-global `SCRIPT_ARGS`.
    static THREAD_SCRIPT_ARGS: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn set_script_args(args: Vec<String>) {
    SCRIPT_ARGS_LAZY_ENV.store(false, std::sync::atomic::Ordering::Release);
    *SCRIPT_ARGS.write().unwrap() = args;
}

pub fn set_thread_script_args(args: Option<Vec<String>>) {
    THREAD_SCRIPT_ARGS.with(|cell| {
        *cell.borrow_mut() = args;
    });
}

pub fn enable_lazy_env_script_args() {
    SCRIPT_ARGS_LAZY_ENV.store(true, std::sync::atomic::Ordering::Release);
}

fn n_args(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("args", &args, 0)?;
    if let Some(items) = THREAD_SCRIPT_ARGS.with(|cell| {
        cell.borrow().as_ref().map(|v| {
            v.iter()
                .map(|s| Value::Str(s.clone().into()))
                .collect::<Vec<Value>>()
        })
    }) {
        return Ok(collections::make_list(items));
    }
    if SCRIPT_ARGS_LAZY_ENV.swap(false, std::sync::atomic::Ordering::AcqRel) {
        *SCRIPT_ARGS.write().unwrap() = std::env::args().skip(1).collect();
    }
    let items: Vec<Value> = SCRIPT_ARGS
        .read()
        .unwrap()
        .iter()
        .map(|s| Value::Str(s.clone().into()))
        .collect();
    Ok(collections::make_list(items))
}

// ---------------------------------------------------------------- process

/// Extract a list/vec of strings. Process argument vectors must be strings:
/// a number in the list would otherwise be silently stringified differently
/// by each engine.
pub(crate) fn argv_list(v: &Value, who: &str) -> Result<Vec<String>, String> {
    match v {
        Value::List(d) | Value::VecDyn(d) => {
            let d = d.lock().unwrap();
            let mut out = Vec::with_capacity(d.len());
            for item in d.iter_values() {
                out.push(want_str(&item, who)?);
            }
            Ok(out)
        }
        other => Err(format!(
            "{} expects a list of arguments, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn n_spawn_process(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 && args.len() != 3 {
        return Err(format!(
            "spawn_process expects 2 or 3 arguments, got {}",
            args.len()
        ));
    }
    let cmd = want_str(&args[0], "spawn_process")?;
    let argv = argv_list(&args[1], "spawn_process")?;
    // Optional third argument: map("hidden", true, "detached", true, "cwd", "/dir", "env", map("K", "V"))
    // starts a child process with optional hidden console, detached mode,
    // working directory, and environment overrides.
    let mut hidden = false;
    let mut detached = false;
    let mut cwd_opt: Option<String> = None;
    let mut env_pairs: Vec<(String, String)> = Vec::new();
    if args.len() == 3 {
        if let Value::Map(opts) = &args[2] {
            let entries = opts.lock().unwrap().clone_entries();
            for (k, v) in entries {
                match k.display().as_str() {
                    "hidden" => match v {
                        Value::Bool(b) => hidden = b,
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "spawn_process: 'hidden' must be a bool, found {}",
                                crate::value::type_name(&other)
                            ));
                        }
                    },
                    "detached" => match v {
                        Value::Bool(b) => detached = b,
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "spawn_process: 'detached' must be a bool, found {}",
                                crate::value::type_name(&other)
                            ));
                        }
                    },
                    "cwd" => match v {
                        Value::Str(s) => {
                            let s_str = s.to_string();
                            fs_policy::check_path(&s_str)?;
                            cwd_opt = Some(s_str);
                        }
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "spawn_process: 'cwd' must be a string, found {}",
                                crate::value::type_name(&other)
                            ));
                        }
                    },
                    "env" => match v {
                        Value::Map(em) => {
                            let em_entries = em.lock().unwrap().clone_entries();
                            for (ek, ev) in em_entries {
                                let k_str = match ek {
                                    MapKey::Str(s) => s,
                                    other => {
                                        return Err(format!(
                                            "spawn_process: 'env' keys must be strings, found {}",
                                            other.display()
                                        ));
                                    }
                                };
                                let v_str = match ev {
                                    Value::Str(s) => s.to_string(),
                                    other => {
                                        return Err(format!(
                                            "spawn_process: 'env' value for '{}' must be a string, found {}",
                                            k_str,
                                            crate::value::type_name(&other)
                                        ));
                                    }
                                };
                                env_pairs.push((k_str.to_string(), v_str));
                            }
                        }
                        Value::Null => {}
                        other => {
                            return Err(format!(
                                "spawn_process: 'env' must be a map, found {}",
                                crate::value::type_name(&other)
                            ));
                        }
                    },
                    _ => {}
                }
            }
        } else if !matches!(&args[2], Value::Null) {
            return Err(format!(
                "spawn_process: options must be a map or null, found {}",
                crate::value::type_name(&args[2])
            ));
        }
    }
    // Documented contract (docs/STANDARD_LIBRARY.md notes): process
    // operations that can fail return a `result` instead of throwing.
    let mut command = std::process::Command::new(&cmd);
    command.args(&argv);
    if let Some(ref dir) = cwd_opt {
        command.current_dir(dir);
    }
    if !env_pairs.is_empty() {
        command.envs(env_pairs);
    }
    apply_spawn_flags(&mut command, hidden);
    if detached {
        // LB-17: non-blocking spawn returning ok(pid) without waiting.
        // On Unix, dropping `std::process::Child` without calling `wait()` leaves
        // a `<defunct>` zombie in the process table once the child exits; reap it
        // asynchronously in a lightweight background thread.
        match command.spawn() {
            Ok(child) => {
                let pid = child.id() as i64;
                #[cfg(unix)]
                {
                    let mut child = child;
                    let _ = std::thread::Builder::new()
                        .name("spid3r-reaper".into())
                        .spawn(move || {
                            let _ = child.wait();
                        });
                }
                collections::construct("ok", vec![Value::Int(pid)])
            }
            Err(e) => collections::construct(
                "err",
                vec![Value::Str(format!("spawn_process '{}': {}", cmd, e).into())],
            ),
        }
    } else {
        match command.status() {
            Ok(status) => {
                collections::construct("ok", vec![Value::Int(status.code().unwrap_or(-1) as i64)])
            }
            Err(e) => collections::construct(
                "err",
                vec![Value::Str(format!("spawn_process '{}': {}", cmd, e).into())],
            ),
        }
    }
}

/// Start the child without a console window when asked.
///
/// A console-subsystem child of a GUI process gets a *new* console allocated by
/// Windows, so a windowless launcher would still flash a terminal. Only the
/// creation flags can prevent that; there is no equivalent on Unix, where a
/// process simply inherits the parent's terminal (or none).
pub(crate) fn apply_spawn_flags(command: &mut std::process::Command, hidden: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if hidden {
            command.creation_flags(CREATE_NO_WINDOW);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (command, hidden);
    }
}

/// Payload entry that `spid3r build --bundle-runtime` fills with a copy of the
/// toolchain executable. Shared with the writer so the two cannot drift.
const RUNTIME_ENTRY: &str = crate::native::payload::RUNTIME_ENTRY;

/// Cache key for a runtime: the SHA-256 of its bytes, lowercase hex.
///
/// The key names the extraction directory *and* is the integrity check the
/// next launch re-computes over the file it finds there, so it has to be a
/// real hash: FNV-1a is invertible, which lets a forged executable of the same
/// length pass the check and be run. SHA-256 costs one pass over ~10 MB on a
/// cold launch and nothing on the warm path beyond re-verifying the cached
/// file.
fn runtime_key(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

/// File name of the extracted runtime.
///
/// Derived from [`RUNTIME_ENTRY`] so the launcher's reader and the file it
/// writes into the cache cannot drift apart.
fn runtime_file_name() -> &'static str {
    RUNTIME_ENTRY.rsplit('/').next().unwrap_or(RUNTIME_ENTRY)
}

/// Root of the per-user runtime cache (`.../runtime`).
///
/// Resolution order: the legacy `SPID3R_CACHE_DIR` variable (process env
/// beats the INI, and hosts or tests that set it after the snapshot was
/// taken still take effect), then `paths.cache_dir` (the INI layer and the
/// generic `SPID3R_PATHS_CACHE_DIR` spelling resolve through it), then the
/// platform default. The fallback is the system temp directory rather than
/// an error, because a runnable app that leaves a cache behind beats an app
/// that refuses to start.
pub(crate) fn runtime_cache_root() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("SPID3R_CACHE_DIR") {
        if !dir.is_empty() {
            return std::path::PathBuf::from(dir).join("runtime");
        }
    }
    if let Some(dir) = crate::config::get("paths.cache_dir") {
        if !dir.is_empty() {
            return std::path::PathBuf::from(dir).join("runtime");
        }
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache"))
            })
    };
    match base {
        Some(base) => base
            .join(if cfg!(windows) { "Spid3r" } else { "spid3r" })
            .join("runtime"),
        // std::env::temp_dir() panics on wasm32-unknown-unknown: there is no
        // OS temp directory. `spid3rinfo()` reports this path and the
        // developer-guide snippets call it from the playground, so keep the
        // read harmless with a relative placeholder. A browser has no runtime
        // cache to populate, and no env vars means no real path is available
        // there anyway (same approach as `logging::path()`).
        None => {
            if cfg!(target_arch = "wasm32") {
                std::path::PathBuf::from("spid3r-runtime")
            } else {
                std::env::temp_dir().join("spid3r-runtime")
            }
        }
    }
}

/// What the cache currently holds for the runtime we carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheState {
    /// Present, readable, and byte-identical to the runtime we carry.
    Intact,
    /// Nothing at that path — a first launch, or a cache that was cleared.
    Missing,
    /// Present but not readable (an antivirus scanner holding the file, a
    /// sharing violation). Not evidence of tampering, so the file must not be
    /// deleted.
    Unreadable,
    /// Readable but not the runtime we carry: truncated, or a same-length
    /// impostor planted by another process. Replace it.
    Mismatch,
}

/// Classify the file at `exe` against the runtime bytes we would extract.
///
/// The directory name is the content hash, so a same-size file is not enough:
/// anything that can write into the user's cache (another process running as
/// the same user, a leftover from an interrupted write, a tampered copy) would
/// otherwise be executed as the runtime. Hashing the candidate closes that.
///
/// A read error is reported separately from a hash mismatch: treating "I could
/// not open it" as "it is wrong" makes a transient antivirus lock destroy a
/// perfectly good runtime.
fn cached_runtime_state(exe: &std::path::Path, data: &[u8], key: &str) -> CacheState {
    match std::fs::read(exe) {
        Ok(bytes) => {
            if bytes.len() == data.len() && sha256_hex(&bytes) == key {
                CacheState::Intact
            } else {
                CacheState::Mismatch
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CacheState::Missing,
        Err(_) => CacheState::Unreadable,
    }
}

/// Distinguishes temporary files written by concurrent extractions in one
/// process (two payloads carrying identical bytes).
static EXTRACT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Write the runtime bytes to `tmp`, executable on Unix.
fn write_tmp_runtime(tmp: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Extract a copy into a directory of its own, for when the cache entry exists
/// but cannot be read.
///
/// There are two wrong answers here and this is the third. Running the
/// unreadable file trusts it without checking anything — and "unreadable" is
/// something an attacker with write access to the cache can arrange (deny
/// read, allow execute), which would bypass the hash completely. Deleting it
/// turns a scanner's temporary lock into a failed launch.
///
/// So the unreadable entry is left untouched and the bytes we actually carry
/// are unpacked beside it, into a directory whose name no other process can
/// guess. Whatever runs is still the runtime out of our own payload.
fn extract_alongside(
    root: &std::path::Path,
    key: &str,
    unreadable: &std::path::Path,
    data: &[u8],
) -> Result<(std::path::PathBuf, bool), String> {
    let dir = root.join(format!(
        "{}-{}-{}",
        key,
        std::process::id(),
        EXTRACT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let exe = dir.join(runtime_file_name());
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("run_payload: cannot create '{}': {}", dir.display(), e))?;
    let tmp = dir.join(format!(".spid3r-{}.tmp", std::process::id()));
    if let Err(e) = write_tmp_runtime(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "run_payload: cannot write '{}': {}",
            tmp.display(),
            e
        ));
    }
    if let Err(e) = std::fs::rename(&tmp, &exe) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "run_payload: cannot install '{}': {}",
            exe.display(),
            e
        ));
    }
    crate::logging::record(
        "run_payload",
        &format!(
            "cannot verify '{}'; extracted a fresh copy to '{}'",
            unreadable.display(),
            exe.display()
        ),
    );
    prune_runtime_cache(root, key);
    Ok((exe, true))
}

/// Extract an embedded runtime to the per-user cache, returning its path and
/// whether *this* call is what put it there.
///
/// Concurrent launches are the normal case (a user double-clicks twice, or the
/// app is started from a shortcut and a file association at once), so the write
/// is atomic: the bytes go to a unique temporary file in the same directory and
/// are then renamed into place. A second process either sees a valid file and
/// reuses it, or loses the rename race and verifies the winner's copy — it
/// never reads or executes a half-written executable.
fn cache_runtime(data: &[u8]) -> Result<(std::path::PathBuf, bool), String> {
    let key = runtime_key(data);
    let root = runtime_cache_root();
    let dir = root.join(&key);
    let exe = dir.join(runtime_file_name());

    match cached_runtime_state(&exe, data, &key) {
        CacheState::Intact => return Ok((exe, false)),
        // Not "wrong", but not verifiable either: never run it as it is.
        CacheState::Unreadable => return extract_alongside(&root, &key, &exe, data),
        CacheState::Missing | CacheState::Mismatch => {}
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("run_payload: cannot create '{}': {}", dir.display(), e))?;

    let tmp = dir.join(format!(
        ".spid3r-{}-{}.tmp",
        std::process::id(),
        EXTRACT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(e) = write_tmp_runtime(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "run_payload: cannot write '{}': {}",
            tmp.display(),
            e
        ));
    }

    match std::fs::rename(&tmp, &exe) {
        Ok(()) => {}
        Err(first) => {
            // The rename replaces an existing file on Windows too
            // (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`); what it cannot
            // do is replace an image that is currently running, which fails
            // with a sharing violation. So look again at what is on disk
            // before deciding what to do with our temporary file.
            match cached_runtime_state(&exe, data, &key) {
                // A concurrent launch won the race: keep theirs, drop ours.
                CacheState::Intact => {
                    let _ = std::fs::remove_file(&tmp);
                }
                // Same rule as above: an unverifiable file is not run.
                CacheState::Unreadable => {
                    let _ = std::fs::remove_file(&tmp);
                    return extract_alongside(&root, &key, &exe, data);
                }
                // Not ours (tampered or truncated): replace it, and refuse to
                // run anything if that is impossible.
                CacheState::Missing | CacheState::Mismatch => {
                    let _ = std::fs::remove_file(&exe);
                    if let Err(e) = std::fs::rename(&tmp, &exe) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(format!(
                            "run_payload: cannot install '{}': {} (rename failed: {})",
                            exe.display(),
                            e,
                            first
                        ));
                    }
                }
            }
        }
    }

    prune_runtime_cache(&root, &key);
    Ok((exe, true))
}

/// Drop runtimes left by earlier builds: keep the current one plus the two most
/// recent others (a previously launched app may still be running from one).
///
/// Best effort — a directory in use cannot be removed on Windows, and that is
/// fine: the next launch tries again.
fn prune_runtime_cache(root: &std::path::Path, keep: &str) {
    const KEEP_EXTRA: usize = 2;
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut others: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == keep {
            // Stale temporary files from a crashed extraction. Only old ones:
            // another launch may be writing its own temporary file right now,
            // and deleting that would fail its install.
            if let Ok(files) = std::fs::read_dir(&path) {
                for f in files.flatten() {
                    let p = f.path();
                    let stale_name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().ends_with(".tmp"))
                        .unwrap_or(false);
                    let old = f
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().map(|age| age.as_secs() > 3600).unwrap_or(false))
                        .unwrap_or(false);
                    if stale_name && old {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        others.push((modified, path));
    }
    if others.len() <= KEEP_EXTRA {
        return;
    }
    // Newest first: keep the two most recent, drop the rest.
    others.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in others.into_iter().skip(KEEP_EXTRA) {
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// The installed toolchain: `%SPID3R_EXE%`, then the per-user install, then
/// whatever `spid3r` resolves to on `PATH`.
fn installed_runtime() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("SPID3R_EXE") {
        let p = std::path::PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let p = std::path::PathBuf::from(local)
                .join("Programs")
                .join("Spid3r")
                .join("spid3r.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    which_on_path("spid3r")
}

/// Look up `name` on `PATH`, returning the first match.
///
/// `src/native/link.rs` has its own copy for locating the linker, but that
/// module only exists with the `native` feature while stdlib compiles in every
/// build — so the lookup has to live here too.
fn which_on_path(name: &str) -> Option<std::path::PathBuf> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        for ext in &exts {
            let candidate = dir.join(format!("{}{}", name, ext));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Which runtime `exe` should start, and whether this call extracted it.
///
/// Split out of [`n_run_payload`] because this is the security-relevant
/// decision and it must never start anything: the only `Command::status()` in
/// the launcher sits *after* a successful return from here, so a corrupt
/// payload cannot reach a child process at all.
///
/// Three outcomes, and the difference between the first two is the whole
/// point:
///
/// - `Ok(None)` from the payload reader — the executable carries no payload.
///   That is the documented loose/dev case, and falling back to an installed
///   toolchain is correct.
/// - `Err(..)` — a payload *is* there and cannot be parsed (truncated trailer,
///   corrupted body). Falling back would hand execution to whatever
///   `spid3r.exe` is on `%SPID3R_EXE%`, in `%LOCALAPPDATA%\Programs\Spid3r` or
///   on `PATH`, so truncating the trailer of an app would redirect it to an
///   attacker-controlled binary. Hard error instead.
/// - a runtime entry — extract it to the cache and use it.
fn resolve_runtime(
    exe: &std::path::Path,
    strict: bool,
) -> Result<(std::path::PathBuf, bool), String> {
    // Only the runtime entry is copied: the rest of the payload (assets,
    // bytecode) is the GUI side's business and can be several megabytes.
    let embedded = match crate::native::payload::read_filtered(exe, |name| name == RUNTIME_ENTRY) {
        Ok(entries) => entries.and_then(|e| e.into_iter().next().map(|(_, data)| data)),
        Err(e) => {
            let msg = format!(
                "run_payload: the embedded payload of '{}' is corrupt ({}); rebuild the app \
                 with `spid3r build` — refusing to fall back to an installed runtime",
                exe.display(),
                e
            );
            crate::logging::record("run_payload", &msg);
            return Err(msg);
        }
    };
    match embedded {
        Some(data) => cache_runtime(&data).inspect_err(|e| {
            crate::logging::record("run_payload", e);
        }),
        None => {
            if strict {
                let msg = "run_payload: this app was built to carry its own runtime, but its \
                           payload is missing or truncated; rebuild it with `spid3r build`"
                    .to_string();
                crate::logging::record("run_payload", &msg);
                return Err(msg);
            }
            let runtime = installed_runtime().ok_or_else(|| {
                let msg = "run_payload: no GUI runtime found — this app carries none of its own. \
             Install Spid3r (on PATH or in %LOCALAPPDATA%\\Programs\\Spid3r), or rebuild \
             the app with `spid3r build --bundle-runtime` to embed one."
                    .to_string();
                crate::logging::record("run_payload", &msg);
                msg
            })?;
            Ok((runtime, false))
        }
    }
}

/// `run_payload()` — hand off from an AOT-built launcher to the real GUI
/// runtime, returning the child's exit code.
///
/// The AOT backend does not link the WebView bridge, so a built app cannot open
/// its own window. This native replaces the per-app launcher code that used to
/// search for an installed `spid3r`: it first uses the runtime carried inside
/// the executable itself (see `spid3r build --bundle-runtime`), extracting it to
/// the per-user cache, and only then falls back to an installed toolchain.
///
/// The working directory is set to the executable's own folder before spawning,
/// because the app's data files sit beside it and relative paths would
/// otherwise resolve against whatever directory the shell started us in.
fn n_run_payload(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    run_payload_impl(args, false)
}

/// `run_payload_strict()` — [`n_run_payload`] for a build that is *supposed* to
/// carry its own runtime.
///
/// `payload::body_range` returns `Ok(None)` when the trailer magic is absent, so
/// deleting the last 24 bytes of a packaged exe makes the payload vanish
/// cleanly. The lenient `run_payload` then falls back to `%SPID3R_EXE%`, the
/// per-user install or `PATH` — and a same-user process can strip those bytes to
/// redirect the launch to a binary of its choosing. The generated launcher stub
/// (`spid3r build --bytecode`) calls this variant instead, where a missing
/// payload is fatal. A hand-written `--embed`-only launcher keeps the lenient
/// form, because falling back to an installed Spid3r is legitimate for it.
fn n_run_payload_strict(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    run_payload_impl(args, true)
}

/// Shared body of `run_payload` / `run_payload_strict`.
fn run_payload_impl(args: Vec<Value>, strict: bool) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!(
            "run_payload expects 0 arguments, got {}",
            args.len()
        ));
    }
    let self_exe = std::env::current_exe().map_err(|e| {
        let msg = format!("run_payload: cannot locate this executable: {}", e);
        crate::logging::record("run_payload", &msg);
        msg
    })?;

    let (runtime, freshly_extracted) = resolve_runtime(&self_exe, strict)?;

    // Steady-state launches are silent: only a launch that actually unpacked
    // a runtime (first run after a rebuild, or a repaired cache) is news.
    if freshly_extracted {
        crate::logging::record(
            "run_payload",
            &format!(
                "launch {} (extracted runtime {} from the payload)",
                self_exe.display(),
                runtime.display()
            ),
        );
    }
    if std::env::var_os("SPID3R_RUN_PAYLOAD_DEBUG").is_some() {
        eprintln!(
            "run_payload: {} --payload {}",
            runtime.display(),
            self_exe.display()
        );
    }

    if let Some(dir) = self_exe.parent() {
        std::env::set_current_dir(dir).map_err(|e| {
            let msg = format!("run_payload: cannot enter '{}': {}", dir.display(), e);
            crate::logging::record("run_payload", &msg);
            msg
        })?;
    }

    // R9: Distinguish pure console bytecode payloads from GUI payloads.
    // A payload carrying only `.matrixc` bytecode with no `.html` asset and no
    // `gui_*` native references runs via `runtime exec --payload <exe>` with
    // inherited console stdio so standalone CLI `--bytecode --bundle-runtime`
    // binaries work without requiring `--features gui` or opening a WebView.
    let console_bytecode = payload_is_console_bytecode(&self_exe);
    let mut command = std::process::Command::new(&runtime);
    if console_bytecode {
        command.arg("exec").arg("--payload").arg(&self_exe);
        let passthrough: Vec<String> = std::env::args().skip(1).collect();
        if !passthrough.is_empty() {
            command.arg("--").args(passthrough);
        }
    } else {
        command.arg("gui").arg("--payload").arg(&self_exe);
        // Hidden: a launcher built with `--subsystem windows` owns no console, and
        // a console child would make Windows allocate a fresh console window.
        apply_spawn_flags(&mut command, true);
    }
    let status = command.status().map_err(|e| {
        let msg = format!("run_payload: cannot start '{}': {}", runtime.display(), e);
        crate::logging::record("run_payload", &msg);
        msg
    })?;
    if !status.success() {
        crate::logging::record(
            "run_payload",
            &format!(
                "runtime exited with {} for '{}'",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "no exit code".to_string()),
                self_exe.display()
            ),
        );
    }
    Ok(Value::Int(status.code().unwrap_or(-1) as i64))
}

/// Canonical list of GUI builtin names shared by semantic checking
/// (`src/semantic/mod.rs`), AOT linking (`src/native/link.rs`), bytecode GUI
/// detection (`chunk_uses_gui`), and the GUI runtime (`src/gui/mod.rs`).
pub const GUI_NATIVE_NAMES: &[&str] = &[
    "gui_eval",
    "gui_set_html",
    "gui_on",
    "gui_emit",
    "gui_ipc_handle",
    "gui_ipc_handle_async",
    "gui_ipc_reply",
    "gui_ipc_reject",
    "gui_send",
    "gui_blob_put",
    "gui_blob_delete",
    "gui_title",
    "gui_icon",
    "gui_size",
    "gui_min_size",
    "gui_maximize",
    "gui_minimize",
    "gui_position",
    "gui_center",
    "gui_always_on_top",
    "gui_fullscreen",
    "gui_resizable",
    "gui_decorations",
    "gui_theme",
    "gui_bg_color",
    "gui_devtools",
    "gui_cancel_close",
    "gui_close",
    "gui_clipboard_read",
    "gui_clipboard_write",
    "gui_open_url",
    "gui_file_dialog",
    "gui_save_dialog",
    "gui_folder_dialog",
    "gui_message_dialog",
    "gui_notify",
];

/// Returns `true` if `chunk` (or any nested function/module inside it) references
/// any canonical GUI builtin in [`GUI_NATIVE_NAMES`]. Used to detect inline-HTML
/// GUI `.matrixc` payloads that have no separate `.html` file.
pub fn chunk_uses_gui(chunk: &crate::vm::bytecode::Chunk) -> bool {
    for c in &chunk.constants {
        if let Value::Str(s) = c {
            if GUI_NATIVE_NAMES.contains(&s.as_ref()) {
                return true;
            }
        }
    }
    for f in &chunk.functions {
        if chunk_uses_gui(&f.chunk) {
            return true;
        }
    }
    for m in &chunk.modules {
        if chunk_uses_gui(&m.func.chunk) {
            return true;
        }
    }
    false
}

fn chunk_references_gui(chunk: &crate::vm::bytecode::Chunk) -> bool {
    chunk_uses_gui(chunk)
}

fn payload_is_console_bytecode(exe: &std::path::Path) -> bool {
    let Ok(Some(entries)) =
        crate::native::payload::read_filtered(exe, |name| name != RUNTIME_ENTRY)
    else {
        return false;
    };
    let mut saw_bytecode = false;
    for (name, bytes) in &entries {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".html")
            || lower.ends_with(".htm")
            || lower.ends_with(".matrix")
            || lower.ends_with(".mt")
        {
            return false;
        }
        if lower.ends_with(".matrixc") {
            saw_bytecode = true;
            match crate::vm::bytecode::deserialize_vmfunc(bytes) {
                Ok(func) => {
                    if chunk_references_gui(&func.chunk) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    saw_bytecode
}

/// Hard cap on the bytes read from a child's stdout or stderr. A program that
/// talks to a noisy (or hostile) child must not be able to exhaust memory, so
/// the streams are truncated at this bound rather than read to EOF.
const EXEC_CAPTURE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Run a child process with all three pipes connected and collect its output.
///
/// The child is spawned with piped stdin/stdout/stderr. Writing stdin on this
/// thread while reading stdout here would deadlock the moment the child filled
/// a pipe buffer, so stdin is consumed and both output pipes are drained on
/// worker threads before the child is reaped.
fn run_capture(
    cmd: &str,
    argv: &[String],
    stdin_text: Option<&str>,
) -> Result<(i64, String, String), String> {
    let mut command = std::process::Command::new(cmd);
    command
        .args(argv)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Captured subprocesses communicate strictly over pipes, so suppress any
    // console window allocation on Windows (prevents flashing terminals in GUI apps).
    apply_spawn_flags(&mut command, true);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("exec_capture '{}': {}", cmd, e)),
    };

    // Dropping the handle closes the child's stdin, which is how a program
    // like `cat` learns the input is finished.
    crate::value::mark_multithreaded();
    let stdin_writer = match (child.stdin.take(), stdin_text) {
        (Some(mut stdin), Some(text)) => {
            let text = text.to_string();
            Some(std::thread::spawn(move || {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
                let _ = stdin.flush();
            }))
        }
        (Some(_), None) => None,
        (None, Some(_)) => None,
        (None, None) => None,
    };

    let stdout_reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || read_pipe_capped(out).map_err(|e| format!("stdout: {}", e)))
    });
    let stderr_reader = child.stderr.take().map(|out| {
        std::thread::spawn(move || read_pipe_capped(out).map_err(|e| format!("stderr: {}", e)))
    });

    let stdout = join_reader(stdout_reader);
    let stderr = join_reader(stderr_reader);
    if let Some(h) = stdin_writer {
        let _ = h.join();
    }
    // Reap the child no matter what: skipping wait() leaves a zombie, and a
    // read error must not leak one either.
    let waited = child.wait();
    let stdout = stdout?;
    let stderr = stderr?;
    match waited {
        Ok(status) => Ok((status.code().unwrap_or(-1) as i64, stdout, stderr)),
        Err(e) => Err(format!("exec_capture '{}': waiting failed: {}", cmd, e)),
    }
}

/// Join a reader thread, turning a panic inside it into a clean error string.
fn join_reader(
    h: Option<std::thread::JoinHandle<Result<String, String>>>,
) -> Result<String, String> {
    match h {
        Some(h) => match h.join() {
            Ok(r) => r,
            Err(_) => Err("exec_capture: child output reader failed".to_string()),
        },
        None => Ok(String::new()),
    }
}

/// Read a child pipe up to `EXEC_CAPTURE_MAX_BYTES` and decode it as UTF-8.
/// Truncation is silent (documented); non-UTF-8 output is an error, because
/// lossy decoding would hand the program different bytes than the child wrote.
fn read_pipe_capped<R: std::io::Read>(r: R) -> Result<String, String> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut limited = r.take(EXEC_CAPTURE_MAX_BYTES);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("exec_capture: reading child output failed: {}", e))?;
    String::from_utf8(buf).map_err(|_| "exec_capture: child output is not valid UTF-8".to_string())
}

/// `exec_capture(cmd, args, stdin_text) -> result` — run a process directly
/// without a shell (argv is passed verbatim to the OS; on Windows `Command`
/// quotes each element according to MSVC argv rules, so do NOT pass a whole
/// command line as a single element to `cmd /c` — invoke the executable or
/// `.bat` directly with separate `args`, or use `exec_shell(cmdline)`).
/// `stdin_text` is written to the child's stdin before waiting (`null` closes
/// stdin immediately). On success the payload is a map with `"code"` (int exit
/// status), `"stdout"` and `"stderr"` (strings, each capped at 64 MiB). A
/// process that cannot be spawned — or that writes output which is not valid
/// UTF-8 — yields `err(msg)` instead of throwing.
fn n_exec_capture(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!(
            "exec_capture expects 3 arguments, got {}",
            args.len()
        ));
    }
    let cmd = want_str(&args[0], "exec_capture")?;
    let argv = argv_list(&args[1], "exec_capture")?;
    let stdin_text = match &args[2] {
        Value::Null => None,
        Value::Str(s) => Some(s.to_string()),
        other => {
            return Err(format!(
                "exec_capture expects a string or null for stdin, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    // Documented contract: a failed spawn is a `result`, not a throw, so
    // scripts can branch on it without a try block.
    match run_capture(&cmd, &argv, stdin_text.as_deref()) {
        Ok((code, stdout, stderr)) => collections::construct(
            "ok",
            vec![collections::construct(
                "map",
                vec![
                    Value::Str("code".into()),
                    Value::Int(code),
                    Value::Str("stdout".into()),
                    Value::Str(stdout.into()),
                    Value::Str("stderr".into()),
                    Value::Str(stderr.into()),
                ],
            )?],
        ),
        Err(msg) => collections::construct("err", vec![Value::Str(msg.into())]),
    }
}

/// `exec_shell(cmdline[, stdin_text]) -> result` (`LB-57`) — execute a raw
/// shell command line via `cmd.exe /D /S /C <cmdline>` (Windows, using
/// `raw_arg` so quotes are preserved verbatim) or `/bin/sh -c <cmdline>`
/// (Unix). Returns the same `ok({"code", "stdout", "stderr"})` / `err(msg)`
/// shape as `exec_capture`.
fn n_exec_shell(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "exec_shell expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let cmdline = want_str(&args[0], "exec_shell")?;
    let stdin_text = match args.get(1) {
        None | Some(Value::Null) => None,
        Some(Value::Str(s)) => Some(s.to_string()),
        Some(other) => {
            return Err(format!(
                "exec_shell expects a string or null for stdin, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let mut cmd = {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/D", "/S", "/C"]);
            // Wrap in outer quotes if the command line itself starts with a quote
            // or contains `&`/`|`/spaces per `cmd /S /C` parsing rules.
            let raw = format!("\"{}\"", cmdline);
            c.raw_arg(raw);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", &cmdline]);
            c
        }
    };
    apply_spawn_flags(&mut cmd, true);
    let mut child = match cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return collections::construct(
                "err",
                vec![Value::Str(format!("exec_shell: {}", e).into())],
            );
        }
    };
    crate::value::mark_multithreaded();
    let stdin_writer = match (child.stdin.take(), stdin_text) {
        (Some(mut stdin), Some(text)) => Some(std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
            let _ = stdin.flush();
        })),
        _ => None,
    };
    let stdout_reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || read_pipe_capped(out).map_err(|e| format!("stdout: {}", e)))
    });
    let stderr_reader = child.stderr.take().map(|out| {
        std::thread::spawn(move || read_pipe_capped(out).map_err(|e| format!("stderr: {}", e)))
    });
    let stdout = join_reader(stdout_reader);
    let stderr = join_reader(stderr_reader);
    if let Some(h) = stdin_writer {
        let _ = h.join();
    }
    let waited = child.wait();
    let res = (|| -> Result<(i64, String, String), String> {
        let stdout = stdout?;
        let stderr = stderr?;
        match waited {
            Ok(status) => Ok((status.code().unwrap_or(-1) as i64, stdout, stderr)),
            Err(e) => Err(format!("exec_shell: waiting failed: {}", e)),
        }
    })();
    match res {
        Ok((code, stdout, stderr)) => collections::construct(
            "ok",
            vec![collections::construct(
                "map",
                vec![
                    Value::Str("code".into()),
                    Value::Int(code),
                    Value::Str("stdout".into()),
                    Value::Str(stdout.into()),
                    Value::Str("stderr".into()),
                    Value::Str(stderr.into()),
                ],
            )?],
        ),
        Err(msg) => collections::construct("err", vec![Value::Str(msg.into())]),
    }
}

// ------------------------------------------------------------------ tasks

fn n_yield(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("yield", &args, 0)?;
    std::thread::yield_now();
    Ok(Value::Null)
}

fn n_task_count(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("task_count", &args, 0)?;
    Ok(Value::Int(ctx.sched.live_tasks() as i64))
}

// ----------------------------------------------------------------- numbers

fn n_len(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("len", &args)?;
    collections::len_of(&v).map(|n| Value::Int(n as i64))
}

fn n_abs(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("abs", &args)?;
    match v {
        Value::Int(i) => i
            .checked_abs()
            .map(Value::Int)
            .ok_or_else(|| format!("integer overflow: abs({})", i)),
        Value::Float(f) => Ok(Value::Float(f.abs())),
        other => Err(format!(
            "abs expects a number, found {}",
            crate::value::type_name(&other)
        )),
    }
}

fn n_sqrt(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("sqrt", &args)?;
    let n = want_num(&v, "sqrt")?;
    Ok(Value::Float(n.sqrt()))
}

fn n_pow(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("pow expects 2 arguments, got {}", args.len()));
    }
    let a = want_num(&args[0], "pow")?;
    let b = want_num(&args[1], "pow")?;
    Ok(Value::Float(a.powf(b)))
}

fn n_min(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() == 1 {
        match &args[0] {
            Value::List(d) | Value::VecDyn(d) => return d.lock().unwrap().method("min", &[]),
            Value::Tuple(t) => {
                let items = t.lock().unwrap();
                if items.is_empty() {
                    return Err("cannot compute min of empty tuple".to_string());
                }
                let mut best = items[0].clone();
                for v in &items[1..] {
                    if collections::seq::natural_cmp(v, &best) == std::cmp::Ordering::Less {
                        best = v.clone();
                    }
                }
                return Ok(best);
            }
            _ => return Err("min expects at least 2 arguments (or a single list)".to_string()),
        }
    }
    if args.len() < 2 {
        return Err("min expects at least 2 arguments (or a single list)".to_string());
    }
    let mut best = args[0].clone();
    for v in &args[1..] {
        // VM-05/VM-06: exact shared mixed numeric comparison; NaN is unordered
        // and never replaces the current best.
        let better = match (&best, v) {
            (Value::Int(_), Value::Int(_))
            | (Value::Int(_), Value::Float(_))
            | (Value::Float(_), Value::Int(_))
            | (Value::Float(_), Value::Float(_)) => {
                crate::value::cmp_numeric(&best, v) == Some(std::cmp::Ordering::Greater)
            }
            _ => return Err("min expects numbers".to_string()),
        };
        if better {
            best = v.clone();
        }
    }
    Ok(best)
}

fn n_max(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() == 1 {
        match &args[0] {
            Value::List(d) | Value::VecDyn(d) => return d.lock().unwrap().method("max", &[]),
            Value::Tuple(t) => {
                let items = t.lock().unwrap();
                if items.is_empty() {
                    return Err("cannot compute max of empty tuple".to_string());
                }
                let mut best = items[0].clone();
                for v in &items[1..] {
                    if collections::seq::natural_cmp(v, &best) == std::cmp::Ordering::Greater {
                        best = v.clone();
                    }
                }
                return Ok(best);
            }
            _ => return Err("max expects at least 2 arguments (or a single list)".to_string()),
        }
    }
    if args.len() < 2 {
        return Err("max expects at least 2 arguments (or a single list)".to_string());
    }
    let mut best = args[0].clone();
    for v in &args[1..] {
        let better = match (&best, v) {
            (Value::Int(_), Value::Int(_))
            | (Value::Int(_), Value::Float(_))
            | (Value::Float(_), Value::Int(_))
            | (Value::Float(_), Value::Float(_)) => {
                crate::value::cmp_numeric(&best, v) == Some(std::cmp::Ordering::Less)
            }
            _ => return Err("max expects numbers".to_string()),
        };
        if better {
            best = v.clone();
        }
    }
    Ok(best)
}

// ------------------------------------------------- scalar math & utility

/// One-argument float builtin. Each of the 17 scalar functions is a thin
/// wrapper so the builtin's own name appears in arity/type diagnostics; a
/// macro keeps the wrappers from being copy-paste boilerplate.
macro_rules! math1 {
    ($fname:ident, $builtin:literal, $body:expr) => {
        fn $fname(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
            let x = want_num(&one($builtin, &args)?, $builtin)?;
            Ok($body(x))
        }
    };
}

math1!(n_floor, "floor", |x: f64| Value::Float(x.floor()));
math1!(n_ceil, "ceil", |x: f64| Value::Float(x.ceil()));

/// `round(x[, digits])` (`LB-28` / `LB-45`): round `x` to `digits` decimal
/// places (default `0`; negative `digits` rounds to tens/hundreds).
fn n_round(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "round expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let x = want_num(&args[0], "round")?;
    if args.len() == 1 {
        return Ok(Value::Float(x.round()));
    }
    let digits = match &args[1] {
        Value::Int(d) if (-15..=15).contains(d) => *d as i32,
        Value::Int(d) => {
            return Err(format!(
                "round: digits must be between -15 and 15, got {}",
                d
            ))
        }
        other => {
            return Err(format!(
                "round expects an int precision as 2nd argument, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    if !x.is_finite() || digits == 0 {
        return Ok(Value::Float(x.round()));
    }
    let scale = 10f64.powi(digits);
    let mut r = (x * scale).round() / scale;
    if r == 0.0 {
        r = 0.0;
    }
    Ok(Value::Float(r))
}

/// `join(list, sep = "")` (`LB-45`) — top-level companion to `list.join(sep)`.
fn n_join(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!("join expects 1 or 2 arguments, got {}", args.len()));
    }
    let sep_val = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| Value::Str("".into()));
    collections::call_method(&args[0], "join", vec![sep_val])
}

/// `view_of(list_or_view[, offset[, len[, stride]]])` (`LB-33`): construct a
/// zero-copy strided view sharing the parent list's backing buffer.
fn n_view_of(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 4 {
        return Err(format!(
            "view_of expects 1 to 4 arguments (list[, offset[, len[, stride]]]), got {}",
            args.len()
        ));
    }
    collections::list_view_from_args(&args[0], &args[1..])
}

/// `range(end)` / `range(start, end[, step])` (`LB-45`, also target of `a..b`).
fn n_range(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let want_i = |v: &Value| match v {
        Value::Int(n) => Ok(*n),
        other => Err(format!(
            "range expects int arguments, found {}",
            crate::value::type_name(other)
        )),
    };
    let (start, end, step) = match args.len() {
        1 => (0i64, want_i(&args[0])?, 1i64),
        2 => (want_i(&args[0])?, want_i(&args[1])?, 1i64),
        3 => (want_i(&args[0])?, want_i(&args[1])?, want_i(&args[2])?),
        n => return Err(format!("range expects 1 to 3 arguments, got {}", n)),
    };
    if step == 0 {
        return Err("range: step must not be 0".to_string());
    }
    let count: usize = if (step > 0 && start >= end) || (step < 0 && start <= end) {
        0
    } else {
        let diff: i128 = if step > 0 {
            (end as i128) - (start as i128)
        } else {
            (start as i128) - (end as i128)
        };
        let abs_step: i128 = (step as i128).abs();
        let n = (diff + abs_step - 1) / abs_step;
        usize::try_from(n).map_err(|_| "range: length overflow".to_string())?
    };
    crate::budget::check_vec_grow::<Value>(0, count)?;
    let mut out = Vec::with_capacity(count);
    let mut cur = start;
    for i in 0..count {
        out.push(Value::Int(cur));
        if i + 1 < count {
            // VM-08: no silent wrap near i64::MAX/i64::MIN — overflow is an
            // error like `+` (only advance while another element remains, so
            // a range ending exactly at the bound does not overflow).
            cur = cur
                .checked_add(step)
                .ok_or_else(|| format!("range: integer overflow ({} + {})", cur, step))?;
        }
    }
    Ok(Value::List(crate::value::new_ref(
        collections::VecData::from_items(out),
    )))
}

/// `format(fmt, ...)` (`LB-44`) — top-level companion to `str.format(...)`.
fn n_format(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() {
        return Err("format expects at least 1 argument (format string)".to_string());
    }
    let fmt = want_str(&args[0], "format")?;
    collections::string_method(&fmt, "format", &args[1..])
}

/// `to_fixed(x[, decimals = 2])` (`LB-44`) — fixed-point decimal formatting.
fn n_to_fixed(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "to_fixed expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let x = want_num(&args[0], "to_fixed")?;
    let dec = match args.get(1) {
        None => 2usize,
        Some(Value::Int(n)) if (0..=15).contains(n) => *n as usize,
        Some(Value::Int(n)) => {
            return Err(format!(
                "to_fixed: decimals must be between 0 and 15, got {}",
                n
            ))
        }
        Some(other) => {
            return Err(format!(
                "to_fixed expects an int decimals count, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    Ok(Value::Str(format!("{:.*}", dec, x).into()))
}

/// `to_sci(x[, decimals = 2])` (`LB-44`) — scientific-notation float formatting.
fn n_to_sci(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "to_sci expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let x = want_num(&args[0], "to_sci")?;
    let dec = match args.get(1) {
        None => 2usize,
        Some(Value::Int(n)) if (0..=15).contains(n) => *n as usize,
        Some(Value::Int(n)) => {
            return Err(format!(
                "to_sci: decimals must be between 0 and 15, got {}",
                n
            ))
        }
        Some(other) => {
            return Err(format!(
                "to_sci expects an int decimals count, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    Ok(Value::Str(format!("{:.*e}", dec, x).into()))
}

/// `float_bits(x) -> int` (`LB-37`) — raw IEEE-754 binary64 bit pattern as i64.
fn n_float_bits(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let x = want_num(&one("float_bits", &args)?, "float_bits")?;
    Ok(Value::Int(x.to_bits() as i64))
}

/// `bits_float(i) -> float` (`LB-37`) — reconstruct f64 from IEEE-754 binary64 bits.
fn n_bits_float(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    match one("bits_float", &args)? {
        Value::Int(i) => Ok(Value::Float(f64::from_bits(i as u64))),
        other => Err(format!(
            "bits_float expects an int, found {}",
            crate::value::type_name(&other)
        )),
    }
}

/// `float32_bits(x) -> int` (`LB-37`) — raw IEEE-754 binary32 bit pattern (unsigned in i64).
fn n_float32_bits(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let x = want_num(&one("float32_bits", &args)?, "float32_bits")?;
    Ok(Value::Int((x as f32).to_bits() as i64))
}

/// `bits_float32(i) -> float` (`LB-37`) — reconstruct float from IEEE-754 binary32 bits.
fn n_bits_float32(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    match one("bits_float32", &args)? {
        Value::Int(i) => Ok(Value::Float(f32::from_bits(i as u32) as f64)),
        other => Err(format!(
            "bits_float32 expects an int, found {}",
            crate::value::type_name(&other)
        )),
    }
}
math1!(n_trunc, "trunc", |x: f64| Value::Float(x.trunc()));
math1!(n_sign, "sign", |x: f64| Value::Float(if x.is_nan() {
    f64::NAN
} else if x > 0.0 {
    1.0
} else if x < 0.0 {
    -1.0
} else {
    x // keeps -0.0 negative and 0.0 positive
}));
math1!(n_exp, "exp", |x: f64| Value::Float(x.exp()));
math1!(n_ln, "ln", |x: f64| Value::Float(x.ln()));
math1!(n_log10, "log10", |x: f64| Value::Float(x.log10()));
math1!(n_log2, "log2", |x: f64| Value::Float(x.log2()));
math1!(n_sin, "sin", |x: f64| Value::Float(x.sin()));
math1!(n_cos, "cos", |x: f64| Value::Float(x.cos()));
math1!(n_tan, "tan", |x: f64| Value::Float(x.tan()));
math1!(n_asin, "asin", |x: f64| Value::Float(x.asin()));
math1!(n_acos, "acos", |x: f64| Value::Float(x.acos()));
math1!(n_atan, "atan", |x: f64| Value::Float(x.atan()));
math1!(n_is_nan, "is_nan", |x: f64| Value::Bool(x.is_nan()));
math1!(n_is_inf, "is_inf", |x: f64| Value::Bool(x.is_infinite()));

fn n_atan2(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("atan2 expects 2 arguments, got {}", args.len()));
    }
    // Note the argument order: atan2(y, x) is the conventional (and C-library)
    // order, so `atan2(a, b)` is the angle of the vector (a, b).
    let y = want_num(&args[0], "atan2")?;
    let x = want_num(&args[1], "atan2")?;
    Ok(Value::Float(y.atan2(x)))
}

fn n_hypot(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("hypot expects 2 arguments, got {}", args.len()));
    }
    let x = want_num(&args[0], "hypot")?;
    let y = want_num(&args[1], "hypot")?;
    // `hypot` rather than `sqrt(x*x + y*y)`: the naive form overflows for
    // large-but-representable operands (1e200 each).
    Ok(Value::Float(x.hypot(y)))
}

/// `float_or(str, default)` — parse a string as a float, falling back to
/// `default` when the text is not a number. Numbers pass through unchanged,
/// so a value already in numeric form needs no guard at the call site.
fn n_float_or(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("float_or expects 2 arguments, got {}", args.len()));
    }
    let fallback = want_num(&args[1], "float_or")?;
    match &args[0] {
        Value::Str(s) => Ok(Value::Float(s.trim().parse::<f64>().unwrap_or(fallback))),
        Value::Int(i) => Ok(Value::Float(*i as f64)),
        Value::Float(f) => Ok(Value::Float(*f)),
        other => Err(format!(
            "float_or expects a string or number, found {}",
            crate::value::type_name(other)
        )),
    }
}

/// `clamp(x, lo, hi)` — `x` limited to the closed range `[lo, hi]`.
fn n_clamp(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!("clamp expects 3 arguments, got {}", args.len()));
    }
    let x = want_num(&args[0], "clamp")?;
    let lo = want_num(&args[1], "clamp")?;
    let hi = want_num(&args[2], "clamp")?;
    // `f64::clamp` panics when lo > hi or a bound is NaN, so the range is
    // validated here and reported as an ordinary (catchable) error.
    // `partial_cmp` answers `None` for a NaN bound, which must be rejected
    // too — otherwise `clamp` would panic the host on user input.
    if matches!(
        lo.partial_cmp(&hi),
        None | Some(std::cmp::Ordering::Greater)
    ) {
        return Err(format!(
            "clamp: low bound {} is not below or equal to the high bound {}",
            lo, hi
        ));
    }
    Ok(Value::Float(x.clamp(lo, hi)))
}

fn n_nan(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    no_args("nan", &args)?;
    Ok(Value::Float(f64::NAN))
}

fn n_inf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    no_args("inf", &args)?;
    Ok(Value::Float(f64::INFINITY))
}

/// Shared arity guard for the zero-argument constants/generators.
fn no_args(name: &str, args: &[Value]) -> Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(format!("{} expects 0 arguments, got {}", name, args.len()))
    }
}

/// Uniform f64 in `[0.0, 1.0)`. 53 of the xorshift output's bits become the
/// mantissa: using all 64 would round the top half of the range up to exactly
/// 1.0, which is outside the promised interval.
fn random_unit() -> f64 {
    (next_random() >> 11) as f64 * RANDOM_UNIT_SCALE
}

/// 2^-53, the scale that maps a 53-bit integer onto `[0.0, 1.0)`.
const RANDOM_UNIT_SCALE: f64 = 1.0 / 9_007_199_254_740_992.0;

fn n_random_float(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() {
        Ok(Value::Float(random_unit()))
    } else if args.len() == 2 {
        let min = match &args[0] {
            Value::Float(f) => *f,
            Value::Int(i) => *i as f64,
            _ => return Err("random_float expects numbers for min and max".to_string()),
        };
        let max = match &args[1] {
            Value::Float(f) => *f,
            Value::Int(i) => *i as f64,
            _ => return Err("random_float expects numbers for min and max".to_string()),
        };
        if min >= max {
            return Err("random_float: min must be less than max".to_string());
        }
        let u = random_unit();
        Ok(Value::Float(min + u * (max - min)))
    } else {
        Err(format!(
            "random_float expects 0 or 2 arguments, got {}",
            args.len()
        ))
    }
}

/// `random_normal()` — one sample from the standard normal distribution,
/// via the Box-Muller transform of two uniform draws. `1.0 - u` keeps the
/// logarithm's argument in `(0, 1]`, so the transform can never emit an
/// infinity even in the (2^-53-probability) zero case.
fn n_random_normal(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    no_args("random_normal", &args)?;
    let u = random_unit();
    let v = random_unit();
    let r = (-2.0 * (1.0 - u).ln()).sqrt();
    let theta = 2.0 * std::f64::consts::PI * v;
    Ok(Value::Float(r * theta.cos()))
}

// ------------------------------------------------------------------ crypto

/// `sha256(s)` — FIPS 180-4 SHA-256 of the UTF-8 bytes of `s`, lowercase hex.
/// Same implementation the package layer uses to verify dependencies, so
/// program-computed and tool-computed digests agree bit for bit.
/// Accepts a `bytes` value too, so binary data (a decompressed file, a PNG)
/// can be hashed without a lossy trip through a string.
fn n_sha256(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "sha256 expects 1 to 3 arguments, got {}",
            args.len()
        ));
    }
    let digest =
        collections::with_byte_slice(&args[0], args.get(1), args.get(2), "sha256", |data| {
            crate::budget::charge_active_budget_bytes(data.len())?;
            Ok(sha256_bytes(data))
        })?;
    Ok(Value::Str(crate::pkg::hex_encode(&digest).into()))
}

/// `sha256_bytes(data, off?, len?)` — FIPS 180-4 SHA-256 returning 32 raw bytes
/// (zero-copy over `string`, `bytes`, `iobuf`, or `arena_slice`).
fn n_sha256_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "sha256_bytes expects 1 to 3 arguments, got {}",
            args.len()
        ));
    }
    let digest =
        collections::with_byte_slice(&args[0], args.get(1), args.get(2), "sha256_bytes", |data| {
            crate::budget::charge_active_budget_bytes(data.len())?;
            Ok(sha256_bytes(data))
        })?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(digest.to_vec())))
}

/// `sha384(s, off?, len?)` — FIPS 180-4 SHA-384 digest (zero-copy over `string`, `bytes`, `iobuf`, or `arena_slice`), lowercase hex.
fn n_sha384(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "sha384 expects 1 to 3 arguments, got {}",
            args.len()
        ));
    }
    let hex = collections::with_byte_slice(&args[0], args.get(1), args.get(2), "sha384", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(crate::pkg::sha384_hex(data))
    })?;
    Ok(Value::Str(hex.into()))
}

/// `sha512(s, off?, len?)` — FIPS 180-4 SHA-512 digest (zero-copy over `string`, `bytes`, `iobuf`, or `arena_slice`), lowercase hex.
fn n_sha512(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "sha512 expects 1 to 3 arguments, got {}",
            args.len()
        ));
    }
    let hex = collections::with_byte_slice(&args[0], args.get(1), args.get(2), "sha512", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(crate::pkg::sha512_hex(data))
    })?;
    Ok(Value::Str(hex.into()))
}

/// Decode a fixed-length hex field for the ed25519 builtins.
fn want_hex_n(text: &str, n: usize, who: &str) -> Result<Vec<u8>, String> {
    let bytes = crate::pkg::hex_decode(text).ok_or_else(|| format!("{}: malformed hex", who))?;
    if bytes.len() != n {
        return Err(format!(
            "{}: expected {} bytes ({} hex chars), got {} byte(s)",
            who,
            n,
            n * 2,
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// `ed25519_keypair(seed)` — RFC 8032 Ed25519 keypair. `seed` is a 32-byte
/// hex string; without arguments the seed comes from the OS entropy source.
/// Returns `{ "public": hex64, "secret": hex128 }` where the secret key is
/// `seed || public` as the RFC defines it.
fn n_ed25519_keypair(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let seed: [u8; 32] = if args.is_empty() {
        let mut buf = [0u8; 32];
        crate::stdlib::entropy::fill_random(&mut buf)?;
        buf
    } else {
        let text = want_str(&one("ed25519_keypair", &args)?, "ed25519_keypair")?;
        let bytes = want_hex_n(&text, 32, "ed25519_keypair: seed")?;
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes);
        seed
    };
    let (pk, sk) = crate::pkg::keypair_from_seed(&seed);
    let entries = vec![
        (
            MapKey::Str("public".into()),
            Value::Str(crate::pkg::hex_encode(&pk).into()),
        ),
        (
            MapKey::Str("secret".into()),
            Value::Str(crate::pkg::hex_encode(&sk).into()),
        ),
    ];
    Ok(Value::Map(crate::value::new_ref(
        crate::value::collections::seq::MapData::from_entries(entries),
    )))
}

/// `ed25519_sign(secret_hex, msg)` — RFC 8032 signature of the UTF-8 bytes
/// (or `bytes`) of `msg` under a 64-byte hex secret key; lowercase hex
/// result.
fn n_ed25519_sign(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "ed25519_sign expects 2 arguments, got {}",
            args.len()
        ));
    }
    let secret_hex = want_str(&args[0], "ed25519_sign")?;
    let mut secret = want_hex_n(&secret_hex, 64, "ed25519_sign: secret")?;
    let msg = want_b64_input(&args[1], "ed25519_sign")?;
    let mut sk = [0u8; 64];
    sk.copy_from_slice(&secret);
    secret.fill(0);
    let sig_res = crate::pkg::ed25519_sign(&sk, &msg);
    sk.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    let sig = sig_res?;
    Ok(Value::Str(crate::pkg::hex_encode(&sig).into()))
}

/// `ed25519_verify(public_hex, msg, sig_hex)` — `true` when the 64-byte hex
/// signature verifies under a 32-byte hex public key. Malformed input is
/// never an error, just `false`.
fn n_ed25519_verify(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!(
            "ed25519_verify expects 3 arguments, got {}",
            args.len()
        ));
    }
    let pk_hex = match want_str(&args[0], "ed25519_verify") {
        Ok(s) => s,
        Err(_) => return Ok(Value::Bool(false)),
    };
    let msg = match want_b64_input(&args[1], "ed25519_verify") {
        Ok(m) => m,
        Err(_) => return Ok(Value::Bool(false)),
    };
    let sig_hex = match want_str(&args[2], "ed25519_verify") {
        Ok(s) => s,
        Err(_) => return Ok(Value::Bool(false)),
    };
    let (pk, sig) = match (
        want_hex_n(&pk_hex, 32, "ed25519_verify: public"),
        want_hex_n(&sig_hex, 64, "ed25519_verify: sig"),
    ) {
        (Ok(pk), Ok(sig)) => (pk, sig),
        _ => return Ok(Value::Bool(false)),
    };
    let mut pk_arr = [0u8; 32];
    pk_arr.copy_from_slice(&pk);
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&sig);
    Ok(Value::Bool(crate::verify_ed25519_with_os_hook(
        &pk_arr, &msg, &sig_arr,
    )))
}

/// `hmac_sha256(key, msg)` — RFC 2104 HMAC-SHA256 of the UTF-8 bytes of
/// `msg` under the UTF-8 bytes of `key`, lowercase hex. Keys longer than the
/// 64-byte block are pre-hashed, as the construction requires. Both arguments
/// may be strings or `bytes`.
fn n_hmac_sha256(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 4 {
        return Err(format!(
            "hmac_sha256 expects 2 to 4 arguments (key, msg, msg_off?, msg_len?), got {}",
            args.len()
        ));
    }
    let digest = collections::with_two_byte_slices(
        &args[0],
        None,
        None,
        &args[1],
        args.get(2),
        args.get(3),
        "hmac_sha256",
        |key, msg| {
            crate::budget::charge_active_budget_bytes(key.len().saturating_add(msg.len()))?;
            Ok(hmac_sha256_bytes(key, msg))
        },
    )?;
    Ok(Value::Str(crate::pkg::hex_encode(&digest).into()))
}

/// `hmac_sha256_bytes(key, msg, msg_off?, msg_len?)` — RFC 2104 HMAC-SHA256
/// returning 32 raw bytes (zero-copy over `string`, `bytes`, `iobuf`, `arena_slice`).
fn n_hmac_sha256_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 4 {
        return Err(format!(
            "hmac_sha256_bytes expects 2 to 4 arguments (key, msg, msg_off?, msg_len?), got {}",
            args.len()
        ));
    }
    let digest = collections::with_two_byte_slices(
        &args[0],
        None,
        None,
        &args[1],
        args.get(2),
        args.get(3),
        "hmac_sha256_bytes",
        |key, msg| {
            crate::budget::charge_active_budget_bytes(key.len().saturating_add(msg.len()))?;
            Ok(hmac_sha256_bytes(key, msg))
        },
    )?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(digest.to_vec())))
}

/// HMAC-SHA256 (RFC 2104) over a 64-byte block.
pub(crate) fn hmac_sha256_bytes(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&sha256_bytes(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha256_bytes(&inner);
    let mut outer = Vec::with_capacity(BLOCK + 32);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha256_bytes(&outer)
}

/// `hmac_sha512(key, msg, msg_off?, msg_len?)` — RFC 2104 HMAC-SHA512 over a 128-byte block, lowercase hex.
/// Both arguments may be strings, `bytes`, `iobuf`, or `arena_slice`.
fn n_hmac_sha512(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 4 {
        return Err(format!(
            "hmac_sha512 expects 2 to 4 arguments (key, msg, msg_off?, msg_len?), got {}",
            args.len()
        ));
    }
    let digest = collections::with_two_byte_slices(
        &args[0],
        None,
        None,
        &args[1],
        args.get(2),
        args.get(3),
        "hmac_sha512",
        |key, msg| {
            crate::budget::charge_active_budget_bytes(key.len().saturating_add(msg.len()))?;
            Ok(hmac_sha512_bytes(key, msg))
        },
    )?;
    Ok(Value::Str(crate::pkg::hex_encode(&digest).into()))
}

/// HMAC-SHA512 (RFC 2104) over a 128-byte block.
pub(crate) fn hmac_sha512_bytes(key: &[u8], msg: &[u8]) -> [u8; 64] {
    const BLOCK: usize = 128;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..64].copy_from_slice(&crate::pkg::sha512_bytes(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = crate::pkg::sha512_bytes(&inner);
    let mut outer = Vec::with_capacity(BLOCK + 64);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    let out = crate::pkg::sha512_bytes(&outer);
    k.fill(0);
    ipad.fill(0);
    opad.fill(0);
    inner.fill(0);
    outer.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    out
}

// ------------------------------------------------------ pbkdf2 / base64

/// `pbkdf2_sha256(password, salt, iterations)` — PBKDF2-HMAC-SHA256 (RFC
/// 8018) with a 32-byte derived key, returned as lowercase hex. The one
/// primitive user-password storage needs on top of `hmac_sha256`: iterated
/// HMAC slows brute-force attempts by `iterations`. The salt may be a string
/// or a bytes value; iterations are clamped to 1..=10_000_000 (a DoS guard —
/// the native would otherwise spin a host process indefinitely).
fn n_pbkdf2_sha256(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!(
            "pbkdf2_sha256 expects 3 arguments (password, salt, iterations), got {}",
            args.len()
        ));
    }
    let mut password = want_salt(&args[0], "pbkdf2_sha256")?;
    let salt = want_salt(&args[1], "pbkdf2_sha256")?;
    let iters = match &args[2] {
        Value::Int(i) if (1..=10_000_000).contains(i) => *i as u32,
        Value::Int(i) => {
            password.fill(0);
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            return Err(format!(
                "pbkdf2_sha256: iterations must be between 1 and 10000000, got {}",
                i
            ));
        }
        other => {
            password.fill(0);
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            return Err(format!(
                "pbkdf2_sha256 expects an int iteration count, found {}",
                crate::value::type_name(other)
            ));
        }
    };
    if let Err(err) = crate::budget::charge_active_budget_work((iters as i64) / 4) {
        password.fill(0);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        return Err(err);
    }
    let res = pbkdf2_sha256_bytes(&password, &salt, iters);
    password.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    let mut dk = res?;
    let hex = crate::pkg::hex_encode(&dk);
    dk.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    Ok(Value::Str(hex.into()))
}

fn want_salt(v: &Value, who: &str) -> Result<Vec<u8>, String> {
    match v {
        Value::Str(s) => Ok(s.as_bytes().to_vec()),
        Value::Bytes(b) => Ok(b.lock().unwrap().clone()),
        other => Err(format!(
            "{}: salt must be a string or bytes, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

/// PBKDF2 (RFC 8018) with HMAC-SHA256 as the PRF and dkLen = 32 — a single
/// block (block index 1), so no dkLen splitting logic is needed.
fn pbkdf2_sha256_bytes(password: &[u8], salt: &[u8], iterations: u32) -> Result<[u8; 32], String> {
    let mut block = Vec::with_capacity(salt.len() + 4);
    block.extend_from_slice(salt);
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256_bytes(password, &block);
    let mut out = u;
    for iter in 1..iterations {
        if (iter & 4095) == 0 {
            if let Some(msg) = crate::budget::active_wall_message() {
                block.fill(0);
                u.fill(0);
                out.fill(0);
                std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                return Err(msg);
            }
        }
        u = hmac_sha256_bytes(password, &u);
        for (o, b) in out.iter_mut().zip(u.iter()) {
            *o ^= *b;
        }
    }
    block.fill(0);
    u.fill(0);
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    Ok(out)
}

/// `chr(code)` — the one-character string for a Unicode code point.
/// Surrogates (U+D800..U+DFFF) and values above U+10FFFF are rejected.
fn n_chr(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let code = want_int(&one("chr", &args)?, "chr")?;
    if !(0..=0x10FFFF).contains(&code) {
        return Err(format!("chr: code point out of range: {}", code));
    }
    if (0xD800..=0xDFFF).contains(&code) {
        return Err(format!("chr: {} is a surrogate, not a character", code));
    }
    let c = char::from_u32(code as u32)
        .ok_or_else(|| format!("chr: {} is not a valid code point", code))?;
    Ok(Value::Str(crate::value::ThinArcStr::from_char(c)))
}

/// `ord(s)` — the code point of a one-character string.
fn n_ord(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let s = want_str(&one("ord", &args)?, "ord")?;
    let bytes = s.as_bytes();
    if bytes.len() == 1 && bytes[0] < 0x80 {
        return Ok(Value::Int(bytes[0] as i64));
    }
    let mut chars = s.chars();
    let first = chars
        .next()
        .ok_or_else(|| "ord: expected a one-character string, got an empty one".to_string())?;
    if chars.next().is_some() {
        return Err(format!(
            "ord: expected a one-character string, got {} characters",
            s.chars().count()
        ));
    }
    Ok(Value::Int(first as i64))
}

/// `secure_compare(a, b)` — timing-safe equality for two strings or two byte
/// values. `==` on digests short-circuits at the first differing byte, which
/// leaks how much of a guess was right; this touches every byte of the longer
/// input and folds the length difference into the same accumulator.
fn n_secure_compare(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "secure_compare expects 2 arguments, got {}",
            args.len()
        ));
    }
    collections::with_two_byte_slices(
        &args[0],
        None,
        None,
        &args[1],
        None,
        None,
        "secure_compare",
        |a, b| {
            crate::budget::charge_active_budget_bytes(a.len().max(b.len()))?;
            Ok(Value::Bool(secure_compare_bytes(a, b)))
        },
    )
}

fn n_constant_time_eq(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "constant_time_eq expects 2 arguments, got {}",
            args.len()
        ));
    }
    collections::with_two_byte_slices(
        &args[0],
        None,
        None,
        &args[1],
        None,
        None,
        "constant_time_eq",
        |a, b| {
            crate::budget::charge_active_budget_bytes(a.len().max(b.len()))?;
            Ok(Value::Bool(secure_compare_bytes(a, b)))
        },
    )
}

/// Constant-time byte-slice equality: runs over `max(a, b)` bytes with
/// 0-fill, folding the length difference into the accumulator, so neither
/// content nor (beyond coarse length) timing leaks. Every authentication-value
/// comparison (JWT tags, SCRAM server signatures, session MACs) must use this.
pub(crate) fn secure_compare_bytes(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u64;
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as u64;
    }
    diff == 0
}

/// Base64 (RFC 4648). The standard alphabet (+/) with padding, and the
/// URL-safe alphabet (-_) unpadded — the pair the web framework's JWT
/// helpers need. Accepts strings or bytes; `decode` returns bytes.
pub(crate) const B64_STD: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn want_b64_input(v: &Value, who: &str) -> Result<Vec<u8>, String> {
    match v {
        Value::Str(s) => Ok(s.as_bytes().to_vec()),
        Value::Bytes(b) => Ok(b.lock().unwrap().clone()),
        other => Err(format!(
            "{} expects a string or bytes, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

pub(crate) fn base64_encode_bytes(data: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[(n >> 18) as usize & 63] as char);
        out.push(alphabet[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

pub(crate) fn base64_decode_str(
    text: &str,
    alphabet: &[u8; 64],
    who: &str,
) -> Result<Vec<u8>, String> {
    // LIB-01: canonical padding only. Trailing '=' count must match the data
    // length (`AA==`, `AAA=`, never `AA===` or `AAAA====`), padding may only
    // appear at the end, and the unused low bits of the final quantum must be
    // zero (so `AB==` is rejected instead of decoding to the same byte as
    // `AA==`). Unpadded input is still accepted when its length is canonical
    // (mod 4 != 1).
    let core = text.trim_end_matches('=');
    let pad_count = text.len() - core.len();
    if text[..core.len()].contains('=') {
        return Err(format!("{}: misplaced '=' padding", who));
    }
    if core.len() % 4 == 1 {
        return Err(format!(
            "{}: invalid base64 length {} (a quantum cannot encode a byte)",
            who,
            core.len()
        ));
    }
    if pad_count > 0 {
        let expected = (4 - (core.len() % 4)) % 4;
        if expected == 0 || pad_count != expected {
            return Err(format!(
                "{}: non-canonical '=' padding ({} trailing '=', expected {})",
                who, pad_count, expected
            ));
        }
    }
    let mut out = Vec::with_capacity(core.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for ch in core.bytes() {
        let v = match alphabet.iter().position(|&a| a == ch) {
            Some(i) => i as u32,
            None => {
                return Err(format!(
                    "{}: invalid base64 character '{}'",
                    who, ch as char
                ));
            }
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits > 0 && (acc & ((1u32 << bits) - 1)) != 0 {
        return Err(format!(
            "{}: non-canonical trailing bits in the final quantum",
            who
        ));
    }
    Ok(out)
}

fn n_base64_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base64_encode expects 1 argument, got {}",
            args.len()
        ));
    }
    let data = want_b64_input(&args[0], "base64_encode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    Ok(Value::Str(base64_encode_bytes(&data, B64_STD, true).into()))
}

fn n_base64_url_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base64_url_encode expects 1 argument, got {}",
            args.len()
        ));
    }
    let data = want_b64_input(&args[0], "base64_url_encode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    Ok(Value::Str(
        base64_encode_bytes(&data, B64_URL, false).into(),
    ))
}

fn n_base64_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base64_decode expects 1 argument, got {}",
            args.len()
        ));
    }
    let text = want_str(&args[0], "base64_decode")?;
    crate::budget::charge_active_budget_bytes(text.len())?;
    let data = base64_decode_str(&text, B64_STD, "base64_decode")?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(data)))
}

fn n_base64_url_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base64_url_decode expects 1 argument, got {}",
            args.len()
        ));
    }
    let text = want_str(&args[0], "base64_url_decode")?;
    crate::budget::charge_active_budget_bytes(text.len())?;
    let data = base64_decode_str(&text, B64_URL, "base64_url_decode")?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(data)))
}

// ------------------------------------------------------------------ hex/base32

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const B32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// `hex_encode(data)` — lowercase hex, two digits per byte. Accepts a string
/// (its UTF-8 bytes) or a bytes value.
fn n_hex_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("hex_encode expects 1 argument, got {}", args.len()));
    }
    let data = want_b64_input(&args[0], "hex_encode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    let mut out = String::with_capacity(data.len() * 2);
    for b in &data {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    Ok(Value::Str(out.into()))
}

/// `hex_decode(text)` — bytes. Rejects odd lengths and non-hex characters.
fn n_hex_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("hex_decode expects 1 argument, got {}", args.len()));
    }
    let text = want_str(&args[0], "hex_decode")?;
    crate::budget::charge_active_budget_bytes(text.len())?;
    let bytes = text.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(format!("hex_decode: odd length ({})", bytes.len()));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_val(bytes[i])
            .ok_or_else(|| format!("hex_decode: '{}' is not a hex digit", bytes[i] as char))?;
        let lo = hex_val(bytes[i + 1])
            .ok_or_else(|| format!("hex_decode: '{}' is not a hex digit", bytes[i + 1] as char))?;
        out.push(hi * 16 + lo);
        i += 2;
    }
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `base32_encode(data)` — RFC 4648 standard alphabet, padded. Accepts a
/// string or bytes.
fn n_base32_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base32_encode expects 1 argument, got {}",
            args.len()
        ));
    }
    let data = want_b64_input(&args[0], "base32_encode")?;
    let mut out = String::with_capacity(data.len().div_ceil(5) * 8);
    for chunk in data.chunks(5) {
        // Pack up to 5 bytes into a 40-bit buffer, then emit eight 5-bit
        // groups, padding the tail per the RFC 4648 table.
        let mut buf = [0u8; 5];
        buf[..chunk.len()].copy_from_slice(chunk);
        let bits: u64 = (buf[0] as u64) << 32
            | (buf[1] as u64) << 24
            | (buf[2] as u64) << 16
            | (buf[3] as u64) << 8
            | (buf[4] as u64);
        let keep = match chunk.len() {
            1 => 2,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => 8,
        };
        for k in 0..8 {
            if k < keep {
                let v = ((bits >> (35 - 5 * k)) & 0x1f) as usize;
                out.push(B32_ALPHABET[v] as char);
            } else {
                out.push('=');
            }
        }
    }
    Ok(Value::Str(out.into()))
}

/// `base32_decode(text)` — bytes. Rejects bad lengths and non-alphabet
/// characters (padding optional but must be trailing).
fn n_base32_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "base32_decode expects 1 argument, got {}",
            args.len()
        ));
    }
    let text = want_str(&args[0], "base32_decode")?;
    let raw = text.as_bytes();
    if raw.is_empty() {
        return Ok(Value::Bytes(crate::value::new_acyclic_ref(Vec::new())));
    }
    if raw.len() % 8 != 0 {
        return Err(format!(
            "base32_decode: length {} is not a multiple of 8",
            raw.len()
        ));
    }
    // LIB-01: padding must be a contiguous trailing run whose count matches
    // the data length, and the unused low bits of the final 5-bit group must
    // be zero.
    let core_len = raw.iter().position(|&b| b == b'=').unwrap_or(raw.len());
    if raw[core_len..].iter().any(|&b| b != b'=') {
        return Err("base32_decode: '=' padding may only appear at the end".to_string());
    }
    let pad_count = raw.len() - core_len;
    let expected_pad = (8 - (core_len % 8)) % 8;
    if pad_count != expected_pad {
        return Err(format!(
            "base32_decode: non-canonical padding ({} trailing '=', expected {})",
            pad_count, expected_pad
        ));
    }
    if matches!(core_len % 8, 1 | 3 | 6) {
        return Err(format!(
            "base32_decode: invalid data length {} for a base32 quantum",
            core_len
        ));
    }
    let mut out = Vec::with_capacity(core_len / 8 * 5 + 5);
    let mut bits: u64 = 0;
    let mut nbits = 0u32;
    for &b in &raw[..core_len] {
        let v = b32_val(b)
            .ok_or_else(|| format!("base32_decode: '{}' is not a base32 character", b as char))?;
        bits = (bits << 5) | v as u64;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    if nbits > 0 && (bits & ((1u64 << nbits) - 1)) != 0 {
        return Err("base32_decode: non-canonical trailing bits in the final quantum".to_string());
    }
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

fn b32_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'2'..=b'7' => Some(b - b'2' + 26),
        _ => None,
    }
}

// ------------------------------------------------------------- conversions

fn n_int(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("int", &args)?;
    match v {
        Value::Int(i) => Ok(Value::Int(i)),
        Value::Float(f) => {
            if f.is_nan() {
                return Err("int(): cannot convert NaN to integer".into());
            }
            if !f.is_finite() || f >= 9223372036854775808.0 || f < -9223372036854775808.0 {
                return Err(format!("int(): float {} is out of integer range", f));
            }
            Ok(Value::Int(f.trunc() as i64))
        }
        Value::Bool(b) => Ok(Value::Int(if b { 1 } else { 0 })),
        Value::Str(s) => s
            .trim()
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| format!("int('{}'): not an integer", s)),
        other => Err(format!(
            "int expects a number, bool, or string, found {}",
            crate::value::type_name(&other)
        )),
    }
}

fn n_float(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("float", &args)?;
    match v {
        Value::Int(i) => Ok(Value::Float(i as f64)),
        Value::Float(f) => Ok(Value::Float(f)),
        Value::Bool(b) => Ok(Value::Float(if b { 1.0 } else { 0.0 })),
        Value::Str(s) => s
            .trim()
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| format!("float('{}'): not a number", s)),
        other => Err(format!(
            "float expects a number, bool, or string, found {}",
            crate::value::type_name(&other)
        )),
    }
}

/// Immutable decimal spellings of the small non-negative integers 0..=1023.
///
/// `string()` is called once per iteration in the string-keyed-map workload
/// (`"k" + string(r % 64)`), where `display_value` would otherwise allocate a
/// fresh `String` and a fresh `Arc<str>` on every call. This table is a
/// **value cache, not an authority cache**: it holds no function pointers, no
/// `sandbox_armed()` state, no capability/policy data and no per-engine state,
/// so it is identical under `run --sandbox`, `exec --sandbox`, tree, VM and
/// AOT. It is never mutated after initialisation and exposes no script-visible
/// iteration order. `ref_id` deliberately excludes `Value::Str`, so sharing an
/// `Arc<str>` cannot perturb `display_value`'s cycle detection.
///
/// Only in-range `Value::Int` values take the fast path. Every other input —
/// negative integers, large integers, floats, strings, containers — falls
/// through to the identical `i.to_string()` / `display_value` spelling, so
/// error text, display formatting and Float formatting are byte-identical.
const SMALL_INT_STRINGS_LEN: usize = 1024;
static SMALL_INT_STRINGS: OnceLock<[crate::value::ThinArcStr; SMALL_INT_STRINGS_LEN]> =
    OnceLock::new();

/// Decimal spelling of an `i64`, allocation-free for 0..=1023.
///
/// This is the SINGLE authority shared by the `string` builtin and the VM's
/// inlined `Call string` fast path (`src/vm/mod.rs`), which otherwise bypasses
/// `n_string` and would silently miss the cache. No engine gets a different
/// spelling, and no function pointer / sandbox / capability state is cached.
pub(crate) fn int_to_string_value(i: i64) -> crate::value::ThinArcStr {
    if let Ok(idx) = usize::try_from(i) {
        if idx < SMALL_INT_STRINGS_LEN {
            let table = SMALL_INT_STRINGS.get_or_init(|| {
                std::array::from_fn(|n| crate::value::ThinArcStr::from(n.to_string()))
            });
            return table[idx].clone();
        }
    }
    crate::value::ThinArcStr::from(i.to_string())
}

fn n_string(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("string", &args)?;
    match &v {
        Value::Int(i) => return Ok(Value::Str(int_to_string_value(*i))),
        // VAL-01: converting Bytes to a string must not yield the debug
        // placeholder `<bytes len=N>`. Valid UTF-8 becomes the real text;
        // binary data must be encoded explicitly (hex/base64) instead of being
        // silently mangled into a length string.
        Value::Bytes(b) => {
            let bytes = b.lock().unwrap();
            return match std::str::from_utf8(bytes.as_slice()) {
                Ok(s) => Ok(Value::Str(s.to_string().into())),
                Err(_) => Err(
                    "string(bytes): value is not valid UTF-8; use hex_encode(...) or base64_encode(...) for binary data"
                        .to_string(),
                ),
            };
        }
        _ => {}
    }
    Ok(Value::Str(crate::value::display_value(&v).into()))
}

/// The integer operand of a bitwise native.
fn bit_int(v: &Value, who: &str) -> Result<i64, String> {
    match v {
        Value::Int(i) => Ok(*i),
        other => Err(format!(
            "{} expects int operands, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

fn bit_binop(name: &str, args: &[Value], f: impl Fn(i64, i64) -> i64) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("{} expects 2 arguments, got {}", name, args.len()));
    }
    let a = bit_int(&args[0], name)?;
    let b = bit_int(&args[1], name)?;
    Ok(Value::Int(f(a, b)))
}

// `a & b` and friends are desugared to these by the parser, so the semantics
// live in one place instead of in each engine.
fn n_bit_and(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    bit_binop("bit_and", &args, |a, b| a & b)
}

fn n_bit_or(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    bit_binop("bit_or", &args, |a, b| a | b)
}

fn n_bit_xor(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    bit_binop("bit_xor", &args, |a, b| a ^ b)
}

/// `a << b`. A shift of 0..=63 is defined; anything else is an error rather
/// than Rust's panic (debug) / wrap (release) on an out-of-range shift.
fn n_shl(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("shl expects 2 arguments, got {}", args.len()));
    }
    let a = bit_int(&args[0], "shl")?;
    let b = bit_int(&args[1], "shl")?;
    let shift = u32::try_from(b)
        .ok()
        .filter(|s| *s < 64)
        .ok_or_else(|| format!("shl: shift amount {} is out of range (0..63)", b))?;
    Ok(Value::Int(a.wrapping_shl(shift)))
}

/// `a >> b`, arithmetic (sign-preserving) shift.
fn n_shr(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!("shr expects 2 arguments, got {}", args.len()));
    }
    let a = bit_int(&args[0], "shr")?;
    let b = bit_int(&args[1], "shr")?;
    let shift = u32::try_from(b)
        .ok()
        .filter(|s| *s < 64)
        .ok_or_else(|| format!("shr: shift amount {} is out of range (0..63)", b))?;
    Ok(Value::Int(a.wrapping_shr(shift)))
}

fn n_bool(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("bool", &args)?;
    match &v {
        // V1: `string as bool` / `bool(string)` must never use truthiness (where
        // `"false"` would evaluate to `true` and bypass auth/flag checks). Parse
        // strictly `"true"` / `"false"` (case-insensitive, trimmed) and fail closed
        // on any other string with an actionable hint.
        Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!(
                "bool: cannot convert string '{}' to bool (expected \"true\" or \"false\"; use len(s) > 0 to test non-empty string)",
                s.as_ref()
            )),
        },
        _ => Ok(Value::Bool(crate::value::truthy(&v))),
    }
}

/// `log_escape(s)` — escape newlines, carriage returns, ESC, C0/C1 control
/// bytes, Unicode line/paragraph separators, and BiDi override/isolate
/// characters so untrusted strings cannot forge log lines or inject terminal
/// escape sequences (`V4`).
fn n_log_escape(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("log_escape", &args)?;
    let s = match v {
        Value::Str(s) => s,
        other => {
            return Err(format!(
                "log_escape expects a string, found {}",
                crate::value::type_name(&other)
            ));
        }
    };
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x1b' => out.push_str("\\x1b"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                use std::fmt::Write;
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if (0x80..=0x9f).contains(&(c as u32))
                || c == '\u{2028}'
                || c == '\u{2029}'
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c) =>
            {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    Ok(Value::Str(out.into()))
}

/// `ansi_strip(s)` — remove ANSI/VT100 terminal escape sequences (CSI, 8-bit
/// CSI, OSC, and 2-byte ESC sequences) plus stray ESC bytes (`V4`).
fn n_ansi_strip(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("ansi_strip", &args)?;
    let s = match v {
        Value::Str(s) => s,
        other => {
            return Err(format!(
                "ansi_strip expects a string, found {}",
                crate::value::type_name(&other)
            ));
        }
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ <param 0x30..=0x3F>* <interm 0x20..=0x2F>* <final 0x40..=0x7E>
                    i += 1;
                    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x40..=0x7e => {
                    // 2-byte ESC sequence (e.g. ESC c reset)
                    i += 1;
                }
                _ => {}
            }
            continue;
        }
        // 8-bit C1 CSI (`U+009B` = UTF-8 `0xC2 0x9B`).
        if b == 0xc2 && i + 1 < bytes.len() && bytes[i + 1] == 0x9b {
            i += 2;
            while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    let clean = String::from_utf8(out)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok(Value::Str(clean.into()))
}

/// `is_failure(v)` — is this a `none` or an `err`?
///
/// This is the predicate the `?` operator lowers to: `x?` becomes
/// `if (is_failure(v)) { return v; } v.unwrap()`. It is a normal builtin rather
/// than a hidden helper so the check is usable directly.
fn n_is_failure(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("is_failure", &args)?;
    match v {
        Value::Option(o) => Ok(Value::Bool(o.is_none())),
        Value::Result(r) => Ok(Value::Bool(r.is_err())),
        other => Err(format!(
            "is_failure expects an option or a result, found {}",
            crate::value::type_name(&other)
        )),
    }
}

fn n_type_of(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("type_of", &args)?;
    // LB-22: return the runtime class name for class instances so scripts can
    // inspect and dispatch on user-defined types across all engines.
    let name: std::borrow::Cow<'_, str> = match &v {
        Value::Instance(inst) => std::borrow::Cow::Owned(inst.lock().unwrap().class.name.clone()),
        Value::VInstance(inst) => {
            std::borrow::Cow::Owned(crate::value::lock_ref(inst).class.name.clone())
        }
        Value::CInstance(inst) => std::borrow::Cow::Owned(inst.lock().unwrap().class.name.clone()),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            let has_sign = guard.find_str("sign").is_some();
            let has_limbs = guard.find_str("limbs").is_some();
            let has_display = guard.find_str("__display__").is_some();
            if has_sign && has_limbs && has_display {
                std::borrow::Cow::Borrowed("bigint")
            } else {
                std::borrow::Cow::Borrowed("map")
            }
        }
        other => std::borrow::Cow::Borrowed(crate::value::type_name(other)),
    };
    Ok(Value::Str(name.as_ref().into()))
}

/// `gc_collect()` — run one cycle-collection pass; returns the cells swept.
fn n_gc_collect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("gc_collect", &args, 0)?;
    // A mark-sweep reads each cell's strong count and then walks its children;
    // another thread that is *running* can move a value between those steps and
    // make a live cell look like garbage (audit A-4). Collect only when the
    // caller is the only thread executing Spid3r code: tasks parked in
    // recv/join/mutex/sleep cannot mutate anything, so they do not block it.
    // R9-7: allow a tiny (<= 5 ms) teardown yield window so a task that is in
    // its final microseconds of exiting does not cause a spurious refusal,
    // while genuinely active worker tasks still fail promptly.
    if !crate::sched::gc_quiescent() {
        for _ in 0..5 {
            std::thread::yield_now();
            if crate::sched::gc_quiescent() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            if crate::sched::gc_quiescent() {
                break;
            }
        }
    }
    if !crate::sched::gc_quiescent() {
        return Err(format!(
            "gc_collect: {} other thread(s) are running; join or finish them before collecting",
            crate::sched::active_threads().saturating_sub(1)
        ));
    }
    #[cfg(feature = "native")]
    crate::native::rt::aot_sweep_if_rooted();
    Ok(Value::Int(crate::value::gc::collect() as i64))
}

/// `gc_live_cells()` — number of currently-live tracked container cells.
fn n_gc_live_cells(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("gc_live_cells", &args, 0)?;
    Ok(Value::Int(crate::value::gc::live_cells() as i64))
}

/// `gc_stats()` — YamGC 3.0 generational, STW, card-table, and SATB counters.
fn n_gc_stats(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("gc_stats", &args, 0)?;
    let st = crate::value::gc::stats();
    let live = crate::value::gc::live_cells();
    let entries = vec![
        (
            crate::value::MapKey::Str("minor_collections".into()),
            Value::Int(st.minor_collections as i64),
        ),
        (
            crate::value::MapKey::Str("full_collections".into()),
            Value::Int(st.full_collections as i64),
        ),
        (
            crate::value::MapKey::Str("last_minor_us".into()),
            Value::Int(st.last_minor_us as i64),
        ),
        (
            crate::value::MapKey::Str("max_minor_us".into()),
            Value::Int(st.max_minor_us as i64),
        ),
        (
            crate::value::MapKey::Str("last_full_us".into()),
            Value::Int(st.last_full_us as i64),
        ),
        (
            crate::value::MapKey::Str("max_full_us".into()),
            Value::Int(st.max_full_us as i64),
        ),
        (
            crate::value::MapKey::Str("last_stw_us".into()),
            Value::Int(st.last_stw_us as i64),
        ),
        (
            crate::value::MapKey::Str("max_stw_us".into()),
            Value::Int(st.max_stw_us as i64),
        ),
        (
            crate::value::MapKey::Str("nursery_cells".into()),
            Value::Int(st.nursery_cells as i64),
        ),
        (
            crate::value::MapKey::Str("tenured_cells".into()),
            Value::Int(st.tenured_cells as i64),
        ),
        (
            crate::value::MapKey::Str("live_cells".into()),
            Value::Int(live as i64),
        ),
        (
            crate::value::MapKey::Str("dirty_cards".into()),
            Value::Int(st.dirty_cards as i64),
        ),
        (
            crate::value::MapKey::Str("total_card_marks".into()),
            Value::Int(st.total_card_marks as i64),
        ),
        (
            crate::value::MapKey::Str("concurrent_marks".into()),
            Value::Int(st.concurrent_marks as i64),
        ),
        (
            crate::value::MapKey::Str("incremental_sweeps".into()),
            Value::Int(st.incremental_sweeps as i64),
        ),
    ];
    let m = crate::value::new_acyclic_ref(collections::MapData::from_entries(entries));
    Ok(Value::Map(m))
}

/// `iobuf(cap)` — allocate an off-heap Zero-GC `IoBuf` outside YamGC (`P5-4`).
fn n_iobuf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("iobuf", &args, 1)?;
    let cap = match args[0] {
        Value::Int(n) if (0..=256 * 1024 * 1024).contains(&n) => n as usize,
        Value::Int(n) => return Err(format!("iobuf: invalid capacity {}", n)),
        ref other => {
            return Err(format!(
                "iobuf expects int capacity, got {}",
                crate::value::type_name(other)
            ))
        }
    };
    let buf = crate::value::IoBufData::with_capacity(cap)?;
    Ok(Value::IoBuf(std::sync::Arc::new(buf)))
}

/// `arena_slice(cap)` — allocate a request-scoped Zero-GC off-heap `ArenaSlice` (`P5-4`).
fn n_arena_slice(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("arena_slice", &args, 1)?;
    let cap = match args[0] {
        Value::Int(n) if (0..=256 * 1024 * 1024).contains(&n) => n as usize,
        Value::Int(n) => return Err(format!("arena_slice: invalid capacity {}", n)),
        ref other => {
            return Err(format!(
                "arena_slice expects int capacity, got {}",
                crate::value::type_name(other)
            ))
        }
    };
    let buf = std::sync::Arc::new(crate::value::IoBufData::with_capacity(cap)?);
    Ok(Value::ArenaSlice(std::sync::Arc::new(
        crate::value::ArenaSliceData {
            buf,
            offset: 0,
            len: cap,
        },
    )))
}

// ------------------------------------------------------------------ random

thread_local! {
    /// 0 means "unseeded": the first use on this thread derives a seed from the
    /// clock, a stack address and the thread id. That mix is enough to make the
    /// stream differ across runs and threads, and it is **not** OS entropy - the
    /// output function is invertible, so a few observed values reveal the rest of
    /// the stream. This generator backs the general-purpose sampling helpers
    /// (`random_float`/`random_normal` and the stdlib shuffle helpers) only;
    /// `random_int` and `random_bytes` both read the OS CSPRNG
    /// (`src/stdlib/entropy.rs`).
    static RNG: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn next_random() -> u64 {
    RNG.with(|r| {
        let mut x = r.get();
        if x == 0 {
            let stack_addr = &x as *const _ as u64;
            let tid_hash = format!("{:?}", std::thread::current().id())
                .bytes()
                .fold(0x2545F4914F6CDD1Du64, |acc, b| {
                    acc ^ (b as u64).wrapping_mul(0x100000001B3)
                });
            x = (crate::sched::now_ms() as u64)
                ^ stack_addr.wrapping_mul(0x9E3779B97F4A7C15)
                ^ tid_hash;
            if x == 0 {
                x = 0x9E3779B97F4A7C15;
            }
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        r.set(x);
        x
    })
}

/// Draw a uniformly random `u64` from the OS CSPRNG (LIB-06).
fn secure_random_u64() -> Result<u64, String> {
    let mut buf = [0u8; 8];
    entropy::fill_random(&mut buf).map_err(|e| format!("random_int: {}", e))?;
    Ok(u64::from_le_bytes(buf))
}

fn n_random_int(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "random_int expects 2 arguments, got {}",
            args.len()
        ));
    }
    let lo = match args[0] {
        Value::Int(i) => i,
        ref other => {
            return Err(format!(
                "random_int expects ints, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let hi = match args[1] {
        Value::Int(i) => i,
        ref other => {
            return Err(format!(
                "random_int expects ints, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    if hi < lo {
        return Err("random_int: high bound is below the low bound".to_string());
    }
    // Span math in u128: the previous `(hi - lo + 1) as u64` overflowed and
    // panicked on wide ranges (e.g. the full i64 span).
    let span: u128 = ((hi as i128) - (lo as i128) + 1) as u128;
    let r: u128 = if span <= u128::from(u64::MAX) {
        let s = span as u64;
        // LIB-06: `random_int` is CSPRNG-backed (PHP's `random_int` contract).
        // Rejection sampling removes modulo bias: accept only values below the
        // largest multiple of `s` that fits in a u64, so every residue occurs
        // the same number of times.
        let zone = u64::MAX - (u64::MAX % s);
        loop {
            let x = secure_random_u64()?;
            if x < zone {
                break u128::from(x % s);
            }
        }
    } else {
        // Full i64 range (2^64 values): every u64 is uniform over it.
        u128::from(secure_random_u64()?)
    };
    Ok(Value::Int(((lo as i128) + (r as i128)) as i64))
}

// -------------------------------------------------------------------- JSON

/// Pure allocation hint for the JSON writer's output buffer, derived from the
/// top-level container only. It cannot change the emitted bytes, the error
/// text, the error phase, trailing-character validation or the depth guard.
/// Unlike a thread-local "last length" hint this keeps ZERO process-global
/// mutable state, so the writer stays identical under --sandbox, across
/// engines and across spawned tasks. The cap prevents a script-controlled
/// huge container from forcing an oversized eager allocation.
#[inline]
fn json_write_capacity(v: &Value) -> usize {
    let n = match v {
        Value::List(d) | Value::VecDyn(d) => crate::value::with_ref(d, |g| g.len()),
        Value::Map(m) => crate::value::with_ref(m, |g| g.len()),
        _ => 0,
    };
    n.saturating_mul(64).min(1 << 20)
}

const JSON_SCRATCH_CAP_BYTES: usize = 64 * 1024;

thread_local! {
    static JSON_WRITE_BUF: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Shrink an oversized thread-local JSON write buffer back down after a burst (`P6-4`).
#[inline]
fn cap_json_scratch(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > JSON_SCRATCH_CAP_BYTES {
        *buf = Vec::with_capacity(4096);
    }
}

/// Trim this worker's pooled JSON serialization buffer (`P6-4`).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn trim_json_scratch_buf() {
    let _ = JSON_WRITE_BUF.try_with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
    });
}

fn n_json_parse(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("json_parse expects 1 argument, got {}", args.len()));
    }
    match &args[0] {
        Value::Str(s) => {
            crate::budget::charge_active_budget_bytes(s.len())?;
            json_parse_str(s.as_ref())
        }
        other => Err(format!(
            "json_parse expects string, found {}",
            crate::value::type_name(other)
        )),
    }
}

/// FMT-01: budget-checked JSON output buffer. The active step budget is
/// charged in 64 KiB chunks *before* bytes are appended, so a budgeted run
/// cannot allocate a huge JSON document and only be rejected after
/// serialization completes. The caller's existing prefix bytes (for
/// `json_append_bytes`) are not re-charged.
const JSON_BUDGET_CHUNK: usize = 64 * 1024;

struct JsonOut<'a> {
    buf: &'a mut Vec<u8>,
    start_len: usize,
    charged: usize,
}

impl<'a> JsonOut<'a> {
    fn new(buf: &'a mut Vec<u8>) -> Self {
        let start_len = buf.len();
        JsonOut {
            buf,
            start_len,
            charged: 0,
        }
    }

    #[inline]
    fn written(&self) -> usize {
        self.buf.len().saturating_sub(self.start_len)
    }

    #[inline]
    fn charge_for(&mut self, add: usize) -> Result<(), String> {
        let projected = self.written().saturating_add(add);
        if projected >= self.charged.saturating_add(JSON_BUDGET_CHUNK) {
            let delta = projected.saturating_sub(self.charged);
            crate::budget::charge_active_budget_bytes(delta)?;
            self.charged = projected;
        }
        Ok(())
    }

    #[inline]
    fn push(&mut self, b: u8) -> Result<(), String> {
        self.charge_for(1)?;
        self.buf.push(b);
        Ok(())
    }

    #[inline]
    fn extend_from_slice(&mut self, s: &[u8]) -> Result<(), String> {
        self.charge_for(s.len())?;
        self.buf.extend_from_slice(s);
        Ok(())
    }

    #[inline]
    fn reserve(&mut self, n: usize) {
        self.buf.reserve(n);
    }

    fn finish(self) -> Result<(), String> {
        let rem = self.written().saturating_sub(self.charged);
        if rem >= crate::budget::BUDGET_BYTES_PER_STEP {
            crate::budget::charge_active_budget_bytes(rem)?;
        }
        Ok(())
    }
}

/// Append serialized JSON for `v` directly onto the end of `out` without
/// clearing existing prefix bytes (used by fused HTTP JSON response writers).
pub fn json_append_bytes(v: &Value, out: &mut Vec<u8>) -> Result<(), String> {
    let est = json_write_capacity(v);
    out.reserve(est);
    let mut jout = JsonOut::new(out);
    write_json(v, &mut jout, 0)?;
    jout.finish()
}

/// Serialize `v` directly into caller-owned reusable byte buffer `out`.
pub fn json_write_into_bytes(v: &Value, out: &mut Vec<u8>) -> Result<(), String> {
    let est = json_write_capacity(v);
    out.clear();
    out.reserve(est);
    let mut jout = JsonOut::new(out);
    write_json(v, &mut jout, 0)?;
    jout.finish()
}

/// Serialize `v` directly into a reusable thread-local `Vec<u8>` buffer and
/// allocate the returned `ThinArcStr` once without an intermediate `String`.
pub fn json_write_arc(v: &Value) -> Result<crate::value::ThinArcStr, String> {
    JSON_WRITE_BUF.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            let res = json_write_into_bytes(v, &mut buf).and_then(|()| {
                std::str::from_utf8(&buf)
                    .map(crate::value::ThinArcStr::from)
                    .map_err(|_| "json_write: invalid UTF-8 output".to_string())
            });
            cap_json_scratch(&mut buf);
            res
        } else {
            let mut out = Vec::with_capacity(json_write_capacity(v));
            let mut jout = JsonOut::new(&mut out);
            write_json(v, &mut jout, 0)?;
            jout.finish()?;
            let s = String::from_utf8(out)
                .map_err(|_| "json_write: invalid UTF-8 output".to_string())?;
            Ok(crate::value::ThinArcStr::from(s))
        }
    })
}

fn n_json_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "json_write expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    if args.len() == 1 {
        return Ok(Value::Str(json_write_arc(&args[0])?));
    }
    // LB-27: optional 2nd argument for pretty printing and/or non-finite float handling.
    let mut indent: usize = 0;
    let mut allow_nan = false;
    match &args[1] {
        Value::Null => {}
        Value::Bool(b) => {
            if *b {
                indent = 2;
            }
        }
        Value::Int(n) if (0..=16).contains(n) => indent = *n as usize,
        Value::Int(n) => {
            return Err(format!(
                "json_write: indent must be between 0 and 16, got {}",
                n
            ))
        }
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            for (k, v) in guard.iter_entries() {
                match k.display().as_str() {
                    "indent" => match v {
                        Value::Null => {}
                        Value::Bool(b) => indent = if *b { 2 } else { 0 },
                        Value::Int(n) if (0..=16).contains(n) => indent = *n as usize,
                        Value::Int(n) => {
                            return Err(format!(
                                "json_write: opts['indent'] must be between 0 and 16, got {}",
                                n
                            ))
                        }
                        other => {
                            return Err(format!(
                                "json_write: opts['indent'] must be an int or bool, found {}",
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    "pretty" => match v {
                        Value::Bool(b) => {
                            if *b && indent == 0 {
                                indent = 2;
                            } else if !*b {
                                indent = 0;
                            }
                        }
                        other => {
                            return Err(format!(
                                "json_write: opts['pretty'] must be a bool, found {}",
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    "allow_nan" => match v {
                        Value::Bool(b) => allow_nan = *b,
                        other => {
                            return Err(format!(
                                "json_write: opts['allow_nan'] must be a bool, found {}",
                                crate::value::type_name(other)
                            ))
                        }
                    },
                    other => {
                        return Err(format!("json_write: unknown option '{}'", other));
                    }
                }
            }
        }
        other => {
            return Err(format!(
                "json_write expects an indent int, bool, or options map as 2nd argument, found {}",
                crate::value::type_name(other)
            ))
        }
    }
    if indent == 0 && !allow_nan {
        return Ok(Value::Str(json_write_arc(&args[0])?));
    }
    let est = json_write_capacity(&args[0]).saturating_mul(2);
    let mut out = Vec::with_capacity(est);
    {
        let mut jout = JsonOut::new(&mut out);
        write_json_pretty(&args[0], &mut jout, 0, indent, allow_nan)?;
        jout.finish()?;
    }
    let s = String::from_utf8(out).map_err(|_| "json_write: invalid UTF-8 output".to_string())?;
    Ok(Value::Str(s.into()))
}

fn push_json_indent(out: &mut JsonOut<'_>, lvl: usize, indent: usize) -> Result<(), String> {
    if indent > 0 {
        out.push(b'\n')?;
        for _ in 0..(lvl * indent) {
            out.push(b' ')?;
        }
    }
    Ok(())
}

fn write_json_pretty(
    v: &Value,
    out: &mut JsonOut<'_>,
    depth: usize,
    indent: usize,
    allow_nan: bool,
) -> Result<(), String> {
    if depth > JSON_MAX_DEPTH {
        return Err(json_cycle_err());
    }
    match v {
        Value::Null => out.extend_from_slice(b"null")?,
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" })?,
        Value::Int(i) => push_i64_decimal(*i, out)?,
        Value::Float(f) => {
            if f.is_finite() {
                let s = format!("{:?}", f);
                out.extend_from_slice(s.as_bytes())?;
            } else if allow_nan {
                out.extend_from_slice(b"null")?;
            } else {
                return Err(format!(
                    "json_write: float {} cannot be written as JSON (non-finite)",
                    f
                ));
            }
        }
        Value::Str(s) => write_json_str(s, out)?,
        Value::List(d) | Value::VecDyn(d) => {
            let items = d.lock().unwrap().clone_items();
            if items.is_empty() {
                out.extend_from_slice(b"[]")?;
                return Ok(());
            }
            out.push(b'[')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',')?;
                }
                push_json_indent(out, depth + 1, indent)?;
                write_json_pretty(item, out, depth + 1, indent, allow_nan)?;
            }
            push_json_indent(out, depth, indent)?;
            out.push(b']')?;
        }
        Value::Map(d) => {
            let entries = d.lock().unwrap().clone_entries();
            if entries.is_empty() {
                out.extend_from_slice(b"{}")?;
                return Ok(());
            }
            out.push(b'{')?;
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',')?;
                }
                push_json_indent(out, depth + 1, indent)?;
                write_json_key(k, out)?;
                if indent > 0 {
                    out.extend_from_slice(b": ")?;
                } else {
                    out.push(b':')?;
                }
                write_json_pretty(val, out, depth + 1, indent, allow_nan)?;
            }
            push_json_indent(out, depth, indent)?;
            out.push(b'}')?;
        }
        Value::Option(o) => match o {
            Some(inner) => write_json_pretty(&inner.0, out, depth + 1, indent, allow_nan)?,
            None => out.extend_from_slice(b"null")?,
        },
        other => {
            return Err(format!(
                "json_write: {} cannot be written as JSON",
                crate::value::type_name(other)
            ))
        }
    }
    Ok(())
}

/// Host-code JSON writer over the same `write_json` the builtin uses.
pub fn json_write_text(v: &Value) -> Result<String, String> {
    JSON_WRITE_BUF.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            buf.reserve(json_write_capacity(v));
            let res = (|| {
                let mut jout = JsonOut::new(&mut buf);
                write_json(v, &mut jout, 0)?;
                jout.finish()?;
                std::str::from_utf8(&buf)
                    .map(str::to_string)
                    .map_err(|_| "json_write: invalid UTF-8 output".to_string())
            })();
            cap_json_scratch(&mut buf);
            res
        } else {
            let mut out = Vec::with_capacity(json_write_capacity(v));
            {
                let mut jout = JsonOut::new(&mut out);
                write_json(v, &mut jout, 0)?;
                jout.finish()?;
            }
            String::from_utf8(out).map_err(|_| "json_write: invalid UTF-8 output".to_string())
        }
    })
}

/// Text → JSON `Value`, for host code that speaks JSON over a wire (the LSP
/// server, the management agent) rather than through a `json_parse` builtin
/// call. Same parser, same errors, same depth guard — one implementation, not
/// two.
pub fn json_parse_text(s: &str) -> Result<Value, String> {
    json_parse_str(s)
}

// N1 byte-oriented parser ---------------------------------------------------
//
// The parser works over the input's UTF-8 bytes instead of a materialized
// `Vec<char>`, which cost one 4-byte-per-char allocation plus a full decode
// pass per document (AF3 in optimize_plan.html). All structural characters
// are ASCII, so byte comparisons are exact; non-ASCII content only ever
// appears inside strings, where raw UTF-8 runs are copied verbatim — the
// input is a `&str`, so every copied run is valid UTF-8 by construction.
// Diagnostics are produced through the same wording as before, so every
// error string is byte-identical to the previous character-based parser,
// which is retained verbatim under `cfg(test)` as the differential oracle
// (`json_char_oracle::json_reference_parse`) and compared case-by-case in
// `json_byte_parity_tests`.

const JSON_STR_CACHE_LEN: usize = 1024;
const JSON_KEY_CACHE_LEN: usize = 256;

struct JsonParserCaches {
    strs: Vec<(u64, Option<crate::value::ThinArcStr>)>,
    keys: Vec<(u64, u8, Option<crate::value::collections::KeyStr>)>,
}

thread_local! {
    static JSON_PARSER_CACHES: std::cell::RefCell<JsonParserCaches> =
        const {
            std::cell::RefCell::new(JsonParserCaches {
                strs: Vec::new(),
                keys: Vec::new(),
            })
        };
}

struct JsonParser<'a, 'c, 'k, 'p> {
    /// The input, kept for diagnostics: an "unexpected …" message names the
    /// decoded `char` exactly as the character-based parser did.
    s: &'a str,
    /// Byte view of `s`. `pos` always lands on a UTF-8 boundary: every
    /// advance is over a matched ASCII byte or a whole copied run.
    b: &'a [u8],
    pos: usize,
    depth: usize,
    /// Fixed stack cache for repeated object keys `(raw, interned_key, hash_tag)`
    /// (Track 3 RT-4 / Phase 4). Avoids heap-allocating `Vec` and re-hashing small-map keys.
    key_intern: [(&'a str, Option<crate::value::collections::KeyStr>, u8); 16],
    key_intern_len: usize,
    /// Cross-parse 2-way set-associative cache for short strings (`<= 15` bytes).
    str_cache: &'c mut [(u64, Option<crate::value::ThinArcStr>)],
    /// Cross-parse direct-mapped cache for interned object keys (`p7_1`).
    /// Eliminates global `KEY_INTERNER` locks on repeated keys across `json_parse` calls.
    key_cache: &'k mut [(u64, u8, Option<crate::value::collections::KeyStr>)],
    /// Borrowed once per parse from thread-local untracked pools.
    map_pool: &'p mut Vec<crate::value::Ref<crate::value::collections::MapData>>,
    list_pool: &'p mut Vec<crate::value::Ref<crate::value::collections::VecData>>,
}

type JsonStrSlot = (u64, Option<crate::value::ThinArcStr>);
type JsonKeySlot = (u64, u8, Option<crate::value::collections::KeyStr>);

/// One shared entry point behind the `json_parse` builtin and the host-side
/// `json_parse_text` (the LSP / agent wire path) — one parser, not two.
pub fn json_parse_str(s: &str) -> Result<Value, String> {
    JSON_PARSER_CACHES.with(|cache_cell| {
        let mut fallback_strs = Vec::new();
        let mut fallback_keys = Vec::new();
        let mut guard = cache_cell.try_borrow_mut();
        let (str_cache, key_cache): (&mut [JsonStrSlot], &mut [JsonKeySlot]) = match &mut guard {
            Ok(caches) => {
                let c = &mut **caches;
                if c.strs.is_empty() {
                    c.strs.resize_with(JSON_STR_CACHE_LEN, || (0, None));
                }
                if c.keys.is_empty() {
                    c.keys.resize_with(JSON_KEY_CACHE_LEN, || (0, 0, None));
                }
                (c.strs.as_mut_slice(), c.keys.as_mut_slice())
            }
            Err(_) => (&mut fallback_strs[..], &mut fallback_keys[..]),
        };
        crate::value::collections::seq::with_container_pools(|map_pool, list_pool| {
            let mut parser = JsonParser {
                s,
                b: s.as_bytes(),
                pos: 0,
                depth: 0,
                key_intern: [const { ("", None, 0) }; 16],
                key_intern_len: 0,
                str_cache,
                key_cache,
                map_pool,
                list_pool,
            };
            let v = parser.parse_value()?;
            parser.skip_ws();
            if parser.pos != parser.b.len() {
                return Err("json_parse: trailing characters after the value".to_string());
            }
            Ok(v)
        })
    })
}

impl JsonParser<'_, '_, '_, '_> {
    #[inline]
    fn intern_short(&mut self, raw: &str, h: u64) -> crate::value::ThinArcStr {
        if self.str_cache.len() == JSON_STR_CACHE_LEN {
            let mask = JSON_STR_CACHE_LEN - 1;
            let idx = (h as usize) & mask;
            if self.str_cache[idx].0 == h {
                if let Some(arc) = &self.str_cache[idx].1 {
                    if crate::value::collections::bytes_eq_short(arc.as_bytes(), raw.as_bytes()) {
                        return arc.clone();
                    }
                }
            }
            let idx2 = (idx + 1) & mask;
            if self.str_cache[idx2].0 == h {
                if let Some(arc) = &self.str_cache[idx2].1 {
                    if crate::value::collections::bytes_eq_short(arc.as_bytes(), raw.as_bytes()) {
                        return arc.clone();
                    }
                }
            }
            let arc = crate::value::ThinArcStr::from(raw);
            let prev = std::mem::replace(&mut self.str_cache[idx], (h, Some(arc.clone())));
            if prev.1.is_some() {
                self.str_cache[idx2] = prev;
            }
            return arc;
        }
        crate::value::ThinArcStr::from(raw)
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }
    #[inline(always)]
    fn skip_ws(&mut self) {
        let b = self.b;
        let len = b.len();
        let mut p = self.pos;
        if p < len && b[p] > b' ' {
            return;
        }
        while p < len && matches!(b[p], b' ' | b'\t' | b'\n' | b'\r') {
            p += 1;
        }
        self.pos = p;
    }
    /// The "unexpected …" diagnostic tail: names the decoded char at `pos`
    /// (never Rust's `Option` Debug text — the F-8 wording is preserved).
    /// `pos` is always a char boundary, but `get` keeps a corrupt position a
    /// clean error instead of a panic.
    fn unexpected_at(&self) -> String {
        match self.s.get(self.pos..).and_then(|t| t.chars().next()) {
            Some(c) => format!("unexpected character '{}'", c),
            None => "unexpected end of input".to_string(),
        }
    }
    fn parse_value(&mut self) -> Result<Value, String> {
        // Depth guard: deeply nested input must fail with a diagnostic, not
        // overflow the host stack (the parser recurses per level).
        self.depth += 1;
        if self.depth > JSON_MAX_DEPTH {
            return Err(format!(
                "json_parse: nesting deeper than {} levels",
                JSON_MAX_DEPTH
            ));
        }
        self.skip_ws();
        let r = match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string_value().map(Value::Str),
            Some(b't') => self.expect_word("true", Value::Bool(true)),
            Some(b'f') => self.expect_word("false", Value::Bool(false)),
            Some(b'n') => self.expect_word("null", Value::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_number(),
            None => Err("json_parse: unexpected end of input".to_string()),
            Some(_) => Err(format!("json_parse: {}", self.unexpected_at())),
        };
        self.depth -= 1;
        r
    }
    fn expect_word(&mut self, word: &str, v: Value) -> Result<Value, String> {
        for expected in word.bytes() {
            match self.peek() {
                Some(c) if c == expected => self.pos += 1,
                _ => return Err(format!("json_parse: expected '{}'", word)),
            }
        }
        Ok(v)
    }
    /// Allocation-free decimal parse for the pure-integer token shape the
    /// scanner produces (optional leading `-`, then ASCII digits). Mirrors
    /// `str::parse::<i64>()` exactly, including `i64::MIN` and the overflow
    /// fallback: `None` means the caller builds the token text and takes the
    /// pre-existing f64 path, so no error text or rounding changes.
    fn integer_token(bytes: &[u8]) -> Option<i64> {
        let neg = bytes.first() == Some(&b'-');
        let digits = if neg { &bytes[1..] } else { bytes };
        if digits.is_empty() {
            return None;
        }
        let mut mag: u64 = 0;
        for &c in digits {
            if !c.is_ascii_digit() {
                return None;
            }
            mag = mag.checked_mul(10)?.checked_add((c - b'0') as u64)?;
        }
        if neg {
            if mag == 1u64 << 63 {
                Some(i64::MIN)
            } else if mag <= i64::MAX as u64 {
                Some(-(mag as i64))
            } else {
                None
            }
        } else if mag <= i64::MAX as u64 {
            Some(mag as i64)
        } else {
            None
        }
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        // Single-pass fast path for signed 1..=18-digit JSON integers.
        let mut cur = self.pos;
        let b = self.b;
        let len = b.len();
        let neg = if cur < len && b[cur] == b'-' {
            cur += 1;
            true
        } else {
            false
        };
        let d_start = cur;
        let mut acc: u64 = 0;
        let limit = len.min(d_start + 18);
        while cur < limit {
            let d = b[cur].wrapping_sub(b'0');
            if d > 9 {
                break;
            }
            acc = acc * 10 + d as u64;
            cur += 1;
        }
        if cur > d_start {
            let stop_is_simple = cur == len
                || (!b[cur].is_ascii_digit() && b[cur] != b'.' && b[cur] != b'e' && b[cur] != b'E');
            if stop_is_simple {
                self.pos = cur;
                let signed = if neg { -(acc as i64) } else { acc as i64 };
                return Ok(Value::Int(signed));
            }
        }

        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let mut is_float = false;
        let mut has_exp = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.pos += 1;
            } else if c == b'.' && !is_float && !has_exp {
                is_float = true;
                self.pos += 1;
                if !matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                    return Err("json_parse: bad number".to_string());
                }
            } else if (c == b'e' || c == b'E') && !has_exp && self.pos > start {
                has_exp = true;
                self.pos += 1;
                if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                    self.pos += 1;
                }
                if !matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                    return Err("json_parse: bad number".to_string());
                }
            } else {
                break;
            }
        }
        // Fast path: a pure integer token needs no temporary String at all.
        // Falls through on overflow so the exact pre-existing f64 fallback
        // (and its "bad number" error text) is preserved byte-for-byte.
        if !is_float && !has_exp {
            if let Some(i) = Self::integer_token(&self.b[start..self.pos]) {
                return Ok(Value::Int(i));
            }
        }
        // The scan above only ever advances over ASCII, so the token slice
        // is ASCII and this conversion cannot fail; the defensive arm maps a
        // corrupt slice to the same "bad number" text instead of a panic.
        let text = match std::str::from_utf8(&self.b[start..self.pos]) {
            Ok(t) => t,
            Err(_) => return Err("json_parse: bad number".to_string()),
        };
        if is_float || has_exp {
            text.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(Value::Float)
                .ok_or_else(|| "json_parse: bad number".to_string())
        } else {
            // Integer literals beyond i64 (e.g. `1e30` written as digits, or
            // values this library itself wrote as floats) fall back to f64 so
            // `json_parse(json_write(v))` round-trips.
            match text.parse::<i64>() {
                Ok(i) => Ok(Value::Int(i)),
                Err(_) => text
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(Value::Float)
                    .ok_or_else(|| "json_parse: bad number".to_string()),
            }
        }
    }
    #[inline]
    fn scan_unescaped_or_escape_start(&mut self) -> Result<(usize, usize, bool), String> {
        if self.pos >= self.b.len() {
            return Err("json_parse: unterminated string".to_string());
        }
        if self.b[self.pos] != b'"' {
            return Err(format!("json_parse: {}", self.unexpected_at()));
        }
        self.pos += 1; // opening quote
        let start = self.pos;
        let Some(rel) = swar::find_json_escape_needed(&self.b[start..]) else {
            return Err("json_parse: unterminated string".to_string());
        };
        let hit = start + rel;
        let byte = self.b[hit];
        if byte < 0x20 {
            return Err("json_parse: unescaped control character in string".to_string());
        }
        let is_close = byte == b'"';
        Ok((start, hit, is_close))
    }

    fn parse_string_value(&mut self) -> Result<crate::value::ThinArcStr, String> {
        let (start, hit, is_close) = self.scan_unescaped_or_escape_start()?;
        if is_close {
            self.pos = hit + 1;
            let raw = &self.s[start..hit];
            if raw.len() <= 15 {
                let h = crate::value::collections::fx_hash_str(raw);
                return Ok(self.intern_short(raw, h));
            }
            return Ok(crate::value::ThinArcStr::from(raw));
        }
        self.pos = hit;
        let mut out: Vec<u8> = Vec::with_capacity((hit - start) + 16);
        out.extend_from_slice(&self.b[start..hit]);
        let s = self.parse_string_escaped(out)?;
        Ok(crate::value::ThinArcStr::from(s))
    }

    #[inline]
    fn intern_key_cached(&mut self, raw: &str) -> (crate::value::collections::KeyStr, u8) {
        let h = crate::value::collections::fx_hash_str(raw);
        let tag = (h >> 56) as u8;
        if self.key_cache.len() == JSON_KEY_CACHE_LEN {
            let idx = (h as usize) & (JSON_KEY_CACHE_LEN - 1);
            if self.key_cache[idx].0 == h {
                if let Some(cached) = &self.key_cache[idx].2 {
                    if crate::value::collections::bytes_eq_short(cached.as_bytes(), raw.as_bytes())
                    {
                        return (cached.clone(), self.key_cache[idx].1);
                    }
                }
            }
            let key = crate::value::collections::intern_key_with_hash(raw, h);
            self.key_cache[idx] = (h, tag, Some(key.clone()));
            return (key, tag);
        }
        (crate::value::collections::intern_key_with_hash(raw, h), tag)
    }

    #[inline]
    fn parse_object_key(
        &mut self,
        hint_idx: usize,
    ) -> Result<(crate::value::collections::KeyStr, u8), String> {
        let (start, hit, is_close) = self.scan_unescaped_or_escape_start()?;
        if is_close {
            self.pos = hit + 1;
            // `self.s` is valid UTF-8 and `"` is single-byte ASCII, so
            // `start..hit` is always on char boundaries.
            let raw = &self.s[start..hit];
            if hint_idx < self.key_intern_len {
                let slot = &self.key_intern[hint_idx];
                if crate::value::collections::bytes_eq_short(slot.0.as_bytes(), raw.as_bytes()) {
                    if let Some(key) = &slot.1 {
                        return Ok((key.clone(), slot.2));
                    }
                }
            }
            for (idx, slot) in self.key_intern[..self.key_intern_len].iter().enumerate() {
                if idx != hint_idx
                    && crate::value::collections::bytes_eq_short(slot.0.as_bytes(), raw.as_bytes())
                {
                    if let Some(key) = &slot.1 {
                        return Ok((key.clone(), slot.2));
                    }
                }
            }
            let (key, tag) = self.intern_key_cached(raw);
            if self.key_intern_len < 16 {
                self.key_intern[self.key_intern_len] = (raw, Some(key.clone()), tag);
                self.key_intern_len += 1;
            }
            return Ok((key, tag));
        }
        self.pos = hit;
        let mut out: Vec<u8> = Vec::with_capacity((hit - start) + 16);
        out.extend_from_slice(&self.b[start..hit]);
        let s = self.parse_string_escaped(out)?;
        Ok(self.intern_key_cached(&s))
    }
    fn parse_string_escaped(&mut self, mut out: Vec<u8>) -> Result<String, String> {
        loop {
            match self.peek() {
                None => return Err("json_parse: unterminated string".to_string()),
                Some(b'"') => {
                    self.pos += 1;
                    // Raw runs are copied from a valid `&str` and every escape
                    // pushes a valid encoding, so this cannot fail; the arm
                    // exists so corrupted input is a clean error, not a panic.
                    return match String::from_utf8(out) {
                        Ok(s) => Ok(s),
                        Err(_) => Err("json_parse: invalid string encoding".to_string()),
                    };
                }
                Some(b'\\') => {
                    self.pos += 1;
                    match self.peek() {
                        Some(b'n') => {
                            out.push(b'\n');
                            self.pos += 1;
                        }
                        Some(b't') => {
                            out.push(b'\t');
                            self.pos += 1;
                        }
                        Some(b'r') => {
                            out.push(b'\r');
                            self.pos += 1;
                        }
                        Some(b'"') => {
                            out.push(b'"');
                            self.pos += 1;
                        }
                        Some(b'\\') => {
                            out.push(b'\\');
                            self.pos += 1;
                        }
                        Some(b'/') => {
                            out.push(b'/');
                            self.pos += 1;
                        }
                        Some(b'u') => {
                            // \uXXXX, combining surrogate pairs (standard JSON).
                            self.pos += 1;
                            let hi = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&hi) {
                                if self.peek() == Some(b'\\') {
                                    self.pos += 1;
                                    if self.peek() != Some(b'u') {
                                        return Err("json_parse: bad surrogate pair".to_string());
                                    }
                                    self.pos += 1;
                                    let lo = self.parse_hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&lo) {
                                        return Err("json_parse: bad surrogate pair".to_string());
                                    }
                                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))
                                } else {
                                    return Err("json_parse: lone high surrogate".to_string());
                                }
                            } else if (0xDC00..=0xDFFF).contains(&hi) {
                                return Err("json_parse: lone low surrogate".to_string());
                            } else {
                                char::from_u32(hi)
                            };
                            match ch {
                                Some(c) => {
                                    let mut tmp = [0u8; 4];
                                    out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                                }
                                None => return Err("json_parse: bad \\u escape".to_string()),
                            }
                        }
                        _ => return Err("json_parse: bad escape".to_string()),
                    }
                }
                Some(b) if b < 0x20 => {
                    return Err("json_parse: unescaped control character in string".to_string());
                }
                Some(_) => {
                    // Raw UTF-8 run: copy bytes verbatim up to the next ASCII
                    // structural byte (`"`, `\`, or control char < 0x20). A
                    // multi-byte character is never split — its continuation
                    // bytes are >= 0x80 and can never equal an ASCII byte.
                    let start = self.pos;
                    if let Some(rel) = swar::find_json_escape_needed(&self.b[start..]) {
                        self.pos = start + rel;
                    } else {
                        self.pos = self.b.len();
                    }
                    out.extend_from_slice(&self.b[start..self.pos]);
                }
            }
        }
    }
    fn parse_hex4(&mut self) -> Result<u32, String> {
        let mut v: u32 = 0;
        for _ in 0..4 {
            match self.peek().and_then(|c| (c as char).to_digit(16)) {
                Some(d) => {
                    v = v * 16 + d;
                    self.pos += 1;
                }
                None => return Err("json_parse: bad \\u escape".to_string()),
            }
        }
        Ok(v)
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    fn try_fast_object_key(
        &mut self,
        hint_idx: usize,
    ) -> Option<(crate::value::collections::KeyStr, u8)> {
        if hint_idx < self.key_intern_len && self.pos < self.b.len() && self.b[self.pos] == b'"' {
            let slot = &self.key_intern[hint_idx];
            let expected = slot.0.as_bytes();
            let elen = expected.len();
            let p = self.pos + 1;
            if p + elen < self.b.len()
                && self.b[p + elen] == b'"'
                && crate::value::collections::bytes_eq_short(&self.b[p..p + elen], expected)
            {
                if let Some(k) = &slot.1 {
                    self.pos = p + elen + 1;
                    return Some((k.clone(), slot.2));
                }
            }
        }
        None
    }

    #[cold]
    #[inline(never)]
    fn json_err_unexpected(&self, suffix: &str) -> String {
        format!("json_parse: {}{}", self.unexpected_at(), suffix)
    }

    #[cold]
    #[inline(never)]
    fn json_err_depth(&self) -> String {
        format!("json_parse: nesting deeper than {} levels", JSON_MAX_DEPTH)
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.pos += 1;
        self.skip_ws();
        let mut arc = crate::value::collections::seq::pop_pooled_list_arc(self.list_pool);
        if std::sync::Arc::get_mut(&mut arc).is_none() {
            arc = crate::value::new_untracked_ref(
                crate::value::collections::VecData::from_items_untracked(Vec::with_capacity(8)),
            );
        }
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::List(arc));
        }
        let mut err: Option<String> = None;
        {
            let fm = std::sync::Arc::get_mut(&mut arc).expect("fresh or pooled list Arc");
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            loop {
                let item = match self.parse_value() {
                    Ok(v) => v,
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                };
                d.push_untracked(item);
                if self.pos < self.b.len() {
                    let next = self.b[self.pos];
                    if next == b',' {
                        self.pos += 1;
                        continue;
                    }
                    if next == b']' {
                        self.pos += 1;
                        break;
                    }
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        err = Some(self.json_err_unexpected(" in array"));
                        break;
                    }
                }
            }
        }
        if let Some(e) = err {
            crate::value::collections::seq::recycle_aborted_list_arc(self.list_pool, arc);
            return Err(e);
        }
        Ok(Value::List(arc))
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.pos += 1;
        self.skip_ws();
        let mut arc = crate::value::collections::seq::pop_pooled_map_arc(self.map_pool);
        if std::sync::Arc::get_mut(&mut arc).is_none() {
            arc = crate::value::new_untracked_ref(
                crate::value::collections::MapData::from_entries_untracked(
                    Vec::with_capacity(4),
                    [0; 16],
                ),
            );
        }
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Map(arc));
        }
        let mut err: Option<String> = None;
        {
            let fm = std::sync::Arc::get_mut(&mut arc).expect("fresh or pooled map Arc");
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            let mut seen_mask: u64 = 0;
            loop {
                if self.pos < self.b.len() && self.b[self.pos] <= b' ' {
                    self.skip_ws();
                }
                let hint_idx = d.len();
                let (key, tag) = if let Some(kt) = self.try_fast_object_key(hint_idx) {
                    kt
                } else {
                    match self.parse_object_key(hint_idx) {
                        Ok(kt) => kt,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                };
                if self.pos < self.b.len() && self.b[self.pos] == b':' {
                    self.pos += 1;
                } else {
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        err = Some("json_parse: expected ':'".to_string());
                        break;
                    }
                    self.pos += 1;
                }
                if self.depth >= JSON_MAX_DEPTH {
                    err = Some(self.json_err_depth());
                    break;
                }
                if self.pos < self.b.len() && self.b[self.pos] <= b' ' {
                    self.skip_ws();
                }
                let value = match self.peek() {
                    Some(b'"') => match self.parse_string_value() {
                        Ok(s) => Value::Str(s),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    Some(c) if c == b'-' || c.is_ascii_digit() => match self.parse_number() {
                        Ok(n) => n,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    Some(b't') => match self.expect_word("true", Value::Bool(true)) {
                        Ok(v) => v,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    Some(b'f') => match self.expect_word("false", Value::Bool(false)) {
                        Ok(v) => v,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    Some(b'n') => match self.expect_word("null", Value::Null) {
                        Ok(v) => v,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    Some(b'{') | Some(b'[') => match self.parse_value() {
                        Ok(v) => v,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    },
                    None => {
                        err = Some("json_parse: unexpected end of input".to_string());
                        break;
                    }
                    Some(_) => {
                        err = Some(self.json_err_unexpected(""));
                        break;
                    }
                };
                d.set_parsed_str_entry_masked(key, tag, value, &mut seen_mask);
                if self.pos < self.b.len() {
                    let next = self.b[self.pos];
                    if next == b',' {
                        self.pos += 1;
                        continue;
                    }
                    if next == b'}' {
                        self.pos += 1;
                        break;
                    }
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        err = Some(self.json_err_unexpected(" in object"));
                        break;
                    }
                }
            }
            if err.is_none() {
                d.finalize_parsed();
            }
        }
        if let Some(e) = err {
            crate::value::collections::seq::recycle_aborted_map_arc(self.map_pool, arc);
            return Err(e);
        }
        Ok(Value::Map(arc))
    }
}

/// Verbatim copy of the pre-N1 character-based parser (F-8 wording included),
/// retained under `cfg(test)` as the differential oracle for the byte parser.
/// Nothing in production references this module; the parity tests feed both
/// implementations the same inputs and require identical values and error
/// strings.
#[cfg(test)]
mod json_char_oracle {
    use super::{collections, JSON_MAX_DEPTH};
    use crate::value::Value;

    /// Build the parser's char buffer with an exact upper-bound capacity.
    /// `Chars::size_hint()` advertises a lower bound of 0, so `collect()` grows
    /// the Vec repeatedly for a large document. `s.len()` (byte length) is an
    /// upper bound on the number of `char`s, so this allocates exactly once and
    /// never reallocates — a pure buffer pre-sizing with no semantic effect.
    #[inline]
    fn json_char_buf(s: &str) -> Vec<char> {
        let mut chars = Vec::with_capacity(s.len());
        chars.extend(s.chars());
        chars
    }

    /// Render the tail of an "unexpected …" JSON diagnostic (F-8). A `None`
    /// peek is end-of-input: the old `{:?}` Debug formatting leaked Rust's
    /// `Option::None` into the message ("json_parse: unexpected character
    /// None"), so the EOF case gets its own wording instead.
    fn unexpected_json(peeked: Option<char>) -> String {
        match peeked {
            Some(c) => format!("unexpected character '{}'", c),
            None => "unexpected end of input".to_string(),
        }
    }

    pub fn json_reference_parse(s: &str) -> Result<Value, String> {
        let mut parser = JsonParserRef {
            chars: json_char_buf(s),
            pos: 0,
            depth: 0,
        };
        let v = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.chars.len() {
            return Err("json_parse: trailing characters after the value".to_string());
        }
        Ok(v)
    }

    struct JsonParserRef {
        chars: Vec<char>,
        pos: usize,
        depth: usize,
    }

    impl JsonParserRef {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }
        fn skip_ws(&mut self) {
            while matches!(
                self.peek(),
                Some(' ') | Some('\t') | Some('\n') | Some('\r')
            ) {
                self.pos += 1;
            }
        }
        fn parse_value(&mut self) -> Result<Value, String> {
            self.depth += 1;
            if self.depth > JSON_MAX_DEPTH {
                return Err(format!(
                    "json_parse: nesting deeper than {} levels",
                    JSON_MAX_DEPTH
                ));
            }
            let r = self.parse_value_inner();
            self.depth -= 1;
            r
        }

        fn parse_value_inner(&mut self) -> Result<Value, String> {
            self.skip_ws();
            match self.peek() {
                Some('{') => self.parse_object(),
                Some('[') => self.parse_array(),
                Some('"') => Ok(Value::Str(self.parse_string()?.into())),
                Some('t') => self.expect_word("true", Value::Bool(true)),
                Some('f') => self.expect_word("false", Value::Bool(false)),
                Some('n') => self.expect_word("null", Value::Null),
                Some(c) if c == '-' || c.is_ascii_digit() => self.parse_number(),
                other => Err(format!("json_parse: {}", unexpected_json(other))),
            }
        }
        fn expect_word(&mut self, word: &str, v: Value) -> Result<Value, String> {
            for expected in word.chars() {
                match self.peek() {
                    Some(c) if c == expected => self.pos += 1,
                    _ => return Err(format!("json_parse: expected '{}'", word)),
                }
            }
            Ok(v)
        }
        fn integer_token(chars: &[char]) -> Option<i64> {
            let neg = chars.first() == Some(&'-');
            let digits = if neg { &chars[1..] } else { chars };
            if digits.is_empty() {
                return None;
            }
            let mut mag: u64 = 0;
            for &c in digits {
                if !c.is_ascii_digit() {
                    return None;
                }
                mag = mag.checked_mul(10)?.checked_add((c as u8 - b'0') as u64)?;
            }
            if neg {
                if mag == 1u64 << 63 {
                    Some(i64::MIN)
                } else if mag <= i64::MAX as u64 {
                    Some(-(mag as i64))
                } else {
                    None
                }
            } else if mag <= i64::MAX as u64 {
                Some(mag as i64)
            } else {
                None
            }
        }

        fn parse_number(&mut self) -> Result<Value, String> {
            let start = self.pos;
            if self.peek() == Some('-') {
                self.pos += 1;
            }
            let mut is_float = false;
            let mut has_exp = false;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.pos += 1;
                } else if c == '.' && !is_float && !has_exp {
                    is_float = true;
                    self.pos += 1;
                    if !matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                        return Err("json_parse: bad number".to_string());
                    }
                } else if (c == 'e' || c == 'E') && !has_exp && self.pos > start {
                    has_exp = true;
                    self.pos += 1;
                    if matches!(self.peek(), Some('+') | Some('-')) {
                        self.pos += 1;
                    }
                    if !matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                        return Err("json_parse: bad number".to_string());
                    }
                } else {
                    break;
                }
            }
            if !is_float && !has_exp {
                if let Some(i) = Self::integer_token(&self.chars[start..self.pos]) {
                    return Ok(Value::Int(i));
                }
            }
            let text: String = self.chars[start..self.pos].iter().collect();
            if is_float || has_exp {
                text.parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(Value::Float)
                    .ok_or_else(|| "json_parse: bad number".to_string())
            } else {
                match text.parse::<i64>() {
                    Ok(i) => Ok(Value::Int(i)),
                    Err(_) => text
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .map(Value::Float)
                        .ok_or_else(|| "json_parse: bad number".to_string()),
                }
            }
        }
        fn parse_string(&mut self) -> Result<String, String> {
            match self.peek() {
                None => return Err("json_parse: unterminated string".to_string()),
                Some('"') => self.pos += 1, // opening quote
                other => return Err(format!("json_parse: {}", unexpected_json(other))),
            }
            let mut out = String::new();
            loop {
                match self.peek() {
                    None => return Err("json_parse: unterminated string".to_string()),
                    Some('"') => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    Some('\\') => {
                        self.pos += 1;
                        match self.peek() {
                            Some('n') => {
                                out.push('\n');
                                self.pos += 1;
                            }
                            Some('t') => {
                                out.push('\t');
                                self.pos += 1;
                            }
                            Some('r') => {
                                out.push('\r');
                                self.pos += 1;
                            }
                            Some('"') => {
                                out.push('"');
                                self.pos += 1;
                            }
                            Some('\\') => {
                                out.push('\\');
                                self.pos += 1;
                            }
                            Some('/') => {
                                out.push('/');
                                self.pos += 1;
                            }
                            Some('u') => {
                                // \uXXXX, combining surrogate pairs (standard JSON).
                                self.pos += 1;
                                let hi = self.parse_hex4()?;
                                let ch = if (0xD800..=0xDBFF).contains(&hi) {
                                    if self.peek() == Some('\\') {
                                        self.pos += 1;
                                        if self.peek() != Some('u') {
                                            return Err(
                                                "json_parse: bad surrogate pair".to_string()
                                            );
                                        }
                                        self.pos += 1;
                                        let lo = self.parse_hex4()?;
                                        if !(0xDC00..=0xDFFF).contains(&lo) {
                                            return Err(
                                                "json_parse: bad surrogate pair".to_string()
                                            );
                                        }
                                        char::from_u32(
                                            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00),
                                        )
                                    } else {
                                        return Err("json_parse: lone high surrogate".to_string());
                                    }
                                } else if (0xDC00..=0xDFFF).contains(&hi) {
                                    return Err("json_parse: lone low surrogate".to_string());
                                } else {
                                    char::from_u32(hi)
                                };
                                match ch {
                                    Some(c) => out.push(c),
                                    None => return Err("json_parse: bad \\u escape".to_string()),
                                }
                            }
                            _ => return Err("json_parse: bad escape".to_string()),
                        }
                    }
                    Some(c) if (c as u32) < 0x20 => {
                        return Err("json_parse: unescaped control character in string".to_string());
                    }
                    Some(c) => {
                        out.push(c);
                        self.pos += 1;
                    }
                }
            }
        }
        fn parse_hex4(&mut self) -> Result<u32, String> {
            let mut v: u32 = 0;
            for _ in 0..4 {
                match self.peek().and_then(|c| c.to_digit(16)) {
                    Some(d) => {
                        v = v * 16 + d;
                        self.pos += 1;
                    }
                    None => return Err("json_parse: bad \\u escape".to_string()),
                }
            }
            Ok(v)
        }

        fn parse_array(&mut self) -> Result<Value, String> {
            self.pos += 1;
            let mut items = Vec::new();
            self.skip_ws();
            if self.peek() == Some(']') {
                self.pos += 1;
                return Ok(collections::make_list(items));
            }
            loop {
                items.push(self.parse_value()?);
                self.skip_ws();
                match self.peek() {
                    Some(',') => self.pos += 1,
                    Some(']') => {
                        self.pos += 1;
                        return Ok(collections::make_list(items));
                    }
                    other => {
                        return Err(format!("json_parse: {} in array", unexpected_json(other)))
                    }
                }
            }
        }
        fn parse_object(&mut self) -> Result<Value, String> {
            self.pos += 1;
            let mut entries: Vec<(crate::value::MapKey, Value)> = Vec::new();
            self.skip_ws();
            if self.peek() == Some('}') {
                self.pos += 1;
                return Ok(Value::Map(crate::value::new_ref(
                    crate::value::collections::seq::MapData::from_entries(entries),
                )));
            }
            loop {
                self.skip_ws();
                let key = self.parse_string()?;
                self.skip_ws();
                if self.peek() != Some(':') {
                    return Err("json_parse: expected ':'".to_string());
                }
                self.pos += 1;
                let value = self.parse_value()?;
                let mk = crate::value::MapKey::Str(key.into());
                if let Some(pos) = entries.iter().position(|(k, _)| k == &mk) {
                    entries[pos].1 = value;
                } else {
                    entries.push((mk, value));
                }
                self.skip_ws();
                match self.peek() {
                    Some(',') => self.pos += 1,
                    Some('}') => {
                        self.pos += 1;
                        return Ok(Value::Map(crate::value::new_ref(
                            crate::value::collections::seq::MapData::from_entries(entries),
                        )));
                    }
                    other => {
                        return Err(format!("json_parse: {} in object", unexpected_json(other)))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod json_byte_parity_tests {
    use super::json_char_oracle::json_reference_parse;
    use super::json_parse_str;

    /// Parse `s` with the N1 byte parser and the verbatim char-based oracle:
    /// parsed values (compared through the deterministic writer) and error
    /// strings must agree exactly.
    fn parity(s: &str) {
        let new_r = json_parse_str(s);
        let ref_r = json_reference_parse(s);
        match (new_r, ref_r) {
            (Ok(a), Ok(b)) => {
                let wa = super::json_write_text(&a).expect("write new-parser value");
                let wb = super::json_write_text(&b).expect("write oracle value");
                assert_eq!(wa, wb, "value mismatch for {s:?}");
            }
            (Err(a), Err(b)) => assert_eq!(a, b, "error mismatch for {s:?}"),
            (new_r, ref_r) => panic!("ok/err mismatch for {s:?}: new={new_r:?} ref={ref_r:?}"),
        }
    }

    /// Structural shapes, number edges, escapes, surrogates, raw UTF-8 and
    /// every reachable diagnostic — including the F-8 wordings.
    const CASES: &[&str] = &[
        "",
        " ",
        "{",
        "}",
        "[",
        "]",
        "{\"a\"",
        "{\"a\":",
        "{\"a\": ",
        "tru",
        "fals",
        "nul",
        "@",
        "[1 2]",
        "{\"a\": @}",
        "1.",
        "1e",
        "1e+",
        "-",
        "01",
        "-0",
        "0",
        "17",
        "-9223372036854775808",
        "9223372036854775808",
        "18446744073709551616",
        "1e30",
        "1.5",
        "1E+2",
        "2.5e-3",
        "0.1",
        "1e-400",
        "1e309",
        "-1e309",
        "true",
        "false",
        "null",
        "[]",
        "{}",
        "[1,2,3]",
        "{\"a\":1}",
        "{\"id\":1,\"sku\":\"SKU-7\",\"qty\":2,\"price\":37}",
        "[{\"a\":1},{\"b\":[2,3]}]",
        "[,]",
        "[1,]",
        "[1 2]",
        "{\"a\" 1}",
        "{\"a\":1}{",
        "\"hello\"",
        "\"\\n\\t\\r\\\"\\\\\\/\"",
        "\"\\b\\f\"",
        "\"\\u0041\"",
        "\"\\u00e9\"",
        "\"\\ud83d\\ude00\"",
        "\"\\uD83D\\uDE00\"",
        "\"\\ud83d\"",
        "\"\\ude00\"",
        "\"\\ud800\\ud800\"",
        "\"\\ud83dX\"",
        "\"\\ud83d\\uXX00\"",
        "\"\\uZZZZ\"",
        "\"\\u12\"",
        "\"\\q\"",
        "\"\\uあ\"",
        "\"日本語\"",
        "日本",
        "  [ 1 , 2 ]  ",
        "\t\n\r [1]",
        "{\"dup\":1,\"dup\":2}",
        "{\"\":1}",
        "{\"k\":\"v\"}x",
        "[1]trash",
        "nulL",
        "TRUE",
        "\"a\tb\"",
        "{\"\\u0041\":1}",
        // BUG-004: malformed object keys starting with multi-byte UTF-8 or non-quote ASCII
        "{ب\"type\":\"vote\"}",
        "{日本語:1}",
        "{1:2}",
        "{a:1}",
        "{😀\"k\":1}",
        "{\"a\":1,ب:\"v\"}",
        "{",
    ];

    #[test]
    fn byte_parser_matches_char_oracle() {
        for s in CASES {
            parity(s);
        }
    }

    #[test]
    fn depth_guard_parity() {
        // Both parsers must agree at and around JSON_MAX_DEPTH (512) — the
        // exact boundary is the depth guard's business, parity is ours.
        // Run with an 8 MiB stack so unoptimized Windows debug test threads
        // (1 MiB default) do not overflow before hitting JSON_MAX_DEPTH.
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                for n in [1usize, 100, 511, 512, 513, 600] {
                    let arr = format!("{}1{}", "[".repeat(n), "]".repeat(n));
                    parity(&arr);
                    let obj = format!("{}1{}", "{\"k\":".repeat(n), "}".repeat(n));
                    parity(&obj);
                }
            })
            .expect("spawn depth_guard_parity thread")
            .join()
            .expect("depth_guard_parity thread panicked");
    }

    #[test]
    fn fixture_shape_round_trip_parity() {
        // The json.matrix fixture shape: rows of 4-key maps, written then
        // re-parsed by both parsers, then re-written and re-parsed again.
        for i in 0..8u64 {
            let doc = format!(
                "{{\"id\":{i},\"sku\":\"SKU-{i}\",\"qty\":{},\"price\":{}}}",
                i % 7 + 1,
                (i * 37) % 1000
            );
            parity(&doc);
            let list = format!("[{doc},{doc},{doc}]");
            parity(&list);
            let v = json_parse_str(&list).expect("fixture list parses");
            let s = super::json_write_text(&v).expect("write");
            parity(&s);
        }
    }

    #[test]
    fn f8_eof_wordings_unchanged() {
        parity("{\"broken\": ");
        parity("[\"a\", 100000");
        parity("[1, ");
        parity("{\"k\":");
        parity("@");
        parity("[1 2]");
        parity("{\"a\": @}");
        parity("tru");
        parity("1.");
    }

    #[test]
    fn json_parsed_cycle_is_lazily_tracked_and_collected() {
        let _serial = crate::value::gc::GC_TEST_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::sync::Arc;
        let (wm, wn, wi, wa) = {
            let m = json_parse_str("{}").expect("empty object");
            crate::value::collections::index_set(
                &m,
                &crate::value::Value::Str("self".into()),
                m.clone(),
            )
            .unwrap();
            let nested = json_parse_str("{\"inner\":{}}").expect("nested object");
            let inner = crate::value::collections::index_get(
                &nested,
                &crate::value::Value::Str("inner".into()),
            )
            .unwrap();
            crate::value::collections::index_set(
                &inner,
                &crate::value::Value::Str("back".into()),
                nested.clone(),
            )
            .unwrap();
            let arr = json_parse_str("[0]").expect("one-item array");
            crate::value::collections::index_set(&arr, &crate::value::Value::Int(0), arr.clone())
                .unwrap();

            let wm = match &m {
                crate::value::Value::Map(r) => Arc::downgrade(r),
                _ => unreachable!(),
            };
            let wn = match &nested {
                crate::value::Value::Map(r) => Arc::downgrade(r),
                _ => unreachable!(),
            };
            let wi = match &inner {
                crate::value::Value::Map(r) => Arc::downgrade(r),
                _ => unreachable!(),
            };
            let wa = match &arr {
                crate::value::Value::List(r) => Arc::downgrade(r),
                _ => unreachable!(),
            };
            assert!(wm.strong_count() >= 2);
            assert!(wn.strong_count() >= 2);
            assert!(wi.strong_count() >= 2);
            assert!(wa.strong_count() >= 2);
            (wm, wn, wi, wa)
        };
        crate::value::gc::collect();
        assert_eq!(wm.strong_count(), 0);
        assert_eq!(wn.strong_count(), 0);
        assert_eq!(wi.strong_count(), 0);
        assert_eq!(wa.strong_count(), 0);
    }

    #[test]
    fn p6_4_json_scratch_buffer_caps_at_64kib() {
        let big = crate::value::Value::Str("x".repeat(160 * 1024).into());
        let arc_out = super::json_write_arc(&big).expect("json_write_arc");
        assert!(arc_out.len() > 160 * 1024);
        super::JSON_WRITE_BUF.with(|cell| {
            let cap = cell.borrow().capacity();
            assert!(
                cap <= super::JSON_SCRATCH_CAP_BYTES,
                "JSON_WRITE_BUF retained {cap} bytes > 64 KiB cap"
            );
        });
        let text_out = super::json_write_text(&big).expect("json_write_text");
        assert_eq!(text_out.len(), arc_out.len());
        super::trim_json_scratch_buf();
        super::JSON_WRITE_BUF.with(|cell| {
            assert_eq!(cell.borrow().capacity(), 0);
        });
    }

    #[test]
    fn slim_stdlib_groups_partition_all_builtins_exclusively() {
        use crate::stdlib::{
            builtin_defs, core_defs, crypto_defs, data_defs, db_defs, fs_defs, info_defs, io_defs,
            is_known_builtin_name, json_defs, math_defs, media_defs, net_defs,
            stdlib_group_for_name, tz_defs, unicode_defs, NativeDef,
        };
        use std::collections::HashSet;
        let groups: [(&str, Vec<NativeDef>); 12] = [
            ("io", io_defs()),
            ("math", math_defs()),
            ("json", json_defs()),
            ("fs", fs_defs()),
            ("net", net_defs()),
            ("db", db_defs()),
            ("media", media_defs()),
            ("tz", tz_defs()),
            ("unicode", unicode_defs()),
            ("crypto", crypto_defs()),
            ("data", data_defs()),
            ("info", info_defs()),
        ];
        let mut seen = HashSet::new();
        for (name, _) in core_defs() {
            assert_eq!(
                stdlib_group_for_name(name),
                None,
                "core native '{}' must not require an optional group",
                name
            );
            assert!(seen.insert(name), "duplicate core native '{}'", name);
        }
        for (gname, defs) in &groups {
            for &(name, _) in defs {
                assert_eq!(
                    stdlib_group_for_name(name),
                    Some(*gname),
                    "optional native '{}' misclassified",
                    name
                );
                assert!(
                    seen.insert(name),
                    "duplicate native '{}' across groups",
                    name
                );
            }
        }
        let all = builtin_defs();
        assert_eq!(all.len(), 344);
        assert_eq!(seen.len(), all.len());
        for &(name, _) in &all {
            assert!(
                is_known_builtin_name(name),
                "is_known_builtin_name must recognize '{}'",
                name
            );
        }
        assert!(!is_known_builtin_name("not_a_real_builtin"));
    }
}

/// Maximum nesting depth accepted by `json_parse` and `json_write`; deeper
/// input is a cycle or pathological nesting and gets a clean error instead
/// of a stack overflow / deadlock.
const JSON_MAX_DEPTH: usize = 512;

const JSON_DIGIT_PAIRS: &[u8; 200] = b"00010203040506070809\
10111213141516171819\
20212223242526272829\
30313233343536373839\
40414243444546474849\
50515253545556575859\
60616263646566676869\
70717273747576777879\
80818283848586878889\
90919293949596979899";

/// Fast zero-dependency decimal i64 formatter directly into `out: &mut Vec<u8>` (Track 3 RT-4).
#[cfg_attr(not(debug_assertions), inline(always))]
fn push_i64_decimal(n: i64, out: &mut JsonOut<'_>) -> Result<(), String> {
    if (0..10).contains(&n) {
        out.push(b'0' + n as u8)?;
        return Ok(());
    }
    if (10..100).contains(&n) {
        let p = (n as usize) * 2;
        out.extend_from_slice(&JSON_DIGIT_PAIRS[p..p + 2])?;
        return Ok(());
    }
    if (100..1000).contains(&n) {
        let u = n as usize;
        let q = u / 100;
        let p = (u - q * 100) * 2;
        out.extend_from_slice(&[b'0' + q as u8, JSON_DIGIT_PAIRS[p], JSON_DIGIT_PAIRS[p + 1]])?;
        return Ok(());
    }
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    let neg = n < 0;
    let mut u = n.unsigned_abs();
    while u >= 100 {
        let rem = (u % 100) as usize;
        u /= 100;
        let p = rem * 2;
        pos -= 2;
        buf[pos] = JSON_DIGIT_PAIRS[p];
        buf[pos + 1] = JSON_DIGIT_PAIRS[p + 1];
    }
    if u >= 10 {
        let p = (u as usize) * 2;
        pos -= 2;
        buf[pos] = JSON_DIGIT_PAIRS[p];
        buf[pos + 1] = JSON_DIGIT_PAIRS[p + 1];
    } else {
        pos -= 1;
        buf[pos] = b'0' + u as u8;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.extend_from_slice(&buf[pos..])
}

/// JSON string body escaper, shared by string values and map keys (keys were
/// previously written raw, so a key containing `"` produced invalid JSON).
/// Uses a byte-slice scan with bulk `extend_from_slice` copies into `Vec<u8>` (Track 3 RT-4).
#[cfg_attr(not(debug_assertions), inline(always))]
fn write_json_str(s: &str, out: &mut JsonOut<'_>) -> Result<(), String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = s.as_bytes();
    let Some(first_esc) = swar::find_json_escape_needed(bytes) else {
        out.push(b'"')?;
        out.extend_from_slice(bytes)?;
        out.push(b'"')?;
        return Ok(());
    };
    out.push(b'"')?;
    let mut start = 0usize;
    let mut pos = first_esc;
    loop {
        if start < pos {
            out.extend_from_slice(&bytes[start..pos])?;
        }
        let b = bytes[pos];
        match b {
            b'"' => out.extend_from_slice(b"\\\"")?,
            b'\\' => out.extend_from_slice(b"\\\\")?,
            b'\n' => out.extend_from_slice(b"\\n")?,
            b'\t' => out.extend_from_slice(b"\\t")?,
            b'\r' => out.extend_from_slice(b"\\r")?,
            _ => out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0x0f) as usize],
            ])?,
        }
        start = pos + 1;
        if let Some(rel) = swar::find_json_escape_needed(&bytes[start..]) {
            pos = start + rel;
        } else {
            break;
        }
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..])?;
    }
    out.push(b'"')
}

/// Write a map key without allocating an intermediate `MapKey::display()`
/// String. `display()` is `i.to_string()` / `b.to_string()` / `"null"` / the
/// raw string, and `write_json_str` only escapes `"`, `\` and control chars —
/// none of which can occur in a numeric / bool / null spelling, so the quoted
/// spellings below are byte-identical to the old path. String keys keep the
/// exact same escaping routine.
#[cfg_attr(not(debug_assertions), inline(always))]
fn write_json_key_ref(
    k: crate::value::collections::seq::MapKeyRef<'_>,
    out: &mut JsonOut<'_>,
) -> Result<(), String> {
    match k {
        crate::value::collections::seq::MapKeyRef::Str(s) => write_json_str(s.as_str(), out),
        crate::value::collections::seq::MapKeyRef::Null => out.extend_from_slice(b"\"null\""),
        crate::value::collections::seq::MapKeyRef::Bool(b) => {
            out.extend_from_slice(if b { b"\"true\"" } else { b"\"false\"" })
        }
        crate::value::collections::seq::MapKeyRef::Int(i) => {
            out.push(b'"')?;
            push_i64_decimal(i, out)?;
            out.push(b'"')
        }
    }
}

fn write_json_key(k: &MapKey, out: &mut JsonOut<'_>) -> Result<(), String> {
    match k {
        MapKey::Str(s) => write_json_str(s.as_str(), out),
        MapKey::Null => out.extend_from_slice(b"\"null\""),
        MapKey::Bool(b) => out.extend_from_slice(if *b { b"\"true\"" } else { b"\"false\"" }),
        MapKey::Int(i) => {
            out.push(b'"')?;
            push_i64_decimal(*i, out)?;
            out.push(b'"')
        }
    }
}

/// Whether `write_json` can emit `v` without re-entering a container lock.
/// Only the scalar arms qualify; `Option` is transparent (it recurses into a
/// scalar or writes `null`). Container children must use the snapshot-clone
/// fallback: recursing into a self-referential container while holding its
/// `Mutex` deadlocks, because the lock is not reentrant.
///
/// This predicate is deliberately conservative: any unrecognised variant
/// falls through to the original, byte-identical recursion path.
fn json_is_scalar(mut v: &Value) -> bool {
    loop {
        match v {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => {
                return true
            }
            Value::Option(Some(inner)) => v = &inner.0,
            Value::Option(None) => return true,
            _ => return false,
        }
    }
}

#[inline]
fn json_cycle_err() -> String {
    format!(
        "json_write: nesting deeper than {} levels (a self-referential container?)",
        JSON_MAX_DEPTH
    )
}

#[inline(never)]
fn write_json_float(f: f64, out: &mut JsonOut<'_>) -> Result<(), String> {
    if !f.is_finite() {
        return Err(format!(
            "json_write: float {} cannot be written as JSON (non-finite)",
            f
        ));
    }
    if f.fract() == 0.0 && (-1.0e15..=1.0e15).contains(&f) && (f != 0.0 || f.is_sign_positive()) {
        push_i64_decimal(f as i64, out)?;
        out.extend_from_slice(b".0")?;
    } else {
        let s = format!("{:?}", f);
        out.extend_from_slice(s.as_bytes())?;
    }
    Ok(())
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn write_json_vec(
    d: &crate::value::collections::VecData,
    out: &mut JsonOut<'_>,
    depth: usize,
) -> Result<(), String> {
    match d.storage() {
        crate::value::collections::VecStorage::Empty => {
            out.extend_from_slice(b"[]")?;
            Ok(())
        }
        crate::value::collections::VecStorage::Int(ints) => {
            out.reserve(ints.len().saturating_mul(4).min(65536).saturating_add(2));
            out.push(b'[')?;
            for (i, &n) in ints.iter().enumerate() {
                if i > 0 {
                    out.push(b',')?;
                }
                push_i64_decimal(n, out)?;
            }
            out.push(b']')?;
            Ok(())
        }
        crate::value::collections::VecStorage::Float(floats) => {
            out.reserve(floats.len().saturating_mul(6).min(65536).saturating_add(2));
            out.push(b'[')?;
            for (i, &f) in floats.iter().enumerate() {
                if i > 0 {
                    out.push(b',')?;
                }
                write_json_float(f, out)?;
            }
            out.push(b']')?;
            Ok(())
        }
        crate::value::collections::VecStorage::Any(items) => write_json_slice(items, out, depth),
    }
}

fn write_json_slice(items: &[Value], out: &mut JsonOut<'_>, depth: usize) -> Result<(), String> {
    out.reserve(items.len().saturating_mul(4).min(65536).saturating_add(2));
    out.push(b'[')?;
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',')?;
        }
        match item {
            Value::Null => out.extend_from_slice(b"null")?,
            Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" })?,
            Value::Int(n) => push_i64_decimal(*n, out)?,
            Value::Str(s) => write_json_str(s, out)?,
            Value::Map(d) if depth < JSON_MAX_DEPTH => {
                if let Some(guard) = d.try_borrow_single_thread() {
                    write_json_map(guard, out, depth + 1)?;
                } else {
                    write_json(item, out, depth + 1)?;
                }
            }
            _ => write_json(item, out, depth + 1)?,
        }
    }
    out.push(b']')?;
    Ok(())
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn write_json_map(
    m: &crate::value::collections::seq::MapData,
    out: &mut JsonOut<'_>,
    depth: usize,
) -> Result<(), String> {
    if !m.is_empty() && depth >= JSON_MAX_DEPTH {
        return Err(json_cycle_err());
    }
    out.push(b'{')?;
    for (i, (k, val)) in m.iter_entries().enumerate() {
        if i > 0 {
            out.push(b',')?;
        }
        write_json_key_ref(k, out)?;
        out.push(b':')?;
        match val {
            Value::Null => out.extend_from_slice(b"null")?,
            Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" })?,
            Value::Int(n) => push_i64_decimal(*n, out)?,
            Value::Str(s) => write_json_str(s, out)?,
            Value::List(d) | Value::VecDyn(d) if depth < JSON_MAX_DEPTH => {
                if let Some(guard) = d.try_borrow_single_thread() {
                    write_json_vec(guard, out, depth + 1)?;
                } else {
                    write_json(val, out, depth + 1)?;
                }
            }
            Value::Map(sub) if depth < JSON_MAX_DEPTH => {
                if let Some(guard) = sub.try_borrow_single_thread() {
                    write_json_map(guard, out, depth + 1)?;
                } else {
                    write_json(val, out, depth + 1)?;
                }
            }
            other => write_json(other, out, depth + 1)?,
        }
    }
    out.push(b'}')?;
    Ok(())
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn write_json_entries(
    entries: &[(MapKey, Value)],
    out: &mut JsonOut<'_>,
    depth: usize,
) -> Result<(), String> {
    if !entries.is_empty() && depth >= JSON_MAX_DEPTH {
        return Err(json_cycle_err());
    }
    out.push(b'{')?;
    for (i, (k, val)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(b',')?;
        }
        write_json_key(k, out)?;
        out.push(b':')?;
        match val {
            Value::Null => out.extend_from_slice(b"null")?,
            Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" })?,
            Value::Int(n) => push_i64_decimal(*n, out)?,
            Value::Str(s) => write_json_str(s, out)?,
            Value::List(d) | Value::VecDyn(d) if depth < JSON_MAX_DEPTH => {
                if let Some(guard) = d.try_borrow_single_thread() {
                    write_json_vec(guard, out, depth + 1)?;
                } else {
                    write_json(val, out, depth + 1)?;
                }
            }
            Value::Map(m) if depth < JSON_MAX_DEPTH => {
                if let Some(guard) = m.try_borrow_single_thread() {
                    write_json_map(guard, out, depth + 1)?;
                } else {
                    write_json(val, out, depth + 1)?;
                }
            }
            other => write_json(other, out, depth + 1)?,
        }
    }
    out.push(b'}')?;
    Ok(())
}

fn write_json(v: &Value, out: &mut JsonOut<'_>, depth: usize) -> Result<(), String> {
    if depth > JSON_MAX_DEPTH {
        return Err(json_cycle_err());
    }
    match v {
        Value::Null => out.extend_from_slice(b"null")?,
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" })?,
        Value::Int(i) => {
            push_i64_decimal(*i, out)?;
        }
        Value::Float(f) => write_json_float(*f, out)?,
        Value::Str(s) => write_json_str(s, out)?,
        Value::List(d) | Value::VecDyn(d) => {
            if let Some(guard) = d.try_borrow_single_thread() {
                return write_json_vec(guard, out, depth);
            }
            if !crate::value::is_multithreaded() {
                let guard = match d.try_lock() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::WouldBlock) => return Err(json_cycle_err()),
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                };
                return write_json_vec(&guard, out, depth);
            }
            let guard = crate::value::lock_ref(d);
            if guard
                .as_any_slice()
                .is_none_or(|s| s.iter().all(json_is_scalar))
            {
                write_json_vec(&guard, out, depth)?;
            } else {
                let items = guard.clone_items();
                drop(guard);
                write_json_slice(&items, out, depth)?;
            }
        }
        Value::Map(d) => {
            if let Some(guard) = d.try_borrow_single_thread() {
                return write_json_map(guard, out, depth);
            }
            if !crate::value::is_multithreaded() {
                let guard = match d.try_lock() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::WouldBlock) => return Err(json_cycle_err()),
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                };
                return write_json_map(&guard, out, depth);
            }
            let guard = crate::value::lock_ref(d);
            if guard.iter_values().all(json_is_scalar) {
                write_json_map(&guard, out, depth)?;
            } else {
                let entries = guard.clone_entries();
                drop(guard);
                write_json_entries(&entries, out, depth)?;
            }
        }
        Value::Option(o) => match o {
            Some(v) => write_json(&v.0, out, depth + 1)?,
            None => out.extend_from_slice(b"null")?,
        },
        other => {
            return Err(format!(
                "json_write: {} cannot be written as JSON",
                crate::value::type_name(other)
            ))
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ binary bytes & npy

/// `file_delete(path)` -> `ok(true)` when removed, `ok(false)` when it did not
/// exist, `err(msg)` on any other failure.
///
/// A file-backed store has to be able to revoke: truncating instead of
/// deleting leaves junk behind forever, and there is no shell to fall back on.
fn n_file_delete(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("file_delete", &args)?, "file_delete")?;
    match std::fs::remove_file(&path) {
        Ok(()) => collections::construct("ok", vec![Value::Bool(true)]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            collections::construct("ok", vec![Value::Bool(false)])
        }
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(
                format!("cannot delete '{}': {}", path, e).into(),
            )],
        ),
    }
}

/// `bytes_concat([b1, b2, ...])` -> `ok(bytes)`.
///
/// The one operation a byte-oriented protocol needs and the language cannot
/// express: `+` is not defined on `bytes`, and building a large payload by
/// pushing one int at a time is O(n) Value allocations.
fn n_bytes_concat(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("bytes_concat", &args)?;
    let items = match &v {
        Value::List(l) | Value::VecDyn(l) => l.lock().unwrap().clone_items(),
        other => vec![other.clone()],
    };
    let mut out: Vec<u8> = Vec::new();
    for item in items {
        match item {
            Value::Bytes(b) => out.extend_from_slice(&b.lock().unwrap()),
            Value::Str(s) => out.extend_from_slice(s.as_bytes()),
            other => {
                return Err(format!(
                    "bytes_concat expects bytes or strings, found {}",
                    crate::value::type_name(&other)
                ))
            }
        }
    }
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

/// `dir_create(path)` -> `ok(true)` when created, `ok(false)` when it already
/// existed, `err(msg)` otherwise. Creates parents.
fn n_dir_create(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("dir_create", &args)?, "dir_create")?;
    if std::path::Path::new(&path).is_dir() {
        return collections::construct("ok", vec![Value::Bool(false)]);
    }
    match std::fs::create_dir_all(&path) {
        Ok(()) => collections::construct("ok", vec![Value::Bool(true)]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(
                format!("cannot create '{}': {}", path, e).into(),
            )],
        ),
    }
}

/// `dir_remove(path)` -> `ok(true)` when removed, `ok(false)` when absent.
/// Recursive: a test fixture that leaves a directory behind is a bug.
fn n_dir_remove(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("dir_remove", &args)?, "dir_remove")?;
    if !std::path::Path::new(&path).exists() {
        return collections::construct("ok", vec![Value::Bool(false)]);
    }
    match std::fs::remove_dir_all(&path) {
        Ok(()) => collections::construct("ok", vec![Value::Bool(true)]),
        Err(e) => collections::construct(
            "err",
            vec![Value::Str(
                format!("cannot remove '{}': {}", path, e).into(),
            )],
        ),
    }
}

/// SEC-V4 (audit fix): read a file while enforcing `memory.allocation_cap_mb`,
/// `runtime.memory_limit_mb`, and the 256 MiB host-abort ceiling.
/// Checks file metadata up front (stopping sparse/huge files before any
/// allocation) AND bounds the actual read via `File::take(cap + 1)` so a
/// growing file or pipe cannot bypass the cap via TOCTOU.
pub(crate) fn read_file_bytes_capped(path: &str, who: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("{} '{}': {}", who, path, e))?;
    if let Ok(meta) = file.metadata() {
        let len = usize::try_from(meta.len()).map_err(|_| {
            format!(
                "{}: '{}' is {} bytes, over the allocation limit",
                who,
                path,
                meta.len()
            )
        })?;
        crate::budget::check_single_allocation(len)
            .map_err(|e| format!("{}: '{}': {}", who, path, e))?;
    }
    let cap = crate::budget::effective_single_allocation_cap();
    let mut buf = Vec::new();
    file.take(cap.saturating_add(1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{} '{}': {}", who, path, e))?;
    crate::budget::check_single_allocation(buf.len())
        .map_err(|e| format!("{}: '{}': {}", who, path, e))?;
    Ok(buf)
}

/// UTF-8 variant of [`read_file_bytes_capped`].
pub(crate) fn read_file_string_capped(path: &str, who: &str) -> Result<String, String> {
    let bytes = read_file_bytes_capped(path, who)?;
    String::from_utf8(bytes).map_err(|e| {
        format!(
            "{} '{}': stream did not contain valid UTF-8: {}",
            who, path, e
        )
    })
}

fn n_read_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("read_bytes", &args)?, "read_bytes")?;
    if let Err(msg) = file::check_reserved_windows_device(&path, "read_bytes") {
        return Ok(Value::err(Value::Str(msg.into())));
    }
    match read_file_bytes_capped(&path, "read_bytes") {
        Ok(data) => Ok(Value::ok(Value::Bytes(crate::value::new_acyclic_ref(data)))),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn n_write_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "write_bytes expects 2 arguments (path, bytes), got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "write_bytes")?;
    if let Err(msg) = file::check_reserved_windows_device(&path, "write_bytes") {
        return Ok(Value::err(Value::Str(msg.into())));
    }
    match &args[1] {
        Value::Bytes(b) => {
            let data = b.lock().unwrap().clone();
            match std::fs::write(&path, data) {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(
                    format!("cannot write to '{}': {}", path, e).into(),
                ))),
            }
        }
        other => Err(format!(
            "write_bytes expects a bytes value, found {}",
            crate::value::type_name(other)
        )),
    }
}

fn n_save_npy(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "save_npy expects 2 arguments (path, matrix_or_vector), got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "save_npy")?;
    match &args[1] {
        Value::Vector(v) => {
            let v = v.lock().unwrap();
            match collections::misc::save_npy_file(&path, &[v.data.len()], &v.data) {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(e.into()))),
            }
        }
        Value::Matrix(m) => {
            let m = m.lock().unwrap();
            match collections::misc::save_npy_file(&path, &[m.rows, m.cols], &m.data) {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(e.into()))),
            }
        }
        Value::List(l) | Value::VecDyn(l) => {
            // R15: accept plain 1D numeric lists `[1, 2.5, 3]` and rectangular
            // 2D numeric lists `[[1, 2], [3, 4]]` in addition to `vector`/`matrix`.
            let items = l.lock().unwrap().clone_items();
            let as_f64 = |v: &Value| -> Result<f64, String> {
                match v {
                    Value::Int(i) => Ok(*i as f64),
                    Value::Float(f) => Ok(*f),
                    other => Err(format!(
                        "save_npy list elements must be int or float, found {}",
                        crate::value::type_name(other)
                    )),
                }
            };
            let (shape, data): (Vec<usize>, Vec<f64>) =
                if matches!(items.first(), Some(Value::List(_) | Value::VecDyn(_))) {
                    let rows = items.len();
                    let mut cols: Option<usize> = None;
                    let mut flat = Vec::new();
                    for row_val in &items {
                        let row = match row_val {
                            Value::List(r) | Value::VecDyn(r) => r.lock().unwrap().clone_items(),
                            other => {
                                return Err(format!(
                                    "save_npy 2D list rows must all be lists, found {}",
                                    crate::value::type_name(other)
                                ))
                            }
                        };
                        match cols {
                            None => cols = Some(row.len()),
                            Some(c) if c != row.len() => {
                                return Err(format!(
                            "save_npy 2D list must be rectangular (expected {} columns, got {})",
                            c,
                            row.len()
                        ))
                            }
                            _ => {}
                        }
                        for cell in &row {
                            flat.push(as_f64(cell)?);
                        }
                    }
                    (vec![rows, cols.unwrap_or(0)], flat)
                } else {
                    let mut flat = Vec::with_capacity(items.len());
                    for cell in &items {
                        flat.push(as_f64(cell)?);
                    }
                    (vec![items.len()], flat)
                };
            match collections::misc::save_npy_file(&path, &shape, &data) {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(e.into()))),
            }
        }
        other => Err(format!(
            "save_npy expects a matrix, vector, or numeric list, found {}",
            crate::value::type_name(other)
        )),
    }
}

fn n_load_npy(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let path = want_str(&one("load_npy", &args)?, "load_npy")?;
    match collections::misc::load_npy_data(&path) {
        Ok(collections::misc::NpyLoaded::Vector(data)) => Ok(Value::ok(Value::Vector(
            crate::value::new_acyclic_ref(collections::misc::VectorData { data }),
        ))),
        Ok(collections::misc::NpyLoaded::Matrix { rows, cols, data }) => {
            Ok(Value::ok(Value::Matrix(crate::value::new_acyclic_ref(
                collections::misc::MatrixData { rows, cols, data },
            ))))
        }
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

// ------------------------------------------------------------------ csv

fn n_parse_csv(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "parse_csv expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let text = want_str(&args[0], "parse_csv")?;
    let mut delimiter = ',';
    let mut has_header = true;
    let mut infer_types = true;
    if args.len() == 2 && !matches!(args[1], Value::Null) {
        match &args[1] {
            Value::Map(m) => {
                let m = m.lock().unwrap();
                if let Some(i) = m.find(&MapKey::Str("delimiter".into())) {
                    if let Some(Value::Str(s)) = m.get_value_at(i) {
                        if let Some(ch) = s.chars().next() {
                            delimiter = ch;
                        }
                    }
                }
                if let Some(i) = m.find(&MapKey::Str("has_header".into())) {
                    if let Some(Value::Bool(b)) = m.get_value_at(i) {
                        has_header = *b;
                    }
                }
                if let Some(i) = m.find(&MapKey::Str("infer_types".into())) {
                    if let Some(Value::Bool(b)) = m.get_value_at(i) {
                        infer_types = *b;
                    }
                }
            }
            other => {
                return Err(format!(
                    "parse_csv options must be a map or null, found {}",
                    crate::value::type_name(other)
                ));
            }
        }
    }
    match csv::parse_csv_text_opts(&text, delimiter, has_header, infer_types) {
        Ok(v) => Ok(v),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn n_read_csv(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "read_csv expects 1 or 2 arguments, got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "read_csv")?;
    let text = match read_file_string_capped(&path, "read_csv") {
        Ok(s) => s,
        Err(e) => {
            return Ok(Value::err(Value::Str(e.into())));
        }
    };
    let mut parse_args = vec![Value::Str(text.into())];
    if args.len() == 2 {
        parse_args.push(args[1].clone());
    }
    n_parse_csv(_ctx, parse_args)
}

fn n_write_csv(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(3..=4).contains(&args.len()) {
        return Err(format!(
            "write_csv expects 3 or 4 arguments (path, headers, rows, opts?), got {}",
            args.len()
        ));
    }
    let path = want_str(&args[0], "write_csv")?;
    let headers = match &args[1] {
        Value::List(l) | Value::VecDyn(l) => l.lock().unwrap().clone_items(),
        Value::Tuple(t) => t.lock().unwrap().0.clone(),
        other => {
            return Err(format!(
                "write_csv headers expects a list, found {}",
                crate::value::type_name(other)
            ));
        }
    };
    let rows = match &args[2] {
        Value::List(l) | Value::VecDyn(l) => l.lock().unwrap().clone_items(),
        Value::Tuple(t) => t.lock().unwrap().0.clone(),
        other => {
            return Err(format!(
                "write_csv rows expects a list, found {}",
                crate::value::type_name(other)
            ));
        }
    };
    let mut delimiter = ',';
    let mut sanitize = false;
    if let Some(opt_val) = args.get(3) {
        match opt_val {
            Value::Null => {}
            Value::Map(m) => {
                let g = m.lock().unwrap();
                for (k, v) in g.iter_entries() {
                    match k.display().as_str() {
                        "sanitize" => match v {
                            Value::Bool(b) => sanitize = *b,
                            other => {
                                return Err(format!(
                                    "write_csv: opts['sanitize'] must be a bool, found {}",
                                    crate::value::type_name(other)
                                ));
                            }
                        },
                        "delimiter" => match v {
                            Value::Str(s) => {
                                let mut chars = s.chars();
                                match (chars.next(), chars.next()) {
                                    (Some(c), None) => delimiter = c,
                                    _ => {
                                        return Err(
                                            "write_csv: opts['delimiter'] must be a single character"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            other => {
                                return Err(format!(
                                    "write_csv: opts['delimiter'] must be a string, found {}",
                                    crate::value::type_name(other)
                                ));
                            }
                        },
                        other => {
                            return Err(format!("write_csv: unknown option '{}'", other));
                        }
                    }
                }
            }
            other => {
                return Err(format!(
                    "write_csv opts expects a map, found {}",
                    crate::value::type_name(other)
                ));
            }
        }
    }
    csv::write_csv_file_opts(&path, &headers, &rows, delimiter, sanitize)
}

// ------------------------------------------------------------------ regex

fn n_regex_match(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "regex_match expects 2 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_match")?;
    let text = want_str(&args[1], "regex_match")?;
    let m = regex::regex_match(&pat, &text)?;
    Ok(Value::Bool(m))
}

fn n_regex_find(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "regex_find expects 2 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_find")?;
    let text = want_str(&args[1], "regex_find")?;
    let found = regex::regex_find(&pat, &text)?;
    Ok(match found {
        Some(s) => Value::some(Value::Str(s.into())),
        None => Value::Option(None),
    })
}

fn n_regex_find_all(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "regex_find_all expects 2 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_find_all")?;
    let text = want_str(&args[1], "regex_find_all")?;
    let items = regex::regex_find_all(&pat, &text)?;
    Ok(collections::make_list(
        items.into_iter().map(|s| Value::Str(s.into())).collect(),
    ))
}

fn n_regex_replace(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 3 {
        return Err(format!(
            "regex_replace expects 3 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_replace")?;
    let text = want_str(&args[1], "regex_replace")?;
    let rep = want_str(&args[2], "regex_replace")?;
    let res = regex::regex_replace(&pat, &text, &rep)?;
    Ok(Value::Str(res.into()))
}

fn n_regex_split(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "regex_split expects 2 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_split")?;
    let text = want_str(&args[1], "regex_split")?;
    let parts = regex::regex_split(&pat, &text)?;
    Ok(collections::make_list(
        parts.into_iter().map(|s| Value::Str(s.into())).collect(),
    ))
}

fn n_regex_captures(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "regex_captures expects 2 arguments, got {}",
            args.len()
        ));
    }
    let pat = want_str(&args[0], "regex_captures")?;
    let text = want_str(&args[1], "regex_captures")?;
    match regex::regex_captures(&pat, &text)? {
        Some(groups) => {
            let vals: Vec<Value> = groups
                .into_iter()
                .map(|g| match g {
                    Some(s) => Value::Str(s.into()),
                    None => Value::Null,
                })
                .collect();
            collections::construct("some", vec![collections::make_list(vals)])
        }
        None => collections::construct("none", vec![]),
    }
}

// ------------------------------------------------------------------ datetime

/// `now_ms()` - a monotonic millisecond clock, for measuring elapsed time.
fn n_now_ms(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("now_ms expects 0 arguments, got {}", args.len()));
    }
    Ok(Value::Int(crate::sched::now_ms()))
}

/// `now_us()` - a monotonic microsecond clock, for sub-millisecond timing (LB-43).
fn n_now_us(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("now_us expects 0 arguments, got {}", args.len()));
    }
    Ok(Value::Int(crate::sched::now_us()))
}

/// `now_ns()` - a monotonic nanosecond clock, for high-resolution timing (LB-43).
fn n_now_ns(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("now_ns expects 0 arguments, got {}", args.len()));
    }
    Ok(Value::Int(crate::sched::now_ns()))
}

fn n_unix_time(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("unix_time takes 0 arguments, got {}", args.len()));
    }
    Ok(Value::Int(datetime::unix_time()))
}

fn n_unix_ms(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !args.is_empty() {
        return Err(format!("unix_ms takes 0 arguments, got {}", args.len()));
    }
    Ok(Value::Int(datetime::unix_ms()))
}

/// Normalize a Unix timestamp to seconds (`R5`).
///
/// `datetime_parts` and `format_datetime` take Unix seconds (`unix_time()`),
/// which stays below `1e11` through year `5138`. Callers frequently pass
/// `unix_ms()` (`~1.7e12`) directly, which previously formatted as year `58895`;
/// converting values with `|ts| >= 1e11` from milliseconds to seconds fixes
/// that mismatch while leaving every second-resolution timestamp untouched.
#[inline]
fn normalize_unix_timestamp_secs(ts: i64) -> i64 {
    const MS_THRESHOLD: i64 = 100_000_000_000;
    if ts.saturating_abs() >= MS_THRESHOLD {
        ts.div_euclid(1000)
    } else {
        ts
    }
}

fn n_datetime_parts(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let sec =
        normalize_unix_timestamp_secs(want_int(&one("datetime_parts", &args)?, "datetime_parts")?);
    // The configured default timezone (`runtime.timezone`) shifts the parts;
    // UTC (the default) keeps the exact pre-configuration behavior.
    let (offset, _abbr) = tz::default_zone(sec).unwrap_or((0, "UTC".to_string()));
    let (year, month, day, hour, minute, second, weekday) =
        datetime::datetime_parts(sec.saturating_add(offset as i64));
    let entries = vec![
        (MapKey::Str("year".into()), Value::Int(year)),
        (MapKey::Str("month".into()), Value::Int(month as i64)),
        (MapKey::Str("day".into()), Value::Int(day as i64)),
        (MapKey::Str("hour".into()), Value::Int(hour)),
        (MapKey::Str("minute".into()), Value::Int(minute)),
        (MapKey::Str("second".into()), Value::Int(second)),
        (MapKey::Str("weekday".into()), Value::Int(weekday)),
    ];
    Ok(Value::Map(new_ref(collections::MapData::from_entries(
        entries,
    ))))
}

fn n_datetime_from_parts(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 6 {
        return Err(format!(
            "datetime_from_parts expects 6 arguments (year, month, day, hour, minute, second), got {}",
            args.len()
        ));
    }
    let y = want_int(&args[0], "datetime_from_parts")?;
    let m = want_int(&args[1], "datetime_from_parts")?;
    let d = want_int(&args[2], "datetime_from_parts")?;
    let h = want_int(&args[3], "datetime_from_parts")?;
    let min = want_int(&args[4], "datetime_from_parts")?;
    let s = want_int(&args[5], "datetime_from_parts")?;
    let ts = datetime::datetime_from_parts(y, m, d, h, min, s)?;
    // The civil parts are interpreted in the configured default timezone
    // (UTC keeps the plain conversion). The offset is read at the naive-UTC
    // instant: exact for fixed offsets and UTC, an approximation for
    // DST-zone instants inside the gap/overlap.
    let ts = match tz::default_zone(ts) {
        Some((offset, _)) => ts.saturating_sub(offset as i64),
        None => ts,
    };
    Ok(Value::Int(ts))
}

fn n_format_datetime(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "format_datetime expects 2 arguments, got {}",
            args.len()
        ));
    }
    let sec = normalize_unix_timestamp_secs(want_int(&args[0], "format_datetime")?);
    let fmt = want_str(&args[1], "format_datetime")?;
    // The configured default timezone localizes the output; `%z`/`%Z` name
    // the zone in effect (UTC keeps `+0000`/`UTC`).
    let (offset, abbr) = tz::default_zone(sec).unwrap_or((0, "UTC".to_string()));
    Ok(Value::Str(
        datetime::format_parts(sec.saturating_add(offset as i64), offset, &abbr, &fmt).into(),
    ))
}

fn n_is_ok(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("is_ok", &args)?;
    match v {
        Value::Result(r) => Ok(Value::Bool(r.is_ok())),
        _ => Ok(Value::Bool(false)),
    }
}

fn n_is_err(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let v = one("is_err", &args)?;
    match v {
        Value::Result(r) => Ok(Value::Bool(r.is_err())),
        _ => Ok(Value::Bool(false)),
    }
}

#[cfg(test)]
mod runtime_cache_tests {
    use super::*;

    /// `SPID3R_CACHE_DIR` is process-global, so the cases below must not run
    /// concurrently with each other.
    static SUITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spid3r-runtime-cache-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("SPID3R_CACHE_DIR", &dir);
        dir
    }

    fn cleanup(dir: &std::path::Path) {
        std::env::remove_var("SPID3R_CACHE_DIR");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extraction_lands_under_the_content_hash() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("layout");
        let data = b"fake-runtime-bytes".to_vec();
        let (exe, freshly_extracted) = cache_runtime(&data).expect("extract");
        assert!(freshly_extracted, "a first extraction writes the file");
        assert!(exe.is_file());
        assert_eq!(
            exe.parent().unwrap().file_name().unwrap().to_string_lossy(),
            sha256_hex(&data),
            "the directory is keyed by the SHA-256 of the content"
        );
        assert_eq!(sha256_hex(&data).len(), 64);
        assert_eq!(std::fs::read(&exe).unwrap(), data);
        // A second call finds the file it just wrote and does not rewrite it.
        let (again, rewritten) = cache_runtime(&data).expect("reuse");
        assert_eq!(again, exe);
        assert!(!rewritten, "a warm cache is not a fresh extraction");
        cleanup(&root);
    }

    /// Two launches of the same app at the same moment are ordinary, and both
    /// must come out with one intact runtime — not a half-written executable.
    #[test]
    fn concurrent_extractions_produce_one_intact_copy() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("concurrent");
        let data: Vec<u8> = (0..512 * 1024).map(|i| (i % 251) as u8).collect();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let data = data.clone();
            handles.push(std::thread::spawn(move || {
                cache_runtime(&data).map(|(path, _)| path)
            }));
        }
        let mut paths = Vec::new();
        for h in handles {
            paths.push(h.join().expect("no panic").expect("every launch succeeds"));
        }
        assert!(
            paths.windows(2).all(|w| w[0] == w[1]),
            "all launches must agree on one path: {:?}",
            paths
        );
        assert_eq!(std::fs::read(&paths[0]).unwrap(), data);
        // No temporary files may be left behind.
        let leftovers: Vec<_> = std::fs::read_dir(paths[0].parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{:?}", leftovers);
        cleanup(&root);
    }

    /// The directory name is a content hash, so a same-size file with different
    /// bytes is not the runtime we asked for. Executing it would run whatever
    /// another local process planted in the cache.
    #[test]
    fn a_forged_cached_runtime_is_replaced() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("forged");
        let data = b"the-real-runtime".to_vec();
        let (exe, _) = cache_runtime(&data).expect("extract");

        // Same length, different bytes: a length check alone would accept it,
        // and so would any invertible hash of the content.
        let forged = vec![b'X'; data.len()];
        std::fs::write(&exe, &forged).expect("overwrite with same size");
        assert_eq!(std::fs::read(&exe).unwrap(), forged);
        assert_eq!(
            cached_runtime_state(&exe, &data, &runtime_key(&data)),
            CacheState::Mismatch,
            "a same-size impostor must not read as intact"
        );

        let (exe, replaced) = cache_runtime(&data).expect("re-extract");
        assert!(replaced, "the impostor is replaced, not reused");
        assert_eq!(std::fs::read(&exe).unwrap(), data, "forged copy replaced");
        assert_eq!(
            cached_runtime_state(&exe, &data, &runtime_key(&data)),
            CacheState::Intact
        );
        cleanup(&root);
    }

    /// A file that cannot be read is not a file that is wrong — but it is also
    /// not a file that may be run. "Make it unreadable" is something an
    /// attacker with cache write access can arrange (deny read, allow
    /// execute), so the unverifiable copy is skipped, not trusted; the bytes we
    /// carry are unpacked beside it instead, which also keeps a scanner's
    /// temporary lock from costing the launch.
    #[test]
    fn an_unreadable_cached_runtime_is_never_executed() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("unreadable");
        let data = b"the-real-runtime".to_vec();
        let key = runtime_key(&data);
        let dir = root.join("runtime").join(&key);
        std::fs::create_dir_all(&dir).unwrap();
        // A directory at the executable's path cannot be read as a file, which
        // is the portable stand-in for a sharing violation.
        let unreadable = dir.join(runtime_file_name());
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::write(unreadable.join("held"), b"x").unwrap();
        assert_eq!(
            cached_runtime_state(&unreadable, &data, &key),
            CacheState::Unreadable
        );

        let (path, written) =
            cache_runtime(&data).expect("a locked entry must not cost the launch");
        assert_ne!(path, unreadable, "the unverifiable file must not be run");
        assert!(written, "a fresh copy is extracted instead");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            data,
            "what runs is the runtime we carry"
        );
        assert!(unreadable.is_dir(), "the locked entry is left alone");
        assert_eq!(
            path.parent().unwrap().parent().unwrap(),
            root.join("runtime"),
            "the fresh copy still lives in the cache, so pruning can reclaim it"
        );
        cleanup(&root);
    }

    /// A missing cache is the ordinary first-launch case.
    #[test]
    fn a_missing_runtime_is_reported_as_missing() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("missing");
        let data = b"the-real-runtime".to_vec();
        let exe = root
            .join("runtime")
            .join(runtime_key(&data))
            .join(runtime_file_name());
        assert_eq!(
            cached_runtime_state(&exe, &data, &runtime_key(&data)),
            CacheState::Missing
        );
        cleanup(&root);
    }

    /// Every rebuild produces a new hash directory; without pruning the cache
    /// grows by a full runtime (~10 MB) per build, forever.
    #[test]
    fn old_runtimes_are_pruned_but_recent_ones_survive() {
        let _serial = SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch("prune");
        let runtime_root = root.join("runtime");
        std::fs::create_dir_all(&runtime_root).unwrap();
        // Five older builds, distinguishable only by mtime.
        for i in 0..5 {
            let dir = runtime_root.join(format!("old{i:016x}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(runtime_file_name()), b"old").unwrap();
            let when =
                std::time::SystemTime::now() - std::time::Duration::from_secs(3600 * (10 - i));
            let _ = filetime_set(&dir, when);
        }
        let (exe, _) = cache_runtime(b"current-runtime").expect("extract");
        let current = exe
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let mut names: Vec<String> = std::fs::read_dir(&runtime_root)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert!(names.contains(&current), "the current runtime must stay");
        assert_eq!(
            names.len(),
            3,
            "current + two most recent others: {:?}",
            names
        );
        cleanup(&root);
    }

    /// Best-effort mtime adjustment for the pruning test (no external crates).
    fn filetime_set(dir: &std::path::Path, _when: std::time::SystemTime) -> std::io::Result<()> {
        // Directory mtimes cannot be set portably without a dependency; the
        // pruning order falls back to creation order, which is enough here:
        // touch the file so `modified()` is populated at all.
        let f = dir.join(runtime_file_name());
        if f.is_file() {
            let bytes = std::fs::read(&f)?;
            std::fs::write(&f, bytes)?;
        }
        Ok(())
    }
}

/// `resolve_runtime` decides which binary the launcher will start. It must
/// never start one itself: that is what keeps a corrupt payload from becoming
/// "run whatever `spid3r.exe` this machine happens to have".
#[cfg(test)]
mod launch_resolution_tests {
    use super::*;

    /// `SPID3R_EXE` is process-global, so these cases must not overlap.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spid3r-launch-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An exe whose trailer says "payload here" but whose body cannot be
    /// parsed: exactly what a truncated or bit-rotted app looks like.
    fn write_corrupt_payload(exe: &std::path::Path) {
        let mut bytes = vec![0u8; 64];
        bytes.extend_from_slice(b"SPID3R-PAYLOAD01");
        bytes.extend_from_slice(&8u64.to_le_bytes());
        std::fs::write(exe, &bytes).unwrap();
    }

    /// The regression test for the redirect: with a perfectly usable installed
    /// runtime available, a corrupt payload must still be a hard error. If the
    /// old `.ok().flatten()` fallback came back, this would return
    /// `Ok(<sentinel>)` and the launcher would spawn it.
    #[test]
    fn a_corrupt_payload_does_not_fall_back_to_an_installed_runtime() {
        let _serial = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("corrupt");
        let sentinel = dir.join("installed").join("spid3r.exe");
        std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        std::fs::write(&sentinel, b"a perfectly good runtime").unwrap();

        let previous = std::env::var_os("SPID3R_EXE");
        std::env::set_var("SPID3R_EXE", &sentinel);

        let corrupt = dir.join("corrupt.exe");
        write_corrupt_payload(&corrupt);
        let err = resolve_runtime(&corrupt, false).expect_err("a corrupt payload must not resolve");
        assert!(err.contains("corrupt"), "{}", err);
        assert!(err.contains("refusing to fall back"), "{}", err);
        assert!(
            !err.contains(&sentinel.display().to_string()),
            "the installed runtime must not even be considered: {}",
            err
        );

        // The same environment, minus the payload: the fallback is still the
        // documented behaviour for an app that carries nothing.
        let plain = dir.join("plain.exe");
        std::fs::write(&plain, vec![0u8; 512]).unwrap();
        let (resolved, extracted) = resolve_runtime(&plain, false).expect("no payload, no problem");
        assert_eq!(resolved, sentinel, "a payload-free app uses the install");
        assert!(!extracted);

        // ... but the strict form — what the generated launcher stub calls —
        // refuses, because that build is supposed to carry a payload. Stripping
        // the 24-byte trailer is exactly this case.
        let err = resolve_runtime(&plain, true)
            .expect_err("a strict launcher must not fall back to an installed runtime");
        assert!(err.contains("missing or truncated"), "{}", err);
        assert!(
            !err.contains(&sentinel.display().to_string()),
            "the installed runtime must not even be considered: {}",
            err
        );

        match previous {
            Some(v) => std::env::set_var("SPID3R_EXE", v),
            None => std::env::remove_var("SPID3R_EXE"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ------------------------------------------------------- runtime config/info

fn n_spid3rinfo(ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    crate::runtime_info::n_spid3rinfo(ctx, args)
}

fn n_config_get(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.is_empty() || args.len() > 1 {
        return Err(format!("config_get expects 1 argument, got {}", args.len()));
    }
    let key = want_str(&args[0], "config_get")?;
    match crate::config::get(&key) {
        Some(v) => {
            let redacted = crate::runtime_info::redact_value(&key, &v);
            Ok(Value::Str(redacted.into()))
        }
        None => Ok(Value::Null),
    }
}

fn n_config_set(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 2 {
        return Err(format!(
            "config_set expects 2 arguments, got {}",
            args.len()
        ));
    }
    let key = want_str(&args[0], "config_set")?;
    let value = want_str(&args[1], "config_set")?;
    if let Some(spec) = crate::config::schema::known_key(&key) {
        if spec.frozen
            || matches!(
                key.as_str(),
                "memory.allocation_cap_mb"
                    | "memory.max_steps"
                    | "memory.max_call_depth"
                    | "runtime.wall_clock_limit_ms"
                    | "runtime.memory_limit_mb"
            )
        {
            return Err(format!(
                "config_set: '{}' cannot be changed at runtime by a script",
                key
            ));
        }
    }
    crate::config::set_live(&key, &value)?;
    Ok(Value::Bool(true))
}

fn n_config_reload(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    collections::want("config_reload", &args, 0)?;
    let cfg = crate::config::reload();
    if crate::config::pin_failed(&cfg) {
        return Err(crate::config::pin_problems(&cfg).join("; "));
    }
    // SEC-04: refresh the path/capability policy from the reloaded snapshot.
    // The reload may only tighten; a loosening attempt is an error and keeps
    // the stricter policy active.
    crate::stdlib::fs_policy::reload_policy()?;
    Ok(Value::Str(
        cfg.path
            .map(|p| p.display().to_string())
            .unwrap_or_default()
            .into(),
    ))
}

// ------------------------------------------------------------------- sandbox

/// `spid3r run --sandbox`: when armed, every native that touches the
/// file system, the network or child processes is installed as a stub that
/// fails with a catchable `sandboxed: ... denied` error. Armed once by the
/// CLI before any engine installs its globals; every engine inherits it
/// because they all build their natives from [`native_defs`].
static SANDBOX_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Arm the sandbox for the rest of the process (`spid3r run --sandbox`).
///
/// SEC-03/SEC-06: one-way (`SeqCst`, never cleared) and loud on misuse —
/// if any builtin native was already resolved into the non-sandbox table, the
/// process may have run trusted code with the normal map, so arming now is a
/// host bug rather than a silent policy switch. Embedders that need mixed
/// trusted/untrusted engines must use separate processes or `Engine::deny*`.
pub fn arm_sandbox() {
    let was = SANDBOX_ARMED.swap(true, std::sync::atomic::Ordering::SeqCst);
    if !was && NORMAL_NATIVE_MAP.get().is_some() {
        panic!(
            "arm_sandbox() called after builtin natives were already resolved in non-sandbox mode; arm the sandbox before running any script"
        );
    }
}

/// Whether the sandbox is armed.
pub fn sandbox_armed() -> bool {
    SANDBOX_ARMED.load(std::sync::atomic::Ordering::Acquire)
}

fn sandbox_fs_stub(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: filesystem access denied".to_string())
}

fn sandbox_net_stub(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: network access denied".to_string())
}

fn sandbox_process_stub(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: process access denied".to_string())
}

fn sandbox_env_stub(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: environment access denied".to_string())
}

fn sandbox_gui_stub(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: desktop OS control denied under --sandbox / security policy".to_string())
}

/// The stub that answers for a sandboxed or `security.deny_*`-blocked native,
/// or `None` when the name is permitted. The deny groups reuse the embedding
/// API's capability lists so `--sandbox`, `security.deny_*`, and
/// `Engine::deny*` enforce identical capability boundaries.
fn capability_stub(
    name: &str,
    deny_fs: bool,
    deny_net: bool,
    deny_proc: bool,
    deny_env: bool,
    deny_gui: bool,
) -> Option<crate::vm::NativeImpl> {
    use crate::embed::Capability;
    if deny_fs && Capability::FileSystem.natives().contains(&name) {
        return Some(sandbox_fs_stub);
    }
    if deny_net && Capability::Network.natives().contains(&name) {
        return Some(sandbox_net_stub);
    }
    if deny_proc && Capability::Process.natives().contains(&name) {
        return Some(sandbox_process_stub);
    }
    if deny_env && Capability::Environment.natives().contains(&name) {
        return Some(sandbox_env_stub);
    }
    if deny_gui && Capability::Gui.natives().contains(&name) {
        return Some(sandbox_gui_stub);
    }
    None
}

#[cfg(test)]
mod arity_sweep_tests {
    use super::*;

    /// AUD-DX-04: every non-variadic builtin native must reject excess arguments
    /// instead of silently ignoring them.
    #[test]
    fn all_non_variadic_natives_reject_excess_arguments() {
        const VARIADIC: &[&str] = &[
            "print",
            "println",
            "eprint",
            "min",
            "max",
            "path_join",
            "select",
            "list",
            "vec",
            "stack",
            "queue",
            "deque",
            "linked_list",
            "singly_linked_list",
            "doubly_linked_list",
            "map",
            "module_namespace",
            "set",
            "tuple",
            "vector",
            "bytes",
            "bag",
            "array",
            "binary_tree",
            "format",
        ];

        let sched = crate::sched::Scheduler::shared();
        let ctx = NativeCtx { sched };
        let excess: Vec<Value> = (0..10).map(Value::Int).collect();
        let mut failures = Vec::new();
        for (name, func) in native_defs() {
            if VARIADIC.contains(&name) {
                continue;
            }
            match func(&ctx, excess.clone()) {
                Ok(_) => failures.push((name, "returned Ok".to_string())),
                Err(msg) => {
                    let lower = msg.to_ascii_lowercase();
                    if !lower.contains("argument")
                        && !lower.contains("arg")
                        && !lower.contains("takes")
                        && !lower.contains("arity")
                        && !lower.contains("disabled")
                        && !lower.contains("tls")
                        && !lower.contains("not supported")
                    {
                        failures.push((name, msg));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "non-variadic natives did not report an arity error for 10 arguments: {:?}",
            failures
        );
    }

    #[test]
    fn embedded_stdlib_marker_paths_resolve_and_respect_sandbox() {
        let sched = crate::sched::Scheduler::shared();
        let ctx = NativeCtx { sched };

        assert!(matches!(
            n_file_exists(&ctx, vec![Value::Str("<stdlib>/uuid.matrix".into())]).unwrap(),
            Value::Bool(true)
        ));
        assert!(matches!(
            n_file_exists(&ctx, vec![Value::Str("<stdlib>/nope.matrix".into())]).unwrap(),
            Value::Bool(false)
        ));
        assert!(matches!(
            n_file_exists(&ctx, vec![Value::Str("<stdlib>/../Cargo.toml".into())]).unwrap(),
            Value::Bool(false)
        ));

        let ok_res = n_read_file(&ctx, vec![Value::Str("<stdlib>/uuid.matrix".into())]).unwrap();
        assert!(matches!(
            n_is_ok(&ctx, vec![ok_res.clone()]).unwrap(),
            Value::Bool(true)
        ));
        let expected_ok = collections::construct(
            "ok",
            vec![Value::Str(
                crate::stdlib_embed::source("uuid").unwrap().into(),
            )],
        )
        .unwrap();
        assert!(values_equal(&ok_res, &expected_ok));

        for bad in [
            "<stdlib>/nope.matrix",
            "<stdlib>/../Cargo.toml",
            "<stdlib>/",
        ] {
            let err_res = n_read_file(&ctx, vec![Value::Str(bad.into())]).unwrap();
            assert!(
                matches!(n_is_err(&ctx, vec![err_res]).unwrap(), Value::Bool(true)),
                "expected err for {bad}"
            );
        }

        // Sandbox / Capability::FileSystem must still block <stdlib>/ access.
        let engine = crate::embed::Engine::new().deny(crate::embed::Capability::FileSystem);
        let out = engine
            .run(
                "sandbox_stdlib_marker",
                r#"fn main() -> int {
                    try { let _ = read_file("<stdlib>/uuid.matrix"); return 1; } catch (e) { println("denied_read"); }
                    try { let _ = file_exists("<stdlib>/uuid.matrix"); return 2; } catch (e) { println("denied_exists"); }
                    return 0;
                }"#,
            )
            .expect("script runs");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.output, "denied_read\ndenied_exists\n");
    }

    #[test]
    fn chunk_uses_gui_and_payload_console_detection() {
        // Pure console bytecode must NOT be flagged as GUI.
        let console_prog = crate::parser::parse_file(
            "fn main() -> int { println(\"hello\"); return 0; }",
            std::sync::Arc::from("console_test.matrix"),
        )
        .expect("parse console");
        let (console_func, _) =
            crate::vm::compile_program(&console_prog, "console_test.matrix", &[]).expect("compile");
        assert!(!chunk_uses_gui(&console_func.chunk));

        // Inline-HTML GUI bytecode using `gui_title` / `gui_size` / `gui_set_html`
        // (previously missed because stale `gui_set_title`/`gui_set_size` names were checked)
        // MUST be detected by `chunk_uses_gui` and rejected by `payload_is_console_bytecode`.
        let gui_prog = crate::parser::parse_file(
            r#"fn main() -> int {
                gui_title("Inline App");
                gui_size(800, 600);
                gui_set_html("<h1>Hi</h1>");
                return 0;
            }"#,
            std::sync::Arc::from("inline_gui_test.matrix"),
        )
        .expect("parse gui");
        let (gui_func, _) = crate::vm::compile_program(&gui_prog, "inline_gui_test.matrix", &[])
            .expect("compile gui");
        assert!(chunk_uses_gui(&gui_func.chunk));

        // Also verify payload_is_console_bytecode on temporary stub files.
        let dir = std::env::temp_dir().join(format!("spid3r_p4_1_detect_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let console_bin = dir.join("console.bin");
        let gui_bin = dir.join("gui.bin");
        std::fs::write(&console_bin, b"STUB").unwrap();
        std::fs::write(&gui_bin, b"STUB").unwrap();
        let console_bc = crate::vm::bytecode::serialize_vmfunc(&console_func);
        let gui_bc = crate::vm::bytecode::serialize_vmfunc(&gui_func);
        crate::native::payload::append(&console_bin, &[("main.matrixc".to_string(), console_bc)])
            .unwrap();
        crate::native::payload::append(&gui_bin, &[("main.matrixc".to_string(), gui_bc)]).unwrap();

        assert!(payload_is_console_bytecode(&console_bin));
        assert!(!payload_is_console_bytecode(&gui_bin));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod sandbox_process_tests {
    use super::*;

    /// FS-03: `--sandbox` is a capability filter, and every native in the
    /// `Capability::Process` list (spawn_process, exec_capture, exec_shell,
    /// proc_spawn, run_payload, ...) must be replaced by the process-denial
    /// stub when the sandbox is armed.
    #[test]
    fn sandbox_denies_every_process_capability_native() {
        use crate::embed::Capability;
        let mut defs = builtin_defs();
        apply_policy_to_defs(&mut defs, true, Some(fs_policy::guarded));
        for &name in Capability::Process.natives() {
            let (_, func) = defs
                .iter()
                .find(|(n, _)| *n == name)
                .unwrap_or_else(|| panic!("builtin native '{}' missing", name));
            assert!(
                std::ptr::fn_addr_eq(*func, sandbox_process_stub as crate::vm::NativeImpl),
                "{} must be denied under --sandbox",
                name
            );
        }
    }
}
