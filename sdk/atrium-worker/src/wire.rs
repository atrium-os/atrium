//! The bytes between a core and its worker (see the crate header).

use std::fs::File;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// Set for a capsicum child: enter capability mode before reading.
pub const CAPSICUM_ENV: &str = "ATRIUM_WORKER_CAPSICUM";

/// Compute `fd_count * fd_size` as `u32` without overflowing `usize` or `u32`.
pub(crate) fn clamp_fd_count_bytes(fd_count: usize, fd_size: usize) -> Option<u32> {
    fd_count.checked_mul(fd_size).and_then(|n| u32::try_from(n).ok())
}

/// Validate `cmsghdr` boundaries within `[buf_start, buf_end]` and return the bounded
/// number of `RawFd` values readable from `data_ptr`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn checked_cmsg_fd_count(
    c_addr: usize,
    buf_start: usize,
    buf_end: usize,
    min_hdr: usize,
    hdr_min: usize,
    cmsg_len: usize,
    data_ptr: usize,
    fd_size: usize,
) -> Result<usize, &'static str> {
    if fd_size == 0 || buf_start > buf_end {
        return Err("invalid control buffer range");
    }
    if c_addr < buf_start || c_addr > buf_end || buf_end - c_addr < min_hdr {
        return Err("control header out of bounds");
    }
    if cmsg_len < hdr_min || cmsg_len > buf_end - c_addr {
        return Err("invalid cmsg_len");
    }
    let cmsg_end = c_addr.checked_add(cmsg_len).ok_or("cmsg end overflow")?;
    if data_ptr < c_addr || data_ptr > cmsg_end {
        return Err("cmsg data out of bounds");
    }
    let avail = cmsg_end - data_ptr;
    let payload_len = cmsg_len - hdr_min;
    Ok(payload_len.min(avail) / fd_size)
}

/// Decode a 5-byte worker wire header `[flag_or_status, len_le; 4]` bounded by `max`.
pub(crate) fn decode_wire_header(head: [u8; 5], max: usize) -> Result<(u8, usize), &'static str> {
    let raw_len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
    let len = usize::try_from(raw_len).map_err(|_| "frame length overflow")?;
    if len > max {
        return Err("frame exceeds maximum size");
    }
    Ok((head[0], len))
}

/// Decode a worker answer header into `(is_err, body_len)`.
pub(crate) fn decode_answer_header(head: [u8; 5], max: usize) -> Result<(bool, usize), &'static str> {
    let (status, len) = decode_wire_header(head, max)?;
    match status {
        0 => Ok((false, len)),
        1 => Ok((true, len)),
        _ => Err("invalid answer status"),
    }
}

/// Decode a core->worker call header, verifying the descriptor flag matches `has_fd`.
pub(crate) fn decode_call_header(
    head: [u8; 5],
    has_fd: bool,
    max: usize,
) -> Result<usize, &'static str> {
    let (fd_flag, len) = decode_wire_header(head, max)?;
    if fd_flag > 1 || (fd_flag == 1) != has_fd {
        return Err("call's descriptor flag does not match");
    }
    Ok(len)
}

/// `data` (at least a byte) with `fds` in one sendmsg.
pub fn send_with_fds(s: &UnixStream, fds: &[RawFd], data: &[u8]) -> io::Result<()> {
    let fds_bytes = clamp_fd_count_bytes(fds.len(), mem::size_of::<RawFd>())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "too many descriptors"))?;
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut _, iov_len: data.len() };
    // SAFETY: `CMSG_SPACE` is a pure size calculation on a `u32` byte count.
    let space = unsafe { libc::CMSG_SPACE(fds_bytes) } as usize;
    let mut buf = vec![0u64; space.div_ceil(mem::size_of::<u64>()).max(1)];
    // SAFETY: `libc::msghdr` is a plain C struct valid when zero-initialized.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = buf.as_mut_ptr() as *mut _;
    msg.msg_controllen = space as _;
    // SAFETY: `msg_iov` points to `iov` (`data`) and `msg_control` points to `u64`-aligned `buf` of `space` bytes; all outlive `sendmsg`.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        if c.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(fds_bytes) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c) as *mut RawFd, fds.len());
        let n = libc::sendmsg(s.as_raw_fd(), &msg, flags());
        if n < 0 { return Err(io::Error::last_os_error()) }
        if n as usize != data.len() { return Err(io::Error::other("short sendmsg")) }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn flags() -> libc::c_int { libc::MSG_NOSIGNAL }
#[cfg(not(target_os = "linux"))]
fn flags() -> libc::c_int { 0 }

