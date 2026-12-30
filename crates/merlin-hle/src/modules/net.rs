//! Pure offline stubs for Winsock (`ws2_32.dll`) and WinHTTP (`winhttp.dll`).
//!
//! No host networking DLL (`ws2_32.dll`, `winhttp.dll`, `iphlpapi.dll`) is
//! ever loaded or called. All socket and HTTP state is synthetic and stays
//! inside this process:
//!
//! * Sockets live in an in-memory table with handles starting at `0x2000`.
//!   Binding accepts loopback and unspecified addresses (normalized to
//!   `127.0.0.1` / `::1`) and refuses everything else with `WSAEADDRNOTAVAIL`.
//! * Connects (including by name, by list, and `ConnectEx` from `WSAIoctl`)
//!   and all send/receive calls fail offline without touching the host stack.
//! * Name and reverse lookups fail with `WSAHOST_NOT_FOUND`; name-space
//!   queries fail with `WSASERVICE_NOT_FOUND`.
//! * `select` and `WSAPoll` clear ready sets and wait briefly (clamped to
//!   50 ms) so polling loops never spin hot or hang.
//! * `WinHttpOpen` issues a synthetic session handle; `WinHttpCrackUrl`
//!   parses URLs in-process; `WinHttpConnect` and request calls fail with
//!   `ERROR_WINHTTP_CANNOT_CONNECT`; proxy auto-detection fails with
//!   `ERROR_WINHTTP_AUTODETECTION_FAILED`.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, SetLastError,
};

use crate::{HleExport, HleModule, hle_export};

const SOCKET_ERROR: i32 = -1;
const INVALID_SOCKET: Socket = !0;
const INADDR_NONE: u32 = 0xFFFF_FFFF;

const WSAEFAULT: i32 = 10014;
const WSAEINVAL: i32 = 10022;
const WSAEWOULDBLOCK: i32 = 10035;
const WSAENOTSOCK: i32 = 10038;
const WSAEOPNOTSUPP: i32 = 10045;
const WSAEAFNOSUPPORT: i32 = 10047;
const WSAEADDRNOTAVAIL: i32 = 10049;
const WSAENETUNREACH: i32 = 10051;
const WSAENOTCONN: i32 = 10057;
const WSAVERNOTSUPPORTED: i32 = 10092;
const WSASERVICE_NOT_FOUND: i32 = 10108;
const WSA_E_NO_MORE: i32 = 10110;
const WSAHOST_NOT_FOUND: i32 = 11001;

const ERROR_WINHTTP_INVALID_OPTION: u32 = 12009;
const ERROR_WINHTTP_CANNOT_CONNECT: u32 = 12029;
const ERROR_WINHTTP_AUTODETECTION_FAILED: u32 = 12180;

const AF_UNSPEC: i32 = 0;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 23;
const SOCK_STREAM: i32 = 1;

const SOL_SOCKET: i32 = 0xffff;
const SO_ACCEPTCONN: i32 = 0x0002;
const SO_SNDBUF: i32 = 0x1001;
const SO_RCVBUF: i32 = 0x1002;
const SO_ERROR: i32 = 0x1007;
const SO_TYPE: i32 = 0x1008;

const FIONREAD: u32 = 0x4004_667F;
const FIONBIO: u32 = 0x8004_667E;
const SIO_GET_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0006;
const SIO_GET_MULTIPLE_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0024;

const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_OPTION_PROXY: u32 = 38;
const INTERNET_SCHEME_HTTP: i32 = 1;
const INTERNET_SCHEME_HTTPS: i32 = 2;

const MAX_POLL_WAIT: Duration = Duration::from_millis(50);

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid(u32, u16, u16, [u8; 8]);

const WSAID_CONNECTEX: Guid = Guid(
    0x25a2_07b9,
    0xddf3,
    0x4660,
    [0x8e, 0xe9, 0x76, 0xe5, 0x8c, 0x74, 0x06, 0x3e],
);
const WSAID_WSASENDMSG: Guid = Guid(
    0xa441_e712,
    0x754f,
    0x43ca,
    [0x84, 0xa7, 0x0d, 0xee, 0x44, 0xcf, 0x60, 0x6d],
);

type Socket = usize;
type Handle = *mut c_void;

#[repr(C)]
pub struct WsaData {
    wVersion: u16,
    wHighVersion: u16,
    iMaxSockets: u16,
    iMaxUdpDg: u16,
    lpVendorInfo: *mut c_char,
    szDescription: [u8; 257],
    szSystemStatus: [u8; 129],
}

const _: () = assert!(std::mem::size_of::<WsaData>() == 408);

#[repr(C)]
pub struct TimeVal {
    tv_sec: i32,
    tv_usec: i32,
}

#[repr(C)]
pub struct PollFd {
    fd: Socket,
    events: i16,
    revents: i16,
}

#[repr(C)]
pub struct UrlComponentsW {
    dwStructSize: u32,
    lpszScheme: *mut u16,
    dwSchemeLength: u32,
    nScheme: i32,
    lpszHostName: *mut u16,
    dwHostNameLength: u32,
    nPort: u16,
    lpszUserName: *mut u16,
    dwUserNameLength: u32,
    lpszPassword: *mut u16,
    dwPasswordLength: u32,
    lpszUrlPath: *mut u16,
    dwUrlPathLength: u32,
    lpszExtraInfo: *mut u16,
    dwExtraInfoLength: u32,
}

const _: () = assert!(std::mem::size_of::<UrlComponentsW>() == 104);

struct OfflineSocket {
    _family: i32,
    kind: i32,
    _protocol: i32,
    nonblocking: bool,
    bound: Option<SocketAddr>,
    listening: bool,
    shut_rd: bool,
    shut_wr: bool,
    sndbuf: i32,
    rcvbuf: i32,
    options: HashMap<(i32, i32), Vec<u8>>,
}

impl OfflineSocket {
    fn new(family: i32, kind: i32, protocol: i32) -> Self {
        Self {
            _family: family,
            kind,
            _protocol: protocol,
            nonblocking: false,
            bound: None,
            listening: false,
            shut_rd: false,
            shut_wr: false,
            sndbuf: 65_536,
            rcvbuf: 65_536,
            options: HashMap::new(),
        }
    }
}

static SOCKETS: LazyLock<Mutex<HashMap<Socket, OfflineSocket>>> = LazyLock::new(Default::default);
static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0x2000);

static WINHTTP_HANDLES: LazyLock<Mutex<HashMap<usize, ()>>> = LazyLock::new(Default::default);
static NEXT_WINHTTP: AtomicUsize = AtomicUsize::new(0x1_0001);

thread_local! {
    static WSA_ERROR: Cell<i32> = const { Cell::new(0) };
    static INET_NTOA_BUF: RefCell<[u8; 16]> = const { RefCell::new([0; 16]) };
}

/// Logs `what` for `destination` the first time (no payload, ever).
fn once(what: &'static str, destination: String) {
    static SEEN: Mutex<Vec<(&str, String)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.iter().any(|(w, d)| *w == what && *d == destination) {
        tracing::debug!(%destination, "network (offline): {what}");
        seen.push((what, destination));
    }
}

fn wsa_error(code: i32) {
    WSA_ERROR.with(|e| e.set(code));
}

fn get_wsa_error() -> i32 {
    WSA_ERROR.with(Cell::get)
}

