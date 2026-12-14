//! Capsicum capability mode + casper `cap_net` (FreeBSD).
//!
//! ★★ ORDER IS THE WHOLE DESIGN. Everything that needs the global namespace —
//! reading the trust store, forking the casper helper, limiting it — happens
//! in `enter`, BEFORE `cap_enter()`. After it, this process can name no file,
//! no address and no process: `open`, `stat`, `connect`, `bind` and friends
//! fail with `ECAPMODE` in the kernel. What it keeps is a channel to casper,
//! which will resolve a name on port 80/443 and connect a socket to an
//! address IT resolved (`CAPNET_CONNECTDNS`) — and nothing else.
//!
//! That is what M1's gate means by "filesystem access refused at the
//! syscall": not a policy the code follows, a mode the kernel enforces.

use std::ffi::{c_char, c_int, CString};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

/// ★ casper compares the WHOLE sockaddr a connect names against the ones it
/// handed out (port, padding and all), so the struct is rebuilt exactly as
/// getaddrinfo fills it: zeroed, length set, flowinfo and scope carried.
fn std_to_sockaddr(a: SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t, c_int) {
    // SAFETY: sockaddr_storage is a plain C struct; zero-initialization is valid.
    let mut st: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match a {
        SocketAddr::V4(v) => {
            // SAFETY: `st` is `sockaddr_storage`, which is properly aligned and
            // at least as large as `sockaddr_in`.
            let sin = unsafe { &mut *(&mut st as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            sin.sin_family = libc::AF_INET as u8;
            sin.sin_port = v.port().to_be();
            sin.sin_addr.s_addr = u32::from(*v.ip()).to_be();
            (st, std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t, libc::AF_INET)
        }
        SocketAddr::V6(v) => {
            // SAFETY: `st` is `sockaddr_storage`, which is properly aligned and
            // at least as large as `sockaddr_in6`.
            let sin6 = unsafe { &mut *(&mut st as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            sin6.sin6_family = libc::AF_INET6 as u8;
            sin6.sin6_port = v.port().to_be();
            sin6.sin6_flowinfo = v.flowinfo();
            sin6.sin6_addr.s6_addr = v.ip().octets();
            sin6.sin6_scope_id = v.scope_id();
            (st, std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t, libc::AF_INET6)
        }
    }
}

/// Convert a C `sockaddr` pointer of `len` bytes into a `SocketAddr`.
///
/// # Safety
/// If `sa` is non-null, it must be readable for at least `len` bytes.
unsafe fn sockaddr_to_std(sa: *const libc::sockaddr, len: libc::socklen_t) -> Option<SocketAddr> {
    if sa.is_null() || (len as usize) < std::mem::size_of::<libc::sockaddr>() {
        return None;
    }
    // SAFETY: caller guarantees `sa` is readable for `len >= size_of::<sockaddr>()` bytes.
    let family = unsafe { std::ptr::read_unaligned(sa).sa_family } as c_int;
    match family {
        libc::AF_INET if len as usize >= std::mem::size_of::<libc::sockaddr_in>() => {
            // SAFETY: `len >= size_of::<sockaddr_in>()` was checked above; read_unaligned handles any alignment.
            let s = unsafe { std::ptr::read_unaligned(sa as *const libc::sockaddr_in) };
            Some(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(u32::from_be(s.sin_addr.s_addr)), u16::from_be(s.sin_port))))
        }
        libc::AF_INET6 if len as usize >= std::mem::size_of::<libc::sockaddr_in6>() => {
            // SAFETY: `len >= size_of::<sockaddr_in6>()` was checked above; read_unaligned handles any alignment.
            let s = unsafe { std::ptr::read_unaligned(sa as *const libc::sockaddr_in6) };
            Some(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(s.sin6_addr.s6_addr), u16::from_be(s.sin6_port),
                                                  s.sin6_flowinfo, s.sin6_scope_id)))
        }
        _ => None,
    }
}

#[repr(C)] pub struct CapChannel { _p: [u8; 0] }
#[repr(C)] struct CapNetLimit { _p: [u8; 0] }

const CAPNET_NAME2ADDR: u64 = 0x02;
const CAPNET_CONNECTDNS: u64 = 0x40;

