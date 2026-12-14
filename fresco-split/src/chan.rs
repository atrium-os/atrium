//! The OS side of the split: the record channel (`SOCK_SEQPACKET`, fds by
//! `SCM_RIGHTS`) and the sealed shared memory the frame slots live in.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use crate::{Msg, Refused, MSG_BYTES};

/// Most fds one record carries (a window's two slots).
pub const MAX_FDS: usize = 2;

/// One end of a broker ⇄ renderer channel. The lock serializes this
/// end's non-waiting sends (shared with its clones): FreeBSD takes a
/// socket's send I/O lock with a try-lock under `MSG_DONTWAIT`, so two
/// threads sending at once would see `EWOULDBLOCK` on a channel with room,
/// and the broker would retire a renderer that is reading fine.
pub struct Chan(OwnedFd, Arc<Mutex<()>>);

/// What [`Chan::recv`] got.
pub enum Recv {
    /// A record and the fds that came with it.
    Msg(Msg, Vec<OwnedFd>),
    /// A record that did not parse, or arrived truncated (its fds, if any,
    /// are already closed). The broker drops a renderer that sends one.
    Refused(Refused),
    /// The other end closed.
    Eof,
}

/// What [`Chan::recv_raw`] got.
pub enum Raw {
    Rec([u8; MSG_BYTES], Vec<OwnedFd>),
    Refused(Refused),
    Eof,
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

impl Chan {
    /// A connected pair.
    pub fn pair() -> io::Result<(Chan, Chan)> {
        let mut fds = [0; 2];
        // SAFETY: socketpair writes two fds into `fds`.
        cvt(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) })?;
        // SAFETY: both fds are fresh and ours.
        Ok(unsafe { (Chan::from_fd(OwnedFd::from_raw_fd(fds[0])), Chan::from_fd(OwnedFd::from_raw_fd(fds[1]))) })
    }

    pub fn from_fd(fd: OwnedFd) -> Chan {
        Chan(fd, Arc::default())
    }

    pub fn into_fd(self) -> OwnedFd {
        self.0
    }

    /// End both directions: the other side reads end-of-file, and a
    /// thread blocked in [`Chan::recv`] here returns `Eof`.
    pub fn shutdown(&self) {
        // SAFETY: shutdown on our own socket.
        unsafe {
            libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR);
        }
    }

    pub fn try_clone(&self) -> io::Result<Chan> {
        Ok(Chan(self.0.try_clone()?, self.1.clone()))
    }

    /// Send one record, with `fds` attached.
    pub fn send(&self, m: &Msg, fds: &[RawFd]) -> io::Result<()> {
        self.send_bytes(&m.encode(), fds, 0)
    }

    /// Send one record without waiting: if the other side has let its
    /// channel fill, fail with `WouldBlock` instead. The broker sends to
    /// renderers only this way, so a renderer that stops reading can never
    /// hold up the frame loop or any other window (F3).
    pub fn send_now(&self, m: &Msg, fds: &[RawFd]) -> io::Result<()> {
        self.send_bytes(&m.encode(), fds, libc::MSG_DONTWAIT)
    }

    /// Room for `bytes` of records queued in each direction, so a burst
    /// (input while a renderer is busy drawing) does not fill the channel.
    pub fn set_buffer(&self, bytes: usize) -> io::Result<()> {
        let v = bytes as libc::c_int;
        for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // SAFETY: setsockopt on our own socket with an int option.
            cvt(unsafe {
                libc::setsockopt(self.0.as_raw_fd(), libc::SOL_SOCKET, opt, &v as *const _ as *const _, std::mem::size_of_val(&v) as _)
            })?;
        }
        Ok(())
    }

    fn send_bytes(&self, rec: &[u8; MSG_BYTES], fds: &[RawFd], flags: libc::c_int) -> io::Result<()> {
        assert!(fds.len() <= MAX_FDS);
        // Only a send that cannot wait takes the lock, so its holder is
        // never blocked: one waiting here waits for one syscall at most.
        let _one = (flags & libc::MSG_DONTWAIT != 0).then(|| self.1.lock().unwrap_or_else(|e| e.into_inner()));
        let mut iov = libc::iovec { iov_base: rec.as_ptr() as *mut _, iov_len: rec.len() };
        let mut cbuf = [0u64; 8];
        // SAFETY: msghdr is plain data; every pointer in it outlives the call.
        let n = unsafe {
            let mut h: libc::msghdr = std::mem::zeroed();
            h.msg_iov = &mut iov;
            h.msg_iovlen = 1;
            if !fds.is_empty() {
                let len = libc::CMSG_SPACE((fds.len() * 4) as u32) as usize;
                h.msg_control = cbuf.as_mut_ptr() as *mut _;
                h.msg_controllen = len as _;
                let c = libc::CMSG_FIRSTHDR(&h);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN((fds.len() * 4) as u32) as _;
                std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c) as *mut RawFd, fds.len());
            }
            libc::sendmsg(self.0.as_raw_fd(), &h, libc::MSG_NOSIGNAL | flags)
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != MSG_BYTES {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short record"));
        }
        Ok(())
    }

    /// Wait for one record and parse it as a [`Msg`].
    pub fn recv(&self) -> io::Result<Recv> {
        Ok(match self.recv_raw()? {
            Raw::Rec(rec, fds) => match Msg::decode(&rec) {
                Ok(m) => Recv::Msg(m, fds),
                Err(e) => Recv::Refused(e),
            },
            Raw::Refused(e) => Recv::Refused(e),
            Raw::Eof => Recv::Eof,
        })
    }

    /// Send a record's bytes as they are (another protocol over the same
    /// framing, such as [`crate::chrome`]).
    pub fn send_raw(&self, rec: &[u8; MSG_BYTES], fds: &[RawFd]) -> io::Result<()> {
        self.send_bytes(rec, fds, 0)
    }

    /// [`Chan::send_raw`] without waiting, as [`Chan::send_now`].
    pub fn send_now_raw(&self, rec: &[u8; MSG_BYTES], fds: &[RawFd]) -> io::Result<()> {
        self.send_bytes(rec, fds, libc::MSG_DONTWAIT)
    }

    /// Wait for one record, unparsed.
    pub fn recv_raw(&self) -> io::Result<Raw> {
        let mut rec = [0u8; MSG_BYTES];
        let mut iov = libc::iovec { iov_base: rec.as_mut_ptr() as *mut _, iov_len: rec.len() };
        let mut cbuf = [0u64; 8];
        let mut fds = Vec::new();
        // SAFETY: as in `send`; the kernel fills `rec` and `cbuf`.
        let (n, flags) = unsafe {
            let mut h: libc::msghdr = std::mem::zeroed();
            h.msg_iov = &mut iov;
            h.msg_iovlen = 1;
            h.msg_control = cbuf.as_mut_ptr() as *mut _;
            h.msg_controllen = std::mem::size_of_val(&cbuf) as _;
            let n = loop {
                let n = libc::recvmsg(self.0.as_raw_fd(), &mut h, libc::MSG_CMSG_CLOEXEC);
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break n;
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            // Take ownership of every fd that arrived, whatever happens next.
            let cbuf_end = cbuf.as_ptr() as usize + std::mem::size_of_val(&cbuf);
            let mut c = libc::CMSG_FIRSTHDR(&h);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(c) as *const RawFd;
                    let hdr_len = (data as usize).saturating_sub(c as usize);
                    let avail = cbuf_end.saturating_sub(data as usize);
                    let len = ((*c).cmsg_len as usize).saturating_sub(hdr_len).min(avail);
                    for i in 0..len / std::mem::size_of::<RawFd>() {
                        let raw = std::ptr::read_unaligned(data.add(i));
                        if raw >= 0 {
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                }
                c = libc::CMSG_NXTHDR(&h, c);
            }
            (n as usize, h.msg_flags)
        };
        if n == 0 && fds.is_empty() {
            return Ok(Raw::Eof);
        }
        if flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 || n != MSG_BYTES {
            return Ok(Raw::Refused(Refused("record truncated or wrong size")));
        }
        if fds.len() > MAX_FDS {
            return Ok(Raw::Refused(Refused("too many fds")));
        }
        Ok(Raw::Rec(rec, fds))
    }
}

