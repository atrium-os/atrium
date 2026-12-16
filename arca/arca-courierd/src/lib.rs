//! arca-courierd: Arca's courier launcher (arca.md §5.2).
//!
//! An app asks for a courier to one https endpoint. The launcher, not the
//! app, decides everything about it:
//!
//! - **Who:** the app is the kernel's peer uid resolved through the launch
//!   registry, as arcad does it. The courier carries that app's endpoint
//!   persona (`arcad::courier::app_persona`), so it can fill only items
//!   the app stored for this endpoint.
//! - **Where:** the host is resolved here, once, to IPv4 addresses the
//!   address policy admits (no loopback, LAN or metadata endpoint). The
//!   courier's jail gets a pf anchor that passes only those addresses on
//!   that port, and the courier is told the same addresses.
//! - **As whom:** a fresh uid from the courier range, labelled in the
//!   courier registry before the courier starts and retired when it exits.
//!
//! The app gets one end of a socketpair; the courier has the other as its
//! stdin and stdout. Nothing else of the courier's is the app's to touch.
//!
//! Wire: the app sends `u32 LE len | u8 scheme (1 https, 3–7 mail) | str host | u16
//! port [| str partition]` (arcad's endpoint encoding) and reads one status
//! byte; on [`reply::OK`] the courier's socket rides on that byte
//! (SCM_RIGHTS). Only the web broker (arca.md §8.2) may name a partition:
//! that courier carries the user's `web` persona, and Arca gives it
//! cookies only against the broker's tickets.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use arca_store::codec::{Reader, Writer};
use arca_store::Recipient;
use arcad::courier::{UID_FIRST, UID_LAST};
use navigator_fetch::addr;

#[cfg(target_os = "freebsd")]
pub mod jail;

pub const DEFAULT_SOCKET: &str = "/atrium/sockets/arca-courier/courierd.sock";

/// Most live couriers one app may hold: a courier is a jail, so an app
/// that could ask for any number could take the range from every other.
pub const PER_APP: usize = 16;
/// The web broker's: one courier per (partition, origin) in use.
pub const PER_BROKER: usize = 64;

/// The persona of every web courier (the user's web jar; partitions keep
/// its sites apart).
pub const WEB_PERSONA: &str = "web";

/// Most addresses one courier's anchor passes.
pub const MAX_ADDRS: usize = 8;

/// Largest request frame (an endpoint is at most a few hundred bytes).
const MAX_REQUEST: usize = 512;

/// The status byte.
pub mod reply {
    pub const OK: u8 = 0;
    /// The caller is not a launched app with a verified publisher, or not
    /// the web broker and named a partition.
    pub const NOT_AN_APP: u8 = 1;
    /// Not an https endpoint Arca can label.
    pub const BAD_ENDPOINT: u8 = 2;
    /// The host has no address the policy admits.
    pub const NO_ADDRESS: u8 = 3;
    /// The app holds [`super::PER_APP`] couriers, or the range is spent.
    pub const TOO_MANY: u8 = 4;
    /// The jail could not be made.
    pub const FAILED: u8 = 5;
}

pub fn encode_request(host: &str, port: u16, partition: Option<&str>) -> Vec<u8> {
    encode_request_scheme(arca_store::Scheme::Https, host, port, partition)
}

