//! Networking natives: TCP sockets and HTTP/1.1 framing, built on `std::net`
//! only (the core toolchain stays zero-dependency).
//!
//! Sockets are exposed to Spid3r as integer **handles** into a process-global
//! table, so they work identically on every engine (tree, VM, native AOT)
//! without a new `Value` variant. The table only ever holds `Arc`s: a native
//! clones the socket out and releases the table lock *before* blocking I/O, so
//! one task blocked in `accept`/`read` never stalls another task's socket.
//!
//! Error contract (matches the rest of the stdlib): wrong argument types or
//! arities throw; operating-system / network failures return `err(msg)`.
//!
//! HTTP framing lives here rather than in Spid3r because the language's
//! string literals have no `\r` escape, and HTTP requires CRLF line endings.
//! The routing framework on top is pure Spid3r (`stdlib/http.matrix`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use super::NativeDef;
use crate::value::collections;
use crate::value::{display_value, new_ref, type_name, MapKey, NativeCtx, ThinArcStr, Value};

/// Largest accepted request/response head (request line + headers).
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Largest accepted message body unless `net.max_body` raises it (up to the
/// schema ceiling); see [`max_body_bytes`].
const DEFAULT_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Absolute body ceiling: the schema max of `net.max_body`.
const MAX_BODY_CEILING: usize = 67_108_864;
/// Largest single `tcp_read`.
const MAX_READ_BYTES: i64 = 16 * 1024 * 1024;
/// Connect timeout for `tcp_connect` / `http_fetch`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Read/write timeout for `http_fetch`.
const FETCH_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Default capacity for per-connection recycled HTTP read/write buffers.
const CONN_BUF_INIT_CAP: usize = 4096;
/// Buffers grown above this ceiling for huge requests are shrunk back to
/// `CONN_BUF_INIT_CAP` on recycle so peak RSS stays flat.
const CONN_BUF_SHRINK_CAP: usize = 65536;

/// Cached HTTP `Date` header value, refreshed at most once per Unix second.
fn with_cached_http_date<R>(f: impl FnOnce(&[u8]) -> R) -> R {
    static CACHE: OnceLock<Mutex<(u64, String)>> = OnceLock::new();
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = super::datetime::unix_time().max(0) as u64;
    let slot = CACHE.get_or_init(|| Mutex::new((u64::MAX, String::with_capacity(32))));
    let mut guard = slot.lock().unwrap();
    if guard.0 != secs {
        let (y, mo, d, h, mi, s, wd) = super::datetime::datetime_parts(secs as i64);
        let wd_name = DAYS.get(wd as usize).copied().unwrap_or("Thu");
        let mo_name = MONTHS
            .get(mo.saturating_sub(1) as usize)
            .copied()
            .unwrap_or("Jan");
        guard.1.clear();
        let _ = std::fmt::Write::write_fmt(
            &mut guard.1,
            format_args!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
                wd_name, d, mo_name, y, h, mi, s
            ),
        );
        guard.0 = secs;
    }
    f(guard.1.as_bytes())
}

/// Cached `ThinArcStr` singletons for common HTTP methods & protocol versions.
fn cached_http_method(raw: &str) -> ThinArcStr {
    static METHODS: OnceLock<[ThinArcStr; 7]> = OnceLock::new();
    let tbl = METHODS.get_or_init(|| {
        [
            ThinArcStr::from("GET"),
            ThinArcStr::from("POST"),
            ThinArcStr::from("PUT"),
            ThinArcStr::from("PATCH"),
            ThinArcStr::from("DELETE"),
            ThinArcStr::from("HEAD"),
            ThinArcStr::from("OPTIONS"),
        ]
    });
    if raw.eq_ignore_ascii_case("GET") {
        tbl[0].clone()
    } else if raw.eq_ignore_ascii_case("POST") {
        tbl[1].clone()
    } else if raw.eq_ignore_ascii_case("PUT") {
        tbl[2].clone()
    } else if raw.eq_ignore_ascii_case("PATCH") {
        tbl[3].clone()
    } else if raw.eq_ignore_ascii_case("DELETE") {
        tbl[4].clone()
    } else if raw.eq_ignore_ascii_case("HEAD") {
        tbl[5].clone()
    } else if raw.eq_ignore_ascii_case("OPTIONS") {
        tbl[6].clone()
    } else {
        ThinArcStr::from(raw.to_ascii_uppercase())
    }
}

fn cached_http_version(raw: &str) -> ThinArcStr {
    static VERSIONS: OnceLock<[ThinArcStr; 2]> = OnceLock::new();
    let tbl = VERSIONS.get_or_init(|| [ThinArcStr::from("HTTP/1.1"), ThinArcStr::from("HTTP/1.0")]);
    match raw {
        "HTTP/1.1" => tbl[0].clone(),
        "HTTP/1.0" => tbl[1].clone(),
        other => ThinArcStr::from(other),
    }
}

struct BufGuard<'a> {
    slot: &'a Mutex<Vec<u8>>,
    buf: Vec<u8>,
}

impl<'a> BufGuard<'a> {
    fn take(slot: &'a Mutex<Vec<u8>>) -> Self {
        let mut g = slot.lock().unwrap();
        let buf = std::mem::take(&mut *g);
        Self { slot, buf }
    }
}

impl Drop for BufGuard<'_> {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        if buf.capacity() > CONN_BUF_SHRINK_CAP {
            buf = Vec::with_capacity(CONN_BUF_INIT_CAP);
        }
        if let Ok(mut g) = self.slot.lock() {
            if g.capacity() < buf.capacity() {
                *g = buf;
            }
        }
    }
}

struct ListenerState {
    listener: Arc<TcpListener>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    nonblock_waiters: Mutex<usize>,
}

#[cfg(not(target_arch = "wasm32"))]
struct ListenerNonblockGuard<'a> {
    state: &'a ListenerState,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> ListenerNonblockGuard<'a> {
    fn acquire(state: &'a ListenerState, who: &str) -> Result<Self, String> {
        let mut g = state.nonblock_waiters.lock().unwrap();
        if *g == 0 {
            state
                .listener
                .set_nonblocking(true)
                .map_err(|e| io_msg(who, &e))?;
        }
        *g += 1;
        Ok(Self { state })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ListenerNonblockGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.nonblock_waiters.lock() {
            *g = g.saturating_sub(1);
            if *g == 0 {
                let _ = self.state.listener.set_nonblocking(false);
            }
        }
    }
}

pub fn native_defs() -> Vec<NativeDef> {
    vec![
        ("tcp_listen", n_tcp_listen),
        ("tcp_accept", n_tcp_accept),
        ("tcp_accept_timeout", n_tcp_accept_timeout),
        ("tls_listen", n_tls_listen),
        ("tls_accept", n_tls_accept),
        ("uds_listen", n_uds_listen),
        ("uds_connect", n_uds_connect),
        ("tcp_connect", n_tcp_connect),
        ("tcp_read", n_tcp_read),
        ("tcp_write", n_tcp_write),
        ("tcp_close", n_tcp_close),
        ("tcp_local_addr", n_tcp_local_addr),
        ("tcp_peer_addr", n_tcp_peer_addr),
        ("tcp_set_timeout", n_tcp_set_timeout),
        ("tcp_poll", n_tcp_poll),
        ("tcp_read_exact", n_tcp_read_exact),
        ("tcp_write_bytes", n_tcp_write_bytes),
        ("tcp_recv_to_file", n_tcp_recv_to_file),
        ("tcp_send_file", n_tcp_send_file),
        ("ws_connect", n_ws_connect),
        ("ws_accept", n_ws_accept),
        ("ws_send", n_ws_send),
        ("ws_send_bytes", n_ws_send_bytes),
        ("ws_recv", n_ws_recv),
        ("ws_close", n_ws_close),
        ("udp_bind", n_udp_bind),
        ("udp_join_multicast", n_udp_join_multicast),
        ("udp_leave_multicast", n_udp_leave_multicast),
        ("udp_set_multicast_ttl", n_udp_set_multicast_ttl),
        ("udp_set_broadcast", n_udp_set_broadcast),
        ("udp_local_addr", n_udp_local_addr),
        ("udp_send_to", n_udp_send_to),
        ("udp_recv_from", n_udp_recv_from),
        ("udp_close", n_udp_close),
        ("http_read_request", n_http_read_request),
        ("http_write_response", n_http_write_response),
        ("http_write_response_chunk", n_http_write_response_chunk),
        ("http_fetch", n_http_fetch),
        ("__http_fetch", n_http_fetch),
        ("url_decode", n_url_decode),
        ("url_encode", n_url_encode),
    ]
}

// ------------------------------------------------------------ handle table

#[derive(Clone)]
enum Sock {
    Listener(Arc<ListenerState>),
    #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
    TlsListener(Arc<native_tls::TlsAcceptor>, Arc<TcpListener>),
    #[cfg(unix)]
    UdsListener(Arc<std::os::unix::net::UnixListener>, String),
    Stream(Arc<Conn>),
    Udp(Arc<UdpSocket>),
    /// A WebSocket connection: the same stream machinery as `Stream`, with
    /// the handshake already done. Handles are interchangeable with TCP
    /// connection ids at the table level.
    Ws(Arc<Conn>),
}

enum ConnStream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<native_tls::TlsStream<TcpStream>>),
    #[cfg(unix)]
    Uds(std::os::unix::net::UnixStream),
}

impl ConnStream {
    fn read_timeout(&self) -> std::io::Result<Option<Duration>> {
        match self {
            ConnStream::Plain(s) => s.read_timeout(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().read_timeout(),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.read_timeout(),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_read_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_read_timeout(dur),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_write_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_write_timeout(dur),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.set_write_timeout(dur),
        }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_nonblocking(nonblocking),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_nonblocking(nonblocking),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.set_nonblocking(nonblocking),
        }
    }

    fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.shutdown(how),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().shutdown(how),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.shutdown(how),
        }
    }

    fn local_addr_str(&self) -> std::io::Result<String> {
        match self {
            ConnStream::Plain(s) => s.local_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().local_addr().map(|a| a.to_string()),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.local_addr().map(|a| {
                a.as_pathname()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "unix".to_string())
            }),
        }
    }

    fn peer_addr_str(&self) -> std::io::Result<String> {
        match self {
            ConnStream::Plain(s) => s.peer_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().peer_addr().map(|a| a.to_string()),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.peer_addr().map(|a| {
                a.as_pathname()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "unix".to_string())
            }),
        }
    }

    #[cfg(windows)]
    fn raw_socket(&self) -> usize {
        use std::os::windows::io::AsRawSocket;
        match self {
            ConnStream::Plain(s) => s.as_raw_socket() as usize,
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().as_raw_socket() as usize,
        }
    }

    #[cfg(unix)]
    fn raw_fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        match self {
            ConnStream::Plain(s) => s.as_raw_fd(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().as_raw_fd(),
            ConnStream::Uds(s) => s.as_raw_fd(),
        }
    }
}

impl Read for ConnStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ConnStream::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.read(buf),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.read(buf),
        }
    }
}

impl Write for ConnStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ConnStream::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.write(buf),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.flush(),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.flush(),
        }
    }
}

/// A TCP connection with the state a readiness probe needs.
///
/// The stream lives behind its own mutex: a readiness probe flips the socket
/// to non-blocking, reads what is available, and flips it back. `pending`
/// holds bytes the probe read ahead, so polling never loses data - the next
/// `tcp_read` hands them over first.
///
/// `writer` is a lazily-cloned independent write half (`try_clone` of the
/// underlying plain/UDS socket), created ONLY when a connection upgrades to
/// WebSocket (`SRV-NET1`: avoids duplicating OS file descriptors on every
/// ordinary HTTP/TCP connection, doubling FD capacity and saving syscalls).
/// WebSocket frame writes go through it so `ws_send` and `ws_close` never
/// block behind a task parked in `ws_recv`. `None` (uninitialized) for plain
/// HTTP/TCP and TLS sockets.
struct Conn {
    stream: Mutex<ConnStream>,
    writer: OnceLock<Mutex<ConnStream>>,
    pending: Mutex<Vec<u8>>,
    read_buf: Mutex<Vec<u8>>,
    write_buf: Mutex<Vec<u8>>,
    peer_addr_cached: OnceLock<ThinArcStr>,
    /// WebSocket role, set once at upgrade time: `true` for connections
    /// upgraded by `ws_accept` (server side), `false` for `ws_connect`
    /// (client side). RFC 6455 §5.1: clients MUST mask outgoing frames,
    /// servers MUST NOT — and a compliant client closes the connection if
    /// it sees a masked server frame.
    ws_server_side: AtomicBool,
}

impl Conn {
    fn new(stream: TcpStream) -> Conn {
        Conn {
            stream: Mutex::new(ConnStream::Plain(stream)),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            ws_server_side: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "tls")]
    fn new_tls(stream: native_tls::TlsStream<TcpStream>) -> Conn {
        Conn {
            stream: Mutex::new(ConnStream::Tls(Box::new(stream))),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            ws_server_side: AtomicBool::new(false),
        }
    }

    #[cfg(unix)]
    fn new_uds(stream: std::os::unix::net::UnixStream) -> Conn {
        Conn {
            stream: Mutex::new(ConnStream::Uds(stream)),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            ws_server_side: AtomicBool::new(false),
        }
    }

    /// Lazily duplicate the plain/UDS socket descriptor on WebSocket upgrade
    /// so `ws_send` / `ws_close` can write concurrently with a blocked `ws_recv`
    /// without wasting a second FD on ordinary HTTP/TCP connections (`SRV-NET1`).
    fn enable_duplex_writer(&self) {
        if self.writer.get().is_some() {
            return;
        }
        let cloned = {
            let guard = self.stream.lock().unwrap();
            match &*guard {
                ConnStream::Plain(s) => s.try_clone().ok().map(ConnStream::Plain),
                #[cfg(unix)]
                ConnStream::Uds(s) => s.try_clone().ok().map(ConnStream::Uds),
                #[cfg(feature = "tls")]
                ConnStream::Tls(_) => None,
            }
        };
        if let Some(w) = cloned {
            let _ = self.writer.set(Mutex::new(w));
        }
    }
}

/// Lock the connection's write half: the lazily cloned writer for upgraded
/// plain/UDS WebSockets, or the shared stream otherwise.
fn write_half(conn: &Conn) -> std::sync::MutexGuard<'_, ConnStream> {
    match conn.writer.get() {
        Some(w) => w.lock().unwrap(),
        None => conn.stream.lock().unwrap(),
    }
}

fn table() -> &'static Mutex<HashMap<i64, Sock>> {
    static TABLE: OnceLock<Mutex<HashMap<i64, Sock>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

fn register(sock: Sock) -> i64 {
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    table().lock().unwrap().insert(id, sock);
    id
}

fn lookup(id: i64) -> Option<Sock> {
    table().lock().unwrap().get(&id).cloned()
}

pub(crate) fn is_open(id: i64) -> bool {
    table().lock().unwrap().contains_key(&id)
}

#[cfg(windows)]
pub(crate) fn raw_fd_of(id: i64) -> Option<usize> {
    lookup(id).map(|s| sock_raw_fd(&s))
}

#[cfg(unix)]
pub(crate) fn raw_fd_of(id: i64) -> Option<i32> {
    lookup(id).map(|s| sock_raw_fd(&s))
}

fn get_listener_state(id: i64, who: &str) -> Result<Arc<ListenerState>, String> {
    match lookup(id) {
        Some(Sock::Listener(state)) => Ok(state),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Some(Sock::TlsListener(_, _)) => Err(format!(
            "{}: handle {} is a TLS listener, not a plain TCP listener",
            who, id
        )),
        #[cfg(unix)]
        Some(Sock::UdsListener(_, _)) => Err(format!(
            "{}: handle {} is a Unix domain socket listener, not a plain TCP listener",
            who, id
        )),
        Some(Sock::Stream(_)) => Err(format!(
            "{}: handle {} is a connection, not a listener",
            who, id
        )),
        Some(Sock::Udp(_)) => Err(format!(
            "{}: handle {} is a UDP socket, not a listener",
            who, id
        )),
        Some(Sock::Ws(_)) => Err(format!(
            "{}: handle {} is a WebSocket, not a listener",
            who, id
        )),
        None => Err(format!("{}: handle {} is not open", who, id)),
    }
}

