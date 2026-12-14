//! The device page (lyra-external-device.md §4): an external output device
//! (Bluetooth via vinculum-audio, a test device) tells lyrad how far behind
//! the ring the listener is.
//!
//! The device writes the page under a sequence lock; lyrad reads it each
//! period. lyrad trusts it only for that one device's clock: every value is
//! clamped, and a page that never settles reads as stopped.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

#[repr(C)]
struct DevicePage {
    seq: AtomicU32,
    state: AtomicU32,
    delay_frames: AtomicU32,
    underruns: AtomicU32,
    rate: AtomicU32,
    _pad: AtomicU32,
    at_ns: AtomicU64,
    consumed: AtomicU64,
}

pub const PAGE_LEN: usize = 4096;
pub const STATE_STOPPED: u32 = 0;
pub const STATE_STREAMING: u32 = 1;

/// One reading of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DeviceState {
    pub state: u32,
    /// Frames taken from the ring but not yet heard.
    pub delay_frames: u32,
    /// Times the device found the ring empty.
    pub underruns: u32,
    pub rate: u32,
    /// `CLOCK_MONOTONIC` time at which `delay_frames` was true (0: unknown,
    /// take it as now). lyrad counts the delay down at the device rate from
    /// there, so the page need only be written after each read.
    pub at_ns: u64,
    /// Frames the device had taken from the ring when `delay_frames` was
    /// true (0 with `at_ns` 0: lyrad uses the ring's own count). Ties the
    /// delay to the read it follows, so lyrad never pairs a new read with an
    /// old delay.
    pub consumed: u64,
}