/// Parse `SCM_RIGHTS` file descriptors from a `recvmsg` control buffer.
///
/// # Safety
/// `msg.msg_control` must either be null or point into `cbuf` with
/// `msg.msg_controllen as usize <= mem::size_of_val(cbuf)`.
unsafe fn parse_rights_from_msg(msg: &libc::msghdr, cbuf: &[u64]) -> io::Result<Option<File>> {
    let mut file: Option<File> = None;
    let buf_start = cbuf.as_ptr() as usize;
    let buf_end = buf_start.saturating_add(mem::size_of_val(cbuf));
    // SAFETY: `CMSG_LEN(0)` is a pure header-size calculation.
    let hdr_min = unsafe { libc::CMSG_LEN(0) } as usize;

    // SAFETY: caller guarantees `msg.msg_control` is null or valid within `cbuf`.
    let mut c = unsafe { libc::CMSG_FIRSTHDR(msg) };
    while !c.is_null() {
        let c_addr = c as usize;
        if c_addr < buf_start || c_addr > buf_end || buf_end - c_addr < mem::size_of::<libc::cmsghdr>() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control header out of bounds"));
        }
        // SAFETY: `c` is within `cbuf` and `cbuf` is `u64`-aligned (>= `cmsghdr` alignment).
        let hdr = unsafe { &*c };
        let cmsg_len = hdr.cmsg_len as usize;
        if hdr.cmsg_level == libc::SOL_SOCKET && hdr.cmsg_type == libc::SCM_RIGHTS {
            // SAFETY: `c` is a valid control header within `cbuf`.
            let data_ptr = unsafe { libc::CMSG_DATA(c) } as usize;
            let count = checked_cmsg_fd_count(
                c_addr,
                buf_start,
                buf_end,
                mem::size_of::<libc::cmsghdr>(),
                hdr_min,
                cmsg_len,
                data_ptr,
                mem::size_of::<RawFd>(),
            )
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
            let p = data_ptr as *const RawFd;
            for i in 0..count {
                // SAFETY: `i < count` keeps `p.add(i)` inside `[data_ptr, c_addr + cmsg_len] <= buf_end`.
                let raw_fd = unsafe { std::ptr::read_unaligned(p.add(i)) };
                // SAFETY: `raw_fd` was received from the kernel via `SCM_RIGHTS`; wrap it so any extras close on drop.
                let f = unsafe { File::from_raw_fd(raw_fd) };
                if file.is_none() {
                    file = Some(f);
                }
            }
        } else {
            let _ = checked_cmsg_fd_count(
                c_addr,
                buf_start,
                buf_end,
                mem::size_of::<libc::cmsghdr>(),
                hdr_min,
                cmsg_len,
                c_addr.saturating_add(hdr_min).min(buf_end),
                mem::size_of::<RawFd>(),
            )
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
        }
        // SAFETY: `msg` and `c` are valid within `cbuf`.
        c = unsafe { libc::CMSG_NXTHDR(msg, c) };
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "control message truncated (MSG_CTRUNC)"));
    }
    Ok(file)
}

/// Read exactly `buf.len()` bytes; any descriptors that ride with them are
/// returned (at most one is kept: more is the peer's error).
fn recv_exact(s: &UnixStream, buf: &mut [u8]) -> io::Result<Option<File>> {
    let mut got = 0;
    let mut file = None;
    while got < buf.len() {
        let mut iov = libc::iovec { iov_base: buf[got..].as_mut_ptr() as *mut _, iov_len: buf.len() - got };
        // SAFETY: `CMSG_SPACE` is a pure size calculation.
        let space = unsafe { libc::CMSG_SPACE((4 * mem::size_of::<RawFd>()) as u32) } as usize;
        let mut cbuf = vec![0u64; space.div_ceil(mem::size_of::<u64>()).max(1)];
        // SAFETY: `libc::msghdr` is valid when zero-initialized.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = space as _;
        // SAFETY: `s` is a connected socket and `msg` points into `iov` (`buf`) and `cbuf` (`space` bytes).
        let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, cmsg_cloexec()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { continue }
            return Err(e);
        }
        // SAFETY: `msg.msg_control` points into `cbuf` with `msg_controllen <= mem::size_of_val(&cbuf)`.
        if let Some(f) = unsafe { parse_rights_from_msg(&msg, &cbuf) }? {
            if file.is_none() {
                file = Some(f);
            }
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
        }
        got += n as usize;
    }
    Ok(file)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn cmsg_cloexec() -> libc::c_int { libc::MSG_CMSG_CLOEXEC }
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn cmsg_cloexec() -> libc::c_int { 0 }

/// A call: flag, length, frame; `fd` rides with the header.
pub fn send_call(s: &UnixStream, frame: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let len = u32::try_from(frame.len()).map_err(|_| io::Error::other("call too large"))?;
    let mut head = [0u8; 5];
    head[0] = fd.is_some() as u8;
    head[1..].copy_from_slice(&len.to_le_bytes());
    match fd {
        Some(fd) => send_with_fds(s, &[fd], &head)?,
        None => write_all(s, &head)?,
    }
    write_all(s, frame)
}