fn narrow(text: *const c_char) -> Option<String> {
    (!text.is_null()).then(|| {
        // SAFETY: the title passes a NUL-terminated string.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    })
}

fn wide(text: *const u16) -> Option<String> {
    // SAFETY: the title passes a NUL-terminated string or null.
    (!text.is_null()).then(|| unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    })
}

/// An IPv4 or IPv6 `sockaddr` of `len` bytes.
fn socket_addr(addr: *const u8, len: i32) -> Option<SocketAddr> {
    let len = usize::try_from(len).ok()?;
    if addr.is_null() || len < 4 {
        return None;
    }
    // SAFETY: the title passes `len` readable bytes.
    let b = unsafe { std::slice::from_raw_parts(addr, len) };
    let port = u16::from_be_bytes([b[2], b[3]]);
    match u16::from_le_bytes([b[0], b[1]]) {
        AF_INET if len >= 16 => Some((<[u8; 4]>::try_from(&b[4..8]).ok()?, port).into()),
        AF_INET6 if len >= 28 => Some((<[u8; 16]>::try_from(&b[8..24]).ok()?, port).into()),
        _ => None,
    }
}

fn write_sockaddr(addr: SocketAddr, out: *mut u8, out_len: *mut i32) -> i32 {
    if out.is_null() || out_len.is_null() {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    let mut buf = [0u8; 28];
    let needed = match addr {
        SocketAddr::V4(v4) => {
            buf[0..2].copy_from_slice(&AF_INET.to_le_bytes());
            buf[2..4].copy_from_slice(&v4.port().to_be_bytes());
            buf[4..8].copy_from_slice(&v4.ip().octets());
            16i32
        }
        SocketAddr::V6(v6) => {
            buf[0..2].copy_from_slice(&AF_INET6.to_le_bytes());
            buf[2..4].copy_from_slice(&v6.port().to_be_bytes());
            buf[8..24].copy_from_slice(&v6.ip().octets());
            28i32
        }
    };
    // SAFETY: caller provides writable `out_len` and `*out_len` bytes at `out`.
    unsafe {
        let cap = *out_len;
        if cap < needed {
            *out_len = needed;
            wsa_error(WSAEFAULT);
            return SOCKET_ERROR;
        }
        std::ptr::copy_nonoverlapping(buf.as_ptr(), out, needed as usize);
        *out_len = needed;
    }
    0
}

fn loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

fn shown(addr: Option<impl ToString>) -> String {
    addr.map_or_else(|| "not an IP address".into(), |a| a.to_string())
}

fn copy_cstr(dst: &mut [u8], src: &[u8]) {
    let n = src.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&src[..n]);
    dst[n] = 0;
}

// Winsock lifetime & error state.

pub extern "system" fn WSAStartup(version_requested: u16, wsa_data: *mut WsaData) -> i32 {
    if wsa_data.is_null() {
        return WSAEFAULT;
    }
    let req_major = version_requested & 0xFF;
    let req_minor = (version_requested >> 8) & 0xFF;
    if req_major == 0 {
        return WSAVERNOTSUPPORTED;
    }
    let negotiated = if req_major == 1 {
        u16::from(1u8) | (u16::from((req_minor as u8).min(1)) << 8)
    } else {
        0x0202
    };
    // SAFETY: caller passes a writable `WSADATA` struct (size checked above).
    unsafe {
        wsa_data.write_bytes(0, 1);
        let data = &mut *wsa_data;
        data.wVersion = negotiated;
        data.wHighVersion = 0x0202;
        copy_cstr(&mut data.szDescription, b"Offline Winsock");
        copy_cstr(&mut data.szSystemStatus, b"Offline");
    }
    wsa_error(0);
    0
}

pub extern "system" fn WSACleanup() -> i32 {
    wsa_error(0);
    0
}

pub extern "system" fn WSAGetLastError() -> i32 {
    get_wsa_error()
}

pub extern "system" fn WSASetLastError(code: i32) {
    wsa_error(code);
}

// Byte-order & address conversion helpers.

pub extern "system" fn htons(hostshort: u16) -> u16 {
    hostshort.to_be()
}

pub extern "system" fn ntohs(netshort: u16) -> u16 {
    u16::from_be(netshort)
}

pub extern "system" fn htonl(hostlong: u32) -> u32 {
    hostlong.to_be()
}

pub extern "system" fn ntohl(netlong: u32) -> u32 {
    u32::from_be(netlong)
}

pub extern "system" fn inet_addr(cp: *const c_char) -> u32 {
    let Some(text) = narrow(cp) else {
        return INADDR_NONE;
    };
    text.parse::<Ipv4Addr>()
        .map(|ip| u32::from_ne_bytes(ip.octets()))
        .unwrap_or(INADDR_NONE)
}

pub extern "system" fn inet_ntoa(in_addr: u32) -> *mut c_char {
    let [a, b, c, d] = in_addr.to_ne_bytes();
    let s = format!("{a}.{b}.{c}.{d}");
    INET_NTOA_BUF.with(|buf| {
        let mut slot = buf.borrow_mut();
        copy_cstr(&mut *slot, s.as_bytes());
        slot.as_mut_ptr().cast()
    })
}

fn parse_ip_into(family: i32, text: &str, dst: *mut c_void) -> i32 {
    if dst.is_null() {
        wsa_error(WSAEFAULT);
        return -1;
    }
    match family as u16 {
        AF_INET => match text.parse::<Ipv4Addr>() {
            Ok(ip) => {
                // SAFETY: caller provides 4 writable bytes for `in_addr`.
                unsafe { std::ptr::copy_nonoverlapping(ip.octets().as_ptr(), dst.cast::<u8>(), 4) };
                1
            }
            Err(_) => 0,
        },
        AF_INET6 => match text.parse::<Ipv6Addr>() {
            Ok(ip) => {
                // SAFETY: caller provides 16 writable bytes for `in6_addr`.
                unsafe {
                    std::ptr::copy_nonoverlapping(ip.octets().as_ptr(), dst.cast::<u8>(), 16)
                };
                1
            }
            Err(_) => 0,
        },
        _ => {
            wsa_error(WSAEAFNOSUPPORT);
            -1
        }
    }
}

pub extern "system" fn inet_pton(family: i32, src: *const c_char, dst: *mut c_void) -> i32 {
    let Some(text) = narrow(src) else {
        wsa_error(WSAEFAULT);
        return -1;
    };
    parse_ip_into(family, &text, dst)
}

pub extern "system" fn InetPtonW(family: i32, src: *const u16, dst: *mut c_void) -> i32 {
    let Some(text) = wide(src) else {
        wsa_error(WSAEFAULT);
        return -1;
    };
    parse_ip_into(family, &text, dst)
}

fn format_ip(family: i32, src: *const c_void) -> Option<String> {
    if src.is_null() {
        wsa_error(WSAEFAULT);
        return None;
    }
    match family as u16 {
        AF_INET => {
            // SAFETY: caller provides 4 readable bytes.
            let octets = unsafe { *(src.cast::<[u8; 4]>()) };
            Some(Ipv4Addr::from(octets).to_string())
        }
        AF_INET6 => {
            // SAFETY: caller provides 16 readable bytes.
            let octets = unsafe { *(src.cast::<[u8; 16]>()) };
            Some(Ipv6Addr::from(octets).to_string())
        }
        _ => {
            wsa_error(WSAEAFNOSUPPORT);
            None
        }
    }
}

pub extern "system" fn inet_ntop(
    family: i32,
    src: *const c_void,
    dst: *mut c_char,
    size: usize,
) -> *const c_char {
    if dst.is_null() || size == 0 {
        wsa_error(ERROR_INSUFFICIENT_BUFFER as i32);
        return std::ptr::null();
    }
    let Some(text) = format_ip(family, src) else {
        return std::ptr::null();
    };
    if text.len() >= size {
        wsa_error(ERROR_INSUFFICIENT_BUFFER as i32);
        return std::ptr::null();
    }
    // SAFETY: caller provides `size` writable bytes at `dst`.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), dst.cast::<u8>(), text.len());
        *dst.add(text.len()) = 0;
    }
    dst
}

pub extern "system" fn InetNtopW(
    family: i32,
    src: *const c_void,
    dst: *mut u16,
    size: usize,
) -> *const u16 {
    if dst.is_null() || size == 0 {
        wsa_error(ERROR_INSUFFICIENT_BUFFER as i32);
        return std::ptr::null();
    }
    let Some(text) = format_ip(family, src) else {
        return std::ptr::null();
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() >= size {
        wsa_error(ERROR_INSUFFICIENT_BUFFER as i32);
        return std::ptr::null();
    }
    // SAFETY: caller provides `size` writable UTF-16 code units at `dst`.
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr(), dst, units.len());
        *dst.add(units.len()) = 0;
    }
    dst
}

pub extern "system" fn gethostname(name: *mut c_char, len: i32) -> i32 {
    const HOST: &[u8] = b"offline";
    if name.is_null() || len <= HOST.len() as i32 {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    // SAFETY: caller provides `len` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(HOST.as_ptr(), name.cast::<u8>(), HOST.len());
        *name.add(HOST.len()) = 0;
    }
    0
}

pub extern "system" fn GetHostNameW(name: *mut u16, len: i32) -> i32 {
    let units: [u16; 7] = [
        b'o' as u16,
        b'f' as u16,
        b'f' as u16,
        b'l' as u16,
        b'i' as u16,
        b'n' as u16,
        b'e' as u16,
    ];
    if name.is_null() || len <= units.len() as i32 {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    // SAFETY: caller provides `len` writable UTF-16 code units.
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr(), name, units.len());
        *name.add(units.len()) = 0;
    }
    0
}

// Synthetic socket table.

