//! PostgreSQL client over wire protocol v3.
//!
//! Supports `SSLRequest` TLS (`sslmode`: `"prefer"` / `"require"` / `"disable"`
//! via OS `native-tls` under `--features tls`), authentication (trust,
//! cleartext, MD5, SCRAM-SHA-256), Simple Query Protocol, and Extended Query
//! Protocol (`Parse`/`Bind`/`Describe`/`Execute`/`Sync` parameterized queries).
//!
//! NET-09/DB-03: `opts` also accepts the same TLS client options as the HTTP
//! and WebSocket natives (`ca_cert`, `ca_pem`, `client_pkcs12`,
//! `client_passphrase`, `min_protocol`, `insecure_skip_verify`) plus
//! `tls_host` for SNI/hostname verification. When `sslmode` is omitted and a
//! password is supplied the default is `"require"` (an active downgrade to
//! cleartext is refused); explicitly choosing `"prefer"` or `"disable"` with
//! a password emits a warning.
//!
//! Values come back typed where the column's type OID says so: int2/int4/int8
//! -> int, float4/float8 -> float, numeric -> exact string (no f64 precision
//! loss), bytea -> bytes, bool -> bool, NULL -> null, everything else -> string.

use crate::stdlib::digest::{hex, md5_bytes};
use crate::value::collections::seq::make_list;
use crate::value::{new_acyclic_ref, MapKey, NativeCtx, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

enum PgStream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            PgStream::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.flush(),
        }
    }
}

fn table() -> &'static Mutex<HashMap<i64, Arc<Mutex<PgStream>>>> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Mutex<HashMap<i64, Arc<Mutex<PgStream>>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_handle() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const PROTOCOL_V3: u32 = 196608; // 3 << 16
#[cfg(feature = "tls")]
const SSL_REQUEST_CODE: u32 = 80877103; // (1234 << 16) | 5679

/// Column type OIDs we convert from their text form.
const OID_BOOL: u32 = 16;
const OID_BYTEA: u32 = 17;
const OID_INT8: u32 = 20;
const OID_INT2: u32 = 21;
const OID_INT4: u32 = 23;
const OID_FLOAT4: u32 = 700;
const OID_FLOAT8: u32 = 701;
const OID_NUMERIC: u32 = 1700;

fn get_stream(id: i64, who: &str) -> Result<Arc<Mutex<PgStream>>, String> {
    table()
        .lock()
        .unwrap()
        .get(&id)
        .cloned()
        .ok_or_else(|| format!("{}: handle {} is not open", who, id))
}

// ------------------------------------------------------------------ framing

/// Hard cap on one server message. A hostile server can otherwise name a
/// 4 GiB length in a 5-byte header and abort the client on the allocation
/// before a single byte is read.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// One server message: type byte + payload.
struct Message {
    kind: u8,
    payload: Vec<u8>,
}

fn read_message<R: Read>(stream: &mut R) -> Result<Message, String> {
    let mut head = [0u8; 5];
    stream
        .read_exact(&mut head)
        .map_err(|e| format!("postgres read: {}", e))?;
    let kind = head[0];
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len < 4 {
        return Err(format!(
            "postgres: message '{}' has an impossible length",
            kind as char
        ));
    }
    if len - 4 > MAX_MESSAGE_BYTES {
        return Err(format!(
            "postgres: message '{}' is too large ({} bytes)",
            kind as char, len
        ));
    }
    let payload = {
        let mut buf = vec![0u8; len - 4];
        stream
            .read_exact(&mut buf)
            .map_err(|e| format!("postgres read: {}", e))?;
        buf
    };
    Ok(Message { kind, payload })
}

fn write_message<R: Write>(stream: &mut R, kind: u8, payload: &[u8]) -> Result<(), String> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(kind);
    out.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(payload);
    stream
        .write_all(&out)
        .map_err(|e| format!("postgres write: {}", e))
}

/// Write a StartupMessage (or any message without a type byte): just the
/// 4-byte length followed by the payload. The regular writer prepends a type
/// byte, which is wrong for the startup packet.
fn write_startup(stream: &mut PgStream, payload: &[u8]) -> Result<(), String> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(payload);
    stream
        .write_all(&out)
        .map_err(|e| format!("postgres write: {}", e))
}

/// A C-string inside a payload: bytes up to the NUL, and how far it read.
fn cstr(payload: &[u8], at: usize) -> Result<(String, usize), String> {
    if at > payload.len() {
        return Err("postgres: truncated message".to_string());
    }
    let end = payload[at..]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| "postgres: unterminated string in message".to_string())?
        + at;
    Ok((
        String::from_utf8_lossy(&payload[at..end]).into_owned(),
        end + 1,
    ))
}

/// Big-endian u16 at `at`. A hostile or broken server can send a message
/// shorter than the fixed fields the reader expects; indexing it directly
/// panics the client process.
fn be16(payload: &[u8], at: usize) -> Result<u16, String> {
    let end = at
        .checked_add(2)
        .ok_or("postgres: message offset overflow")?;
    if end > payload.len() {
        return Err("postgres: truncated message".to_string());
    }
    Ok(u16::from_be_bytes([payload[at], payload[end - 1]]))
}

/// Big-endian u32 at `at`, with the same truncation guarantee as `be16`.
fn be32(payload: &[u8], at: usize) -> Result<u32, String> {
    let end = at
        .checked_add(4)
        .ok_or("postgres: message offset overflow")?;
    if end > payload.len() {
        return Err("postgres: truncated message".to_string());
    }
    Ok(u32::from_be_bytes([
        payload[at],
        payload[at + 1],
        payload[at + 2],
        payload[end - 1],
    ]))
}