fn get_listener(id: i64, who: &str) -> Result<Arc<TcpListener>, String> {
    get_listener_state(id, who).map(|state| state.listener.clone())
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn get_tls_listener(
    id: i64,
    who: &str,
) -> Result<(Arc<native_tls::TlsAcceptor>, Arc<TcpListener>), String> {
    match lookup(id) {
        Some(Sock::TlsListener(acceptor, listener)) => Ok((acceptor, listener)),
        Some(Sock::Listener(_)) => Err(format!(
            "{}: handle {} is a plain TCP listener, not a TLS listener",
            who, id
        )),
        #[cfg(unix)]
        Some(Sock::UdsListener(_, _)) => Err(format!(
            "{}: handle {} is a Unix domain socket listener, not a TLS listener",
            who, id
        )),
        Some(Sock::Stream(_)) => Err(format!(
            "{}: handle {} is a connection, not a TLS listener",
            who, id
        )),
        Some(Sock::Udp(_)) => Err(format!(
            "{}: handle {} is a UDP socket, not a TLS listener",
            who, id
        )),
        Some(Sock::Ws(_)) => Err(format!(
            "{}: handle {} is a WebSocket, not a TLS listener",
            who, id
        )),
        None => Err(format!("{}: handle {} is not open", who, id)),
    }
}

fn get_stream(id: i64, who: &str) -> Result<Arc<Conn>, String> {
    match lookup(id) {
        Some(Sock::Stream(s)) => Ok(s),
        Some(Sock::Listener(_)) => Err(format!(
            "{}: handle {} is a listener, not a connection",
            who, id
        )),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Some(Sock::TlsListener(_, _)) => Err(format!(
            "{}: handle {} is a TLS listener, not a connection",
            who, id
        )),
        #[cfg(unix)]
        Some(Sock::UdsListener(_, _)) => Err(format!(
            "{}: handle {} is a Unix domain socket listener, not a connection",
            who, id
        )),
        Some(Sock::Udp(_)) => Err(format!(
            "{}: handle {} is a UDP socket, not a connection",
            who, id
        )),
        Some(Sock::Ws(_)) => Err(format!(
            "{}: handle {} is a WebSocket, not a raw connection",
            who, id
        )),
        None => Err(format!("{}: handle {} is not open", who, id)),
    }
}

fn get_udp(id: i64, who: &str) -> Result<Arc<UdpSocket>, String> {
    match lookup(id) {
        Some(Sock::Udp(s)) => Ok(s),
        Some(Sock::Stream(_)) => Err(format!(
            "{}: handle {} is a TCP connection, not a UDP socket",
            who, id
        )),
        Some(Sock::Listener(_)) => Err(format!(
            "{}: handle {} is a TCP listener, not a UDP socket",
            who, id
        )),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Some(Sock::TlsListener(_, _)) => Err(format!(
            "{}: handle {} is a TLS listener, not a UDP socket",
            who, id
        )),
        #[cfg(unix)]
        Some(Sock::UdsListener(_, _)) => Err(format!(
            "{}: handle {} is a Unix domain socket listener, not a UDP socket",
            who, id
        )),
        Some(Sock::Ws(_)) => Err(format!(
            "{}: handle {} is a WebSocket, not a UDP socket",
            who, id
        )),
        None => Err(format!("{}: handle {} is not open", who, id)),
    }
}

// ----------------------------------------------------------------- helpers

fn ok(v: Value) -> Result<Value, String> {
    collections::construct("ok", vec![v])
}

fn err(msg: impl Into<String>) -> Result<Value, String> {
    collections::construct("err", vec![Value::Str(msg.into().into())])
}

fn arity(who: &str, args: &[Value], n: usize) -> Result<(), String> {
    if args.len() == n {
        Ok(())
    } else {
        Err(format!(
            "{} expects {} argument{}, got {}",
            who,
            n,
            if n == 1 { "" } else { "s" },
            args.len()
        ))
    }
}

fn want_int(v: &Value, who: &str) -> Result<i64, String> {
    match v {
        Value::Int(i) => Ok(*i),
        other => Err(format!(
            "{} expects an int, found {}",
            who,
            type_name(other)
        )),
    }
}

fn want_str(v: &Value, who: &str) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        other => Err(format!(
            "{} expects a string, found {}",
            who,
            type_name(other)
        )),
    }
}

fn str_val(s: impl Into<String>) -> Value {
    Value::Str(s.into().into())
}

/// Build a Spid3r `map` from string pairs.
fn make_map(pairs: Vec<(String, Value)>) -> Result<Value, String> {
    let mut flat = Vec::with_capacity(pairs.len() * 2);
    for (k, v) in pairs {
        flat.push(str_val(k));
        flat.push(v);
    }
    collections::construct("map", flat)
}

/// Read `(name, value)` pairs out of a header map (`null` = no headers).
fn header_pairs(v: &Value, who: &str) -> Result<Vec<(String, String)>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Map(m) => {
            let m = m.lock().unwrap();
            let mut out = Vec::with_capacity(m.entries.len());
            for (k, val) in &m.entries {
                let name = k.display();
                let value = match val {
                    Value::Str(s) => s.to_string(),
                    other => display_value(other),
                };
                // Reject CR/LF so user data can never inject extra headers
                // or split the response.
                if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                    return Err(format!("{}: header '{}' contains a line break", who, name));
                }
                if name.trim().is_empty() {
                    return Err(format!("{}: empty header name", who));
                }
                out.push((name, value));
            }
            Ok(out)
        }
        // A list of `{name, value}` maps: needed when the same header name
        // must appear more than once (multiple Set-Cookie headers).
        Value::List(l) => {
            let items = l.lock().unwrap().clone_items();
            let mut out = Vec::with_capacity(items.len());
            for item in &items {
                let m = match item {
                    Value::Map(m) => m.lock().unwrap(),
                    other => {
                        return Err(format!(
                            "{} expects a list of {{name, value}} maps, found {}",
                            who,
                            crate::value::type_name(other)
                        ))
                    }
                };
                let name = m
                    .entries
                    .iter()
                    .find(|(k, _)| k.display() == "name")
                    .map(|(_, v)| display_value(v))
                    .unwrap_or_default();
                let value = m
                    .entries
                    .iter()
                    .find(|(k, _)| k.display() == "value")
                    .map(|(_, v)| display_value(v))
                    .unwrap_or_default();
                if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
                    return Err(format!("{}: header '{}' contains a line break", who, name));
                }
                if name.trim().is_empty() {
                    return Err(format!("{}: empty header name", who));
                }
                out.push((name, value));
            }
            Ok(out)
        }
        other => Err(format!(
            "{} expects a map of headers, found {}",
            who,
            type_name(other)
        )),
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn io_msg(who: &str, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            format!(
                "{}: timed out (net.timeout_ms / SPID3R_NET_TIMEOUT_MS sets the limit, \
                 tcp_set_timeout overrides it per connection)",
                who
            )
        }
        _ => format!("{}: {}", who, e),
    }
}

/// Default read/write timeout for HTTP framing: `net.timeout_ms`
/// (`spid3r.ini`; default 30 000; `0` disables). `SPID3R_NET_TIMEOUT_MS`
/// keeps working through the config loader's generic per-key env override,
/// so the environment variable and the INI key are one value, not two.
///
/// Audit A-16: `read_head` had no deadline, so a client that dribbles one byte
/// per minute (slowloris) held a server worker forever. Raw `tcp_*` connections
/// keep whatever timeout the program sets; the default is applied when a
/// connection enters HTTP framing, which is the unbounded wait a hostile peer
/// controls. Read through the live config on every call so a connection
/// accepted after `spid3r config reload` picks up the new deadline.
fn default_io_timeout() -> Option<Duration> {
    let ms = crate::config::get("net.timeout_ms")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30_000);
    if ms == 0 {
        None
    } else {
        Some(Duration::from_millis(ms))
    }
}

/// Largest accepted message body for the framing natives (absolute ceiling).
///
/// `net.max_body` (`spid3r.ini`) is the operator-facing limit the HTTP server
/// enforces with a 413 (stdlib/http.matrix, after the body is framed). This
/// Rust-side cap exists so the framing natives stay safe even without that
/// policy layer. It follows the configured value *upward* — so the ini can
/// raise it to the 64 MiB schema ceiling — but never below the 8 MiB
/// compile-time default: a below-default limit is a policy choice for the 413
/// layer, not a reason to turn framing into a hard error, and following it
/// down would turn the server's 413 diagnostic into a bare 400. Read through
/// the live config so a reload applies to requests framed after it.
fn max_body_bytes() -> usize {
    let configured = crate::config::get("net.max_body")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(DEFAULT_BODY_BYTES as i64);
    configured
        .clamp(DEFAULT_BODY_BYTES as i64, MAX_BODY_CEILING as i64)
        .max(0) as usize
}

/// Give `stream` the default timeout unless the program already set one.
///
/// A timeout the program chose with `tcp_set_timeout` always wins: silently
/// shortening it would break a deliberately patient connection.
fn ensure_io_timeout(stream: &ConnStream) -> Result<(), String> {
    match stream.read_timeout() {
        Ok(Some(_)) => Ok(()),
        Ok(None) => match default_io_timeout() {
            Some(t) => stream
                .set_read_timeout(Some(t))
                .and_then(|_| stream.set_write_timeout(Some(t)))
                .map_err(|e| io_msg("net", &e)),
            None => Ok(()),
        },
        Err(e) => Err(io_msg("net", &e)),
    }
}

fn connect_with_timeout(addr: &str) -> std::io::Result<TcpStream> {
    let mut last = None;
    for sa in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "address resolved to nothing")
    }))
}

// -------------------------------------------------------------------- TCP

/// `tcp_listen("127.0.0.1:8080")` -> `ok(listener)` / `err(msg)`.
/// Port `0` picks a free port; read it back with `tcp_local_addr`.
fn n_tcp_listen(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_listen", &args, 1)?;
    let addr = want_str(&args[0], "tcp_listen")?;
    match TcpListener::bind(&addr) {
        Ok(l) => ok(Value::Int(register(Sock::Listener(Arc::new(
            ListenerState {
                listener: Arc::new(l),
                nonblock_waiters: Mutex::new(0),
            },
        ))))),
        Err(e) => err(format!("tcp_listen '{}': {}", addr, e)),
    }
}

/// `tcp_accept(listener)` -> `ok(conn)`. Blocks the calling task's worker
/// until a client connects. Works for both plain TCP listeners and Unix
/// domain socket listeners (`uds_listen`).
fn n_tcp_accept(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_accept", &args, 1)?;
    let id = want_int(&args[0], "tcp_accept")?;
    #[cfg(unix)]
    if let Some(Sock::UdsListener(listener, _)) = lookup(id) {
        return match listener.accept() {
            Ok((stream, _)) => {
                if lookup(id).is_none() {
                    let _ = stream.shutdown(Shutdown::Both);
                    return err("tcp_accept: listener closed");
                }
                ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new_uds(
                    stream,
                ))))))
            }
            Err(e) => err(io_msg("tcp_accept", &e)),
        };
    }
    let listener = get_listener(id, "tcp_accept")?;
    match listener.accept() {
        Ok((stream, _)) => {
            // `tcp_close` on the listener wakes a blocked accept with a
            // throwaway connection; drop it and report the closure.
            if lookup(id).is_none() {
                let _ = stream.shutdown(Shutdown::Both);
                return err("tcp_accept: listener closed");
            }
            let _ = stream.set_nodelay(true);
            ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new(
                stream,
            ))))))
        }
        Err(e) => err(io_msg("tcp_accept", &e)),
    }
}

/// Wait up to `wait_ms` for an incoming connection on `listener` via OS readiness
/// while marking the thread as blocked for scheduler GC quiescence.
#[cfg(not(target_arch = "wasm32"))]
fn wait_listener_readable(listener: &TcpListener, wait_ms: i32) {
    let _blocked = crate::sched::enter_blocked();
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        let mut pfd = sys::PollFd {
            fd: listener.as_raw_socket() as usize,
            events: sys::POLLIN,
            revents: 0,
        };
        // SAFETY: WSAPoll receives a valid mutable pointer and exact element count for the local/slice WSAPOLLFD array.
        let rc = unsafe { sys::WSAPoll(&mut pfd, 1, wait_ms) };
        if rc < 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut pfd = sys::PollFd {
            fd: listener.as_raw_fd(),
            events: sys::POLLIN,
            revents: 0,
        };
        // SAFETY: poll receives a valid mutable pointer and exact element count for the local/slice pollfd array.
        let rc = unsafe { sys::poll(&mut pfd, 1, wait_ms) };
        if rc < 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = listener;
        let _ = wait_ms;
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// `tcp_accept_timeout(listener, timeout_ms)` -> `ok(conn)` / `null` on
/// timeout / `err(msg)`.
///
/// `tcp_accept` blocks the worker until a client connects, and the only way to
/// interrupt a blocked `accept` is to poke it with a connection — which is what
/// `tcp_close` does. That poke is best-effort: `std` gives no guarantee that a
/// blocked accept wakes when the socket is closed, and on Windows a failed
/// self-connect leaves it blocked forever. A server that polls needs a bound it
/// controls, not a wake it hopes for.
///
/// Uses a refcounted non-blocking guard so multiple worker acceptors can poll the
/// same listener safely without racing on `set_nonblocking(false)`.
fn n_tcp_accept_timeout(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_accept_timeout", &args, 2)?;
    let id = want_int(&args[0], "tcp_accept_timeout")?;
    let timeout_ms = want_int(&args[1], "tcp_accept_timeout")?.max(0) as u64;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (id, timeout_ms);
        Err("tcp_accept_timeout: networking is not available in WebAssembly".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        #[cfg(unix)]
        if let Some(Sock::UdsListener(listener, _)) = lookup(id) {
            listener
                .set_nonblocking(true)
                .map_err(|e| io_msg("tcp_accept_timeout", &e))?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let outcome: Result<Value, String> = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if lookup(id).is_none() {
                            let _ = stream.shutdown(Shutdown::Both);
                            break err("tcp_accept: listener closed");
                        }
                        let _ = stream.set_nonblocking(false);
                        break ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new_uds(
                            stream,
                        ))))));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if lookup(id).is_none() {
                            break err("tcp_accept: listener closed");
                        }
                        if Instant::now() >= deadline {
                            break Ok(Value::Null);
                        }
                        let _blocked = crate::sched::enter_blocked();
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => break err(io_msg("tcp_accept_timeout", &e)),
                }
            };
            let _ = listener.set_nonblocking(false);
            return outcome;
        }
        let state = get_listener_state(id, "tcp_accept_timeout")?;
        let listener = &state.listener;
        let _nb_guard = ListenerNonblockGuard::acquire(&state, "tcp_accept_timeout")?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // Same closure check as the blocking form: `tcp_close` may have
                    // removed the handle while we waited.
                    if lookup(id).is_none() {
                        let _ = stream.shutdown(Shutdown::Both);
                        return err("tcp_accept: listener closed");
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    return ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new(
                        stream,
                    ))))));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if lookup(id).is_none() {
                        return err("tcp_accept: listener closed");
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(Value::Null);
                    }
                    let rem_ms = deadline.duration_since(now).as_millis().clamp(1, 20) as i32;
                    wait_listener_readable(listener, rem_ms);
                }
                Err(e) => return err(io_msg("tcp_accept_timeout", &e)),
            }
        }
    }
}

