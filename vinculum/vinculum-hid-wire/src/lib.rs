//! The Bluetooth HID hand-off (docs/spec/bluetooth.md §10).
//!
//! `vinculumd` listens on `/atrium/sockets/bluetooth-hid/hid.sock`
//! (directory `_vinculum:_tactus` 0750, peer uid `_tactus` checked);
//! tactusd connects once. The **control stream** carries [`ToVinculum`] and
//! [`ToTactus`] messages, each `u32 LE length | postcard`, at most
//! [`MAX_MESSAGE`] bytes. An [`ToTactus::Attach`] carries one fd (SCM_RIGHTS,
//! [`send_with_fd`] / [`recv_with_fd`]): one end of a `SOCK_SEQPACKET`
//! socketpair for that device, like a `hidraw` node.
//!
//! Each **packet on a device fd** is a report: a [`ReportHeader`] (10 bytes)
//! and the report bytes as `hidraw` would give them, without the report id
//! byte. Input packets are in order; when tactusd falls behind, vinculumd
//! drops the oldest and sends a `Dropped { count }` packet so held keys can
//! be released.
//!
//! This crate has no dependency on the rest of Vinculum so tactusd can use
//! it directly.
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;
pub const MAX_MESSAGE: usize = 4096;
/// Descriptor bytes carried in one message (Attach or Descriptor).
pub const DESCRIPTOR_CHUNK: usize = 3072;
/// HID report descriptors are at most this long (§10).
pub const MAX_DESCRIPTOR: usize = 64 * 1024;
/// Largest packet on a device fd: header plus report.
pub const MAX_PACKET: usize = HEADER_LEN + 4096;
pub const HEADER_LEN: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToVinculum {
    Hello { version: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    Classic,
    Le,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToTactus {
    /// A device is ready; its fd travels with this message. `descriptor`
    /// holds the first [`DESCRIPTOR_CHUNK`] bytes of `descriptor_len`; the
    /// rest follow as `Descriptor` messages before any other message for
    /// this device. `keyboard_allowed`: the bond may carry keyboard reports
    /// (§7); when false, Tactus takes only pointer and consumer usages.
    Attach {
        device: u64,
        record: Record,
        transport: Transport,
        keyboard_allowed: bool,
        descriptor_len: u32,
        descriptor: Vec<u8>,
    },
    Descriptor { device: u64, offset: u32, bytes: Vec<u8> },
    /// The link is gone or the device was removed; its fd also reaches EOF.
    Detach { device: u64 },
    Battery { device: u64, percent: u8 },
}

impl ToTactus {
    /// An Attach and its follow-up Descriptor chunks for a descriptor of any
    /// length up to [`MAX_DESCRIPTOR`].
    pub fn attach(device: u64, record: Record, transport: Transport, keyboard_allowed: bool, descriptor: &[u8]) -> Vec<ToTactus> {
        assert!(descriptor.len() <= MAX_DESCRIPTOR);
        let mut chunks = descriptor.chunks(DESCRIPTOR_CHUNK);
        let first = chunks.next().unwrap_or(&[]).to_vec();
        let mut v = vec![ToTactus::Attach {
            device,
            record,
            transport,
            keyboard_allowed,
            descriptor_len: descriptor.len() as u32,
            descriptor: first,
        }];
        let mut off = DESCRIPTOR_CHUNK;
        for c in chunks {
            v.push(ToTactus::Descriptor { device, offset: off as u32, bytes: c.to_vec() });
            off += c.len();
        }
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Input = 1,
    Output = 2,
    FeatureGet = 3,
    FeatureSet = 4,
    FeatureReply = 5,
    /// Payload: u32 LE count of Input packets dropped.
    Dropped = 6,
}

impl Kind {
    pub fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::Input,
            2 => Kind::Output,
            3 => Kind::FeatureGet,
            4 => Kind::FeatureSet,
            5 => Kind::FeatureReply,
            6 => Kind::Dropped,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportHeader {
    pub kind: Kind,
    /// 0 when the descriptor has no report ids.
    pub report_id: u8,
    /// CLOCK_MONOTONIC when vinculumd received the ACL packet (Input only).
    pub ts_ns: u64,
}

/// One device-fd packet.
pub fn packet(h: ReportHeader, report: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_LEN + report.len());
    v.push(h.kind as u8);
    v.push(h.report_id);
    v.extend_from_slice(&h.ts_ns.to_le_bytes());
    v.extend_from_slice(report);
    v
}

/// Splits a device-fd packet; None if malformed.
pub fn parse_packet(p: &[u8]) -> Option<(ReportHeader, &[u8])> {
    if p.len() < HEADER_LEN || p.len() > MAX_PACKET {
        return None;
    }
    let kind = Kind::from_u8(p[0])?;
    let ts_ns = u64::from_le_bytes(p[2..10].try_into().ok()?);
    Some((ReportHeader { kind, report_id: p[1], ts_ns }, &p[HEADER_LEN..]))
}

/// One control-stream message, framed.
pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    let body = postcard::to_stdvec(m).expect("serialize");
    assert!(body.len() <= MAX_MESSAGE, "message over MAX_MESSAGE");
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    TooLong,
    Malformed,
}

/// Accumulates the control stream and yields whole messages.
#[derive(Debug, Default)]
pub struct Reader {
    buf: Vec<u8>,
}

impl Reader {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>, WireError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes(self.buf[..4].try_into().expect("4")) as usize;
        if n > MAX_MESSAGE {
            return Err(WireError::TooLong);
        }
        if self.buf.len() < 4 + n {
            return Ok(None);
        }
        let m = postcard::from_bytes(&self.buf[4..4 + n]).map_err(|_| WireError::Malformed)?;
        self.buf.drain(..4 + n);
        Ok(Some(m))
    }
}

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// Sends `bytes` on a stream socket with `fd` attached (SCM_RIGHTS), all in
/// one sendmsg so the fd arrives with the first byte of the message.
pub fn send_with_fd(sock: &UnixStream, bytes: &[u8], fd: RawFd) -> std::io::Result<()> {
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let hdr_sz = std::mem::size_of::<libc::cmsghdr>();
    let n_hdrs = space.div_ceil(hdr_sz);
    let mut cbuf: Vec<libc::cmsghdr> = Vec::with_capacity(n_hdrs);
    // SAFETY: `libc::cmsghdr` is a plain C struct; zero-initialization of `n_hdrs` slots is valid and meets `cmsghdr` alignment.
    unsafe {
        std::ptr::write_bytes(cbuf.as_mut_ptr(), 0, n_hdrs);
        cbuf.set_len(n_hdrs);
    }
    // SAFETY: an all-zero msghdr is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: msg_control points at `n_hdrs * hdr_sz >= space` aligned bytes, enough for one cmsg
    // holding one fd, so CMSG_FIRSTHDR is non-null and its data area holds
    // a RawFd.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd);
    }
    // SAFETY: msg and everything it points to are valid for the call.
    let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n as usize != bytes.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "short sendmsg with fd"));
    }
    Ok(())
}

