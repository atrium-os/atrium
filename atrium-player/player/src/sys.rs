//! The supervisor's and worker's OS plumbing: framed sends with descriptors,
//! anonymous shared memory, and mappings. The only `unsafe` in this crate.
#![allow(unsafe_code)]

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::wire::{FDS_MAX, FRAME_MAX};

#[repr(C)]
struct CmsgBuf {
    _align: [libc::cmsghdr; 0],
    buf: [u8; 256],
}

/// Extract `SCM_RIGHTS` file descriptors from one `cmsghdr` bounded by `cmsg_end`.
///
/// # Safety
/// `c` must point to a valid `libc::cmsghdr` inside the control buffer ending at `cmsg_end`.
unsafe fn extract_cmsg_rights(
    c: *const libc::cmsghdr,
    cmsg_end: usize,
    fds: &mut Vec<OwnedFd>,
) -> io::Result<()> {
    // SAFETY: caller guarantees `c` points to an initialized `cmsghdr`.
    let hdr = unsafe { std::ptr::read_unaligned(c) };
    if hdr.cmsg_level != libc::SOL_SOCKET || hdr.cmsg_type != libc::SCM_RIGHTS {
        return Ok(());
    }
    // SAFETY: `CMSG_DATA` returns the payload start for `c` within the same control buffer.
    let data = unsafe { libc::CMSG_DATA(c) } as *const RawFd;
    let data_off = (data as usize)
        .checked_sub(c as usize)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cmsg data pointer before header"))?;
    let cmsg_len = usize::try_from(hdr.cmsg_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative cmsg_len"))?;
    let max_len = cmsg_end.saturating_sub(c as usize);
    if cmsg_len < data_off || cmsg_len > max_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed cmsg_len"));
    }
    let payload_bytes = cmsg_len - data_off;
    let count = payload_bytes / std::mem::size_of::<RawFd>();
    for i in 0..count {
        // SAFETY: `i < count` ensures `data.add(i)` lies within `payload_bytes` inside `cmsg_end`.
        let rfd = unsafe { std::ptr::read_unaligned(data.add(i)) };
        if rfd < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "negative fd in SCM_RIGHTS"));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `rfd` is a newly received descriptor >= 0.
            let cur = unsafe { libc::fcntl(rfd, libc::F_GETFD) };
            if cur >= 0 {
                // SAFETY: sets FD_CLOEXEC on `rfd`.
                let _ = unsafe { libc::fcntl(rfd, libc::F_SETFD, cur | libc::FD_CLOEXEC) };
            }
        }
        // SAFETY: `rfd` was received via `SCM_RIGHTS`, checked `>= 0`, and is owned once here.
        fds.push(unsafe { OwnedFd::from_raw_fd(rfd) });
    }
    Ok(())
}

/// Send one frame with `fds` attached to its header.
pub fn send_frame(sock: &UnixStream, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    assert!(fds.len() <= FDS_MAX && payload.len() <= FRAME_MAX);
    let mut hdr = [0u8; 8];
    hdr[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    hdr[4..].copy_from_slice(&(fds.len() as u32).to_le_bytes());
    let mut iov = libc::iovec { iov_base: hdr.as_mut_ptr() as *mut _, iov_len: hdr.len() };
    let mut cmsgbuf = CmsgBuf { _align: [], buf: [0u8; 256] };
    // SAFETY: msghdr is plain data; every pointer in it points at a live
    // local above, and the control buffer is cmsghdr-aligned and sized for FDS_MAX fds.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let len = std::mem::size_of_val(fds) as u32;
            let space = libc::CMSG_SPACE(len) as usize;
            if space > std::mem::size_of::<CmsgBuf>() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many fds for cmsg buffer"));
            }
            msg.msg_control = cmsgbuf.buf.as_mut_ptr() as *mut _;
            msg.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "CMSG_FIRSTHDR returned null"));
            }
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(len) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), std::mem::size_of_val(fds));
        }
        let n = libc::sendmsg(sock.as_raw_fd(), &msg, 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < hdr.len() {
            (&*sock).write_all(&hdr[n as usize..])?;
        }
    }
    (&*sock).write_all(payload)
}