fn create_socket(af: i32, kind: i32, protocol: i32) -> Socket {
    let effective_af = if af == AF_UNSPEC { AF_INET as i32 } else { af };
    if effective_af != AF_INET as i32 && effective_af != AF_INET6 as i32 {
        wsa_error(WSAEAFNOSUPPORT);
        return INVALID_SOCKET;
    }
    let handle = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
    SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle, OfflineSocket::new(effective_af, kind, protocol));
    wsa_error(0);
    handle
}

pub extern "system" fn socket(af: i32, kind: i32, protocol: i32) -> Socket {
    create_socket(af, kind, protocol)
}

pub extern "system" fn WSASocketA(
    af: i32,
    kind: i32,
    protocol: i32,
    _info: *const c_void,
    _group: u32,
    _flags: u32,
) -> Socket {
    create_socket(af, kind, protocol)
}

pub extern "system" fn WSASocketW(
    af: i32,
    kind: i32,
    protocol: i32,
    _info: *const c_void,
    _group: u32,
    _flags: u32,
) -> Socket {
    create_socket(af, kind, protocol)
}

pub extern "system" fn closesocket(s: Socket) -> i32 {
    let removed = SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&s)
        .is_some();
    if removed {
        wsa_error(0);
        0
    } else {
        wsa_error(WSAENOTSOCK);
        SOCKET_ERROR
    }
}

pub extern "system" fn shutdown(s: Socket, how: i32) -> i32 {
    let mut table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get_mut(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    match how {
        0 => sock.shut_rd = true,
        1 => sock.shut_wr = true,
        2 => {
            sock.shut_rd = true;
            sock.shut_wr = true;
        }
        _ => {
            wsa_error(WSAEINVAL);
            return SOCKET_ERROR;
        }
    }
    wsa_error(0);
    0
}

pub extern "system" fn setsockopt(
    s: Socket,
    level: i32,
    optname: i32,
    optval: *const u8,
    optlen: i32,
) -> i32 {
    let mut table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get_mut(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    if optlen < 0 || (optlen > 0 && optval.is_null()) {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    let len = (optlen as usize).min(256);
    // SAFETY: caller provides `optlen` readable bytes when `optlen > 0`.
    let bytes = if len > 0 {
        unsafe { std::slice::from_raw_parts(optval, len) }.to_vec()
    } else {
        Vec::new()
    };
    if level == SOL_SOCKET && bytes.len() >= 4 {
        let val = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        match optname {
            SO_SNDBUF => sock.sndbuf = val,
            SO_RCVBUF => sock.rcvbuf = val,
            _ => {}
        }
    }
    sock.options.insert((level, optname), bytes);
    wsa_error(0);
    0
}

pub extern "system" fn getsockopt(
    s: Socket,
    level: i32,
    optname: i32,
    optval: *mut u8,
    optlen: *mut i32,
) -> i32 {
    let table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    if optval.is_null() || optlen.is_null() {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    let default_i32 = if level == SOL_SOCKET {
        match optname {
            SO_TYPE => Some(sock.kind),
            SO_ERROR => Some(0),
            SO_SNDBUF => Some(sock.sndbuf),
            SO_RCVBUF => Some(sock.rcvbuf),
            SO_ACCEPTCONN => Some(i32::from(sock.listening)),
            _ => None,
        }
    } else {
        None
    };
    let bytes = if let Some(v) = default_i32 {
        v.to_le_bytes().to_vec()
    } else if let Some(stored) = sock.options.get(&(level, optname)) {
        stored.clone()
    } else {
        0i32.to_le_bytes().to_vec()
    };
    // SAFETY: caller provides writable `optlen` and `*optlen` bytes at `optval`.
    unsafe {
        let cap = *optlen;
        if cap < 0 || (cap as usize) < bytes.len() {
            wsa_error(WSAEFAULT);
            return SOCKET_ERROR;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), optval, bytes.len());
        *optlen = bytes.len() as i32;
    }
    wsa_error(0);
    0
}

pub extern "system" fn ioctlsocket(s: Socket, cmd: i32, argp: *mut u32) -> i32 {
    let mut table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get_mut(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    if argp.is_null() {
        wsa_error(WSAEFAULT);
        return SOCKET_ERROR;
    }
    match cmd as u32 {
        FIONBIO => {
            // SAFETY: caller passes a readable `u32`.
            sock.nonblocking = unsafe { *argp } != 0;
            wsa_error(0);
            0
        }
        FIONREAD => {
            // SAFETY: caller passes a writable `u32`.
            unsafe { *argp = 0 };
            wsa_error(0);
            0
        }
        _ => {
            wsa_error(WSAEINVAL);
            SOCKET_ERROR
        }
    }
}

/// Accepts loopback and unspecified addresses (normalized to loopback);
/// anything else fails with `WSAEADDRNOTAVAIL`.
pub extern "system" fn bind(s: Socket, name: *const u8, len: i32) -> i32 {
    let mut table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get_mut(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    let bound = match socket_addr(name, len) {
        Some(a) if loopback(a.ip()) => a,
        Some(a) if a.ip().is_unspecified() => {
            once("bind narrowed to loopback", a.to_string());
            match a {
                SocketAddr::V4(v4) => SocketAddr::from((Ipv4Addr::LOCALHOST, v4.port())),
                SocketAddr::V6(v6) => SocketAddr::from((Ipv6Addr::LOCALHOST, v6.port())),
            }
        }
        a => {
            once("bind blocked", shown(a));
            wsa_error(WSAEADDRNOTAVAIL);
            return SOCKET_ERROR;
        }
    };
    sock.bound = Some(bound);
    wsa_error(0);
    0
}

pub extern "system" fn getsockname(s: Socket, name: *mut u8, name_len: *mut i32) -> i32 {
    let table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    let Some(bound) = sock.bound else {
        wsa_error(WSAEINVAL);
        return SOCKET_ERROR;
    };
    let rc = write_sockaddr(bound, name, name_len);
    if rc == 0 {
        wsa_error(0);
    }
    rc
}

pub extern "system" fn getpeername(s: Socket, _name: *mut u8, _name_len: *mut i32) -> i32 {
    let table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    if !table.contains_key(&s) {
        wsa_error(WSAENOTSOCK);
    } else {
        wsa_error(WSAENOTCONN);
    }
    SOCKET_ERROR
}

pub extern "system" fn listen(s: Socket, _backlog: i32) -> i32 {
    let mut table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get_mut(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    if sock.kind != SOCK_STREAM {
        wsa_error(WSAEOPNOTSUPP);
        return SOCKET_ERROR;
    }
    if sock.bound.is_none() {
        wsa_error(WSAEINVAL);
        return SOCKET_ERROR;
    }
    sock.listening = true;
    wsa_error(0);
    0
}

pub extern "system" fn accept(s: Socket, _addr: *mut u8, _addr_len: *mut i32) -> Socket {
    let table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get(&s) else {
        wsa_error(WSAENOTSOCK);
        return INVALID_SOCKET;
    };
    if !sock.listening {
        wsa_error(WSAEINVAL);
        return INVALID_SOCKET;
    }
    wsa_error(WSAEWOULDBLOCK);
    INVALID_SOCKET
}

pub extern "system" fn WSAAccept(
    s: Socket,
    addr: *mut u8,
    addr_len: *mut i32,
    _condition: *const c_void,
    _callback_data: usize,
) -> Socket {
    accept(s, addr, addr_len)
}

/// Checks membership in a Windows `fd_set` (`u32 fd_count`, 4B pad, `SOCKET[]`).
pub extern "system" fn __WSAFDIsSet(s: Socket, set: *const u8) -> i32 {
    if set.is_null() {
        return 0;
    }
    // SAFETY: `fd_set` starts with `u32 fd_count`, padded to pointer alignment on x64.
    unsafe {
        let count = (*set.cast::<u32>() as usize).min(1024);
        let arr = set.add(std::mem::align_of::<Socket>()).cast::<Socket>();
        let slice = std::slice::from_raw_parts(arr, count);
        i32::from(slice.contains(&s))
    }
}

fn zero_fd_set(set: *mut u8) {
    if !set.is_null() {
        // SAFETY: `fd_set` starts with `u32 fd_count`.
        unsafe { *set.cast::<u32>() = 0 };
    }
}

pub extern "system" fn select(
    _nfds: i32,
    readfds: *mut u8,
    writefds: *mut u8,
    exceptfds: *mut u8,
    timeout: *const TimeVal,
) -> i32 {
    zero_fd_set(readfds);
    zero_fd_set(writefds);
    zero_fd_set(exceptfds);
    if !timeout.is_null() {
        // SAFETY: caller provides a readable `timeval`.
        let tv = unsafe { &*timeout };
        if tv.tv_sec > 0 || tv.tv_usec > 0 {
            let secs = tv.tv_sec.max(0) as u64;
            let usecs = tv.tv_usec.max(0) as u64;
            let wait = Duration::from_secs(secs)
                .saturating_add(Duration::from_micros(usecs))
                .min(MAX_POLL_WAIT);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }
    wsa_error(0);
    0
}

pub extern "system" fn WSAPoll(fd_array: *mut PollFd, fds: u32, timeout: i32) -> i32 {
    if !fd_array.is_null() && fds > 0 {
        let count = (fds as usize).min(4096);
        // SAFETY: caller provides `fds` writable `WSAPOLLFD` entries.
        let entries = unsafe { std::slice::from_raw_parts_mut(fd_array, count) };
        for entry in entries {
            entry.revents = 0;
        }
    }
    if timeout > 0 {
        let wait = Duration::from_millis(timeout as u64).min(MAX_POLL_WAIT);
        std::thread::sleep(wait);
    }
    wsa_error(0);
    0
}

// Offline connection, I/O, and lookup refusals.

fn fail_connect(what: &'static str, addr: *const u8, len: i32) {
    once(what, shown(socket_addr(addr, len)));
    wsa_error(WSAENETUNREACH);
}

fn check_socket_exists(s: Socket) -> bool {
    let exists = SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&s);
    if !exists {
        wsa_error(WSAENOTSOCK);
    }
    exists
}

pub extern "system" fn connect(s: Socket, name: *const u8, len: i32) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    fail_connect("connect refused", name, len);
    SOCKET_ERROR
}

pub extern "system" fn WSAConnect(
    s: Socket,
    name: *const u8,
    len: i32,
    _caller_data: *const c_void,
    _callee_data: *mut c_void,
    _sqos: *const c_void,
    _gqos: *const c_void,
) -> i32 {
    connect(s, name, len)
}

pub extern "system" fn WSAConnectByNameA(
    s: Socket,
    node: *const c_char,
    _service: *const c_char,
    _local_len: *mut u32,
    _local: *mut c_void,
    _remote_len: *mut u32,
    _remote: *mut c_void,
    _timeout: *const c_void,
    _reserved: *mut c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return 0;
    }
    let name = narrow(node).unwrap_or_default();
    let code = if name.parse::<IpAddr>().is_ok() {
        WSAENETUNREACH
    } else {
        WSAHOST_NOT_FOUND
    };
    once("connect by name refused", name);
    wsa_error(code);
    0
}

pub extern "system" fn WSAConnectByNameW(
    s: Socket,
    node: *const u16,
    _service: *const u16,
    _local_len: *mut u32,
    _local: *mut c_void,
    _remote_len: *mut u32,
    _remote: *mut c_void,
    _timeout: *const c_void,
    _reserved: *mut c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return 0;
    }
    let name = wide(node).unwrap_or_default();
    let code = if name.parse::<IpAddr>().is_ok() {
        WSAENETUNREACH
    } else {
        WSAHOST_NOT_FOUND
    };
    once("connect by name refused", name);
    wsa_error(code);
    0
}

pub extern "system" fn WSAConnectByList(
    s: Socket,
    _list: *const u8,
    _local_len: *mut u32,
    _local: *mut c_void,
    _remote_len: *mut u32,
    _remote: *mut c_void,
    _timeout: *const c_void,
    _reserved: *mut c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return 0;
    }
    once("connect by list refused", "list".into());
    wsa_error(WSAENETUNREACH);
    0
}

pub extern "system" fn WSAJoinLeaf(
    s: Socket,
    name: *const u8,
    len: i32,
    _caller_data: *const c_void,
    _callee_data: *mut c_void,
    _sqos: *const c_void,
    _gqos: *const c_void,
    _flags: u32,
) -> Socket {
    if !check_socket_exists(s) {
        return INVALID_SOCKET;
    }
    fail_connect("join leaf refused", name, len);
    INVALID_SOCKET
}

extern "system" fn connect_ex(
    s: Socket,
    name: *const u8,
    len: i32,
    _send: *const c_void,
    _send_len: u32,
    _sent: *mut u32,
    _overlapped: *mut c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return 0;
    }
    fail_connect("ConnectEx refused", name, len);
    0
}

pub extern "system" fn WSAIoctl(
    s: Socket,
    code: u32,
    input: *const c_void,
    input_len: u32,
    output: *mut c_void,
    output_len: u32,
    returned: *mut u32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    match code {
        SIO_GET_MULTIPLE_EXTENSION_FUNCTION_POINTER => {
            wsa_error(WSAEINVAL);
            SOCKET_ERROR
        }
        SIO_GET_EXTENSION_FUNCTION_POINTER => {
            if input.is_null() || input_len < 16 || output.is_null() || output_len < 8 {
                wsa_error(WSAEFAULT);
                return SOCKET_ERROR;
            }
            // SAFETY: caller provides 16 readable bytes in `input` and 8 writable bytes in `output`.
            unsafe {
                let ptr = match input.cast::<Guid>().read_unaligned() {
                    WSAID_CONNECTEX => connect_ex as *const () as usize,
                    WSAID_WSASENDMSG => WSASendMsg as *const () as usize,
                    _ => {
                        wsa_error(WSAEOPNOTSUPP);
                        return SOCKET_ERROR;
                    }
                };
                output.cast::<usize>().write_unaligned(ptr);
                if !returned.is_null() {
                    *returned = std::mem::size_of::<usize>() as u32;
                }
            }
            wsa_error(0);
            0
        }
        FIONBIO => {
            if input.is_null() || input_len < 4 {
                wsa_error(WSAEFAULT);
                return SOCKET_ERROR;
            }
            // SAFETY: caller provides 4 readable bytes in `input`.
            let flag = unsafe { input.cast::<u32>().read_unaligned() } != 0;
            if let Some(sock) = SOCKETS.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&s) {
                sock.nonblocking = flag;
            }
            if !returned.is_null() {
                // SAFETY: caller provides writable `u32`.
                unsafe { *returned = 0 };
            }
            wsa_error(0);
            0
        }
        FIONREAD => {
            if output.is_null() || output_len < 4 {
                wsa_error(WSAEFAULT);
                return SOCKET_ERROR;
            }
            // SAFETY: caller provides 4 writable bytes in `output`.
            unsafe {
                output.cast::<u32>().write_unaligned(0);
                if !returned.is_null() {
                    *returned = 4;
                }
            }
            wsa_error(0);
            0
        }
        _ => {
            wsa_error(WSAEOPNOTSUPP);
            SOCKET_ERROR
        }
    }
}