/// Reads up to `buf.len()` bytes, collecting any fds that arrive (at most
/// 4 per call; returns an error if control data is truncated via `MSG_CTRUNC`).
pub fn recv_with_fd(sock: &UnixStream, buf: &mut [u8]) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: pure size computation.
    let space = unsafe { libc::CMSG_SPACE((4 * std::mem::size_of::<RawFd>()) as u32) } as usize;
    let hdr_sz = std::mem::size_of::<libc::cmsghdr>();
    let n_hdrs = space.div_ceil(hdr_sz);
    let mut cbuf: Vec<libc::cmsghdr> = Vec::with_capacity(n_hdrs);
    // SAFETY: `libc::cmsghdr` is a plain C struct; zero-initialization of `n_hdrs` slots is valid and meets `cmsghdr` alignment.
    unsafe {
        std::ptr::write_bytes(cbuf.as_mut_ptr(), 0, n_hdrs);
        cbuf.set_len(n_hdrs);
    }
    // SAFETY: an all-zero msghdr is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // macOS (a development host) has no MSG_CMSG_CLOEXEC: the received fds
    // are marked close-on-exec just below instead.
    #[cfg(not(target_vendor = "apple"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    let flags = 0;
    // SAFETY: msg points at valid buffers for the call.
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, flags) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    // SAFETY: walking the control buffer the kernel filled, with the
    // CMSG_* macros bounded by msg_controllen.
    unsafe {
        let ctrl_end = (msg.msg_control as usize).saturating_add(msg.msg_controllen as usize);
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let base_len = libc::CMSG_LEN(0) as usize;
                let avail = ctrl_end.saturating_sub(c as usize);
                let cmsg_len = ((*c).cmsg_len as usize).min(avail);
                if cmsg_len >= base_len {
                    let data = libc::CMSG_DATA(c).cast::<RawFd>();
                    let count = (cmsg_len - base_len) / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let fd = std::ptr::read_unaligned(data.add(i));
                        if fd >= 0 {
                            #[cfg(target_vendor = "apple")]
                            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                            fds.push(OwnedFd::from_raw_fd(fd));
                        }
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "truncated control message"));
    }
    Ok((n as usize, fds))
}