/// Receive one frame: (payload, descriptors). `Ok(None)` at end of stream.
pub fn recv_frame(sock: &UnixStream) -> io::Result<Option<(Vec<u8>, Vec<OwnedFd>)>> {
    let mut hdr = [0u8; 8];
    let mut fds = Vec::new();
    let mut iov = libc::iovec { iov_base: hdr.as_mut_ptr() as *mut _, iov_len: hdr.len() };
    let mut cmsgbuf = CmsgBuf { _align: [], buf: [0u8; 256] };
    // SAFETY: `msg` and `cmsgbuf` are valid, cmsghdr-aligned locals; each received fd is
    // validated before wrapping in `OwnedFd` once.
    let n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsgbuf.buf.as_mut_ptr() as *mut _;
        msg.msg_controllen = std::mem::size_of::<CmsgBuf>() as _;
        #[cfg(not(target_os = "macos"))]
        let flags = libc::MSG_CMSG_CLOEXEC;
        #[cfg(target_os = "macos")]
        let flags = 0;
        let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, flags);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let cmsg_end = if msg.msg_control.is_null() {
            0
        } else {
            (msg.msg_control as usize).saturating_add(msg.msg_controllen as usize)
        };
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            extract_cmsg_rights(c, cmsg_end, &mut fds)?;
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control message truncated (MSG_CTRUNC)",
            ));
        }
        n as usize
    };
    if n == 0 {
        return Ok(None);
    }
    if n < hdr.len() {
        (&*sock).read_exact(&mut hdr[n..])?;
    }
    let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let nfds = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if len > FRAME_MAX || nfds != fds.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad frame header"));
    }
    let mut payload = vec![0u8; len];
    (&*sock).read_exact(&mut payload)?;
    Ok(Some((payload, fds)))
}

/// An anonymous shared-memory object of `len` bytes.
pub fn shm_anon(len: usize) -> io::Result<OwnedFd> {
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut tries = 0;
        let (file, path) = loop {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("atrium-player-shm-{}-{ns}-{seq}", std::process::id()));
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&p)
            {
                Ok(f) => break (f, p),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let _ = std::fs::remove_file(&path);
        file.set_len(len as u64)?;
        Ok(OwnedFd::from(file))
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    // SAFETY: plain syscalls; the descriptor is owned on success.
    unsafe {
        let fd = libc::memfd_create(c"atrium-player".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) != 0 {
            return Err(io::Error::last_os_error());
        }
        // Its size is fixed for good: whoever else holds it (a worker that
        // may be hostile) can't shrink it under our mapping (SIGBUS) or
        // grow it, and the seals themselves can't be lifted.
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        if libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fd)
    }
}

/// A shared read-write mapping of a whole shm object, unmapped on drop.
pub struct Map {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is plain memory; concurrent access through it goes
// through atomics (the ring) or ownership hand-off over the socket (buffers).
unsafe impl Send for Map {}

impl Map {
    /// Map `fd`, checking it is exactly `len` bytes.
    pub fn new(fd: &OwnedFd, len: usize) -> io::Result<Map> {
        // SAFETY: fstat into a zeroed struct; mmap of a size we just checked.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
                return Err(io::Error::last_os_error());
            }
            if u64::try_from(st.st_size) != Ok(len as u64) || len == 0 || len > isize::MAX as usize {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "shared memory of the wrong size"));
            }
            let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Map { ptr: p as *mut u8, len })
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes. The other process may write them at any time, so a
    /// reader treats what it sees as hostile (fixed-size pixels, or ring
    /// fields it range-checks).
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: valid mapping of len bytes for our lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, exclusive through &mut self in this process.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// An atomic u64 at byte offset `off` (8-aligned, in bounds).
    pub fn atomic_u64(&self, off: usize) -> &std::sync::atomic::AtomicU64 {
        assert!(off % 8 == 0 && off.checked_add(8).is_some_and(|end| end <= self.len));
        // SAFETY: aligned (mmap is page-aligned, off is 8-aligned), in
        // bounds, and only ever accessed atomically by both processes.
        unsafe { &*(self.ptr.add(off) as *const std::sync::atomic::AtomicU64) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: unmapping our own mapping once.
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
    }
}