/// `n` bytes at `at`, with the same truncation guarantee as `be16`.
fn slice_at(payload: &[u8], at: usize, n: usize) -> Result<&[u8], String> {
    let end = at
        .checked_add(n)
        .ok_or("postgres: message offset overflow")?;
    if end > payload.len() {
        return Err("postgres: truncated message".to_string());
    }
    Ok(&payload[at..end])
}

/// Everything from `at` to the end, with the same truncation guarantee.
fn rest(payload: &[u8], at: usize) -> Result<&[u8], String> {
    if at > payload.len() {
        return Err("postgres: truncated message".to_string());
    }
    Ok(&payload[at..])
}

// --------------------------------------------------------------------- auth

/// `md5` auth: "md5" + md5hex(md5hex(password + user) + salt).
fn md5_password(password: &str, user: &str, salt: &[u8]) -> String {
    // The protocol hashes the *hex text* of the inner digest, not its bytes.
    let inner = md5_bytes(format!("{}{}", password, user).as_bytes());
    let mut step2 = hex(&inner).into_bytes();
    step2.extend_from_slice(salt);
    format!("md5{}", hex(&md5_bytes(&step2)))
}

// SCRAM-SHA-256 (RFC 5802/7677) ---------------------------------------------

/// SEC-C5: upper bound on server-supplied PBKDF2 iteration count so a hostile
/// server cannot park this client in PBKDF2 for minutes inside one native call.
const SCRAM_MAX_ITERATIONS: u32 = 1 << 20;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    crate::stdlib::hmac_sha256_bytes(key, msg)
}

fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    crate::stdlib::base64_decode_str(s, crate::stdlib::B64_STD, "postgres SCRAM")
}

fn b64_encode(data: &[u8]) -> String {
    // SCRAM requires RFC 4648 base64 *with* padding, so the server's decoder
    // never has to guess the missing '=' characters.
    crate::stdlib::base64_encode_bytes(data, crate::stdlib::B64_STD, true)
}

/// Everything the caller needs to finish SCRAM and verify the server.
struct ScramFinal {
    /// client-final-message-with-proof (what we send).
    message: String,
    /// SaltedPassword, needed to verify the server signature.
    salted: Vec<u8>,
    /// The auth message, needed to verify the server signature.
    auth_message: String,
}

/// Build the client-final message from the server's first message.
fn scram_client_final(
    password: &str,
    server_first: &str,
    client_first_bare: &str,
    client_nonce: &str,
) -> Result<ScramFinal, String> {
    let mut nonce = None;
    let mut salt_b64 = None;
    let mut iterations = 4096u32;
    for attr in server_first.split(',') {
        let (k, v) = match attr.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        match k {
            "r" => nonce = Some(v.to_string()),
            "s" => salt_b64 = Some(v.to_string()),
            "i" => {
                iterations = v
                    .parse()
                    .map_err(|_| "postgres: bad SCRAM iteration count".to_string())?;
                if iterations == 0 {
                    return Err("postgres: SCRAM iteration count must be at least 1".to_string());
                }
                if iterations > SCRAM_MAX_ITERATIONS {
                    return Err(format!(
                        "postgres: SCRAM iteration count {} exceeds the {} limit (hostile server?)",
                        iterations, SCRAM_MAX_ITERATIONS
                    ));
                }
            }
            _ => {}
        }
    }
    let server_nonce = nonce.ok_or_else(|| "postgres: SCRAM reply has no nonce".to_string())?;
    if !server_nonce.starts_with(client_nonce) {
        return Err("postgres: SCRAM nonce does not extend the client nonce".to_string());
    }
    // RFC 5802 §5.1: the server nonce is the client nonce followed by a
    // server-generated nonce. Echoing the client nonce back with an empty (or
    // trivial) extension passes `starts_with` but adds no server freshness.
    const MIN_SERVER_NONCE_EXT: usize = 8;
    let extension_len = server_nonce.len() - client_nonce.len();
    if extension_len < MIN_SERVER_NONCE_EXT {
        return Err(format!(
            "postgres: SCRAM server nonce extension is {} character(s); at least {} required",
            extension_len, MIN_SERVER_NONCE_EXT
        ));
    }
    let salt = b64_decode(salt_b64.as_deref().unwrap_or(""))?;
    if salt.is_empty() {
        return Err("postgres: SCRAM reply has an empty salt".to_string());
    }

    // SaltedPassword = Hi(password, salt, i). RFC 5802 §3 only escapes ',' and '='
    // in usernames (`n=`), never in passwords.
    let salted = crate::stdlib::kdf::pbkdf2(password.as_bytes(), &salt, iterations, 32)?;
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = crate::pkg::sha256_bytes(&client_key);
    let client_final_no_proof = format!("c=biws,r={}", server_nonce);
    let auth_message = format!(
        "{},{},{}",
        client_first_bare, server_first, client_final_no_proof
    );
    let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = client_key;
    for i in 0..32 {
        proof[i] ^= client_sig[i];
    }
    Ok(ScramFinal {
        message: format!("{},p={}", client_final_no_proof, b64_encode(&proof)),
        salted,
        auth_message,
    })
}

fn scram_server_key(salted: &[u8]) -> [u8; 32] {
    hmac_sha256(salted, b"Server Key")
}

// ----------------------------------------------------------------- querying