fn sockaddr(path: &std::path::Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: sockaddr_un is plain data.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as _;
    let b = path.as_os_str().as_bytes();
    if b.len() >= a.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
    }
    for (d, &c) in a.sun_path.iter_mut().zip(b) {
        *d = c as libc::c_char;
    }
    Ok((a, std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t))
}

/// A listening `SOCK_SEQPACKET` socket at `path` (replacing what is there).
pub fn listen(path: &std::path::Path) -> io::Result<OwnedFd> {
    let _ = std::fs::remove_file(path);
    let (a, len) = sockaddr(path)?;
    // SAFETY: plain socket calls; the fd is owned from creation.
    unsafe {
        let fd = OwnedFd::from_raw_fd(cvt(libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0))?);
        cvt(libc::bind(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len))?;
        cvt(libc::listen(fd.as_raw_fd(), 16))?;
        Ok(fd)
    }
}

/// The next connection on a [`listen`] socket, and the peer's uid.
pub fn accept(listener: &OwnedFd) -> io::Result<(Chan, u32)> {
    // SAFETY: accept and getpeereid on our own fds.
    unsafe {
        let fd = loop {
            let fd = libc::accept(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut());
            if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break cvt(fd)?;
        };
        let fd = OwnedFd::from_raw_fd(fd);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        let uid = peer_uid(fd.as_raw_fd())?;
        Ok((Chan::from_fd(fd), uid))
    }
}