#[link(name = "casper")]
extern "C" {
    fn cap_init() -> *mut CapChannel;
    fn cap_service_open(chan: *const CapChannel, name: *const c_char) -> *mut CapChannel;
    fn cap_close(chan: *mut CapChannel);
}
#[link(name = "cap_net")]
extern "C" {
    fn cap_net_limit_init(chan: *mut CapChannel, mode: u64) -> *mut CapNetLimit;
    fn cap_net_limit_name2addr(limit: *mut CapNetLimit, name: *const c_char, serv: *const c_char) -> *mut CapNetLimit;
    fn cap_net_limit(limit: *mut CapNetLimit) -> c_int;
    fn cap_getaddrinfo(chan: *mut CapChannel, host: *const c_char, serv: *const c_char,
                       hints: *const libc::addrinfo, res: *mut *mut libc::addrinfo) -> c_int;
    fn cap_connect(chan: *mut CapChannel, s: c_int, name: *const libc::sockaddr, len: libc::socklen_t) -> c_int;
}
#[link(name = "nv")] extern "C" {}
extern "C" {
    fn cap_enter() -> c_int;
    fn cap_getmode(mode: *mut u32) -> c_int;
}

/// The one network capability left after `enter`.
pub struct Net { chan: *mut CapChannel }

// SAFETY: The channel is used from one thread at a time; casper channels are plain
// descriptors underneath.
unsafe impl Send for Net {}

impl Drop for Net {
    // SAFETY: `self.chan` is a live casper channel opened in `enter()` and closed once on drop.
    fn drop(&mut self) { unsafe { cap_close(self.chan) } }
}