pub extern "system" fn send(s: Socket, _buf: *const u8, _len: i32, _flags: i32) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    wsa_error(WSAENOTCONN);
    SOCKET_ERROR
}

pub extern "system" fn WSASend(
    s: Socket,
    _buffers: *const c_void,
    _count: u32,
    _sent: *mut u32,
    _flags: u32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    wsa_error(WSAENOTCONN);
    SOCKET_ERROR
}

pub extern "system" fn sendto(
    s: Socket,
    _buf: *const u8,
    _len: i32,
    _flags: i32,
    to: *const u8,
    to_len: i32,
) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    once("datagram refused", shown(socket_addr(to, to_len)));
    wsa_error(WSAENETUNREACH);
    SOCKET_ERROR
}

pub extern "system" fn WSASendTo(
    s: Socket,
    _buffers: *const c_void,
    _count: u32,
    _sent: *mut u32,
    _flags: u32,
    to: *const u8,
    to_len: i32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    once("datagram refused", shown(socket_addr(to, to_len)));
    wsa_error(WSAENETUNREACH);
    SOCKET_ERROR
}

pub extern "system" fn WSASendMsg(
    s: Socket,
    _message: *const c_void,
    _flags: u32,
    _sent: *mut u32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    if !check_socket_exists(s) {
        return SOCKET_ERROR;
    }
    once("WSASendMsg refused", "msg".into());
    wsa_error(WSAENETUNREACH);
    SOCKET_ERROR
}

fn fail_recv(s: Socket) -> i32 {
    let table = SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sock) = table.get(&s) else {
        wsa_error(WSAENOTSOCK);
        return SOCKET_ERROR;
    };
    if sock.nonblocking {
        wsa_error(WSAEWOULDBLOCK);
    } else {
        wsa_error(WSAENOTCONN);
    }
    SOCKET_ERROR
}

pub extern "system" fn recv(s: Socket, _buf: *mut u8, _len: i32, _flags: i32) -> i32 {
    fail_recv(s)
}