/// A request for a courier of any scheme a courier serves: https, or a mail
/// scheme (mail.md §5.2), which never has a partition.
pub fn encode_request_scheme(scheme: arca_store::Scheme, host: &str, port: u16, partition: Option<&str>) -> Vec<u8> {
    let mut w = Writer::new();
    arcad::proto::write_endpoint_scheme(&mut w, scheme, host, port);
    if let Some(p) = partition {
        w.str(p);
    }
    let body = w.buf;
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

/// The endpoint (and partition) asked for, or `None` for anything out of
/// shape.
pub fn decode_request(body: &[u8]) -> Option<(arca_store::Scheme, String, u16, Option<String>)> {
    let mut r = Reader::new(body);
    let ep = arcad::proto::read_endpoint_any(&mut r).ok()?;
    let partition = if r.remaining() > 0 { Some(r.str(arca_store::model::caps::HOST).ok()?.to_string()) } else { None };
    r.end().ok()?;
    let Recipient::Endpoint { scheme, host, port, .. } = ep else { return None };
    // The same rules as a label's (a mail scheme has no partition).
    Recipient::endpoint(scheme, &host, port, partition.as_deref()).ok()?;
    Some((scheme, host, port, partition))
}

pub fn read_request(s: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = checked_request_len(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request length"))?;
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

/// Validate a 4-byte little-endian request length before allocating (`1..=MAX_REQUEST`).
pub(crate) fn checked_request_len(len: [u8; 4]) -> Option<usize> {
    let n = u32::from_le_bytes(len) as usize;
    (1..=MAX_REQUEST).contains(&n).then_some(n)
}

/// Pure admission filter for one candidate `SocketAddr`: IPv4 only, policy-admitted, deduplicated and capped at [`MAX_ADDRS`].
pub(crate) fn admit_candidate(current: &[Ipv4Addr], cand: SocketAddr, policy: addr::Policy) -> Option<Ipv4Addr> {
    let IpAddr::V4(ip) = cand.ip() else { return None };
    (current.len() < MAX_ADDRS && policy.admit(IpAddr::V4(ip)).is_ok() && !current.contains(&ip))
        .then_some(ip)
}

/// Check owner quota and courier UID bounds before issuing a UID from `[UID_FIRST, UID_LAST]`.
pub(crate) fn checked_pool_slot(owner_live: usize, cap: usize, candidate_uid: u32) -> Option<u32> {
    (owner_live < cap && (UID_FIRST..=UID_LAST).contains(&candidate_uid)).then_some(candidate_uid)
}

/// The addresses a courier may reach: the resolved ones the policy admits,
/// IPv4 only (jaild's routed jails are IPv4), each once, at most
/// [`MAX_ADDRS`]. One refused address does not refuse the rest; the
/// anchor simply never passes it.
pub fn admit(resolved: impl IntoIterator<Item = SocketAddr>, policy: addr::Policy) -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for a in resolved {
        if let Some(ip) = admit_candidate(&out, a, policy) {
            out.push(ip);
        }
    }
    out
}

/// Courier uids in use, and whose.
#[derive(Default)]
pub struct Pool {
    live: BTreeMap<u32, String>,
}

impl Pool {
    /// The lowest free uid for `owner` (an app's key), at most `cap` of
    /// them, or the refusal.
    pub fn take(&mut self, owner: &str, cap: usize) -> Result<u32, u8> {
        let owner_live = self.live.values().filter(|o| *o == owner).count();
        if owner_live >= cap {
            return Err(reply::TOO_MANY);
        }
        let uid = (UID_FIRST..=UID_LAST)
            .find(|u| !self.live.contains_key(u))
            .and_then(|u| checked_pool_slot(owner_live, cap, u))
            .ok_or(reply::TOO_MANY)?;
        self.live.insert(uid, owner.to_string());
        Ok(uid)
    }

    /// Hold `uid` (a leftover the janitor is reclaiming) out of the pool.
    pub fn reserve(&mut self, uid: u32, owner: &str) {
        self.live.insert(uid, owner.to_string());
    }

    /// Only after the uid's label is retired and its jail is gone.
    pub fn give_back(&mut self, uid: u32) {
        self.live.remove(&uid);
    }

    pub fn len(&self) -> usize {
        self.live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

/// Start the registry over, in place: at launcher start no courier is
/// live. The file is truncated, never replaced, because arcad's jail has
/// it nullfs-mounted and would keep the old one.
pub fn reset_registry(path: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().write(true).create(true).mode(0o644).open(path)?;
    f.set_len(0)
}

/// Send the status byte, with `fd` attached when given.
pub fn send_reply(s: &UnixStream, status: u8, fd: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let mut b = [status];
    let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    // SAFETY: zeroed msghdr is a valid empty message.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some(fd) = fd {
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: msg_control points at `space` bytes, room for one fd.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>(), fd.as_raw_fd());
        }
    }
    // SAFETY: msg is fully initialised above.
    let n = unsafe { libc::sendmsg(s.as_raw_fd(), &msg, 0) };
    if n == 1 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Read the status byte and any descriptor with it.
pub fn recv_reply(s: &UnixStream) -> io::Result<(u8, Option<OwnedFd>)> {
    let mut b = [0u8];
    let mut iov = libc::iovec { iov_base: b.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    // SAFETY: zeroed msghdr is a valid empty message.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // Close-on-exec as it arrives where the kernel can (FreeBSD, Linux);
    // elsewhere (macOS, the development host) it is set just after.
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    let flags = 0;
    // SAFETY: `msg` points to live `iov` and `cbuf` buffers for the duration of the call.
    let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, flags) };
    if n != 1 {
        return Err(if n == 0 { io::ErrorKind::UnexpectedEof.into() } else { io::Error::last_os_error() });
    }
    let mut fd = None;
    // SAFETY: walking the control buffer the kernel filled; `cmsg_len` is checked before reading `CMSG_DATA`.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        let need_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
        if !c.is_null()
            && (*c).cmsg_level == libc::SOL_SOCKET
            && (*c).cmsg_type == libc::SCM_RIGHTS
            && ((*c).cmsg_len as usize) >= need_len
        {
            let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>());
            if raw >= 0 {
                #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                fd = Some(OwnedFd::from_raw_fd(raw));
            }
        }
    }
    Ok((b[0], fd))
}

