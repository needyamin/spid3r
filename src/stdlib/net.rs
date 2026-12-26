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
use crate::value::{
    display_value, new_acyclic_ref, new_ref, type_name, MapKey, NativeCtx, ThinArcStr, Value,
};

/// Largest accepted request/response head (request line + headers).
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Largest accepted message body unless `net.max_body` raises it (up to the
/// schema ceiling); see [`max_body_bytes`].
const DEFAULT_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Absolute body ceiling: the schema max of `net.max_body`.
const MAX_BODY_CEILING: usize = 67_108_864;
/// Default ceiling for `http_fetch` bodies streamed to `opts['out_file']`.
/// Streaming downloads may exceed the in-memory `net.max_body` limit, but must
/// still be bounded so a hostile server cannot fill the host disk (NET-01).
/// Override per call with `opts['max_download_bytes']`.
const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;
/// Absolute ceiling for the per-call `max_download_bytes` option.
const MAX_DOWNLOAD_BYTES_CEILING: u64 = 64 * 1024 * 1024 * 1024;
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

thread_local! {
    static TL_DATE: std::cell::Cell<(u64, [u8; 29])> =
        const { std::cell::Cell::new((u64::MAX, *b"Thu, 01 Jan 1970 00:00:00 GMT")) };
    /// When `true`, reactor workers refresh `TL_DATE` once per `epoll_wait` /
    /// `poll` tick (<= 25 ms granularity) instead of calling `clock_gettime` on
    /// every single pipelined HTTP response.
    static TL_DATE_REACTOR_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn format_http_date_into(secs: u64, buf: &mut [u8; 29]) {
    const DAYS: [&[u8; 3]; 7] = [b"Sun", b"Mon", b"Tue", b"Wed", b"Thu", b"Fri", b"Sat"];
    const MONTHS: [&[u8; 3]; 12] = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ];
    let (y, mo, d, h, mi, s, wd) = super::datetime::datetime_parts(secs as i64);
    let wd_name = DAYS.get(wd as usize).copied().unwrap_or(b"Thu");
    let mo_name = MONTHS
        .get(mo.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(b"Jan");
    let y = y.clamp(0, 9999) as u32;
    let d = d.clamp(0, 99) as u8;
    let h = h.clamp(0, 99) as u8;
    let mi = mi.clamp(0, 99) as u8;
    let s = s.clamp(0, 99) as u8;
    buf[0..3].copy_from_slice(wd_name);
    buf[3] = b',';
    buf[4] = b' ';
    buf[5] = b'0' + (d / 10);
    buf[6] = b'0' + (d % 10);
    buf[7] = b' ';
    buf[8..11].copy_from_slice(mo_name);
    buf[11] = b' ';
    buf[12] = b'0' + ((y / 1000) % 10) as u8;
    buf[13] = b'0' + ((y / 100) % 10) as u8;
    buf[14] = b'0' + ((y / 10) % 10) as u8;
    buf[15] = b'0' + (y % 10) as u8;
    buf[16] = b' ';
    buf[17] = b'0' + (h / 10);
    buf[18] = b'0' + (h % 10);
    buf[19] = b':';
    buf[20] = b'0' + (mi / 10);
    buf[21] = b'0' + (mi % 10);
    buf[22] = b':';
    buf[23] = b'0' + (s / 10);
    buf[24] = b'0' + (s % 10);
    buf[25..29].copy_from_slice(b" GMT");
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn refresh_tl_http_date_now() {
    let secs = super::datetime::unix_time().max(0) as u64;
    TL_DATE.with(|cell| {
        let (cached_sec, mut buf) = cell.get();
        if cached_sec != secs {
            format_http_date_into(secs, &mut buf);
            cell.set((secs, buf));
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
struct ReactorDateGuard;

#[cfg(not(target_arch = "wasm32"))]
impl ReactorDateGuard {
    fn enter() -> Self {
        refresh_tl_http_date_now();
        TL_DATE_REACTOR_MODE.with(|c| c.set(true));
        Self
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ReactorDateGuard {
    fn drop(&mut self) {
        TL_DATE_REACTOR_MODE.with(|c| c.set(false));
    }
}

/// Cached HTTP `Date` header value, refreshed at most once per Unix second.
/// Uses a thread-local 29-byte buffer (`NET-03`) to avoid cross-core mutex
/// contention across reactor workers.
#[inline]
fn with_cached_http_date<R>(f: impl FnOnce(&[u8]) -> R) -> R {
    TL_DATE.with(|cell| {
        if TL_DATE_REACTOR_MODE.with(|m| m.get()) {
            let (_sec, buf) = cell.get();
            return f(&buf);
        }
        let secs = super::datetime::unix_time().max(0) as u64;
        let (cached_sec, mut buf) = cell.get();
        if cached_sec != secs {
            format_http_date_into(secs, &mut buf);
            cell.set((secs, buf));
        }
        f(&buf)
    })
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
    // Thread-local copies prevent cross-core L3 cache-line bouncing on the
    // `Arc` refcount of `"HTTP/1.1"` (8 bytes > 7B SSO) across reactor workers.
    thread_local! {
        static TL_VERSIONS: [ThinArcStr; 2] = [
            ThinArcStr::from("HTTP/1.1"),
            ThinArcStr::from("HTTP/1.0"),
        ];
    }
    match raw {
        "HTTP/1.1" => TL_VERSIONS.with(|tbl| tbl[0].clone()),
        "HTTP/1.0" => TL_VERSIONS.with(|tbl| tbl[1].clone()),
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
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    reuse_port: bool,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    closed: AtomicBool,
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
        ("tcp_listen_opts", n_tcp_listen_opts),
        ("tcp_accept", n_tcp_accept),
        ("tcp_accept_timeout", n_tcp_accept_timeout),
        ("tls_listen", n_tls_listen),
        ("tls_accept", n_tls_accept),
        ("tls_accept_upgrade", n_tls_accept_upgrade),
        ("tls_connect", n_tls_connect),
        ("tls_upgrade", n_tls_upgrade),
        ("tls_peer_cert", n_tls_peer_cert),
        ("uds_listen", n_uds_listen),
        ("uds_connect", n_uds_connect),
        ("tcp_connect", n_tcp_connect),
        ("tcp_read", n_tcp_read),
        ("tcp_read_bytes", n_tcp_read_bytes),
        ("tcp_read_into", n_tcp_read_into),
        ("tcp_write", n_tcp_write),
        ("tcp_write_from", n_tcp_write_from),
        ("tcp_close", n_tcp_close),
        ("tcp_shutdown", n_tcp_shutdown),
        ("tcp_set_nodelay", n_tcp_set_nodelay),
        ("tcp_local_addr", n_tcp_local_addr),
        ("tcp_peer_addr", n_tcp_peer_addr),
        ("tcp_set_timeout", n_tcp_set_timeout),
        ("tcp_poll", n_tcp_poll),
        ("tcp_read_exact", n_tcp_read_exact),
        ("tcp_write_bytes", n_tcp_write_bytes),
        ("tcp_recv_to_file", n_tcp_recv_to_file),
        ("tcp_send_file", n_tcp_send_file),
        ("yamring_open", n_yamring_open),
        ("yamring_submit_poll", n_yamring_submit_poll),
        ("yamring_submit_send_iobuf", n_yamring_submit_send_iobuf),
        ("yamring_submit_recv_iobuf", n_yamring_submit_recv_iobuf),
        ("yamring_submit_pread_iobuf", n_yamring_submit_pread_iobuf),
        ("yamring_submit_pwrite_iobuf", n_yamring_submit_pwrite_iobuf),
        ("yamring_submit_fsync", n_yamring_submit_fsync),
        ("yamring_enter", n_yamring_enter),
        ("yamring_drain_cqe", n_yamring_drain_cqe),
        ("yamring_close", n_yamring_close),
        ("dns_lookup", n_dns_lookup),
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
        ("udp_set_timeout", n_udp_set_timeout),
        ("udp_local_addr", n_udp_local_addr),
        ("udp_send_to", n_udp_send_to),
        ("udp_recv_from", n_udp_recv_from),
        ("udp_recv_bytes", n_udp_recv_bytes),
        ("udp_close", n_udp_close),
        ("http_read_request", n_http_read_request),
        ("http_write_response", n_http_write_response),
        ("http_write_response_chunk", n_http_write_response_chunk),
        ("http_respond_json", n_http_respond_json),
        ("__http_serve_reactor", n_http_serve_reactor),
        ("__http_text", n_http_text_fast),
        ("__http_json", n_http_json_fast),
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
    Plain(Arc<TcpStream>),
    #[cfg(feature = "tls")]
    Tls(Box<native_tls::TlsStream<TcpStream>>),
    #[cfg(feature = "tls")]
    TlsHandshaking(Option<Box<native_tls::MidHandshakeTlsStream<TcpStream>>>),
    #[cfg(unix)]
    Uds(Arc<std::os::unix::net::UnixStream>),
}

impl ConnStream {
    fn read_timeout(&self) -> std::io::Result<Option<Duration>> {
        match self {
            ConnStream::Plain(s) => s.read_timeout(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().read_timeout(),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().read_timeout(),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.read_timeout(),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_read_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_read_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().set_read_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_write_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_write_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().set_write_timeout(dur),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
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
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().set_nonblocking(nonblocking),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.set_nonblocking(nonblocking),
        }
    }

    fn set_nodelay(&self, on: bool) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.set_nodelay(on),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().set_nodelay(on),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().set_nodelay(on),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(_) => Ok(()),
        }
    }

    fn shutdown(&mut self, how: Shutdown) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => s.shutdown(how),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => {
                if matches!(how, Shutdown::Read) {
                    return s.get_ref().shutdown(Shutdown::Read);
                }
                // Bidirectional TLS close_notify (RFC 5246 §7.2.1): flush, send
                // our close_notify, and drain up to peer's close_notify/EOF
                // (bounded to 500ms) so strict FTPS peers (vsftpd PROT P) read
                // all buffered TLS records cleanly without 426 errors.
                let _ = s.flush();
                let _ = s.shutdown();
                let _ = s
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_millis(500)));
                let mut drain = [0u8; 64];
                while let Ok(n) = s.read(&mut drain) {
                    if n == 0 {
                        break;
                    }
                }
                let _ = s.get_ref().shutdown(how);
                Ok(())
            }
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().shutdown(how),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Ok(()),
            #[cfg(unix)]
            ConnStream::Uds(s) => s.shutdown(how),
        }
    }

    fn local_addr_str(&self) -> std::io::Result<String> {
        match self {
            ConnStream::Plain(s) => s.local_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().local_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().local_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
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
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().peer_addr().map(|a| a.to_string()),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "TLS handshake failed or closed",
            )),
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
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().as_raw_socket() as usize,
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => usize::MAX,
        }
    }

    #[cfg(unix)]
    fn raw_fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        match self {
            ConnStream::Plain(s) => s.as_raw_fd(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.get_ref().as_raw_fd(),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(m)) => m.get_ref().as_raw_fd(),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => -1,
            ConnStream::Uds(s) => s.as_raw_fd(),
        }
    }
}

impl Read for ConnStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ConnStream::Plain(s) => (&**s).read(buf),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.read(buf),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "TLS handshake in progress",
            )),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => (&**s).read(buf),
        }
    }
}

impl Write for ConnStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ConnStream::Plain(s) => (&**s).write(buf),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.write(buf),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "TLS handshake in progress",
            )),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => (&**s).write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ConnStream::Plain(s) => (&**s).flush(),
            #[cfg(feature = "tls")]
            ConnStream::Tls(s) => s.flush(),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(Some(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "TLS handshake in progress",
            )),
            #[cfg(feature = "tls")]
            ConnStream::TlsHandshaking(None) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "TLS handshake failed or closed",
            )),
            #[cfg(unix)]
            ConnStream::Uds(s) => (&**s).flush(),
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
    /// Shared plain TCP/UDS handles enabling full-duplex reads and writes
    /// (serialized on `write_lock` only) with zero extra OS file descriptors.
    plain: Option<Arc<TcpStream>>,
    #[cfg(unix)]
    uds: Option<Arc<std::os::unix::net::UnixStream>>,
    write_lock: Mutex<()>,
    writer: OnceLock<Mutex<ConnStream>>,
    pending: Mutex<Vec<u8>>,
    read_buf: Mutex<Vec<u8>>,
    write_buf: Mutex<Vec<u8>>,
    peer_addr_cached: OnceLock<ThinArcStr>,
    /// Cached read/write timeout in ms (`-1` = unset, `0` = disabled, `>0` = ms)
    /// so `ensure_io_timeout` and `tcp_set_timeout` avoid redundant `getsockopt` /
    /// `setsockopt` syscalls on every Keep-Alive request (`NET-01`).
    timeout_ms: AtomicI64,
    /// WebSocket role, set once at upgrade time: `true` for connections
    /// upgraded by `ws_accept` (server side), `false` for `ws_connect`
    /// (client side). RFC 6455 §5.1: clients MUST mask outgoing frames,
    /// servers MUST NOT — and a compliant client closes the connection if
    /// it sees a masked server frame.
    ws_server_side: AtomicBool,
    /// NET-08: set once `http_write_response_chunk(..., final=true)` has
    /// emitted the terminating `0\r\n\r\n` chunk on this connection. Further
    /// chunk writes are rejected until `http_write_response` /
    /// `http_respond_json` starts a fresh response.
    chunked_terminated: AtomicBool,
}

impl Conn {
    fn new(stream: TcpStream) -> Conn {
        let shared = Arc::new(stream);
        Conn {
            stream: Mutex::new(ConnStream::Plain(Arc::clone(&shared))),
            plain: Some(shared),
            #[cfg(unix)]
            uds: None,
            write_lock: Mutex::new(()),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            timeout_ms: AtomicI64::new(-1),
            ws_server_side: AtomicBool::new(false),
            chunked_terminated: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "tls")]
    fn new_tls(stream: native_tls::TlsStream<TcpStream>) -> Conn {
        Conn {
            stream: Mutex::new(ConnStream::Tls(Box::new(stream))),
            plain: None,
            #[cfg(unix)]
            uds: None,
            write_lock: Mutex::new(()),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            timeout_ms: AtomicI64::new(-1),
            ws_server_side: AtomicBool::new(false),
            chunked_terminated: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "tls")]
    fn new_tls_handshaking(mid: native_tls::MidHandshakeTlsStream<TcpStream>) -> Conn {
        Conn {
            stream: Mutex::new(ConnStream::TlsHandshaking(Some(Box::new(mid)))),
            plain: None,
            #[cfg(unix)]
            uds: None,
            write_lock: Mutex::new(()),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            timeout_ms: AtomicI64::new(-1),
            ws_server_side: AtomicBool::new(false),
            chunked_terminated: AtomicBool::new(false),
        }
    }

    #[cfg(unix)]
    fn new_uds(stream: std::os::unix::net::UnixStream) -> Conn {
        let shared = Arc::new(stream);
        Conn {
            stream: Mutex::new(ConnStream::Uds(Arc::clone(&shared))),
            plain: None,
            uds: Some(shared),
            write_lock: Mutex::new(()),
            writer: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            read_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            write_buf: Mutex::new(Vec::with_capacity(CONN_BUF_INIT_CAP)),
            peer_addr_cached: OnceLock::new(),
            timeout_ms: AtomicI64::new(-1),
            ws_server_side: AtomicBool::new(false),
            chunked_terminated: AtomicBool::new(false),
        }
    }

    /// Full-duplex write for plain TCP / UDS connections (zero extra OS FDs):
    /// holds `write_lock` instead of `stream` so a task blocked inside
    /// `tcp_read_into` / `tcp_read` never stalls concurrent writes.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn write_all_duplex(&self, src: &[u8]) -> std::io::Result<()> {
        if let Some(ref tcp) = self.plain {
            let _wg = self.write_lock.lock().unwrap();
            let _blocked = crate::sched::enter_blocked();
            let mut w: &TcpStream = tcp.as_ref();
            return w.write_all(src).and_then(|_| w.flush());
        }
        #[cfg(unix)]
        if let Some(ref u) = self.uds {
            let _wg = self.write_lock.lock().unwrap();
            let _blocked = crate::sched::enter_blocked();
            let mut w: &std::os::unix::net::UnixStream = u.as_ref();
            return w.write_all(src).and_then(|_| w.flush());
        }
        let mut stream = self.stream.lock().unwrap();
        let _blocked = crate::sched::enter_blocked();
        stream.write_all(src).and_then(|_| stream.flush())
    }

    /// Shutdown without waiting on a blocked reader for plain TCP / UDS handles.
    fn shutdown_duplex(&self, how: Shutdown) -> std::io::Result<()> {
        if let Some(ref tcp) = self.plain {
            return tcp.shutdown(how);
        }
        #[cfg(unix)]
        if let Some(ref u) = self.uds {
            return u.shutdown(how);
        }
        self.stream.lock().unwrap().shutdown(how)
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
                ConnStream::Plain(s) => s.try_clone().ok().map(|c| ConnStream::Plain(Arc::new(c))),
                #[cfg(unix)]
                ConnStream::Uds(s) => s.try_clone().ok().map(|c| ConnStream::Uds(Arc::new(c))),
                #[cfg(feature = "tls")]
                ConnStream::Tls(_) | ConnStream::TlsHandshaking(_) => None,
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

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn has_pending_read(id: i64) -> bool {
    matches!(
        lookup(id),
        Some(Sock::Stream(c) | Sock::Ws(c)) if !c.pending.lock().unwrap().is_empty()
    )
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
            let mut out = Vec::with_capacity(m.len());
            for (k, val) in m.iter_entries() {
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
                let name = m.get_str("name").map(display_value).unwrap_or_default();
                let value = m.get_str("value").map(display_value).unwrap_or_default();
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
fn ensure_io_timeout_cached(
    stream: &ConnStream,
    timeout_ms: Option<&AtomicI64>,
) -> Result<(), String> {
    if let Some(cached) = timeout_ms {
        if cached.load(Ordering::Relaxed) >= 0 {
            return Ok(());
        }
    }
    match stream.read_timeout() {
        Ok(Some(d)) => {
            if let Some(cached) = timeout_ms {
                cached.store(
                    d.as_millis().min(i64::MAX as u128) as i64,
                    Ordering::Relaxed,
                );
            }
            Ok(())
        }
        Ok(None) => match default_io_timeout() {
            Some(t) => {
                stream
                    .set_read_timeout(Some(t))
                    .and_then(|_| stream.set_write_timeout(Some(t)))
                    .map_err(|e| io_msg("net", &e))?;
                if let Some(cached) = timeout_ms {
                    cached.store(
                        t.as_millis().min(i64::MAX as u128) as i64,
                        Ordering::Relaxed,
                    );
                }
                Ok(())
            }
            None => {
                if let Some(cached) = timeout_ms {
                    cached.store(0, Ordering::Relaxed);
                }
                Ok(())
            }
        },
        Err(e) => Err(io_msg("net", &e)),
    }
}

/// NET-06: whole-request deadline for the framing readers. The per-read socket
/// timeout only bounds one `read`; a slow-drip peer can stay just inside it
/// forever. The cached timeout (program-set or default; 0 = disabled) becomes
/// one absolute deadline covering head + body.
fn request_deadline(timeout_cached: Option<&AtomicI64>) -> Option<std::time::Instant> {
    let ms = timeout_cached
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(-1);
    let d = if ms > 0 {
        Some(Duration::from_millis(ms as u64))
    } else if ms == 0 {
        None
    } else {
        default_io_timeout()
    };
    d.map(|d| std::time::Instant::now() + d)
}

fn deadline_exceeded(who: &str, deadline: Option<std::time::Instant>) -> Result<(), String> {
    if let Some(dl) = deadline {
        if std::time::Instant::now() >= dl {
            return Err(format!("{}: request timed out (deadline exceeded)", who));
        }
    }
    Ok(())
}

/// NET-11: per-connection ceiling for an HTTP reactor read buffer — the
/// configured body limit plus one maximum-size head and a small framing slack.
/// Computed in one place so every reactor read path shares the same bound.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn reactor_rbuf_cap(max_body_bytes: usize) -> usize {
    max_body_bytes
        .saturating_add(MAX_HEAD_BYTES)
        .saturating_add(1024)
}

/// NET-11: the single capped append used by every reactor read site. Returns
/// `false` and leaves `rbuf` unchanged when the append would push it past
/// `cap`, so no read path can grow a per-connection buffer past the limit.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn rbuf_append_capped(rbuf: &mut Vec<u8>, data: &[u8], cap: usize) -> bool {
    match rbuf.len().checked_add(data.len()) {
        Some(n) if n <= cap => {
            rbuf.extend_from_slice(data);
            true
        }
        _ => false,
    }
}

#[allow(dead_code)]
fn ensure_io_timeout(stream: &ConnStream) -> Result<(), String> {
    ensure_io_timeout_cached(stream, None)
}

#[cfg_attr(not(feature = "tls"), allow(dead_code))]
fn connect_with_timeout(addr: &str) -> std::io::Result<TcpStream> {
    connect_with_custom_timeout(addr, CONNECT_TIMEOUT)
}

fn connect_with_custom_timeout(addr: &str, timeout: Duration) -> std::io::Result<TcpStream> {
    let _blocked = crate::sched::enter_blocked();
    #[cfg(not(target_arch = "wasm32"))]
    let deadline = Instant::now() + timeout;
    let mut last = None;
    for sa in addr.to_socket_addrs()? {
        #[cfg(not(target_arch = "wasm32"))]
        let rem = deadline.saturating_duration_since(Instant::now());
        #[cfg(target_arch = "wasm32")]
        let rem = timeout;
        #[cfg(not(target_arch = "wasm32"))]
        if rem.is_zero() {
            return Err(last.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")
            }));
        }
        match TcpStream::connect_timeout(&sa, rem) {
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
                reuse_port: false,
                closed: AtomicBool::new(false),
            },
        ))))),
        Err(e) => err(format!("tcp_listen '{}': {}", addr, e)),
    }
}