#[derive(Debug)]
struct RowSet {
    columns: Vec<(String, u32)>,
    rows: Vec<Vec<Option<String>>>,
}

fn rows_to_value(set: &RowSet) -> Value {
    let mut rows: Vec<Value> = Vec::with_capacity(set.rows.len());
    for row in &set.rows {
        let mut pairs: Vec<(MapKey, Value)> = Vec::with_capacity(row.len());
        for (i, raw) in row.iter().enumerate() {
            let (name, oid) = &set.columns[i];
            let value = match raw {
                None => Value::Null,
                Some(text) => convert(text, *oid),
            };
            pairs.push((MapKey::Str(name.clone().into()), value));
        }
        rows.push(Value::Map(crate::value::collections::seq::make_map_ref(
            pairs,
        )));
    }
    make_list(rows)
}

fn decode_pg_bytea(text: &str) -> Value {
    if let Some(hex_str) = text.strip_prefix("\\x") {
        let bytes = hex_str.as_bytes();
        if bytes.len() % 2 == 0 {
            let mut out = Vec::with_capacity(bytes.len() / 2);
            let mut ok = true;
            for pair in bytes.as_chunks::<2>().0 {
                let hi = (pair[0] as char).to_digit(16);
                let lo = (pair[1] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Value::Bytes(new_acyclic_ref(out));
            }
        }
    }
    Value::Bytes(new_acyclic_ref(text.as_bytes().to_vec()))
}

fn convert(text: &str, oid: u32) -> Value {
    match oid {
        OID_INT2 | OID_INT4 | OID_INT8 => text
            .parse::<i64>()
            .map(Value::Int)
            .unwrap_or_else(|_| Value::Str(text.into())),
        OID_FLOAT4 | OID_FLOAT8 => text
            .parse::<f64>()
            .map(Value::Float)
            .unwrap_or_else(|_| Value::Str(text.into())),
        OID_NUMERIC => Value::Str(text.into()),
        OID_BYTEA => decode_pg_bytea(text),
        OID_BOOL => match text {
            "t" | "true" | "1" => Value::Bool(true),
            "f" | "false" | "0" => Value::Bool(false),
            _ => Value::Str(text.into()),
        },
        _ => Value::Str(text.into()),
    }
}

/// Run one query and drain everything up to ReadyForQuery.
/// Returns the last resultset seen (commands with no rows yield an empty one).
fn simple_query(stream: &mut PgStream, sql: &str) -> Result<Value, String> {
    let mut payload = sql.as_bytes().to_vec();
    payload.push(0);
    write_message(stream, b'Q', &payload)?;

    let mut columns: Vec<(String, u32)> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut last_error: Option<String> = None;
    loop {
        let msg = read_message(stream)?;
        match msg.kind {
            b'T' => {
                // RowDescription
                let ncols = be16(&msg.payload, 0)? as usize;
                columns.clear();
                let mut at = 2usize;
                for _ in 0..ncols {
                    let (name, next) = cstr(&msg.payload, at)?;
                    // After the name: table oid(4) + attnum(2) + type oid(4)
                    // + typlen(2) + typmod(4) + format(2) = 18 bytes.
                    let type_oid = be32(&msg.payload, next + 6)?;
                    columns.push((name, type_oid));
                    at = next + 18;
                }
            }
            b'D' => {
                let ncols = be16(&msg.payload, 0)? as usize;
                let mut row = Vec::with_capacity(ncols.min(1024));
                let mut at = 2usize;
                for _ in 0..ncols {
                    let len = be32(&msg.payload, at)? as i32;
                    at += 4;
                    if len < 0 {
                        row.push(None); // NULL
                    } else {
                        let len = len as usize;
                        row.push(Some(
                            String::from_utf8_lossy(slice_at(&msg.payload, at, len)?).into_owned(),
                        ));
                        at += len;
                    }
                }
                rows.push(row);
            }
            b'E' => {
                last_error = Some(error_fields(&msg.payload));
            }
            b'Z' => {
                // ReadyForQuery: end of the simple-query cycle.
                return match last_error {
                    Some(e) => Err(e),
                    None => Ok(rows_to_value(&RowSet { columns, rows })),
                };
            }
            _ => {} // S/K/C/... are ignored by a simple client
        }
    }
}

fn error_fields(payload: &[u8]) -> String {
    // Fields are <code><value>\0 pairs: 'M' message, 'S' localized severity,
    // 'V' non-localized severity, 'C' SQLSTATE code (PostgreSQL wire v3).
    let mut message = String::new();
    let mut severity = String::new();
    let mut severity_v = String::new();
    let mut sqlstate = String::new();
    let mut at = 0usize;
    while at < payload.len() && payload[at] != 0 {
        let code = payload[at] as char;
        let (value, next) = match cstr(payload, at + 1) {
            Ok(v) => v,
            Err(_) => break,
        };
        match code {
            'M' => message = value,
            'S' => severity = value,
            'V' => severity_v = value,
            'C' => sqlstate = value,
            _ => {}
        }
        at = next;
    }
    if severity.is_empty() {
        severity = severity_v;
    }
    match (severity.is_empty(), sqlstate.is_empty()) {
        (false, false) => format!("{} [{}]: {}", severity, sqlstate, message),
        (true, false) => format!("[{}]: {}", sqlstate, message),
        (false, true) => format!("{}: {}", severity, message),
        (true, true) => message,
    }
}

// ------------------------------------------------------------------- natives

fn str_arg(v: &Value, who: &str, what: &str) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        other => Err(format!(
            "{}: {} must be a string, found {}",
            who,
            what,
            crate::value::type_name(other)
        )),
    }
}