pub extern "system" fn WSARecv(
    s: Socket,
    _buffers: *mut c_void,
    _count: u32,
    _recvd: *mut u32,
    _flags: *mut u32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    fail_recv(s)
}

pub extern "system" fn recvfrom(
    s: Socket,
    _buf: *mut u8,
    _len: i32,
    _flags: i32,
    _from: *mut u8,
    _from_len: *mut i32,
) -> i32 {
    fail_recv(s)
}

pub extern "system" fn WSARecvFrom(
    s: Socket,
    _buffers: *mut c_void,
    _count: u32,
    _recvd: *mut u32,
    _flags: *mut u32,
    _from: *mut u8,
    _from_len: *mut i32,
    _overlapped: *mut c_void,
    _completion: *const c_void,
) -> i32 {
    fail_recv(s)
}

// Forward, reverse, and name-space lookups (pure offline refusals).

fn fail_addrinfo(result: *mut *mut c_void, what: &'static str, name: Option<String>) -> i32 {
    if !result.is_null() {
        // SAFETY: caller provides writable result pointer.
        unsafe { *result = std::ptr::null_mut() };
    }
    once(what, name.unwrap_or_else(|| "null".into()));
    wsa_error(WSAHOST_NOT_FOUND);
    WSAHOST_NOT_FOUND
}

pub extern "system" fn getaddrinfo(
    node: *const c_char,
    _service: *const c_char,
    _hints: *const c_void,
    result: *mut *mut c_void,
) -> i32 {
    fail_addrinfo(result, "name lookup refused", narrow(node))
}

pub extern "system" fn GetAddrInfoW(
    node: *const u16,
    _service: *const u16,
    _hints: *const c_void,
    result: *mut *mut c_void,
) -> i32 {
    fail_addrinfo(result, "name lookup refused", wide(node))
}

pub extern "system" fn GetAddrInfoExA(
    name: *const c_char,
    _service: *const c_char,
    _namespace: u32,
    _provider: *const c_void,
    _hints: *const c_void,
    result: *mut *mut c_void,
    _timeout: *const c_void,
    _overlapped: *mut c_void,
    _completion: *const c_void,
    handle: *mut Handle,
) -> i32 {
    if !handle.is_null() {
        // SAFETY: caller provides writable handle pointer.
        unsafe { *handle = std::ptr::null_mut() };
    }
    fail_addrinfo(result, "name lookup refused", narrow(name))
}

pub extern "system" fn GetAddrInfoExW(
    name: *const u16,
    _service: *const u16,
    _namespace: u32,
    _provider: *const c_void,
    _hints: *const c_void,
    result: *mut *mut c_void,
    _timeout: *const c_void,
    _overlapped: *mut c_void,
    _completion: *const c_void,
    handle: *mut Handle,
) -> i32 {
    if !handle.is_null() {
        // SAFETY: caller provides writable handle pointer.
        unsafe { *handle = std::ptr::null_mut() };
    }
    fail_addrinfo(result, "name lookup refused", wide(name))
}

pub extern "system" fn freeaddrinfo(_addrinfo: *mut c_void) {}
pub extern "system" fn FreeAddrInfoW(_addrinfo: *mut c_void) {}
pub extern "system" fn FreeAddrInfoEx(_addrinfo: *mut c_void) {}
pub extern "system" fn FreeAddrInfoExW(_addrinfo: *mut c_void) {}

pub extern "system" fn gethostbyname(name: *const c_char) -> *mut c_void {
    once("name lookup refused", narrow(name).unwrap_or_default());
    wsa_error(WSAHOST_NOT_FOUND);
    std::ptr::null_mut()
}

pub extern "system" fn WSAAsyncGetHostByName(
    _window: Handle,
    _message: u32,
    name: *const c_char,
    _buf: *mut c_char,
    _buf_len: i32,
) -> Handle {
    once("name lookup refused", narrow(name).unwrap_or_default());
    wsa_error(WSAHOST_NOT_FOUND);
    std::ptr::null_mut()
}

pub extern "system" fn gethostbyaddr(_addr: *const c_char, _len: i32, _kind: i32) -> *mut c_void {
    once("reverse lookup refused", "addr".into());
    wsa_error(WSAHOST_NOT_FOUND);
    std::ptr::null_mut()
}

pub extern "system" fn WSAAsyncGetHostByAddr(
    _window: Handle,
    _message: u32,
    _addr: *const c_char,
    _len: i32,
    _kind: i32,
    _buf: *mut c_char,
    _buf_len: i32,
) -> Handle {
    once("reverse lookup refused", "addr".into());
    wsa_error(WSAHOST_NOT_FOUND);
    std::ptr::null_mut()
}

pub extern "system" fn getnameinfo(
    _sa: *const u8,
    _sa_len: i32,
    _host: *mut c_char,
    _host_len: u32,
    _serv: *mut c_char,
    _serv_len: u32,
    _flags: i32,
) -> i32 {
    once("reverse lookup refused", "sockaddr".into());
    wsa_error(WSAHOST_NOT_FOUND);
    WSAHOST_NOT_FOUND
}

pub extern "system" fn GetNameInfoW(
    _sa: *const u8,
    _sa_len: i32,
    _host: *mut u16,
    _host_len: u32,
    _serv: *mut u16,
    _serv_len: u32,
    _flags: i32,
) -> i32 {
    once("reverse lookup refused", "sockaddr".into());
    wsa_error(WSAHOST_NOT_FOUND);
    WSAHOST_NOT_FOUND
}

pub extern "system" fn WSALookupServiceBeginA(
    _restrictions: *const c_void,
    _flags: u32,
    _lookup: *mut Handle,
) -> i32 {
    once("name-space query refused", "any".into());
    wsa_error(WSASERVICE_NOT_FOUND);
    SOCKET_ERROR
}

pub extern "system" fn WSALookupServiceBeginW(
    restrictions: *const c_void,
    flags: u32,
    lookup: *mut Handle,
) -> i32 {
    WSALookupServiceBeginA(restrictions, flags, lookup)
}

pub extern "system" fn WSALookupServiceNextA(
    _lookup: Handle,
    _flags: u32,
    _len: *mut u32,
    _results: *mut c_void,
) -> i32 {
    wsa_error(WSA_E_NO_MORE);
    SOCKET_ERROR
}

pub extern "system" fn WSALookupServiceNextW(
    lookup: Handle,
    flags: u32,
    len: *mut u32,
    results: *mut c_void,
) -> i32 {
    WSALookupServiceNextA(lookup, flags, len, results)
}

pub extern "system" fn WSALookupServiceEnd(_lookup: Handle) -> i32 {
    wsa_error(0);
    0
}

// Pure offline WinHTTP stubs.

pub extern "system" fn WinHttpOpen(
    _agent: *const u16,
    access: u32,
    _proxy: *const u16,
    _bypass: *const u16,
    _flags: u32,
) -> Handle {
    if access != WINHTTP_ACCESS_TYPE_NO_PROXY {
        once("HTTP proxy ignored", format!("access type {access}"));
    }
    let handle = NEXT_WINHTTP.fetch_add(1, Ordering::Relaxed);
    WINHTTP_HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle, ());
    handle as Handle
}

pub extern "system" fn WinHttpCloseHandle(handle: Handle) -> i32 {
    let removed = WINHTTP_HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(handle as usize))
        .is_some();
    if removed {
        1
    } else {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        0
    }
}

pub extern "system" fn WinHttpSetOption(
    handle: Handle,
    option: u32,
    _buffer: *const c_void,
    _len: u32,
) -> i32 {
    if !handle.is_null() {
        let valid = WINHTTP_HANDLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(handle as usize));
        if !valid {
            // SAFETY: no pointers.
            unsafe { SetLastError(ERROR_INVALID_HANDLE) };
            return 0;
        }
    }
    if option == WINHTTP_OPTION_PROXY {
        once("HTTP proxy ignored", "WINHTTP_OPTION_PROXY".into());
    }
    1
}

pub extern "system" fn WinHttpSetTimeouts(
    handle: Handle,
    _resolve: i32,
    _connect: i32,
    _send: i32,
    _receive: i32,
) -> i32 {
    let valid = WINHTTP_HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(handle as usize));
    if !valid {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return 0;
    }
    1
}

pub extern "system" fn WinHttpSetStatusCallback(
    _handle: Handle,
    _callback: *const c_void,
    _flags: u32,
    _reserved: usize,
) -> *mut c_void {
    std::ptr::null_mut()
}

pub extern "system" fn WinHttpQueryOption(
    _handle: Handle,
    _option: u32,
    _buffer: *mut c_void,
    _len: *mut u32,
) -> i32 {
    // SAFETY: no pointers.
    unsafe { SetLastError(ERROR_WINHTTP_INVALID_OPTION) };
    0
}