#[cfg(target_os = "linux")]
unsafe fn peer_uid(fd: RawFd) -> io::Result<u32> {
    let mut c: libc::ucred = std::mem::zeroed();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    cvt(libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut c as *mut _ as *mut _, &mut len))?;
    Ok(c.uid)
}

#[cfg(not(target_os = "linux"))]
unsafe fn peer_uid(fd: RawFd) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    cvt(libc::getpeereid(fd, &mut uid, &mut gid))?;
    Ok(uid)
}

/// Connect to a [`listen`] socket.
pub fn connect(path: &std::path::Path) -> io::Result<Chan> {
    let (a, len) = sockaddr(path)?;
    // SAFETY: as in `listen`.
    unsafe {
        let fd = OwnedFd::from_raw_fd(cvt(libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0))?);
        cvt(libc::connect(fd.as_raw_fd(), &a as *const _ as *const libc::sockaddr, len))?;
        Ok(Chan::from_fd(fd))
    }
}

impl AsRawFd for Chan {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// A shared memory object mapped read-write. The broker creates it sealed
/// against shrinking and growing, so a renderer holding the fd cannot
/// truncate it under the broker's mapping (which would fault the broker),
/// and checks the seals of any it is handed.
pub struct Shm {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is plain shared memory; access goes through
// `as_slice`/`as_mut_slice`, whose callers treat the contents as racy.
unsafe impl Send for Shm {}

const SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;

impl Shm {
    /// A new sealed object of `len` bytes.
    pub fn create(len: usize) -> io::Result<Shm> {
        let off_len = libc::off_t::try_from(len)
            .ok()
            .filter(|&l| l > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "shm: invalid length"))?;
        // SAFETY: memfd_create takes a NUL-terminated name.
        let fd = cvt(unsafe { libc::memfd_create(c"fresco-slot".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) })?;
        // SAFETY: fresh fd, ours.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: plain syscalls on our fd.
        unsafe {
            cvt(libc::ftruncate(fd.as_raw_fd(), off_len))?;
            cvt(libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, SEALS))?;
        }
        Shm::map(fd, len)
    }

    /// Map an object someone handed us; it must be exactly `len` bytes and
    /// sealed against resizing.
    pub fn open(fd: OwnedFd, len: usize) -> io::Result<Shm> {
        if len == 0 || len > isize::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "shm: invalid length"));
        }
        // SAFETY: fstat and fcntl on an fd we own.
        let (size, seals) = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            cvt(libc::fstat(fd.as_raw_fd(), &mut st))?;
            (st.st_size, cvt(libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS))?)
        };
        if size < 0 || size as u64 != len as u64 || seals & SEALS != SEALS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm: wrong size or not sealed"));
        }
        Shm::map(fd, len)
    }

    fn map(fd: OwnedFd, len: usize) -> io::Result<Shm> {
        // SAFETY: a shared mapping of `len` bytes of `fd`; unmapped in Drop.
        let p = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0)
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Shm { fd, ptr: p as *mut u8, len })
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes. Another process may write them at any time: read them
    /// once into memory of your own before checking anything
    /// ([`crate::slot::read`] does).
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
    }
}