/// Run a parameterized query via PostgreSQL Extended Query Protocol
/// (`Parse` + `Bind` + `Describe` + `Execute` + `Sync`) and drain up to `ReadyForQuery`.
fn extended_query(stream: &mut PgStream, sql: &str, params: &[Value]) -> Result<Value, String> {
    // 1. Parse (unnamed statement "", SQL, 0 explicit param type OIDs)
    let mut parse = Vec::with_capacity(sql.len() + 4);
    parse.push(0); // statement name ""
    parse.extend_from_slice(sql.as_bytes());
    parse.push(0);
    parse.extend_from_slice(&0u16.to_be_bytes());
    write_message(stream, b'P', &parse)?;

    // 2. Bind (unnamed portal "", unnamed statement "")
    let mut bind = Vec::new();
    bind.push(0); // portal ""
    bind.push(0); // statement ""
    let n = params.len();
    if n > u16::MAX as usize {
        return Err("postgres: too many query parameters".to_string());
    }
    // Per-parameter format codes: 0 = text, 1 = binary (for Value::Bytes)
    bind.extend_from_slice(&(n as u16).to_be_bytes());
    for p in params {
        let fmt: u16 = if matches!(p, Value::Bytes(_)) { 1 } else { 0 };
        bind.extend_from_slice(&fmt.to_be_bytes());
    }
    // Parameter values
    bind.extend_from_slice(&(n as u16).to_be_bytes());
    for p in params {
        match p {
            Value::Null => bind.extend_from_slice(&(-1i32).to_be_bytes()),
            Value::Int(i) => {
                let s = i.to_string();
                bind.extend_from_slice(&(s.len() as i32).to_be_bytes());
                bind.extend_from_slice(s.as_bytes());
            }
            Value::Float(f) => {
                let s = f.to_string();
                bind.extend_from_slice(&(s.len() as i32).to_be_bytes());
                bind.extend_from_slice(s.as_bytes());
            }
            Value::Bool(b) => {
                let s = if *b { "true" } else { "false" };
                bind.extend_from_slice(&(s.len() as i32).to_be_bytes());
                bind.extend_from_slice(s.as_bytes());
            }
            Value::Str(s) => {
                let b = s.as_bytes();
                bind.extend_from_slice(&(b.len() as i32).to_be_bytes());
                bind.extend_from_slice(b);
            }
            Value::Bytes(b) => {
                let raw = b.lock().unwrap();
                bind.extend_from_slice(&(raw.len() as i32).to_be_bytes());
                bind.extend_from_slice(&raw);
            }
            other => {
                return Err(format!(
                "postgres: unsupported parameter type '{}' (use int/float/bool/string/bytes/null)",
                crate::value::type_name(other)
            ))
            }
        }
    }
    // Result column format codes: 0 = all columns in text format
    bind.extend_from_slice(&0u16.to_be_bytes());
    write_message(stream, b'B', &bind)?;

    // 3. Describe portal ""
    write_message(stream, b'D', b"P\0")?;

    // 4. Execute portal "" (max_rows = 0 => unlimited)
    let mut exec = Vec::with_capacity(5);
    exec.push(0);
    exec.extend_from_slice(&0u32.to_be_bytes());
    write_message(stream, b'E', &exec)?;

    // 5. Sync
    write_message(stream, b'S', &[])?;
    let _ = stream.flush();

    let mut columns: Vec<(String, u32)> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut last_error: Option<String> = None;
    loop {
        let msg = read_message(stream)?;
        match msg.kind {
            b'1' | b'2' | b'n' | b'3' | b'C' | b'I' | b'N' | b'S' => {}
            b'T' => {
                let ncols = be16(&msg.payload, 0)? as usize;
                columns.clear();
                rows.clear();
                let mut at = 2usize;
                for _ in 0..ncols {
                    let (name, next) = cstr(&msg.payload, at)?;
                    let oid = be32(&msg.payload, next + 6)?;
                    columns.push((name, oid));
                    at = next + 18;
                }
            }
            b'D' => {
                let ncols = be16(&msg.payload, 0)? as usize;
                let mut at = 2usize;
                let mut row = Vec::with_capacity(ncols);
                for _ in 0..ncols {
                    let len = be32(&msg.payload, at)? as i32;
                    at += 4;
                    if len < 0 {
                        row.push(None);
                    } else {
                        let slice = slice_at(&msg.payload, at, len as usize)?;
                        row.push(Some(String::from_utf8_lossy(slice).into_owned()));
                        at += len as usize;
                    }
                }
                rows.push(row);
            }
            b'E' => last_error = Some(error_fields(&msg.payload)),
            b'Z' => {
                return match last_error {
                    Some(e) => Err(e),
                    None => Ok(rows_to_value(&RowSet { columns, rows })),
                };
            }
            _ => {}
        }
    }
}

#[cfg_attr(not(feature = "tls"), allow(dead_code))]
struct PgConnectOpts {
    sslmode: String,
    timeout: Duration,
    tls: super::net::TlsClientOpts,
    tls_host: Option<String>,
}