/// `tls_listen(cert_path, key_path, port)` -> `ok(listener)` / `err(msg)`.
///
/// Minimal PKCS#12-only design: `cert_path` must point to a DER-encoded
/// PKCS#12 (`.p12` / `.pfx`) identity archive containing the server certificate
/// chain and private key, and `key_path` is the PKCS#12 passphrase string (or
/// `""` / `null` for an empty passphrase; never opened on disk). PEM and
/// separate key files are rejected cleanly.
///
/// `port` may be an `int` (`0..=65535`, bound on `127.0.0.1:<port>`) or an
/// explicit `"host:port"` string (e.g. `"127.0.0.1:0"` or `"0.0.0.0:8443"`).
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
pub(crate) fn n_tls_listen(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_listen";
    arity(WHO, &args, 3)?;
    let cert_path = want_str(&args[0], WHO)?;
    let passphrase = match &args[1] {
        Value::Str(s) => s.to_string(),
        Value::Null => String::new(),
        other => {
            return Err(format!(
                "{} expects a passphrase string or null for key_path, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let bind_addr = match &args[2] {
        Value::Int(p) => {
            if !(0..=65535).contains(p) {
                return Err(format!(
                    "{}: port must be between 0 and 65535, got {}",
                    WHO, p
                ));
            }
            format!("127.0.0.1:{}", p)
        }
        Value::Str(s) => s.to_string(),
        other => {
            return Err(format!(
                "{} expects an int port or address string, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    if crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem {
        return Err("sandboxed: filesystem access denied".to_string());
    }
    crate::stdlib::fs_policy::check_path(&cert_path)?;
    let der = match crate::stdlib::read_file_bytes_capped(&cert_path, WHO) {
        Ok(b) => b,
        Err(e) => return err(e),
    };
    let trimmed = match der.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(i) => &der[i..],
        None => &[],
    };
    if trimmed.starts_with(b"-----BEGIN ") || der.windows(11).any(|w| w == b"-----BEGIN ") {
        return err(format!(
            "{}: PEM certificates are not supported; pass a PKCS#12 (.p12 / .pfx) file in cert_path and its passphrase (or \"\" / null) in key_path",
            WHO
        ));
    }
    let identity = match native_tls::Identity::from_pkcs12(&der, &passphrase) {
        Ok(id) => id,
        Err(e) => {
            let lower_cert = cert_path.to_ascii_lowercase();
            let lower_key = passphrase.to_ascii_lowercase();
            if lower_cert.ends_with(".pem")
                || lower_cert.ends_with(".crt")
                || lower_key.ends_with(".pem")
                || lower_key.ends_with(".key")
            {
                return err(format!(
                    "{}: PEM / separate key files are not supported; pass a PKCS#12 (.p12 / .pfx) file in cert_path and its passphrase (or \"\" / null) in key_path ({})",
                    WHO, e
                ));
            }
            return err(format!(
                "{} '{}': invalid PKCS#12 identity: {}",
                WHO, cert_path, e
            ));
        }
    };
    let acceptor = match native_tls::TlsAcceptor::new(identity) {
        Ok(a) => a,
        Err(e) => return err(format!("{}: TLS setup failed: {}", WHO, e)),
    };
    match TcpListener::bind(&bind_addr) {
        Ok(l) => ok(Value::Int(register(Sock::TlsListener(
            Arc::new(acceptor),
            Arc::new(l),
        )))),
        Err(e) => err(format!("{} '{}': {}", WHO, bind_addr, e)),
    }
}

#[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
pub(crate) fn n_tls_listen(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err(
        "tls_listen needs the `tls` feature (rebuild the toolchain with --features tls); \
         the zero-dependency core ships without a TLS stack"
            .to_string(),
    )
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn n_tls_listen(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("tls_listen is not supported on WebAssembly".to_string())
}

/// `tls_accept(listener, timeout_ms?)` -> `ok(conn)` / `null` on timeout / `err(msg)`.
///
/// Accepts a TCP connection (blocking if `timeout_ms` is omitted or `null`, or
/// polling non-blocking up to `timeout_ms`), completes the server-side TLS
/// handshake bounded by `default_io_timeout()`, and wraps the stream via
/// `Conn::new_tls`.
///
/// TLS readiness caveat (`kernel_poll` / `tcp_poll` / `eventloop.rs`):
/// `tcp_poll` and `event_loop_run` watch the underlying raw TCP file descriptor
/// (`TlsStream::get_ref()`). Kernel TCP readability (`POLLIN`) does **not**
/// guarantee decrypted application bytes are ready (a partial TLS record or
/// key-update/renegotiation record makes the fd readable while `read()`
/// blocks or returns `WouldBlock`), and bytes already decrypted and buffered
/// inside `TlsStream` are invisible to `poll(2)` / `WSAPoll`.
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn n_tls_accept(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_accept";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let timeout = match args.get(1) {
        None | Some(Value::Null) => None,
        Some(Value::Int(ms)) => {
            if *ms < 0 {
                return Err(format!(
                    "{}: timeout_ms must be >= 0 (or null for blocking)",
                    WHO
                ));
            }
            Some(Duration::from_millis(*ms as u64))
        }
        Some(other) => {
            return Err(format!(
                "{} expects an int timeout or null, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let (acceptor, listener) = get_tls_listener(id, WHO)?;

    let stream = if let Some(dur) = timeout {
        if let Err(e) = listener.set_nonblocking(true) {
            return err(io_msg(WHO, &e));
        }
        let deadline = Instant::now() + dur;
        enum AcceptStep {
            Stream(TcpStream),
            TimedOut,
            Closed,
            IoErr(std::io::Error),
        }
        let step = loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if lookup(id).is_none() {
                        let _ = stream.shutdown(Shutdown::Both);
                        break AcceptStep::Closed;
                    }
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    break AcceptStep::Stream(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if lookup(id).is_none() {
                        break AcceptStep::Closed;
                    }
                    if Instant::now() >= deadline {
                        break AcceptStep::TimedOut;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => break AcceptStep::IoErr(e),
            }
        };
        let _ = listener.set_nonblocking(false);
        match step {
            AcceptStep::Stream(s) => s,
            AcceptStep::TimedOut => return Ok(Value::Null),
            AcceptStep::Closed => return err("tls_accept: listener closed"),
            AcceptStep::IoErr(e) => return err(io_msg(WHO, &e)),
        }
    } else {
        match listener.accept() {
            Ok((stream, _)) => {
                if lookup(id).is_none() {
                    let _ = stream.shutdown(Shutdown::Both);
                    return err("tls_accept: listener closed");
                }
                let _ = stream.set_nodelay(true);
                stream
            }
            Err(e) => return err(io_msg(WHO, &e)),
        }
    };

    // Bound the TLS handshake with default_io_timeout() (not the accept poll
    // timeout) so a stalling client cannot wedge a worker forever.
    if let Some(hs_t) = default_io_timeout() {
        let _ = stream.set_read_timeout(Some(hs_t));
        let _ = stream.set_write_timeout(Some(hs_t));
    }
    let tls_stream = match acceptor.accept(stream) {
        Ok(s) => s,
        Err(native_tls::HandshakeError::WouldBlock(_)) => {
            return err(format!("{}: TLS handshake timed out", WHO));
        }
        Err(native_tls::HandshakeError::Failure(e)) => {
            return err(format!("{}: TLS handshake failed: {}", WHO, e));
        }
    };
    // Clear handshake timeouts so ensure_io_timeout / tcp_set_timeout sees
    // the same clean state (read_timeout() == None) as tcp_accept.
    let _ = tls_stream.get_ref().set_read_timeout(None);
    let _ = tls_stream.get_ref().set_write_timeout(None);
    ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new_tls(
        tls_stream,
    ))))))
}

#[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
fn n_tls_accept(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err(
        "tls_accept needs the `tls` feature (rebuild the toolchain with --features tls); \
         the zero-dependency core ships without a TLS stack"
            .to_string(),
    )
}

#[cfg(target_arch = "wasm32")]
fn n_tls_accept(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("tls_accept is not supported on WebAssembly".to_string())
}

/// `uds_listen(path)` -> `ok(listener_id)` / `err(msg)`.
///
/// Binds a Unix Domain Socket listener at `path` on Unix platforms. On
/// non-Unix platforms (Windows, WebAssembly), returns `err(...)`.
pub(crate) fn n_uds_listen(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("uds_listen", &args, 1)?;
    let path = want_str(&args[0], "uds_listen")?;
    #[cfg(unix)]
    {
        match std::os::unix::net::UnixListener::bind(&path) {
            Ok(l) => ok(Value::Int(register(Sock::UdsListener(Arc::new(l), path)))),
            Err(e) => err(format!("uds_listen '{}': {}", path, e)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        err("uds_listen: Unix domain sockets are only supported on Unix platforms")
    }
}

/// `uds_connect(path)` -> `ok(conn_id)` / `err(msg)`.
///
/// Connects to a Unix Domain Socket at `path` on Unix platforms. On
/// non-Unix platforms (Windows, WebAssembly), returns `err(...)`.
pub(crate) fn n_uds_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("uds_connect", &args, 1)?;
    let path = want_str(&args[0], "uds_connect")?;
    #[cfg(unix)]
    {
        match std::os::unix::net::UnixStream::connect(&path) {
            Ok(s) => ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new_uds(
                s,
            )))))),
            Err(e) => err(format!("uds_connect '{}': {}", path, e)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        err("uds_connect: Unix domain sockets are only supported on Unix platforms")
    }
}

/// `tcp_connect("example.com:80")` -> `ok(conn)` / `err(msg)`.
fn n_tcp_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_connect", &args, 1)?;
    let addr = want_str(&args[0], "tcp_connect")?;
    match connect_with_timeout(&addr) {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new(s))))))
        }
        Err(e) => err(format!("tcp_connect '{}': {}", addr, e)),
    }
}

/// `tcp_read(conn, max_bytes)` -> `ok(text)`; `ok("")` means the peer closed
/// the connection. Invalid UTF-8 is replaced with U+FFFD.
fn n_tcp_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_read", &args, 2)?;
    let id = want_int(&args[0], "tcp_read")?;
    let max = want_int(&args[1], "tcp_read")?;
    if max <= 0 || max > MAX_READ_BYTES {
        return Err(format!(
            "tcp_read: max_bytes must be between 1 and {}",
            MAX_READ_BYTES
        ));
    }
    let conn = get_stream(id, "tcp_read")?;
    // Bytes a readiness probe read ahead come first.
    let ahead = {
        let mut p = conn.pending.lock().unwrap();
        if p.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut *p)
        }
    };
    if !ahead.is_empty() {
        let take = ahead.len().min(max as usize);
        let chunk = ahead[..take].to_vec();
        let rest = ahead[take..].to_vec();
        *conn.pending.lock().unwrap() = rest;
        return ok(str_val(String::from_utf8_lossy(&chunk).into_owned()));
    }
    let mut buf = vec![0u8; max as usize];
    let mut stream = conn.stream.lock().unwrap();
    match stream.read(&mut buf) {
        Ok(n) => ok(str_val(String::from_utf8_lossy(&buf[..n]).into_owned())),
        Err(e) => err(io_msg("tcp_read", &e)),
    }
}

/// `tcp_write(conn, text)` -> `ok(bytes_written)` / `err(msg)`.
fn n_tcp_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_write", &args, 2)?;
    let id = want_int(&args[0], "tcp_write")?;
    let text = want_str(&args[1], "tcp_write")?;
    let conn = get_stream(id, "tcp_write")?;
    let mut stream = conn.stream.lock().unwrap();
    match stream
        .write_all(text.as_bytes())
        .and_then(|_| stream.flush())
    {
        Ok(()) => ok(Value::Int(text.len() as i64)),
        Err(e) => err(io_msg("tcp_write", &e)),
    }
}

/// `tcp_read_exact(conn, n)` -> `ok(bytes)`.
///
/// Blocks until `n` bytes have arrived or the peer closes (a short result means
/// EOF). This is the primitive a length-prefixed protocol needs: `tcp_read`
/// returns whatever happened to be in the socket buffer and decodes it as
/// UTF-8, which is useless for a FastCGI record header.
fn n_tcp_read_exact(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_read_exact";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let n = want_int(&args[1], WHO)?;
    if !(0..=MAX_READ_BYTES).contains(&n) {
        return Err(format!(
            "{}: n must be between 0 and {}",
            WHO, MAX_READ_BYTES
        ));
    }
    let conn = get_stream(id, WHO)?;
    let mut out: Vec<u8> = Vec::with_capacity(n as usize);
    {
        let mut pending = conn.pending.lock().unwrap();
        if !pending.is_empty() {
            let take = pending.len().min(n as usize);
            out.extend_from_slice(&pending[..take]);
            pending.drain(..take);
        }
    }
    let mut stream = conn.stream.lock().unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    while out.len() < n as usize {
        let want = ((n as usize) - out.len()).min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(k) => out.extend_from_slice(&buf[..k]),
            Err(e) => return err(io_msg(WHO, &e)),
        }
    }
    ok(Value::Bytes(new_ref(out)))
}

/// `tcp_write_bytes(conn, bytes)` -> `ok(bytes_written)`.
fn n_tcp_write_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_write_bytes";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let data = match &args[1] {
        Value::Bytes(b) => b.lock().unwrap().clone(),
        Value::Str(s) => s.as_bytes().to_vec(),
        other => return Err(format!("{} expects bytes, found {}", WHO, type_name(other))),
    };
    let conn = get_stream(id, WHO)?;
    let mut stream = conn.stream.lock().unwrap();
    match stream.write_all(&data).and_then(|_| stream.flush()) {
        Ok(()) => ok(Value::Int(data.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `tcp_recv_to_file(conn, path)` -> `ok(bytes)`; reads until the peer closes
/// the connection and writes the payload straight to `path`.
///
/// This exists because `tcp_read` hands back a **string**: the stream is
/// decoded as UTF-8 and invalid sequences become U+FFFD, which is fine for
/// HTTP/SMTP/FTP control channels and fatal for a binary download. Here the
/// bytes never enter a `Value::Str` - they go from the socket buffer to the
/// file in 64 KiB chunks - so `FTP RETR` (and any other binary body) is
/// byte-exact and needs memory proportional to one chunk, not to the file.
///
/// A partial file is left behind on a read error, which is deliberate: the
/// caller gets `err` and can delete it, rather than silently receiving a
/// truncated file that looks complete.
pub(crate) fn n_tcp_recv_to_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_recv_to_file", &args, 2)?;
    let id = want_int(&args[0], "tcp_recv_to_file")?;
    let path = want_str(&args[1], "tcp_recv_to_file")?;
    let conn = get_stream(id, "tcp_recv_to_file")?;
    let mut file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => return err(format!("tcp_recv_to_file '{}': {}", path, e)),
    };
    let mut total: u64 = 0;
    // Bytes a readiness probe read ahead come first (they are already off the
    // socket, so the read loop below would never see them).
    let ahead = {
        let mut p = conn.pending.lock().unwrap();
        std::mem::take(&mut *p)
    };
    if !ahead.is_empty() {
        if let Err(e) = file.write_all(&ahead) {
            return err(format!("tcp_recv_to_file '{}': {}", path, e));
        }
        total += ahead.len() as u64;
    }
    let mut stream = conn.stream.lock().unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = file.write_all(&buf[..n]) {
                    return err(format!("tcp_recv_to_file '{}': {}", path, e));
                }
                total += n as u64;
            }
            Err(e) => return err(io_msg("tcp_recv_to_file", &e)),
        }
    }
    if let Err(e) = file.flush() {
        return err(format!("tcp_recv_to_file '{}': {}", path, e));
    }
    ok(Value::Int(total as i64))
}

/// `tcp_send_file(conn, path)` -> `ok(bytes)`; streams a file to the peer.
///
/// The counterpart of `tcp_recv_to_file`: binary upload (`FTP STOR`) without
/// a UTF-8 round trip. The handle is left open on purpose - the caller decides
/// when to half-close it (`tcp_close` sends FIN, which is what an FTP data
/// connection needs so the server stops reading).
pub(crate) fn n_tcp_send_file(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_send_file", &args, 2)?;
    let id = want_int(&args[0], "tcp_send_file")?;
    let path = want_str(&args[1], "tcp_send_file")?;
    let conn = get_stream(id, "tcp_send_file")?;
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => return err(format!("tcp_send_file '{}': {}", path, e)),
    };
    let mut stream = conn.stream.lock().unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return err(format!("tcp_send_file '{}': {}", path, e)),
        };
        if let Err(e) = stream.write_all(&buf[..n]) {
            return err(io_msg("tcp_send_file", &e));
        }
        total += n as u64;
    }
    if let Err(e) = stream.flush() {
        return err(io_msg("tcp_send_file", &e));
    }
    ok(Value::Int(total as i64))
}

fn close_listener(l: Arc<TcpListener>) {
    // If another thread is currently blocked in `tcp_accept` / `tls_accept`, std
    // cannot interrupt a blocking accept() directly; poke it with a
    // short-lived connection so the acceptor notices the closure.
    // When `strong_count == 1`, no acceptor holds a clone of `l`, so
    // dropping `l` below closes the OS listener socket immediately.
    if Arc::strong_count(&l) > 1 {
        if let Ok(mut addr) = l.local_addr() {
            if addr.ip().is_unspecified() {
                addr = match addr {
                    SocketAddr::V4(a) => SocketAddr::from(([127, 0, 0, 1], a.port())),
                    SocketAddr::V6(a) => {
                        SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, a.port()))
                    }
                };
            }
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(250));
        }
    }
    drop(l);
}