fn err(what: &str) -> io::Error {
    let e = io::Error::last_os_error();
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// Set up casper, then enter capability mode. Irreversible for this process.
pub fn enter() -> io::Result<Net> {
    // SAFETY: opens the casper channel, opens and limits `system.net` to ports 80/443,
    // closes temporary handles on error, and enters Capsicum capability mode.
    unsafe {
        let casper = cap_init();
        if casper.is_null() { return Err(err("cap_init")) }
        let svc = CString::new("system.net").unwrap();
        let net = cap_service_open(casper, svc.as_ptr());
        cap_close(casper);
        if net.is_null() { return Err(err("cap_service_open(system.net)")) }
        // Resolve any host, but only for the web's two ports; connect only to
        // what was resolved. NULL host = any host.
        let mut lim = cap_net_limit_init(net, CAPNET_NAME2ADDR | CAPNET_CONNECTDNS);
        if lim.is_null() { cap_close(net); return Err(err("cap_net_limit_init")) }
        for port in ["443", "80"] {
            let p = CString::new(port).unwrap();
            lim = cap_net_limit_name2addr(lim, std::ptr::null(), p.as_ptr());
            if lim.is_null() { cap_close(net); return Err(err("cap_net_limit_name2addr")) }
        }
        if cap_net_limit(lim) != 0 { cap_close(net); return Err(err("cap_net_limit")) }
        if cap_enter() != 0 { cap_close(net); return Err(err("cap_enter")) }
        Ok(Net { chan: net })
    }
}

/// Enter capability mode with no casper at all: for the local-server
/// fetcher (background-apps.md §4.4), which is handed connected sockets
/// and must dial nothing. Irreversible for this process.
pub fn enter_bare() -> io::Result<()> {
    // SAFETY: cap_enter takes no arguments and only changes this process's mode.
    if unsafe { cap_enter() } != 0 { return Err(err("cap_enter")) }
    Ok(())
}

/// Whether this process is in capability mode — asked of the kernel.
pub fn in_capability_mode() -> bool {
    let mut m = 0u32;
    // SAFETY: `m` is a valid out-pointer for `cap_getmode`.
    unsafe { cap_getmode(&mut m) == 0 && m == 1 }
}

impl Net {
    /// Ask casper to resolve `host:port` (`CAPNET_NAME2ADDR`). The answers are
    /// what `connect_addr` may then reach: casper records every address it
    /// returns, and `CAPNET_CONNECTDNS` refuses a connect to anything else.
    ///
    /// ★ The caller checks these answers BEFORE connecting (threat model
    /// §2.1). That keeps the property M1 was built on — this process connects
    /// only where casper resolved — and adds the one it lacked: where casper
    /// resolved must also be a public address.
    pub fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let h = CString::new(host).map_err(|_| io::Error::other("NUL in host"))?;
        let p = CString::new(port.to_string()).map_err(|_| io::Error::other("NUL in port"))?;
        // SAFETY: zeroed `addrinfo` is valid as hints to `cap_getaddrinfo`.
        let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
        hints.ai_socktype = libc::SOCK_STREAM;
        hints.ai_family = libc::AF_UNSPEC;
        let mut res: *mut libc::addrinfo = std::ptr::null_mut();
        // SAFETY: `self.chan`, `h`, `p`, `hints`, and `&mut res` are valid for the call.
        let rc = unsafe { cap_getaddrinfo(self.chan, h.as_ptr(), p.as_ptr(), &hints, &mut res) };
        if rc != 0 {
            // SAFETY: `gai_strerror` returns a static NUL-terminated error string (check non-null).
            let msg = unsafe {
                let s = libc::gai_strerror(rc);
                if s.is_null() {
                    format!("gai error {rc}")
                } else {
                    std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
                }
            };
            return Err(io::Error::other(format!("resolve {host}:{port}: {msg}")));
        }
        let mut out = vec![];
        let mut ai = res;
        while !ai.is_null() {
            // SAFETY: `ai` is a valid node in the linked list allocated by `cap_getaddrinfo`.
            let a = unsafe { &*ai };
            // SAFETY: `a.ai_addr` is readable for `a.ai_addrlen` bytes per getaddrinfo contract.
            if let Some(sa) = unsafe { sockaddr_to_std(a.ai_addr, a.ai_addrlen) } { out.push(sa) }
            ai = a.ai_next;
        }
        // SAFETY: `res` was returned by `cap_getaddrinfo` (may be null, which freeaddrinfo handles).
        unsafe { libc::freeaddrinfo(res) };
        Ok(out)
    }

    /// Connect to an address `resolve` returned, through casper.
    pub fn connect_addr(&self, addr: SocketAddr) -> io::Result<std::net::TcpStream> {
        use std::os::fd::FromRawFd;
        let (storage, len, family) = std_to_sockaddr(addr);
        // SAFETY: creating a stream socket with valid family and CLOEXEC.
        let s = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if s < 0 { return Err(err("socket")) }
        // SAFETY: `s` is an open socket, `storage` holds `len` valid sockaddr bytes.
        if unsafe { cap_connect(self.chan, s, &storage as *const _ as *const libc::sockaddr, len) } == 0 {
            // SAFETY: `s` is a valid, newly connected socket fd owned solely here.
            return Ok(unsafe { std::net::TcpStream::from_raw_fd(s) });
        }
        let e = err(&format!("connect {addr}"));
        // SAFETY: `s` was opened above and is not wrapped in TcpStream on failure.
        unsafe { libc::close(s) };
        Err(e)
    }

    /// Ask casper to connect to a literal address it did NOT resolve. Exists
    /// so the gate can prove `CAPNET_CONNECTDNS` refuses it.
    pub fn connect_unresolved(&self, addr: std::net::SocketAddrV4) -> io::Result<()> {
        // SAFETY: zeroed `sockaddr_in` is valid before setting fields.
        let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
        sa.sin_family = libc::AF_INET as u8;
        sa.sin_port = addr.port().to_be();
        sa.sin_addr.s_addr = u32::from(*addr.ip()).to_be();
        // SAFETY: creating a stream socket with valid family and CLOEXEC.
        let s = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if s < 0 { return Err(err("socket")) }
        // SAFETY: `s` is open and `sa` is a valid `sockaddr_in` of length `sa.sin_len`.
        let rc = unsafe { cap_connect(self.chan, s, &sa as *const _ as *const libc::sockaddr, sa.sin_len as u32) };
        let e = err("cap_connect");
        // SAFETY: `s` was opened above and is closed here in all cases.
        unsafe { libc::close(s) };
        if rc == 0 { Ok(()) } else { Err(e) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_to_std_rejects_short_buffers_without_oob_read() {
        let sa = libc::sockaddr { sa_len: 0, sa_family: libc::AF_INET as u8, sa_data: [0; 14] };
        // SAFETY: `sa` is valid stack storage, and passing len=0 tests the early length guard.
        assert_eq!(unsafe { sockaddr_to_std(&sa, 0) }, None);
        // SAFETY: `sa` is valid stack storage, smaller than `sockaddr_in`.
        assert_eq!(unsafe { sockaddr_to_std(&sa, 4) }, None);
    }
}