fn parse_pg_connect_opts(
    opts: Option<&Value>,
    who: &str,
    password: &str,
) -> Result<PgConnectOpts, String> {
    let mut explicit_ssl: Option<String> = None;
    let mut timeout = READ_TIMEOUT;
    let mut tls = super::net::TlsClientOpts::default();
    let mut tls_host: Option<String> = None;
    if let Some(v) = opts {
        let Value::Map(m) = v else {
            return Err(format!(
                "{}: opts must be a map, found {}",
                who,
                crate::value::type_name(v)
            ));
        };
        let guard = m.lock().unwrap();
        for (k, val) in guard.iter_entries() {
            let crate::value::collections::seq::MapKeyRef::Str(ks) = k else {
                continue;
            };
            match ks.as_str() {
                "sslmode" => {
                    let Value::Str(s) = val else {
                        return Err(format!("{}: opts.sslmode must be a string", who));
                    };
                    let mode = s.as_str().to_ascii_lowercase();
                    if !matches!(mode.as_str(), "prefer" | "require" | "disable") {
                        return Err(format!(
                            "{}: opts.sslmode must be 'prefer', 'require', or 'disable'",
                            who
                        ));
                    }
                    explicit_ssl = Some(mode);
                }
                "timeout_ms" => {
                    let Value::Int(ms) = val else {
                        return Err(format!("{}: opts.timeout_ms must be an int", who));
                    };
                    if *ms <= 0 {
                        return Err(format!("{}: opts.timeout_ms must be > 0", who));
                    }
                    timeout = Duration::from_millis(*ms as u64);
                }
                "tls_host" => {
                    let Value::Str(s) = val else {
                        return Err(format!("{}: opts.tls_host must be a string", who));
                    };
                    if s.trim().is_empty() {
                        return Err(format!("{}: opts.tls_host cannot be empty", who));
                    }
                    tls_host = Some(s.to_string());
                }
                _ => {
                    // NET-09/DB-03: accept the shared TLS client options.
                    if super::net::apply_tls_opt(ks.as_str(), val, &mut tls, who)? {
                        continue;
                    }
                }
            }
        }
    }
    let sslmode = match explicit_ssl {
        Some(mode) => {
            if !password.is_empty() && (mode == "prefer" || mode == "disable") {
                eprintln!(
                    "warning: {}: sslmode='{}' with a password sends credentials in cleartext; use sslmode=require or provide ca_cert",
                    who, mode
                );
            }
            mode
        }
        None if !password.is_empty() => "require".to_string(),
        None => "prefer".to_string(),
    };
    Ok(PgConnectOpts {
        sslmode,
        timeout,
        tls,
        tls_host,
    })
}

fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> std::io::Result<TcpStream> {
    let mut last_err = None;
    for sock_addr in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&sock_addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "no addresses resolved")
    }))
}

