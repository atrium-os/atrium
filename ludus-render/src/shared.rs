//! Finished frames in memory the compositor reads for itself: two sealed
//! objects of a frame's size, written in turn. Which of them the compositor
//! may still be reading is known here, and that one is never written.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

const NAME: &std::ffi::CStr = c"ludus-frame";

/// One object, mapped for writing as long as it lives. Its size is sealed,
/// so no holder of the descriptor can make another's mapping fault.
struct Memory {
    fd: OwnedFd,
    at: std::ptr::NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping belongs to this value alone in this process, and is
// written only through `&mut self`.
unsafe impl Send for Memory {}

impl Memory {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn new(len: usize) -> io::Result<Self> {
        use std::os::fd::FromRawFd;
        let size = libc::off_t::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: a valid C string, and memfd_create's own flags.
        let raw = unsafe { libc::memfd_create(NAME.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a new descriptor nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // Not sealed against writing: the frames after the first are written
        // through the mapping too.
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: both calls act on a descriptor this function owns, and
        // take no memory.
        let sealed = unsafe {
            libc::ftruncate(fd.as_raw_fd(), size) == 0 && libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) == 0
        };
        if !sealed {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new mapping, placed by the kernel, of an object of `len`
        // bytes that can no longer change its size.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let at = std::ptr::NonNull::new(at.cast()).ok_or(io::ErrorKind::OutOfMemory)?;
        Ok(Self { fd, at, len })
    }

    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    fn new(_len: usize) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, NAME.to_string_lossy()))
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() != self.len {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: the mapping holds `len` writable bytes until this value is
        // dropped, `bytes` is as long, and a slice of this process's never
        // lies in a mapping no reference is ever made into.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.at.as_ptr(), self.len) };
        Ok(())
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, `len` long, unmapped once.
        unsafe { libc::munmap(self.at.as_ptr().cast(), self.len) };
    }
}

/// Read `len` bytes starting at offset 0 from a shared-memory or GPU BO share
/// descriptor via a read-only `MAP_SHARED` mapping (works on both `memfd` and
/// FreeBSD RDNA2/RDNA4 `ShareFile` fds, which implement `fo_mmap` rather than
/// `lseek`/`read`).
#[cfg(unix)]
pub(crate) fn read_mapped_bytes(fd: &OwnedFd, len: usize) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    struct UnmapGuard {
        ptr: *mut libc::c_void,
        len: usize,
    }
    impl Drop for UnmapGuard {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` is a live `mmap` of `self.len` bytes created
            // below and unmapped exactly once when this guard drops.
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
    // SAFETY: `fd` is a valid open descriptor and `len > 0`; `mmap` places a
    // fresh read-only mapping owned by this function until `UnmapGuard` drops.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let _guard = UnmapGuard { ptr, len };
    // SAFETY: `ptr` is valid for `len` readable bytes while `_guard` is alive,
    // and we copy out into an owned `Vec<u8>` before unmapping.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }.to_vec();
    Ok(bytes)
}

#[cfg(not(unix))]
pub(crate) fn read_mapped_bytes(_fd: &OwnedFd, _len: usize) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "mmap readback is only supported on Unix",
    ))
}

/// What one frame is called on its way: which object, and the frame's number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sent {
    pub index: u32,
    pub seq: u32,
}

/// The two objects, and the number of the frame the compositor has in each.
pub(crate) struct Ring {
    memory: [Memory; 2],
    out: [Option<u32>; 2],
    seq: u32,
}

impl Ring {
    pub fn new(len: usize) -> io::Result<Self> {
        Ok(Self { memory: [Memory::new(len)?, Memory::new(len)?], out: [None; 2], seq: 0 })
    }

    /// Whether a frame can be written now.
    pub fn free(&self) -> bool {
        self.out.contains(&None)
    }

    /// Whether the compositor has an object it did not give back.
    pub fn holds_any(&self) -> bool {
        self.out != [None; 2]
    }

    /// Write a frame into an object the compositor does not have, which it
    /// has from here on until `released`. `None` where it has both.
    pub fn write(&mut self, frame: &[u8]) -> io::Result<Option<(Sent, RawFd)>> {
        for (index, (memory, out)) in (0u32..).zip(self.memory.iter_mut().zip(&mut self.out)) {
            if out.is_none() {
                memory.write(frame)?;
                self.seq = self.seq.wrapping_add(1);
                *out = Some(self.seq);
                return Ok(Some((Sent { index, seq: self.seq }, memory.fd.as_raw_fd())));
            }
        }
        Ok(None)
    }

    /// The compositor gives an object back. False for one it does not have,
    /// or not with that frame.
    pub fn released(&mut self, sent: Sent) -> bool {
        let out = usize::try_from(sent.index).ok().and_then(|i| self.out.get_mut(i));
        match out {
            Some(out) if *out == Some(sent.seq) => {
                *out = None;
                true
            }
            _ => false,
        }
    }
}

#[cfg(all(test, any(target_os = "freebsd", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    fn read(fd: RawFd, len: usize) -> Vec<u8> {
        // SAFETY: the caller's ring holds `fd` open across this call.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let file = std::fs::File::from(fd.try_clone_to_owned().unwrap());
        assert_eq!(file.metadata().unwrap().len(), len as u64);
        assert!(file.set_len(1).is_err() && file.set_len(1 << 20).is_err(), "its size is sealed");
        let mut bytes = vec![0; len];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    }

    #[test]
    fn an_object_is_written_again_only_once_it_was_given_back() {
        const LEN: usize = 5000;
        let mut ring = Ring::new(LEN).unwrap();
        let (a, fd_a) = ring.write(&[1; LEN]).unwrap().unwrap();
        let (b, fd_b) = ring.write(&[2; LEN]).unwrap().unwrap();
        assert_ne!(a.index, b.index);
        assert!(!ring.free() && ring.write(&[3; LEN]).unwrap().is_none());
        assert_eq!((read(fd_a, LEN), read(fd_b, LEN)), (vec![1; LEN], vec![2; LEN]));
        for wrong in [Sent { index: 2, ..a }, Sent { index: b.index, ..a }, Sent { seq: a.seq + 7, ..a }] {
            assert!(!ring.released(wrong), "{wrong:?}");
        }
        assert!(!ring.free());
        assert!(ring.released(a) && !ring.released(a), "given back once");
        let (c, fd_c) = ring.write(&[3; LEN]).unwrap().unwrap();
        assert_eq!((c.index, fd_c), (a.index, fd_a));
        assert_eq!((read(fd_a, LEN), read(fd_b, LEN)), (vec![3; LEN], vec![2; LEN]));
        assert!(!ring.released(a), "the frame before");
        assert!(ring.released(b) && ring.write(&[4; LEN - 1]).is_err() && ring.free(), "a frame of another size");
    }
}