/// Let the child `cmd` starts inherit `fd`, and only that child: the flag
/// is cleared after the fork, so workers started at the same time from
/// other threads don't get each other's sockets.
pub fn pass_fd(cmd: &mut std::process::Command, fd: RawFd) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the child between fork and exec and calls
    // only fcntl, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            let f = libc::fcntl(fd, libc::F_GETFD);
            if f < 0 || libc::fcntl(fd, libc::F_SETFD, f & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Take a descriptor number given on the command line.
///
/// # Safety
/// The caller must own `fd` (it was inherited for this purpose).
pub unsafe fn adopt(fd: RawFd) -> OwnedFd {
    // SAFETY: caller guarantees `fd` is an open descriptor owned exclusively for this purpose.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Cap the process's address space (worker setup, before the sandbox).
pub fn limit_resources(bytes: u64) -> io::Result<()> {
    // macOS maps a multi-gigabyte dyld shared cache into every process, so
    // `RLIMIT_AS` below current virtual size fails with EINVAL on dev hosts.
    #[cfg(not(target_os = "macos"))]
    {
        let r = libc::rlimit { rlim_cur: bytes as _, rlim_max: bytes as _ };
        // SAFETY: plain syscall.
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &r) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "macos")]
    let _ = bytes;
    // Capsicum allows fork(): a child stays in capability mode, but could
    // still spin up processes. No new processes at all, then. FreeBSD
    // counts processes, not threads, against this, so the decoders' threads
    // are unaffected (Linux counts threads, so it is FreeBSD only). Root is
    // exempt, which is why the jail also runs us unprivileged.
    #[cfg(target_os = "freebsd")]
    {
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: plain syscall.
        if unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &none) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Enter Capsicum capability mode (FreeBSD). Elsewhere a no-op that says so.
pub fn enter_sandbox() -> io::Result<bool> {
    #[cfg(target_os = "freebsd")]
    {
        extern "C" {
            fn cap_enter() -> libc::c_int;
        }
        // SAFETY: plain syscall; irreversible for this process.
        if unsafe { cap_enter() } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }
    #[cfg(not(target_os = "freebsd"))]
    Ok(false)
}

/// Try to leave the sandbox three ways; a bit set per refusal (see
/// `Record::Probe`).
pub fn probe_sandbox() -> u32 {
    let mut refused = 0;
    // SAFETY: plain syscalls; a child, if one is made, exits at once.
    unsafe {
        let fd = libc::open(c"/etc/passwd".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            refused |= 1;
        } else {
            libc::close(fd);
        }
        #[cfg(not(target_os = "macos"))]
        let s = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        #[cfg(target_os = "macos")]
        let s = {
            let s = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            if s >= 0 {
                let _ = libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            s
        };
        if s < 0 {
            refused |= 2;
        } else {
            let mut sa: libc::sockaddr_in = std::mem::zeroed();
            sa.sin_family = libc::AF_INET as _;
            sa.sin_port = 80u16.to_be();
            sa.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
            if libc::connect(s, &sa as *const _ as *const libc::sockaddr, std::mem::size_of_val(&sa) as _) != 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::ECONNREFUSED)
            {
                refused |= 2;
            }
            libc::close(s);
        }
        let pid = libc::fork();
        if pid < 0 {
            refused |= 4;
        } else if pid == 0 {
            libc::_exit(0);
        } else {
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
        }
    }
    refused
}

/// Kill and reap a child.
pub fn kill(pid: u32) {
    // SAFETY: plain syscall on our own child.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// What a descriptor handed to the worker may be used for.
#[derive(Clone, Copy, Debug)]
pub enum Rights {
    /// The `Load` input: read, seek, fstat.
    Input,
    /// Shared memory: map read-write, fstat.
    Shm,
    /// The worker's socket: read, write, poll.
    Socket,
}

/// A duplicate of `fd` that can do only `rights` (FreeBSD Capsicum
/// `cap_rights_limit`), for passing to the worker: rights travel with a
/// descriptor, so the worker can't widen them. Elsewhere a plain duplicate.
pub fn restricted(fd: &OwnedFd, rights: Rights) -> io::Result<OwnedFd> {
    let dup = fd.try_clone()?;
    limit(&dup, rights)?;
    Ok(dup)
}

/// Narrow `fd` itself to `rights`.
pub fn limit(fd: &OwnedFd, rights: Rights) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    {
        let bits = match rights {
            Rights::Input => [libc::CAP_READ, libc::CAP_SEEK, libc::CAP_FSTAT],
            Rights::Shm => [libc::CAP_MMAP_RW, libc::CAP_FSTAT, libc::CAP_FSTAT],
            Rights::Socket => [libc::CAP_READ, libc::CAP_WRITE, libc::CAP_EVENT],
        };
        // SAFETY: __cap_rights_init takes a zero-terminated list of rights
        // into a cap_rights_t we own; cap_rights_limit only reads it.
        unsafe {
            let mut r: libc::cap_rights_t = std::mem::zeroed();
            libc::__cap_rights_init(libc::CAP_RIGHTS_VERSION, &mut r, bits[0], bits[1], bits[2], 0u64);
            if libc::cap_rights_limit(fd.as_raw_fd(), &r) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    let _ = (fd, rights);
    Ok(())
}

/// Whether `sock` has something to read within `ms` milliseconds.
pub fn readable(sock: &UnixStream, ms: i32) -> bool {
    let mut p = libc::pollfd { fd: sock.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd we own.
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_cmsg_rights_rejects_short_cmsg_len_without_underflow() {
        let mut buf = CmsgBuf { _align: [], buf: [0u8; 256] };
        // SAFETY: `buf` is zeroed and aligned for `libc::cmsghdr`.
        let c = unsafe {
            let p = buf.buf.as_mut_ptr().cast::<libc::cmsghdr>();
            (*p).cmsg_level = libc::SOL_SOCKET;
            (*p).cmsg_type = libc::SCM_RIGHTS;
            // Smaller than the cmsghdr header + alignment padding: previously underflowed!
            (*p).cmsg_len = 1;
            p as *const libc::cmsghdr
        };
        let end = buf.buf.as_ptr() as usize + std::mem::size_of::<CmsgBuf>();
        let mut fds = Vec::new();
        // SAFETY: `c` points to an initialized `cmsghdr` inside `buf` bounded by `end`.
        let err = unsafe { extract_cmsg_rights(c, end, &mut fds) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(fds.is_empty());
    }

    #[test]
    fn extract_cmsg_rights_rejects_oversized_cmsg_len() {
        let mut buf = CmsgBuf { _align: [], buf: [0u8; 256] };
        // SAFETY: `buf` is zeroed and aligned for `libc::cmsghdr`.
        let c = unsafe {
            let p = buf.buf.as_mut_ptr().cast::<libc::cmsghdr>();
            (*p).cmsg_level = libc::SOL_SOCKET;
            (*p).cmsg_type = libc::SCM_RIGHTS;
            (*p).cmsg_len = 512;
            p as *const libc::cmsghdr
        };
        let end = buf.buf.as_ptr() as usize + std::mem::size_of::<CmsgBuf>();
        let mut fds = Vec::new();
        // SAFETY: `c` points to an initialized `cmsghdr` inside `buf` bounded by `end`.
        let err = unsafe { extract_cmsg_rights(c, end, &mut fds) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(fds.is_empty());
    }

    #[test]
    fn send_and_recv_frame_round_trips_fd() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let shm = shm_anon(4096).unwrap();
        send_frame(&tx, b"hello", &[shm.as_raw_fd()]).unwrap();
        let (payload, fds) = recv_frame(&rx).unwrap().unwrap();
        assert_eq!(payload, b"hello");
        assert_eq!(fds.len(), 1);
    }

    #[test]
    #[should_panic]
    fn atomic_u64_rejects_overflowing_offset() {
        let fd = shm_anon(4096).unwrap();
        let map = Map::new(&fd, 4096).unwrap();
        let _ = map.atomic_u64(usize::MAX - 7);
    }
}