/// `pg_connect("127.0.0.1:5432", user, password, database, opts?)` -> `handle` or `err(msg)`.
///
/// Auth methods supported: trust/ok, cleartext, md5, SCRAM-SHA-256.
/// Optional `opts` map supports `"sslmode"` (`"prefer"` | `"require"` |
/// `"disable"`; default `"require"` when `password` is non-empty, else
/// `"prefer"`), `"timeout_ms"` (default 30000), `"tls_host"` and the shared
/// TLS client options (`ca_cert`, `ca_pem`, `client_pkcs12`,
/// `client_passphrase`, `min_protocol`, `insecure_skip_verify`).
fn n_pg_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "pg_connect";
    if args.len() < 4 || args.len() > 5 {
        return Err(format!(
            "{} expects 4 or 5 arguments (addr, user, password, database, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    let addr = str_arg(&args[0], WHO, "addr")?;
    let user = str_arg(&args[1], WHO, "user")?;
    let password = str_arg(&args[2], WHO, "password")?;
    let database = str_arg(&args[3], WHO, "database")?;
    let opts = parse_pg_connect_opts(args.get(4), WHO, &password)?;
    let sslmode = opts.sslmode.clone();
    let timeout = opts.timeout;

    let tcp = connect_tcp_with_timeout(&addr, timeout)
        .map_err(|e| format!("{} '{}': {}", WHO, addr, e))?;
    tcp.set_read_timeout(Some(timeout)).ok();
    tcp.set_write_timeout(Some(timeout)).ok();
    tcp.set_nodelay(true).ok();

    let mut stream = PgStream::Plain(tcp);
    if sslmode != "disable" {
        #[cfg(feature = "tls")]
        {
            let mut ssl_req = Vec::with_capacity(8);
            ssl_req.extend_from_slice(&8u32.to_be_bytes());
            ssl_req.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
            stream
                .write_all(&ssl_req)
                .map_err(|e| format!("{}: SSLRequest write failed: {}", WHO, e))?;
            let mut reply = [0u8; 1];
            stream
                .read_exact(&mut reply)
                .map_err(|e| format!("{}: SSLRequest read failed: {}", WHO, e))?;
            match reply[0] {
                b'S' => {
                    let plain = match stream {
                        PgStream::Plain(t) => t,
                        PgStream::Tls(_) => unreachable!(),
                    };
                    let tls_host = opts.tls_host.clone().unwrap_or_else(|| {
                        addr.rsplit_once(':')
                            .map(|(h, _)| h)
                            .unwrap_or(addr.as_str())
                            .trim_matches(|c| c == '[' || c == ']')
                            .to_string()
                    });
                    let connector = super::net::build_tls_connector(Some(&opts.tls), WHO)?;
                    let tls = connector.connect(&tls_host, plain).map_err(|e| {
                        format!("{}: TLS handshake with '{}' failed: {}", WHO, tls_host, e)
                    })?;
                    stream = PgStream::Tls(Box::new(tls));
                }
                b'N' => {
                    if sslmode == "require" {
                        return Ok(Value::err(Value::Str(
                            format!("{}: server does not support SSL (sslmode=require)", WHO)
                                .into(),
                        )));
                    }
                }
                b'E' => {
                    let mut len_buf = [0u8; 4];
                    stream
                        .read_exact(&mut len_buf)
                        .map_err(|e| format!("{}: SSLRequest error read failed: {}", WHO, e))?;
                    let total = u32::from_be_bytes(len_buf) as usize;
                    if total < 4 {
                        return Err(format!("postgres: malformed message length {}", total));
                    }
                    let body_len = total - 4;
                    if body_len > MAX_MESSAGE_BYTES {
                        return Err(format!(
                            "postgres: server message of {} bytes is too large (limit {})",
                            body_len, MAX_MESSAGE_BYTES
                        ));
                    }
                    let mut payload = vec![0u8; body_len];
                    stream.read_exact(&mut payload).map_err(|e| {
                        format!("{}: SSLRequest error body read failed: {}", WHO, e)
                    })?;
                    return Err(format!("{}: {}", WHO, error_fields(&payload)));
                }
                other => {
                    return Err(format!(
                        "{}: unexpected SSLRequest reply byte 0x{:02x}",
                        WHO, other
                    ));
                }
            }
        }
        #[cfg(not(feature = "tls"))]
        {
            if sslmode == "require" {
                return Ok(Value::err(Value::Str(
                    format!(
                        "{}: sslmode=require needs the `tls` feature (rebuild with --features tls)",
                        WHO
                    )
                    .into(),
                )));
            }
        }
    }

    // StartupMessage (no type byte).
    let mut payload = Vec::new();
    payload.extend_from_slice(&PROTOCOL_V3.to_be_bytes());
    payload.extend_from_slice(b"user\0");
    payload.extend_from_slice(user.as_bytes());
    payload.push(0);
    payload.extend_from_slice(b"database\0");
    payload.extend_from_slice(database.as_bytes());
    payload.push(0);
    payload.push(0);
    write_startup(&mut stream, &payload).map_err(|e| format!("{}: {}", WHO, e))?;

    // Auth loop.
    loop {
        let msg = read_message(&mut stream)?;
        match msg.kind {
            b'R' => {
                let code = be32(&msg.payload, 0)? as i32;
                match code {
                    0 => {} // AuthenticationOk
                    3 => {
                        // CleartextPassword
                        let mut p = password.as_bytes().to_vec();
                        p.push(0);
                        write_message(&mut stream, b'p', &p)?;
                    }
                    5 => {
                        // MD5Password: 4-byte salt follows the code.
                        let salt = slice_at(&msg.payload, 4, 4)?;
                        let response = md5_password(&password, &user, salt);
                        let mut p = response.as_bytes().to_vec();
                        p.push(0);
                        write_message(&mut stream, b'p', &p)?;
                    }
                    10 => {
                        // SASL: negotiate SCRAM-SHA-256 (RFC 5802 + PG SASLInitialResponse).
                        // SEC-C5: draw the 18-byte client nonce from the OS CSPRNG.
                        let mut nonce_bytes = [0u8; 18];
                        crate::stdlib::entropy::fill_random(&mut nonce_bytes).map_err(|e| {
                            format!("{}: CSPRNG unavailable: {}", WHO, e)
                        })?;
                        let nonce = b64_encode(&nonce_bytes);
                        let client_first_bare = format!("n=,r={}", nonce);
                        let client_first = format!("n,,{}", client_first_bare);
                        let mut init = b"SCRAM-SHA-256\0".to_vec();
                        let cf_bytes = client_first.as_bytes();
                        init.extend_from_slice(&(cf_bytes.len() as u32).to_be_bytes());
                        init.extend_from_slice(cf_bytes);
                        write_message(&mut stream, b'p', &init)?;
                        // The server's SASLContinue carries its first message.
                        let cont = read_message(&mut stream)?;
                        if cont.kind == b'E' {
                            return Ok(Value::err(Value::Str(
                                format!("{}: {}", WHO, error_fields(&cont.payload)).into(),
                            )));
                        }
                        if cont.kind != b'R' {
                            return Err(format!("{}: expected SASLContinue, got '{}'", WHO, cont.kind as char));
                        }
                        let ccode = be32(&cont.payload, 0)? as i32;
                        if ccode != 11 {
                            return Err(format!("{}: expected SASLContinue (11), got {}", WHO, ccode));
                        }
                        let server_first =
                            String::from_utf8_lossy(rest(&cont.payload, 4)?).into_owned();
                        let fin_msg = scram_client_final(
                            &password,
                            &server_first,
                            &client_first_bare,
                            &nonce,
                        )?;
                        write_message(&mut stream, b'p', fin_msg.message.as_bytes())?;
                        let fin = read_message(&mut stream)?;
                        if fin.kind == b'E' {
                            return Ok(Value::err(Value::Str(
                                format!("{}: {}", WHO, error_fields(&fin.payload)).into(),
                            )));
                        }
                        if fin.kind != b'R' {
                            return Err(format!("{}: expected SASLFinal, got '{}'", WHO, fin.kind as char));
                        }
                        let fcode = be32(&fin.payload, 0)? as i32;
                        if fcode != 12 {
                            return Err(format!("{}: expected SASLFinal (12), got {}", WHO, fcode));
                        }
                        // Verify the server signature: v=<base64>. This proves
                        // the server holds the same password-derived key.
                        let final_text =
                            String::from_utf8_lossy(rest(&fin.payload, 4)?).into_owned();
                        let server_sig_b64 = final_text
                            .strip_prefix("v=")
                            .ok_or_else(|| format!("{}: SASLFinal without a server signature", WHO))?;
                        let server_sig = b64_decode(server_sig_b64)?;
                        // The signature is HMAC(ServerKey, AuthMessage), not
                        // the ServerKey itself.
                        let expect = hmac_sha256(
                            &scram_server_key(&fin_msg.salted),
                            fin_msg.auth_message.as_bytes(),
                        );
                        // SEC-C2: constant-time comparison prevents byte-by-byte
                        // server-signature forgery over cleartext SCRAM.
                        if !crate::stdlib::secure_compare_bytes(&server_sig, &expect) {
                            return Err("postgres: SCRAM server signature mismatch".to_string());
                        }
                    }
                    12 => {} // SASLFinal handled inside the SASL branch
                    other => {
                        return Err(format!(
                            "{}: unsupported auth method {} (trust/cleartext/md5/scram-sha-256 are supported)",
                            WHO, other
                        ))
                    }
                }
            }
            // A server FATAL during authentication is a catchable value, not a
            // thrown error: the caller decides whether a bad password ends the
            // program.
            b'E' => {
                return Ok(Value::err(Value::Str(
                    format!("{}: {}", WHO, error_fields(&msg.payload)).into(),
                )))
            }
            // ParameterStatus/BackendKeyData/NoticeResponse are ordinary
            // chatter on the way to ReadyForQuery and are skipped.
            b'S' | b'K' | b'N' => continue,
            b'Z' => {
                // ReadyForQuery: connection established.
                let handle = next_handle();
                table()
                    .lock()
                    .unwrap()
                    .insert(handle, Arc::new(Mutex::new(stream)));
                return Ok(Value::Int(handle));
            }
            other => {
                return Err(format!(
                    "{}: unexpected message '{}' during authentication",
                    WHO, other as char
                ))
            }
        }
    }
}

/// `pg_query(handle, sql, params?)` -> `ok([row, ...])` where a row is a map of
/// column -> typed value (int/float/bool/bytes/string/null). When `params` is
/// passed as a list, executes via the Extended Query Protocol (`$1, $2, ...`).
fn n_pg_query(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "pg_query";
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "{} expects 2 or 3 arguments (handle, sql, params?), got {}",
            WHO,
            args.len()
        ));
    }
    let id = match &args[0] {
        Value::Int(i) => *i,
        other => {
            return Err(format!(
                "{}: handle must be an int, found {}",
                WHO,
                crate::value::type_name(other)
            ))
        }
    };
    let sql = str_arg(&args[1], WHO, "sql")?;
    let params: Option<Vec<Value>> = match args.get(2) {
        None | Some(Value::Null) => None,
        Some(Value::List(l)) => Some(l.lock().unwrap().clone_items()),
        Some(other) => {
            return Err(format!(
                "{}: params must be a list, found {}",
                WHO,
                crate::value::type_name(other)
            ))
        }
    };
    let stream = get_stream(id, WHO)?;
    let mut stream = stream.lock().unwrap();
    let res = match params {
        Some(p) => extended_query(&mut stream, &sql, &p),
        None => simple_query(&mut stream, &sql),
    };
    match res {
        Ok(v) => Ok(Value::ok(v)),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

/// `pg_exec(handle, sql, params?)` -> `ok(null)`; errors are catchable err values.
fn n_pg_exec(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "pg_exec";
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "{} expects 2 or 3 arguments (handle, sql, params?), got {}",
            WHO,
            args.len()
        ));
    }
    let id = match &args[0] {
        Value::Int(i) => *i,
        other => {
            return Err(format!(
                "{}: handle must be an int, found {}",
                WHO,
                crate::value::type_name(other)
            ))
        }
    };
    let sql = str_arg(&args[1], WHO, "sql")?;
    let params: Option<Vec<Value>> = match args.get(2) {
        None | Some(Value::Null) => None,
        Some(Value::List(l)) => Some(l.lock().unwrap().clone_items()),
        Some(other) => {
            return Err(format!(
                "{}: params must be a list, found {}",
                WHO,
                crate::value::type_name(other)
            ))
        }
    };
    let stream = get_stream(id, WHO)?;
    let mut stream = stream.lock().unwrap();
    let res = match params {
        Some(p) => extended_query(&mut stream, &sql, &p),
        None => simple_query(&mut stream, &sql),
    };
    match res {
        Ok(_) => Ok(Value::ok(Value::Null)),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

/// `pg_close(handle)` -> true if the handle was open.
fn n_pg_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("pg_close expects 1 argument, got {}", args.len()));
    }
    let id = match &args[0] {
        Value::Int(i) => *i,
        other => {
            return Err(format!(
                "pg_close: handle must be an int, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let removed = table().lock().unwrap().remove(&id);
    if let Some(stream) = &removed {
        let _ = stream.lock().unwrap().write_all(b"X\0\0\0\x04");
    }
    Ok(Value::Bool(removed.is_some()))
}

pub fn native_defs() -> Vec<crate::stdlib::NativeDef> {
    vec![
        ("pg_connect", n_pg_connect),
        ("pg_query", n_pg_query),
        ("pg_exec", n_pg_exec),
        ("pg_close", n_pg_close),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_password_matches_the_documented_construction() {
        // The construction is what matters: md5(md5(pw+user)+salt).
        let salt = [0x12, 0x34, 0x56, 0x78];
        let pw = md5_password("secret", "ada", &salt);
        assert!(pw.starts_with("md5") && pw.len() == 35);
        // Deterministic for the same inputs, salt-sensitive.
        assert_eq!(pw, md5_password("secret", "ada", &salt));
        assert_ne!(pw, md5_password("secret", "ada", &[0, 0, 0, 1]));
        assert_ne!(pw, md5_password("secret2", "ada", &salt));
    }

    #[test]
    fn row_description_offsets_are_right() {
        // Build a RowDescription for two columns and check the reader finds
        // both names and type OIDs.
        let mut payload = vec![0u8; 0];
        payload.extend_from_slice(&2u16.to_be_bytes());
        for (name, oid) in [("id", OID_INT4), ("name", OID_VARCHAR)] {
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&0u32.to_be_bytes()); // table oid
            payload.extend_from_slice(&0u16.to_be_bytes()); // attnum
            payload.extend_from_slice(&oid.to_be_bytes()); // type oid
            payload.extend_from_slice(&0i16.to_be_bytes()); // typlen
            payload.extend_from_slice(&0i32.to_be_bytes()); // typmod
            payload.extend_from_slice(&0i16.to_be_bytes()); // format
        }
        let ncols = u16::from_be_bytes([payload[0], payload[1]]) as usize;
        assert_eq!(ncols, 2);
        let mut at = 2usize;
        for _ in 0..ncols {
            let (name, next) = cstr(&payload, at).unwrap();
            let oid = u32::from_be_bytes([
                payload[next + 6],
                payload[next + 7],
                payload[next + 8],
                payload[next + 9],
            ]);
            assert!(!name.is_empty());
            assert!(oid == OID_INT4 || oid == OID_VARCHAR);
            at = next + 18;
        }
        assert_eq!(at, payload.len());
    }

    const OID_VARCHAR: u32 = 1043;

    #[test]
    fn text_values_convert_by_type_oid() {
        assert!(matches!(convert("42", OID_INT4), Value::Int(42)));
        assert!(matches!(convert("3.5", OID_FLOAT8), Value::Float(f) if (f - 3.5).abs() < 1e-12));
        assert!(matches!(convert("t", OID_BOOL), Value::Bool(true)));
        assert!(matches!(convert("f", OID_BOOL), Value::Bool(false)));
        assert!(matches!(convert("hello", 25 /* text */), Value::Str(_)));
        assert!(matches!(convert("not-an-int", OID_INT4), Value::Str(_)));
    }

    #[test]
    fn scram_final_builds_a_proof_and_checks_the_nonce() {
        let client_nonce = "abcdef";
        // A server nonce that does not extend ours must be rejected.
        assert!(
            scram_client_final("pw", "r=zzzz,s=abcd,i=4096", "n=,r=abcdef", client_nonce).is_err()
        );
        // Echoing the client nonce with no extension (or a trivial one) must
        // be rejected: RFC 5802 requires a server-generated nonce suffix.
        let unextended =
            scram_client_final("pw", "r=abcdef,s=abcd,i=4096", "n=,r=abcdef", client_nonce)
                .err()
                .expect("unextended server nonce must be rejected");
        assert!(
            unextended.contains("extension"),
            "unexpected error: {}",
            unextended
        );
        let trivial =
            scram_client_final("pw", "r=abcdefx,s=abcd,i=4096", "n=,r=abcdef", client_nonce);
        assert!(
            trivial.is_err(),
            "1-char server nonce extension must be rejected"
        );
        // RFC 7677 test vector inputs: user "user", password "pencil".
        let fin_msg = scram_client_final(
            "pencil",
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
            "n=,r=rOprNGfwEbeRWgbNEkqO",
            "rOprNGfwEbeRWgbNEkqO",
        )
        .unwrap();
        assert!(
            fin_msg
                .message
                .starts_with("c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p="),
            "{}",
            fin_msg.message
        );
    }

    #[test]
    fn scram_rejects_zero_and_hostile_iteration_counts() {
        let err_hi = scram_client_final(
            "pw",
            "r=abcdef1234,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4294967295",
            "n=,r=abcdef",
            "abcdef",
        )
        .err()
        .expect("excessive iteration count must fail");
        assert!(err_hi.contains("exceeds"), "unexpected error: {}", err_hi);

        let err_zero = scram_client_final(
            "pw",
            "r=abcdef1234,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=0",
            "n=,r=abcdef",
            "abcdef",
        )
        .err()
        .expect("zero iteration count must fail");
        assert!(
            err_zero.contains("at least 1"),
            "unexpected error: {}",
            err_zero
        );
    }

    #[test]
    fn error_fields_preserves_sqlstate_code() {
        let mut p1 = Vec::new();
        p1.extend_from_slice(b"SERROR\0C42501\0Mpermission denied\0\0");
        assert_eq!(error_fields(&p1), "ERROR [42501]: permission denied");

        let mut p2 = Vec::new();
        p2.extend_from_slice(b"C0A000\0Mfeature not supported\0\0");
        assert_eq!(error_fields(&p2), "[0A000]: feature not supported");

        let mut p3 = Vec::new();
        p3.extend_from_slice(b"SERROR\0Msyntax error\0\0");
        assert_eq!(error_fields(&p3), "ERROR: syntax error");

        let mut p4 = Vec::new();
        p4.extend_from_slice(b"VFATAL\0C28P01\0Mpassword authentication failed\0\0");
        assert_eq!(
            error_fields(&p4),
            "FATAL [28P01]: password authentication failed"
        );
    }
}