/// The app's side: a courier to `host:port`, as a stream of courier frames
/// (`arca_courier::schema`), or the launcher's status byte.
pub fn open(socket: &str, host: &str, port: u16, partition: Option<&str>) -> Result<UnixStream, u8> {
    open_scheme(socket, arca_store::Scheme::Https, host, port, partition)
}

/// [`open`] for any courier scheme. For a mail scheme the stream is the
/// relayed protocol itself (mail.md §5.2), not courier frames.
pub fn open_scheme(socket: &str, scheme: arca_store::Scheme, host: &str, port: u16, partition: Option<&str>) -> Result<UnixStream, u8> {
    let mut s = UnixStream::connect(socket).map_err(|_| reply::FAILED)?;
    s.write_all(&encode_request_scheme(scheme, host, port, partition)).map_err(|_| reply::FAILED)?;
    match recv_reply(&s) {
        Ok((reply::OK, Some(fd))) => Ok(UnixStream::from(fd)),
        Ok((reply::OK, None)) => Err(reply::FAILED),
        Ok((code, _)) => Err(code),
        Err(_) => Err(reply::FAILED),
    }
}

#[cfg(test)]
mod w16_tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::*;

    #[test]
    fn request_len_admit_pool_and_codec_guards() {
        assert_eq!(checked_request_len(0u32.to_le_bytes()), None);
        assert_eq!(checked_request_len(1u32.to_le_bytes()), Some(1));
        assert_eq!(
            checked_request_len(((MAX_REQUEST as u32) + 1).to_le_bytes()),
            None
        );

        let frame = encode_request("api.example.com", 443, Some("p1"));
        assert_eq!(
            decode_request(&frame[4..]),
            Some((
                arca_store::Scheme::Https,
                "api.example.com".into(),
                443,
                Some("p1".into())
            ))
        );

        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);
        let pub1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
        let addrs = admit([v6, lo, pub1, pub1], addr::Policy::default());
        assert_eq!(addrs, vec![Ipv4Addr::new(93, 184, 216, 34)]);

        let mut pool = Pool::default();
        let u1 = pool.take("owner-a", 1).unwrap();
        assert_eq!(u1, UID_FIRST);
        assert_eq!(pool.take("owner-a", 1), Err(reply::TOO_MANY));
        pool.give_back(u1);
        assert_eq!(pool.take("owner-a", 1).unwrap(), UID_FIRST);
    }
}

#[cfg(kani)]
mod verification {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::*;

    #[kani::proof]
    fn prove_checked_request_len_bounds_and_nonzero() {
        let len: [u8; 4] = kani::any();
        let val = u32::from_le_bytes(len) as usize;
        match checked_request_len(len) {
            Some(n) => {
                assert!((1..=MAX_REQUEST).contains(&n));
                assert_eq!(n, val);
            }
            None => {
                assert!(val == 0 || val > MAX_REQUEST);
            }
        }
    }

    #[kani::proof]
    fn prove_admit_candidate_blocks_non_public_and_caps_at_max() {
        let octets: [u8; 4] = kani::any();
        let port: u16 = kani::any();
        let ip = Ipv4Addr::from(octets);
        let addr = SocketAddr::new(IpAddr::V4(ip), port);

        if let Some(admitted) = admit_candidate(&[], addr, addr::Policy::default()) {
            assert_eq!(admitted, ip);
            assert!(!admitted.is_loopback() && !admitted.is_link_local() && !admitted.is_unspecified());
        }

        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)), port);
        assert!(admit_candidate(&[], v6, addr::Policy::default()).is_none());

        let full = [Ipv4Addr::new(1, 1, 1, 1); MAX_ADDRS];
        assert!(admit_candidate(&full, addr, addr::Policy::default()).is_none());
    }

    #[kani::proof]
    fn prove_checked_pool_slot_enforces_range_and_owner_cap() {
        let owner_live: usize = kani::any();
        let cap: usize = kani::any();
        let uid: u32 = kani::any();
        match checked_pool_slot(owner_live, cap, uid) {
            Some(u) => {
                assert!(owner_live < cap);
                assert!(u >= UID_FIRST && u <= UID_LAST);
            }
            None => {
                assert!(owner_live >= cap || uid < UID_FIRST || uid > UID_LAST);
            }
        }
    }
}