/// `tcp_close(handle)` -> `true` if the handle was open. Closing a listener
/// also wakes any task blocked in `tcp_accept` or `tls_accept` on it.
fn n_tcp_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_close", &args, 1)?;
    let id = want_int(&args[0], "tcp_close")?;
    let removed = table().lock().unwrap().remove(&id);
    match removed {
        Some(Sock::Stream(s)) => {
            let _ = s.stream.lock().unwrap().shutdown(Shutdown::Both);
            Ok(Value::Bool(true))
        }
        Some(Sock::Ws(s)) => {
            let _ = s.stream.lock().unwrap().shutdown(Shutdown::Both);
            Ok(Value::Bool(true))
        }
        Some(Sock::Udp(s)) => {
            // Dropping the last Arc closes the socket; no shutdown needed.
            drop(s);
            Ok(Value::Bool(true))
        }
        Some(Sock::Listener(state)) => {
            close_listener(state.listener.clone());
            Ok(Value::Bool(true))
        }
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Some(Sock::TlsListener(acceptor, l)) => {
            drop(acceptor);
            close_listener(l);
            Ok(Value::Bool(true))
        }
        #[cfg(unix)]
        Some(Sock::UdsListener(l, path)) => {
            if Arc::strong_count(&l) > 1 {
                let _ = std::os::unix::net::UnixStream::connect(&path);
            }
            drop(l);
            let _ = std::fs::remove_file(&path);
            Ok(Value::Bool(true))
        }
        None => Ok(Value::Bool(false)),
    }
}

/// `tcp_local_addr(handle)` -> `ok("127.0.0.1:54321")`.
fn n_tcp_local_addr(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_local_addr", &args, 1)?;
    let id = want_int(&args[0], "tcp_local_addr")?;
    let addr = match lookup(id) {
        Some(Sock::Listener(state)) => state.listener.local_addr().map(|a| a.to_string()),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Some(Sock::TlsListener(_, l)) => l.local_addr().map(|a| a.to_string()),
        #[cfg(unix)]
        Some(Sock::UdsListener(_, path)) => Ok(path),
        Some(Sock::Stream(s)) => s.stream.lock().unwrap().local_addr_str(),
        Some(Sock::Udp(s)) => s.local_addr().map(|a| a.to_string()),
        Some(Sock::Ws(s)) => s.stream.lock().unwrap().local_addr_str(),
        None => return Err(format!("tcp_local_addr: handle {} is not open", id)),
    };
    match addr {
        Ok(a) => ok(str_val(a)),
        Err(e) => err(io_msg("tcp_local_addr", &e)),
    }
}

/// `tcp_peer_addr(conn)` -> `ok("203.0.113.7:51000")`.
fn n_tcp_peer_addr(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_peer_addr", &args, 1)?;
    let id = want_int(&args[0], "tcp_peer_addr")?;
    let conn = get_stream(id, "tcp_peer_addr")?;
    let addr = conn.stream.lock().unwrap().peer_addr_str();
    match addr {
        Ok(a) => ok(str_val(a)),
        Err(e) => err(io_msg("tcp_peer_addr", &e)),
    }
}

/// `tcp_set_timeout(conn, ms)` — read/write timeout; `0` disables it.
fn n_tcp_set_timeout(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("tcp_set_timeout", &args, 2)?;
    let id = want_int(&args[0], "tcp_set_timeout")?;
    let ms = want_int(&args[1], "tcp_set_timeout")?;
    if ms < 0 {
        return Err("tcp_set_timeout: ms must be >= 0".to_string());
    }
    let stream = get_stream(id, "tcp_set_timeout")?;
    let t = if ms == 0 {
        None
    } else {
        Some(Duration::from_millis(ms as u64))
    };
    let s = stream.stream.lock().unwrap();
    match s.set_read_timeout(t).and_then(|_| s.set_write_timeout(t)) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg("tcp_set_timeout", &e)),
    }
}

/// `tcp_poll(conn_ids, timeout_ms)` -> `ok({readable: [...], writable: [...]})`
///
/// Waits until at least one of the given connections has data to read, or
/// the timeout expires (0 = do not wait). This is the readiness primitive
/// behind an evented server: one task can watch many connections instead of
/// blocking on each in turn.
///
/// On platforms with a readiness syscall the wait is done by the kernel
/// (`poll(2)` / `WSAPoll`), asking about *readability only* — a connected
/// socket is nearly always writable, so including POLLOUT would make the call
/// return immediately and never actually wait for data. Elsewhere (wasm32) the
/// portable probe loop reads ahead into the connection's pending buffer, so
/// polling never loses data either way: the next `tcp_read` hands the probed
/// bytes over first.
///
/// `writable` lists the connections that are open for writing. By default
/// (`check_writable = false`) it is reported optimistically on every platform
/// because the wait is on readability; pass `true` as the 3rd argument to
/// include `POLLOUT` and report actual kernel writability instead.
///
/// TLS caveat: for TLS connections, `kernel_poll` watches the underlying TCP
/// fd (`TlsStream::get_ref()`), so `readable` means ciphertext/TCP bytes or EOF
/// are present at the OS socket, **not** that decrypted application bytes are
/// ready (a partial TLS record or renegotiation/key-update record can make
/// the TCP fd readable while `read()` blocks or returns `WouldBlock`), and
/// bytes already decrypted/buffered inside `TlsStream` are invisible to
/// `poll(2)` / `WSAPoll`.
fn n_tcp_poll(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_poll";
    if args.len() != 2 && args.len() != 3 {
        return Err(format!(
            "{} expects 2 or 3 arguments, found {}",
            WHO,
            args.len()
        ));
    }
    let ids = match collections::iter_values(&args[0]) {
        Ok(items) => {
            let mut out = Vec::with_capacity(items.len());
            for v in &items {
                out.push(want_int(v, WHO)?);
            }
            out
        }
        Err(_) => {
            return Err(format!(
                "{} expects a list of connection ids, found {}",
                WHO,
                type_name(&args[0])
            ))
        }
    };
    let timeout_ms = want_int(&args[1], WHO)?;
    if timeout_ms < 0 {
        return Err(format!("{}: timeout_ms must not be negative", WHO));
    }
    let check_writable = if args.len() == 3 {
        want_bool(&args[2], WHO)?
    } else {
        false
    };
    // Resolve the handles up front: the kernel call needs their sockets, and
    // resolving here also gives the caller the same error contract as the
    // fallback path.
    let mut socks: Vec<(i64, Sock)> = Vec::with_capacity(ids.len());
    for id in &ids {
        let sock = lookup(*id).ok_or_else(|| format!("{}: handle {} is not open", WHO, id))?;
        socks.push((*id, sock));
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (socks, timeout_ms, check_writable, &ids);
        Err("tcp_poll: networking is not available in WebAssembly".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut readable: Vec<i64> = Vec::new();
        let mut writable: Vec<i64> = Vec::new();

        // Any stream that already has buffered bytes in `pending` is immediately
        // readable without waiting on kernel poll.
        let mut pre_readable: Vec<i64> = Vec::new();
        for (id, sock) in &socks {
            if let Sock::Stream(c) | Sock::Ws(c) = sock {
                if !c.pending.lock().unwrap().is_empty() {
                    pre_readable.push(*id);
                }
            }
        }
        let poll_timeout = if pre_readable.is_empty() {
            timeout_ms as i32
        } else {
            0
        };

        // Kernel readiness first: one blocking call, woken by the OS the moment a
        // socket becomes ready. The probe loop below only runs when the platform
        // call is unavailable or fails.
        let mut used_kernel = false;
        if let Some(results) = kernel_poll(&socks, poll_timeout, check_writable) {
            used_kernel = true;
            for (id, r, w) in results {
                if r || pre_readable.contains(&id) {
                    readable.push(id);
                }
                if w {
                    writable.push(id);
                }
            }
        }

        if !used_kernel {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            loop {
                readable.clear();
                for id in &ids {
                    if probe_readable(*id, WHO)? {
                        readable.push(*id);
                    }
                }
                if !readable.is_empty() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            for id in &ids {
                if lookup(*id).is_some() {
                    writable.push(*id);
                }
            }
        }
        let readable_values: Vec<Value> = readable.into_iter().map(Value::Int).collect();
        let writable_values: Vec<Value> = writable.into_iter().map(Value::Int).collect();
        let readable_list = collections::construct("list", readable_values)?;
        let writable_list = collections::construct("list", writable_values)?;
        collections::construct(
            "map",
            vec![
                Value::Str("readable".into()),
                readable_list,
                Value::Str("writable".into()),
                writable_list,
            ],
        )
    }
    .and_then(ok)
}

/// Is there data to read on this connection? Reads ahead into the pending
/// buffer so the bytes are not lost.
#[cfg(not(target_arch = "wasm32"))]
fn probe_readable(id: i64, who: &str) -> Result<bool, String> {
    let sock = lookup(id).ok_or_else(|| format!("{}: handle {} is not open", who, id))?;
    match sock {
        Sock::Stream(conn) | Sock::Ws(conn) => {
            let mut stream = conn.stream.lock().unwrap();
            let _ = stream.set_nonblocking(true);
            let mut buf = vec![0u8; 64 * 1024];
            let result = match stream.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let mut pending = conn.pending.lock().unwrap();
                    pending.extend_from_slice(&buf[..n]);
                    Ok(true)
                }
                Ok(0) => Ok(true), // the peer closed: readable (EOF)
                Ok(_) => Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(false),
                Err(e) => Err(io_msg(who, &e)),
            };
            // Restore blocking mode for the next ordinary read.
            let _ = stream.set_nonblocking(false);
            result
        }
        Sock::Udp(u) => {
            let _ = u.set_nonblocking(true);
            let mut buf = [0u8; 1];
            let result = match u.peek(&mut buf) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(false),
                Err(e) => Err(io_msg(who, &e)),
            };
            let _ = u.set_nonblocking(false);
            result
        }
        Sock::Listener(_) => Ok(false),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Sock::TlsListener(_, _) => Ok(false),
        #[cfg(unix)]
        Sock::UdsListener(_, _) => Ok(false),
    }
}

/// The UDP socket behind a handle.
fn udp_socket(v: &Value, who: &str) -> Result<Arc<UdpSocket>, String> {
    let id = want_int(v, who)?;
    get_udp(id, who)
}

/// Parse an IPv4 address argument.
fn want_ipv4(v: &Value, who: &str, what: &str) -> Result<std::net::Ipv4Addr, String> {
    let s = want_str(v, who)?;
    s.parse::<std::net::Ipv4Addr>()
        .map_err(|_| format!("{}: {} must be an IPv4 address, found '{}'", who, what, s))
}

/// Parse a boolean argument.
fn want_bool(v: &Value, who: &str) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        other => Err(format!(
            "{} expects a bool, found {}",
            who,
            type_name(other)
        )),
    }
}

/// `udp_join_multicast(handle, group, iface)` -> `ok(null)`. Joins an IPv4
/// multicast group on the given interface (`"0.0.0.0"` = the default route).
fn n_udp_join_multicast(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_join_multicast";
    arity(WHO, &args, 3)?;
    let sock = udp_socket(&args[0], WHO)?;
    let group = want_ipv4(&args[1], WHO, "group")?;
    let iface = want_ipv4(&args[2], WHO, "interface")?;
    match sock.join_multicast_v4(&group, &iface) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `udp_leave_multicast(handle, group, iface)` -> `ok(null)`.
fn n_udp_leave_multicast(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_leave_multicast";
    arity(WHO, &args, 3)?;
    let sock = udp_socket(&args[0], WHO)?;
    let group = want_ipv4(&args[1], WHO, "group")?;
    let iface = want_ipv4(&args[2], WHO, "interface")?;
    match sock.leave_multicast_v4(&group, &iface) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `udp_set_multicast_ttl(handle, ttl)` -> `ok(null)`. Hops for outgoing
/// multicast (0 = same host, 1 = same subnet, ...).
fn n_udp_set_multicast_ttl(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_set_multicast_ttl";
    arity(WHO, &args, 2)?;
    let sock = udp_socket(&args[0], WHO)?;
    let ttl = want_int(&args[1], WHO)?;
    if !(0..=255).contains(&ttl) {
        return Err(format!("{}: ttl must be between 0 and 255", WHO));
    }
    match sock.set_multicast_ttl_v4(ttl as u32) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `udp_set_broadcast(handle, on)` -> `ok(null)`.
fn n_udp_set_broadcast(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_set_broadcast";
    arity(WHO, &args, 2)?;
    let sock = udp_socket(&args[0], WHO)?;
    let on = want_bool(&args[1], WHO)?;
    match sock.set_broadcast(on) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

// ----------------------------------------------------------- WebSockets

/// SHA-1 (FIPS 180-4). Needed for the WebSocket handshake's
/// Sec-WebSocket-Accept; no dependency, ~60 lines.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let ml = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&ml.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        // SHA-1's round reads w[i] alongside w[i-3]/w[i-8]/w[i-14]/w[i-16];
        // the index loop is the clear form here.
        #[allow(clippy::needless_range_loop)]
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Client→server frames are masked; server→client frames are not
/// (RFC 6455 §5.1).
fn ws_masks_frames(conn: &Conn) -> bool {
    !conn.ws_server_side.load(Ordering::Relaxed)
}

/// The RFC 6455 accept value for a client key.
fn ws_accept_key(key: &str) -> String {
    let mut material = String::from(key);
    material.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    crate::stdlib::base64_encode_bytes(&sha1(material.as_bytes()), crate::stdlib::B64_STD, true)
}

/// A fresh 16-byte client key drawn from the OS CSPRNG, base64-encoded
/// (RFC 6455 §4.1).
fn ws_client_key() -> Result<String, String> {
    let mut raw = [0u8; 16];
    crate::stdlib::entropy::fill_random(&mut raw)?;
    Ok(crate::stdlib::base64_encode_bytes(
        &raw,
        crate::stdlib::B64_STD,
        true,
    ))
}

/// Read exactly `n` bytes from a connection, honoring the probe's pending
/// buffer. Returns fewer bytes only at EOF.
fn read_exact_conn(conn: &Conn, n: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(n);
    {
        let mut pending = conn.pending.lock().unwrap();
        let take = pending.len().min(n);
        out.extend_from_slice(&pending[..take]);
        pending.drain(..take);
    }
    let mut stream = conn.stream.lock().unwrap();
    while out.len() < n {
        let want = n - out.len();
        let mut buf = vec![0u8; want];
        match stream.read(&mut buf) {
            Ok(0) => break, // EOF
            Ok(k) => out.extend_from_slice(&buf[..k]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(io_msg("websocket", &e)),
        }
    }
    Ok(out)
}

/// Read the HTTP head (up to and including the blank line) from a connection.
fn read_head_conn(conn: &Conn) -> Result<String, String> {
    let mut head: Vec<u8> = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        {
            let mut pending = conn.pending.lock().unwrap();
            if !pending.is_empty() {
                byte[0] = pending[0];
                pending.drain(..1);
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    return Ok(String::from_utf8_lossy(&head).into_owned());
                }
                continue;
            }
        }
        let mut stream = conn.stream.lock().unwrap();
        match stream.read(&mut byte) {
            Ok(0) => return Err("websocket: connection closed during the handshake".into()),
            Ok(_) => {}
            Err(e) => return Err(io_msg("websocket", &e)),
        }
        drop(stream);
        head.push(byte[0]);
        if head.len() > MAX_HEAD_BYTES {
            return Err("websocket: handshake head exceeds 64 KiB".into());
        }
        if head.ends_with(b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&head).into_owned());
        }
    }
}

fn ws_conn(id: i64, who: &str) -> Result<Arc<Conn>, String> {
    match lookup(id) {
        Some(Sock::Ws(c)) => Ok(c),
        Some(Sock::Stream(_)) => Err(format!(
            "{}: handle {} is a raw TCP connection, not a WebSocket",
            who, id
        )),
        Some(_) => Err(format!("{}: handle {} is not a WebSocket", who, id)),
        None => Err(format!("{}: handle {} is not open", who, id)),
    }
}

/// Parse `ws://host[:port]/path` or `wss://host[:port]/path`.
fn parse_ws_url(url: &str) -> Result<(bool, String, String, String), String> {
    // SEC-F6: reject ASCII control characters (CR/LF/NUL/etc.) up front so
    // handshake headers cannot be injected via the URL.
    if url.chars().any(|c| c.is_ascii_control()) {
        return Err(
            "ws_connect: URL contains control characters (possible header injection)".to_string(),
        );
    }
    let (secure, rest) = if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else {
        return Err("ws_connect: only ws:// and wss:// URLs are supported".to_string());
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("ws_connect: the URL has no host".to_string());
    }
    let default_port = if secure { 443 } else { 80 };
    let host_port = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{}:{}", authority, default_port)
    };
    let host = match authority.rsplit_once(':') {
        Some((h, _)) if !h.contains(']') => h.to_string(),
        _ => authority.to_string(),
    };
    Ok((secure, host, host_port, path.to_string()))
}