/// A SOCK_SEQPACKET socketpair (close-on-exec): one end per device.
pub fn seqpacket_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // macOS (a development host) has no SOCK_CLOEXEC: set it after.
    #[cfg(not(target_vendor = "apple"))]
    let ty = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    let ty = libc::SOCK_SEQPACKET;
    // SAFETY: fds is a valid out-array of two ints.
    if unsafe { libc::socketpair(libc::AF_UNIX, ty, 0, fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_vendor = "apple")]
    for fd in fds {
        // SAFETY: fd is one of the two fresh descriptors socketpair returned.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: socketpair returned two fresh fds we now own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn attach_chunks_and_packets() {
        let desc: Vec<u8> = (0..7000u32).map(|i| i as u8).collect();
        let rec = Record { name: "kbd".into(), vendor: 1, product: 2, version: 3 };
        let msgs = ToTactus::attach(9, rec, Transport::Classic, true, &desc);
        assert_eq!(msgs.len(), 3);
        let mut got = Vec::new();
        let mut r = Reader::default();
        for m in &msgs {
            r.push(&encode(m));
        }
        while let Some(m) = r.next::<ToTactus>().unwrap() {
            match m {
                ToTactus::Attach { descriptor, descriptor_len, .. } => {
                    assert_eq!(descriptor_len, 7000);
                    got.extend(descriptor);
                }
                ToTactus::Descriptor { offset, bytes, .. } => {
                    assert_eq!(offset as usize, got.len());
                    got.extend(bytes);
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(got, desc);
        let p = packet(ReportHeader { kind: Kind::Input, report_id: 1, ts_ns: 42 }, &[0, 0, 4, 0, 0, 0, 0, 0]);
        let (h, rep) = parse_packet(&p).unwrap();
        assert_eq!((h.kind, h.report_id, h.ts_ns, rep.len()), (Kind::Input, 1, 42, 8));
        assert!(parse_packet(&[9; 10]).is_none());
        assert!(parse_packet(&[1; 5]).is_none());
    }

    #[test]
    fn fd_passing() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mine, theirs) = seqpacket_pair().unwrap();
        send_with_fd(&a, &encode(&ToTactus::Detach { device: 1 }), theirs.as_raw_fd()).unwrap();
        drop(theirs);
        let mut buf = [0u8; 64];
        let (n, fds) = recv_with_fd(&b, &mut buf).unwrap();
        assert_eq!(fds.len(), 1);
        let mut r = Reader::default();
        r.push(&buf[..n]);
        assert_eq!(r.next::<ToTactus>().unwrap(), Some(ToTactus::Detach { device: 1 }));
        // The passed end works: a packet written on ours arrives there whole.
        let mut ours = std::fs::File::from(mine);
        ours.write_all(&packet(ReportHeader { kind: Kind::Input, report_id: 0, ts_ns: 1 }, &[7])).unwrap();
        let mut got = [0u8; 64];
        // SAFETY: `fds[0]` is a valid open socket fd and `got` has 64 writable bytes.
        let k = unsafe { libc::read(fds[0].as_raw_fd(), got.as_mut_ptr().cast(), got.len()) };
        assert_eq!(k, 11);
    }

    #[test]
    fn recv_with_fd_rejects_ctrunc() {
        let (a, b) = UnixStream::pair().unwrap();
        let (p1, p2) = UnixStream::pair().unwrap();
        let (p3, p4) = UnixStream::pair().unwrap();
        let (p5, _) = UnixStream::pair().unwrap();
        let fds = [
            p1.as_raw_fd(),
            p2.as_raw_fd(),
            p3.as_raw_fd(),
            p4.as_raw_fd(),
            p5.as_raw_fd(),
        ];
        let payload = [0xAAu8; 1];
        let mut iov = libc::iovec { iov_base: payload.as_ptr() as *mut libc::c_void, iov_len: 1 };
        // SAFETY: pure size computation for 5 RawFds.
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(&fds) as u32) } as usize;
        let hdr_sz = std::mem::size_of::<libc::cmsghdr>();
        let n_hdrs = space.div_ceil(hdr_sz);
        let mut cbuf: Vec<libc::cmsghdr> = Vec::with_capacity(n_hdrs);
        // SAFETY: zero-initialized aligned cmsghdr buffer.
        unsafe {
            std::ptr::write_bytes(cbuf.as_mut_ptr(), 0, n_hdrs);
            cbuf.set_len(n_hdrs);
        }
        // SAFETY: valid msghdr sending 5 fds so a 4-fd receiver hits MSG_CTRUNC.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fds) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), std::mem::size_of_val(&fds));
            assert_eq!(libc::sendmsg(a.as_raw_fd(), &msg, 0), 1);
        }
        let mut buf = [0u8; 16];
        let err = recv_with_fd(&b, &mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_kind_from_u8_exhaustive() {
        let b: u8 = kani::any();
        match Kind::from_u8(b) {
            Some(k) => assert_eq!(k as u8, b),
            None => { assert!(b == 0 || b > 6); }
        }
    }

    #[kani::proof]
    fn prove_parse_packet_bounds_and_roundtrip() {
        let len: usize = kani::any();
        kani::assume(len <= 24);
        let buf: [u8; 24] = kani::any();
        if let Some((hdr, rep)) = parse_packet(&buf[..len]) {
            assert!(len >= HEADER_LEN);
            assert_eq!(rep.len(), len - HEADER_LEN);
            assert!(Kind::from_u8(hdr.kind as u8).is_some());
        } else {
            assert!(len < HEADER_LEN || Kind::from_u8(buf[0]).is_none());
        }
    }
}