fn write_all(s: &UnixStream, mut b: &[u8]) -> io::Result<()> {
    while !b.is_empty() {
        // SAFETY: `s` is a live Unix socket fd and `b` is a readable slice of `b.len()` bytes.
        let n = unsafe { libc::send(s.as_raw_fd(), b.as_ptr() as *const _, b.len(), flags()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { continue }
            return Err(e);
        }
        b = &b[n as usize..];
    }
    Ok(())
}

/// An answer: `Ok(frame)` or the worker's `Err(text)`.
pub fn read_answer(s: &mut UnixStream, max: usize) -> io::Result<Result<Vec<u8>, String>> {
    let mut head = [0u8; 5];
    s.read_exact(&mut head)?;
    let (is_err, len) = decode_answer_header(head, max)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
    let mut body = vec![0u8; len];
    s.read_exact(&mut body)?;
    if !is_err {
        Ok(Ok(body))
    } else {
        Ok(Err(String::from_utf8_lossy(&body).into_owned()))
    }
}

/// The largest call a worker takes: `ATRIUM_WORKER_MAX`, or 64 MiB.
pub fn max_call() -> usize {
    std::env::var("ATRIUM_WORKER_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(crate::DEFAULT_MAX)
}

/// The worker's loop on `s`: each call to `f`, its answer back, until the
/// core closes. A call over `ATRIUM_WORKER_MAX` (or 64 MiB) is refused.
pub fn serve_on<F>(s: &mut UnixStream, mut f: F) -> io::Result<()>
where F: FnMut(&[u8], Option<File>) -> Result<Vec<u8>, String> {
    let max = max_call();
    loop {
        let mut head = [0u8; 5];
        let fd = match recv_exact(s, &mut head) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        let len = decode_call_header(head, fd.is_some(), max).map_err(io::Error::other)?;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body)?;
        let (status, out) = match f(&body, fd) {
            Ok(frame) => (0u8, frame),
            Err(why) => (1u8, why.into_bytes()),
        };
        let out_len = u32::try_from(out.len()).map_err(|_| io::Error::other("answer too large"))?;
        let mut head = [status, 0, 0, 0, 0];
        head[1..].copy_from_slice(&out_len.to_le_bytes());
        s.write_all(&head)?;
        s.write_all(&out)?;
    }
}

#[cfg(target_os = "freebsd")]
pub fn cap_enter() -> io::Result<()> {
    extern "C" { fn cap_enter() -> libc::c_int; }
    // SAFETY: `cap_enter(2)` takes no arguments and enters Capsicum capability mode.
    if unsafe { cap_enter() } != 0 { return Err(io::Error::last_os_error()) }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
pub fn cap_enter() -> io::Result<()> {
    Err(io::Error::other("capability mode is FreeBSD's (Capsicum)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rights_rejects_short_cmsg_len_and_overflow_without_underflow() {
        // SAFETY: `CMSG_SPACE` is a pure size computation.
        let space = unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as u32) } as usize;
        let mut cbuf = vec![0u64; space.div_ceil(mem::size_of::<u64>()).max(1)];
        // SAFETY: zeroed `msghdr` is valid.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = space as _;

        // 1. cmsg_len smaller than CMSG_LEN(0) must error cleanly instead of underflowing.
        // SAFETY: `msg_control` points to `u64`-aligned `cbuf` of `space` bytes.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            assert!(!c.is_null());
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = 1;
        }
        // SAFETY: `msg` points into `cbuf` with `msg_controllen <= size_of_val(&cbuf)`.
        let err = unsafe { parse_rights_from_msg(&msg, &cbuf) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 2. cmsg_len exceeding buffer must error cleanly instead of reading OOB.
        // SAFETY: `msg_control` points into `cbuf`.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_len = (space + 64) as _;
        }
        // SAFETY: `msg` points into `cbuf` with `msg_controllen <= size_of_val(&cbuf)`.
        let err = unsafe { parse_rights_from_msg(&msg, &cbuf) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 3. MSG_CTRUNC must be rejected.
        msg.msg_controllen = 0;
        msg.msg_control = std::ptr::null_mut();
        msg.msg_flags = libc::MSG_CTRUNC;
        // SAFETY: null `msg_control` with `controllen == 0`.
        let err = unsafe { parse_rights_from_msg(&msg, &cbuf) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn recv_exact_rejects_msg_ctrunc_when_peer_sends_too_many_fds() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let (f, _keep) = UnixStream::pair().unwrap();
        let fds = [f.as_raw_fd(); 8];
        send_with_fds(&tx, &fds, b"hello").unwrap();
        let mut buf = [0u8; 5];
        let err = recv_exact(&rx, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