fn map(fd: &OwnedFd, prot: libc::c_int) -> io::Result<*mut DevicePage> {
    // SAFETY: `libc::stat` is a C POD struct; zero-initialization is valid before `fstat` fills it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an owned open descriptor and `st` is a valid writable `libc::stat`.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_size < PAGE_LEN as libc::off_t {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short device page"));
    }
    // SAFETY: `fd` is a valid open descriptor of at least `PAGE_LEN` bytes; `MAP_SHARED` maps `PAGE_LEN` bytes at offset 0.
    let p = unsafe { libc::mmap(std::ptr::null_mut(), PAGE_LEN, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
    if p == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(p as *mut DevicePage)
}

/// lyrad's end.
pub struct DeviceReader {
    page: *const DevicePage,
}
// SAFETY: `DevicePage` consists solely of atomic fields and `DeviceReader` unmaps the page only on `Drop` (`&mut self`).
unsafe impl Send for DeviceReader {}

impl DeviceReader {
    /// Map the read-only view of a device page from its backing descriptor.
    pub fn from_fd(fd: &OwnedFd) -> io::Result<Self> {
        Ok(Self { page: map(fd, libc::PROT_READ)? })
    }

    /// A consistent reading, or `None` if the device is mid-write every time
    /// it looks (a stuck or hostile writer: lyrad treats the device as stopped).
    pub fn read(&self) -> Option<DeviceState> {
        // SAFETY: `self.page` is a valid page-aligned `PAGE_LEN` read-only mapping of `DevicePage` alive until `Drop`.
        let p = unsafe { &*self.page };
        for _ in 0..16 {
            let s1 = p.seq.load(Ordering::Acquire);
            if s1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let d = DeviceState {
                state: p.state.load(Ordering::Relaxed),
                delay_frames: p.delay_frames.load(Ordering::Relaxed),
                underruns: p.underruns.load(Ordering::Relaxed),
                rate: p.rate.load(Ordering::Relaxed),
                at_ns: p.at_ns.load(Ordering::Relaxed),
                consumed: p.consumed.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if p.seq.load(Ordering::Relaxed) == s1 {
                return Some(d);
            }
        }
        None
    }
}

impl Drop for DeviceReader {
    fn drop(&mut self) {
        // SAFETY: `self.page` was mapped via `mmap` with length `PAGE_LEN` and is unmapped exactly once here.
        unsafe { libc::munmap(self.page as *mut _, PAGE_LEN) };
    }
}

/// The device's end.
pub struct DeviceWriter {
    page: *mut DevicePage,
}
// SAFETY: `DevicePage` consists solely of atomic fields and `DeviceWriter` unmaps the page only on `Drop` (`&mut self`).
unsafe impl Send for DeviceWriter {}

impl DeviceWriter {
    /// Map a received device page fd.
    pub fn from_fd(fd: OwnedFd) -> io::Result<DeviceWriter> {
        Ok(DeviceWriter { page: map(&fd, libc::PROT_READ | libc::PROT_WRITE)? })
    }

    pub fn publish(&self, d: &DeviceState) {
        // SAFETY: `self.page` is a valid page-aligned `PAGE_LEN` mapping of `DevicePage` alive until `Drop`.
        let p = unsafe { &*self.page };
        let s = p.seq.load(Ordering::Relaxed);
        p.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        p.state.store(d.state, Ordering::Relaxed);
        p.delay_frames.store(d.delay_frames, Ordering::Relaxed);
        p.underruns.store(d.underruns, Ordering::Relaxed);
        p.rate.store(d.rate, Ordering::Relaxed);
        p.at_ns.store(d.at_ns, Ordering::Relaxed);
        p.consumed.store(d.consumed, Ordering::Relaxed);
        p.seq.store(s.wrapping_add(2), Ordering::Release);
    }
}

impl Drop for DeviceWriter {
    fn drop(&mut self) {
        // SAFETY: `self.page` was mapped via `mmap` with length `PAGE_LEN` and is unmapped exactly once here.
        unsafe { libc::munmap(self.page as *mut _, PAGE_LEN) };
    }
}

/// Make a device page: lyrad's reader, and the read-write fd for the device.
/// The segment has no name once this returns.
pub fn create() -> io::Result<(DeviceReader, OwnedFd)> {
    use std::io::Read;
    // macOS limits POSIX shm names to PSHMNAMLEN (31 bytes).
    #[cfg(target_os = "macos")]
    let mut b = [0u8; 8];
    #[cfg(not(target_os = "macos"))]
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let name = std::ffi::CString::new(format!("/lyra-device-{hex}"))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `name` is a valid NUL-terminated C string; `O_CREAT | O_EXCL` requires the third `mode_t` argument.
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `name` is a valid NUL-terminated C string; unlinked immediately so the segment has no name.
    unsafe { libc::shm_unlink(name.as_ptr()) };
    // SAFETY: `fd` is a valid open descriptor returned by `shm_open`.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `fd` is an open read-write shm descriptor resized to `PAGE_LEN`.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), PAGE_LEN as libc::off_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let reader = DeviceReader::from_fd(&fd)?;
    Ok((reader, fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_writes_and_lyrad_reads() {
        let (r, fd) = create().unwrap();
        assert_eq!(r.read(), Some(DeviceState::default()));
        let w = DeviceWriter::from_fd(fd).unwrap();
        let d = DeviceState { state: STATE_STREAMING, delay_frames: 7200, underruns: 2, rate: 48_000, at_ns: 123_456_789, consumed: 96_000 };
        w.publish(&d);
        assert_eq!(r.read(), Some(d));
    }

    #[test]
    fn a_writer_stuck_mid_update_reads_as_nothing() {
        let (r, fd) = create().unwrap();
        let w = DeviceWriter::from_fd(fd).unwrap();
        // SAFETY: `w.page` is a valid mapped `DevicePage` for test fault injection.
        unsafe { (*w.page).seq.store(1, Ordering::Release) };
        assert_eq!(r.read(), None);
    }

    #[test]
    fn short_fd_is_rejected() {
        let f = std::fs::File::open("/dev/null").unwrap();
        let fd: OwnedFd = f.into();
        let err = match DeviceReader::from_fd(&fd) {
            Ok(_) => panic!("expected short fd to fail"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