/// `tcp_listen_opts(addr, opts)` -> `ok(listener)` / `err(msg)` (`NET-01`).
/// Supports `opts["reuse_port"]` (`SO_REUSEPORT` on Unix) and `opts["backlog"]`
/// (default `4096`). Falls back cleanly to `TcpListener::bind` on Windows/wasm.
///
/// NET-10: `reuse_port` is **opt-in** (default off) and only applied for a
/// non-zero port. Security trade-off: on Linux/macOS `SO_REUSEPORT` lets
/// another process with the same effective UID bind the same port and receive
/// a share of connections (on some BSDs other users too), so enable it only
/// for intentional multi-worker/reload setups, never as a default.
fn n_tcp_listen_opts(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_listen_opts";
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "{} expects 1 or 2 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let addr = want_str(&args[0], WHO)?;
    let mut reuse_port = false;
    let mut backlog: i32 = 4096;
    if let Some(Value::Map(m)) = args.get(1) {
        let g = m.lock().unwrap();
        for (k, v) in g.iter_entries() {
            if let collections::seq::MapKeyRef::Str(ks) = k {
                match ks.as_str() {
                    "reuse_port" => {
                        if let Value::Bool(b) = v {
                            reuse_port = *b;
                        }
                    }
                    "backlog" => {
                        if let Value::Int(n) = v {
                            backlog = (*n).clamp(16, 65535) as i32;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    match bind_tcp_listener_with_opts(&addr, reuse_port, backlog) {
        Ok((l, actual_reuse_port)) => ok(Value::Int(register(Sock::Listener(Arc::new(
            ListenerState {
                listener: Arc::new(l),
                nonblock_waiters: Mutex::new(0),
                reuse_port: actual_reuse_port,
                closed: AtomicBool::new(false),
            },
        ))))),
        Err(e) => err(format!("{} '{}': {}", WHO, addr, e)),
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
struct TlsServerOpts {
    min_protocol: Option<native_tls::Protocol>,
    max_protocol: Option<native_tls::Protocol>,
    nonblocking: bool,
    timeout_ms: Option<u64>,
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn parse_tls_protocol(val: &Value, key: &str, who: &str) -> Result<native_tls::Protocol, String> {
    let s = want_str(val, who)?;
    match s.to_ascii_lowercase().as_str() {
        "tls1.2" | "tlsv1.2" => Ok(native_tls::Protocol::Tlsv12),
        "tls1.3" | "tlsv1.3" => Ok(native_tls::Protocol::Tlsv13),
        other => Err(format!(
            "{}: unsupported {} '{}' (expected \"tls1.2\" or \"tls1.3\")",
            who, key, other
        )),
    }
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn parse_tls_server_opts(arg: Option<&Value>, who: &str) -> Result<TlsServerOpts, String> {
    let mut opts = TlsServerOpts {
        min_protocol: None,
        max_protocol: None,
        nonblocking: false,
        timeout_ms: None,
    };
    let map = match arg {
        None | Some(Value::Null) => return Ok(opts),
        Some(Value::Map(m)) => m,
        Some(other) => {
            return Err(format!(
                "{} expects an options map or null, found {}",
                who,
                type_name(other)
            ));
        }
    };
    let entries: Vec<(String, Value)> = map
        .lock()
        .unwrap()
        .iter_entries()
        .map(|(k, v)| (k.display(), v.clone()))
        .collect();
    for (k, v) in entries {
        match k.as_str() {
            "min_protocol" => {
                if !matches!(v, Value::Null) {
                    opts.min_protocol = Some(parse_tls_protocol(&v, "min_protocol", who)?);
                }
            }
            "max_protocol" => {
                if !matches!(v, Value::Null) {
                    opts.max_protocol = Some(parse_tls_protocol(&v, "max_protocol", who)?);
                }
            }
            "nonblocking" => {
                opts.nonblocking = want_bool(&v, who)?;
            }
            "timeout_ms" => {
                if !matches!(v, Value::Null) {
                    let ms = want_int(&v, who)?;
                    if ms < 0 {
                        return Err(format!("{}: timeout_ms must be >= 0, got {}", who, ms));
                    }
                    opts.timeout_ms = Some(ms as u64);
                }
            }
            "client_ca" => {
                if !matches!(v, Value::Null) {
                    let path = want_str(&v, who)?;
                    if crate::stdlib::sandbox_armed()
                        || crate::stdlib::fs_policy::policy().deny_filesystem
                    {
                        return Err("sandboxed: filesystem access denied".to_string());
                    }
                    crate::stdlib::fs_policy::check_path(&path)?;
                    return Err(format!(
                        "{}: client-CA mTLS verification is not supported by OS native-tls 0.2 server acceptors; use YamOS mbedTLS PAL or terminate mTLS at a proxy",
                        who
                    ));
                }
            }
            "require_client_cert" => {
                if !matches!(v, Value::Null) && want_bool(&v, who)? {
                    return Err(format!(
                        "{}: client-CA mTLS verification is not supported by OS native-tls 0.2 server acceptors; use YamOS mbedTLS PAL or terminate mTLS at a proxy",
                        who
                    ));
                }
            }
            other => {
                return Err(format!("{}: unknown TLS server option '{}'", who, other));
            }
        }
    }
    Ok(opts)
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn build_tls_acceptor(
    cert_path: &str,
    passphrase: &str,
    opts: &TlsServerOpts,
    who: &str,
) -> Result<native_tls::TlsAcceptor, String> {
    if crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem {
        return Err("sandboxed: filesystem access denied".to_string());
    }
    crate::stdlib::fs_policy::check_path(cert_path)?;
    let der = crate::stdlib::read_file_bytes_capped(cert_path, who)?;
    let trimmed = match der.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(i) => &der[i..],
        None => &[],
    };
    if trimmed.starts_with(b"-----BEGIN ") || der.windows(11).any(|w| w == b"-----BEGIN ") {
        return Err(format!(
            "{}: PEM certificates are not supported; pass a PKCS#12 (.p12 / .pfx) file in cert_path and its passphrase (or \"\" / null) in key_path",
            who
        ));
    }
    let identity = match native_tls::Identity::from_pkcs12(&der, passphrase) {
        Ok(id) => id,
        Err(e) => {
            let lower_cert = cert_path.to_ascii_lowercase();
            let lower_key = passphrase.to_ascii_lowercase();
            if lower_cert.ends_with(".pem")
                || lower_cert.ends_with(".crt")
                || lower_key.ends_with(".pem")
                || lower_key.ends_with(".key")
            {
                return Err(format!(
                    "{}: PEM / separate key files are not supported; pass a PKCS#12 (.p12 / .pfx) file in cert_path and its passphrase (or \"\" / null) in key_path ({})",
                    who, e
                ));
            }
            return Err(format!(
                "{} '{}': invalid PKCS#12 identity: {}",
                who, cert_path, e
            ));
        }
    };
    let mut builder = native_tls::TlsAcceptor::builder(identity);
    if let Some(min_p) = opts.min_protocol {
        builder.min_protocol_version(Some(min_p));
    }
    if let Some(max_p) = opts.max_protocol {
        builder.max_protocol_version(Some(max_p));
    }
    builder
        .build()
        .map_err(|e| format!("{}: TLS setup failed: {}", who, e))
}

#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
pub(crate) fn n_tls_listen(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_listen";
    if !(3..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 or 4 arguments, got {}",
            WHO,
            args.len()
        ));
    }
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
    let opts = parse_tls_server_opts(args.get(3), WHO)?;
    let acceptor = match build_tls_acceptor(&cert_path, &passphrase, &opts, WHO) {
        Ok(a) => a,
        Err(e) => {
            if e.starts_with("sandboxed:") || e.starts_with("path outside basedir") {
                return Err(e);
            }
            return err(e);
        }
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

/// `tls_accept_upgrade(conn, cert_path, key_pass_or_null, opts?)` -> `ok(conn)` / `err(msg)`.
///
/// Upgrades an already-accepted plaintext TCP stream in-place into a server-side
/// TLS stream (for PostgreSQL `SSLRequest`, SMTP `STARTTLS`, etc.). Mirrors
/// `tls_upgrade` atomicity: certificate, option, or blocking handshake errors
/// leave the original plain handle intact and usable.
///
/// When `opts["nonblocking"] == true`, returns `err("would_block")` while the
/// TLS handshake awaits more bytes; call `tls_accept_upgrade` again with the
/// same `conn` handle once ready to resume the handshake.
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
pub(crate) fn n_tls_accept_upgrade(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_accept_upgrade";
    if !(3..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 or 4 arguments (conn, cert_path, key_pass_or_null, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let cert_path = want_str(&args[1], WHO)?;
    let passphrase = match &args[2] {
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
    let opts = parse_tls_server_opts(args.get(3), WHO)?;
    let conn = match lookup(id) {
        Some(Sock::Stream(c)) => c,
        Some(_) => return Err(format!("{}: handle {} is not a TCP stream", WHO, id)),
        None => return Err(format!("{}: handle {} is not open", WHO, id)),
    };

    // Resume an in-progress non-blocking TLS handshake if present.
    let is_handshaking = matches!(&*conn.stream.lock().unwrap(), ConnStream::TlsHandshaking(_));
    if is_handshaking {
        let mut guard = conn.stream.lock().unwrap();
        let ConnStream::TlsHandshaking(ref mut slot) = *guard else {
            unreachable!();
        };
        let Some(mid) = slot.take() else {
            return err(format!("{}: TLS handshake already failed", WHO));
        };
        let hs_res = if opts.nonblocking {
            let _ = mid.get_ref().set_nonblocking(true);
            mid.handshake()
        } else {
            let _ = mid.get_ref().set_nonblocking(false);
            let timeout = opts
                .timeout_ms
                .map(Duration::from_millis)
                .or_else(default_io_timeout);
            if let Some(t) = timeout {
                let _ = mid.get_ref().set_read_timeout(Some(t));
                let _ = mid.get_ref().set_write_timeout(Some(t));
            }
            let _blocked = crate::sched::enter_blocked();
            mid.handshake()
        };
        return match hs_res {
            Ok(tls) => {
                let _ = tls.get_ref().set_nonblocking(false);
                let _ = tls.get_ref().set_read_timeout(None);
                let _ = tls.get_ref().set_write_timeout(None);
                let saved_timeout = conn.timeout_ms.load(Ordering::Relaxed);
                if saved_timeout > 0 {
                    let dur = Some(Duration::from_millis(saved_timeout as u64));
                    let _ = tls.get_ref().set_read_timeout(dur);
                    let _ = tls.get_ref().set_write_timeout(dur);
                }
                *guard = ConnStream::Tls(Box::new(tls));
                ok(Value::Int(id))
            }
            Err(native_tls::HandshakeError::WouldBlock(next_mid)) => {
                *slot = Some(Box::new(next_mid));
                err("would_block")
            }
            Err(native_tls::HandshakeError::Failure(e)) => {
                err(format!("{}: TLS handshake failed: {}", WHO, e))
            }
        };
    }

    // Build acceptor before touching the plain socket so errors keep it intact.
    let acceptor = match build_tls_acceptor(&cert_path, &passphrase, &opts, WHO) {
        Ok(a) => a,
        Err(e) => {
            if e.starts_with("sandboxed:") || e.starts_with("path outside basedir") {
                return Err(e);
            }
            return err(e);
        }
    };
    if !conn.pending.lock().unwrap().is_empty() {
        return err(format!("{}: unread buffered bytes remain in stream", WHO));
    }
    let saved_timeout = conn.timeout_ms.load(Ordering::Relaxed);
    let tcp = {
        let guard = conn.stream.lock().unwrap();
        match &*guard {
            ConnStream::Plain(s) => match s.try_clone() {
                Ok(cloned) => cloned,
                Err(e) => return err(format!("{}: failed to clone TCP stream: {}", WHO, e)),
            },
            ConnStream::Tls(_) => {
                return err(format!("{}: handle {} is already TLS", WHO, id));
            }
            ConnStream::TlsHandshaking(_) => unreachable!(),
            #[cfg(unix)]
            ConnStream::Uds(_) => {
                return err(format!(
                    "{}: cannot upgrade Unix domain socket handle {}",
                    WHO, id
                ));
            }
        }
    };

    if opts.nonblocking {
        if let Err(e) = tcp.set_nonblocking(true) {
            return err(io_msg(WHO, &e));
        }
        return match acceptor.accept(tcp) {
            Ok(tls) => {
                let _ = tls.get_ref().set_nonblocking(false);
                let _ = tls.get_ref().set_read_timeout(None);
                let _ = tls.get_ref().set_write_timeout(None);
                if saved_timeout > 0 {
                    let dur = Some(Duration::from_millis(saved_timeout as u64));
                    let _ = tls.get_ref().set_read_timeout(dur);
                    let _ = tls.get_ref().set_write_timeout(dur);
                }
                table().lock().unwrap().remove(&id);
                drop(conn);
                let upgraded = Conn::new_tls(tls);
                upgraded.timeout_ms.store(saved_timeout, Ordering::Relaxed);
                table()
                    .lock()
                    .unwrap()
                    .insert(id, Sock::Stream(Arc::new(upgraded)));
                ok(Value::Int(id))
            }
            Err(native_tls::HandshakeError::WouldBlock(mid)) => {
                table().lock().unwrap().remove(&id);
                drop(conn);
                let pending = Conn::new_tls_handshaking(mid);
                pending.timeout_ms.store(saved_timeout, Ordering::Relaxed);
                table()
                    .lock()
                    .unwrap()
                    .insert(id, Sock::Stream(Arc::new(pending)));
                err("would_block")
            }
            Err(native_tls::HandshakeError::Failure(e)) => {
                err(format!("{}: TLS handshake failed: {}", WHO, e))
            }
        };
    }

    let _ = tcp.set_nonblocking(false);
    let timeout = opts
        .timeout_ms
        .map(Duration::from_millis)
        .or_else(default_io_timeout);
    if let Some(t) = timeout {
        let _ = tcp.set_read_timeout(Some(t));
        let _ = tcp.set_write_timeout(Some(t));
    }
    let hs_res = {
        let _blocked = crate::sched::enter_blocked();
        acceptor.accept(tcp)
    };
    match hs_res {
        Ok(tls) => {
            let _ = tls.get_ref().set_read_timeout(None);
            let _ = tls.get_ref().set_write_timeout(None);
            if saved_timeout > 0 {
                let dur = Some(Duration::from_millis(saved_timeout as u64));
                let _ = tls.get_ref().set_read_timeout(dur);
                let _ = tls.get_ref().set_write_timeout(dur);
            }
            table().lock().unwrap().remove(&id);
            drop(conn);
            let upgraded = Conn::new_tls(tls);
            upgraded.timeout_ms.store(saved_timeout, Ordering::Relaxed);
            table()
                .lock()
                .unwrap()
                .insert(id, Sock::Stream(Arc::new(upgraded)));
            ok(Value::Int(id))
        }
        Err(native_tls::HandshakeError::WouldBlock(_)) => {
            err(format!("{}: TLS handshake timed out", WHO))
        }
        Err(native_tls::HandshakeError::Failure(e)) => {
            err(format!("{}: TLS handshake failed: {}", WHO, e))
        }
    }
}

#[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
pub(crate) fn n_tls_accept_upgrade(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_accept_upgrade";
    if !(3..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 or 4 arguments (conn, cert_path, key_pass_or_null, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    Err(
        "tls_accept_upgrade needs the `tls` feature (rebuild the toolchain with --features tls); \
         the zero-dependency core ships without a TLS stack"
            .to_string(),
    )
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn n_tls_accept_upgrade(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_accept_upgrade";
    if !(3..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 3 or 4 arguments (conn, cert_path, key_pass_or_null, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    Err("tls_accept_upgrade is not supported on WebAssembly".to_string())
}

/// `tls_connect(addr, host?, opts?)` -> `ok(conn)` / `err(msg)`.
///
/// Opens a TCP connection to `addr` ("host:port") and immediately performs a
/// client TLS handshake using OS `native-tls`. `host` overrides the SNI /
/// certificate hostname (defaults to the host part of `addr`). Optional `opts`
/// map accepts `ca_cert` / `ca_pem`.
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn n_tls_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_connect";
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "{} expects 1 to 3 arguments (addr, host?, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    let addr = want_str(&args[0], WHO)?;
    let default_host = || {
        split_authority(&addr)
            .map(|(h, _)| h)
            .unwrap_or_else(|_| addr.trim_matches(|c| c == '[' || c == ']').to_string())
    };
    let (host, opts_arg) = match args.get(1) {
        None | Some(Value::Null) => (default_host(), args.get(2)),
        Some(Value::Str(s)) => (s.as_str().to_string(), args.get(2)),
        Some(Value::Map(_)) if args.len() == 2 => (default_host(), args.get(1)),
        Some(other) => {
            return Err(format!(
                "{}: host must be a string (or opts map), got {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let tls_opts = parse_http_fetch_opts(opts_arg, WHO)?.tls;
    let tcp = match connect_with_timeout(&addr) {
        Ok(s) => s,
        Err(e) => return err(format!("{} '{}': {}", WHO, addr, e)),
    };
    let _ = tcp.set_nodelay(true);
    let connector = match build_tls_connector(tls_opts.as_ref(), WHO) {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    match connector.connect(&host, tcp) {
        Ok(tls) => ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new_tls(
            tls,
        )))))),
        Err(e) => err(format!("{} '{}': TLS handshake failed: {}", WHO, host, e)),
    }
}

#[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
fn n_tls_connect(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err(
        "tls_connect needs the `tls` feature (rebuild the toolchain with --features tls); \
         the zero-dependency core ships without a TLS stack"
            .to_string(),
    )
}

#[cfg(target_arch = "wasm32")]
fn n_tls_connect(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("tls_connect is not supported on WebAssembly".to_string())
}

/// `tls_upgrade(conn, host, opts?)` -> `ok(conn)` / `err(msg)`.
///
/// Upgrades an existing plain `tcp_connect` handle in-place to a client TLS
/// stream (used by SMTP `STARTTLS` and FTP `AUTH TLS`). The same handle id
/// remains valid for `tcp_read`, `tcp_write`, `tcp_read_exact`, `tcp_write_bytes`,
/// `tcp_set_timeout`, and `tcp_close`.
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
fn n_tls_upgrade(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_upgrade";
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "{} expects 2 or 3 arguments (conn, host, opts?), got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let host = want_str(&args[1], WHO)?;
    let tls_opts = parse_http_fetch_opts(args.get(2), WHO)?.tls;

    // NET-02: build the connector and clone the stream while the handle is
    // still in the table. The plain handle is only replaced once the TLS
    // handshake has succeeded; any earlier error (bad opts, connector setup,
    // handshake failure) leaves the original TCP handle intact and usable.
    let connector = match build_tls_connector(tls_opts.as_ref(), WHO) {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    let conn = match lookup(id) {
        Some(Sock::Stream(c)) => c,
        Some(_) => return Err(format!("{}: handle {} is not a TCP stream", WHO, id)),
        None => return Err(format!("{}: handle {} is not open", WHO, id)),
    };
    let saved_timeout = conn.timeout_ms.load(Ordering::Relaxed);
    let tcp = {
        let guard = conn.stream.lock().unwrap();
        match &*guard {
            ConnStream::Plain(s) => match s.try_clone() {
                Ok(cloned) => cloned,
                Err(e) => return err(format!("{}: failed to clone TCP stream: {}", WHO, e)),
            },
            ConnStream::Tls(_) => {
                return err(format!("{}: handle {} is already TLS", WHO, id));
            }
            ConnStream::TlsHandshaking(_) => {
                return err(format!("{}: handle {} is already handshaking TLS", WHO, id));
            }
            #[cfg(unix)]
            ConnStream::Uds(_) => {
                return err(format!(
                    "{}: cannot upgrade Unix domain socket handle {}",
                    WHO, id
                ));
            }
        }
    };
    match connector.connect(&host, tcp) {
        Ok(tls) => {
            // Handshake succeeded: retire the plain handle and install the TLS
            // one under the same id. Dropping `conn` closes the original fd.
            table().lock().unwrap().remove(&id);
            drop(conn);
            let upgraded = Conn::new_tls(tls);
            upgraded.timeout_ms.store(saved_timeout, Ordering::Relaxed);
            table()
                .lock()
                .unwrap()
                .insert(id, Sock::Stream(Arc::new(upgraded)));
            ok(Value::Int(id))
        }
        Err(e) => err(format!("{} '{}': TLS handshake failed: {}", WHO, host, e)),
    }
}

#[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
fn n_tls_upgrade(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err(
        "tls_upgrade needs the `tls` feature (rebuild the toolchain with --features tls); \
         the zero-dependency core ships without a TLS stack"
            .to_string(),
    )
}

#[cfg(target_arch = "wasm32")]
fn n_tls_upgrade(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("tls_upgrade is not supported on WebAssembly".to_string())
}

/// `tls_peer_cert(conn)` -> `ok(der_bytes | null)` / `err(msg)`.
/// Exposes the peer's leaf certificate in DER format on TLS connections.
fn n_tls_peer_cert(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tls_peer_cert";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        err("tls_peer_cert: not supported on wasm32")
    }
    #[cfg(all(not(feature = "tls"), not(target_arch = "wasm32")))]
    {
        let _ = id;
        Err(
            "tls_peer_cert needs the `tls` feature (rebuild the toolchain with --features tls); \
             the zero-dependency core ships without a TLS stack"
                .to_string(),
        )
    }
    #[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
    {
        let conn = match lookup(id) {
            Some(Sock::Stream(c)) | Some(Sock::Ws(c)) => c,
            Some(Sock::Listener(_)) | Some(Sock::TlsListener(_, _)) => {
                return Err(format!(
                    "{}: handle {} is a listener, not a TLS stream",
                    WHO, id
                ));
            }
            #[cfg(unix)]
            Some(Sock::UdsListener(_, _)) => {
                return Err(format!(
                    "{}: handle {} is a listener, not a TLS stream",
                    WHO, id
                ));
            }
            Some(Sock::Udp(_)) => {
                return Err(format!(
                    "{}: handle {} is a UDP socket, not a TLS stream",
                    WHO, id
                ));
            }
            None => return Err(format!("{}: handle {} is not open", WHO, id)),
        };
        let guard = conn.stream.lock().unwrap();
        match &*guard {
            ConnStream::Tls(s) => match s.peer_certificate() {
                Ok(Some(cert)) => match cert.to_der() {
                    Ok(der) => ok(Value::Bytes(new_acyclic_ref(der))),
                    Err(e) => err(format!("{}: failed to encode certificate DER: {}", WHO, e)),
                },
                Ok(None) => ok(Value::Null),
                Err(e) => err(format!("{}: {}", WHO, e)),
            },
            ConnStream::TlsHandshaking(_) => err(format!(
                "{}: handle {} TLS handshake not completed",
                WHO, id
            )),
            ConnStream::Plain(_) => err(format!("{}: handle {} is not a TLS connection", WHO, id)),
            #[cfg(unix)]
            ConnStream::Uds(_) => err(format!("{}: handle {} is not a TLS connection", WHO, id)),
        }
    }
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

/// `tcp_connect("example.com:80", timeout_ms?)` -> `ok(conn)` / `err(msg)`.
fn n_tcp_connect(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_connect";
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "{} expects 1 or 2 arguments (addr, timeout_ms?), got {}",
            WHO,
            args.len()
        ));
    }
    let addr = want_str(&args[0], WHO)?;
    let timeout = match args.get(1) {
        None | Some(Value::Null) => CONNECT_TIMEOUT,
        Some(v) => {
            let ms = want_int(v, WHO)?;
            if ms <= 0 {
                return Err(format!("{}: timeout_ms must be > 0, got {}", WHO, ms));
            }
            Duration::from_millis(ms as u64)
        }
    };
    match connect_with_custom_timeout(&addr, timeout) {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            ok(Value::Int(register(Sock::Stream(Arc::new(Conn::new(s))))))
        }
        Err(e) => err(format!("{} '{}': {}", WHO, addr, e)),
    }
}

/// `tcp_read_bytes(conn, max_bytes)` -> `ok(bytes)`; empty `bytes()` means EOF.
/// Reads exact raw bytes without UTF-8 lossy replacement.
fn n_tcp_read_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_read_bytes";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let max = want_int(&args[1], WHO)?;
    if max <= 0 || max > MAX_READ_BYTES {
        return Err(format!(
            "{}: max_bytes must be between 1 and {}",
            WHO, MAX_READ_BYTES
        ));
    }
    let conn = get_stream(id, WHO)?;
    let ahead = {
        let mut p = conn.pending.lock().unwrap();
        if p.is_empty() {
            Vec::new()
        } else {
            let take = p.len().min(max as usize);
            p.drain(..take).collect::<Vec<u8>>()
        }
    };
    if !ahead.is_empty() {
        return ok(Value::Bytes(new_acyclic_ref(ahead)));
    }
    let mut buf = vec![0u8; max as usize];
    let mut stream = conn.stream.lock().unwrap();
    let res = {
        let _blocked = crate::sched::enter_blocked();
        stream.read(&mut buf)
    };
    match res {
        Ok(n) => {
            buf.truncate(n);
            ok(Value::Bytes(new_acyclic_ref(buf)))
        }
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `tcp_shutdown(conn, how)` -> `ok(null)` / `err(msg)`.
/// `how` must be `"read"`, `"write"`, or `"both"`.
fn n_tcp_shutdown(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_shutdown";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let how_str = want_str(&args[1], WHO)?;
    let how = match how_str.as_str() {
        "read" => Shutdown::Read,
        "write" => Shutdown::Write,
        "both" => Shutdown::Both,
        other => {
            return Err(format!(
                "{}: how must be \"read\", \"write\", or \"both\", got '{}'",
                WHO, other
            ))
        }
    };
    let conn = get_stream(id, WHO)?;
    match conn.shutdown_duplex(how) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `tcp_set_nodelay(conn, on)` -> `ok(null)` / `err(msg)`.
fn n_tcp_set_nodelay(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_set_nodelay";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let on = want_bool(&args[1], WHO)?;
    let conn = get_stream(id, WHO)?;
    let stream = conn.stream.lock().unwrap();
    match stream.set_nodelay(on) {
        Ok(()) => ok(Value::Null),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `dns_lookup(host)` -> `ok([ip_strings...])` / `err(msg)`.
fn n_dns_lookup(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "dns_lookup";
    arity(WHO, &args, 1)?;
    let host = want_str(&args[0], WHO)?;
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || (c as u32) < 0x20 || c == '\u{7f}')
    {
        return err(format!("{}: invalid hostname '{}'", WHO, host));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = host;
        err("dns_lookup: not supported on wasm32")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let clean_host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host);
        let resolved = {
            let _blocked = crate::sched::enter_blocked();
            (clean_host, 0u16).to_socket_addrs()
        };
        match resolved {
            Ok(iter) => {
                let mut ips: Vec<std::net::IpAddr> = iter.map(|sa| sa.ip()).collect();
                ips.sort_by_key(|ip| (ip.is_ipv6(), *ip));
                ips.dedup();
                if ips.is_empty() {
                    return err(format!("{}: host '{}' resolved to no addresses", WHO, host));
                }
                let list_vals: Vec<Value> =
                    ips.into_iter().map(|ip| str_val(ip.to_string())).collect();
                ok(collections::construct("list", list_vals)?)
            }
            Err(e) => err(format!("{} '{}': {}", WHO, host, e)),
        }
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
    match conn.write_all_duplex(text.as_bytes()) {
        Ok(()) => ok(Value::Int(text.len() as i64)),
        Err(e) => err(io_msg("tcp_write", &e)),
    }
}

/// `tcp_read_into(conn, buf, off?, max_len?)` -> `ok(bytes_read)` / `err(msg)`.
/// Reads directly into a mutable `bytes`, `iobuf`, or `arena_slice` with zero
/// intermediate heap allocation. For `iobuf`, advances `len` when bytes arrive.
fn n_tcp_read_into(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_read_into";
    if !(2..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 2 to 4 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        collections::with_byte_slice_mut(&args[1], args.get(2), args.get(3), WHO, |_dst| {
            Ok((
                0,
                err("tcp_read_into: networking is not available in WebAssembly")?,
            ))
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let conn = get_stream(id, WHO)?;
        collections::with_byte_slice_mut(&args[1], args.get(2), args.get(3), WHO, |dst| {
            if dst.len() > MAX_READ_BYTES as usize {
                return Ok((
                    0,
                    err(format!(
                        "{}: max_len must be between 0 and {}",
                        WHO, MAX_READ_BYTES
                    ))?,
                ));
            }
            if dst.is_empty() {
                return Ok((0, ok(Value::Int(0))?));
            }
            {
                let mut pending = conn.pending.lock().unwrap();
                if !pending.is_empty() {
                    let take = pending.len().min(dst.len());
                    dst[..take].copy_from_slice(&pending[..take]);
                    pending.drain(..take);
                    return Ok((take, ok(Value::Int(take as i64))?));
                }
            }
            let mut stream = conn.stream.lock().unwrap();
            let res = {
                let _blocked = crate::sched::enter_blocked();
                stream.read(dst)
            };
            match res {
                Ok(n) => Ok((n, ok(Value::Int(n as i64))?)),
                Err(e) => Ok((0, err(io_msg(WHO, &e))?)),
            }
        })
    }
}

/// `tcp_write_from(conn, buf, off?, len?)` -> `ok(bytes_written)` / `err(msg)`.
/// Writes directly from `string`, `bytes`, `iobuf`, or `arena_slice` with zero
/// intermediate heap allocation.
fn n_tcp_write_from(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_write_from";
    if !(2..=4).contains(&args.len()) {
        return Err(format!(
            "{} expects 2 to 4 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = id;
        collections::with_byte_slice(&args[1], args.get(2), args.get(3), WHO, |_src| {
            err("tcp_write_from: networking is not available in WebAssembly")
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let conn = get_stream(id, WHO)?;
        collections::with_byte_slice(&args[1], args.get(2), args.get(3), WHO, |src| {
            match conn.write_all_duplex(src) {
                Ok(()) => ok(Value::Int(src.len() as i64)),
                Err(e) => err(io_msg(WHO, &e)),
            }
        })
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
    ok(Value::Bytes(new_acyclic_ref(out)))
}

/// `tcp_write_bytes(conn, bytes)` -> `ok(bytes_written)`.
fn n_tcp_write_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "tcp_write_bytes";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let conn = get_stream(id, WHO)?;
    match &args[1] {
        Value::IoBuf(b) => {
            let g = b.inner.lock().unwrap();
            let slice = &g.slab.as_slice()[..g.len];
            return match conn.write_all_duplex(slice) {
                Ok(()) => ok(Value::Int(slice.len() as i64)),
                Err(e) => err(io_msg(WHO, &e)),
            };
        }
        Value::ArenaSlice(s) => {
            let g = s.buf.inner.lock().unwrap();
            let end = s.offset.saturating_add(s.len).min(g.slab.capacity());
            let slice = &g.slab.as_slice()[s.offset..end];
            return match conn.write_all_duplex(slice) {
                Ok(()) => ok(Value::Int(slice.len() as i64)),
                Err(e) => err(io_msg(WHO, &e)),
            };
        }
        _ => {}
    }
    let data = match &args[1] {
        Value::Bytes(b) => b.lock().unwrap().clone(),
        Value::Str(s) => s.as_bytes().to_vec(),
        other => return Err(format!("{} expects bytes, found {}", WHO, type_name(other))),
    };
    match conn.write_all_duplex(&data) {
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
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if yamring_rt::is_yamos_kernel() {
        use std::os::unix::io::AsRawFd;
        if let ConnStream::Plain(ref tcp) = *stream {
            if let Ok(meta) = file.metadata() {
                let len = meta.len() as usize;
                let rc = yamring_rt::yamos_sendfile(tcp.as_raw_fd(), file.as_raw_fd(), len);
                if rc >= 0 {
                    return ok(Value::Int(rc as i64));
                }
            }
        }
    }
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
            let _ = s.shutdown_duplex(Shutdown::Both);
            Ok(Value::Bool(true))
        }
        Some(Sock::Ws(s)) => {
            let _ = s.shutdown_duplex(Shutdown::Both);
            Ok(Value::Bool(true))
        }
        Some(Sock::Udp(s)) => {
            // Dropping the last Arc closes the socket; no shutdown needed.
            drop(s);
            Ok(Value::Bool(true))
        }
        Some(Sock::Listener(state)) => {
            state.closed.store(true, Ordering::Release);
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
    if stream.timeout_ms.load(Ordering::Relaxed) == ms {
        return ok(Value::Null);
    }
    let t = if ms == 0 {
        None
    } else {
        Some(Duration::from_millis(ms as u64))
    };
    let s = stream.stream.lock().unwrap();
    match s.set_read_timeout(t).and_then(|_| s.set_write_timeout(t)) {
        Ok(()) => {
            stream.timeout_ms.store(ms, Ordering::Relaxed);
            ok(Value::Null)
        }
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

/// `udp_set_timeout(handle, timeout_ms)` -> `ok(null)` / `err(msg)`; `0` disables timeout.
fn n_udp_set_timeout(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_set_timeout";
    arity(WHO, &args, 2)?;
    let sock = udp_socket(&args[0], WHO)?;
    let ms = want_int(&args[1], WHO)?;
    if ms < 0 {
        return Err(format!("{}: timeout_ms must be >= 0, got {}", WHO, ms));
    }
    let dur = if ms == 0 {
        None
    } else {
        Some(Duration::from_millis(ms as u64))
    };
    match sock
        .set_read_timeout(dur)
        .and_then(|_| sock.set_write_timeout(dur))
    {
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

/// Timeout selection for a WebSocket opening-handshake read (`NET-07`).
enum HandshakeTimeout {
    /// Use the connection's configured timeout (`tcp_set_timeout`), else
    /// `net.timeout_ms` (`default_io_timeout`).
    Default,
    /// Explicitly disabled (`0`): no deadline.
    Disabled,
    /// Explicit timeout in milliseconds.
    Millis(u64),
}

/// Read the HTTP head (up to and including the blank line) from a connection.
///
/// NET-07: the handshake read is bounded by a whole-read deadline (the same
/// timeout source as the TCP/HTTP paths) and a per-read socket timeout for the
/// duration of the handshake, so a peer that sends one byte per minute cannot
/// hold a worker forever. The previous socket read timeout is restored when
/// the handshake ends, whether it succeeds or fails.
fn read_head_conn(conn: &Conn, who: &str, timeout: HandshakeTimeout) -> Result<String, String> {
    let timeout = match timeout {
        HandshakeTimeout::Millis(ms) => Some(Duration::from_millis(ms)),
        HandshakeTimeout::Disabled => None,
        HandshakeTimeout::Default => {
            let cached = conn.timeout_ms.load(Ordering::Relaxed);
            if cached > 0 {
                Some(Duration::from_millis(cached as u64))
            } else if cached == 0 {
                None
            } else {
                default_io_timeout()
            }
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let deadline = timeout.map(|d| Instant::now() + d);
    // Temporarily bound the blocking handshake reads; the connection's own
    // timeout (if any) is restored below.
    let prev_read_timeout = {
        let stream = conn.stream.lock().unwrap();
        let prev = stream.read_timeout().ok().flatten();
        if let Some(t) = timeout {
            stream
                .set_read_timeout(Some(t))
                .map_err(|e| io_msg(who, &e))?;
        }
        prev
    };
    let res = (|| -> Result<String, String> {
        let mut head: Vec<u8> = Vec::new();
        loop {
            #[cfg(not(target_arch = "wasm32"))]
            deadline_exceeded(who, deadline)?;
            let mut byte = [0u8; 1];
            {
                let mut pending = conn.pending.lock().unwrap();
                if !pending.is_empty() {
                    byte[0] = pending[0];
                    pending.drain(..1);
                    head.push(byte[0]);
                    if head.len() > MAX_HEAD_BYTES {
                        return Err("websocket: handshake head exceeds 64 KiB".into());
                    }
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
                Err(e) => return Err(io_msg(who, &e)),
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
    })();
    {
        let stream = conn.stream.lock().unwrap();
        let _ = stream.set_read_timeout(prev_read_timeout);
    }
    res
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
/// NET-05: split a URL/`host:port` authority into `(bare_host, port?)` with
/// proper IPv6 bracket awareness. `[::1]:8080` -> `("::1", Some(8080))`,
/// `[::1]` -> `("::1", None)`, `example.com:443` -> `("example.com", Some(443))`,
/// an unbracketed IPv6 literal `::1` -> `("::1", None)`.
fn split_authority(authority: &str) -> Result<(String, Option<u16>), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(format!("invalid bracketed IPv6 authority '{}'", authority));
        };
        let host = rest[..end].to_string();
        let after = &rest[end + 1..];
        if after.is_empty() {
            return Ok((host, None));
        }
        let Some(port_str) = after.strip_prefix(':') else {
            return Err(format!(
                "invalid authority '{}': unexpected characters after ']'",
                authority
            ));
        };
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{}' in authority '{}'", port_str, authority))?;
        return Ok((host, Some(port)));
    }
    match authority.rsplit_once(':') {
        // Exactly one colon => host:port. Multiple colons without brackets is
        // a bare IPv6 literal, not host:port.
        Some((h, p)) if !h.contains(':') => {
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{}' in authority '{}'", p, authority))?;
            Ok((h.to_string(), Some(port)))
        }
        _ => Ok((authority.to_string(), None)),
    }
}

/// Re-bracket an IPv6 literal host for use in a `host:port` connect address.
fn host_for_addr(host: &str) -> String {
    if host.contains(':') {
        format!("[{}]", host)
    } else {
        host.to_string()
    }
}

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
    let (host, port) = split_authority(authority).map_err(|e| format!("ws_connect: {}", e))?;
    let host_port = format!("{}:{}", host_for_addr(&host), port.unwrap_or(default_port));
    Ok((secure, host, host_port, path.to_string()))
}

#[derive(Clone, Default)]
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub(crate) struct TlsClientOpts {
    pub(crate) ca_cert: Option<String>,
    pub(crate) ca_pem: Option<String>,
    pub(crate) client_pkcs12: Option<String>,
    pub(crate) client_passphrase: Option<String>,
    pub(crate) min_protocol: Option<String>,
    pub(crate) insecure_skip_verify: bool,
}

impl TlsClientOpts {
    fn is_default(&self) -> bool {
        self.ca_cert.is_none()
            && self.ca_pem.is_none()
            && self.client_pkcs12.is_none()
            && self.client_passphrase.is_none()
            && self.min_protocol.is_none()
            && !self.insecure_skip_verify
    }
}

/// Apply one TLS client option key/value into `tls`. Returns `Ok(true)` if handled.
pub(crate) fn apply_tls_opt(
    key: &str,
    val: &Value,
    tls: &mut TlsClientOpts,
    who: &str,
) -> Result<bool, String> {
    match key {
        "ca_cert" => match val {
            Value::Null => {}
            Value::Str(s) => tls.ca_cert = Some(s.to_string()),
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
            Value::Str(s) => tls.ca_pem = Some(s.to_string()),
            other => {
                return Err(format!(
                    "{}: opts['ca_pem'] must be a string, found {}",
                    who,
                    type_name(other)
                ))
            }
        },
        "client_pkcs12" => match val {
            Value::Null => {}
            Value::Str(s) => {
                if s.trim().is_empty() {
                    return Err(format!("{}: opts['client_pkcs12'] cannot be empty", who));
                }
                tls.client_pkcs12 = Some(s.to_string());
            }
            other => {
                return Err(format!(
                    "{}: opts['client_pkcs12'] must be a string path, found {}",
                    who,
                    type_name(other)
                ))
            }
        },
        "client_passphrase" => match val {
            Value::Null => {}
            Value::Str(s) => tls.client_passphrase = Some(s.to_string()),
            other => {
                return Err(format!(
                    "{}: opts['client_passphrase'] must be a string, found {}",
                    who,
                    type_name(other)
                ))
            }
        },
        "min_protocol" => match val {
            Value::Null => {}
            Value::Str(s) => {
                let norm = s.trim().to_ascii_lowercase();
                if norm != "tls1.2" && norm != "tls1.3" {
                    return Err(format!(
                        "{}: opts['min_protocol'] must be \"tls1.2\" or \"tls1.3\", got '{}'",
                        who, s
                    ));
                }
                tls.min_protocol = Some(norm);
            }
            other => {
                return Err(format!(
                    "{}: opts['min_protocol'] must be a string, found {}",
                    who,
                    type_name(other)
                ))
            }
        },
        "insecure_skip_verify" => match val {
            Value::Bool(b) => tls.insecure_skip_verify = *b,
            other => {
                return Err(format!(
                    "{}: opts['insecure_skip_verify'] must be a bool, found {}",
                    who,
                    type_name(other)
                ))
            }
        },
        _ => return Ok(false),
    }
    Ok(true)
}

/// Parse `ws_connect`'s optional opts map: the TLS client options plus an
/// optional `timeout_ms` (positive integer) bounding both the TCP connect and
/// the opening-handshake read (`NET-07`).
fn parse_ws_client_opts(
    opts: Option<&Value>,
    who: &str,
) -> Result<(Option<TlsClientOpts>, Option<Duration>), String> {
    let Some(v) = opts else {
        return Ok((None, None));
    };
    match v {
        Value::Null => Ok((None, None)),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            let mut tls = TlsClientOpts::default();
            let mut timeout = None;
            for (k, val) in guard.iter_entries() {
                let key = k.display();
                if key.as_str() == "timeout_ms" {
                    let ms = match val {
                        Value::Int(n) => *n,
                        other => {
                            return Err(format!(
                                "{}: opts['timeout_ms'] must be an int, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    };
                    if ms <= 0 {
                        return Err(format!(
                            "{}: opts['timeout_ms'] must be > 0, got {}",
                            who, ms
                        ));
                    }
                    timeout = Some(Duration::from_millis(ms as u64));
                    continue;
                }
                if !apply_tls_opt(key.as_str(), val, &mut tls, who)? {
                    return Err(format!("{}: unknown option '{}'", who, key));
                }
            }
            Ok((if tls.is_default() { None } else { Some(tls) }, timeout))
        }
        other => Err(format!(
            "{} expects an opts map or null, found {}",
            who,
            type_name(other)
        )),
    }
}

#[cfg(feature = "tls")]
pub(crate) fn build_tls_connector(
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
    if let Some(ref p12_path) = opts.client_pkcs12 {
        if crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem {
            return Err("sandboxed: filesystem access denied".to_string());
        }
        crate::stdlib::fs_policy::check_path(p12_path)?;
        let der = crate::stdlib::read_file_bytes_capped(p12_path, who)?;
        let passphrase = opts.client_passphrase.as_deref().unwrap_or("");
        let identity = native_tls::Identity::from_pkcs12(&der, passphrase).map_err(|e| {
            format!(
                "{} '{}': invalid client PKCS#12 identity: {}",
                who, p12_path, e
            )
        })?;
        builder.identity(identity);
    }
    if let Some(ref proto) = opts.min_protocol {
        match proto.as_str() {
            "tls1.2" => {
                builder.min_protocol_version(Some(native_tls::Protocol::Tlsv12));
            }
            "tls1.3" => {
                builder.min_protocol_version(Some(native_tls::Protocol::Tlsv13));
            }
            other => {
                return Err(format!("{}: unsupported min_protocol '{}'", who, other));
            }
        }
    }
    if opts.insecure_skip_verify {
        builder.danger_accept_invalid_certs(true);
        builder.danger_accept_invalid_hostnames(true);
    }
    builder
        .build()
        .map_err(|e| format!("{}: TLS setup failed: {}", who, e))
}

/// `ws_connect(url, opts?)` -> `ok(handle)`. Performs the RFC 6455 client
/// handshake and verifies the server's accept key.
///
/// Optional `opts` map supports `"ca_cert"` (path to PEM/DER root cert),
/// `"ca_pem"` (PEM string), the other TLS client options, and `"timeout_ms"`
/// (positive int) bounding the TCP connect and the handshake read (`NET-07`;
/// default 10 s). OS root verification + hostname verification stay active by
/// default.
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
    let (tls_opts, timeout_opt) = parse_ws_client_opts(args.get(1), WHO)?;
    let handshake_timeout = timeout_opt.unwrap_or(CONNECT_TIMEOUT);
    let (secure, host, host_port, path) = parse_ws_url(&url)?;
    let key = ws_client_key()?;
    let conn = if secure {
        #[cfg(feature = "tls")]
        {
            let connector = build_tls_connector(tls_opts.as_ref(), WHO)
                .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
            let stream = connect_with_custom_timeout(&host_port, handshake_timeout)
                .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
            let _ = stream.set_nodelay(true);
            let tls = connector
                .connect(&host, stream)
                .map_err(|e| format!("ws_connect '{}': TLS handshake failed: {}", url, e))?;
            Arc::new(Conn::new_tls(tls))
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = (host, host_port, tls_opts, handshake_timeout);
            return Err(
                "ws_connect: wss:// needs the `tls` feature (rebuild with --features tls)"
                    .to_string(),
            );
        }
    } else {
        let _ = tls_opts;
        let stream = connect_with_custom_timeout(&host_port, handshake_timeout)
            .map_err(|e| format!("ws_connect '{}': {}", url, e))?;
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
    let head = read_head_conn(
        &conn,
        WHO,
        HandshakeTimeout::Millis(handshake_timeout.as_millis() as u64),
    )?;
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

/// `ws_accept(conn_id, timeout_ms?)` -> `ok(handle)`. Server side of the
/// handshake on an accepted TCP connection.
///
/// NET-07: the handshake read is bounded by a deadline — optional
/// `timeout_ms` when given (`0` disables; negative throws), otherwise the
/// connection's `tcp_set_timeout` value, otherwise `net.timeout_ms`
/// (default 30 s). The connection's own read timeout is restored afterwards.
fn n_ws_accept(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_accept";
    if args.is_empty() || args.len() > 2 {
        return Err(format!(
            "{} expects 1 or 2 arguments (conn_id, timeout_ms?), got {}",
            WHO,
            args.len()
        ));
    }
    let id = want_int(&args[0], WHO)?;
    let timeout = match args.get(1) {
        None | Some(Value::Null) => HandshakeTimeout::Default,
        Some(v) => {
            let ms = want_int(v, WHO)?;
            if ms < 0 {
                return Err(format!(
                    "{}: timeout_ms must be >= 0 (or null for the connection/default timeout), got {}",
                    WHO, ms
                ));
            }
            if ms == 0 {
                HandshakeTimeout::Disabled
            } else {
                HandshakeTimeout::Millis(ms as u64)
            }
        }
    };
    let conn = match lookup(id) {
        Some(Sock::Stream(c)) => c,
        Some(Sock::Ws(_)) => return Err(format!("{}: handle {} is already a WebSocket", WHO, id)),
        Some(_) => return Err(format!("{}: handle {} is not a TCP connection", WHO, id)),
        None => return Err(format!("{}: handle {} is not open", WHO, id)),
    };
    let head = read_head_conn(&conn, WHO, timeout)?;
    let mut key: Option<String> = None;
    let mut upgrade = false;
    let mut connection_upgrade = false;
    let mut version_ok = false;
    let mut method_ok = false;
    if let Some(req_line) = head.lines().next() {
        let mut parts = req_line.split_whitespace();
        method_ok = parts.next() == Some("GET");
    }
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let n = name.trim().to_ascii_lowercase();
            let v = value.trim();
            if n == "sec-websocket-key" {
                key = Some(v.to_string());
            }
            if n == "upgrade" && v.eq_ignore_ascii_case("websocket") {
                upgrade = true;
            }
            if n == "connection"
                && v.split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            {
                connection_upgrade = true;
            }
            if n == "sec-websocket-version" && v == "13" {
                version_ok = true;
            }
        }
    }
    // NET-03: RFC 6455 §4.2.1 opening-handshake validation.
    if !method_ok {
        return Err("ws_accept: the WebSocket opening handshake must use GET".to_string());
    }
    if !upgrade || !connection_upgrade {
        return Err(
            "ws_accept: the request must carry Upgrade: websocket and Connection: Upgrade"
                .to_string(),
        );
    }
    if !version_ok {
        return Err("ws_accept: the request must carry Sec-WebSocket-Version: 13".to_string());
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
///
/// NET-03: enforces RFC 6455 framing rules — RSV1–3 must be zero, control
/// frames must be FIN and ≤125 bytes, length encodings must be minimal, and
/// masking is role-aware: frames from a client to a server-accepted
/// connection MUST be masked, frames from a server to a client MUST NOT be.
fn read_ws_frame(conn: &Conn) -> Result<(bool, u8, Vec<u8>), String> {
    let header = read_exact_conn(conn, 2)?;
    if header.len() < 2 {
        return Err("websocket: connection closed mid-frame".to_string());
    }
    let fin = header[0] & 0x80 != 0;
    let rsv = header[0] & 0x70;
    let opcode = header[0] & 0x0f;
    let masked = header[1] & 0x80 != 0;
    let len7 = (header[1] & 0x7f) as u64;
    if rsv != 0 {
        return Err(format!(
            "websocket: non-zero RSV bits (0x{:02x}) without a negotiated extension",
            rsv
        ));
    }
    if !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10) {
        return Err(format!("websocket: reserved opcode {}", opcode));
    }
    let server_side = conn.ws_server_side.load(Ordering::Relaxed);
    if server_side && !masked {
        return Err("websocket: client-to-server frame must be masked (RFC 6455 §5.1)".to_string());
    }
    if !server_side && masked {
        return Err(
            "websocket: server-to-client frame must not be masked (RFC 6455 §5.1)".to_string(),
        );
    }
    let is_control = opcode >= 8;
    if is_control && !fin {
        return Err("websocket: control frames must not be fragmented (FIN=0)".to_string());
    }
    let len = match len7 {
        126 => {
            let ext = read_exact_conn(conn, 2)?;
            let n = u64::from(u16::from_be_bytes([ext[0], ext[1]]));
            if n < 126 {
                return Err("websocket: non-minimal 16-bit length encoding".to_string());
            }
            n
        }
        127 => {
            let ext = read_exact_conn(conn, 8)?;
            let n = u64::from_be_bytes(ext.try_into().unwrap());
            if n <= 0xFFFF {
                return Err("websocket: non-minimal 64-bit length encoding".to_string());
            }
            n
        }
        n => n,
    };
    if is_control && len > 125 {
        return Err(format!(
            "websocket: control frame payload {} exceeds 125 bytes",
            len
        ));
    }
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

/// `ws_recv(handle)` -> `ok(text)` / `ok(bytes)` / `ok(null)` at close / `err(msg)`.
/// Pings are answered automatically; fragments are reassembled.
///
/// NET-04: the reassembly state machine enforces a total-message cap (8 MiB,
/// same as the frame cap), rejects a new data frame while a fragmented
/// message is in progress, fails with close code 1007 on invalid UTF-8 in a
/// text message, and echoes the peer's close status code.
fn n_ws_recv(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "ws_recv";
    arity(WHO, &args, 1)?;
    let id = want_int(&args[0], WHO)?;
    let conn = ws_conn(id, WHO)?;
    let mut message: Option<Vec<u8>> = None;
    let mut opcode = 1u8;
    let send_close = |code: u16| {
        let mut payload = code.to_be_bytes().to_vec();
        if let Ok(frame) = build_ws_frame(8, &payload, ws_masks_frames(&conn)) {
            let mut s = write_half(&conn);
            let _ = s.write_all(&frame).and_then(|_| s.flush());
        }
        payload.clear();
    };
    loop {
        let (fin, op, payload) = match read_ws_frame(&conn) {
            Ok(f) => f,
            Err(e) => return err(e),
        };
        match op {
            1 | 2 => {
                if message.is_some() {
                    send_close(1002);
                    return err(
                        "websocket: new data frame while a fragmented message is in progress"
                            .to_string(),
                    );
                }
                if payload.len() > DEFAULT_BODY_BYTES {
                    send_close(1009);
                    return err("websocket: message exceeds the 8 MiB limit".to_string());
                }
                message = Some(payload);
                opcode = op;
            }
            0 => {
                // continuation of a fragmented message
                match message.as_mut() {
                    Some(m) => {
                        if m.len().saturating_add(payload.len()) > DEFAULT_BODY_BYTES {
                            send_close(1009);
                            return err("websocket: reassembled message exceeds the 8 MiB limit"
                                .to_string());
                        }
                        m.extend_from_slice(&payload);
                    }
                    None => {
                        send_close(1002);
                        return err("websocket: continuation without a start frame".to_string());
                    }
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
                // close: echo the peer's status code (if any) and report EOS
                let echo: &[u8] = if payload.len() >= 2 {
                    &payload[..2]
                } else {
                    &[]
                };
                let ack = build_ws_frame(8, echo, ws_masks_frames(&conn))?;
                let mut s = write_half(&conn);
                let _ = s.write_all(&ack).and_then(|_| s.flush());
                return ok(Value::Null);
            }
            other => return err(format!("websocket: unknown opcode {}", other)),
        }
        if fin {
            let data = message.take().unwrap_or_default();
            if opcode == 1 {
                return match String::from_utf8(data) {
                    Ok(text) => ok(str_val(text)),
                    Err(_) => {
                        send_close(1007);
                        err("websocket: invalid UTF-8 in text message (close 1007)".to_string())
                    }
                };
            }
            return ok(Value::Bytes(new_acyclic_ref(data)));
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

/// `udp_send_to(handle, "127.0.0.1:9000", data)` -> `ok(bytes_written)`.
/// Accepts both `string` (UTF-8 bytes) and raw `bytes`.
fn n_udp_send_to(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_send_to";
    arity(WHO, &args, 3)?;
    let id = want_int(&args[0], WHO)?;
    let addr = want_str(&args[1], WHO)?;
    let data: Vec<u8> = match &args[2] {
        Value::Bytes(b) => b.lock().unwrap().clone(),
        Value::Str(s) => s.as_bytes().to_vec(),
        other => {
            return Err(format!(
                "{} expects a string or bytes, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let sock = get_udp(id, WHO)?;
    match sock.send_to(&data, &addr) {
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
    let res = {
        let _blocked = crate::sched::enter_blocked();
        sock.recv_from(&mut buf)
    };
    match res {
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

/// `udp_recv_bytes(handle, max_bytes)` -> `ok([bytes, "sender-ip:port"])`.
/// Preserves exact datagram bytes without UTF-8 replacement.
fn n_udp_recv_bytes(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "udp_recv_bytes";
    arity(WHO, &args, 2)?;
    let id = want_int(&args[0], WHO)?;
    let max = want_int(&args[1], WHO)?;
    if max <= 0 || max > MAX_READ_BYTES {
        return Err(format!(
            "{}: max_bytes must be between 1 and {}",
            WHO, MAX_READ_BYTES
        ));
    }
    let sock = get_udp(id, WHO)?;
    let mut buf = vec![0u8; max as usize];
    let res = {
        let _blocked = crate::sched::enter_blocked();
        sock.recv_from(&mut buf)
    };
    match res {
        Ok((n, sender)) => {
            buf.truncate(n);
            ok(collections::construct(
                "list",
                vec![
                    Value::Bytes(new_acyclic_ref(buf)),
                    str_val(sender.to_string()),
                ],
            )?)
        }
        Err(e) => err(io_msg(WHO, &e)),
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

#[derive(Clone, Copy)]
struct FetchDeadline {
    #[cfg(not(target_arch = "wasm32"))]
    deadline: Option<Instant>,
}

impl FetchDeadline {
    fn none() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self { deadline: None }
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self {}
        }
    }

    fn from_timeout_ms(timeout_ms: Option<u64>) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self {
                deadline: timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms)),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = timeout_ms;
            Self {}
        }
    }

    fn io_timeout(&self, default: Duration, who: &str) -> Result<Duration, String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(dl) = self.deadline else {
                return Ok(default);
            };
            let now = Instant::now();
            if now >= dl {
                return Err(format!("{}: timed out", who));
            }
            Ok(dl
                .saturating_duration_since(now)
                .max(Duration::from_millis(1)))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = who;
            Ok(default)
        }
    }

    fn check(&self, who: &str) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(dl) = self.deadline {
                if Instant::now() >= dl {
                    return Err(format!("{}: timed out", who));
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = who;
        Ok(())
    }
}

/// Read up to and including the blank line that ends an HTTP head.
/// Generic over the transport: a plain `TcpStream`, Unix stream, or TLS stream,
/// which share the `Read` surface the framing needs.
fn read_head_with_deadline<S: Read>(
    stream: S,
    deadline: FetchDeadline,
    who: &str,
) -> Result<Head, String> {
    read_head_from_deadline(stream, Vec::new(), deadline, who)
}

fn read_head_from_deadline<S: Read>(
    mut stream: S,
    mut buf: Vec<u8>,
    deadline: FetchDeadline,
    who: &str,
) -> Result<Head, String> {
    if buf.is_empty() {
        buf.reserve(4096);
    }
    let mut chunk = [0u8; 8192];
    let end = loop {
        deadline.check(who)?;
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

fn read_exact_body_with_deadline<S: Read>(
    mut stream: S,
    mut body: Vec<u8>,
    len: usize,
    deadline: FetchDeadline,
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
        deadline.check(who)?;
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

fn read_to_eof_with_deadline<S: Read>(
    mut stream: S,
    mut body: Vec<u8>,
    deadline: FetchDeadline,
    who: &str,
) -> Result<Vec<u8>, String> {
    let cap = max_body_bytes();
    if body.len() > cap {
        return Err(format!("{}: body exceeds the {} byte limit", who, cap));
    }
    let mut chunk = [0u8; 8192];
    loop {
        deadline.check(who)?;
        let n = stream.read(&mut chunk).map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Ok(body);
        }
        // NET-01: check the size *after* reading and before appending, so the
        // in-memory body never overshoots the cap by one read chunk.
        match body.len().checked_add(n) {
            Some(total) if total <= cap => body.extend_from_slice(&chunk[..n]),
            _ => return Err(format!("{}: body exceeds the {} byte limit", who, cap)),
        }
    }
}

/// Decode a `Transfer-Encoding: chunked` body.
fn read_chunked<S: Read>(stream: S, leftover: Vec<u8>, who: &str) -> Result<Vec<u8>, String> {
    read_chunked_ext(stream, leftover, who).map(|(b, _)| b)
}

fn read_chunked_with_deadline<S: Read>(
    stream: S,
    leftover: Vec<u8>,
    deadline: FetchDeadline,
    who: &str,
) -> Result<Vec<u8>, String> {
    read_chunked_ext_with_deadline(stream, leftover, deadline, who).map(|(b, _)| b)
}

/// Decode a `Transfer-Encoding: chunked` body and report whether extra
/// pipelined bytes were already buffered after the terminating chunk.
fn read_chunked_ext<S: Read>(
    stream: S,
    leftover: Vec<u8>,
    who: &str,
) -> Result<(Vec<u8>, bool), String> {
    read_chunked_ext_with_deadline(stream, leftover, FetchDeadline::none(), who)
}

fn read_chunked_ext_with_deadline<S: Read>(
    stream: S,
    leftover: Vec<u8>,
    deadline: FetchDeadline,
    who: &str,
) -> Result<(Vec<u8>, bool), String> {
    let cap = max_body_bytes();
    let mut reader = ChunkReader {
        stream,
        buf: leftover,
        pos: 0,
        deadline,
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

fn stream_exact_to_writer<S: Read, W: Write>(
    mut stream: S,
    leftover: &[u8],
    len: u64,
    writer: &mut W,
    deadline: FetchDeadline,
    who: &str,
    cap: u64,
) -> Result<u64, String> {
    if len > cap {
        return Err(format!(
            "{}: body of {} bytes exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
            who, len, cap
        ));
    }
    let mut written: u64 = 0;
    if !leftover.is_empty() {
        let take = (leftover.len() as u64).min(len) as usize;
        writer
            .write_all(&leftover[..take])
            .map_err(|e| format!("{}: write failed: {}", who, e))?;
        written += take as u64;
    }
    let mut buf = [0u8; 64 * 1024];
    while written < len {
        deadline.check(who)?;
        let want = ((len - written).min(buf.len() as u64)) as usize;
        let n = stream.read(&mut buf[..want]).map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Err(format!(
                "{}: connection closed mid-body ({} of {} bytes)",
                who, written, len
            ));
        }
        if written.checked_add(n as u64).is_none_or(|t| t > cap) {
            return Err(format!(
                "{}: body exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
                who, cap
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("{}: write failed: {}", who, e))?;
        written += n as u64;
    }
    Ok(written)
}

fn stream_to_eof_writer<S: Read, W: Write>(
    mut stream: S,
    leftover: &[u8],
    writer: &mut W,
    deadline: FetchDeadline,
    who: &str,
    cap: u64,
) -> Result<u64, String> {
    let mut written: u64 = 0;
    if !leftover.is_empty() {
        if leftover.len() as u64 > cap {
            return Err(format!(
                "{}: body exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
                who, cap
            ));
        }
        writer
            .write_all(leftover)
            .map_err(|e| format!("{}: write failed: {}", who, e))?;
        written += leftover.len() as u64;
    }
    let mut buf = [0u8; 64 * 1024];
    loop {
        deadline.check(who)?;
        let n = stream.read(&mut buf).map_err(|e| io_msg(who, &e))?;
        if n == 0 {
            return Ok(written);
        }
        if written.checked_add(n as u64).is_none_or(|t| t > cap) {
            return Err(format!(
                "{}: body exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
                who, cap
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("{}: write failed: {}", who, e))?;
        written += n as u64;
    }
}

fn stream_chunked_to_writer<S: Read, W: Write>(
    stream: S,
    leftover: Vec<u8>,
    writer: &mut W,
    deadline: FetchDeadline,
    who: &str,
    cap: u64,
) -> Result<u64, String> {
    let mut reader = ChunkReader {
        stream,
        buf: leftover,
        pos: 0,
        deadline,
        who,
    };
    let mut total: u64 = 0;
    loop {
        let size_line = reader.line()?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{}: bad chunk size '{}'", who, size_hex));
        }
        let mut rem = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("{}: invalid chunk size '{}'", who, size_hex))?;
        if rem == 0 {
            while !reader.line()?.is_empty() {}
            return Ok(total);
        }
        // Reject an over-limit chunk before writing any of its bytes.
        if total.checked_add(rem as u64).is_none_or(|t| t > cap) {
            return Err(format!(
                "{}: body exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
                who, cap
            ));
        }
        while rem > 0 {
            if reader.pos >= reader.buf.len() {
                reader.buf.clear();
                reader.pos = 0;
                reader.fill()?;
            }
            let avail = reader.buf.len() - reader.pos;
            let take = avail.min(rem);
            if total.checked_add(take as u64).is_none_or(|t| t > cap) {
                return Err(format!(
                    "{}: body exceeds the {} byte download limit; raise opts['max_download_bytes'] to allow it",
                    who, cap
                ));
            }
            writer
                .write_all(&reader.buf[reader.pos..reader.pos + take])
                .map_err(|e| format!("{}: write failed: {}", who, e))?;
            reader.pos += take;
            rem -= take;
            total += take as u64;
            reader.compact();
        }
        if !reader.line()?.is_empty() {
            return Err(format!("{}: bad chunk framing after data", who));
        }
    }
}

struct ChunkReader<'a, S: Read> {
    stream: S,
    buf: Vec<u8>,
    pos: usize,
    deadline: FetchDeadline,
    who: &'a str,
}

impl<S: Read> ChunkReader<'_, S> {
    fn fill(&mut self) -> Result<(), String> {
        self.deadline.check(self.who)?;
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
        Some(&conn.timeout_ms),
    ) {
        Ok((v, trailing)) => {
            if !trailing.is_empty() {
                conn.pending.lock().unwrap().extend_from_slice(&trailing);
            }
            ok(v)
        }
        Err(e) => err(e),
    }
}

#[cfg(test)]
fn read_request(stream: &mut ConnStream, ahead: Vec<u8>) -> Result<Value, String> {
    let mut buf = ahead;
    read_request_with_buf(stream, &mut buf, None, None).map(|(v, _)| v)
}

fn read_request_with_buf(
    stream: &mut ConnStream,
    buf: &mut Vec<u8>,
    peer_cached: Option<&OnceLock<ThinArcStr>>,
    timeout_cached: Option<&AtomicI64>,
) -> Result<(Value, Vec<u8>), String> {
    const WHO: &str = "http_read_request";
    // A-16: bound the header phase unless the program set its own timeout.
    ensure_io_timeout_cached(&*stream, timeout_cached)?;
    // NET-06: one absolute deadline covers head + body (slowloris guard).
    let request_dl = request_deadline(timeout_cached);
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
        deadline_exceeded(WHO, request_dl)?;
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
        deadline_exceeded(WHO, request_dl)?;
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
    let mut te_seen = false;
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
            // NET-06: duplicate Transfer-Encoding is a request-smuggling
            // primitive; reject it and any coding other than `chunked`.
            if kname == "transfer-encoding" {
                if te_seen {
                    return Err(format!("{}: duplicate transfer-encoding header", WHO));
                }
                te_seen = true;
                if !val_trimmed.eq_ignore_ascii_case("chunked") {
                    return Err(format!(
                        "{}: unsupported transfer-encoding '{}' (only chunked is accepted)",
                        WHO, val_trimmed
                    ));
                }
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
    let (body_str, body_bytes_vec, pipelined, trailing) = if is_chunked {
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
        (bs, b, pip, Vec::new())
    } else {
        let len = if let Some(n) = content_len_parsed {
            n
        } else if let Some(bad) = content_len_bad {
            return Err(format!("{}: bad content-length '{}'", WHO, bad));
        } else {
            0
        };
        if len == 0 {
            let pip = !leftover.is_empty();
            let trail = if pip { leftover.to_vec() } else { Vec::new() };
            (ThinArcStr::empty(), Vec::new(), pip, trail)
        } else {
            let cap = max_body_bytes();
            if len > cap {
                return Err(format!(
                    "{}: body of {} bytes exceeds the {} byte limit",
                    WHO, len, cap
                ));
            }
            let has_trailing = leftover.len() > len;
            let trail = if has_trailing {
                leftover[len..].to_vec()
            } else {
                Vec::new()
            };
            let mut body = Vec::with_capacity(len);
            let copy_now = leftover.len().min(len);
            body.extend_from_slice(&leftover[..copy_now]);
            while body.len() < len {
                deadline_exceeded(WHO, request_dl)?;
                let n = stream.read(&mut chunk).map_err(|e| io_msg(WHO, &e))?;
                if n == 0 {
                    return Err(format!(
                        "{}: connection closed mid-body ({} of {} bytes)",
                        WHO,
                        body.len(),
                        len
                    ));
                }
                deadline_exceeded(WHO, request_dl)?;
                let need = len - body.len();
                body.extend_from_slice(&chunk[..n.min(need)]);
            }
            let bs = ThinArcStr::from(String::from_utf8_lossy(&body).as_ref());
            (bs, body, has_trailing, trail)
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
            Value::Bytes(new_acyclic_ref(body_bytes_vec)),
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
    Ok((
        Value::Map(new_ref(collections::MapData::from_entries(entries))),
        trailing,
    ))
}

fn reason_phrase(status: i64) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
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
        416 => "Range Not Satisfiable",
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
    // NET-08: a new response on this connection starts a fresh chunk stream.
    stream.chunked_terminated.store(false, Ordering::Release);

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
            for (k, val) in guard.iter_entries() {
                let name_owned;
                let name = match k {
                    collections::seq::MapKeyRef::Str(ks) => ks.as_str(),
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
        ConnStream::Plain(p) => (&**p).write_all(out),
        #[allow(unreachable_patterns)]
        _ => s.write_all(out).and_then(|_| s.flush()),
    };
    match res {
        Ok(()) => ok(Value::Int(out.len() as i64)),
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// NET-08: encode one HTTP/1.1 chunked-transfer frame. Rejects a payload above
/// `max_chunk` bytes and emits the terminating `0\r\n\r\n` when `is_final`.
fn encode_chunk_frame(payload: &[u8], is_final: bool, max_chunk: usize) -> Result<Vec<u8>, String> {
    if payload.len() > max_chunk {
        return Err(format!(
            "http_write_response_chunk: chunk payload of {} bytes exceeds the {} byte limit",
            payload.len(),
            max_chunk
        ));
    }
    let mut out = Vec::with_capacity(payload.len() + 24);
    if !payload.is_empty() {
        out.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\r\n");
    }
    if is_final {
        out.extend_from_slice(b"0\r\n\r\n");
    }
    Ok(out)
}

/// `http_write_response_chunk(conn, bytes, final: bool)` -> `ok(bytes_written)`.
///
/// Emits HTTP/1.1 chunked transfer framing (`<hex-len>\r\n<payload>\r\n`, and
/// `0\r\n\r\n` when `final` is `true`). Pair with `http_write_response(conn,
/// status, map("transfer-encoding", "chunked"), null, keep_alive)` or the
/// `http_stream` / `stream_response` helpers in `stdlib/http.matrix` and
/// `stdlib/web.matrix`.
///
/// NET-08: per-connection state rejects any write after the terminating chunk
/// (so trailing bytes cannot corrupt a keep-alive connection or split a
/// response), and a single chunk payload is capped at `max_body_bytes()`.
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
    if stream.chunked_terminated.load(Ordering::Acquire) {
        return err(format!(
            "{}: cannot write after the terminating chunk; the chunked response is already complete",
            WHO
        ));
    }
    let out = match encode_chunk_frame(&payload, is_final, max_body_bytes()) {
        Ok(out) => out,
        Err(msg) => return err(msg),
    };
    if out.is_empty() {
        return ok(Value::Int(0));
    }
    let mut s = stream.stream.lock().unwrap();
    match s.write_all(&out).and_then(|_| s.flush()) {
        Ok(()) => {
            if is_final {
                stream.chunked_terminated.store(true, Ordering::Release);
            }
            ok(Value::Int(out.len() as i64))
        }
        Err(e) => err(io_msg(WHO, &e)),
    }
}

/// `http_fetch(method, url, headers?, body?, opts?)` -> `ok(response)` where
/// the response map has `status` (int), `headers` (map with lowercase keys),
/// `body` (string), and `body_bytes` (bytes). When `opts["out_file"]` is set,
/// the response body streams straight to disk (`body == ""`, `body_bytes == bytes()`,
/// plus `bytes_written` and `out_file`).
///
/// Follows HTTP 301/302/303/307/308 redirects by default (up to 10 hops).
/// Optional `opts` map supports `"follow_redirects"` (bool, default `true`),
/// `"max_redirects"` (int, 0..=20, default 10), `"ca_cert"` (path to PEM/DER
/// root cert), `"ca_pem"` (PEM string), `"timeout_ms"` (int > 0),
/// `"unix_socket"` (path to Unix domain socket for `http://` URLs),
/// `"out_file"` (file path to stream response body to disk), and
/// `"max_download_bytes"` (int > 0, upper bound for an `out_file` download,
/// default 1 GiB; the in-memory `net.max_body` limit still applies when
/// `out_file` is not used).
pub(crate) fn n_http_fetch(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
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
    let fetch_opts = parse_http_fetch_opts(args.get(4), WHO)?;
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(format!("{}: invalid method '{}'", WHO, method));
    }
    if let Some(ref path) = fetch_opts.out_file {
        if crate::stdlib::fs_policy::policy().deny_filesystem {
            return Err(format!(
                "{}: opts['out_file'] is denied by security.deny_filesystem",
                WHO
            ));
        }
        if let Err(msg) = super::file::check_reserved_windows_device(path, WHO) {
            return err(msg);
        }
    }
    let out_file = fetch_opts.out_file.clone();
    let res = {
        let _blocked = crate::sched::enter_blocked();
        fetch_with_opts_redirects(&method, &url, &headers, &body, &fetch_opts)
    };
    match res {
        Ok(fetched) => {
            let mut pairs = vec![
                ("status".to_string(), Value::Int(fetched.status as i64)),
                ("headers".to_string(), headers_value(&fetched.headers)?),
                (
                    "body".to_string(),
                    str_val(String::from_utf8_lossy(&fetched.body_bytes).into_owned()),
                ),
                (
                    "body_bytes".to_string(),
                    Value::Bytes(new_acyclic_ref(fetched.body_bytes)),
                ),
            ];
            if let Some(path) = out_file {
                pairs.push((
                    "bytes_written".to_string(),
                    Value::Int(fetched.bytes_written as i64),
                ));
                pairs.push(("out_file".to_string(), str_val(path)));
            }
            ok(make_map(pairs)?)
        }
        Err(e) => err(e),
    }
}

const DEFAULT_MAX_REDIRECTS: usize = 10;

struct HttpFetchOpts {
    tls: Option<TlsClientOpts>,
    max_redirects: usize,
    timeout_ms: Option<u64>,
    unix_socket: Option<String>,
    out_file: Option<String>,
    max_download_bytes: u64,
}

fn parse_http_fetch_opts(opts: Option<&Value>, who: &str) -> Result<HttpFetchOpts, String> {
    let Some(v) = opts else {
        return Ok(HttpFetchOpts {
            tls: None,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout_ms: None,
            unix_socket: None,
            out_file: None,
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
        });
    };
    match v {
        Value::Null => Ok(HttpFetchOpts {
            tls: None,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout_ms: None,
            unix_socket: None,
            out_file: None,
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
        }),
        Value::Map(m) => {
            let guard = m.lock().unwrap();
            let mut tls_opts = TlsClientOpts::default();
            let mut follow_redirects: Option<bool> = None;
            let mut max_redirects: Option<usize> = None;
            let mut timeout_ms: Option<u64> = None;
            let mut unix_socket: Option<String> = None;
            let mut out_file: Option<String> = None;
            let mut max_download_bytes: u64 = DEFAULT_MAX_DOWNLOAD_BYTES;
            for (k, val) in guard.iter_entries() {
                let key = k.display();
                if apply_tls_opt(key.as_str(), val, &mut tls_opts, who)? {
                    continue;
                }
                match key.as_str() {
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
                    "timeout_ms" => match val {
                        Value::Null => {}
                        Value::Int(ms) if *ms > 0 => timeout_ms = Some(*ms as u64),
                        Value::Int(ms) => {
                            return Err(format!(
                                "{}: opts['timeout_ms'] must be > 0, got {}",
                                who, ms
                            ))
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['timeout_ms'] must be an int, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "unix_socket" => match val {
                        Value::Null => {}
                        Value::Str(s) => {
                            if s.trim().is_empty() {
                                return Err(format!(
                                    "{}: opts['unix_socket'] cannot be empty",
                                    who
                                ));
                            }
                            unix_socket = Some(s.to_string());
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['unix_socket'] must be a string path, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "out_file" => match val {
                        Value::Null => {}
                        Value::Str(s) => {
                            if s.trim().is_empty() {
                                return Err(format!("{}: opts['out_file'] cannot be empty", who));
                            }
                            out_file = Some(s.to_string());
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['out_file'] must be a string path, found {}",
                                who,
                                type_name(other)
                            ))
                        }
                    },
                    "max_download_bytes" => match val {
                        Value::Null => {}
                        Value::Int(n) if *n > 0 && (*n as u64) <= MAX_DOWNLOAD_BYTES_CEILING => {
                            max_download_bytes = *n as u64;
                        }
                        Value::Int(n) => {
                            return Err(format!(
                                "{}: opts['max_download_bytes'] must be between 1 and {}, got {}",
                                who, MAX_DOWNLOAD_BYTES_CEILING, n
                            ))
                        }
                        other => {
                            return Err(format!(
                                "{}: opts['max_download_bytes'] must be an int, found {}",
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
            let tls = if tls_opts.is_default() {
                None
            } else {
                Some(tls_opts)
            };
            let hops = match (follow_redirects, max_redirects) {
                (Some(false), _) => 0,
                (_, Some(n)) => n,
                _ => DEFAULT_MAX_REDIRECTS,
            };
            Ok(HttpFetchOpts {
                tls,
                max_redirects: hops,
                timeout_ms,
                unix_socket,
                out_file,
                max_download_bytes,
            })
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

struct FetchOutput {
    status: u16,
    headers: Vec<(String, String)>,
    body_bytes: Vec<u8>,
    bytes_written: u64,
}

fn fetch_with_opts_redirects(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    opts: &HttpFetchOpts,
) -> Result<FetchOutput, String> {
    const WHO: &str = "http_fetch";
    let deadline = FetchDeadline::from_timeout_ms(opts.timeout_ms);
    let mut cur_method = method.to_string();
    let mut cur_url = url.to_string();
    let mut cur_headers = headers.to_vec();
    let mut cur_body = body.to_vec();
    for hop in 0..=opts.max_redirects {
        deadline.check(WHO)?;
        let suppress_out_file_on_redirect = opts.max_redirects > 0;
        let fetched = fetch_once_ext(
            &cur_method,
            &cur_url,
            &cur_headers,
            &cur_body,
            opts.tls.as_ref(),
            opts.unix_socket.as_deref(),
            opts.out_file.as_deref(),
            suppress_out_file_on_redirect,
            opts.max_download_bytes,
            deadline,
        )?;
        let is_redirect = matches!(fetched.status, 301 | 302 | 303 | 307 | 308);
        if !is_redirect || opts.max_redirects == 0 {
            return Ok(fetched);
        }
        let loc = fetched
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.as_str());
        let Some(location) = loc else {
            return Ok(fetched);
        };
        if hop == opts.max_redirects {
            return Err(format!(
                "{}: too many redirects (exceeded max_redirects={})",
                WHO, opts.max_redirects
            ));
        }
        let next_url = resolve_redirect_url(&cur_url, location)?;
        if url_origin(&cur_url) != url_origin(&next_url) {
            cur_headers.retain(|(k, _)| {
                !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
            });
        }
        if fetched.status == 303
            || (matches!(fetched.status, 301 | 302) && cur_method != "GET" && cur_method != "HEAD")
        {
            cur_method = "GET".to_string();
            cur_body.clear();
        }
        cur_url = next_url;
    }
    Err(format!(
        "{}: too many redirects (exceeded max_redirects={})",
        WHO, opts.max_redirects
    ))
}

pub(crate) fn fetch_bytes_redirects(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
    max_redirects: usize,
) -> Result<HttpBytesResponse, String> {
    let opts = HttpFetchOpts {
        tls: tls_opts.cloned(),
        max_redirects,
        timeout_ms: None,
        unix_socket: None,
        out_file: None,
        max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
    };
    let fetched = fetch_with_opts_redirects(method, url, headers, body, &opts)?;
    Ok((fetched.status, fetched.headers, fetched.body_bytes))
}

#[allow(dead_code)]
pub(crate) fn fetch_bytes_once(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
) -> Result<HttpBytesResponse, String> {
    let fetched = fetch_once_ext(
        method,
        url,
        headers,
        body,
        tls_opts,
        None,
        None,
        false,
        DEFAULT_MAX_DOWNLOAD_BYTES,
        FetchDeadline::none(),
    )?;
    Ok((fetched.status, fetched.headers, fetched.body_bytes))
}

#[allow(clippy::too_many_arguments)]
fn fetch_once_ext(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_opts: Option<&TlsClientOpts>,
    unix_socket: Option<&str>,
    out_file: Option<&str>,
    skip_out_file_on_redirect: bool,
    max_download_bytes: u64,
    deadline: FetchDeadline,
) -> Result<FetchOutput, String> {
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
    if unix_socket.is_some() && secure {
        return Err(format!(
            "{}: opts['unix_socket'] requires an http:// URL ('{}')",
            WHO, url
        ));
    }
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
    let (bare_host, port) = split_authority(authority).map_err(|e| format!("{}: {}", WHO, e))?;
    let addr = format!(
        "{}:{}",
        host_for_addr(&bare_host),
        port.unwrap_or(default_port)
    );

    // The TLS handshake needs the bare host name (SNI), not host:port.
    #[allow(unused_variables)]
    let host = bare_host.as_str();

    // Transports are boxed behind one Read+Write surface so the request
    // framing below is written once. I/O timeouts are set on the underlying
    // stream and survive the TLS handshake.
    type Conn = Box<dyn ReadWrite>;

    let mut stream: Conn = if let Some(sock_path) = unix_socket {
        let _ = (addr, tls_opts);
        #[cfg(unix)]
        {
            let io_to = deadline.io_timeout(FETCH_IO_TIMEOUT, WHO)?;
            let uds = std::os::unix::net::UnixStream::connect(sock_path)
                .map_err(|e| format!("{} unix '{}': {}", WHO, sock_path, e))?;
            let _ = uds.set_read_timeout(Some(io_to));
            let _ = uds.set_write_timeout(Some(io_to));
            Box::new(uds)
        }
        #[cfg(not(unix))]
        {
            let _ = sock_path;
            return Err(format!(
                "{}: opts['unix_socket'] is only supported on Unix platforms",
                WHO
            ));
        }
    } else if secure {
        #[cfg(feature = "tls")]
        {
            let connector = build_tls_connector(tls_opts, WHO)?;
            let connect_to = deadline.io_timeout(CONNECT_TIMEOUT, WHO)?;
            let tcp = connect_with_custom_timeout(&addr, connect_to)
                .map_err(|e| format!("{} '{}': {}", WHO, url, e))?;
            let io_to = deadline.io_timeout(FETCH_IO_TIMEOUT, WHO)?;
            let _ = tcp.set_read_timeout(Some(io_to));
            let _ = tcp.set_write_timeout(Some(io_to));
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
        let connect_to = deadline.io_timeout(CONNECT_TIMEOUT, WHO)?;
        let tcp = connect_with_custom_timeout(&addr, connect_to)
            .map_err(|e| format!("{} '{}': {}", WHO, url, e))?;
        let io_to = deadline.io_timeout(FETCH_IO_TIMEOUT, WHO)?;
        let _ = tcp.set_read_timeout(Some(io_to));
        let _ = tcp.set_write_timeout(Some(io_to));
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
    deadline.check(WHO)?;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| io_msg(WHO, &e))?;
    if !body.is_empty() {
        deadline.check(WHO)?;
        stream.write_all(body).map_err(|e| io_msg(WHO, &e))?;
    }

    let head = read_head_with_deadline(&mut *stream, deadline, WHO)?;
    let mut parts = head.start_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let status: i64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|_| version.starts_with("HTTP/"))
        .ok_or_else(|| format!("{}: malformed status line '{}'", WHO, head.start_line))?;

    let is_followed_redirect =
        matches!(status, 301 | 302 | 303 | 307 | 308) && head.header("location").is_some();
    if is_followed_redirect && skip_out_file_on_redirect {
        // Do not create or stream into out_file for followed redirect hops (or exceeded-hop errors).
        return read_memory_response(&mut *stream, method, status as u16, head, deadline, WHO);
    }

    if let Some(path) = out_file {
        let no_body =
            method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
        // NET-01: streaming downloads bypass `max_body_bytes()` (they are meant
        // for large files), so enforce an explicit byte cap here — both on the
        // declared Content-Length (before creating/truncating the file) and on
        // every byte actually streamed. On failure the partial file is removed.
        if !no_body {
            if let Some(len) = head.header("content-length") {
                if let Ok(declared) = len.parse::<u64>() {
                    if declared > max_download_bytes {
                        return Err(format!(
                            "{}: download of {} bytes exceeds the {} byte limit; raise opts['max_download_bytes'] to allow it",
                            WHO, declared, max_download_bytes
                        ));
                    }
                }
            }
        }
        let mut file = std::fs::File::create(path)
            .map_err(|e| format!("{}: cannot create '{}': {}", WHO, path, e))?;
        let is_chunked = head
            .header("transfer-encoding")
            .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"));
        let declared_len = if no_body || is_chunked {
            None
        } else {
            match head.header("content-length") {
                Some(len) => Some(
                    len.parse::<u64>()
                        .map_err(|_| format!("{}: bad content-length '{}'", WHO, len))?,
                ),
                None => None,
            }
        };
        let leftover = head.leftover;
        let written_res: Result<u64, String> = if no_body {
            Ok(0)
        } else if is_chunked {
            stream_chunked_to_writer(
                &mut *stream,
                leftover,
                &mut file,
                deadline,
                WHO,
                max_download_bytes,
            )
        } else if let Some(len) = declared_len {
            stream_exact_to_writer(
                &mut *stream,
                &leftover,
                len,
                &mut file,
                deadline,
                WHO,
                max_download_bytes,
            )
        } else {
            stream_to_eof_writer(
                &mut *stream,
                &leftover,
                &mut file,
                deadline,
                WHO,
                max_download_bytes,
            )
        };
        let written = match written_res {
            Ok(w) => w,
            Err(e) => {
                // Close the handle first so the partial file can be removed on
                // every platform, then remove it: a failed or over-limit
                // download must not leave a truncated file behind.
                #[allow(clippy::drop_non_drop)]
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(e);
            }
        };
        file.flush()
            .map_err(|e| format!("{}: flush '{}' failed: {}", WHO, path, e))?;
        return Ok(FetchOutput {
            status: status as u16,
            headers: head.headers,
            body_bytes: Vec::new(),
            bytes_written: written,
        });
    }

    read_memory_response(&mut *stream, method, status as u16, head, deadline, WHO)
}

fn read_memory_response<S: Read + ?Sized>(
    stream: &mut S,
    method: &str,
    status: u16,
    head: Head,
    deadline: FetchDeadline,
    who: &str,
) -> Result<FetchOutput, String> {
    let status_i = status as i64;
    let no_body =
        method == "HEAD" || status_i == 204 || status_i == 304 || (100..200).contains(&status_i);
    let leftover = head.leftover.clone();
    let body_bytes = if no_body {
        Vec::new()
    } else if head
        .header("transfer-encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked_with_deadline(stream, leftover, deadline, who)?
    } else if let Some(len) = head.header("content-length") {
        let len = len
            .parse::<usize>()
            .map_err(|_| format!("{}: bad content-length '{}'", who, len))?;
        read_exact_body_with_deadline(stream, leftover, len, deadline, who)?
    } else {
        read_to_eof_with_deadline(stream, leftover, deadline, who)?
    };
    let bytes_written = body_bytes.len() as u64;
    Ok(FetchOutput {
        status,
        headers: head.headers,
        body_bytes,
        bytes_written,
    })
}

#[allow(dead_code)]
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
        (
            "body_bytes".to_string(),
            Value::Bytes(new_acyclic_ref(body_bytes)),
        ),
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

// ============================================================================
// Phase 1 (NET-01..NET-03): SO_REUSEPORT, Fused JSON & Multi-Reactor HTTP/1.1
// ============================================================================

#[cfg(unix)]
mod unix_sock {
    use std::ffi::c_void;

    pub const AF_INET: i32 = 2;
    #[cfg(target_os = "linux")]
    pub const AF_INET6: i32 = 10;
    #[cfg(target_os = "macos")]
    pub const AF_INET6: i32 = 30;
    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    pub const AF_INET6: i32 = 10;

    pub const SOCK_STREAM: i32 = 1;
    #[cfg(target_os = "linux")]
    pub const SOCK_NONBLOCK: i32 = 0x800;
    #[cfg(target_os = "linux")]
    pub const SOCK_CLOEXEC: i32 = 0x80000;

    #[cfg(target_os = "linux")]
    pub const SOL_SOCKET: i32 = 1;
    #[cfg(target_os = "linux")]
    pub const SO_REUSEADDR: i32 = 2;
    #[cfg(target_os = "linux")]
    pub const SO_REUSEPORT: i32 = 15;

    #[cfg(target_os = "macos")]
    pub const SOL_SOCKET: i32 = 0xffff;
    #[cfg(target_os = "macos")]
    pub const SO_REUSEADDR: i32 = 0x0004;
    #[cfg(target_os = "macos")]
    pub const SO_REUSEPORT: i32 = 0x0200;

    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    pub const SOL_SOCKET: i32 = 1;
    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    pub const SO_REUSEADDR: i32 = 2;
    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    pub const SO_REUSEPORT: i32 = 15;

    #[cfg(target_os = "linux")]
    pub const IPPROTO_TCP: i32 = 6;
    #[cfg(target_os = "linux")]
    pub const TCP_NODELAY: i32 = 1;

    #[cfg(target_os = "linux")]
    pub const MSG_NOSIGNAL: i32 = 0x4000;

    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn {
        pub sin_family: u16,
        pub sin_port: u16,
        pub sin_addr: u32,
        pub sin_zero: [u8; 8],
    }

    #[cfg(target_os = "macos")]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn {
        pub sin_len: u8,
        pub sin_family: u8,
        pub sin_port: u16,
        pub sin_addr: u32,
        pub sin_zero: [u8; 8],
    }

    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn {
        pub sin_family: u16,
        pub sin_port: u16,
        pub sin_addr: u32,
        pub sin_zero: [u8; 8],
    }

    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn6 {
        pub sin6_family: u16,
        pub sin6_port: u16,
        pub sin6_flowinfo: u32,
        pub sin6_addr: [u8; 16],
        pub sin6_scope_id: u32,
    }

    #[cfg(target_os = "macos")]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn6 {
        pub sin6_len: u8,
        pub sin6_family: u8,
        pub sin6_port: u16,
        pub sin6_flowinfo: u32,
        pub sin6_addr: [u8; 16],
        pub sin6_scope_id: u32,
    }

    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    #[allow(dead_code)]
    #[repr(C)]
    pub struct SockAddrIn6 {
        pub sin6_family: u16,
        pub sin6_port: u16,
        pub sin6_flowinfo: u32,
        pub sin6_addr: [u8; 16],
        pub sin6_scope_id: u32,
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(target_arch = "x86_64", repr(C, packed))]
    #[cfg_attr(not(target_arch = "x86_64"), repr(C))]
    #[derive(Clone, Copy)]
    pub struct EpollEvent {
        pub events: u32,
        pub data: u64,
    }

    #[cfg(target_os = "linux")]
    pub const EPOLLIN: u32 = 0x001;
    #[cfg(target_os = "linux")]
    pub const EPOLLOUT: u32 = 0x004;
    #[cfg(target_os = "linux")]
    pub const EPOLLERR: u32 = 0x008;
    #[cfg(target_os = "linux")]
    pub const EPOLLHUP: u32 = 0x010;
    #[cfg(target_os = "linux")]
    pub const EPOLLRDHUP: u32 = 0x2000;
    #[cfg(target_os = "linux")]
    pub const EPOLL_CTL_ADD: i32 = 1;
    #[cfg(target_os = "linux")]
    pub const EPOLL_CTL_DEL: i32 = 2;
    #[cfg(target_os = "linux")]
    pub const EPOLL_CTL_MOD: i32 = 3;
    #[cfg(target_os = "linux")]
    pub const EPOLL_CLOEXEC: i32 = 0x80000;

    #[cfg(target_os = "linux")]
    #[repr(C, align(8))]
    pub struct SockAddrStorage {
        pub ss_family: u16,
        pub __pad: [u8; 126],
    }

    extern "C" {
        pub fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        pub fn setsockopt(
            fd: i32,
            level: i32,
            optname: i32,
            optval: *const c_void,
            optlen: u32,
        ) -> i32;
        pub fn bind(fd: i32, addr: *const c_void, addrlen: u32) -> i32;
        pub fn listen(fd: i32, backlog: i32) -> i32;
        pub fn close(fd: i32) -> i32;
        #[cfg(target_os = "linux")]
        pub fn accept4(fd: i32, addr: *mut c_void, addrlen: *mut u32, flags: i32) -> i32;
        #[cfg(target_os = "linux")]
        pub fn recv(fd: i32, buf: *mut c_void, len: usize, flags: i32) -> isize;
        #[cfg(target_os = "linux")]
        pub fn send(fd: i32, buf: *const c_void, len: usize, flags: i32) -> isize;
        #[cfg(target_os = "linux")]
        pub fn epoll_create1(flags: i32) -> i32;
        #[cfg(target_os = "linux")]
        pub fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
        #[cfg(target_os = "linux")]
        pub fn epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout: i32) -> i32;
    }
}

#[cfg(unix)]
fn bind_socket_addr_unix(
    sa: SocketAddr,
    reuse_port: bool,
    backlog: i32,
    nonblock: bool,
) -> std::io::Result<(TcpListener, bool)> {
    use std::ffi::c_void;
    use std::os::unix::io::FromRawFd;

    let domain = match sa {
        SocketAddr::V4(_) => unix_sock::AF_INET,
        SocketAddr::V6(_) => unix_sock::AF_INET6,
    };
    #[cfg(target_os = "linux")]
    let sock_ty = unix_sock::SOCK_STREAM
        | unix_sock::SOCK_CLOEXEC
        | if nonblock {
            unix_sock::SOCK_NONBLOCK
        } else {
            0
        };
    #[cfg(not(target_os = "linux"))]
    let sock_ty = unix_sock::SOCK_STREAM;

    // SAFETY: Standard POSIX `socket(2)` call with valid AF_INET/AF_INET6 + SOCK_STREAM flags.
    let fd = unsafe { unix_sock::socket(domain, sock_ty, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let one: i32 = 1;
    // SAFETY: `fd` is a valid open socket descriptor and `&one` points to a 4-byte `i32`.
    let _ = unsafe {
        unix_sock::setsockopt(
            fd,
            unix_sock::SOL_SOCKET,
            unix_sock::SO_REUSEADDR,
            &one as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
    let mut actual_reuse_port = false;
    if reuse_port && sa.port() != 0 {
        // SAFETY: `fd` is a valid open socket descriptor and `&one` points to a 4-byte `i32`.
        let rc = unsafe {
            unix_sock::setsockopt(
                fd,
                unix_sock::SOL_SOCKET,
                unix_sock::SO_REUSEPORT,
                &one as *const i32 as *const c_void,
                std::mem::size_of::<i32>() as u32,
            )
        };
        if rc == 0 {
            actual_reuse_port = true;
        }
    }
    let bind_rc = match sa {
        SocketAddr::V4(v4) => {
            #[cfg(target_os = "macos")]
            let raw = unix_sock::SockAddrIn {
                sin_len: std::mem::size_of::<unix_sock::SockAddrIn>() as u8,
                sin_family: unix_sock::AF_INET as u8,
                sin_port: v4.port().to_be(),
                sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                sin_zero: [0; 8],
            };
            #[cfg(not(target_os = "macos"))]
            let raw = unix_sock::SockAddrIn {
                sin_family: unix_sock::AF_INET as u16,
                sin_port: v4.port().to_be(),
                sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                sin_zero: [0; 8],
            };
            // SAFETY: `raw` is a properly initialized `sockaddr_in` matching `AF_INET`.
            unsafe {
                unix_sock::bind(
                    fd,
                    &raw as *const unix_sock::SockAddrIn as *const c_void,
                    std::mem::size_of::<unix_sock::SockAddrIn>() as u32,
                )
            }
        }
        SocketAddr::V6(v6) => {
            #[cfg(target_os = "macos")]
            let raw = unix_sock::SockAddrIn6 {
                sin6_len: std::mem::size_of::<unix_sock::SockAddrIn6>() as u8,
                sin6_family: unix_sock::AF_INET6 as u8,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: v6.ip().octets(),
                sin6_scope_id: v6.scope_id(),
            };
            #[cfg(not(target_os = "macos"))]
            let raw = unix_sock::SockAddrIn6 {
                sin6_family: unix_sock::AF_INET6 as u16,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: v6.ip().octets(),
                sin6_scope_id: v6.scope_id(),
            };
            // SAFETY: `raw` is a properly initialized `sockaddr_in6` matching `AF_INET6`.
            unsafe {
                unix_sock::bind(
                    fd,
                    &raw as *const unix_sock::SockAddrIn6 as *const c_void,
                    std::mem::size_of::<unix_sock::SockAddrIn6>() as u32,
                )
            }
        }
    };
    if bind_rc != 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: closing the socket we created on bind failure.
        unsafe { unix_sock::close(fd) };
        return Err(err);
    }
    // SAFETY: `fd` is a bound TCP socket; `backlog` is clamped to `[16, 65535]`.
    if unsafe { unix_sock::listen(fd, backlog) } != 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: closing the socket we created on listen failure.
        unsafe { unix_sock::close(fd) };
        return Err(err);
    }
    // SAFETY: `fd` is an exclusively owned listening TCP socket descriptor.
    let listener = unsafe { TcpListener::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    if nonblock {
        let _ = listener.set_nonblocking(true);
    }
    Ok((listener, actual_reuse_port))
}

fn bind_tcp_listener_with_opts(
    addr: &str,
    reuse_port: bool,
    backlog: i32,
) -> std::io::Result<(TcpListener, bool)> {
    #[cfg(unix)]
    {
        let mut last_err = None;
        for sa in addr.to_socket_addrs()? {
            match bind_socket_addr_unix(sa, reuse_port, backlog, false) {
                Ok(pair) => return Ok(pair),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no socket address resolved",
            )
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = (reuse_port, backlog);
        TcpListener::bind(addr).map(|l| (l, false))
    }
}

/// Fused JSON HTTP response writer (`NET-03`):
/// `http_respond_json(conn, status, headers, value[, keep_alive]) -> ok(bytes)`.
/// Serializes `value` directly into a reusable byte buffer and writes HTTP/1.1
/// headers + JSON body without an intermediate `ThinArcStr` allocation.
fn n_http_respond_json(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "http_respond_json";
    if !(4..=5).contains(&args.len()) {
        return Err(format!(
            "{} expects 4 or 5 arguments, got {}",
            WHO,
            args.len()
        ));
    }
    let keep_alive = matches!(args.get(4), Some(Value::Bool(true)));
    let id = want_int(&args[0], WHO)?;
    let status = want_int(&args[1], WHO)?;
    if !(100..=999).contains(&status) {
        return Err(format!("{}: status {} is out of range", WHO, status));
    }
    let stream = get_stream(id, WHO)?;
    // NET-08: a new response on this connection starts a fresh chunk stream.
    stream.chunked_terminated.store(false, Ordering::Release);

    thread_local! {
        static TL_JSON_BODY: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut fallback_body = Vec::new();
    TL_JSON_BODY.with(|cell| {
        let mut borrowed = cell.try_borrow_mut();
        let body_buf: &mut Vec<u8> = match &mut borrowed {
            Ok(v) => v,
            Err(_) => &mut fallback_body,
        };
        body_buf.clear();
        super::json_append_bytes(&args[3], body_buf)?;

        let mut buf_guard = BufGuard::take(&stream.write_buf);
        let out = &mut buf_guard.buf;
        http_reactor::write_http_head_and_body(
            out,
            status,
            &args[2],
            body_buf.as_slice(),
            b"application/json; charset=utf-8",
            keep_alive,
        )?;
        let mut s = stream.stream.lock().unwrap();
        let res = match &mut *s {
            ConnStream::Plain(p) => (&**p).write_all(out),
            #[allow(unreachable_patterns)]
            _ => s.write_all(out).and_then(|_| s.flush()),
        };
        if body_buf.capacity() > CONN_BUF_SHRINK_CAP {
            *body_buf = Vec::with_capacity(CONN_BUF_INIT_CAP);
        }
        match res {
            Ok(()) => ok(Value::Int(out.len() as i64)),
            Err(e) => err(io_msg(WHO, &e)),
        }
    })
}

/// Pooled fast constructor backing `http_text(status, body)` (`NET-03`).
/// Reuses thread-local response & headers maps when `Arc::strong_count == 1`,
/// eliminating 2 `Arc::new` + 2 GC registrations per HTTP response while
/// remaining 100% semantically identical if user code mutates or retains the map.
/// Fast AOT helper for `__http_text(status, str_body)` using thread-local body
/// caching to avoid per-request heap allocation for repeated static text bodies.
pub(crate) fn fast_http_text_str(status: i64, body: &str) -> Value {
    let s = http_reactor::intern_tl_text_body(body);
    http_reactor::make_pooled_response(status, true, Value::Str(s))
}

/// Fast AOT helper for `__http_text(status, body)` avoiding `args_vec` allocation.
pub(crate) fn fast_http_text(status: i64, body: Value) -> Value {
    let body_val = match body {
        Value::Str(s) => Value::Str(s),
        Value::Bytes(b) => Value::Bytes(b),
        other => Value::Str(ThinArcStr::from(display_value(&other))),
    };
    http_reactor::make_pooled_response(status, true, body_val)
}

/// Fast AOT helper for `__http_json(status, value)` avoiding `args_vec` allocation and map cloning.
pub(crate) fn fast_http_json(status: i64, val: &Value) -> Result<Value, String> {
    let json = super::json_write_arc(val)?;
    Ok(http_reactor::make_pooled_response(
        status,
        false,
        Value::Str(json),
    ))
}

fn n_http_text_fast(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("__http_text", &args, 2)?;
    let status = want_int(&args[0], "__http_text")?;
    Ok(http_reactor::make_pooled_response(
        status,
        true,
        args[1].clone(),
    ))
}

/// Pooled fast constructor backing `http_json(status, value)` (`NET-03`).
fn n_http_json_fast(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arity("__http_json", &args, 2)?;
    let status = want_int(&args[0], "__http_json")?;
    let body = Value::Str(super::json_write_arc(&args[1])?);
    Ok(http_reactor::make_pooled_response(status, false, body))
}

/// `__http_serve_reactor(listener, routes, middleware, fallback_dispatch, opts, max_connections)`
fn n_http_serve_reactor(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "__http_serve_reactor";
    arity(WHO, &args, 6)?;
    let listener_id = want_int(&args[0], WHO)?;
    let max_connections = want_int(&args[5], WHO)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (listener_id, max_connections);
        Err("http reactor is not supported on wasm32".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let state = match lookup(listener_id) {
            Some(Sock::Listener(st)) => st,
            _ => {
                return Err(format!(
                    "{}: handle {} is not a plain TCP listener",
                    WHO, listener_id
                ))
            }
        };
        let invoker = super::eventloop::current_invoker()?;
        let accepted = http_reactor::serve_reactor(
            listener_id,
            state,
            &args[1],
            &args[2],
            &args[3],
            &args[4],
            max_connections,
            invoker,
        )?;
        Ok(Value::Int(accepted as i64))
    }
}

/// Trim worker-local HTTP reactor response map/string pool caches (`P6-4`).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn trim_net_scratch_bufs() {
    http_reactor::trim_resp_pool();
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
mod http_reactor {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use crate::value::collections::FxHashMap;
    use crate::value::collections::{KeyStr, MapData};
    use crate::value::Ref;
    use std::cell::RefCell;
    #[cfg(not(target_arch = "wasm32"))]
    use std::sync::atomic::AtomicUsize;

    struct RespPool {
        resp_map: Option<Ref<MapData>>,
        hdr_map: Option<Ref<MapData>>,
        /// Thread-local `content-type` strings so worker threads never bounce a
        /// global `OnceLock` `ThinArcStr` refcount across cores.
        ct_text: Option<ThinArcStr>,
        ct_json: Option<ThinArcStr>,
        /// Thread-local last static text body (`<= 256 B`) to avoid heap
        /// reallocating identical short text responses (`"Hello, World!"`, `"ok"`).
        last_text_body: Option<ThinArcStr>,
    }

    thread_local! {
        static TL_RESP_POOL: RefCell<RespPool> = const {
            RefCell::new(RespPool {
                resp_map: None,
                hdr_map: None,
                ct_text: None,
                ct_json: None,
                last_text_body: None,
            })
        };
    }

    pub(super) fn trim_resp_pool() {
        let _ = TL_RESP_POOL.try_with(|cell| {
            if let Ok(mut pool) = cell.try_borrow_mut() {
                pool.resp_map = None;
                pool.hdr_map = None;
                pool.ct_text = None;
                pool.ct_json = None;
                pool.last_text_body = None;
            }
        });
    }

    pub(super) fn intern_tl_text_body(body: &str) -> ThinArcStr {
        if body.len() <= 7 || body.len() > 256 {
            return ThinArcStr::from(body);
        }
        TL_RESP_POOL.with(|cell| {
            let Ok(mut pool) = cell.try_borrow_mut() else {
                return ThinArcStr::from(body);
            };
            if let Some(ref prev) = pool.last_text_body {
                if prev.as_bytes() == body.as_bytes() {
                    return prev.clone();
                }
            }
            let fresh = ThinArcStr::from(body);
            pool.last_text_body = Some(fresh.clone());
            fresh
        })
    }

    struct CachedKeys {
        k_mark: MapKey,
        k_status: MapKey,
        k_headers: MapKey,
        k_body: MapKey,
        k_ct: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_method: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_path: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_query: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_raw_query: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_version: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_body_bytes: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_remote: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_pipelined: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        k_params: MapKey,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_host: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_conn: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_cl: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_ct: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_ua: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_accept: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        hdr_te: KeyStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        val_keep_alive: ThinArcStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        val_close: ThinArcStr,
        #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
        val_app_json: ThinArcStr,
    }

    fn cached_keys() -> &'static CachedKeys {
        static KEYS: OnceLock<CachedKeys> = OnceLock::new();
        KEYS.get_or_init(|| CachedKeys {
            k_mark: MapKey::Str(collections::intern_key("__http_response")),
            k_status: MapKey::Str(collections::intern_key("status")),
            k_headers: MapKey::Str(collections::intern_key("headers")),
            k_body: MapKey::Str(collections::intern_key("body")),
            k_ct: MapKey::Str(collections::intern_key("content-type")),
            k_method: MapKey::Str(collections::intern_key("method")),
            k_path: MapKey::Str(collections::intern_key("path")),
            k_query: MapKey::Str(collections::intern_key("query")),
            k_raw_query: MapKey::Str(collections::intern_key("raw_query")),
            k_version: MapKey::Str(collections::intern_key("version")),
            k_body_bytes: MapKey::Str(collections::intern_key("body_bytes")),
            k_remote: MapKey::Str(collections::intern_key("remote")),
            k_pipelined: MapKey::Str(collections::intern_key("pipelined")),
            k_params: MapKey::Str(collections::intern_key("params")),
            hdr_host: collections::intern_key("host"),
            hdr_conn: collections::intern_key("connection"),
            hdr_cl: collections::intern_key("content-length"),
            hdr_ct: collections::intern_key("content-type"),
            hdr_ua: collections::intern_key("user-agent"),
            hdr_accept: collections::intern_key("accept"),
            hdr_te: collections::intern_key("transfer-encoding"),
            val_keep_alive: ThinArcStr::from("keep-alive"),
            val_close: ThinArcStr::from("close"),
            val_app_json: ThinArcStr::from("application/json"),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn fast_header_key(name: &str, ck: &CachedKeys) -> KeyStr {
        match name.len() {
            4 if name.eq_ignore_ascii_case("host") => ck.hdr_host.clone(),
            6 if name.eq_ignore_ascii_case("accept") => ck.hdr_accept.clone(),
            10 if name.eq_ignore_ascii_case("connection") => ck.hdr_conn.clone(),
            10 if name.eq_ignore_ascii_case("user-agent") => ck.hdr_ua.clone(),
            12 if name.eq_ignore_ascii_case("content-type") => ck.hdr_ct.clone(),
            14 if name.eq_ignore_ascii_case("content-length") => ck.hdr_cl.clone(),
            17 if name.eq_ignore_ascii_case("transfer-encoding") => ck.hdr_te.clone(),
            _ => header_lower_interned(name),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn fast_header_val(val: &str, ck: &CachedKeys) -> ThinArcStr {
        match val {
            "keep-alive" | "Keep-Alive" => ck.val_keep_alive.clone(),
            "close" | "Close" => ck.val_close.clone(),
            "application/json" => ck.val_app_json.clone(),
            _ => ThinArcStr::from(val),
        }
    }

    pub(super) fn make_pooled_response(status: i64, is_text: bool, body: Value) -> Value {
        let ck = cached_keys();
        TL_RESP_POOL.with(|cell| {
            let Ok(mut pool) = cell.try_borrow_mut() else {
                let ct_val = Value::Str(if is_text {
                    ThinArcStr::from("text/plain; charset=utf-8")
                } else {
                    ThinArcStr::from("application/json; charset=utf-8")
                });
                let hdr = collections::seq::make_map_ref(vec![(ck.k_ct.clone(), ct_val)]);
                return Value::Map(new_ref(MapData::from_entries(vec![
                    (ck.k_mark.clone(), Value::Bool(true)),
                    (ck.k_status.clone(), Value::Int(status)),
                    (ck.k_headers.clone(), Value::Map(hdr)),
                    (ck.k_body.clone(), body),
                ])));
            };
            let ct_arc = if is_text {
                pool.ct_text
                    .get_or_insert_with(|| ThinArcStr::from("text/plain; charset=utf-8"))
                    .clone()
            } else {
                pool.ct_json
                    .get_or_insert_with(|| ThinArcStr::from("application/json; charset=utf-8"))
                    .clone()
            };
            let ct_val = Value::Str(ct_arc);
            let hdr_ref = match pool.hdr_map.as_ref() {
                Some(h) if Arc::strong_count(h) == 1 => {
                    let mut g = h.lock().unwrap();
                    if g.len() == 1 && g.key_eq_at(0, &ck.k_ct) {
                        let same_ct = matches!(
                            (g.get_value_at(0), &ct_val),
                            (Some(Value::Str(a)), Value::Str(b)) if a.as_bytes() == b.as_bytes()
                        );
                        if !same_ct {
                            if let Some(slot) = g.get_value_at_mut(0) {
                                *slot = ct_val;
                            }
                        }
                    } else {
                        g.reset_from_entries(vec![(ck.k_ct.clone(), ct_val)]);
                    }
                    h.clone()
                }
                _ => {
                    let fresh = collections::seq::make_map_ref(vec![(ck.k_ct.clone(), ct_val)]);
                    pool.hdr_map = Some(fresh.clone());
                    fresh
                }
            };
            let resp_ref = match pool.resp_map.as_ref() {
                Some(r) if Arc::strong_count(r) == 1 => {
                    let mut g = r.lock().unwrap();
                    if g.len() == 4
                        && g.key_eq_at(0, &ck.k_mark)
                        && g.key_eq_at(1, &ck.k_status)
                        && g.key_eq_at(2, &ck.k_headers)
                        && g.key_eq_at(3, &ck.k_body)
                    {
                        if let Some(slot) = g.get_value_at_mut(1) {
                            *slot = Value::Int(status);
                        }
                        let same_hdr = matches!(
                            g.get_value_at(2),
                            Some(Value::Map(existing)) if Arc::ptr_eq(existing, &hdr_ref)
                        );
                        if !same_hdr {
                            if let Some(slot) = g.get_value_at_mut(2) {
                                *slot = Value::Map(hdr_ref);
                            }
                        }
                        if let Some(slot) = g.get_value_at_mut(3) {
                            *slot = body;
                        }
                    } else {
                        g.reset_from_entries(vec![
                            (ck.k_mark.clone(), Value::Bool(true)),
                            (ck.k_status.clone(), Value::Int(status)),
                            (ck.k_headers.clone(), Value::Map(hdr_ref)),
                            (ck.k_body.clone(), body),
                        ]);
                    }
                    r.clone()
                }
                _ => {
                    let fresh = new_ref(MapData::from_entries(vec![
                        (ck.k_mark.clone(), Value::Bool(true)),
                        (ck.k_status.clone(), Value::Int(status)),
                        (ck.k_headers.clone(), Value::Map(hdr_ref)),
                        (ck.k_body.clone(), body),
                    ]));
                    pool.resp_map = Some(fresh.clone());
                    fresh
                }
            };
            Value::Map(resp_ref)
        })
    }

    pub(super) fn write_http_head_and_body(
        out: &mut Vec<u8>,
        status: i64,
        headers_val: &Value,
        body: &[u8],
        default_ct: &[u8],
        keep_alive: bool,
    ) -> Result<(), String> {
        const WHO: &str = "http_write_response";
        // Fast path: status == 200 with a single standard `content-type` header
        // (covers `http_text`, `http_json`, `http_html`, and `http_respond_json`).
        if status == 200 {
            if let Value::Map(m) = headers_val {
                let fast_done = crate::value::with_ref(m, |guard| {
                    if guard.is_empty() {
                        out.reserve(128 + default_ct.len() + body.len());
                        out.extend_from_slice(b"HTTP/1.1 200 OK\r\ncontent-type: ");
                        out.extend_from_slice(default_ct);
                        out.extend_from_slice(b"\r\ndate: ");
                        with_cached_http_date(|d| out.extend_from_slice(d));
                        out.extend_from_slice(b"\r\ncontent-length: ");
                        push_usize_decimal(body.len(), out);
                        out.extend_from_slice(if keep_alive {
                            b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
                        } else {
                            b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
                        });
                        out.extend_from_slice(body);
                        return true;
                    }
                    if guard.len() == 1 {
                        if let Some((collections::seq::MapKeyRef::Str(k), Value::Str(v))) =
                            guard.iter_entries().next()
                        {
                            if k.as_str().eq_ignore_ascii_case("content-type")
                                && !v.as_str().contains(['\r', '\n'])
                            {
                                out.reserve(128 + v.len() + body.len());
                                out.extend_from_slice(b"HTTP/1.1 200 OK\r\ncontent-type: ");
                                out.extend_from_slice(v.as_bytes());
                                out.extend_from_slice(b"\r\ndate: ");
                                with_cached_http_date(|d| out.extend_from_slice(d));
                                out.extend_from_slice(b"\r\ncontent-length: ");
                                push_usize_decimal(body.len(), out);
                                out.extend_from_slice(if keep_alive {
                                    b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
                                } else {
                                    b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
                                });
                                out.extend_from_slice(body);
                                return true;
                            }
                        }
                    }
                    false
                });
                if fast_done {
                    return Ok(());
                }
            } else if matches!(headers_val, Value::Null) {
                out.reserve(128 + default_ct.len() + body.len());
                out.extend_from_slice(b"HTTP/1.1 200 OK\r\ncontent-type: ");
                out.extend_from_slice(default_ct);
                out.extend_from_slice(b"\r\ndate: ");
                with_cached_http_date(|d| out.extend_from_slice(d));
                out.extend_from_slice(b"\r\ncontent-length: ");
                push_usize_decimal(body.len(), out);
                out.extend_from_slice(if keep_alive {
                    b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
                } else {
                    b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
                });
                out.extend_from_slice(body);
                return Ok(());
            }
        }

        if status == 200 {
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        } else {
            let _ = std::io::Write::write_fmt(
                out,
                format_args!("HTTP/1.1 {} {}\r\n", status, reason_phrase(status)),
            );
        }
        let mut has_type = false;
        let mut has_date = false;
        match headers_val {
            Value::Null => {}
            Value::Map(m) => {
                let guard = m.lock().unwrap();
                for (k, val) in guard.iter_entries() {
                    let name_owned;
                    let name = match k {
                        collections::seq::MapKeyRef::Str(ks) => ks.as_str(),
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
                        || name.eq_ignore_ascii_case("transfer-encoding")
                    {
                        continue;
                    }
                    has_type |= name.eq_ignore_ascii_case("content-type");
                    if name.eq_ignore_ascii_case("date") {
                        has_date = true;
                        if val_s == "auto" {
                            with_cached_http_date(|d| {
                                out.extend_from_slice(b"date: ");
                                out.extend_from_slice(d);
                                out.extend_from_slice(b"\r\n");
                            });
                            continue;
                        }
                    }
                    out.extend_from_slice(name.as_bytes());
                    out.extend_from_slice(b": ");
                    out.extend_from_slice(val_s.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
            }
            other => {
                let pairs = header_pairs(other, WHO)?;
                for (name, value) in &pairs {
                    if name.eq_ignore_ascii_case("content-length")
                        || name.eq_ignore_ascii_case("connection")
                        || name.eq_ignore_ascii_case("transfer-encoding")
                    {
                        continue;
                    }
                    has_type |= name.eq_ignore_ascii_case("content-type");
                    if name.eq_ignore_ascii_case("date") {
                        has_date = true;
                        if value == "auto" {
                            with_cached_http_date(|d| {
                                out.extend_from_slice(b"date: ");
                                out.extend_from_slice(d);
                                out.extend_from_slice(b"\r\n");
                            });
                            continue;
                        }
                    }
                    out.extend_from_slice(name.as_bytes());
                    out.extend_from_slice(b": ");
                    out.extend_from_slice(value.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
            }
        }
        if !has_type {
            out.extend_from_slice(b"content-type: ");
            out.extend_from_slice(default_ct);
            out.extend_from_slice(b"\r\n");
        }
        if !has_date {
            out.extend_from_slice(b"date: ");
            with_cached_http_date(|d| out.extend_from_slice(d));
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"content-length: ");
        push_usize_decimal(body.len(), out);
        out.extend_from_slice(if keep_alive {
            b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
        } else {
            b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
        });
        out.extend_from_slice(body);
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Clone)]
    enum RouteSeg {
        Lit(String),
        Param(KeyStr),
        Wildcard,
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Clone)]
    struct DynamicRoute {
        method: ThinArcStr,
        segments: Vec<RouteSeg>,
        handler: Value,
    }

    #[cfg(not(target_arch = "wasm32"))]
    struct CompiledRouter {
        has_routes: bool,
        /// Keyed by `path: String` so `get(&str)` performs zero-alloc, zero-atomic
        /// lookup and returns the pre-allocated `(method_arc, path_arc, handler)`.
        static_by_path: FxHashMap<String, Vec<(ThinArcStr, ThinArcStr, Value)>>,
        dynamic_routes: Vec<DynamicRoute>,
        middleware: Vec<Value>,
        fallback_dispatch: Value,
    }

    #[cfg(not(target_arch = "wasm32"))]
    enum RouteMatch<'r> {
        Static {
            handler: &'r Value,
            path_arc: &'r ThinArcStr,
        },
        Dynamic {
            handler: &'r Value,
        },
        MethodNotAllowed,
        NotFound,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl CompiledRouter {
        /// Create a worker-private copy with fresh `ThinArcStr` route paths so
        /// reactor threads never contend on shared `path_arc` refcounts across cores.
        #[cfg(target_os = "linux")]
        fn clone_for_worker(&self) -> Self {
            let mut static_by_path: FxHashMap<String, Vec<(ThinArcStr, ThinArcStr, Value)>> =
                FxHashMap::default();
            for (k, list) in &self.static_by_path {
                let cloned_list = list
                    .iter()
                    .map(|(m, p, h)| {
                        (
                            ThinArcStr::from(m.as_str()),
                            ThinArcStr::from(p.as_str()),
                            h.clone(),
                        )
                    })
                    .collect();
                static_by_path.insert(k.clone(), cloned_list);
            }
            Self {
                has_routes: self.has_routes,
                static_by_path,
                dynamic_routes: self.dynamic_routes.clone(),
                middleware: self.middleware.clone(),
                fallback_dispatch: self.fallback_dispatch.clone(),
            }
        }

        fn compile(routes_val: &Value, mw_val: &Value, fallback: &Value) -> Self {
            let mut static_by_path: FxHashMap<String, Vec<(ThinArcStr, ThinArcStr, Value)>> =
                FxHashMap::default();
            let mut dynamic_routes = Vec::new();
            let mut has_routes = false;

            if let Value::List(list_ref) | Value::VecDyn(list_ref) = routes_val {
                has_routes = true;
                let items = list_ref.lock().unwrap().clone_items();
                for item in items {
                    let Value::Map(rm) = item else { continue };
                    let g = rm.lock().unwrap();
                    let mut method_s = String::new();
                    let mut pattern_s = String::new();
                    let mut handler_v = Value::Null;
                    for (k, v) in g.iter_entries() {
                        if let collections::seq::MapKeyRef::Str(ks) = k {
                            match ks.as_str() {
                                "method" => {
                                    if let Value::Str(s) = v {
                                        method_s = s.as_str().to_ascii_uppercase();
                                    }
                                }
                                "pattern" => {
                                    if let Value::Str(s) = v {
                                        pattern_s = s.as_str().to_string();
                                    }
                                }
                                "handler" => handler_v = v.clone(),
                                _ => {}
                            }
                        }
                    }
                    drop(g);
                    let m_arc = cached_http_method(&method_s);
                    let is_dyn =
                        method_s == "*" || pattern_s.contains(':') || pattern_s.contains('*');
                    if !is_dyn {
                        let p_arc = ThinArcStr::from(pattern_s.as_str());
                        let list = static_by_path.entry(pattern_s.clone()).or_default();
                        if !list.iter().any(|(m, _, _)| m.as_str() == m_arc.as_str()) {
                            list.push((m_arc.clone(), p_arc, handler_v.clone()));
                        }
                    }
                    let mut segs = Vec::new();
                    for part in pattern_s.split('/').filter(|p| !p.is_empty()) {
                        if part == "*" {
                            segs.push(RouteSeg::Wildcard);
                        } else if let Some(param) = part.strip_prefix(':') {
                            segs.push(RouteSeg::Param(collections::intern_key(param)));
                        } else {
                            segs.push(RouteSeg::Lit(part.to_string()));
                        }
                    }
                    dynamic_routes.push(DynamicRoute {
                        method: m_arc,
                        segments: segs,
                        handler: handler_v,
                    });
                }
            }

            let mut middleware = Vec::new();
            if let Value::List(mw_ref) | Value::VecDyn(mw_ref) = mw_val {
                middleware = mw_ref.lock().unwrap().clone_items();
            }

            Self {
                has_routes,
                static_by_path,
                dynamic_routes,
                middleware,
                fallback_dispatch: fallback.clone(),
            }
        }

        fn lookup<'r>(
            &'r self,
            method: &str,
            path: &str,
            params_out: &mut Vec<(MapKey, Value)>,
        ) -> RouteMatch<'r> {
            params_out.clear();
            // O(1) zero-alloc static exact match checked FIRST!
            if let Some(entries) = self.static_by_path.get(path) {
                for (m, p_arc, h) in entries {
                    if m.as_str() == method {
                        return RouteMatch::Static {
                            handler: h,
                            path_arc: p_arc,
                        };
                    }
                }
                if method == "HEAD" {
                    for (m, p_arc, h) in entries {
                        if m.as_str() == "GET" {
                            return RouteMatch::Static {
                                handler: h,
                                path_arc: p_arc,
                            };
                        }
                    }
                }
            }
            if self.dynamic_routes.is_empty() {
                if self.static_by_path.contains_key(path) {
                    return RouteMatch::MethodNotAllowed;
                }
                return RouteMatch::NotFound;
            }
            // Stack-allocated path segments for zero-alloc `:param` matching.
            let mut seg_stack: [&str; 16] = [""; 16];
            let mut seg_vec: Vec<&str> = Vec::new();
            let mut seg_len = 0usize;
            for part in path.split('/').filter(|p| !p.is_empty()) {
                if seg_len < 16 {
                    seg_stack[seg_len] = part;
                } else {
                    if seg_vec.is_empty() {
                        seg_vec.extend_from_slice(&seg_stack);
                    }
                    seg_vec.push(part);
                }
                seg_len += 1;
            }
            let path_parts: &[&str] = if seg_vec.is_empty() {
                &seg_stack[..seg_len]
            } else {
                &seg_vec
            };

            let mut path_matched = self.static_by_path.contains_key(path);
            for route in &self.dynamic_routes {
                params_out.clear();
                let mut matched = true;
                let n = route.segments.len();
                let mut i = 0usize;
                while i < n {
                    match &route.segments[i] {
                        RouteSeg::Wildcard => {
                            let rest = path_parts[i..].join("/");
                            params_out.push((
                                MapKey::Str(collections::intern_key("*")),
                                Value::Str(ThinArcStr::from(rest)),
                            ));
                            i = n;
                            break;
                        }
                        RouteSeg::Param(pname) => {
                            if i >= path_parts.len() {
                                matched = false;
                                break;
                            }
                            params_out.push((
                                MapKey::Str(pname.clone()),
                                Value::Str(ThinArcStr::from(path_parts[i])),
                            ));
                        }
                        RouteSeg::Lit(lit) => {
                            if i >= path_parts.len() || path_parts[i] != lit.as_str() {
                                matched = false;
                                break;
                            }
                        }
                    }
                    i += 1;
                }
                if matched
                    && (i == n
                        && (route
                            .segments
                            .last()
                            .is_some_and(|s| matches!(s, RouteSeg::Wildcard))
                            || path_parts.len() == n))
                {
                    path_matched = true;
                    let rm = route.method.as_str();
                    if rm == "*" || rm == method || (rm == "GET" && method == "HEAD") {
                        return RouteMatch::Dynamic {
                            handler: &route.handler,
                        };
                    }
                }
            }
            params_out.clear();
            if path_matched {
                RouteMatch::MethodNotAllowed
            } else {
                RouteMatch::NotFound
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Clone)]
    struct ReactorOpts {
        keep_alive: bool,
        pipelining: bool,
        max_pipeline: usize,
        idle_timeout_ms: i64,
        io_timeout_ms: i64,
        max_reqs_per_conn: usize,
        max_body_bytes: usize,
        max_headers: usize,
        drain_ms: i64,
        access_log: bool,
        watch_signals: bool,
        on_error: Option<Value>,
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        workers: usize,
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn opt_cfg_int_rust(opts: &Value, key: &str, cfg_key: &str, dflt: i64) -> i64 {
        if let Value::Map(m) = opts {
            let g = m.lock().unwrap();
            for (k, v) in g.iter_entries() {
                if let collections::seq::MapKeyRef::Str(ks) = k {
                    if ks.as_str() == key {
                        match v {
                            Value::Int(n) => return *n,
                            Value::Float(f) => return *f as i64,
                            _ => {}
                        }
                    }
                }
            }
        }
        crate::config::snapshot()
            .get(cfg_key)
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(dflt)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn opt_bool_rust(opts: &Value, key: &str, dflt: bool) -> bool {
        if let Value::Map(m) = opts {
            let g = m.lock().unwrap();
            for (k, v) in g.iter_entries() {
                if let collections::seq::MapKeyRef::Str(ks) = k {
                    if ks.as_str() == key {
                        if let Value::Bool(b) = v {
                            return *b;
                        }
                    }
                }
            }
        }
        dflt
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn opt_val_rust(opts: &Value, key: &str) -> Option<Value> {
        if let Value::Map(m) = opts {
            let g = m.lock().unwrap();
            for (k, v) in g.iter_entries() {
                if let collections::seq::MapKeyRef::Str(ks) = k {
                    if ks.as_str() == key && !matches!(v, Value::Null) {
                        return Some(v.clone());
                    }
                }
            }
        }
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl ReactorOpts {
        fn parse(opts: &Value, has_routes: bool) -> Self {
            let default_workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 16);
            let workers = (opt_cfg_int_rust(opts, "workers", "", default_workers as i64))
                .clamp(1, 32) as usize;
            let max_body_cfg = opt_cfg_int_rust(
                opts,
                "max_body_bytes",
                "net.max_body",
                DEFAULT_BODY_BYTES as i64,
            )
            .clamp(0, MAX_BODY_CEILING as i64) as usize;
            Self {
                keep_alive: opt_bool_rust(opts, "keep_alive", true),
                // `HttpServer` (`has_routes == true`) enables HTTP/1.1 pipelining
                // by default; direct `serve_listener` callers preserve pipelining-off
                // compatibility unless `opts["pipelining"] = true`.
                pipelining: opt_bool_rust(opts, "pipelining", has_routes),
                max_pipeline: (opt_cfg_int_rust(opts, "max_pipeline", "", 32)).clamp(1, 64)
                    as usize,
                idle_timeout_ms: opt_cfg_int_rust(
                    opts,
                    "idle_timeout_ms",
                    "net.keepalive_ms",
                    5000,
                )
                .max(0),
                io_timeout_ms: opt_cfg_int_rust(opts, "timeout_ms", "net.timeout_ms", 30000).max(0),
                max_reqs_per_conn: (opt_cfg_int_rust(opts, "max_requests_per_conn", "", 100)).max(1)
                    as usize,
                max_body_bytes: max_body_cfg,
                max_headers: (opt_cfg_int_rust(opts, "max_headers", "net.max_headers", 64)).max(1)
                    as usize,
                drain_ms: opt_cfg_int_rust(opts, "drain_ms", "", 5000).max(0),
                access_log: opt_bool_rust(opts, "access_log", true),
                watch_signals: opt_bool_rust(opts, "watch_signals", true),
                on_error: opt_val_rust(opts, "on_error"),
                workers,
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    struct ParsedReq<'a> {
        method: ThinArcStr,
        path: std::borrow::Cow<'a, str>,
        raw_query: &'a str,
        version: ThinArcStr,
        hdr_block_reused: bool,
        hdr_block: &'a [u8],
        body_slice: Option<&'a [u8]>,
        body_owned: Option<Vec<u8>>,
        req_keep_alive: bool,
        consumed: usize,
    }

    #[cfg(not(target_arch = "wasm32"))]
    enum ParseOutcome<'a> {
        Incomplete,
        Ready(ParsedReq<'a>),
        Err400(#[allow(dead_code)] &'static str),
        Err413,
        Err431,
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn parse_chunked_nonblock(
        data: &[u8],
        max_body: usize,
    ) -> Result<Option<(Vec<u8>, usize)>, &'static str> {
        let mut body = Vec::new();
        let mut pos = 0usize;
        loop {
            let Some(rel) = find_crlf(&data[pos..]) else {
                if data.len() - pos > MAX_HEAD_BYTES {
                    return Err("bad chunk size");
                }
                return Ok(None);
            };
            let line = &data[pos..pos + rel];
            pos += rel + 2;
            let size_bytes = match line.iter().position(|&b| b == b';') {
                Some(i) => &line[..i],
                None => line,
            };
            let size_s = std::str::from_utf8(size_bytes)
                .map_err(|_| "bad chunk size")?
                .trim();
            if size_s.is_empty()
                || size_s.starts_with('+')
                || size_s.starts_with('-')
                || !size_s.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err("bad chunk size");
            }
            let sz = usize::from_str_radix(size_s, 16).map_err(|_| "body exceeds limit")?;
            if sz == 0 {
                // Consume optional trailer lines until empty CRLF.
                loop {
                    let Some(trel) = find_crlf(&data[pos..]) else {
                        return Ok(None);
                    };
                    pos += trel + 2;
                    if trel == 0 {
                        return Ok(Some((body, pos)));
                    }
                }
            }
            let Some(new_len) = body.len().checked_add(sz) else {
                return Err("body exceeds limit");
            };
            if new_len > max_body {
                return Err("body exceeds limit");
            }
            let Some(chunk_end) = pos.checked_add(sz).and_then(|e| e.checked_add(2)) else {
                return Err("body exceeds limit");
            };
            if data.len() < chunk_end {
                return Ok(None);
            }
            if data[pos + sz] != b'\r' || data[pos + sz + 1] != b'\n' {
                return Err("bad chunk terminator");
            }
            body.extend_from_slice(&data[pos..pos + sz]);
            pos = chunk_end;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn parse_one_http_request<'a>(
        buf: &'a [u8],
        max_headers: usize,
        max_body: usize,
        hdr_scratch: &mut Vec<(KeyStr, (usize, usize))>,
        scratch: &mut ReactorScratch,
    ) -> ParseOutcome<'a> {
        let Some(end) = find_crlf2(buf, 0) else {
            if buf.len() > MAX_HEAD_BYTES {
                return ParseOutcome::Err400("header too large");
            }
            return ParseOutcome::Incomplete;
        };
        if end > MAX_HEAD_BYTES {
            return ParseOutcome::Err400("header too large");
        }
        let head = &buf[..end];
        let (start_bytes, hdr_bytes) = match find_crlf(head) {
            Some(le) => (&head[..le], &head[le + 2..]),
            None => (head, &head[head.len()..]),
        };
        let Ok(start_str) = std::str::from_utf8(start_bytes) else {
            return ParseOutcome::Err400("invalid utf-8 request line");
        };
        let mut sit = start_str.split_whitespace();
        let (method_raw, target_raw, ver_raw) =
            match (sit.next(), sit.next(), sit.next(), sit.next()) {
                (Some(m), Some(t), Some(v), None) if v.starts_with("HTTP/") => (m, t, v),
                _ => return ParseOutcome::Err400("malformed request line"),
            };
        let method = cached_http_method(method_raw);
        let version = cached_http_version(ver_raw);
        let (raw_path, raw_query) = target_raw.split_once('?').unwrap_or((target_raw, ""));
        let path = if super::super::swar::find_byte(raw_path.as_bytes(), b'%').is_none() {
            std::borrow::Cow::Borrowed(raw_path)
        } else {
            std::borrow::Cow::Owned(percent_decode(raw_path, false))
        };

        let ver_is_10 = ver_raw == "HTTP/1.0";
        // OPT-3: Byte-exact header-block reuse fast path. When the raw HTTP
        // header block matches the previous valid request byte-for-byte (and
        // HTTP version major/minor matches) with `hdr_map` exclusively owned,
        // skip splitting, UTF-8 checking, lowercasing, and header-map rebuilds!
        if scratch.last_hdr_valid
            && !scratch.last_hdr_is_chunked
            && scratch.last_hdr_ver_10 == ver_is_10
            && scratch.last_hdr_bytes.as_slice() == hdr_bytes
            && scratch.last_hdr_count <= max_headers
            && scratch
                .hdr_map
                .as_ref()
                .is_some_and(|h| Arc::strong_count(h) == 1)
        {
            let body_start = end + 4;
            let content_len = scratch.last_hdr_content_len;
            if content_len > max_body {
                return ParseOutcome::Err413;
            }
            let Some(total_len) = body_start.checked_add(content_len) else {
                return ParseOutcome::Err413;
            };
            if buf.len() < total_len {
                return ParseOutcome::Incomplete;
            }
            let body_slice = if content_len == 0 {
                None
            } else {
                Some(&buf[body_start..total_len])
            };
            return ParseOutcome::Ready(ParsedReq {
                method,
                path,
                raw_query,
                version,
                hdr_block_reused: true,
                hdr_block: hdr_bytes,
                body_slice,
                body_owned: None,
                req_keep_alive: scratch.last_hdr_keep_alive,
                consumed: total_len,
            });
        }

        hdr_scratch.clear();
        let mut is_chunked = false;
        let mut te_seen = false;
        let mut content_len_seen = false;
        let mut content_len: usize = 0;
        let mut req_keep_alive = !ver_is_10;
        let mut cursor = 0usize;
        let base_ptr = buf.as_ptr() as usize;
        let ck = cached_keys();

        while cursor < hdr_bytes.len() {
            let next_end = find_crlf(&hdr_bytes[cursor..])
                .map(|r| cursor + r)
                .unwrap_or(hdr_bytes.len());
            let line_bytes = &hdr_bytes[cursor..next_end];
            let at_end = next_end == hdr_bytes.len();
            cursor = next_end + 2;
            if line_bytes.is_empty() {
                if at_end {
                    break;
                }
                continue;
            }
            let Ok(line_str) = std::str::from_utf8(line_bytes) else {
                return ParseOutcome::Err400("invalid utf-8 header");
            };
            let Some((raw_name, raw_val)) = line_str.split_once(':') else {
                return ParseOutcome::Err400("malformed header");
            };
            let name_t = raw_name.trim();
            if name_t.is_empty() {
                return ParseOutcome::Err400("empty header name");
            }
            let val_t = raw_val.trim();
            let k = fast_header_key(name_t, ck);
            let ks = k.as_str();
            if ks == "content-length" {
                if content_len_seen {
                    return ParseOutcome::Err400("duplicate content-length");
                }
                content_len_seen = true;
                match val_t.parse::<usize>() {
                    Ok(n) => content_len = n,
                    Err(_) => return ParseOutcome::Err400("bad content-length"),
                }
            } else if ks == "transfer-encoding" {
                // NET-06: reject duplicate Transfer-Encoding and non-chunked codings.
                if te_seen {
                    return ParseOutcome::Err400("duplicate transfer-encoding");
                }
                te_seen = true;
                if !val_t.eq_ignore_ascii_case("chunked") {
                    return ParseOutcome::Err400("unsupported transfer-encoding");
                }
                is_chunked = true;
            } else if ks == "connection" {
                if contains_ascii_ignore_case(val_t, "close") {
                    req_keep_alive = false;
                } else if contains_ascii_ignore_case(val_t, "keep-alive") {
                    req_keep_alive = true;
                }
            }
            let v_start = val_t.as_ptr() as usize - base_ptr;
            hdr_scratch.push((k, (v_start, v_start + val_t.len())));
            if hdr_scratch.len() > max_headers {
                return ParseOutcome::Err431;
            }
            if at_end {
                break;
            }
        }

        let body_start = end + 4;
        if is_chunked {
            if content_len_seen {
                return ParseOutcome::Err400("conflicting transfer-encoding and content-length");
            }
            match parse_chunked_nonblock(&buf[body_start..], max_body) {
                Ok(None) => return ParseOutcome::Incomplete,
                Ok(Some((body_vec, used))) => {
                    scratch.last_hdr_valid = false;
                    return ParseOutcome::Ready(ParsedReq {
                        method,
                        path,
                        raw_query,
                        version,
                        hdr_block_reused: false,
                        hdr_block: hdr_bytes,
                        body_slice: None,
                        body_owned: Some(body_vec),
                        req_keep_alive,
                        consumed: body_start + used,
                    });
                }
                Err("body exceeds limit") => return ParseOutcome::Err413,
                Err(m) => return ParseOutcome::Err400(m),
            }
        }

        if content_len > max_body {
            return ParseOutcome::Err413;
        }
        let Some(total_len) = body_start.checked_add(content_len) else {
            return ParseOutcome::Err413;
        };
        if buf.len() < total_len {
            return ParseOutcome::Incomplete;
        }
        scratch.last_hdr_bytes.clear();
        scratch.last_hdr_bytes.extend_from_slice(hdr_bytes);
        scratch.last_hdr_ver_10 = ver_is_10;
        scratch.last_hdr_content_len = content_len;
        scratch.last_hdr_is_chunked = false;
        scratch.last_hdr_keep_alive = req_keep_alive;
        scratch.last_hdr_count = hdr_scratch.len();
        scratch.last_hdr_valid = true;

        let body_slice = if content_len == 0 {
            None
        } else {
            Some(&buf[body_start..total_len])
        };
        ParseOutcome::Ready(ParsedReq {
            method,
            path,
            raw_query,
            version,
            hdr_block_reused: false,
            hdr_block: hdr_bytes,
            body_slice,
            body_owned: None,
            req_keep_alive,
            consumed: total_len,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    struct ReactorScratch {
        req_map: Option<Ref<MapData>>,
        hdr_map: Option<Ref<MapData>>,
        last_hdr_bytes: Vec<u8>,
        last_hdr_ver_10: bool,
        last_hdr_content_len: usize,
        last_hdr_is_chunked: bool,
        last_hdr_keep_alive: bool,
        last_hdr_count: usize,
        last_hdr_valid: bool,
        query_map: Option<Ref<MapData>>,
        last_raw_query: String,
        params_map: Option<Ref<MapData>>,
        empty_bytes: Option<Ref<Vec<u8>>>,
        params_scratch: Vec<(MapKey, Value)>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl ReactorScratch {
        fn new() -> Self {
            Self {
                req_map: None,
                hdr_map: None,
                last_hdr_bytes: Vec::with_capacity(256),
                last_hdr_ver_10: false,
                last_hdr_content_len: 0,
                last_hdr_is_chunked: false,
                last_hdr_keep_alive: true,
                last_hdr_count: 0,
                last_hdr_valid: false,
                query_map: None,
                last_raw_query: String::new(),
                params_map: None,
                empty_bytes: None,
                params_scratch: Vec::with_capacity(4),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn build_req_value(
            &mut self,
            parsed: &ParsedReq<'_>,
            req_buf: &[u8],
            hdr_ranges: &[(KeyStr, (usize, usize))],
            cached_path: Option<&ThinArcStr>,
            remote: &ThinArcStr,
            pipelined: bool,
        ) -> Result<Value, String> {
            let ck = cached_keys();
            let _ = parsed.hdr_block;
            // 1. Headers map: zero-lock fast path when raw header block matched!
            let hdr_ref = if parsed.hdr_block_reused {
                self.hdr_map.as_ref().unwrap().clone()
            } else {
                match self.hdr_map.as_ref() {
                    Some(h) if Arc::strong_count(h) == 1 => {
                        crate::value::with_mut_exclusive(h, |g| {
                            let unchanged = g.len() == hdr_ranges.len()
                                && g.iter_entries().zip(hdr_ranges.iter()).all(
                                    |((ek, ev), (k, (s, e)))| {
                                        matches!(
                                            (ek, ev),
                                            (collections::seq::MapKeyRef::Str(eks), Value::Str(evs))
                                                if eks.as_str() == k.as_str()
                                                    && evs.as_bytes() == &req_buf[*s..*e]
                                        )
                                    },
                                );
                            if !unchanged {
                                let mut entries: Vec<(MapKey, Value)> =
                                    Vec::with_capacity(hdr_ranges.len());
                                for (k, (s, e)) in hdr_ranges {
                                    let v = std::str::from_utf8(&req_buf[*s..*e]).unwrap_or("");
                                    if let Some((_, existing)) = entries.iter_mut().find(
                                        |(ek, _)| matches!(ek, MapKey::Str(es) if es.as_str() == k.as_str()),
                                    ) {
                                        if let Value::Str(prev) = existing {
                                            *existing = Value::Str(ThinArcStr::from(format!(
                                                "{}, {}",
                                                prev.as_str(),
                                                v
                                            )));
                                        }
                                    } else {
                                        entries.push((
                                            MapKey::Str(k.clone()),
                                            Value::Str(fast_header_val(v, ck)),
                                        ));
                                    }
                                }
                                g.reset_from_entries(entries);
                            }
                        });
                        h.clone()
                    }
                    _ => {
                        let mut entries: Vec<(MapKey, Value)> =
                            Vec::with_capacity(hdr_ranges.len());
                        for (k, (s, e)) in hdr_ranges {
                            let v = std::str::from_utf8(&req_buf[*s..*e]).unwrap_or("");
                            if let Some((_, existing)) = entries.iter_mut().find(
                                |(ek, _)| matches!(ek, MapKey::Str(es) if es.as_str() == k.as_str()),
                            ) {
                                if let Value::Str(prev) = existing {
                                    *existing = Value::Str(ThinArcStr::from(format!(
                                        "{}, {}",
                                        prev.as_str(),
                                        v
                                    )));
                                }
                            } else {
                                entries.push((
                                    MapKey::Str(k.clone()),
                                    Value::Str(fast_header_val(v, ck)),
                                ));
                            }
                        }
                        let fresh = collections::seq::make_map_ref(entries);
                        self.hdr_map = Some(fresh.clone());
                        fresh
                    }
                }
            };

            // 2. Query map (zero-alloc when empty OR identical to previous query!)
            let query_val = match self.query_map.as_ref() {
                Some(q) if Arc::strong_count(q) == 1 => {
                    if parsed.raw_query != self.last_raw_query.as_str() {
                        crate::value::with_mut_exclusive(q, |g| {
                            let mut entries: Vec<(MapKey, Value)> = Vec::new();
                            if !parsed.raw_query.is_empty() {
                                let plain = super::super::swar::find_byte(
                                    parsed.raw_query.as_bytes(),
                                    b'%',
                                )
                                .is_none()
                                    && super::super::swar::find_byte(
                                        parsed.raw_query.as_bytes(),
                                        b'+',
                                    )
                                    .is_none();
                                for part in parsed.raw_query.split('&').filter(|p| !p.is_empty()) {
                                    let (k, v) = part.split_once('=').unwrap_or((part, ""));
                                    let mk = if plain {
                                        MapKey::Str(collections::intern_key(k))
                                    } else {
                                        MapKey::Str(collections::intern_key(&percent_decode(
                                            k, true,
                                        )))
                                    };
                                    let mv = if plain {
                                        Value::Str(ThinArcStr::from(v))
                                    } else {
                                        Value::Str(ThinArcStr::from(percent_decode(v, true)))
                                    };
                                    if let Some((_, existing)) =
                                        entries.iter_mut().find(|(ek, _)| ek == &mk)
                                    {
                                        *existing = mv;
                                    } else {
                                        entries.push((mk, mv));
                                    }
                                }
                            }
                            g.reset_from_entries(entries);
                        });
                        self.last_raw_query.clear();
                        self.last_raw_query.push_str(parsed.raw_query);
                    }
                    Value::Map(q.clone())
                }
                _ => {
                    if parsed.raw_query.is_empty() {
                        let fresh = collections::seq::make_map_ref(Vec::new());
                        self.query_map = Some(fresh.clone());
                        self.last_raw_query.clear();
                        Value::Map(fresh)
                    } else {
                        let qv = parse_query(parsed.raw_query)?;
                        if let Value::Map(ref qref) = qv {
                            self.query_map = Some(qref.clone());
                            self.last_raw_query.clear();
                            self.last_raw_query.push_str(parsed.raw_query);
                        }
                        qv
                    }
                }
            };

            // 3. Params map (reused in-place when strong_count == 1)
            let params_ref = match self.params_map.as_ref() {
                Some(p) if Arc::strong_count(p) == 1 => {
                    crate::value::with_mut_exclusive(p, |g| {
                        if !g.is_empty() || !self.params_scratch.is_empty() {
                            let new_entries = std::mem::take(&mut self.params_scratch);
                            g.reset_from_entries(new_entries);
                        }
                    });
                    p.clone()
                }
                _ => {
                    let fresh =
                        collections::seq::make_map_ref(std::mem::take(&mut self.params_scratch));
                    self.params_map = Some(fresh.clone());
                    fresh
                }
            };

            // 4. Body + body_bytes (zero-alloc when body is empty!)
            let (body_str, body_bytes_val) = if let Some(owned) = &parsed.body_owned {
                let bs = if owned.is_empty() {
                    ThinArcStr::empty()
                } else {
                    ThinArcStr::from(String::from_utf8_lossy(owned).as_ref())
                };
                (bs, Value::Bytes(new_acyclic_ref(owned.clone())))
            } else if let Some(slice) = parsed.body_slice {
                let bs = match std::str::from_utf8(slice) {
                    Ok(s) => ThinArcStr::from(s),
                    Err(_) => ThinArcStr::from(String::from_utf8_lossy(slice).as_ref()),
                };
                (bs, Value::Bytes(new_acyclic_ref(slice.to_vec())))
            } else {
                let b_ref = match self.empty_bytes.as_ref() {
                    Some(b) if Arc::strong_count(b) == 1 => {
                        crate::value::with_mut_exclusive(b, |g| {
                            if !g.is_empty() {
                                g.clear();
                            }
                        });
                        b.clone()
                    }
                    _ => {
                        let fresh = new_acyclic_ref(Vec::new());
                        self.empty_bytes = Some(fresh.clone());
                        fresh
                    }
                };
                (ThinArcStr::empty(), Value::Bytes(b_ref))
            };

            // 5. Top-level req map (reused in-place when strong_count == 1; skip
            //    redundant `Arc` swaps when child maps or strings already match!)
            let req_ref = match self.req_map.as_ref() {
                Some(r) if Arc::strong_count(r) == 1 => {
                    crate::value::with_mut_exclusive(r, |g| {
                        if g.len() == 11
                            && g.key_eq_at(0, &ck.k_method)
                            && g.key_eq_at(10, &ck.k_params)
                        {
                            let same_m = matches!(
                                g.get_value_at(0),
                                Some(Value::Str(a)) if a.as_bytes() == parsed.method.as_bytes()
                            );
                            if !same_m {
                                *g.get_value_at_mut(0).unwrap() = Value::Str(parsed.method.clone());
                            }
                            let same_path = matches!(
                                g.get_value_at(1),
                                Some(Value::Str(a)) if a.as_bytes() == parsed.path.as_bytes()
                            );
                            if !same_path {
                                let path_val = match cached_path {
                                    Some(p) => p.clone(),
                                    None => ThinArcStr::from(parsed.path.as_ref()),
                                };
                                *g.get_value_at_mut(1).unwrap() = Value::Str(path_val);
                            }
                            let same_q = matches!(
                                (g.get_value_at(2), &query_val),
                                (Some(Value::Map(a)), Value::Map(b)) if Arc::ptr_eq(a, b)
                            );
                            if !same_q {
                                *g.get_value_at_mut(2).unwrap() = query_val;
                            }
                            let same_rq = matches!(
                                g.get_value_at(3),
                                Some(Value::Str(a)) if a.as_bytes() == parsed.raw_query.as_bytes()
                            );
                            if !same_rq {
                                let raw_query_val = if parsed.raw_query.is_empty() {
                                    ThinArcStr::empty()
                                } else {
                                    ThinArcStr::from(parsed.raw_query)
                                };
                                *g.get_value_at_mut(3).unwrap() = Value::Str(raw_query_val);
                            }
                            let same_ver = matches!(
                                g.get_value_at(4),
                                Some(Value::Str(a)) if a.as_bytes() == parsed.version.as_bytes()
                            );
                            if !same_ver {
                                *g.get_value_at_mut(4).unwrap() =
                                    Value::Str(parsed.version.clone());
                            }
                            let same_h = matches!(
                                g.get_value_at(5),
                                Some(Value::Map(a)) if Arc::ptr_eq(a, &hdr_ref)
                            );
                            if !same_h {
                                *g.get_value_at_mut(5).unwrap() = Value::Map(hdr_ref);
                            }
                            *g.get_value_at_mut(6).unwrap() = Value::Str(body_str);
                            let same_bb = matches!(
                                (g.get_value_at(7), &body_bytes_val),
                                (Some(Value::Bytes(a)), Value::Bytes(b)) if Arc::ptr_eq(a, b)
                            );
                            if !same_bb {
                                *g.get_value_at_mut(7).unwrap() = body_bytes_val;
                            }
                            let same_rem = matches!(
                                g.get_value_at(8),
                                Some(Value::Str(a)) if a.as_str() == remote.as_str()
                            );
                            if !same_rem {
                                *g.get_value_at_mut(8).unwrap() = Value::Str(remote.clone());
                            }
                            *g.get_value_at_mut(9).unwrap() = Value::Bool(pipelined);
                            let same_p = matches!(
                                g.get_value_at(10),
                                Some(Value::Map(a)) if Arc::ptr_eq(a, &params_ref)
                            );
                            if !same_p {
                                *g.get_value_at_mut(10).unwrap() = Value::Map(params_ref);
                            }
                        } else {
                            let path_val = match cached_path {
                                Some(p) => p.clone(),
                                None => ThinArcStr::from(parsed.path.as_ref()),
                            };
                            let raw_query_val = if parsed.raw_query.is_empty() {
                                ThinArcStr::empty()
                            } else {
                                ThinArcStr::from(parsed.raw_query)
                            };
                            g.reset_from_entries(vec![
                                (ck.k_method.clone(), Value::Str(parsed.method.clone())),
                                (ck.k_path.clone(), Value::Str(path_val)),
                                (ck.k_query.clone(), query_val),
                                (ck.k_raw_query.clone(), Value::Str(raw_query_val)),
                                (ck.k_version.clone(), Value::Str(parsed.version.clone())),
                                (ck.k_headers.clone(), Value::Map(hdr_ref)),
                                (ck.k_body.clone(), Value::Str(body_str)),
                                (ck.k_body_bytes.clone(), body_bytes_val),
                                (ck.k_remote.clone(), Value::Str(remote.clone())),
                                (ck.k_pipelined.clone(), Value::Bool(pipelined)),
                                (ck.k_params.clone(), Value::Map(params_ref)),
                            ]);
                        }
                    });
                    r.clone()
                }
                _ => {
                    let path_val = match cached_path {
                        Some(p) => p.clone(),
                        None => ThinArcStr::from(parsed.path.as_ref()),
                    };
                    let raw_query_val = if parsed.raw_query.is_empty() {
                        ThinArcStr::empty()
                    } else {
                        ThinArcStr::from(parsed.raw_query)
                    };
                    let fresh = new_ref(MapData::from_entries(vec![
                        (ck.k_method.clone(), Value::Str(parsed.method.clone())),
                        (ck.k_path.clone(), Value::Str(path_val)),
                        (ck.k_query.clone(), query_val),
                        (ck.k_raw_query.clone(), Value::Str(raw_query_val)),
                        (ck.k_version.clone(), Value::Str(parsed.version.clone())),
                        (ck.k_headers.clone(), Value::Map(hdr_ref)),
                        (ck.k_body.clone(), Value::Str(body_str)),
                        (ck.k_body_bytes.clone(), body_bytes_val),
                        (ck.k_remote.clone(), Value::Str(remote.clone())),
                        (ck.k_pipelined.clone(), Value::Bool(pipelined)),
                        (ck.k_params.clone(), Value::Map(params_ref)),
                    ]));
                    self.req_map = Some(fresh.clone());
                    fresh
                }
            };
            Ok(Value::Map(req_ref))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn invoke_handler_1arg(
        cb: &Value,
        arg: &Value,
        invoker: &super::super::eventloop::CallbackInvoker,
    ) -> Result<Value, String> {
        if let Value::Cfn(cfn) = cb {
            return crate::native::rt::aot_invoke_cfn_1arg(cfn, arg);
        }
        invoker(cb.clone(), vec![arg.clone()])
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn log_safe_rust(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\\' => out.push_str("\\\\"),
                c if (c as u32) < 32 || (c as u32) == 127 => {
                    let _ =
                        std::fmt::Write::write_fmt(&mut out, format_args!("\\x{:02x}", c as u32));
                }
                c => out.push(c),
            }
        }
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    enum DispatchOutput {
        Standard {
            status: i64,
            headers: Value,
            body: Value,
            default_ct: &'static [u8],
        },
        JsonValue {
            val: Value,
        },
        Stream {
            status: i64,
            headers: Value,
            source: Value,
        },
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn coerce_handler_value(val: Value) -> DispatchOutput {
        match val {
            Value::Null => DispatchOutput::Standard {
                status: 204,
                headers: Value::Null,
                body: Value::Str(ThinArcStr::empty()),
                default_ct: b"text/plain; charset=utf-8",
            },
            Value::Str(s) => DispatchOutput::Standard {
                status: 200,
                headers: Value::Null,
                body: Value::Str(s),
                default_ct: b"text/html; charset=utf-8",
            },
            Value::Map(m) => {
                let ck = cached_keys();
                let mut is_resp = false;
                let mut status = 200i64;
                let mut headers = Value::Null;
                let mut body = Value::Str(ThinArcStr::empty());
                let mut stream_src: Option<Value> = None;
                crate::value::with_ref(&m, |g| {
                    if g.len() == 4
                        && g.key_eq_at(0, &ck.k_mark)
                        && g.key_eq_at(1, &ck.k_status)
                        && g.key_eq_at(2, &ck.k_headers)
                        && g.key_eq_at(3, &ck.k_body)
                    {
                        is_resp = true;
                        if let Some(Value::Int(n)) = g.get_value_at(1) {
                            status = *n;
                        }
                        headers = g.get_value_at(2).cloned().unwrap_or(Value::Null);
                        body = g
                            .get_value_at(3)
                            .cloned()
                            .unwrap_or_else(|| Value::Str(ThinArcStr::empty()));
                    } else {
                        for (k, v) in g.iter_entries() {
                            if let collections::seq::MapKeyRef::Str(ks) = k {
                                match ks.as_str() {
                                    "__http_response" => is_resp = true,
                                    "status" => {
                                        if let Value::Int(n) = v {
                                            status = *n;
                                        }
                                    }
                                    "headers" => headers = v.clone(),
                                    "body" => body = v.clone(),
                                    "stream" if !matches!(v, Value::Null) => {
                                        stream_src = Some(v.clone());
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                });
                if is_resp {
                    if let Some(source) = stream_src {
                        return DispatchOutput::Stream {
                            status,
                            headers,
                            source,
                        };
                    }
                    return DispatchOutput::Standard {
                        status,
                        headers,
                        body,
                        default_ct: b"text/plain; charset=utf-8",
                    };
                }
                DispatchOutput::JsonValue { val: Value::Map(m) }
            }
            other => DispatchOutput::JsonValue { val: other },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn append_chunk_frame(out: &mut Vec<u8>, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let _ = std::io::Write::write_fmt(out, format_args!("{:x}\r\n", bytes.len()));
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_stream_response_into(
        out: &mut Vec<u8>,
        status: i64,
        headers_val: &Value,
        source: &Value,
        keep_alive: bool,
        is_head: bool,
        invoker: &super::super::eventloop::CallbackInvoker,
    ) {
        if status == 200 {
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        } else {
            let _ = std::io::Write::write_fmt(
                out,
                format_args!("HTTP/1.1 {} {}\r\n", status, reason_phrase(status)),
            );
        }
        let mut has_ct = false;
        if let Value::Map(m) = headers_val {
            let g = m.lock().unwrap();
            for (k, v) in g.iter_entries() {
                let name = k.display();
                let val = match v {
                    Value::Str(s) => s.as_str().to_string(),
                    other => display_value(other),
                };
                if name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("connection")
                    || name.eq_ignore_ascii_case("transfer-encoding")
                    || name.contains(['\r', '\n'])
                    || val.contains(['\r', '\n'])
                {
                    continue;
                }
                has_ct |= name.eq_ignore_ascii_case("content-type");
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(b": ");
                out.extend_from_slice(val.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        if !has_ct {
            out.extend_from_slice(b"content-type: text/plain; charset=utf-8\r\n");
        }
        out.extend_from_slice(b"transfer-encoding: chunked\r\ndate: ");
        with_cached_http_date(|d| out.extend_from_slice(d));
        out.extend_from_slice(if keep_alive {
            b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
        } else {
            b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
        });
        if is_head {
            out.extend_from_slice(b"0\r\n\r\n");
            return;
        }
        match source {
            Value::List(l) | Value::VecDyn(l) => {
                let items = l.lock().unwrap().clone_items();
                for it in items {
                    match it {
                        Value::Str(s) => append_chunk_frame(out, s.as_bytes()),
                        Value::Bytes(b) => append_chunk_frame(out, &b.lock().unwrap()),
                        _ => {}
                    }
                }
            }
            Value::Function(_) | Value::VFunc(_) | Value::Cfn(_) | Value::Native(_) => loop {
                let Ok(chunk) = invoker(source.clone(), Vec::new()) else {
                    break;
                };
                match chunk {
                    Value::Null => break,
                    Value::Str(s) if s.is_empty() => break,
                    Value::Str(s) => append_chunk_frame(out, s.as_bytes()),
                    Value::Bytes(b) => {
                        let g = b.lock().unwrap();
                        if g.is_empty() {
                            break;
                        }
                        append_chunk_frame(out, &g);
                    }
                    _ => break,
                }
            },
            Value::Int(fd_handle) => {
                let mut tmp = [0u8; 8192];
                if let Ok(conn) = get_stream(*fd_handle, "http_stream") {
                    loop {
                        let mut s = conn.stream.lock().unwrap();
                        match s.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => append_chunk_frame(out, &tmp[..n]),
                        }
                    }
                } else {
                    while let Ok(r) = super::super::file::read_handle_bytes(*fd_handle, 8192) {
                        if r.is_empty() {
                            break;
                        }
                        append_chunk_frame(out, &r);
                    }
                }
            }
            Value::Bytes(b) => append_chunk_frame(out, &b.lock().unwrap()),
            Value::Str(s) => append_chunk_frame(out, s.as_bytes()),
            _ => {}
        }
        out.extend_from_slice(b"0\r\n\r\n");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_error_400(out: &mut Vec<u8>) {
        out.extend_from_slice(
            b"HTTP/1.1 400 Bad Request\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: 15\r\nconnection: close\r\nserver: spid3r\r\n\r\n400 Bad Request",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_error_413(out: &mut Vec<u8>, limit: usize) {
        let body = format!("{{\"error\":\"payload too large\",\"limit\":{}}}", limit);
        out.extend_from_slice(
            b"HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: ",
        );
        push_usize_decimal(body.len(), out);
        out.extend_from_slice(b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n");
        out.extend_from_slice(body.as_bytes());
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_error_431(out: &mut Vec<u8>, limit: usize) {
        let body = format!(
            "{{\"error\":\"request header fields too large\",\"limit\":{}}}",
            limit
        );
        out.extend_from_slice(
            b"HTTP/1.1 431 Request Header Fields Too Large\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: ",
        );
        push_usize_decimal(body.len(), out);
        out.extend_from_slice(b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n");
        out.extend_from_slice(body.as_bytes());
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_error_500(out: &mut Vec<u8>, keep_alive: bool) {
        let body = b"{\"error\":\"internal server error\"}";
        out.extend_from_slice(
            b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: ",
        );
        push_usize_decimal(body.len(), out);
        out.extend_from_slice(if keep_alive {
            b"\r\nconnection: keep-alive\r\nserver: spid3r\r\n\r\n"
        } else {
            b"\r\nconnection: close\r\nserver: spid3r\r\n\r\n"
        });
        out.extend_from_slice(body);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn dispatch_and_encode(
        parsed: &ParsedReq<'_>,
        req_buf: &[u8],
        hdr_ranges: &[(KeyStr, (usize, usize))],
        remote: &ThinArcStr,
        pipelined_flag: bool,
        keep_alive: bool,
        router: &CompiledRouter,
        opts: &ReactorOpts,
        scratch: &mut ReactorScratch,
        invoker: &super::super::eventloop::CallbackInvoker,
        wbuf: &mut Vec<u8>,
    ) {
        let t0 = if opts.access_log {
            crate::sched::now_ms()
        } else {
            0
        };
        let is_head = parsed.method.as_str() == "HEAD";

        // Fast zero-alloc route resolution before building req map.
        let route_res = if router.has_routes {
            Some(router.lookup(
                parsed.method.as_str(),
                parsed.path.as_ref(),
                &mut scratch.params_scratch,
            ))
        } else {
            scratch.params_scratch.clear();
            None
        };
        let cached_path = match &route_res {
            Some(RouteMatch::Static { path_arc, .. }) => Some(*path_arc),
            _ => None,
        };

        let req_val = match scratch.build_req_value(
            parsed,
            req_buf,
            hdr_ranges,
            cached_path,
            remote,
            pipelined_flag,
        ) {
            Ok(v) => v,
            Err(_) => {
                write_error_400(wbuf);
                return;
            }
        };

        let handler_res: Result<Value, String> = (|| {
            // 1. Run middleware chain if any.
            for mw in &router.middleware {
                let early = invoke_handler_1arg(mw, &req_val, invoker)?;
                if !matches!(early, Value::Null) {
                    return Ok(early);
                }
            }
            // 2. Dispatch matched route or fallback dispatch.
            match route_res {
                Some(RouteMatch::Static { handler, .. })
                | Some(RouteMatch::Dynamic { handler }) => {
                    invoke_handler_1arg(handler, &req_val, invoker)
                }
                Some(RouteMatch::MethodNotAllowed) => Ok(make_pooled_response(
                    405,
                    true,
                    Value::Str(ThinArcStr::from("405 Method Not Allowed")),
                )),
                Some(RouteMatch::NotFound) => Ok(make_pooled_response(
                    404,
                    true,
                    Value::Str(ThinArcStr::from(format!(
                        "404 Not Found: {}",
                        parsed.path.as_ref()
                    ))),
                )),
                None => invoke_handler_1arg(&router.fallback_dispatch, &req_val, invoker),
            }
        })();

        let final_out = match handler_res {
            Ok(val) => coerce_handler_value(val),
            Err(err_msg) => {
                eprintln!(
                    "[http] handler error on {} {}: {}",
                    log_safe_rust(parsed.method.as_str()),
                    log_safe_rust(parsed.path.as_ref()),
                    log_safe_rust(&err_msg)
                );
                if let Some(ref on_err) = opts.on_error {
                    match invoker(
                        on_err.clone(),
                        vec![req_val.clone(), Value::Str(ThinArcStr::from(err_msg))],
                    ) {
                        Ok(v) if !matches!(v, Value::Null) => coerce_handler_value(v),
                        _ => {
                            write_error_500(wbuf, keep_alive);
                            if opts.access_log {
                                eprintln!(
                                    "[http] {} {} -> 500 ({} ms)",
                                    log_safe_rust(parsed.method.as_str()),
                                    log_safe_rust(parsed.path.as_ref()),
                                    crate::sched::now_ms() - t0
                                );
                            }
                            return;
                        }
                    }
                } else {
                    write_error_500(wbuf, keep_alive);
                    if opts.access_log {
                        eprintln!(
                            "[http] {} {} -> 500 ({} ms)",
                            log_safe_rust(parsed.method.as_str()),
                            log_safe_rust(parsed.path.as_ref()),
                            crate::sched::now_ms() - t0
                        );
                    }
                    return;
                }
            }
        };

        let logged_status = match final_out {
            DispatchOutput::Standard {
                status,
                headers,
                body,
                default_ct,
            } => {
                let rendered_owned: Option<String>;
                let bytes_owned: Option<Vec<u8>>;
                let body_bytes: &[u8] = if is_head {
                    b""
                } else {
                    match &body {
                        Value::Str(s) => s.as_bytes(),
                        Value::Null => b"",
                        Value::Bytes(b) => {
                            bytes_owned = Some(b.lock().unwrap().clone());
                            bytes_owned.as_deref().unwrap_or(b"")
                        }
                        other => {
                            rendered_owned = Some(display_value(other));
                            rendered_owned
                                .as_deref()
                                .map(|s| s.as_bytes())
                                .unwrap_or(b"")
                        }
                    }
                };
                if write_http_head_and_body(
                    wbuf, status, &headers, body_bytes, default_ct, keep_alive,
                )
                .is_err()
                {
                    write_error_500(wbuf, false);
                }
                status
            }
            DispatchOutput::JsonValue { val } => {
                if is_head {
                    let _ = write_http_head_and_body(
                        wbuf,
                        200,
                        &Value::Null,
                        b"",
                        b"application/json; charset=utf-8",
                        keep_alive,
                    );
                } else {
                    thread_local! {
                        static TL_REACTOR_JSON_BODY: std::cell::RefCell<Vec<u8>> =
                            const { std::cell::RefCell::new(Vec::new()) };
                    }
                    let fallback = if let Value::Map(_) = val {
                        b"{}".as_slice()
                    } else {
                        b"null".as_slice()
                    };
                    let mut tmp = Vec::new();
                    TL_REACTOR_JSON_BODY.with(|cell| {
                        let mut borrowed = cell.try_borrow_mut();
                        let jbuf: &mut Vec<u8> = match &mut borrowed {
                            Ok(v) => v,
                            Err(_) => &mut tmp,
                        };
                        let bytes = if super::super::json_write_into_bytes(&val, jbuf).is_ok() {
                            jbuf.as_slice()
                        } else {
                            fallback
                        };
                        if write_http_head_and_body(
                            wbuf,
                            200,
                            &Value::Null,
                            bytes,
                            b"application/json; charset=utf-8",
                            keep_alive,
                        )
                        .is_err()
                        {
                            write_error_500(wbuf, false);
                        }
                        if jbuf.capacity() > CONN_BUF_SHRINK_CAP {
                            *jbuf = Vec::with_capacity(CONN_BUF_INIT_CAP);
                        }
                    });
                }
                200
            }
            DispatchOutput::Stream {
                status,
                headers,
                source,
            } => {
                write_stream_response_into(
                    wbuf, status, &headers, &source, keep_alive, is_head, invoker,
                );
                status
            }
        };

        if opts.access_log {
            eprintln!(
                "[http] {} {} -> {} ({} ms)",
                log_safe_rust(parsed.method.as_str()),
                log_safe_rust(parsed.path.as_ref()),
                logged_status,
                crate::sched::now_ms() - t0
            );
        }
    }

    #[cfg(target_os = "linux")]
    struct EpollConn {
        fd: i32,
        rbuf: Vec<u8>,
        rpos: usize,
        wbuf: Vec<u8>,
        wpos: usize,
        served: usize,
        closing: bool,
        want_out: bool,
        last_active_ms: i64,
        req_start_ms: i64,
        remote: ThinArcStr,
    }

    #[cfg(target_os = "linux")]
    fn pop_buf(pool: &mut Vec<Vec<u8>>) -> Vec<u8> {
        pool.pop().unwrap_or_else(|| Vec::with_capacity(8192))
    }

    #[cfg(target_os = "linux")]
    fn recycle_buf(pool: &mut Vec<Vec<u8>>, mut b: Vec<u8>) {
        b.clear();
        if b.capacity() > CONN_BUF_SHRINK_CAP {
            b = Vec::with_capacity(8192);
        }
        if pool.len() < 512 {
            pool.push(b);
        }
    }

    #[cfg(target_os = "linux")]
    fn format_peer_linux(sa: &unix_sock::SockAddrStorage) -> ThinArcStr {
        if sa.ss_family as i32 == unix_sock::AF_INET {
            // SAFETY: `ss_family == AF_INET`, so `sa` holds a valid 16-byte `SockAddrIn`
            // prefix inside the 128-byte `SockAddrStorage`; `read_unaligned` is safe for any alignment.
            let sin = unsafe {
                std::ptr::read_unaligned(
                    sa as *const unix_sock::SockAddrStorage as *const unix_sock::SockAddrIn,
                )
            };
            let b = sin.sin_addr.to_ne_bytes();
            let port = u16::from_be(sin.sin_port);
            let mut stack_buf = [0u8; 24];
            let mut n = 0usize;
            for (idx, &oct) in b.iter().enumerate() {
                if idx > 0 {
                    stack_buf[n] = b'.';
                    n += 1;
                }
                if oct >= 100 {
                    stack_buf[n] = b'0' + (oct / 100);
                    stack_buf[n + 1] = b'0' + ((oct / 10) % 10);
                    stack_buf[n + 2] = b'0' + (oct % 10);
                    n += 3;
                } else if oct >= 10 {
                    stack_buf[n] = b'0' + (oct / 10);
                    stack_buf[n + 1] = b'0' + (oct % 10);
                    n += 2;
                } else {
                    stack_buf[n] = b'0' + oct;
                    n += 1;
                }
            }
            stack_buf[n] = b':';
            n += 1;
            let mut p = port;
            let mut digits = [0u8; 5];
            let mut dn = 0usize;
            loop {
                digits[dn] = b'0' + (p % 10) as u8;
                dn += 1;
                p /= 10;
                if p == 0 {
                    break;
                }
            }
            while dn > 0 {
                dn -= 1;
                stack_buf[n] = digits[dn];
                n += 1;
            }
            // SAFETY: `stack_buf[..n]` contains only ASCII digits, `.`, and `:`.
            let s = unsafe { std::str::from_utf8_unchecked(&stack_buf[..n]) };
            return ThinArcStr::from(s);
        }
        ThinArcStr::empty()
    }

    #[cfg(target_os = "linux")]
    fn close_epoll_conn(
        _epfd: i32,
        slot: &mut Option<EpollConn>,
        pool: &mut Vec<Vec<u8>>,
        active_conns: &mut usize,
    ) {
        if let Some(c) = slot.take() {
            // SAFETY: On Linux `close(2)` automatically removes an un-dup'd fd
            // from every epoll interest list, saving 1 `epoll_ctl(DEL)` syscall
            // per NO-KA connection.
            unsafe {
                unix_sock::close(c.fd);
            }
            recycle_buf(pool, c.rbuf);
            recycle_buf(pool, c.wbuf);
            *active_conns = active_conns.saturating_sub(1);
        }
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn run_linux_epoll_worker(
        worker_id: usize,
        listener: TcpListener,
        state: Arc<ListenerState>,
        router: Arc<CompiledRouter>,
        opts: ReactorOpts,
        max_connections: i64,
        accepted_total: Arc<AtomicUsize>,
        invoker: super::super::eventloop::CallbackInvoker,
    ) -> Result<(), String> {
        use std::ffi::c_void;
        use std::os::unix::io::AsRawFd;

        let _active_guard = if worker_id > 0 {
            Some(crate::sched::enter_active())
        } else {
            None
        };
        let _ = listener.set_nonblocking(true);
        let listen_fd = listener.as_raw_fd();
        // Set `TCP_NODELAY` once on the listening socket: on Linux every child
        // socket returned by `accept4()` inherits `TCP_NODELAY`, eliminating a
        // `setsockopt` syscall on every accepted NO-KA connection.
        let one: i32 = 1;
        // SAFETY: `listen_fd` is a valid TCP listening socket and `&one` is a 4-byte `i32`.
        unsafe {
            unix_sock::setsockopt(
                listen_fd,
                unix_sock::IPPROTO_TCP,
                unix_sock::TCP_NODELAY,
                &one as *const i32 as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }

        // SAFETY: creating a private epoll instance for this reactor worker.
        let epfd = unsafe { unix_sock::epoll_create1(unix_sock::EPOLL_CLOEXEC) };
        if epfd < 0 {
            return Err(format!(
                "epoll_create1 failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        const LISTEN_TAG: u64 = u64::MAX;
        let mut lev = unix_sock::EpollEvent {
            events: unix_sock::EPOLLIN,
            data: LISTEN_TAG,
        };
        // SAFETY: registering `listen_fd` into `epfd`.
        if unsafe { unix_sock::epoll_ctl(epfd, unix_sock::EPOLL_CTL_ADD, listen_fd, &mut lev) } != 0
        {
            // SAFETY: closing `epfd` on error.
            unsafe { unix_sock::close(epfd) };
            return Err(format!(
                "epoll_ctl ADD listener failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let _date_guard = ReactorDateGuard::enter();
        let router = router.clone_for_worker();
        let mut conns: Vec<Option<EpollConn>> = Vec::with_capacity(256);
        let mut buf_pool: Vec<Vec<u8>> = Vec::with_capacity(64);
        let mut scratch = ReactorScratch::new();
        let mut hdr_scratch: Vec<(KeyStr, (usize, usize))> = Vec::with_capacity(16);
        let mut fast_wbuf: Vec<u8> = Vec::with_capacity(2048);
        let mut events = [unix_sock::EpollEvent { events: 0, data: 0 }; 256];
        let mut tmp_read = [0u8; 16384];
        let mut active_conns = 0usize;
        let mut accepting = true;
        let mut drain_deadline_ms: Option<i64> = None;
        let mut last_sweep_ms = crate::sched::now_ms();
        let mut reqs_since_sweep: usize = 0;

        loop {
            let stop_requested = state.closed.load(Ordering::Acquire)
                || (opts.watch_signals && super::super::shutdown::is_requested())
                || (max_connections >= 0
                    && accepted_total.load(Ordering::Acquire) >= max_connections as usize);

            if stop_requested && accepting {
                accepting = false;
                // SAFETY: removing `listen_fd` from `epfd` so no more accepts occur.
                unsafe {
                    unix_sock::epoll_ctl(
                        epfd,
                        unix_sock::EPOLL_CTL_DEL,
                        listen_fd,
                        std::ptr::null_mut(),
                    );
                }
                if opts.drain_ms > 0 && active_conns > 0 {
                    drain_deadline_ms = Some(crate::sched::now_ms() + opts.drain_ms);
                }
            }

            if !accepting {
                if active_conns == 0 {
                    break;
                }
                if let Some(dl) = drain_deadline_ms {
                    if crate::sched::now_ms() >= dl {
                        break;
                    }
                } else if opts.drain_ms == 0 {
                    break;
                }
            }

            let wait_ms = if !accepting { 10 } else { 25 };
            let n = {
                let _blocked = crate::sched::enter_blocked();
                // SAFETY: `events` is a valid mutable 256-element buffer for `epoll_wait`.
                unsafe {
                    unix_sock::epoll_wait(epfd, events.as_mut_ptr(), events.len() as i32, wait_ms)
                }
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }

            let now = crate::sched::now_ms();
            refresh_tl_http_date_now();
            for ev in &events[..(n as usize)] {
                let tag = ev.data;
                let mask = ev.events;

                if tag == LISTEN_TAG {
                    if !accepting {
                        continue;
                    }
                    // Drain all queued connections in one non-blocking accept4 loop.
                    loop {
                        if max_connections >= 0 {
                            let cur = accepted_total.load(Ordering::Acquire);
                            if cur >= max_connections as usize {
                                break;
                            }
                        }
                        let mut sa = unix_sock::SockAddrStorage {
                            ss_family: 0,
                            __pad: [0; 126],
                        };
                        let mut salen = std::mem::size_of::<unix_sock::SockAddrStorage>() as u32;
                        // SAFETY: `listen_fd` is valid; `sa` & `salen` are properly sized stack buffers.
                        let cfd = unsafe {
                            unix_sock::accept4(
                                listen_fd,
                                &mut sa as *mut unix_sock::SockAddrStorage as *mut c_void,
                                &mut salen,
                                unix_sock::SOCK_NONBLOCK | unix_sock::SOCK_CLOEXEC,
                            )
                        };
                        if cfd < 0 {
                            let e = std::io::Error::last_os_error();
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::Interrupted
                            {
                                break;
                            }
                            break;
                        }
                        if max_connections >= 0 {
                            let prev = accepted_total.fetch_add(1, Ordering::AcqRel);
                            if prev >= max_connections as usize {
                                accepted_total.fetch_sub(1, Ordering::AcqRel);
                                // SAFETY: closing excess connection above `max_connections`.
                                unsafe { unix_sock::close(cfd) };
                                break;
                            }
                        } else {
                            accepted_total.fetch_add(1, Ordering::Relaxed);
                        }
                        let remote = format_peer_linux(&sa);

                        // OPT-2 NO-KA accept-and-read fast path: try one
                        // opportunistic non-blocking `recv()` immediately after
                        // `accept4()`. When a complete `Connection: close`
                        // request is already queued in the kernel socket buffer,
                        // serve + `send()` + `close()` immediately without
                        // calling `epoll_ctl(ADD)` or touching `conns[]`!
                        let mut pre_read_len: usize = 0;
                        // SAFETY: `cfd` is a newly accepted non-blocking socket; `tmp_read` is a 16 KiB stack buffer.
                        let rn0 = unsafe {
                            unix_sock::recv(
                                cfd,
                                tmp_read.as_mut_ptr() as *mut c_void,
                                tmp_read.len(),
                                0,
                            )
                        };
                        if rn0 > 0 {
                            let rn_u = rn0 as usize;
                            if let ParseOutcome::Ready(parsed) = parse_one_http_request(
                                &tmp_read[..rn_u],
                                opts.max_headers,
                                opts.max_body_bytes,
                                &mut hdr_scratch,
                                &mut scratch,
                            ) {
                                let consumed = parsed.consumed;
                                let has_trailing = consumed < rn_u;
                                let shutting = state.closed.load(Ordering::Relaxed)
                                    || (opts.watch_signals
                                        && super::super::shutdown::is_requested());
                                let more = opts.keep_alive
                                    && opts.idle_timeout_ms > 0
                                    && parsed.req_keep_alive
                                    && (opts.pipelining || !has_trailing)
                                    && !shutting
                                    && 1 < opts.max_reqs_per_conn;
                                if !more {
                                    fast_wbuf.clear();
                                    dispatch_and_encode(
                                        &parsed,
                                        &tmp_read[..rn_u],
                                        &hdr_scratch,
                                        &remote,
                                        has_trailing && !opts.pipelining,
                                        false,
                                        &router,
                                        &opts,
                                        &mut scratch,
                                        &invoker,
                                        &mut fast_wbuf,
                                    );
                                    reqs_since_sweep += 1;
                                    let mut wpos = 0usize;
                                    while wpos < fast_wbuf.len() {
                                        // SAFETY: `cfd` is valid; slice is within `fast_wbuf`.
                                        let wn = unsafe {
                                            unix_sock::send(
                                                cfd,
                                                fast_wbuf[wpos..].as_ptr() as *const c_void,
                                                fast_wbuf.len() - wpos,
                                                unix_sock::MSG_NOSIGNAL,
                                            )
                                        };
                                        if wn > 0 {
                                            wpos += wn as usize;
                                        } else if wn < 0
                                            && std::io::Error::last_os_error().kind()
                                                == std::io::ErrorKind::Interrupted
                                        {
                                            continue;
                                        } else {
                                            break;
                                        }
                                    }
                                    if wpos >= fast_wbuf.len() {
                                        // SAFETY: closing completed NO-KA socket directly (never added to epoll).
                                        unsafe { unix_sock::close(cfd) };
                                        continue;
                                    } else {
                                        // Partial write: hand remaining wbuf to epoll.
                                        let idx = cfd as usize;
                                        if idx >= conns.len() {
                                            conns.resize_with(idx + 1, || None);
                                        }
                                        let mut cev = unix_sock::EpollEvent {
                                            events: unix_sock::EPOLLIN
                                                | unix_sock::EPOLLOUT
                                                | unix_sock::EPOLLRDHUP
                                                | unix_sock::EPOLLERR,
                                            data: idx as u64,
                                        };
                                        // SAFETY: registering accepted non-blocking `cfd` into `epfd`.
                                        if unsafe {
                                            unix_sock::epoll_ctl(
                                                epfd,
                                                unix_sock::EPOLL_CTL_ADD,
                                                cfd,
                                                &mut cev,
                                            )
                                        } != 0
                                        {
                                            // SAFETY: closing socket if epoll registration failed.
                                            unsafe { unix_sock::close(cfd) };
                                            continue;
                                        }
                                        let mut wb = pop_buf(&mut buf_pool);
                                        wb.extend_from_slice(&fast_wbuf[wpos..]);
                                        conns[idx] = Some(EpollConn {
                                            fd: cfd,
                                            rbuf: pop_buf(&mut buf_pool),
                                            rpos: 0,
                                            wbuf: wb,
                                            wpos: 0,
                                            served: 1,
                                            closing: true,
                                            want_out: true,
                                            last_active_ms: now,
                                            req_start_ms: now,
                                            remote,
                                        });
                                        active_conns += 1;
                                        continue;
                                    }
                                } else {
                                    pre_read_len = rn_u;
                                }
                            } else {
                                pre_read_len = rn_u;
                            }
                        } else if rn0 == 0 {
                            // Peer closed immediately with zero bytes.
                            // SAFETY: closing EOF socket directly.
                            unsafe { unix_sock::close(cfd) };
                            continue;
                        }

                        let idx = cfd as usize;
                        if idx >= conns.len() {
                            conns.resize_with(idx + 1, || None);
                        }
                        let mut cev = unix_sock::EpollEvent {
                            events: unix_sock::EPOLLIN
                                | unix_sock::EPOLLRDHUP
                                | unix_sock::EPOLLERR,
                            data: idx as u64,
                        };
                        // SAFETY: registering accepted non-blocking `cfd` into `epfd`.
                        if unsafe {
                            unix_sock::epoll_ctl(epfd, unix_sock::EPOLL_CTL_ADD, cfd, &mut cev)
                        } != 0
                        {
                            // SAFETY: closing socket if epoll registration failed.
                            unsafe { unix_sock::close(cfd) };
                            continue;
                        }
                        let mut rb = pop_buf(&mut buf_pool);
                        let mut wb = pop_buf(&mut buf_pool);
                        let mut served_init = 0usize;
                        let mut rpos_init = 0usize;
                        let mut closing_init = false;
                        let rbuf_cap = reactor_rbuf_cap(opts.max_body_bytes);
                        if pre_read_len > 0
                            && !rbuf_append_capped(&mut rb, &tmp_read[..pre_read_len], rbuf_cap)
                        {
                            // Unreachable with the 16 KiB stack buffer and the
                            // >= 65 KiB cap, but never exceed the cap.
                            pre_read_len = 0;
                        }
                        if pre_read_len > 0 {
                            // Drain any already-complete requests immediately!
                            let max_batch = if opts.pipelining {
                                opts.max_pipeline
                            } else {
                                1
                            };
                            let mut batch = 0usize;
                            while batch < max_batch && rpos_init < rb.len() {
                                let slice = &rb[rpos_init..];
                                match parse_one_http_request(
                                    slice,
                                    opts.max_headers,
                                    opts.max_body_bytes,
                                    &mut hdr_scratch,
                                    &mut scratch,
                                ) {
                                    ParseOutcome::Ready(parsed) => {
                                        let consumed = parsed.consumed;
                                        let has_trailing = rpos_init + consumed < rb.len();
                                        let shutting = state.closed.load(Ordering::Relaxed)
                                            || (opts.watch_signals
                                                && super::super::shutdown::is_requested());
                                        let more = opts.keep_alive
                                            && opts.idle_timeout_ms > 0
                                            && parsed.req_keep_alive
                                            && (opts.pipelining || !has_trailing)
                                            && !shutting
                                            && served_init + 1 < opts.max_reqs_per_conn;
                                        dispatch_and_encode(
                                            &parsed,
                                            slice,
                                            &hdr_scratch,
                                            &remote,
                                            has_trailing && !opts.pipelining,
                                            more,
                                            &router,
                                            &opts,
                                            &mut scratch,
                                            &invoker,
                                            &mut wb,
                                        );
                                        rpos_init += consumed;
                                        served_init += 1;
                                        batch += 1;
                                        reqs_since_sweep += 1;
                                        if !more {
                                            closing_init = true;
                                            break;
                                        }
                                    }
                                    ParseOutcome::Incomplete => break,
                                    ParseOutcome::Err400(_) => {
                                        write_error_400(&mut wb);
                                        closing_init = true;
                                        break;
                                    }
                                    ParseOutcome::Err413 => {
                                        write_error_413(&mut wb, opts.max_body_bytes);
                                        closing_init = true;
                                        break;
                                    }
                                    ParseOutcome::Err431 => {
                                        write_error_431(&mut wb, opts.max_headers);
                                        closing_init = true;
                                        break;
                                    }
                                }
                            }
                            if rpos_init >= rb.len() {
                                rb.clear();
                                rpos_init = 0;
                            }
                            if !wb.is_empty() {
                                let mut wpos_init = 0usize;
                                while wpos_init < wb.len() {
                                    // SAFETY: `cfd` is valid; slice is within `wb`.
                                    let wn = unsafe {
                                        unix_sock::send(
                                            cfd,
                                            wb[wpos_init..].as_ptr() as *const c_void,
                                            wb.len() - wpos_init,
                                            unix_sock::MSG_NOSIGNAL,
                                        )
                                    };
                                    if wn > 0 {
                                        wpos_init += wn as usize;
                                    } else {
                                        break;
                                    }
                                }
                                if wpos_init >= wb.len() {
                                    wb.clear();
                                    if closing_init {
                                        // SAFETY: closing completed connection.
                                        unsafe { unix_sock::close(cfd) };
                                        recycle_buf(&mut buf_pool, rb);
                                        recycle_buf(&mut buf_pool, wb);
                                        continue;
                                    }
                                } else {
                                    wb.drain(..wpos_init);
                                    let mut mev = unix_sock::EpollEvent {
                                        events: unix_sock::EPOLLIN
                                            | unix_sock::EPOLLOUT
                                            | unix_sock::EPOLLRDHUP
                                            | unix_sock::EPOLLERR,
                                        data: idx as u64,
                                    };
                                    // SAFETY: arming EPOLLOUT for remaining bytes.
                                    unsafe {
                                        unix_sock::epoll_ctl(
                                            epfd,
                                            unix_sock::EPOLL_CTL_MOD,
                                            cfd,
                                            &mut mev,
                                        );
                                    }
                                }
                            }
                        }
                        let want_out_init = !wb.is_empty();
                        conns[idx] = Some(EpollConn {
                            fd: cfd,
                            rbuf: rb,
                            rpos: rpos_init,
                            wbuf: wb,
                            wpos: 0,
                            served: served_init,
                            closing: closing_init,
                            want_out: want_out_init,
                            last_active_ms: now,
                            req_start_ms: now,
                            remote,
                        });
                        active_conns += 1;
                    }
                    continue;
                }

                let idx = tag as usize;
                if idx >= conns.len() || conns[idx].is_none() {
                    continue;
                }

                if (mask & unix_sock::EPOLLERR) != 0 {
                    close_epoll_conn(epfd, &mut conns[idx], &mut buf_pool, &mut active_conns);
                    continue;
                }

                let mut should_close = false;
                let mut need_arm_out: Option<bool> = None;

                if let Some(conn) = conns[idx].as_mut() {
                    // 1. Flush any pending write buffer first if writable.
                    if (mask & unix_sock::EPOLLOUT) != 0 && conn.wpos < conn.wbuf.len() {
                        while conn.wpos < conn.wbuf.len() {
                            // SAFETY: `conn.fd` is valid; slice is within `conn.wbuf`.
                            let wn = unsafe {
                                unix_sock::send(
                                    conn.fd,
                                    conn.wbuf[conn.wpos..].as_ptr() as *const c_void,
                                    conn.wbuf.len() - conn.wpos,
                                    unix_sock::MSG_NOSIGNAL,
                                )
                            };
                            if wn > 0 {
                                conn.wpos += wn as usize;
                                conn.last_active_ms = now;
                            } else if wn < 0 {
                                let e = std::io::Error::last_os_error();
                                if e.kind() == std::io::ErrorKind::WouldBlock {
                                    break;
                                }
                                if e.kind() == std::io::ErrorKind::Interrupted {
                                    continue;
                                }
                                should_close = true;
                                break;
                            } else {
                                should_close = true;
                                break;
                            }
                        }
                        if conn.wpos >= conn.wbuf.len() {
                            conn.wbuf.clear();
                            conn.wpos = 0;
                            if conn.closing {
                                should_close = true;
                            } else if conn.want_out {
                                conn.want_out = false;
                                need_arm_out = Some(false);
                            }
                        }
                    }

                    // 2. Read incoming bytes and drain pipelined HTTP/1.1 requests.
                    if !should_close
                        && !conn.closing
                        && (mask
                            & (unix_sock::EPOLLIN | unix_sock::EPOLLRDHUP | unix_sock::EPOLLHUP))
                            != 0
                    {
                        let mut peer_eof = false;
                        loop {
                            // SAFETY: `conn.fd` is valid and `tmp_read` is a 16 KiB stack buffer.
                            let rn = unsafe {
                                unix_sock::recv(
                                    conn.fd,
                                    tmp_read.as_mut_ptr() as *mut c_void,
                                    tmp_read.len(),
                                    0,
                                )
                            };
                            if rn > 0 {
                                let rn_u = rn as usize;
                                let was_empty = conn.rbuf.is_empty();
                                if !rbuf_append_capped(
                                    &mut conn.rbuf,
                                    &tmp_read[..rn_u],
                                    reactor_rbuf_cap(opts.max_body_bytes),
                                ) {
                                    write_error_413(&mut conn.wbuf, opts.max_body_bytes);
                                    conn.closing = true;
                                    break;
                                }
                                if was_empty {
                                    conn.req_start_ms = now;
                                }
                                conn.last_active_ms = now;
                                // Level-triggered epoll: a short read (< 16 KiB) means
                                // the kernel recv queue is already drained — avoid a
                                // redundant `recv` -> `EAGAIN` syscall on every request.
                                if rn_u < tmp_read.len() {
                                    break;
                                }
                            } else if rn == 0 {
                                peer_eof = true;
                                break;
                            } else {
                                let e = std::io::Error::last_os_error();
                                if e.kind() == std::io::ErrorKind::WouldBlock {
                                    break;
                                }
                                if e.kind() == std::io::ErrorKind::Interrupted {
                                    continue;
                                }
                                should_close = true;
                                break;
                            }
                        }

                        if !should_close && !conn.closing {
                            let max_batch = if opts.pipelining {
                                opts.max_pipeline
                            } else {
                                1
                            };
                            let mut batch = 0usize;
                            while batch < max_batch && conn.rpos < conn.rbuf.len() {
                                let slice = &conn.rbuf[conn.rpos..];
                                match parse_one_http_request(
                                    slice,
                                    opts.max_headers,
                                    opts.max_body_bytes,
                                    &mut hdr_scratch,
                                    &mut scratch,
                                ) {
                                    ParseOutcome::Incomplete => break,
                                    ParseOutcome::Err400(_) => {
                                        if conn.served == 0 {
                                            write_error_400(&mut conn.wbuf);
                                        }
                                        conn.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Err413 => {
                                        write_error_413(&mut conn.wbuf, opts.max_body_bytes);
                                        conn.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Err431 => {
                                        write_error_431(&mut conn.wbuf, opts.max_headers);
                                        conn.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Ready(parsed) => {
                                        let consumed = parsed.consumed;
                                        let has_trailing = conn.rpos + consumed < conn.rbuf.len();
                                        let shutting = state.closed.load(Ordering::Relaxed)
                                            || (opts.watch_signals
                                                && super::super::shutdown::is_requested());
                                        let more = opts.keep_alive
                                            && opts.idle_timeout_ms > 0
                                            && parsed.req_keep_alive
                                            && (opts.pipelining || !has_trailing)
                                            && !shutting
                                            && conn.served + 1 < opts.max_reqs_per_conn;

                                        dispatch_and_encode(
                                            &parsed,
                                            slice,
                                            &hdr_scratch,
                                            &conn.remote,
                                            has_trailing && !opts.pipelining,
                                            more,
                                            &router,
                                            &opts,
                                            &mut scratch,
                                            &invoker,
                                            &mut conn.wbuf,
                                        );
                                        conn.rpos += consumed;
                                        conn.served += 1;
                                        batch += 1;
                                        reqs_since_sweep += 1;
                                        if !more {
                                            conn.closing = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if conn.rpos > 0 {
                                if conn.rpos >= conn.rbuf.len() {
                                    conn.rbuf.clear();
                                    conn.rpos = 0;
                                    conn.req_start_ms = now;
                                } else if conn.rpos >= 4096 {
                                    conn.rbuf.drain(..conn.rpos);
                                    conn.rpos = 0;
                                }
                            }
                        }

                        // 3. Coalesced single-syscall flush of all buffered responses!
                        if !should_close && conn.wpos < conn.wbuf.len() {
                            while conn.wpos < conn.wbuf.len() {
                                // SAFETY: `conn.fd` is valid; slice is within `conn.wbuf`.
                                let wn = unsafe {
                                    unix_sock::send(
                                        conn.fd,
                                        conn.wbuf[conn.wpos..].as_ptr() as *const c_void,
                                        conn.wbuf.len() - conn.wpos,
                                        unix_sock::MSG_NOSIGNAL,
                                    )
                                };
                                if wn > 0 {
                                    conn.wpos += wn as usize;
                                } else if wn < 0 {
                                    let e = std::io::Error::last_os_error();
                                    if e.kind() == std::io::ErrorKind::WouldBlock {
                                        break;
                                    }
                                    if e.kind() == std::io::ErrorKind::Interrupted {
                                        continue;
                                    }
                                    should_close = true;
                                    break;
                                } else {
                                    should_close = true;
                                    break;
                                }
                            }
                            if conn.wpos >= conn.wbuf.len() {
                                conn.wbuf.clear();
                                conn.wpos = 0;
                                if conn.closing {
                                    should_close = true;
                                } else if conn.want_out {
                                    conn.want_out = false;
                                    need_arm_out = Some(false);
                                }
                            } else if !conn.want_out {
                                conn.want_out = true;
                                need_arm_out = Some(true);
                            }
                        }

                        if !should_close && peer_eof && conn.wbuf.is_empty() {
                            should_close = true;
                        }
                    }

                    if !should_close {
                        if let Some(arm_out) = need_arm_out {
                            let mut mev = unix_sock::EpollEvent {
                                events: unix_sock::EPOLLIN
                                    | unix_sock::EPOLLRDHUP
                                    | unix_sock::EPOLLERR
                                    | if arm_out { unix_sock::EPOLLOUT } else { 0 },
                                data: idx as u64,
                            };
                            // SAFETY: updating interest mask on open `conn.fd` in `epfd`.
                            unsafe {
                                unix_sock::epoll_ctl(
                                    epfd,
                                    unix_sock::EPOLL_CTL_MOD,
                                    conn.fd,
                                    &mut mev,
                                );
                            }
                        }
                    }
                }

                if should_close {
                    close_epoll_conn(epfd, &mut conns[idx], &mut buf_pool, &mut active_conns);
                }
            }

            // Reclaim AOT temporary boxes & poll cooperative GC safepoints cleanly.
            if reqs_since_sweep >= 256 {
                reqs_since_sweep = 0;
                crate::native::rt::aot_reactor_sweep();
                crate::sched::gc_safepoint_poll();
            }

            // Periodic idle / slowloris timeout sweep (zero `setsockopt` syscalls!).
            if now - last_sweep_ms >= 50 {
                last_sweep_ms = now;
                if reqs_since_sweep > 0 {
                    reqs_since_sweep = 0;
                    crate::native::rt::aot_reactor_sweep();
                }
                crate::sched::gc_safepoint_poll();
                for slot in conns.iter_mut() {
                    let expired = if let Some(c) = slot.as_ref() {
                        let has_pending_req = c.rpos < c.rbuf.len() || c.served == 0;
                        if has_pending_req {
                            opts.io_timeout_ms > 0 && now - c.req_start_ms >= opts.io_timeout_ms
                        } else {
                            opts.idle_timeout_ms > 0
                                && now - c.last_active_ms >= opts.idle_timeout_ms
                        }
                    } else {
                        false
                    };
                    if expired {
                        close_epoll_conn(epfd, slot, &mut buf_pool, &mut active_conns);
                    }
                }
            }
        }

        for slot in conns.iter_mut() {
            close_epoll_conn(epfd, slot, &mut buf_pool, &mut active_conns);
        }
        crate::native::rt::aot_reactor_sweep();
        // SAFETY: closing private `epfd` on worker exit.
        unsafe { unix_sock::close(epfd) };
        Ok(())
    }

    #[cfg(all(not(target_os = "linux"), not(target_arch = "wasm32")))]
    struct PollConn {
        stream: TcpStream,
        rbuf: Vec<u8>,
        rpos: usize,
        wbuf: Vec<u8>,
        wpos: usize,
        served: usize,
        closing: bool,
        last_active_ms: i64,
        req_start_ms: i64,
        remote: ThinArcStr,
    }

    #[cfg(all(not(target_os = "linux"), not(target_arch = "wasm32")))]
    #[allow(clippy::too_many_arguments)]
    fn run_portable_poll_worker(
        listener: Arc<TcpListener>,
        state: Arc<ListenerState>,
        router: Arc<CompiledRouter>,
        opts: ReactorOpts,
        max_connections: i64,
        accepted_total: Arc<AtomicUsize>,
        invoker: super::super::eventloop::CallbackInvoker,
    ) -> Result<(), String> {
        let _ = listener.set_nonblocking(true);
        let _date_guard = ReactorDateGuard::enter();
        let mut conns: Vec<PollConn> = Vec::with_capacity(64);
        let mut scratch = ReactorScratch::new();
        let mut hdr_scratch: Vec<(KeyStr, (usize, usize))> = Vec::with_capacity(16);
        let mut tmp_read = [0u8; 16384];
        let mut accepting = true;
        let mut drain_deadline_ms: Option<i64> = None;
        let mut reqs_since_sweep = 0usize;

        loop {
            let stop_requested = state.closed.load(Ordering::Acquire)
                || (opts.watch_signals && super::super::shutdown::is_requested())
                || (max_connections >= 0
                    && accepted_total.load(Ordering::Acquire) >= max_connections as usize);
            if stop_requested && accepting {
                accepting = false;
                if opts.drain_ms > 0 && !conns.is_empty() {
                    drain_deadline_ms = Some(crate::sched::now_ms() + opts.drain_ms);
                }
            }
            if !accepting {
                if conns.is_empty() {
                    break;
                }
                if let Some(dl) = drain_deadline_ms {
                    if crate::sched::now_ms() >= dl {
                        break;
                    }
                } else if opts.drain_ms == 0 {
                    break;
                }
            }

            // Build pollfd array: slot 0 = listener (if accepting), then active conns.
            let mut pfds: Vec<sys::PollFd> = Vec::with_capacity(conns.len() + 1);
            let listen_offset = if accepting {
                #[cfg(windows)]
                let lfd = {
                    use std::os::windows::io::AsRawSocket;
                    listener.as_raw_socket() as usize
                };
                #[cfg(unix)]
                let lfd = {
                    use std::os::unix::io::AsRawFd;
                    listener.as_raw_fd()
                };
                pfds.push(sys::PollFd {
                    fd: lfd,
                    events: sys::POLLIN,
                    revents: 0,
                });
                1
            } else {
                0
            };

            for c in &conns {
                #[cfg(windows)]
                let cfd = {
                    use std::os::windows::io::AsRawSocket;
                    c.stream.as_raw_socket() as usize
                };
                #[cfg(unix)]
                let cfd = {
                    use std::os::unix::io::AsRawFd;
                    c.stream.as_raw_fd()
                };
                let mut ev = sys::POLLIN;
                if c.wpos < c.wbuf.len() {
                    ev |= sys::POLLOUT;
                }
                pfds.push(sys::PollFd {
                    fd: cfd,
                    events: ev,
                    revents: 0,
                });
            }

            let wait_ms = if !accepting { 10 } else { 25 };
            if !pfds.is_empty() {
                let _blocked = crate::sched::enter_blocked();
                #[cfg(windows)]
                {
                    // SAFETY: `pfds` is a valid mutable WSAPOLLFD slice of exact length `pfds.len()`.
                    let _ = unsafe { sys::WSAPoll(pfds.as_mut_ptr(), pfds.len() as u32, wait_ms) };
                }
                #[cfg(unix)]
                {
                    // SAFETY: `pfds` is a valid mutable pollfd slice of exact length `pfds.len()`.
                    let _ =
                        unsafe { sys::poll(pfds.as_mut_ptr(), pfds.len() as sys::Nfds, wait_ms) };
                }
            }

            let now = crate::sched::now_ms();
            refresh_tl_http_date_now();
            if accepting && !pfds.is_empty() && (pfds[0].revents & sys::POLLIN) != 0 {
                loop {
                    if max_connections >= 0
                        && accepted_total.load(Ordering::Acquire) >= max_connections as usize
                    {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_nonblocking(true);
                            accepted_total.fetch_add(1, Ordering::AcqRel);
                            conns.push(PollConn {
                                stream,
                                rbuf: Vec::with_capacity(8192),
                                rpos: 0,
                                wbuf: Vec::with_capacity(8192),
                                wpos: 0,
                                served: 0,
                                closing: false,
                                last_active_ms: now,
                                req_start_ms: now,
                                remote: ThinArcStr::from(peer.to_string()),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }

            let old_len = pfds.len().saturating_sub(listen_offset);
            let mut i = 0usize;
            while i < conns.len() {
                let rev = if i < old_len {
                    pfds[listen_offset + i].revents
                } else {
                    0
                };
                let mut drop_conn = (rev & sys::POLLERR_HUP) != 0 && (rev & sys::POLLIN) == 0;
                if !drop_conn {
                    let c = &mut conns[i];
                    if (rev & sys::POLLOUT) != 0 && c.wpos < c.wbuf.len() {
                        while c.wpos < c.wbuf.len() {
                            match c.stream.write(&c.wbuf[c.wpos..]) {
                                Ok(0) => {
                                    drop_conn = true;
                                    break;
                                }
                                Ok(n) => {
                                    c.wpos += n;
                                    c.last_active_ms = now;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(_) => {
                                    drop_conn = true;
                                    break;
                                }
                            }
                        }
                        if c.wpos >= c.wbuf.len() {
                            c.wbuf.clear();
                            c.wpos = 0;
                            if c.closing {
                                drop_conn = true;
                            }
                        }
                    }

                    if !drop_conn && !c.closing && (rev & (sys::POLLIN | sys::POLLERR_HUP)) != 0 {
                        let mut peer_eof = false;
                        loop {
                            match c.stream.read(&mut tmp_read) {
                                Ok(0) => {
                                    peer_eof = true;
                                    break;
                                }
                                Ok(n) => {
                                    let was_empty = c.rbuf.is_empty();
                                    if !rbuf_append_capped(
                                        &mut c.rbuf,
                                        &tmp_read[..n],
                                        reactor_rbuf_cap(opts.max_body_bytes),
                                    ) {
                                        write_error_413(&mut c.wbuf, opts.max_body_bytes);
                                        c.closing = true;
                                        break;
                                    }
                                    if was_empty {
                                        c.req_start_ms = now;
                                    }
                                    c.last_active_ms = now;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(_) => {
                                    drop_conn = true;
                                    break;
                                }
                            }
                        }

                        if !drop_conn && !c.closing {
                            let max_batch = if opts.pipelining {
                                opts.max_pipeline
                            } else {
                                1
                            };
                            let mut batch = 0usize;
                            while batch < max_batch && c.rpos < c.rbuf.len() {
                                let slice = &c.rbuf[c.rpos..];
                                match parse_one_http_request(
                                    slice,
                                    opts.max_headers,
                                    opts.max_body_bytes,
                                    &mut hdr_scratch,
                                    &mut scratch,
                                ) {
                                    ParseOutcome::Incomplete => break,
                                    ParseOutcome::Err400(_) => {
                                        if c.served == 0 {
                                            write_error_400(&mut c.wbuf);
                                        }
                                        c.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Err413 => {
                                        write_error_413(&mut c.wbuf, opts.max_body_bytes);
                                        c.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Err431 => {
                                        write_error_431(&mut c.wbuf, opts.max_headers);
                                        c.closing = true;
                                        break;
                                    }
                                    ParseOutcome::Ready(parsed) => {
                                        let consumed = parsed.consumed;
                                        let has_trailing = c.rpos + consumed < c.rbuf.len();
                                        let shutting = state.closed.load(Ordering::Relaxed)
                                            || (opts.watch_signals
                                                && super::super::shutdown::is_requested());
                                        let more = opts.keep_alive
                                            && opts.idle_timeout_ms > 0
                                            && parsed.req_keep_alive
                                            && (opts.pipelining || !has_trailing)
                                            && !shutting
                                            && c.served + 1 < opts.max_reqs_per_conn;

                                        dispatch_and_encode(
                                            &parsed,
                                            slice,
                                            &hdr_scratch,
                                            &c.remote,
                                            has_trailing && !opts.pipelining,
                                            more,
                                            &router,
                                            &opts,
                                            &mut scratch,
                                            &invoker,
                                            &mut c.wbuf,
                                        );
                                        c.rpos += consumed;
                                        c.served += 1;
                                        batch += 1;
                                        reqs_since_sweep += 1;
                                        if !more {
                                            c.closing = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if c.rpos > 0 {
                                if c.rpos >= c.rbuf.len() {
                                    c.rbuf.clear();
                                    c.rpos = 0;
                                    c.req_start_ms = now;
                                } else if c.rpos >= 4096 {
                                    c.rbuf.drain(..c.rpos);
                                    c.rpos = 0;
                                }
                            }
                        }

                        if !drop_conn && c.wpos < c.wbuf.len() {
                            while c.wpos < c.wbuf.len() {
                                match c.stream.write(&c.wbuf[c.wpos..]) {
                                    Ok(0) => {
                                        drop_conn = true;
                                        break;
                                    }
                                    Ok(n) => c.wpos += n,
                                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                    Err(_) => {
                                        drop_conn = true;
                                        break;
                                    }
                                }
                            }
                            if c.wpos >= c.wbuf.len() {
                                c.wbuf.clear();
                                c.wpos = 0;
                                if c.closing {
                                    drop_conn = true;
                                }
                            }
                        }

                        if !drop_conn && peer_eof && c.wbuf.is_empty() {
                            drop_conn = true;
                        }
                    }

                    if !drop_conn {
                        let has_pending_req = c.rpos < c.rbuf.len() || c.served == 0;
                        if has_pending_req {
                            if opts.io_timeout_ms > 0 && now - c.req_start_ms >= opts.io_timeout_ms
                            {
                                drop_conn = true;
                            }
                        } else if opts.idle_timeout_ms > 0
                            && now - c.last_active_ms >= opts.idle_timeout_ms
                        {
                            drop_conn = true;
                        }
                    }
                }

                if drop_conn {
                    conns.swap_remove(i);
                } else {
                    i += 1;
                }
            }

            if reqs_since_sweep >= 32 {
                reqs_since_sweep = 0;
                crate::native::rt::aot_reactor_sweep();
                crate::sched::gc_safepoint_poll();
            }
        }
        crate::native::rt::aot_reactor_sweep();
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn serve_reactor(
        listener_id: i64,
        state: Arc<ListenerState>,
        routes_val: &Value,
        mw_val: &Value,
        fallback_val: &Value,
        opts_val: &Value,
        max_connections: i64,
        invoker: super::super::eventloop::CallbackInvoker,
    ) -> Result<usize, String> {
        let router = Arc::new(CompiledRouter::compile(routes_val, mw_val, fallback_val));
        let opts = ReactorOpts::parse(opts_val, router.has_routes);
        let accepted_total = Arc::new(AtomicUsize::new(0));

        #[cfg(target_os = "linux")]
        {
            let worker_count = if max_connections < 0 && state.reuse_port {
                opts.workers
            } else {
                1
            };
            let local_addr = state
                .listener
                .local_addr()
                .map_err(|e| format!("http_serve_reactor: local_addr failed: {}", e))?;

            let mut handles = Vec::new();
            if worker_count > 1 {
                crate::value::mark_multithreaded();
                for wid in 1..worker_count {
                    match bind_socket_addr_unix(local_addr, true, 4096, true) {
                        Ok((w_listener, _)) => {
                            let st_c = state.clone();
                            let rt_c = router.clone();
                            let op_c = opts.clone();
                            let ac_c = accepted_total.clone();
                            let inv_c = invoker.clone();
                            let h = std::thread::Builder::new()
                                .name(format!("spid3r-http-reactor-{}", wid))
                                .spawn(move || {
                                    let _ = run_linux_epoll_worker(
                                        wid,
                                        w_listener,
                                        st_c,
                                        rt_c,
                                        op_c,
                                        max_connections,
                                        ac_c,
                                        inv_c,
                                    );
                                })
                                .map_err(|e| format!("http_serve_reactor: spawn failed: {}", e))?;
                            handles.push(h);
                        }
                        Err(_) => break,
                    }
                }
            }

            let l0 = state
                .listener
                .try_clone()
                .map_err(|e| format!("http_serve_reactor: clone listener failed: {}", e))?;
            let r0 = run_linux_epoll_worker(
                0,
                l0,
                state.clone(),
                router,
                opts.clone(),
                max_connections,
                accepted_total.clone(),
                invoker,
            );
            for h in handles {
                let _ = h.join();
            }
            if opts.watch_signals && super::super::shutdown::is_requested() {
                state.closed.store(true, Ordering::Release);
                let _ = table().lock().unwrap().remove(&listener_id);
            }
            r0?;
            Ok(accepted_total.load(Ordering::Acquire))
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = listener_id;
            run_portable_poll_worker(
                state.listener.clone(),
                state.clone(),
                router,
                opts.clone(),
                max_connections,
                accepted_total.clone(),
                invoker,
            )?;
            if opts.watch_signals && super::super::shutdown::is_requested() {
                state.closed.store(true, Ordering::Release);
                let _ = table().lock().unwrap().remove(&listener_id);
            }
            Ok(accepted_total.load(Ordering::Acquire))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod yamring_rt {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::value::IoBufData;

    #[allow(dead_code)]
    pub const SYS_CLOSE: usize = 7;
    #[allow(dead_code)]
    pub const SYS_YAMRING_SETUP: usize = 132;
    #[allow(dead_code)]
    pub const SYS_YAMRING_ENTER: usize = 133;
    #[allow(dead_code)]
    pub const SYS_YAMRING_CTL: usize = 134;
    #[allow(dead_code)]
    pub const SYS_SENDFILE: usize = 135;

    pub const OP_NOP: u8 = 0;
    pub const OP_RECV: u8 = 2;
    pub const OP_SEND: u8 = 3;
    pub const OP_READ: u8 = 4;
    pub const OP_WRITE: u8 = 5;
    pub const OP_POLL_ADD: u8 = 7;
    pub const OP_FSYNC: u8 = 10;

    pub const SQE_OFFSET: u8 = 1 << 2;

    #[allow(dead_code)]
    pub const ENTER_GETEVENTS: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct YamRingSqe {
        pub opcode: u8,
        pub flags: u8,
        pub buf_index: u16,
        pub fd: i32,
        pub addr: u64,
        pub addr2: u64,
        pub len: u32,
        pub rw_flags: u32,
        pub user_data: u64,
        pub pad: [u8; 16],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct YamRingCqe {
        pub user_data: u64,
        pub res: i32,
        pub flags: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    pub struct YamRingSharedHdr {
        pub sq_head: AtomicU32,
        pub sq_tail: AtomicU32,
        pub sq_mask: u32,
        pub sq_entries: u32,
        pub cq_head: AtomicU32,
        pub cq_tail: AtomicU32,
        pub cq_mask: u32,
        pub cq_entries: u32,
        pub dropped: u32,
        pub flags: u32,
        pub total_submitted: u64,
        pub total_completed: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    pub struct YamRingParams {
        pub sq_entries: u32,
        pub cq_entries: u32,
        pub flags: u32,
        pub ring_pages: u32,
        pub ring_user_addr: u64,
        pub sqes_offset: u64,
        pub cqes_offset: u64,
        pub sq_size: u64,
        pub cq_size: u64,
    }

    struct PendingIoBuf {
        user_data: u64,
        #[allow(dead_code)]
        is_recv: bool,
        buf: Arc<IoBufData>,
    }

    struct HostSqOp {
        sqe: YamRingSqe,
        sock_id: Option<i64>,
        file_id: Option<i64>,
    }

    struct RingInstance {
        kernel_fd: i32,
        #[allow(dead_code)]
        params: YamRingParams,
        pending_bufs: Vec<PendingIoBuf>,
        staged_sqes: Vec<YamRingSqe>,
        host_sq: Vec<HostSqOp>,
        host_cq: VecDeque<YamRingCqe>,
    }

    fn rings() -> &'static Mutex<HashMap<i64, Arc<Mutex<RingInstance>>>> {
        static RINGS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<RingInstance>>>>> = OnceLock::new();
        RINGS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    static NEXT_RING_ID: AtomicI64 = AtomicI64::new(1);

    #[allow(dead_code)]
    pub(crate) fn is_yamos_kernel() -> bool {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            static IS_YAMOS: OnceLock<bool> = OnceLock::new();
            *IS_YAMOS.get_or_init(|| {
                std::fs::read_to_string("/proc/version")
                    .map(|s| s.contains("YamKernel") || s.contains("YamOS"))
                    .unwrap_or(false)
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            false
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[inline]
    fn raw_syscall4(nr: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
        let mut ret: isize;
        // SAFETY: Caller verified `is_yamos_kernel()` and passed valid YamOS syscall arguments.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") nr as isize => ret,
                in("rdi") a1,
                in("rsi") a2,
                in("rdx") a3,
                in("r10") a4,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[inline]
    fn raw_syscall1(nr: usize, a1: usize) -> isize {
        raw_syscall4(nr, a1, 0, 0, 0)
    }

    #[allow(dead_code)]
    pub(crate) fn yamos_sendfile(out_fd: i32, in_fd: i32, len: usize) -> isize {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            if is_yamos_kernel() && out_fd >= 0 && in_fd >= 0 {
                return raw_syscall4(SYS_SENDFILE, out_fd as usize, in_fd as usize, 0, len);
            }
        }
        let _ = (out_fd, in_fd, len);
        -1
    }

    fn resolve_fd_or_sock(handle_or_fd: i64) -> (i32, Option<i64>) {
        #[cfg(unix)]
        if let Some(fd) = super::raw_fd_of(handle_or_fd) {
            return (fd, Some(handle_or_fd));
        }
        #[cfg(windows)]
        if let Some(fd) = super::raw_fd_of(handle_or_fd) {
            return (fd as i32, Some(handle_or_fd));
        }
        (handle_or_fd as i32, None)
    }

    fn resolve_fd_or_file(handle_or_fd: i64) -> (i32, Option<i64>) {
        #[cfg(unix)]
        if let Some(fd) = super::super::file::raw_fd_of_file(handle_or_fd) {
            return (fd, Some(handle_or_fd));
        }
        #[cfg(not(unix))]
        if super::super::file::has_handle(handle_or_fd) {
            return (handle_or_fd as i32, Some(handle_or_fd));
        }
        (handle_or_fd as i32, None)
    }

    pub fn open_ring(entries: u32) -> Result<i64, String> {
        let cap = entries.clamp(8, 4096).next_power_of_two();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if is_yamos_kernel() {
            let mut params = YamRingParams {
                sq_entries: cap,
                cq_entries: cap.saturating_mul(2),
                ..Default::default()
            };
            let fd = raw_syscall4(
                SYS_YAMRING_SETUP,
                cap as usize,
                (&mut params as *mut YamRingParams) as usize,
                0,
                0,
            );
            if fd < 0 {
                return Err(format!("yamring_open failed with errno {}", -fd));
            }
            let id = NEXT_RING_ID.fetch_add(1, Ordering::Relaxed);
            let inst = Arc::new(Mutex::new(RingInstance {
                kernel_fd: fd as i32,
                params,
                pending_bufs: Vec::new(),
                staged_sqes: Vec::with_capacity(cap as usize),
                host_sq: Vec::new(),
                host_cq: VecDeque::new(),
            }));
            rings().lock().unwrap().insert(id, inst);
            return Ok(id);
        }

        let id = NEXT_RING_ID.fetch_add(1, Ordering::Relaxed);
        let inst = Arc::new(Mutex::new(RingInstance {
            kernel_fd: -1,
            params: YamRingParams {
                sq_entries: cap,
                cq_entries: cap.saturating_mul(2),
                ..Default::default()
            },
            pending_bufs: Vec::new(),
            staged_sqes: Vec::with_capacity(cap as usize),
            host_sq: Vec::with_capacity(cap as usize),
            host_cq: VecDeque::with_capacity(cap as usize * 2),
        }));
        rings().lock().unwrap().insert(id, inst);
        Ok(id)
    }

    fn get_ring(id: i64, who: &str) -> Result<Arc<Mutex<RingInstance>>, String> {
        rings()
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("{}: ring {} is not open", who, id))
    }

    pub fn submit_poll(
        ring_id: i64,
        handle_or_fd: i64,
        events: u32,
        user_data: u64,
    ) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_poll")?;
        let (fd, sock_id) = resolve_fd_or_sock(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_poll: invalid descriptor".into());
        }
        let sqe = YamRingSqe {
            opcode: OP_POLL_ADD,
            fd,
            rw_flags: if events == 0 { 1 } else { events },
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id,
                file_id: None,
            });
        }
        Ok(())
    }

    pub fn submit_send_iobuf(
        ring_id: i64,
        handle_or_fd: i64,
        buf: Arc<IoBufData>,
        user_data: u64,
    ) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_send_iobuf")?;
        let (fd, sock_id) = resolve_fd_or_sock(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_send_iobuf: invalid descriptor".into());
        }
        let (addr, len) = {
            let guard = buf.inner.lock().unwrap();
            let ptr = guard.slab.as_slice().as_ptr() as u64;
            (ptr, guard.len.min(u32::MAX as usize) as u32)
        };
        let sqe = YamRingSqe {
            opcode: OP_SEND,
            fd,
            addr,
            len,
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        g.pending_bufs.push(PendingIoBuf {
            user_data,
            is_recv: false,
            buf,
        });
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id,
                file_id: None,
            });
        }
        Ok(())
    }

    pub fn submit_recv_iobuf(
        ring_id: i64,
        handle_or_fd: i64,
        buf: Arc<IoBufData>,
        max_len: usize,
        user_data: u64,
    ) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_recv_iobuf")?;
        let (fd, sock_id) = resolve_fd_or_sock(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_recv_iobuf: invalid descriptor".into());
        }
        let (addr, cap) = {
            let mut guard = buf.inner.lock().unwrap();
            let cap = guard.slab.capacity().min(max_len).min(u32::MAX as usize);
            let ptr = guard.slab.as_mut_slice().as_mut_ptr() as u64;
            (ptr, cap as u32)
        };
        let sqe = YamRingSqe {
            opcode: OP_RECV,
            fd,
            addr,
            len: cap,
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        g.pending_bufs.push(PendingIoBuf {
            user_data,
            is_recv: true,
            buf,
        });
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id,
                file_id: None,
            });
        }
        Ok(())
    }

    pub fn submit_pread_iobuf(
        ring_id: i64,
        handle_or_fd: i64,
        buf: Arc<IoBufData>,
        max_len: usize,
        offset: u64,
        user_data: u64,
    ) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_pread_iobuf")?;
        let (fd, file_id) = resolve_fd_or_file(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_pread_iobuf: invalid descriptor".into());
        }
        let (addr, cap) = {
            let mut guard = buf.inner.lock().unwrap();
            let cap = guard.slab.capacity().min(max_len).min(u32::MAX as usize);
            let ptr = guard.slab.as_mut_slice().as_mut_ptr() as u64;
            (ptr, cap as u32)
        };
        let sqe = YamRingSqe {
            opcode: OP_READ,
            flags: SQE_OFFSET,
            fd,
            addr,
            addr2: offset,
            len: cap,
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        g.pending_bufs.push(PendingIoBuf {
            user_data,
            is_recv: true,
            buf,
        });
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id: None,
                file_id,
            });
        }
        Ok(())
    }

    pub fn submit_pwrite_iobuf(
        ring_id: i64,
        handle_or_fd: i64,
        buf: Arc<IoBufData>,
        offset: u64,
        user_data: u64,
    ) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_pwrite_iobuf")?;
        let (fd, file_id) = resolve_fd_or_file(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_pwrite_iobuf: invalid descriptor".into());
        }
        let (addr, len) = {
            let guard = buf.inner.lock().unwrap();
            let ptr = guard.slab.as_slice().as_ptr() as u64;
            (ptr, guard.len.min(u32::MAX as usize) as u32)
        };
        let sqe = YamRingSqe {
            opcode: OP_WRITE,
            flags: SQE_OFFSET,
            fd,
            addr,
            addr2: offset,
            len,
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        g.pending_bufs.push(PendingIoBuf {
            user_data,
            is_recv: false,
            buf,
        });
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id: None,
                file_id,
            });
        }
        Ok(())
    }

    pub fn submit_fsync(ring_id: i64, handle_or_fd: i64, user_data: u64) -> Result<(), String> {
        let ring = get_ring(ring_id, "yamring_submit_fsync")?;
        let (fd, file_id) = resolve_fd_or_file(handle_or_fd);
        if fd < 0 {
            return Err("yamring_submit_fsync: invalid descriptor".into());
        }
        let sqe = YamRingSqe {
            opcode: OP_FSYNC,
            fd,
            user_data,
            ..Default::default()
        };
        let mut g = ring.lock().unwrap();
        if g.kernel_fd >= 0 {
            g.staged_sqes.push(sqe);
        } else {
            g.host_sq.push(HostSqOp {
                sqe,
                sock_id: None,
                file_id,
            });
        }
        Ok(())
    }

    pub fn enter_ring(ring_id: i64, to_submit: u32, _min_complete: u32) -> Result<i64, String> {
        let ring = get_ring(ring_id, "yamring_enter")?;
        let mut g = ring.lock().unwrap();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if g.kernel_fd >= 0 && g.params.ring_user_addr != 0 {
            let hdr_ptr = g.params.ring_user_addr as *mut YamRingSharedHdr;
            let sqes_ptr = (g.params.ring_user_addr + g.params.sqes_offset) as *mut YamRingSqe;
            let mut pushed = 0u32;
            let staged = std::mem::take(&mut g.staged_sqes);
            let max_push = if to_submit == 0 {
                staged.len()
            } else {
                staged.len().min(to_submit as usize)
            };
            // SAFETY: `ring_user_addr` points to the active kernel-mapped shared YamRing region.
            let (sq_mask, sq_entries) = unsafe { ((*hdr_ptr).sq_mask, (*hdr_ptr).sq_entries) };
            for (idx, sqe) in staged.into_iter().enumerate() {
                if idx >= max_push {
                    g.staged_sqes.push(sqe);
                    continue;
                }
                // SAFETY: `hdr_ptr` and `sqes_ptr` are within the mapped ring sized by `sq_entries`.
                let pushed_ok = unsafe {
                    let head = (*hdr_ptr).sq_head.load(Ordering::Acquire);
                    let tail = (*hdr_ptr).sq_tail.load(Ordering::Relaxed);
                    if tail.wrapping_sub(head) < sq_entries {
                        let slot = (tail & sq_mask) as usize;
                        sqes_ptr.add(slot).write(sqe);
                        (*hdr_ptr)
                            .sq_tail
                            .store(tail.wrapping_add(1), Ordering::Release);
                        true
                    } else {
                        false
                    }
                };
                if pushed_ok {
                    pushed += 1;
                } else {
                    g.staged_sqes.push(sqe);
                }
            }
            let flags = if _min_complete > 0 {
                ENTER_GETEVENTS
            } else {
                0
            };
            let rc = raw_syscall4(
                SYS_YAMRING_ENTER,
                g.kernel_fd as usize,
                pushed as usize,
                _min_complete as usize,
                flags as usize,
            );
            if rc < 0 {
                return Err(format!("yamring_enter failed with errno {}", -rc));
            }
            return Ok(rc as i64);
        }

        // Portable host fallback: run staged operations directly on host sockets
        let take_n = if to_submit == 0 {
            g.host_sq.len()
        } else {
            g.host_sq.len().min(to_submit as usize)
        };
        let ops: Vec<HostSqOp> = g.host_sq.drain(..take_n).collect();
        let mut completed = 0i64;
        for op in ops {
            let sqe = op.sqe;
            let res: i32 = match sqe.opcode {
                OP_NOP => 0,
                OP_POLL_ADD => {
                    if let Some(sid) = op.sock_id {
                        match super::probe_readable(sid, "yamring_enter") {
                            Ok(true) => 1,
                            Ok(false) => 4, // POLLOUT fallback
                            Err(_) => -9,
                        }
                    } else {
                        1
                    }
                }
                OP_SEND => {
                    if let Some(sid) = op.sock_id {
                        if let Ok(conn) = super::get_stream(sid, "yamring_enter") {
                            if let Some(pbuf) = g
                                .pending_bufs
                                .iter()
                                .find(|p| p.user_data == sqe.user_data && !p.is_recv)
                            {
                                let guard = pbuf.buf.inner.lock().unwrap();
                                let n = (sqe.len as usize).min(guard.len);
                                let mut st = conn.stream.lock().unwrap();
                                match std::io::Write::write(&mut *st, &guard.slab.as_slice()[..n]) {
                                    Ok(w) => w as i32,
                                    Err(_) => -11,
                                }
                            } else {
                                -22
                            }
                        } else {
                            -9
                        }
                    } else {
                        -9
                    }
                }
                OP_RECV => {
                    if let Some(sid) = op.sock_id {
                        if let Ok(conn) = super::get_stream(sid, "yamring_enter") {
                            if let Some(pbuf) = g
                                .pending_bufs
                                .iter()
                                .find(|p| p.user_data == sqe.user_data && p.is_recv)
                            {
                                let mut guard = pbuf.buf.inner.lock().unwrap();
                                let cap = (sqe.len as usize).min(guard.slab.capacity());
                                let mut st = conn.stream.lock().unwrap();
                                match std::io::Read::read(
                                    &mut *st,
                                    &mut guard.slab.as_mut_slice()[..cap],
                                ) {
                                    Ok(r) => {
                                        guard.len = r;
                                        r as i32
                                    }
                                    Err(_) => -11,
                                }
                            } else {
                                -22
                            }
                        } else {
                            -9
                        }
                    } else {
                        -9
                    }
                }
                OP_READ => {
                    if let Some(fid) = op.file_id {
                        if let Some(pbuf) = g
                            .pending_bufs
                            .iter()
                            .find(|p| p.user_data == sqe.user_data && p.is_recv)
                        {
                            let mut guard = pbuf.buf.inner.lock().unwrap();
                            let cap = (sqe.len as usize).min(guard.slab.capacity());
                            match super::super::file::pread_handle_into(
                                fid,
                                &mut guard.slab.as_mut_slice()[..cap],
                                sqe.addr2,
                            ) {
                                Ok(r) => {
                                    guard.len = r;
                                    guard.cursor = 0;
                                    r as i32
                                }
                                Err(_) => -5,
                            }
                        } else {
                            -22
                        }
                    } else {
                        -9
                    }
                }
                OP_WRITE => {
                    if let Some(fid) = op.file_id {
                        if let Some(pbuf) = g
                            .pending_bufs
                            .iter()
                            .find(|p| p.user_data == sqe.user_data && !p.is_recv)
                        {
                            let guard = pbuf.buf.inner.lock().unwrap();
                            let n = (sqe.len as usize).min(guard.len);
                            match super::super::file::pwrite_handle_from(
                                fid,
                                &guard.slab.as_slice()[..n],
                                sqe.addr2,
                            ) {
                                Ok(w) => w as i32,
                                Err(_) => -5,
                            }
                        } else {
                            -22
                        }
                    } else {
                        -9
                    }
                }
                OP_FSYNC => {
                    if let Some(fid) = op.file_id {
                        match super::super::file::fdatasync_handle(fid) {
                            Ok(()) => 0,
                            Err(_) => -5,
                        }
                    } else {
                        -9
                    }
                }
                _ => -22,
            };
            g.host_cq.push_back(YamRingCqe {
                user_data: sqe.user_data,
                res,
                flags: 0,
            });
            completed += 1;
        }
        Ok(completed)
    }

    pub fn drain_cqes(ring_id: i64, max_cqes: usize) -> Result<Vec<YamRingCqe>, String> {
        let ring = get_ring(ring_id, "yamring_drain_cqe")?;
        let mut g = ring.lock().unwrap();
        let mut out = Vec::new();
        let limit = max_cqes.clamp(1, 4096);

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if g.kernel_fd >= 0 && g.params.ring_user_addr != 0 {
            let hdr_ptr = g.params.ring_user_addr as *mut YamRingSharedHdr;
            let cqes_ptr = (g.params.ring_user_addr + g.params.cqes_offset) as *const YamRingCqe;
            // SAFETY: `hdr_ptr` and `cqes_ptr` belong to the mapped shared YamRing buffer.
            unsafe {
                let cq_mask = (*hdr_ptr).cq_mask;
                let mut head = (*hdr_ptr).cq_head.load(Ordering::Relaxed);
                let tail = (*hdr_ptr).cq_tail.load(Ordering::Acquire);
                while head != tail && out.len() < limit {
                    let cqe = cqes_ptr.add((head & cq_mask) as usize).read();
                    out.push(cqe);
                    head = head.wrapping_add(1);
                }
                (*hdr_ptr).cq_head.store(head, Ordering::Release);
            }
            for cqe in &out {
                if let Some(pos) = g
                    .pending_bufs
                    .iter()
                    .position(|p| p.user_data == cqe.user_data)
                {
                    let p = g.pending_bufs.swap_remove(pos);
                    if p.is_recv && cqe.res > 0 {
                        let mut guard = p.buf.inner.lock().unwrap();
                        guard.len = (cqe.res as usize).min(guard.slab.capacity());
                        guard.cursor = 0;
                    }
                }
            }
            return Ok(out);
        }

        while out.len() < limit {
            if let Some(cqe) = g.host_cq.pop_front() {
                if let Some(pos) = g
                    .pending_bufs
                    .iter()
                    .position(|p| p.user_data == cqe.user_data)
                {
                    let _ = g.pending_bufs.swap_remove(pos);
                }
                out.push(cqe);
            } else {
                break;
            }
        }
        Ok(out)
    }

    pub fn close_ring(ring_id: i64) -> Result<(), String> {
        let inst = rings()
            .lock()
            .unwrap()
            .remove(&ring_id)
            .ok_or_else(|| format!("yamring_close: ring {} is not open", ring_id))?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if is_yamos_kernel() {
            let g = inst.lock().unwrap();
            if g.kernel_fd >= 0 {
                let _ = raw_syscall1(SYS_CLOSE, g.kernel_fd as usize);
            }
        }
        let _ = inst;
        Ok(())
    }
}

/// `yamring_open(entries)` -> `ok(ring_id)` / `err(msg)`.
fn n_yamring_open(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_open";
    arity(WHO, &args, 1)?;
    let entries = want_int(&args[0], WHO)?;
    if entries <= 0 {
        return Err(format!("{}: entries must be positive", WHO));
    }
    #[cfg(target_arch = "wasm32")]
    return err("yamring_open is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::open_ring(entries.min(4096) as u32) {
        Ok(id) => ok(Value::Int(id)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_poll(ring_id, conn_or_fd, events, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_poll(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_poll";
    arity(WHO, &args, 4)?;
    let ring_id = want_int(&args[0], WHO)?;
    let conn_or_fd = want_int(&args[1], WHO)?;
    let events = want_int(&args[2], WHO)?;
    let user_data = want_int(&args[3], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_poll is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_poll(ring_id, conn_or_fd, events.max(0) as u32, user_data as u64) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_send_iobuf(ring_id, conn_or_fd, iobuf, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_send_iobuf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_send_iobuf";
    arity(WHO, &args, 4)?;
    let ring_id = want_int(&args[0], WHO)?;
    let conn_or_fd = want_int(&args[1], WHO)?;
    let buf = match &args[2] {
        Value::IoBuf(b) => Arc::clone(b),
        other => {
            return Err(format!(
                "{} expects an IoBuf, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let user_data = want_int(&args[3], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_send_iobuf is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_send_iobuf(ring_id, conn_or_fd, buf, user_data as u64) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_recv_iobuf(ring_id, conn_or_fd, iobuf, max_len, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_recv_iobuf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_recv_iobuf";
    arity(WHO, &args, 5)?;
    let ring_id = want_int(&args[0], WHO)?;
    let conn_or_fd = want_int(&args[1], WHO)?;
    let buf = match &args[2] {
        Value::IoBuf(b) => Arc::clone(b),
        other => {
            return Err(format!(
                "{} expects an IoBuf, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let max_len = want_int(&args[3], WHO)?;
    if max_len <= 0 {
        return Err(format!("{}: max_len must be positive", WHO));
    }
    let user_data = want_int(&args[4], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_recv_iobuf is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_recv_iobuf(
        ring_id,
        conn_or_fd,
        buf,
        max_len as usize,
        user_data as u64,
    ) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_pread_iobuf(ring_id, file_or_fd, iobuf, max_len, offset, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_pread_iobuf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_pread_iobuf";
    arity(WHO, &args, 6)?;
    let ring_id = want_int(&args[0], WHO)?;
    let file_or_fd = want_int(&args[1], WHO)?;
    let buf = match &args[2] {
        Value::IoBuf(b) => Arc::clone(b),
        other => {
            return Err(format!(
                "{} expects an IoBuf, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let max_len = want_int(&args[3], WHO)?;
    if max_len <= 0 {
        return Err(format!("{}: max_len must be positive", WHO));
    }
    let offset = want_int(&args[4], WHO)?;
    if offset < 0 {
        return Err(format!("{}: offset must be non-negative", WHO));
    }
    let user_data = want_int(&args[5], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_pread_iobuf is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_pread_iobuf(
        ring_id,
        file_or_fd,
        buf,
        max_len as usize,
        offset as u64,
        user_data as u64,
    ) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_pwrite_iobuf(ring_id, file_or_fd, iobuf, offset, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_pwrite_iobuf(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_pwrite_iobuf";
    arity(WHO, &args, 5)?;
    let ring_id = want_int(&args[0], WHO)?;
    let file_or_fd = want_int(&args[1], WHO)?;
    let buf = match &args[2] {
        Value::IoBuf(b) => Arc::clone(b),
        other => {
            return Err(format!(
                "{} expects an IoBuf, found {}",
                WHO,
                type_name(other)
            ))
        }
    };
    let offset = want_int(&args[3], WHO)?;
    if offset < 0 {
        return Err(format!("{}: offset must be non-negative", WHO));
    }
    let user_data = want_int(&args[4], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_pwrite_iobuf is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_pwrite_iobuf(ring_id, file_or_fd, buf, offset as u64, user_data as u64)
    {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_submit_fsync(ring_id, file_or_fd, user_data)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_submit_fsync(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_submit_fsync";
    arity(WHO, &args, 3)?;
    let ring_id = want_int(&args[0], WHO)?;
    let file_or_fd = want_int(&args[1], WHO)?;
    let user_data = want_int(&args[2], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_submit_fsync is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::submit_fsync(ring_id, file_or_fd, user_data as u64) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
}

/// `yamring_enter(ring_id, to_submit, min_complete)` -> `ok(count)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_enter(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_enter";
    arity(WHO, &args, 3)?;
    let ring_id = want_int(&args[0], WHO)?;
    let to_submit = want_int(&args[1], WHO)?;
    let min_complete = want_int(&args[2], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_enter is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::enter_ring(ring_id, to_submit.max(0) as u32, min_complete.max(0) as u32) {
        Ok(n) => ok(Value::Int(n)),
        Err(e) => err(e),
    }
}

/// `yamring_drain_cqe(ring_id, max_cqes = 64)` -> `ok([{user_data, res, flags}, ...])`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_drain_cqe(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_drain_cqe";
    if args.len() != 1 && args.len() != 2 {
        return Err(format!(
            "{} expects 1 or 2 arguments, found {}",
            WHO,
            args.len()
        ));
    }
    let ring_id = want_int(&args[0], WHO)?;
    let max_cqes = if args.len() == 2 {
        want_int(&args[1], WHO)?.max(1) as usize
    } else {
        64
    };
    #[cfg(target_arch = "wasm32")]
    return err("yamring_drain_cqe is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    {
        let cqes = match yamring_rt::drain_cqes(ring_id, max_cqes) {
            Ok(v) => v,
            Err(e) => return err(e),
        };
        let mut items = Vec::with_capacity(cqes.len());
        for c in cqes {
            let m = collections::construct(
                "map",
                vec![
                    Value::Str("user_data".into()),
                    Value::Int(c.user_data as i64),
                    Value::Str("res".into()),
                    Value::Int(c.res as i64),
                    Value::Str("flags".into()),
                    Value::Int(c.flags as i64),
                ],
            )?;
            items.push(m);
        }
        let list = collections::construct("list", items)?;
        ok(list)
    }
}

/// `yamring_close(ring_id)` -> `ok(0)`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn n_yamring_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    const WHO: &str = "yamring_close";
    arity(WHO, &args, 1)?;
    let ring_id = want_int(&args[0], WHO)?;
    #[cfg(target_arch = "wasm32")]
    return err("yamring_close is unsupported on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    match yamring_rt::close_ring(ring_id) {
        Ok(()) => ok(Value::Int(0)),
        Err(e) => err(e),
    }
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

    /// NET-01: the `out_file` streaming writers must enforce an explicit byte
    /// cap instead of writing unbounded data to disk.
    #[test]
    fn stream_writers_enforce_download_cap() {
        // Exact-length writer: a declared length above the cap is rejected
        // before any byte is written.
        let mut sink: Vec<u8> = Vec::new();
        let err = stream_exact_to_writer(
            std::io::Cursor::new(vec![b'x'; 16]),
            &[],
            16,
            &mut sink,
            FetchDeadline::none(),
            "test",
            8,
        )
        .unwrap_err();
        assert!(err.contains("download limit"), "unexpected: {}", err);
        assert!(sink.is_empty(), "no bytes may be written past the cap");

        // Chunked writer: a chunk that would push the total past the cap is
        // rejected before its bytes reach the writer.
        let mut sink: Vec<u8> = Vec::new();
        let err = stream_chunked_to_writer(
            std::io::Cursor::new(b"a\r\n0123456789\r\n0\r\n\r\n".to_vec()),
            Vec::new(),
            &mut sink,
            FetchDeadline::none(),
            "test",
            8,
        )
        .unwrap_err();
        assert!(err.contains("download limit"), "unexpected: {}", err);
        assert!(
            sink.len() <= 8,
            "streamed {} bytes past the cap",
            sink.len()
        );

        // EOF writer: stops as soon as the cap is exceeded.
        let mut sink: Vec<u8> = Vec::new();
        let err = stream_to_eof_writer(
            std::io::Cursor::new(vec![b'y'; 32]),
            &[],
            &mut sink,
            FetchDeadline::none(),
            "test",
            10,
        )
        .unwrap_err();
        assert!(err.contains("download limit"), "unexpected: {}", err);
        assert!(
            sink.len() <= 10,
            "streamed {} bytes past the cap",
            sink.len()
        );

        // The cap is a limit, not an unconditional rejection: a body that fits
        // streams through unchanged.
        let mut sink: Vec<u8> = Vec::new();
        let n = stream_exact_to_writer(
            std::io::Cursor::new(vec![b'z'; 8]),
            &[],
            8,
            &mut sink,
            FetchDeadline::none(),
            "test",
            8,
        )
        .unwrap();
        assert_eq!(n, 8);
        assert_eq!(sink, vec![b'z'; 8]);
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
            let mut cs = ConnStream::Plain(Arc::new(stream));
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

    /// NET-08: chunk framing encodes payloads and the terminator, and rejects a
    /// single chunk larger than the configured cap before any bytes are built.
    #[test]
    fn net08_encode_chunk_frame_caps_payload_and_terminates() {
        assert_eq!(encode_chunk_frame(b"hi", false, 8).unwrap(), b"2\r\nhi\r\n");
        assert_eq!(
            encode_chunk_frame(b"hi", true, 8).unwrap(),
            b"2\r\nhi\r\n0\r\n\r\n"
        );
        assert_eq!(encode_chunk_frame(b"", true, 8).unwrap(), b"0\r\n\r\n");
        assert!(encode_chunk_frame(b"", false, 8).unwrap().is_empty());
        let err = encode_chunk_frame(b"123456789", false, 8).unwrap_err();
        assert!(
            err.contains("exceeds the 8 byte limit"),
            "unexpected: {err}"
        );
    }

    /// NET-11: the shared reactor read-buffer append refuses any append that
    /// would push the buffer past the cap and leaves the buffer untouched.
    #[test]
    fn net11_rbuf_append_capped_enforces_limit() {
        let cap = reactor_rbuf_cap(8 * 1024 * 1024);
        assert_eq!(cap, 8 * 1024 * 1024 + MAX_HEAD_BYTES + 1024);
        let mut buf = Vec::new();
        assert!(rbuf_append_capped(&mut buf, b"hello", 8));
        assert!(rbuf_append_capped(&mut buf, b"123", 8));
        assert_eq!(buf, b"hello123");
        assert!(!rbuf_append_capped(&mut buf, b"x", 8));
        assert_eq!(
            buf, b"hello123",
            "rejected append must not mutate the buffer"
        );
        // usize overflow on a bogus length must fail closed, not wrap.
        assert!(!rbuf_append_capped(&mut buf, &[0u8; 4], 2));
        assert_eq!(buf, b"hello123");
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

    #[test]
    fn reactor_fast_http_head_and_pooled_response_parity() {
        let resp = http_reactor::make_pooled_response(
            200,
            true,
            Value::Str(ThinArcStr::from("Hello, World!")),
        );
        let Value::Map(m) = resp else {
            panic!("expected response map");
        };
        let hdrs = {
            let g = m.lock().unwrap();
            assert_eq!(g.len(), 4);
            g.get_value_at(2).unwrap().clone()
        };
        let mut wire = Vec::new();
        http_reactor::write_http_head_and_body(
            &mut wire,
            200,
            &hdrs,
            b"Hello, World!",
            b"text/plain; charset=utf-8",
            true,
        )
        .unwrap();
        let text = String::from_utf8(wire).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("content-type: text/plain; charset=utf-8\r\n"));
        assert!(text.contains("content-length: 13\r\n"));
        assert!(text.contains("connection: keep-alive\r\n"));
        assert!(text.ends_with("\r\n\r\nHello, World!"));
    }

    #[test]
    fn http_respond_json_writes_valid_fused_response() {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out);
            String::from_utf8(out).unwrap()
        });
        let (stream, _) = listener.accept().unwrap();
        let cid = register(Sock::Stream(Arc::new(Conn::new(stream))));
        let ctx = NativeCtx {
            sched: crate::sched::Scheduler::shared(),
        };
        let payload = Value::Map(new_ref(collections::MapData::from_entries(vec![
            (
                MapKey::Str(collections::intern_key("ok")),
                Value::Bool(true),
            ),
            (MapKey::Str(collections::intern_key("n")), Value::Int(42)),
        ])));
        let res = n_http_respond_json(
            &ctx,
            vec![
                Value::Int(cid),
                Value::Int(200),
                Value::Null,
                payload,
                Value::Bool(false),
            ],
        )
        .unwrap();
        assert!(matches!(res, Value::Result(_)));
        let _ = table().lock().unwrap().remove(&cid);
        let wire = client.join().unwrap();
        assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "{wire}");
        assert!(
            wire.contains("content-type: application/json; charset=utf-8\r\n"),
            "{wire}"
        );
        assert!(wire.ends_with("\r\n\r\n{\"ok\":true,\"n\":42}"), "{wire}");
    }

    #[test]
    fn yamring_host_roundtrip_works() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"ping-yamring");
            let mut echo = [0u8; 4];
            let _ = s.read(&mut echo);
        });
        let (stream, _) = listener.accept().unwrap();
        let cid = register(Sock::Stream(Arc::new(Conn::new(stream))));
        let ring = yamring_rt::open_ring(32).unwrap();
        let ib = Arc::new(crate::value::IoBufData::with_capacity(64).unwrap());
        {
            let mut g = ib.inner.lock().unwrap();
            g.slab.as_mut_slice()[..4].copy_from_slice(b"pong");
            g.len = 4;
        }
        yamring_rt::submit_poll(ring, cid, 1, 101).unwrap();
        yamring_rt::submit_send_iobuf(ring, cid, Arc::clone(&ib), 102).unwrap();
        let entered = yamring_rt::enter_ring(ring, 2, 2).unwrap();
        assert_eq!(entered, 2);
        let cqes = yamring_rt::drain_cqes(ring, 16).unwrap();
        assert_eq!(cqes.len(), 2);
        assert_eq!(cqes[0].user_data, 101);
        assert_eq!(cqes[1].user_data, 102);
        assert_eq!(cqes[1].res, 4);
        yamring_rt::close_ring(ring).unwrap();
        let _ = table().lock().unwrap().remove(&cid);
        client.join().unwrap();
    }

    #[test]
    fn yamring_file_pread_pwrite_fsync_roundtrip() {
        let mut path = std::env::temp_dir();
        path.push(format!("spid3r_yamring_file_{}.bin", std::process::id()));
        let path_str = path.to_string_lossy().to_string();
        let ctx = NativeCtx {
            sched: crate::sched::Scheduler::shared(),
        };
        let open_res = super::super::file::n_file_open(
            &ctx,
            vec![Value::Str(path_str.clone().into()), Value::Str("w+".into())],
        )
        .unwrap();
        let fh = match open_res {
            Value::Result(r) => match &r.0 {
                Ok(Value::Int(id)) => *id,
                other => panic!("expected ok(int), got {:?}", other),
            },
            other => panic!("expected Result(ok), got {:?}", other),
        };

        let w0 = Arc::new(crate::value::IoBufData::with_capacity(64).unwrap());
        let w1 = Arc::new(crate::value::IoBufData::with_capacity(64).unwrap());
        let p0 = b"page0\x00binary\xffpayload";
        let p1 = b"page1\x00at4k\xfe\xfd";
        {
            let mut g = w0.inner.lock().unwrap();
            g.slab.as_mut_slice()[..p0.len()].copy_from_slice(p0);
            g.len = p0.len();
        }
        {
            let mut g = w1.inner.lock().unwrap();
            g.slab.as_mut_slice()[..p1.len()].copy_from_slice(p1);
            g.len = p1.len();
        }

        let ring = yamring_rt::open_ring(32).unwrap();
        yamring_rt::submit_pwrite_iobuf(ring, fh, Arc::clone(&w0), 0, 201).unwrap();
        yamring_rt::submit_pwrite_iobuf(ring, fh, Arc::clone(&w1), 4096, 202).unwrap();
        yamring_rt::submit_fsync(ring, fh, 203).unwrap();
        assert_eq!(yamring_rt::enter_ring(ring, 3, 3).unwrap(), 3);
        let wcqes = yamring_rt::drain_cqes(ring, 16).unwrap();
        assert_eq!(wcqes.len(), 3);
        assert_eq!(wcqes[0].res, p0.len() as i32);
        assert_eq!(wcqes[1].res, p1.len() as i32);
        assert_eq!(wcqes[2].res, 0);

        let r0 = Arc::new(crate::value::IoBufData::with_capacity(64).unwrap());
        let r1 = Arc::new(crate::value::IoBufData::with_capacity(64).unwrap());
        yamring_rt::submit_pread_iobuf(ring, fh, Arc::clone(&r0), p0.len(), 0, 301).unwrap();
        yamring_rt::submit_pread_iobuf(ring, fh, Arc::clone(&r1), p1.len(), 4096, 302).unwrap();
        assert_eq!(yamring_rt::enter_ring(ring, 2, 2).unwrap(), 2);
        let rcqes = yamring_rt::drain_cqes(ring, 16).unwrap();
        assert_eq!(rcqes.len(), 2);
        assert_eq!(rcqes[0].res, p0.len() as i32);
        assert_eq!(rcqes[1].res, p1.len() as i32);

        assert_eq!(&r0.inner.lock().unwrap().slab.as_slice()[..p0.len()], p0);
        assert_eq!(&r1.inner.lock().unwrap().slab.as_slice()[..p1.len()], p1);

        yamring_rt::close_ring(ring).unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