#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub(crate) struct TlsClientOpts {
    pub(crate) ca_cert: Option<String>,
    pub(crate) ca_pem: Option<String>,
}

fn parse_tls_client_opts(opts: Option<&Value>, who: &str) -> Result<Option<TlsClientOpts>, String> {
    let Some(v) = opts else {
        return Ok(None);
    };
    match v {
        Value::Null => Ok(None),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            let mut ca_cert = None;
            let mut ca_pem = None;
            for (k, val) in &guard.entries {
                let key = k.display();
                match key.as_str() {
                    "ca_cert" => match val {
                        Value::Null => {}
                        Value::Str(s) => ca_cert = Some(s.to_string()),
                        other => {
                            return Err(format!(
                                "{}: opts['ca_cert'] must be a string path, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "ca_pem" => match val {
                        Value::Null => {}
                        Value::Str(s) => ca_pem = Some(s.to_string()),
                        other => {
                            return Err(format!(
                                "{}: opts['ca_pem'] must be a string, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    other => {
                        return Err(format!("{}: unknown TLS option '{}'", who, other));
                    }
                }
            }
            if ca_cert.is_none() && ca_pem.is_none() {
                Ok(None)
            } else {
                Ok(Some(TlsClientOpts { ca_cert, ca_pem }))
            }
        }
        other => Err(format!(
            "{} expects an opts map or null, found {}",
            who,
            type_name(other)
        )),
    }
}

#[cfg(feature = "tls")]
fn build_tls_connector(
    opts: Option<&TlsClientOpts>,
    who: &str,
) -> Result<native_tls::TlsConnector, String> {
    let Some(opts) = opts else {
        return native_tls::TlsConnector::new()
            .map_err(|e| format!("{}: TLS setup failed: {}", who, e));
    };
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(ref path) = opts.ca_cert {
        if crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem {
            return Err("sandboxed: filesystem access denied".to_string());
        }
        crate::stdlib::fs_policy::check_path(path)?;
        let bytes = crate::stdlib::read_file_bytes_capped(path, who)?;
        let pem_certs = native_tls::Certificate::stack_from_pem(&bytes)
            .map_err(|e| format!("{} '{}': invalid PEM certificate: {}", who, path, e))?;
        if !pem_certs.is_empty() {
            for cert in pem_certs {
                builder.add_root_certificate(cert);
            }
        } else {
            let cert = native_tls::Certificate::from_der(&bytes)
                .map_err(|e| format!("{} '{}': invalid certificate: {}", who, path, e))?;
            builder.add_root_certificate(cert);
        }
    }
    if let Some(ref pem) = opts.ca_pem {
        let pem_certs = native_tls::Certificate::stack_from_pem(pem.as_bytes())
            .map_err(|e| format!("{}: invalid ca_pem certificate: {}", who, e))?;
        if pem_certs.is_empty() {
            return Err(format!(
                "{}: ca_pem did not contain any PEM certificates",
                who
            ));
        }
        for cert in pem_certs {
            builder.add_root_certificate(cert);
        }
    }
    builder
        .build()
        .map_err(|e| format!("{}: TLS setup failed: {}", who, e))
}

/// `ws_connect(url, opts?)` -> `ok(handle)`. Performs the RFC 6455 client
/// handshake and verifies the server's accept key.
///
/// Optional `opts` map supports `"ca_cert"` (path to PEM/DER root cert) and
/// `"ca_pem"` (PEM string) while keeping OS root verification + hostname
/// verification active by default.
fn n_ws_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_connect";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let url = want_str(&args[0], WHO)?;
    let tls_opts = parse_tls_client_opts(args.get(1), WHO)?;
    let (secure, host, host_port, path) = parse_ws_url(&url)?;
    let key = ws_client_key()?;
    let conn = if secure {
        #[cfg(feature = "tls")]
        {
            let connector = build_tls_connector(tls_opts.as_ref(), WHO)
                .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
            let stream = TcpStream::connect(&host_port)
                .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
            let _ = stream.set_nodelay(true);
            let tls = connector
                .connect(&host, stream)
                .map_err(|e| format!("ws_connect '{}': TLS handshake failed: {}", url, e))?;
            Arc::new(Conn::new_tls(tls))
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = (host, host_port, tls_opts);
            return Err(
                "ws_connect: wss:// needs the `tls` feature (rebuild with --features tls)"
                    .to_string(),
            );
        }
    } else {
        let _ = tls_opts;
        let stream =
            TcpStream::connect(&host_port).map_err(|e| format!("ws_connect '{}': {}", url, e))?;
        let _ = stream.set_nodelay(true);
        Arc::new(Conn::new(stream))
    };
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        path, host_port, key
    );
    {
        let mut s = conn.stream.lock().unwrap();
        s.write_all(request.as_bytes())
            .and_then(|_| s.flush())
            .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
    }
    let head = read_head_conn(&conn)?;
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 101 ") {
        return Err(format!(
            "ws_connect: the server refused the upgrade ({})",
            status_line.trim()
        ));
    }
    let mut accept_ok = false;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                accept_ok = value.trim() == ws_accept_key(&key);
            }
        }
    }
    if !accept_ok {
        return Err("ws_connect: the server's Sec-WebSocket-Accept does not match".to_string());
    }
    conn.enable_duplex_writer();
    ok(Value::Int(register(Sock::Ws(conn))))
}

/// `ws_accept(conn_id)` -> `ok(handle)`. Server side of the handshake on an
/// accepted TCP connection.
fn n_ws_accept(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_accept";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let conn = match lookup(id) {
        Some(Sock::Stream(c)) => c,
        Some(Sock::Ws(_)) => return Err(format!("{}: handle {} is already a WebSocket", WHO, id)),
        Some(_) => return Err(format!("{}: handle {} is not a TCP connection", WHO, id)),
        None => return Err(format!("{}: handle {} is not open", WHO, id)),
    };
    let head = read_head_conn(&conn)?;
    let mut key: Option<String> = None;
    let mut upgrade = false;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let n = name.trim().to_ascii_lowercase();
            if n == "sec-websocket-key" {
                key = Some(value.trim().to_string());
            }
            if n == "upgrade" && value.trim().eq_ignore_ascii_case("websocket") {
                upgrade = true;
            }
        }
    }
    let key = key.ok_or_else(|| "ws_accept: the request has no Sec-WebSocket-Key".to_string())?;
    if !upgrade {
        return Err("ws_accept: the request has no Upgrade: websocket header".to_string());
    }
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws_accept_key(&key)
    );
    {
        let mut s = conn.stream.lock().unwrap();
        s.write_all(response.as_bytes())
            .and_then(|_| s.flush())
            .map_err(|e| io_msg(WHO, &e))?;
    }
    // From here on this connection is a server-side WebSocket: its frames
    // go out UNMASKED (RFC 6455 §5.1).
    conn.ws_server_side.store(true, Ordering::Relaxed);
    conn.enable_duplex_writer();
    ok(Value::Int(register(Sock::Ws(conn))))
}

/// One decoded frame: (fin, opcode, payload).
fn read_ws_frame(conn: &Conn) -> Result<(bool, u8, Vec<u8>), String> {
    let header = read_exact_conn(conn, 2)?;
    if header.len() < 2 {
        return Err("websocket: connection closed mid-frame".to_string());
    }
    let fin = header[0] & 0x80 != 0;
    let opcode = header[0] & 0x0f;
    let masked = header[1] & 0x80 != 0;
    let len7 = (header[1] & 0x7f) as u64;
    let len = match len7 {
        126 => {
            let ext = read_exact_conn(conn, 2)?;
            u64::from(u16::from_be_bytes([ext[0], ext[1]]))
        }
        127 => {
            let ext = read_exact_conn(conn, 8)?;
            u64::from_be_bytes(ext.try_into().unwrap())
        }
        n => n,
    };
    // WebSocket frames keep the fixed compile-time ceiling: `net.max_body` is
    // documented as the HTTP *request* body limit, and a WS peer should not
    // grow it by editing the server's INI.
    if len > DEFAULT_BODY_BYTES as u64 {
        return Err("websocket: frame exceeds the 8 MiB limit".to_string());
    }
    let mask = if masked {
        let m = read_exact_conn(conn, 4)?;
        [m[0], m[1], m[2], m[3]]
    } else {
        [0u8; 4]
    };
    let mut payload = read_exact_conn(conn, len as usize)?;
    if payload.len() < len as usize {
        return Err("websocket: connection closed mid-payload".to_string());
    }
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((fin, opcode, payload))
}