fn assign_url_part(
    src_base: *const u16,
    offset: usize,
    len: usize,
    out_ptr: &mut *mut u16,
    out_len: &mut u32,
) -> bool {
    if out_ptr.is_null() {
        if *out_len != 0 {
            // SAFETY: caller asked for pointer-into-source mode.
            *out_ptr = unsafe { src_base.add(offset).cast_mut() };
            *out_len = len as u32;
        }
        return true;
    }
    let cap = *out_len as usize;
    if cap == 0 {
        return true;
    }
    if len >= cap {
        return false;
    }
    // SAFETY: source range is within `url` and caller buffer holds `cap` code units.
    unsafe {
        if len > 0 {
            std::ptr::copy_nonoverlapping(src_base.add(offset), *out_ptr, len);
        }
        *(*out_ptr).add(len) = 0;
    }
    *out_len = len as u32;
    true
}

/// Pure in-process `WinHttpCrackUrl` implementation supporting both buffer-copy
/// and pointer-into-source output modes.
pub extern "system" fn WinHttpCrackUrl(
    url: *const u16,
    url_len: u32,
    _flags: u32,
    components: *mut UrlComponentsW,
) -> i32 {
    if url.is_null() || components.is_null() {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    }
    // SAFETY: caller passes a valid `URL_COMPONENTSW`.
    let comp = unsafe { &mut *components };
    if (comp.dwStructSize as usize) < std::mem::size_of::<UrlComponentsW>() {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    }
    // SAFETY: caller passes NUL-terminated or `url_len`-length UTF-16 slice.
    let units = unsafe {
        let len = if url_len == 0 {
            (0..).take_while(|&i| *url.add(i) != 0).count()
        } else {
            url_len as usize
        };
        std::slice::from_raw_parts(url, len)
    };
    let find_ascii = |slice: &[u16], needle: &[u8]| -> Option<usize> {
        slice
            .windows(needle.len())
            .position(|w| w.iter().zip(needle).all(|(&u, &b)| u == b as u16))
    };
    let Some(scheme_end) = find_ascii(units, b"://") else {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    };
    let scheme_str = String::from_utf16_lossy(&units[..scheme_end]);
    let (scheme_id, default_port) = if scheme_str.eq_ignore_ascii_case("http") {
        (INTERNET_SCHEME_HTTP, 80u16)
    } else if scheme_str.eq_ignore_ascii_case("https") {
        (INTERNET_SCHEME_HTTPS, 443u16)
    } else {
        (0, 0u16)
    };
    comp.nScheme = scheme_id;

    let authority_start = scheme_end + 3;
    let path_rel = units[authority_start..]
        .iter()
        .position(|&u| u == b'/' as u16 || u == b'?' as u16 || u == b'#' as u16);
    let authority_end = path_rel.map_or(units.len(), |i| authority_start + i);
    let authority = &units[authority_start..authority_end];

    let (user_range, pass_range, hostport_start) = match authority.iter().rposition(|&u| u == b'@' as u16) {
        Some(at) => {
            let userinfo = &authority[..at];
            match userinfo.iter().position(|&u| u == b':' as u16) {
                Some(colon) => (
                    (authority_start, colon),
                    (authority_start + colon + 1, at - colon - 1),
                    authority_start + at + 1,
                ),
                None => ((authority_start, at), (authority_start + at, 0), authority_start + at + 1),
            }
        }
        None => ((authority_start, 0), (authority_start, 0), authority_start),
    };

    let hostport = &units[hostport_start..authority_end];
    let (host_off, host_len, port) = if hostport.first() == Some(&(b'[' as u16)) {
        if let Some(close) = hostport.iter().position(|&u| u == b']' as u16) {
            let port = if hostport.get(close + 1) == Some(&(b':' as u16)) {
                String::from_utf16_lossy(&hostport[close + 2..])
                    .parse::<u16>()
                    .unwrap_or(default_port)
            } else {
                default_port
            };
            (hostport_start + 1, close - 1, port)
        } else {
            // SAFETY: no pointers.
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return 0;
        }
    } else if let Some(colon) = hostport.iter().rposition(|&u| u == b':' as u16) {
        let port = String::from_utf16_lossy(&hostport[colon + 1..])
            .parse::<u16>()
            .unwrap_or(default_port);
        (hostport_start, colon, port)
    } else {
        (hostport_start, hostport.len(), default_port)
    };
    comp.nPort = port;

    let extra_rel = units[authority_end..]
        .iter()
        .position(|&u| u == b'?' as u16 || u == b'#' as u16);
    let (path_off, path_len, extra_off, extra_len) = match extra_rel {
        Some(rel) => (
            authority_end,
            rel,
            authority_end + rel,
            units.len() - (authority_end + rel),
        ),
        None => (authority_end, units.len() - authority_end, units.len(), 0),
    };

    let ok = assign_url_part(url, 0, scheme_end, &mut comp.lpszScheme, &mut comp.dwSchemeLength)
        && assign_url_part(
            url,
            user_range.0,
            user_range.1,
            &mut comp.lpszUserName,
            &mut comp.dwUserNameLength,
        )
        && assign_url_part(
            url,
            pass_range.0,
            pass_range.1,
            &mut comp.lpszPassword,
            &mut comp.dwPasswordLength,
        )
        && assign_url_part(
            url,
            host_off,
            host_len,
            &mut comp.lpszHostName,
            &mut comp.dwHostNameLength,
        )
        && assign_url_part(
            url,
            path_off,
            path_len,
            &mut comp.lpszUrlPath,
            &mut comp.dwUrlPathLength,
        )
        && assign_url_part(
            url,
            extra_off,
            extra_len,
            &mut comp.lpszExtraInfo,
            &mut comp.dwExtraInfoLength,
        );
    if !ok {
        // SAFETY: no pointers.
        unsafe { SetLastError(ERROR_INSUFFICIENT_BUFFER) };
        return 0;
    }
    1
}

fn fail_winhttp_connect(what: &'static str, detail: String) {
    once(what, detail);
    // SAFETY: no pointers.
    unsafe { SetLastError(ERROR_WINHTTP_CANNOT_CONNECT) };
}

pub extern "system" fn WinHttpConnect(
    _session: Handle,
    server: *const u16,
    port: u16,
    _reserved: u32,
) -> Handle {
    let name = wide(server).unwrap_or_default();
    fail_winhttp_connect("HTTP connection refused", format!("{name}:{port}"));
    std::ptr::null_mut()
}

pub extern "system" fn WinHttpOpenRequest(
    _connect: Handle,
    _verb: *const u16,
    object: *const u16,
    _version: *const u16,
    _referrer: *const u16,
    _accept_types: *const *const u16,
    _flags: u32,
) -> Handle {
    let target = wide(object).unwrap_or_default();
    fail_winhttp_connect("HTTP request refused", target);
    std::ptr::null_mut()
}

pub extern "system" fn WinHttpAddRequestHeaders(
    _request: Handle,
    _headers: *const u16,
    _len: u32,
    _modifiers: u32,
) -> i32 {
    fail_winhttp_connect("HTTP headers refused", "offline".into());
    0
}

pub extern "system" fn WinHttpSendRequest(
    _request: Handle,
    _headers: *const u16,
    _headers_len: u32,
    _optional: *const c_void,
    _optional_len: u32,
    _total_len: u32,
    _context: usize,
) -> i32 {
    fail_winhttp_connect("HTTP send refused", "offline".into());
    0
}

pub extern "system" fn WinHttpReceiveResponse(_request: Handle, _reserved: *mut c_void) -> i32 {
    fail_winhttp_connect("HTTP receive refused", "offline".into());
    0
}

pub extern "system" fn WinHttpQueryHeaders(
    _request: Handle,
    _info_level: u32,
    _name: *const u16,
    _buffer: *mut c_void,
    _buffer_len: *mut u32,
    _index: *mut u32,
) -> i32 {
    fail_winhttp_connect("HTTP query headers refused", "offline".into());
    0
}

pub extern "system" fn WinHttpQueryDataAvailable(_request: Handle, _available: *mut u32) -> i32 {
    fail_winhttp_connect("HTTP query data refused", "offline".into());
    0
}

pub extern "system" fn WinHttpReadData(
    _request: Handle,
    _buffer: *mut c_void,
    _to_read: u32,
    _read: *mut u32,
) -> i32 {
    fail_winhttp_connect("HTTP read refused", "offline".into());
    0
}