/// Build a client frame: masked, FIN set.
/// Build one WebSocket frame. `masked` MUST be true only for client→server
/// frames (RFC 6455 §5.1: the server never masks; a compliant client closes
/// the connection when it sees a masked server frame).
fn build_ws_frame(opcode: u8, payload: &[u8], masked: bool) -> Result<Vec<u8>, String> {
    let mut out = vec![0x80 | opcode];
    let len = payload.len();
    if len < 126 {
        out.push(if masked { 0x80 | len as u8 } else { len as u8 });
    } else if len <= u16::MAX as usize {
        out.push(if masked { 0x80 | 126 } else { 126 });
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(if masked { 0x80 | 127 } else { 127 });
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if !masked {
        out.extend_from_slice(payload);
        return Ok(out);
    }
    let mut mask = [0u8; 4];
    crate::stdlib::entropy::fill_random(&mut mask)?;
    out.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    Ok(out)
}

/// `ws_send(handle, text)` -> `ok(bytes_written)`. Sends one text frame.
fn n_ws_send(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_send";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let text = want_str(&args[1], WHO)?;
    let conn = ws_conn(id, WHO)?;
    let frame = build_ws_frame(1, text.as_bytes(), ws_masks_frames(&conn))?;
    let mut s = write_half(&conn);
    match s.write_all(&frame).and_then(|_| s.flush()) {
        Ok(()) => ok(Value::Int(frame.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `ws_send_bytes(handle, data)` -> `ok(bytes_written)`. Sends one BINARY
/// frame (opcode 0x2). `data` is a bytes value or a string (sent as its
/// UTF-8 bytes). Mirrors ws_send for non-text payloads (images, protobuf,
/// msgpack, ...).
fn n_ws_send_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_send_bytes";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let data = match &args[1] {
        Value::Bytes(b) => b.lock().unwrap().clone(),
        Value::Str(s) => s.as_bytes().to_vec(),
        other => {
            return Err(format!(
                "{} expects bytes or a string, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let conn = ws_conn(id, WHO)?;
    let frame = build_ws_frame(2, &data, ws_masks_frames(&conn))?;
    let mut s = write_half(&conn);
    match s.write_all(&frame).and_then(|_| s.flush()) {
        Ok(()) => ok(Value::Int(frame.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `ws_recv(handle)` -> `ok(text)` / `ok(null)` at close / `err(msg)`.
/// Pings are answered automatically; fragments are reassembled.
fn n_ws_recv(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_recv";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let conn = ws_conn(id, WHO)?;
    let mut message: Option<Vec<u8>> = None;
    let mut opcode = 1u8;
    loop {
        let (fin, op, payload) = match read_ws_frame(&conn) {
            Ok(f) => f,
            Err(e) => return err(e),
        };
        match op {
            1 | 2 => {
                message = Some(payload);
                opcode = op;
            }
            0 => {
                // continuation of a fragmented message
                match message.as_mut() {
                    Some(m) => m.extend_from_slice(&payload),
                    None => return err("websocket: continuation without a start frame".to_string()),
                }
            }
            9 => {
                // ping: answer with a pong and keep reading
                let pong = build_ws_frame(10, &payload, ws_masks_frames(&conn))?;
                let mut s = write_half(&conn);
                let _ = s.write_all(&pong).and_then(|_| s.flush());
                continue;
            }
            10 => continue,
            8 => {
                // close: acknowledge and report end-of-stream
                let ack = build_ws_frame(8, &[], ws_masks_frames(&conn))?;
                let mut s = write_half(&conn);
                let _ = s.write_all(&ack).and_then(|_| s.flush());
                return ok(Value::Null);
            }
            other => return err(format!("websocket: unknown opcode {}", other)),
        }
        if fin {
            let data = message.take().unwrap_or_default();
            if opcode == 1 {
                return ok(str_val(String::from_utf8_lossy(&data).into_owned()));
            }
            return ok(Value::Bytes(new_ref(data)));
        }
    }
}

/// `ws_close(handle)` -> `ok(null)`. Sends a close frame and closes the
/// socket.
fn n_ws_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_close";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let conn = ws_conn(id, WHO)?;
    {
        // Write the close frame and shut down through the write half: this
        // must not block behind a task parked in ws_recv on the same
        // connection (shutdown on the cloned fd hits the same socket).
        let frame = build_ws_frame(8, &[], ws_masks_frames(&conn))?;
        let mut s = write_half(&conn);
        let _ = s.write_all(&frame);
        let _ = s.flush();
        let _ = s.shutdown(Shutdown::Both);
    }
    let removed = table().lock().unwrap().remove(&id);
    let _ = removed;
    ok(Value::Null)
}

// ------------------------------------------------- kernel readiness (FFI)
//
// `tcp_poll` used to be a 2 ms probe loop: it flipped each socket to
// non-blocking and read ahead to see whether data was waiting. That works,
// but it wakes up on a timer and moves bytes just to look. The platform
// readiness call below is a real wakeup: the OS signals the socket that
// became ready, and nothing is read until the caller asks for it.
//
// Declared by hand (no `libc`/`windows-sys` dependency): `std` already links
// ws2_32 on Windows and libc on Unix, so the symbols resolve at link time.

#[cfg(windows)]
mod sys {
    #[repr(C)]
    pub struct PollFd {
        pub fd: usize,
        pub events: i16,
        pub revents: i16,
    }
    // WinSock2.h WSAPoll constants (distinct from POSIX poll.h).
    pub const POLLIN: i16 = 0x0100; // POLLRDNORM
    pub const POLLOUT: i16 = 0x0010; // POLLWRNORM
    pub const POLLERR_HUP: i16 = 0x0003; // POLLERR | POLLHUP
    extern "system" {
        pub fn WSAPoll(fd_array: *mut PollFd, fds: u32, timeout: i32) -> i32;
    }
}

#[cfg(unix)]
mod sys {
    #[repr(C)]
    pub struct PollFd {
        pub fd: i32,
        pub events: i16,
        pub revents: i16,
    }
    pub const POLLIN: i16 = 0x0001;
    pub const POLLOUT: i16 = 0x0004;
    pub const POLLERR_HUP: i16 = 0x0018; // POLLERR | POLLHUP
    #[cfg(target_os = "macos")]
    pub type Nfds = u32;
    #[cfg(not(target_os = "macos"))]
    pub type Nfds = u64;
    extern "C" {
        pub fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
    }
}

#[cfg(windows)]
fn sock_raw_fd(sock: &Sock) -> usize {
    use std::os::windows::io::AsRawSocket;
    match sock {
        Sock::Stream(c) | Sock::Ws(c) => c.stream.lock().unwrap().raw_socket(),
        Sock::Listener(state) => state.listener.as_raw_socket() as usize,
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Sock::TlsListener(_, l) => l.as_raw_socket() as usize,
        Sock::Udp(u) => u.as_raw_socket() as usize,
    }
}

#[cfg(unix)]
fn sock_raw_fd(sock: &Sock) -> i32 {
    use std::os::unix::io::AsRawFd;
    match sock {
        Sock::Stream(c) | Sock::Ws(c) => c.stream.lock().unwrap().raw_fd(),
        Sock::Listener(state) => state.listener.as_raw_fd(),
        #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
        Sock::TlsListener(_, l) => l.as_raw_fd(),
        Sock::UdsListener(l, _) => l.as_raw_fd(),
        Sock::Udp(u) => u.as_raw_fd(),
    }
}

/// Ask the OS which of these sockets are readable/writable.
/// `None` when the platform call is unavailable or fails (the caller then
/// falls back to the probe loop), `Some` with one (id, readable, writable)
/// per socket otherwise.
///
/// TLS caveat: `sock_raw_fd` returns the underlying TCP descriptor
/// (`TlsStream::get_ref()`), so `poll(2)` / `WSAPoll` only observes encrypted
/// socket readiness (`POLLIN` != decrypted application bytes ready, and bytes
/// already buffered inside `TlsStream` are invisible to kernel readiness).
#[cfg(any(unix, windows))]
#[cfg(not(target_arch = "wasm32"))]
fn kernel_poll(
    socks: &[(i64, Sock)],
    timeout_ms: i32,
    check_writable: bool,
) -> Option<Vec<(i64, bool, bool)>> {
    if socks.is_empty() {
        return Some(Vec::new());
    }
    let events = if check_writable {
        sys::POLLIN | sys::POLLOUT
    } else {
        sys::POLLIN
    };
    let mut fds: Vec<sys::PollFd> = socks
        .iter()
        .map(|(_, s)| sys::PollFd {
            fd: sock_raw_fd(s),
            events,
            revents: 0,
        })
        .collect();
    let rc = {
        let _blocked = crate::sched::enter_blocked();
        #[cfg(windows)]
        {
            // SAFETY: WSAPoll receives a valid mutable pointer and exact element count for the local/slice WSAPOLLFD array.
            unsafe { sys::WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) }
        }
        #[cfg(unix)]
        {
            // SAFETY: poll receives a valid mutable pointer and exact element count for the fds pollfd slice.
            unsafe { sys::poll(fds.as_mut_ptr(), fds.len() as sys::Nfds, timeout_ms) }
        }
    };
    if rc < 0 {
        return None; // e.g. EINTR or an unsupported socket: fall back
    }
    let mut out = Vec::with_capacity(socks.len());
    for (i, (id, _)) in socks.iter().enumerate() {
        let rev = fds[i].revents;
        // POLLERR/POLLHUP mean the socket is done:
        // report it readable so the caller's read sees EOF.
        let readable = rev & sys::POLLIN != 0 || rev & sys::POLLERR_HUP != 0;
        let writable = if check_writable {
            rev & sys::POLLOUT != 0
        } else {
            // POLLOUT was not requested, so report writability optimistically:
            // the handle resolved above, so the socket is open for writing.
            true
        };
        out.push((*id, readable, writable));
    }
    Some(out)
}

/// Targets without `poll(2)`/`WSAPoll` (wasm32) have no readiness syscall:
/// returning `None` sends `tcp_poll` down the portable probe loop, which is
/// what the wasm build has always used.
#[cfg(not(any(unix, windows)))]
#[cfg(not(target_arch = "wasm32"))]
fn kernel_poll(
    _socks: &[(i64, Sock)],
    _timeout_ms: i32,
    _check_writable: bool,
) -> Option<Vec<(i64, bool, bool)>> {
    None
}

// ------------------------------------------------------------------- UDP

/// `udp_bind("127.0.0.1:0")` -> `ok(handle)`. Port 0 picks an ephemeral port;
/// discover it with `udp_local_addr`. UdpSocket::bind does not block.
fn n_udp_bind(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("udp_bind", &args, 1)?;
    let addr = want_str(&args[0], "udp_bind")?;
    match UdpSocket::bind(&addr) {
        Ok(s) => ok(Value::Int(register(Sock::Udp(Arc::new(s))))),
        Err(e) => err(format!("udp_bind '{}': {}", addr, e)),
    }
}

/// `udp_local_addr(handle)` -> `ok("127.0.0.1:54321")`.
fn n_udp_local_addr(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("udp_local_addr", &args, 1)?;
    let id = want_int(&args[0], "udp_local_addr")?;
    let sock = get_udp(id, "udp_local_addr")?;
    match sock.local_addr() {
        Ok(a) => ok(str_val(a.to_string())),
        Err(e) => err(io_msg("udp_local_addr", &e)),
    }
}

/// `udp_send_to(handle, "127.0.0.1:9000", text)` -> `ok(bytes_written)`.
/// The datagram carries the UTF-8 bytes of `text`.
fn n_udp_send_to(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("udp_send_to", &args, 3)?;
    let id = want_int(&args[0], "udp_send_to")?;
    let addr = want_str(&args[1], "udp_send_to")?;
    let text = want_str(&args[2], "udp_send_to")?;
    let sock = get_udp(id, "udp_send_to")?;
    match sock.send_to(text.as_bytes(), &addr) {
        Ok(n) => ok(Value::Int(n as i64)),
        Err(e) => err(format!("udp_send_to '{}': {}", addr, e)),
    }
}

/// `udp_recv_from(handle, max_bytes)` ->
/// `ok([text, "sender-ip:port"])`. Invalid UTF-8 is replaced with U+FFFD
/// (like `tcp_read`); blocks until a datagram arrives.
fn n_udp_recv_from(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("udp_recv_from", &args, 2)?;
    let id = want_int(&args[0], "udp_recv_from")?;
    let max = want_int(&args[1], "udp_recv_from")?;
    if max <= 0 || max > MAX_READ_BYTES {
        return Err(format!(
            "udp_recv_from: max_bytes must be between 1 and {}",
            MAX_READ_BYTES
        ));
    }
    let sock = get_udp(id, "udp_recv_from")?;
    let mut buf = vec![0u8; max as usize];
    match sock.recv_from(&mut buf) {
        Ok((n, sender)) => {
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            ok(collections::construct(
                "list",
                vec![str_val(text), str_val(sender.to_string())],
            )?)
        }
        Err(e) => err(io_msg("udp_recv_from", &e)),
    }
}

/// `udp_close(handle)` -> `true` if the handle was open.
fn n_udp_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("udp_close", &args, 1)?;
    let id = want_int(&args[0], "udp_close")?;
    let removed = table().lock().unwrap().remove(&id);
    Ok(Value::Bool(removed.is_some()))
}

// ------------------------------------------------------------ HTTP framing

/// A parsed message head plus any body bytes already read past it.
struct Head {
    start_line: String,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Read up to and including the blank line that ends an HTTP head.
/// Generic over the transport: a plain `TcpStream` or a TLS stream (the
/// `tls` feature), which share the `Read` surface the framing needs.
fn read_head<S: Read>(stream: S, who: &str) -> Result<Head, String> {
    read_head_from(stream, Vec::new(), who)
}

fn read_head_from<S: Read>(mut stream: S, mut buf: Vec<u8>, who: &str) -> Result<Head, String> {
    if buf.is_empty() {
        buf.reserve(4096);
    }
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(format!(
                "{}: header section larger than {} bytes",
                who, MAX_HEAD_BYTES
            ));
        }
        // Never read past the cap: a peer that streams headers forever would
        // otherwise overshoot by a whole chunk on every iteration (A-16).
        let room = (MAX_HEAD_BYTES + 1 - buf.len()).min(chunk.len());
        let n = stream
            .read(&mut chunk[..room])
            .map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Err(if buf.is_empty() {
                format!("{}: connection closed before any data", who)
            } else {
                format!("{}: connection closed mid-header", who)
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head_text = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head_text.split("\r\n");
    let start_line = lines.next().unwrap_or("").to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("{}: malformed header line '{}'", who, line));
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        // Repeated headers fold into one comma-separated value (RFC 9110).
        if let Some(slot) = headers.iter_mut().find(|(k, _)| *k == name) {
            slot.1.push_str(", ");
            slot.1.push_str(&value);
        } else {
            headers.push((name, value));
        }
    }
    Ok(Head {
        start_line,
        headers,
        leftover: buf[end + 4..].to_vec(),
    })
}

fn read_exact_body<S: Read>(
    mut stream: S,
    mut body: Vec<u8>,
    len: usize,
    who: &str,
) -> Result<Vec<u8>, String> {
    let cap = max_body_bytes();
    if len > cap {
        return Err(format!(
            "{}: body of {} bytes exceeds the {} byte limit",
            who, len, cap
        ));
    }
    let mut chunk = [0u8; 8192];
    while body.len() < len {
        let n = stream.read(&mut chunk).map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Err(format!(
                "{}: connection closed mid-body ({} of {} bytes)",
                who,
                body.len(),
                len
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Ok(body)
}

fn read_to_eof<S: Read>(mut stream: S, mut body: Vec<u8>, who: &str) -> Result<Vec<u8>, String> {
    let cap = max_body_bytes();
    let mut chunk = [0u8; 8192];
    loop {
        if body.len() > cap {
            return Err(format!("{}: body exceeds the {} byte limit", who, cap));
        }
        let n = stream.read(&mut chunk).map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..n]);
    }
}

/// Decode a `Transfer-Encoding: chunked` body.
fn read_chunked<S: Read>(stream: S, leftover: Vec<u8>, who: &str) -> Result<Vec<u8>, String> {
    read_chunked_ext(stream, leftover, who).map(|(b, _)| b)
}

/// Decode a `Transfer-Encoding: chunked` body and report whether extra
/// pipelined bytes were already buffered after the terminating chunk.
fn read_chunked_ext<S: Read>(
    stream: S,
    leftover: Vec<u8>,
    who: &str,
) -> Result<(Vec<u8>, bool), String> {
    let cap = max_body_bytes();
    let mut reader = ChunkReader {
        stream,
        buf: leftover,
        pos: 0,
        who,
    };
    let mut body = Vec::new();
    loop {
        let size_line = reader.line()?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{}: bad chunk size '{}'", who, size_hex));
        }
        let size = match usize::from_str_radix(size_hex, 16) {
            Ok(n) => n,
            Err(_) => return Err(format!("{}: body exceeds the {} byte limit", who, cap)),
        };
        if size == 0 {
            // Skip optional trailers up to the final blank line.
            while !reader.line()?.is_empty() {}
            let trailing = reader.pos < reader.buf.len();
            return Ok((body, trailing));
        }
        // checked_add: a hostile chunk size near usize::MAX would otherwise
        // wrap the sum past the cap and stream unbounded memory.
        match body.len().checked_add(size) {
            Some(total) if total <= cap => {}
            _ => {
                return Err(format!("{}: body exceeds the {} byte limit", who, cap));
            }
        }
        body.extend_from_slice(&reader.take(size)?);
        if !reader.line()?.is_empty() {
            return Err(format!("{}: bad chunk framing after data", who));
        }
    }
}

struct ChunkReader<'a, S: Read> {
    stream: S,
    buf: Vec<u8>,
    pos: usize,
    who: &'a str,
}

impl<S: Read> ChunkReader<'_, S> {
    fn fill(&mut self) -> Result<(), String> {
        let mut chunk = [0u8; 8192];
        let n = self
            .stream
            .read(&mut chunk)
            .map_err(|e| io_msg(self.who, &e))?;
        if n == 0 {
            return Err(format!("{}: connection closed mid-chunk", self.who));
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    /// Drop the consumed prefix once it dominates the buffer.
    ///
    /// A-16: `pos` advanced but `buf` was never compacted, so a long chunked
    /// body kept every byte it had ever read (roughly doubling peak memory for
    /// an 8 MB body, and making every `take` copy from a steadily growing
    /// vector).
    fn compact(&mut self) {
        if self.pos >= 8192 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn line(&mut self) -> Result<String, String> {
        loop {
            if let Some(i) = find_subslice(&self.buf[self.pos..], b"\r\n") {
                let s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + i]).into_owned();
                self.pos += i + 2;
                self.compact();
                return Ok(s);
            }
            if self.buf.len() - self.pos > MAX_HEAD_BYTES {
                return Err(format!("{}: chunk header too long", self.who));
            }
            self.fill()?;
        }
    }

    fn take(&mut self, n: usize) -> Result<Vec<u8>, String> {
        while self.buf.len() - self.pos < n {
            self.fill()?;
        }
        let out = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        self.compact();
        Ok(out)
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn find_crlf2(buf: &[u8], start_at: usize) -> Option<usize> {
    let mut pos = start_at;
    while pos + 4 <= buf.len() {
        let search_end = buf.len() - 3;
        let rel = super::swar::find_byte(&buf[pos..search_end], b'\r')?;
        let i = pos + rel;
        if buf[i + 1] == b'\n' && buf[i + 2] == b'\r' && buf[i + 3] == b'\n' {
            return Some(i);
        }
        pos = i + 1;
    }
    None
}

#[inline]
fn find_crlf(buf: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while pos + 2 <= buf.len() {
        let rel = super::swar::find_byte(&buf[pos..buf.len() - 1], b'\r')?;
        let i = pos + rel;
        if buf[i + 1] == b'\n' {
            return Some(i);
        }
        pos = i + 1;
    }
    None
}

#[inline]
fn contains_ascii_ignore_case(hay: &str, needle_lower: &str) -> bool {
    let nb = needle_lower.as_bytes();
    if hay.len() < nb.len() {
        return false;
    }
    hay.as_bytes()
        .windows(nb.len())
        .any(|w| w.eq_ignore_ascii_case(nb))
}

#[inline]
fn push_usize_decimal(mut n: usize, out: &mut Vec<u8>) {
    if n < 10 {
        out.push(b'0' + n as u8);
        return;
    }
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    while n >= 100 {
        let rem = n % 100;
        n /= 100;
        pos -= 2;
        buf[pos] = b'0' + (rem / 10) as u8;
        buf[pos + 1] = b'0' + (rem % 10) as u8;
    }
    if n >= 10 {
        pos -= 2;
        buf[pos] = b'0' + (n / 10) as u8;
        buf[pos + 1] = b'0' + (n % 10) as u8;
    } else {
        pos -= 1;
        buf[pos] = b'0' + n as u8;
    }
    out.extend_from_slice(&buf[pos..]);
}

/// Percent-decode; `plus_is_space` applies form-encoding rules (`+` = space).
fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' if plus_is_space => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn percent_decode_thin(s: &str, plus_is_space: bool) -> ThinArcStr {
    if s.is_empty() {
        return ThinArcStr::empty();
    }
    let b = s.as_bytes();
    if super::swar::find_byte(b, b'%').is_none()
        && (!plus_is_space || super::swar::find_byte(b, b'+').is_none())
    {
        return ThinArcStr::from(s);
    }
    ThinArcStr::from(percent_decode(s, plus_is_space))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Parse `a=1&b=two` into a Spid3r map (later duplicates win).
fn parse_query(q: &str) -> Result<Value, String> {
    if q.is_empty() {
        return Ok(Value::Map(new_ref(collections::MapData::from_entries(
            Vec::new(),
        ))));
    }
    let mut pairs = Vec::new();
    for part in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((percent_decode(k, true), str_val(percent_decode(v, true))));
    }
    make_map(pairs)
}

fn headers_value(headers: &[(String, String)]) -> Result<Value, String> {
    make_map(
        headers
            .iter()
            .map(|(k, v)| (k.clone(), str_val(v.clone())))
            .collect(),
    )
}

fn header_lower_interned(name: &str) -> collections::KeyStr {
    let bytes = name.as_bytes();
    if bytes.len() <= 64 && name.is_ascii() {
        let mut stack = [0u8; 64];
        for (i, &b) in bytes.iter().enumerate() {
            stack[i] = b.to_ascii_lowercase();
        }
        // SAFETY: `name.is_ascii()` guarantees every byte and its ASCII
        // lowercase equivalent are valid UTF-8.
        let s = std::str::from_utf8(&stack[..bytes.len()]).unwrap();
        collections::intern_key(s)
    } else {
        collections::intern_key(&name.to_ascii_lowercase())
    }
}

/// `http_read_request(conn)` -> `ok(request)` where request is a map:
/// `method`, `path` (decoded), `query` (map), `raw_query`, `version`,
/// `headers` (map, lower-case names), `body`, `remote`.
fn n_http_read_request(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "http_read_request";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let conn = get_stream(id, WHO)?;
    // Drain any bytes read ahead by probe_readable BEFORE locking stream
    // (matches n_tcp_read / n_tcp_read_exact / read_head_conn lock ordering).
    let ahead = {
        let mut p = conn.pending.lock().unwrap();
        if p.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut *p)
        }
    };
    let mut stream = conn.stream.lock().unwrap();
    let mut buf_guard = BufGuard::take(&conn.read_buf);
    if !ahead.is_empty() {
        buf_guard.buf.extend_from_slice(&ahead);
    }
    match read_request_with_buf(
        &mut stream,
        &mut buf_guard.buf,
        Some(&conn.peer_addr_cached),
    ) {
        Ok(v) => ok(v),
        Err(e) => err(e),
    }
}

#[cfg(test)]
fn read_request(stream: &mut ConnStream, ahead: Vec<u8>) -> Result<Value, String> {
    let mut buf = ahead;
    read_request_with_buf(stream, &mut buf, None)
}

fn read_request_with_buf(
    stream: &mut ConnStream,
    buf: &mut Vec<u8>,
    peer_cached: Option<&OnceLock<ThinArcStr>>,
) -> Result<Value, String> {
    const WHO: &str = "http_read_request";
    // A-16: bound the header phase unless the program set its own timeout.
    ensure_io_timeout(&*stream)?;
    if buf.capacity() < CONN_BUF_INIT_CAP {
        buf.reserve(CONN_BUF_INIT_CAP - buf.capacity());
    }
    let mut scan_from = 0usize;
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(pos) = find_crlf2(buf, scan_from) {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(format!(
                "{}: header section larger than {} bytes",
                WHO, MAX_HEAD_BYTES
            ));
        }
        scan_from = buf.len().saturating_sub(3);
        let room = (MAX_HEAD_BYTES + 1 - buf.len()).min(chunk.len());
        let n = {
            let _blocked = crate::sched::enter_blocked();
            stream.read(&mut chunk[..room])
        }
        .map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) && buf.is_empty()
            {
                format!("{}: timed out before any data", WHO)
            } else {
                io_msg(WHO, &e)
            }
        })?;
        if n == 0 {
            return Err(if buf.is_empty() {
                format!("{}: connection closed before any data", WHO)
            } else {
                format!("{}: connection closed mid-header", WHO)
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_bytes = &buf[..end];
    let (start_bytes, hdr_bytes) = match find_crlf(head_bytes) {
        Some(line_end) => (&head_bytes[..line_end], &head_bytes[line_end + 2..]),
        None => (head_bytes, &head_bytes[head_bytes.len()..]),
    };

    let start_cow = String::from_utf8_lossy(start_bytes);
    let mut sit = start_cow.split_whitespace();
    let (method_raw, target_raw, ver_raw) = match (sit.next(), sit.next(), sit.next(), sit.next()) {
        (Some(m), Some(t), Some(v), None) if v.starts_with("HTTP/") => (m, t, v),
        _ => return Err(format!("{}: malformed request line '{}'", WHO, start_cow)),
    };
    let method_val = cached_http_method(method_raw);
    let version_val = cached_http_version(ver_raw);
    let (raw_path, raw_query) = target_raw.split_once('?').unwrap_or((target_raw, ""));
    let path_val = percent_decode_thin(raw_path, false);
    let query_val = parse_query(raw_query)?;
    let raw_query_val = if raw_query.is_empty() {
        ThinArcStr::empty()
    } else {
        ThinArcStr::from(raw_query)
    };

    let mut hdr_entries: Vec<(MapKey, Value)> = Vec::with_capacity(12);
    let mut cursor = 0usize;
    let mut is_chunked = false;
    let mut content_len_seen = false;
    let mut content_len_parsed: Option<usize> = None;
    let mut content_len_bad: Option<String> = None;

    while cursor <= hdr_bytes.len() {
        let next_end = find_crlf(&hdr_bytes[cursor..])
            .map(|r| cursor + r)
            .unwrap_or(hdr_bytes.len());
        let line_bytes = &hdr_bytes[cursor..next_end];
        let at_end = next_end == hdr_bytes.len();
        cursor = next_end + 2;
        if !(hdr_bytes.is_empty() && at_end) {
            let line_cow = String::from_utf8_lossy(line_bytes);
            let Some((raw_name, raw_value)) = line_cow.split_once(':') else {
                return Err(format!("{}: malformed header line '{}'", WHO, line_cow));
            };
            let trimmed_name = raw_name.trim();
            let val_trimmed = raw_value.trim();
            let key_str = header_lower_interned(trimmed_name);
            let kname = key_str.as_str();
            if kname == "transfer-encoding" && contains_ascii_ignore_case(val_trimmed, "chunked") {
                is_chunked = true;
            }
            if let Some((_, existing)) = hdr_entries
                .iter_mut()
                .find(|(k, _)| matches!(k, MapKey::Str(ek) if ek.as_str() == kname))
            {
                if let Value::Str(prev) = existing {
                    let combined = format!("{}, {}", prev.as_str(), val_trimmed);
                    if kname == "content-length" {
                        content_len_seen = true;
                        content_len_parsed = None;
                        content_len_bad = Some(combined.clone());
                    }
                    *existing = Value::Str(ThinArcStr::from(combined));
                }
            } else {
                if kname == "content-length" {
                    content_len_seen = true;
                    match val_trimmed.parse::<usize>() {
                        Ok(n) => content_len_parsed = Some(n),
                        Err(_) => content_len_bad = Some(val_trimmed.to_string()),
                    }
                }
                hdr_entries.push((
                    MapKey::Str(key_str),
                    Value::Str(ThinArcStr::from(val_trimmed)),
                ));
            }
        }
        if at_end {
            break;
        }
    }

    let leftover = &buf[end + 4..];
    let (body_str, body_bytes_vec, pipelined) = if is_chunked {
        if content_len_seen {
            return Err(format!(
                "{}: conflicting transfer-encoding and content-length",
                WHO
            ));
        }
        let (b, pip) = read_chunked_ext(&mut *stream, leftover.to_vec(), WHO)?;
        let bs = if b.is_empty() {
            ThinArcStr::empty()
        } else {
            ThinArcStr::from(String::from_utf8_lossy(&b).as_ref())
        };
        (bs, b, pip)
    } else {
        let len = if let Some(n) = content_len_parsed {
            n
        } else if let Some(bad) = content_len_bad {
            return Err(format!("{}: bad content-length '{}'", WHO, bad));
        } else {
            0
        };
        if len == 0 {
            (ThinArcStr::empty(), Vec::new(), !leftover.is_empty())
        } else {
            let cap = max_body_bytes();
            if len > cap {
                return Err(format!(
                    "{}: body of {} bytes exceeds the {} byte limit",
                    WHO, len, cap
                ));
            }
            let has_trailing = leftover.len() > len;
            let mut body = Vec::with_capacity(len);
            let copy_now = leftover.len().min(len);
            body.extend_from_slice(&leftover[..copy_now]);
            while body.len() < len {
                let n = stream.read(&mut chunk).map_err(|e| io_msg(WHO, &e))?;
                if n == 0 {
                    return Err(format!(
                        "{}: connection closed mid-body ({} of {} bytes)",
                        WHO,
                        body.len(),
                        len
                    ));
                }
                let need = len - body.len();
                body.extend_from_slice(&chunk[..n.min(need)]);
            }
            let bs = ThinArcStr::from(String::from_utf8_lossy(&body).as_ref());
            (bs, body, has_trailing)
        }
    };

    let remote_val = match peer_cached {
        Some(cell) => cell
            .get_or_init(|| ThinArcStr::from(stream.peer_addr_str().unwrap_or_default()))
            .clone(),
        None => ThinArcStr::from(stream.peer_addr_str().unwrap_or_default()),
    };

    let headers_map = Value::Map(new_ref(collections::MapData::from_entries(hdr_entries)));
    let entries = vec![
        (
            MapKey::Str(collections::intern_key("method")),
            Value::Str(method_val),
        ),
        (
            MapKey::Str(collections::intern_key("path")),
            Value::Str(path_val),
        ),
        (MapKey::Str(collections::intern_key("query")), query_val),
        (
            MapKey::Str(collections::intern_key("raw_query")),
            Value::Str(raw_query_val),
        ),
        (
            MapKey::Str(collections::intern_key("version")),
            Value::Str(version_val),
        ),
        (MapKey::Str(collections::intern_key("headers")), headers_map),
        (
            MapKey::Str(collections::intern_key("body")),
            Value::Str(body_str),
        ),
        // The same bytes without a UTF-8 round trip. A multipart upload of a
        // PNG is not text: `body` would replace every invalid sequence with
        // U+FFFD, so file uploads must read this field.
        (
            MapKey::Str(collections::intern_key("body_bytes")),
            Value::Bytes(new_ref(body_bytes_vec)),
        ),
        (
            MapKey::Str(collections::intern_key("remote")),
            Value::Str(remote_val),
        ),
        (
            MapKey::Str(collections::intern_key("pipelined")),
            Value::Bool(pipelined),
        ),
    ];
    Ok(Value::Map(new_ref(collections::MapData::from_entries(
        entries,
    ))))
}

fn reason_phrase(status: i64) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// `http_write_response(conn, status, headers, body)` -> `ok(bytes)`.
/// Always sends `content-length` and `connection: close`; a missing
/// `content-type` defaults to `text/plain; charset=utf-8`.
fn n_http_write_response(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "http_write_response";
    if !(4..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 4 or 5 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    // The fifth argument keeps the connection open. Without it the response
    // always closes, which is the safe default for a server that does not
    // implement keep-alive (and what every earlier caller relies on).
    let keep_alive = matches!(args.get(4), Some(Value::Bool(true)));
    let id = want_int(&args[0], WHO)?;
    let status = want_int(&args[1], WHO)?;
    if !(100..=999).contains(&status) {
        return Err(format!("{}: status {} is out of range", WHO, status));
    }
    let stream = get_stream(id, WHO)?;

    let mut buf_guard = BufGuard::take(&stream.write_buf);
    let out = &mut buf_guard.buf;
    if status == 200 {
        out.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
    } else {
        let _ = std::io::Write::write_fmt(
            out,
            format_args!("HTTP/1.1 {} {}\r\n", status, reason_phrase(status)),
        );
    }

    let mut has_type = false;
    let mut has_chunked_te = false;
    match &args[2] {
        Value::Null => {}
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            for (k, val) in &guard.entries {
                let name_owned;
                let name = match k {
                    MapKey::Str(ks) => ks.as_str(),
                    other => {
                        name_owned = other.display();
                        name_owned.as_str()
                    }
                };
                let val_owned;
                let val_s = match val {
                    Value::Str(s) => s.as_str(),
                    other => {
                        val_owned = display_value(other);
                        val_owned.as_str()
                    }
                };
                if name.contains(['\r', '\n']) || val_s.contains(['\r', '\n']) {
                    return Err(format!("{}: header '{}' contains a line break", WHO, name));
                }
                if name.trim().is_empty() {
                    return Err(format!("{}: empty header name", WHO));
                }
                if name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("connection")
                {
                    continue;
                }
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if contains_ascii_ignore_case(val_s, "chunked") {
                        has_chunked_te = true;
                    }
                    continue;
                }
                has_type |= name.eq_ignore_ascii_case("content-type");
                if name.eq_ignore_ascii_case("date") && val_s == "auto" {
                    with_cached_http_date(|d| {
                        out.extend_from_slice(name.as_bytes());
                        out.extend_from_slice(b": ");
                        out.extend_from_slice(d);
                        out.extend_from_slice(b"\r\n");
                    });
                    continue;
                }
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(val_s.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        other => {
            let headers = header_pairs(other, WHO)?;
            for (name, value) in &headers {
                if name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("connection")
                {
                    continue;
                }
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if contains_ascii_ignore_case(value, "chunked") {
                        has_chunked_te = true;
                    }
                    continue;
                }
                has_type |= name.eq_ignore_ascii_case("content-type");
                if name.eq_ignore_ascii_case("date") && value == "auto" {
                    with_cached_http_date(|d| {
                        out.extend_from_slice(name.as_bytes());
                        out.extend_from_slice(b": ");
                        out.extend_from_slice(d);
                        out.extend_from_slice(b"\r\n");
                    });
                    continue;
                }
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(value.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
    }

    if !has_type {
        out.extend_from_slice(b"content-type: text/plain; charset=utf-8\r\n");
    }

    let is_chunked_head = matches!(&args[3], Value::Null) && has_chunked_te;
    let mut rendered_body: Option<String> = None;
    if is_chunked_head {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
    } else {
        match &args[3] {
            Value::Str(s) => {
                out.extend_from_slice(b"content-length: ");
                push_usize_decimal(s.len(), out);
                out.extend_from_slice(b"\r\n");
            }
            Value::Null => {
                out.extend_from_slice(b"content-length: 0\r\n");
            }
            Value::Bytes(b) => {
                let len = b.lock().unwrap().len();
                out.extend_from_slice(b"content-length: ");
                push_usize_decimal(len, out);
                out.extend_from_slice(b"\r\n");
            }
            other => {
                let rendered = display_value(other);
                out.extend_from_slice(b"content-length: ");
                push_usize_decimal(rendered.len(), out);
                out.extend_from_slice(b"\r\n");
                rendered_body = Some(rendered);
            }
        }
    }
    out.extend_from_slice(if keep_alive {
        b"connection: keep-alive\r\nserver: spid3r\r\n\r\n"
    } else {
        b"connection: close\r\nserver: spid3r\r\n\r\n"
    });
    if !is_chunked_head {
        if let Some(rendered) = &rendered_body {
            out.extend_from_slice(rendered.as_bytes());
        } else {
            match &args[3] {
                Value::Str(s) => out.extend_from_slice(s.as_bytes()),
                Value::Null => {}
                Value::Bytes(b) => {
                    let guard = b.lock().unwrap();
                    out.extend_from_slice(&guard);
                }
                _ => {}
            }
        }
    }
    let mut s = stream.stream.lock().unwrap();
    let res = match &mut *s {
        ConnStream::Plain(p) => p.write_all(out),
        #[allow(unreachable_patterns)]
        _ => s.write_all(out).and_then(|_| s.flush()),
    };
    match res {
        Ok(()) => ok(Value::Int(out.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `http_write_response_chunk(conn, bytes, final: bool)` -> `ok(bytes_written)`.
///
/// Emits HTTP/1.1 chunked transfer framing (`<hex-len>\r\n<payload>\r\n`, and
/// `0\r\n\r\n` when `final` is `true`). Pair with `http_write_response(conn,
/// status, map("transfer-encoding", "chunked"), null, keep_alive)` or the
/// `http_stream` / `stream_response` helpers in `stdlib/http.matrix` and
/// `stdlib/web.matrix`.
fn n_http_write_response_chunk(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "http_write_response_chunk";
    arity(WHO, &args, 3)?;
    let id = want_int(&args[0], WHO)?;
    let is_final = match &args[2] {
        Value::Bool(b) => *b,
        other => {
            return Err(format!(
                "{} expects a boolean final flag, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let payload: Vec<u8> = match &args[1] {
        Value::Bytes(b) => b.lock().unwrap().clone(),
        Value::Str(s) => s.as_bytes().to_vec(),
        Value::Null => Vec::new(),
        other => {
            return Err(format!(
                "{} expects bytes, string, or null payload, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let stream = get_stream(id, WHO)?;
    let mut out = Vec::with_capacity(payload.len() + 24);
    if !payload.is_empty() {
        out.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(b"\r\n");
    }
    if is_final {
        out.extend_from_slice(b"0\r\n\r\n");
    }
    if out.is_empty() {
        return ok(Value::Int(0));
    }
    let mut s = stream.stream.lock().unwrap();
    match s.write_all(&out).and_then(|_| s.flush()) {
        Ok(()) => ok(Value::Int(out.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `http_fetch(method, url, headers?, body?, opts?)` -> `ok(response)` where
/// the response map has `status` (int), `headers` (map with lowercase keys),
/// `body` (string), and `body_bytes` (bytes).
///
/// Follows HTTP 301/302/303/307/308 redirects by default (up to 10 hops).
/// Optional `opts` map supports `"follow_redirects"` (bool, default `true`),
/// `"max_redirects"` (int, 0..=20, default 10), `"ca_cert"` (path to PEM/DER
/// root cert), and `"ca_pem"` (PEM string).
fn n_http_fetch(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "http_fetch";
    if !(2..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 2 to 5 arguments (method, url, headers?, body?, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    let raw_method = want_str(&args[0], WHO)?;
    if raw_method.starts_with("http://") || raw_method.starts_with("https://") {
        return Err(format!(
            "{}: first argument is the HTTP method (e.g. \"GET\"), second is the URL — got '{}'",
            WHO, raw_method
        ));
    }
    let method = raw_method.to_ascii_uppercase();
    let url = want_str(&args[1], WHO)?;
    let headers = match args.get(2) {
        Some(v) => header_pairs(v, WHO)?,
        None => Vec::new(),
    };
    let body: Vec<u8> = match args.get(3) {
        Some(Value::Null) | None => Vec::new(),
        Some(Value::Bytes(b)) => b.lock().unwrap().clone(),
        Some(v) => want_str(v, WHO)?.into_bytes(),
    };
    let (tls_opts, max_redirects) = parse_http_fetch_opts(args.get(4), WHO)?;
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(format!("{}: invalid method '{}'", WHO, method));
    }
    match fetch_with_redirects(
        &method,
        &url,
        &headers,
        &body,
        tls_opts.as_ref(),
        max_redirects,
    ) {
        Ok(v) => ok(v),
        Err(e) => err(e),
    }
}

const DEFAULT_MAX_REDIRECTS: usize = 10;

fn parse_http_fetch_opts(
    opts: Option<&Value>,
    who: &str,
) -> Result<(Option<TlsClientOpts>, usize), String> {
    let Some(v) = opts else {
        return Ok((None, DEFAULT_MAX_REDIRECTS));
    };
    match v {
        Value::Null => Ok((None, DEFAULT_MAX_REDIRECTS)),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            let mut ca_cert = None;
            let mut ca_pem = None;
            let mut follow_redirects: Option<bool> = None;
            let mut max_redirects: Option<usize> = None;
            for (k, val) in &guard.entries {
                let key = k.display();
                match key.as_str() {
                    "ca_cert" => match val {
                        Value::Null => {}
                        Value::Str(s) => ca_cert = Some(s.to_string()),
                        other => {
                            return Err(format!(
                                "{}: opts['ca_cert'] must be a string path, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "ca_pem" => match val {
                        Value::Null => {}
                        Value::Str(s) => ca_pem = Some(s.to_string()),
                        other => {
                            return Err(format!(
                                "{}: opts['ca_pem'] must be a string, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "follow_redirects" => match val {
                        Value::Bool(b) => follow_redirects = Some(*b),
                        other => {
                            return Err(format!(
                                "{}: opts['follow_redirects'] must be a bool, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "max_redirects" => match val {
                        Value::Int(n) if (0..=20).contains(n) => max_redirects = Some(*n as usize),
                        Value::Int(n) => {
                            return Err(format!(
                                "{}: opts['max_redirects'] must be between 0 and 20, got {}",
                                who, n
                            ))
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['max_redirects'] must be an int, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    other => {
                        return Err(format!("{}: unknown option '{}'", who, other));
                    }
                }
            }
            let tls = if ca_cert.is_none() && ca_pem.is_none() {
                None
            } else {
                Some(TlsClientOpts { ca_cert, ca_pem })
            };
            let hops = match (follow_redirects, max_redirects) {
                (Some(false), _) => 0,
                (_, Some(n)) => n,
                _ => DEFAULT_MAX_REDIRECTS,
            };
            Ok((tls, hops))
        }
        other => Err(format!(
            "{} expects an opts map or null, found {}",
            who,
            type_name(other)
        )),
    }
}

/// Resolve an HTTP `Location` header relative to `base_url`.
fn resolve_redirect_url(base_url: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Ok(loc.to_string());
    }
    let (scheme, rest) = if let Some(r) = base_url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = base_url.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(format!("http_fetch: invalid base URL '{}'", base_url));
    };
    if let Some(after) = loc.strip_prefix("//") {
        return Ok(format!("{}://{}", scheme, after));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if loc.starts_with('/') {
        return Ok(format!("{}://{}{}", scheme, authority, loc));
    }
    let path_no_q = path.split('?').next().unwrap_or("/");
    let dir = match path_no_q.rfind('/') {
        Some(i) => &path_no_q[..=i],
        None => "/",
    };
    Ok(format!("{}://{}{}{}", scheme, authority, dir, loc))
}

fn url_origin(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", url.strip_prefix("http://")?)
    };
    let authority = match rest.find('/') {
        Some(i) => &rest[..i],
        None => rest,
    };
    Some((scheme, authority))
}

/// Raw HTTP response `(status, headers, body_bytes)`.
pub type HttpBytesResponse = (u16, Vec<(String, String)>, Vec<u8>);

/// Low-level HTTP/HTTPS client returning raw status, headers, and exact response bytes
/// (without lossy UTF-8 conversion). Follows up to `DEFAULT_MAX_REDIRECTS` redirects.
pub fn fetch_bytes(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<HttpBytesResponse, String> {
    fetch_bytes_redirects(method, url, headers, body, None, DEFAULT_MAX_REDIRECTS)
}

pub(crate) fn fetch_bytes_redirects(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
    max_redirects: usize,
) -> Result<HttpBytesResponse, String> {
    const WHO: &str = "http_fetch";
    let mut cur_method = method.to_string();
    let mut cur_url = url.to_string();
    let mut cur_headers = headers.to_vec();
    let mut cur_body = body.to_vec();
    for hop in 0..=max_redirects {
        let (status, resp_headers, body_bytes) =
            fetch_bytes_once(&cur_method, &cur_url, &cur_headers, &cur_body, tls_opts)?;
        let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
        if !is_redirect || max_redirects == 0 {
            return Ok((status, resp_headers, body_bytes));
        }
        let loc = resp_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.as_str());
        let Some(location) = loc else {
            return Ok((status, resp_headers, body_bytes));
        };
        if hop == max_redirects {
            return Err(format!(
                "{}: too many redirects (exceeded max_redirects={})",
                WHO, max_redirects
            ));
        }
        let next_url = resolve_redirect_url(&cur_url, location)?;
        // Strip sensitive credentials when crossing origins.
        if url_origin(&cur_url) != url_origin(&next_url) {
            cur_headers.retain(|(k, _)| {
                !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
            });
        }
        // RFC 9110 redirect method rewriting: 303 always becomes GET; 301/302
        // rewrite non-GET/HEAD to GET; 307/308 preserve method and body.
        if status == 303
            || (matches!(status, 301 | 302) && cur_method != "GET" && cur_method != "HEAD")
        {
            cur_method = "GET".to_string();
            cur_body.clear();
        }
        cur_url = next_url;
    }
    Err(format!(
        "{}: too many redirects (exceeded max_redirects={})",
        WHO, max_redirects
    ))
}

pub(crate) fn fetch_bytes_once(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
) -> Result<HttpBytesResponse, String> {
    const WHO: &str = "http_fetch";
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "{}: URL must start with http:// or https:// ('{}')",
            WHO, url
        ));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("{}: URL has no host ('{}')", WHO, url));
    }
    // CR/LF and other control characters in the authority or path would let a
    // crafted URL inject or overwrite request headers (request smuggling).
    let has_ctl = |s: &str| s.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}');
    if has_ctl(authority) || has_ctl(path) {
        return Err(format!(
            "{}: URL contains control characters ('{}')",
            WHO, url
        ));
    }
    let default_port = if secure { 443 } else { 80 };
    let addr = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_string()
    } else {
        format!("{}:{}", authority, default_port)
    };

    // The TLS handshake needs the bare host name (SNI), not host:port.
    #[allow(unused_variables)]
    let host = match authority.rsplit_once(':') {
        Some((h, _)) if !h.contains(']') => h,
        _ => authority,
    };

    // Both transports are boxed behind one Read+Write surface so the request
    // framing below is written once. I/O timeouts are set on the underlying
    // TcpStream and survive the TLS handshake.
    type Conn = Box<dyn ReadWrite>;

    let mut stream: Conn = if secure {
        #[cfg(feature = "tls")]
        {
            let connector = build_tls_connector(tls_opts, WHO)?;
            let tcp =
                connect_with_timeout(&addr).map_err(|e| format!("{} '{}': {}", WHO, url, e))?;
            let _ = tcp.set_read_timeout(Some(FETCH_IO_TIMEOUT));
            let _ = tcp.set_write_timeout(Some(FETCH_IO_TIMEOUT));
            let tls = connector
                .connect(host, tcp)
                .map_err(|e| format!("{}: TLS handshake with '{}' failed: {}", WHO, host, e))?;
            Box::new(tls)
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = (host, tls_opts);
            return Err(format!(
                "{}: https:// needs the `tls` feature (rebuild the toolchain with \
                 --features tls); the zero-dependency core ships without a TLS stack",
                WHO
            ));
        }
    } else {
        let _ = tls_opts;
        let tcp = connect_with_timeout(&addr).map_err(|e| format!("{} '{}': {}", WHO, url, e))?;
        let _ = tcp.set_read_timeout(Some(FETCH_IO_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(FETCH_IO_TIMEOUT));
        Box::new(tcp)
    };

    let has_ua = headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("user-agent"));
    let has_accept = headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("accept"));
    let mut req = format!(
        "{} {} HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n",
        method, path, authority
    );
    if !has_ua {
        req.push_str("user-agent: spid3r\r\n");
    }
    if !has_accept {
        req.push_str("accept: */*\r\n");
    }
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "connection" | "content-length" | "transfer-encoding"
        ) {
            continue;
        }
        req.push_str(&format!("{}: {}\r\n", name, value));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| io_msg(WHO, &e))?;
    if !body.is_empty() {
        stream.write_all(body).map_err(|e| io_msg(WHO, &e))?;
    }

    let head = read_head(&mut *stream, WHO)?;
    let mut parts = head.start_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let status: i64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|_| version.starts_with("HTTP/"))
        .ok_or_else(|| format!("{}: malformed status line '{}'", WHO, head.start_line))?;

    let no_body =
        method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
    let leftover = head.leftover.clone();
    let body_bytes = if no_body {
        Vec::new()
    } else if head
        .header("transfer-encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(&mut *stream, leftover, WHO)?
    } else if let Some(len) = head.header("content-length") {
        let len = len
            .parse::<usize>()
            .map_err(|_| format!("{}: bad content-length '{}'", WHO, len))?;
        read_exact_body(&mut *stream, leftover, len, WHO)?
    } else {
        read_to_eof(&mut *stream, leftover, WHO)?
    };

    Ok((status as u16, head.headers, body_bytes))
}

pub(crate) fn fetch_with_redirects(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
    max_redirects: usize,
) -> Result<Value, String> {
    let (status, resp_headers, body_bytes) =
        fetch_bytes_redirects(method, url, headers, body, tls_opts, max_redirects)?;
    make_map(vec![
        ("status".to_string(), Value::Int(status as i64)),
        ("headers".to_string(), headers_value(&resp_headers)?),
        (
            "body".to_string(),
            str_val(String::from_utf8_lossy(&body_bytes).into_owned()),
        ),
        ("body_bytes".to_string(), Value::Bytes(new_ref(body_bytes))),
    ])
}

#[allow(dead_code)]
pub(crate) fn fetch(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
) -> Result<Value, String> {
    fetch_with_redirects(method, url, headers, body, tls_opts, DEFAULT_MAX_REDIRECTS)
}

/// One connection surface for HTTP framing: a plain TCP stream or (with the
/// `tls` feature) a TLS stream over one.
trait ReadWrite: Read + Write {}
impl<T: Read + Write + ?Sized> ReadWrite for T {}

/// `url_decode("a%20b+c")` -> `"a b c"` (form rules: `+` is a space).
fn n_url_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("url_decode", &args, 1)?;
    Ok(str_val(percent_decode(
        &want_str(&args[0], "url_decode")?,
        true,
    )))
}

/// `url_encode("a b&c")` -> `"a%20b%26c"` (RFC 3986 unreserved kept).
fn n_url_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("url_encode", &args, 1)?;
    Ok(str_val(percent_encode(&want_str(&args[0], "url_encode")?)))
}

fn read_exact_from<R: std::io::Read>(r: &mut R, n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)
        .map_err(|_| "websocket: connection closed mid-frame".to_string())?;
    Ok(buf)
}

fn read_ws_frame_from<R: std::io::Read>(r: &mut R) -> Result<(bool, u8, Vec<u8>), String> {
    let header = read_exact_from(r, 2)?;
    let fin = header[0] & 0x80 != 0;
    let opcode = header[0] & 0x0f;
    let masked = header[1] & 0x80 != 0;
    let len7 = (header[1] & 0x7f) as u64;
    let len = match len7 {
        126 => {
            let ext = read_exact_from(r, 2)?;
            u64::from(u16::from_be_bytes([ext[0], ext[1]]))
        }
        127 => {
            let ext = read_exact_from(r, 8)?;
            u64::from_be_bytes(ext.try_into().unwrap())
        }
        n => n,
    };
    if len > DEFAULT_BODY_BYTES as u64 {
        return Err("websocket: frame exceeds the 8 MiB limit".to_string());
    }
    let mask = if masked {
        let m = read_exact_from(r, 4)?;
        [m[0], m[1], m[2], m[3]]
    } else {
        [0u8; 4]
    };
    let mut payload = read_exact_from(r, len as usize)?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((fin, opcode, payload))
}

/// Fuzzing entry point for chunked HTTP body decoding, URL percent decoding, & WebSocket frame decoding (R12.2).
pub fn fuzz_parse_http_and_chunked(data: &[u8]) {
    let cur = std::io::Cursor::new(data);
    let _ = read_chunked(cur, Vec::new(), "fuzz_chunked");
    let mut ws_cur = std::io::Cursor::new(data);
    let _ = read_ws_frame_from(&mut ws_cur);
    let s = String::from_utf8_lossy(data);
    let _ = percent_decode(&s, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b", false), "a b");
        assert_eq!(percent_decode("a+b", false), "a+b");
        assert_eq!(percent_decode("a+b", true), "a b");
        assert_eq!(percent_decode("100%", true), "100%");
        assert_eq!(percent_decode("%zz%4", true), "%zz%4");
        assert_eq!(percent_decode("caf%C3%A9", true), "café");
    }

    #[test]
    fn percent_encoding_round_trips() {
        let s = "a b&c=d/é~";
        assert_eq!(percent_decode(&percent_encode(s), false), s);
        assert_eq!(percent_encode("a b"), "a%20b");
    }

    /// A hostile chunked response with a chunk size near usize::MAX must be
    /// rejected by the cap, not wrap `body.len() + size` past it (the cap
    /// check previously used unchecked addition).
    #[test]
    fn chunked_body_overflow_size_is_rejected() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // One huge chunk size, then close.
            let _ = s.write_all(b"ffffffffffffffff\r\n");
        });
        let stream = std::net::TcpStream::connect(addr).unwrap();
        let err = read_chunked(&stream, Vec::new(), "test").unwrap_err();
        server.join().unwrap();
        assert!(
            err.contains("body exceeds"),
            "expected the body cap to reject the hostile size, got: {}",
            err
        );
    }

    #[test]
    fn chunked_request_adversarial_framing_is_rejected() {
        use std::io::Write as _;

        fn run_req_frame(raw: &'static [u8]) -> Result<Value, String> {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let client = std::thread::spawn(move || {
                let mut s = std::net::TcpStream::connect(addr).unwrap();
                let _ = s.write_all(raw);
            });
            let (stream, _) = listener.accept().unwrap();
            let mut cs = ConnStream::Plain(stream);
            let res = read_request(&mut cs, Vec::new());
            client.join().unwrap();
            res
        }

        // 1. Oversized chunk size (> 64 MiB ceiling / usize overflow).
        let err_oversized = run_req_frame(
            b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n",
        )
        .unwrap_err();
        assert!(
            err_oversized.contains("body exceeds"),
            "expected body exceeds error, got: {}",
            err_oversized
        );

        // 2. Negative chunk size (and leading '+' sign).
        let err_neg = run_req_frame(
            b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n-5\r\nhello\r\n0\r\n\r\n",
        )
        .unwrap_err();
        assert!(
            err_neg.contains("bad chunk size"),
            "expected bad chunk size for negative size, got: {}",
            err_neg
        );
        let err_plus = run_req_frame(
            b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n",
        )
        .unwrap_err();
        assert!(
            err_plus.contains("bad chunk size"),
            "expected bad chunk size for leading plus, got: {}",
            err_plus
        );

        // 3. Hex-with-junk (no ';' extension separator).
        let err_junk = run_req_frame(
            b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5xyz\r\nhello\r\n0\r\n\r\n",
        )
        .unwrap_err();
        assert!(
            err_junk.contains("bad chunk size"),
            "expected bad chunk size for hex-with-junk, got: {}",
            err_junk
        );

        // 4. Truncated trailer (EOF before terminating blank CRLF after 0\r\n).
        let err_trailer = run_req_frame(
            b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Trailer: val",
        )
        .unwrap_err();
        assert!(
            err_trailer.contains("connection closed mid-chunk"),
            "expected mid-chunk EOF error on truncated trailer, got: {}",
            err_trailer
        );
    }

    #[test]
    fn cached_http_date_formats_rfc7231() {
        with_cached_http_date(|bytes| {
            let s = std::str::from_utf8(bytes).expect("utf-8 RFC 7231 date");
            assert_eq!(s.len(), 29, "unexpected HTTP date length: {}", s);
            assert!(s.ends_with(" GMT"), "unexpected HTTP date suffix: {}", s);
        });
    }

    #[test]
    fn parse_ws_url_rejects_control_characters() {
        let err = parse_ws_url("ws://127.0.0.1:8080/chat\r\nX-Injected: 1")
            .expect_err("CRLF in ws URL must be rejected");
        assert!(err.contains("control characters"), "unexpected: {}", err);
        assert!(parse_ws_url("wss://example.com:443/ws").is_ok());
    }
}