pub extern "system" fn WinHttpWriteData(
    _request: Handle,
    _buffer: *const c_void,
    _to_write: u32,
    _written: *mut u32,
) -> i32 {
    fail_winhttp_connect("HTTP write refused", "offline".into());
    0
}

/// Proxy auto-detection asks the network (DHCP, DNS, a PAC download).
fn no_auto_proxy() -> u32 {
    once("HTTP proxy auto-detection refused", "WPAD/PAC".into());
    ERROR_WINHTTP_AUTODETECTION_FAILED
}

pub extern "system" fn WinHttpDetectAutoProxyConfigUrl(_flags: u32, _url: *mut *mut u16) -> i32 {
    // SAFETY: no pointers.
    unsafe { SetLastError(no_auto_proxy()) };
    0
}

pub extern "system" fn WinHttpGetProxyForUrl(
    _session: Handle,
    _url: *const u16,
    _options: *const c_void,
    _info: *mut c_void,
) -> i32 {
    // SAFETY: no pointers.
    unsafe { SetLastError(no_auto_proxy()) };
    0
}

pub extern "system" fn WinHttpGetProxyForUrlEx(
    _resolver: Handle,
    _url: *const u16,
    _options: *const c_void,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

pub extern "system" fn WinHttpGetProxyForUrlEx2(
    _resolver: Handle,
    _url: *const u16,
    _options: *const c_void,
    _selection_len: u32,
    _selection: *const u8,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

pub extern "system" fn WinHttpGetProxySettingsEx(
    _resolver: Handle,
    _kind: i32,
    _params: *const c_void,
    _context: usize,
) -> u32 {
    no_auto_proxy()
}

/// Winsock imports by ordinal; the Winsock 1.1 numbers are fixed.
fn ordinal(name: &'static str, f: usize) -> HleExport {
    HleExport { name, address: f }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "net",
        dlls: &["ws2_32.dll", "winhttp.dll"],
        exports: vec![
            // Winsock lifetime & error state
            hle_export!(WSAStartup),
            hle_export!(WSACleanup),
            hle_export!(WSAGetLastError),
            hle_export!(WSASetLastError),
            // Byte-order & address conversion helpers
            hle_export!(htons),
            hle_export!(ntohs),
            hle_export!(htonl),
            hle_export!(ntohl),
            hle_export!(inet_addr),
            hle_export!(inet_ntoa),
            hle_export!(inet_pton),
            hle_export!(InetPtonW),
            hle_export!(inet_ntop),
            hle_export!(InetNtopW),
            hle_export!(gethostname),
            hle_export!(GetHostNameW),
            // Synthetic socket lifecycle & options
            hle_export!(socket),
            hle_export!(WSASocketA),
            hle_export!(WSASocketW),
            hle_export!(closesocket),
            hle_export!(shutdown),
            hle_export!(setsockopt),
            hle_export!(getsockopt),
            hle_export!(ioctlsocket),
            hle_export!(bind),
            hle_export!(getsockname),
            hle_export!(getpeername),
            hle_export!(listen),
            hle_export!(accept),
            hle_export!(WSAAccept),
            hle_export!(__WSAFDIsSet),
            hle_export!(select),
            hle_export!(WSAPoll),
            // Connects & I/O refusals
            hle_export!(connect),
            hle_export!(WSAConnect),
            hle_export!(WSAConnectByNameA),
            hle_export!(WSAConnectByNameW),
            hle_export!(WSAConnectByList),
            hle_export!(WSAJoinLeaf),
            hle_export!(WSAIoctl),
            hle_export!(send),
            hle_export!(WSASend),
            hle_export!(sendto),
            hle_export!(WSASendTo),
            hle_export!(WSASendMsg),
            hle_export!(recv),
            hle_export!(WSARecv),
            hle_export!(recvfrom),
            hle_export!(WSARecvFrom),
            // Lookups (pure offline refusals)
            hle_export!(getaddrinfo),
            hle_export!(GetAddrInfoW),
            hle_export!(GetAddrInfoExA),
            hle_export!(GetAddrInfoExW),
            hle_export!(freeaddrinfo),
            hle_export!(FreeAddrInfoW),
            hle_export!(FreeAddrInfoEx),
            hle_export!(FreeAddrInfoExW),
            hle_export!(gethostbyname),
            hle_export!(WSAAsyncGetHostByName),
            hle_export!(gethostbyaddr),
            hle_export!(WSAAsyncGetHostByAddr),
            hle_export!(getnameinfo),
            hle_export!(GetNameInfoW),
            hle_export!(WSALookupServiceBeginA),
            hle_export!(WSALookupServiceBeginW),
            hle_export!(WSALookupServiceNextA),
            hle_export!(WSALookupServiceNextW),
            hle_export!(WSALookupServiceEnd),
            // WinHTTP (pure offline)
            hle_export!(WinHttpOpen),
            hle_export!(WinHttpCloseHandle),
            hle_export!(WinHttpSetOption),
            hle_export!(WinHttpSetTimeouts),
            hle_export!(WinHttpSetStatusCallback),
            hle_export!(WinHttpQueryOption),
            hle_export!(WinHttpCrackUrl),
            hle_export!(WinHttpConnect),
            hle_export!(WinHttpOpenRequest),
            hle_export!(WinHttpAddRequestHeaders),
            hle_export!(WinHttpSendRequest),
            hle_export!(WinHttpReceiveResponse),
            hle_export!(WinHttpQueryHeaders),
            hle_export!(WinHttpQueryDataAvailable),
            hle_export!(WinHttpReadData),
            hle_export!(WinHttpWriteData),
            hle_export!(WinHttpDetectAutoProxyConfigUrl),
            hle_export!(WinHttpGetProxyForUrl),
            hle_export!(WinHttpGetProxyForUrlEx),
            hle_export!(WinHttpGetProxyForUrlEx2),
            hle_export!(WinHttpGetProxySettingsEx),
            // Fixed Winsock 1.1 ordinals
            ordinal("#1", accept as *const () as usize),
            ordinal("#2", bind as *const () as usize),
            ordinal("#3", closesocket as *const () as usize),
            ordinal("#4", connect as *const () as usize),
            ordinal("#5", getpeername as *const () as usize),
            ordinal("#6", getsockname as *const () as usize),
            ordinal("#7", getsockopt as *const () as usize),
            ordinal("#8", htonl as *const () as usize),
            ordinal("#9", htons as *const () as usize),
            ordinal("#10", ioctlsocket as *const () as usize),
            ordinal("#11", inet_addr as *const () as usize),
            ordinal("#12", inet_ntoa as *const () as usize),
            ordinal("#13", listen as *const () as usize),
            ordinal("#14", ntohl as *const () as usize),
            ordinal("#15", ntohs as *const () as usize),
            ordinal("#16", recv as *const () as usize),
            ordinal("#17", recvfrom as *const () as usize),
            ordinal("#18", select as *const () as usize),
            ordinal("#19", send as *const () as usize),
            ordinal("#20", sendto as *const () as usize),
            ordinal("#21", setsockopt as *const () as usize),
            ordinal("#22", shutdown as *const () as usize),
            ordinal("#23", socket as *const () as usize),
            ordinal("#51", gethostbyaddr as *const () as usize),
            ordinal("#52", gethostbyname as *const () as usize),
            ordinal("#57", gethostname as *const () as usize),
            ordinal("#102", WSAAsyncGetHostByAddr as *const () as usize),
            ordinal("#103", WSAAsyncGetHostByName as *const () as usize),
            ordinal("#111", WSAGetLastError as *const () as usize),
            ordinal("#112", WSASetLastError as *const () as usize),
            ordinal("#115", WSAStartup as *const () as usize),
            ordinal("#116", WSACleanup as *const () as usize),
            ordinal("#151", __WSAFDIsSet as *const () as usize),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostPolicy;

    #[test]
    fn host_policy_blocks_network_dlls() {
        let policy = HostPolicy::default();
        assert!(!policy.allows("ws2_32.dll"));
        assert!(!policy.allows("WS2_32.DLL"));
        assert!(!policy.allows("winhttp.dll"));
        assert!(!policy.allows("iphlpapi.dll"));
    }

    #[test]
    fn winsock_lifecycle_bind_options_select_and_refusals() {
        let mut data = std::mem::MaybeUninit::<WsaData>::uninit();
        assert_eq!(WSAStartup(0x0202, data.as_mut_ptr()), 0);
        // SAFETY: initialized by WSAStartup above.
        assert_eq!(unsafe { data.assume_init() }.wVersion, 0x0202);

        let s = socket(AF_INET as i32, SOCK_STREAM, 6);
        assert_ne!(s, INVALID_SOCKET);
        assert!(s >= 0x2000);

        let mut kind = 0i32;
        let mut opt_len = 4i32;
        assert_eq!(
            getsockopt(s, SOL_SOCKET, SO_TYPE, (&raw mut kind).cast(), &mut opt_len),
            0
        );
        assert_eq!(kind, SOCK_STREAM);

        let mut nb = 1u32;
        assert_eq!(ioctlsocket(s, FIONBIO as i32, &mut nb), 0);

        // Bind to 0.0.0.0:8080 -> normalized to 127.0.0.1:8080.
        let mut any = [0u8; 16];
        any[0..2].copy_from_slice(&AF_INET.to_le_bytes());
        any[2..4].copy_from_slice(&8080u16.to_be_bytes());
        assert_eq!(bind(s, any.as_ptr(), any.len() as i32), 0);

        let mut out = [0u8; 16];
        let mut out_len = 16i32;
        assert_eq!(getsockname(s, out.as_mut_ptr(), &mut out_len), 0);
        assert_eq!(out_len, 16);
        assert_eq!(&out[4..8], &[127, 0, 0, 1]);
        assert_eq!(u16::from_be_bytes([out[2], out[3]]), 8080);

        // Public IP bind refused.
        let mut pub_addr = [0u8; 16];
        pub_addr[0..2].copy_from_slice(&AF_INET.to_le_bytes());
        pub_addr[4..8].copy_from_slice(&[8, 8, 8, 8]);
        assert_eq!(bind(s, pub_addr.as_ptr(), pub_addr.len() as i32), SOCKET_ERROR);
        assert_eq!(WSAGetLastError(), WSAEADDRNOTAVAIL);

        assert_eq!(listen(s, 4), 0);
        assert_eq!(accept(s, std::ptr::null_mut(), std::ptr::null_mut()), INVALID_SOCKET);
        assert_eq!(WSAGetLastError(), WSAEWOULDBLOCK);

        // Connect refused offline.
        let mut loop_addr = [0u8; 16];
        loop_addr[0..2].copy_from_slice(&AF_INET.to_le_bytes());
        loop_addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(connect(s, loop_addr.as_ptr(), loop_addr.len() as i32), SOCKET_ERROR);
        assert_eq!(WSAGetLastError(), WSAENETUNREACH);

        // select zeroes fd_count.
        #[repr(C)]
        struct TestFdSet {
            count: u32,
            _pad: u32,
            fds: [Socket; 4],
        }
        let mut set = TestFdSet {
            count: 1,
            _pad: 0,
            fds: [s, 0, 0, 0],
        };
        assert_eq!(__WSAFDIsSet(s, (&raw const set).cast()), 1);
        let tv = TimeVal {
            tv_sec: 0,
            tv_usec: 0,
        };
        assert_eq!(
            select(
                0,
                (&raw mut set).cast(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &tv
            ),
            0
        );
        assert_eq!(set.count, 0);

        // getaddrinfo refused offline.
        let mut res = 1usize as *mut c_void;
        assert_eq!(
            getaddrinfo(
                c"localhost".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &mut res
            ),
            WSAHOST_NOT_FOUND
        );
        assert!(res.is_null());

        assert_eq!(closesocket(s), 0);
        assert_eq!(closesocket(s), SOCKET_ERROR);
        assert_eq!(WSAGetLastError(), WSAENOTSOCK);
        assert_eq!(WSACleanup(), 0);
    }

    #[test]
    fn byte_order_and_address_helpers() {
        assert_eq!(ntohs(htons(0x1234)), 0x1234);
        assert_eq!(ntohl(htonl(0x1234_5678)), 0x1234_5678);

        let ip = inet_addr(c"127.0.0.1".as_ptr());
        assert_eq!(ip.to_ne_bytes(), [127, 0, 0, 1]);
        assert_eq!(inet_addr(c"not-an-ip".as_ptr()), INADDR_NONE);

        // SAFETY: `inet_ntoa` returns a valid NUL-terminated thread-local string.
        let text = unsafe { CStr::from_ptr(inet_ntoa(ip)) }.to_str().unwrap();
        assert_eq!(text, "127.0.0.1");

        let mut raw = [0u8; 4];
        assert_eq!(inet_pton(AF_INET as i32, c"10.0.0.1".as_ptr(), raw.as_mut_ptr().cast()), 1);
        assert_eq!(raw, [10, 0, 0, 1]);
        let mut out = [0i8; 32];
        let p = inet_ntop(AF_INET as i32, raw.as_ptr().cast(), out.as_mut_ptr(), out.len());
        assert!(!p.is_null());
        // SAFETY: `inet_ntop` writes NUL-terminated text.
        assert_eq!(unsafe { CStr::from_ptr(p) }.to_str().unwrap(), "10.0.0.1");
    }

    #[test]
    fn winhttp_offline_and_crack_url() {
        let session = WinHttpOpen(
            std::ptr::null(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        assert!(!session.is_null());
        assert_eq!(WinHttpSetTimeouts(session, 1, 1, 1, 1), 1);
        assert!(WinHttpSetStatusCallback(session, std::ptr::null(), 0, 0).is_null());

        let host: Vec<u16> = "127.0.0.1\0".encode_utf16().collect();
        assert!(WinHttpConnect(session, host.as_ptr(), 443, 0).is_null());

        let url: Vec<u16> = "https://user:pass@example.com:8443/api/v1?x=1\0"
            .encode_utf16()
            .collect();
        let mut comp = UrlComponentsW {
            dwStructSize: std::mem::size_of::<UrlComponentsW>() as u32,
            lpszScheme: std::ptr::null_mut(),
            dwSchemeLength: u32::MAX,
            nScheme: 0,
            lpszHostName: std::ptr::null_mut(),
            dwHostNameLength: u32::MAX,
            nPort: 0,
            lpszUserName: std::ptr::null_mut(),
            dwUserNameLength: u32::MAX,
            lpszPassword: std::ptr::null_mut(),
            dwPasswordLength: u32::MAX,
            lpszUrlPath: std::ptr::null_mut(),
            dwUrlPathLength: u32::MAX,
            lpszExtraInfo: std::ptr::null_mut(),
            dwExtraInfoLength: u32::MAX,
        };
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut comp), 1);
        assert_eq!(comp.nScheme, INTERNET_SCHEME_HTTPS);
        assert_eq!(comp.nPort, 8443);

        // SAFETY: pointer-into-source slices stay inside `url`.
        unsafe {
            let slice = |p: *mut u16, n: u32| {
                String::from_utf16_lossy(std::slice::from_raw_parts(p, n as usize))
            };
            assert_eq!(slice(comp.lpszScheme, comp.dwSchemeLength), "https");
            assert_eq!(slice(comp.lpszUserName, comp.dwUserNameLength), "user");
            assert_eq!(slice(comp.lpszPassword, comp.dwPasswordLength), "pass");
            assert_eq!(slice(comp.lpszHostName, comp.dwHostNameLength), "example.com");
            assert_eq!(slice(comp.lpszUrlPath, comp.dwUrlPathLength), "/api/v1");
            assert_eq!(slice(comp.lpszExtraInfo, comp.dwExtraInfoLength), "?x=1");
        }

        // Buffer-copy mode.
        let mut host_buf = [0u16; 32];
        let mut comp2 = UrlComponentsW {
            dwStructSize: std::mem::size_of::<UrlComponentsW>() as u32,
            lpszScheme: std::ptr::null_mut(),
            dwSchemeLength: 0,
            nScheme: 0,
            lpszHostName: host_buf.as_mut_ptr(),
            dwHostNameLength: host_buf.len() as u32,
            nPort: 0,
            lpszUserName: std::ptr::null_mut(),
            dwUserNameLength: 0,
            lpszPassword: std::ptr::null_mut(),
            dwPasswordLength: 0,
            lpszUrlPath: std::ptr::null_mut(),
            dwUrlPathLength: 0,
            lpszExtraInfo: std::ptr::null_mut(),
            dwExtraInfoLength: 0,
        };
        let ipv6_url: Vec<u16> = "http://[::1]/status\0".encode_utf16().collect();
        assert_eq!(WinHttpCrackUrl(ipv6_url.as_ptr(), 0, 0, &mut comp2), 1);
        assert_eq!(comp2.nScheme, INTERNET_SCHEME_HTTP);
        assert_eq!(comp2.nPort, 80);
        assert_eq!(
            String::from_utf16_lossy(&host_buf[..comp2.dwHostNameLength as usize]),
            "::1"
        );

        assert_eq!(WinHttpCloseHandle(session), 1);
        assert_eq!(WinHttpCloseHandle(session), 0);
    }
}
