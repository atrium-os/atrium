//! Zero-copy sealed shared-memory slot ring (`OP_SLOT_SET_SHM` / `EV_SLOT_RELEASED`)
//! for Peregrinus (`docs/spec/peregrinus.md` §3.1).
//!
//! Double/triple-buffered (`2..=3`) sealed `memfd` buffers (`F_SEAL_SHRINK |
//! F_SEAL_GROW | F_SEAL_SEAL`), charged against the per-client `96 MiB`
//! [`TextureBudget`], with strict `EV_SLOT_RELEASED` release tracking.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::BridgeError;
use crate::pixel::{TextureBudget, MAX_TEXTURE_BYTES};

/// Minimum buffers in a zero-copy SHM slot ring (double buffering).
pub const MIN_RING_BUFFERS: usize = 2;
/// Maximum buffers in a zero-copy SHM slot ring (triple buffering).
pub const MAX_RING_BUFFERS: usize = 3;

/// Portable seal bitmask matching FreeBSD/Linux `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`.
pub const SHM_SEAL_SHRINK: i32 = 0x0002;
pub const SHM_SEAL_GROW: i32 = 0x0004;
pub const SHM_SEAL_SEAL: i32 = 0x0001;
pub const REQUIRED_SHM_SEALS: i32 = SHM_SEAL_SHRINK | SHM_SEAL_GROW | SHM_SEAL_SEAL;

#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
static NEXT_ANON_ID: AtomicU64 = AtomicU64::new(1);

/// Validate SHM buffer byte length and `F_GET_SEALS` mask before mapping.
pub fn validate_shm_fd_metadata(
    actual_size: u64,
    expected_len: u64,
    seals_mask: i32,
) -> Result<(), BridgeError> {
    if expected_len == 0 || expected_len > MAX_TEXTURE_BYTES {
        return Err(BridgeError::Invalid("shm slot length out of bounds"));
    }
    if actual_size != expected_len {
        return Err(BridgeError::Invalid("shm fd size mismatch"));
    }
    if (seals_mask & REQUIRED_SHM_SEALS) != REQUIRED_SHM_SEALS {
        return Err(BridgeError::Invalid(
            "shm fd missing required F_SEAL_SHRINK|GROW|SEAL seals",
        ));
    }
    Ok(())
}

/// Sealed shared-memory backing buffer mapped read-write (`PROT_READ | PROT_WRITE`).
#[derive(Debug)]
pub struct SealedShmBuffer {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    seals: i32,
}

// SAFETY: Underlying mapping is plain shared memory accessed under `&mut` ownership of `SealedShmBuffer`.
unsafe impl Send for SealedShmBuffer {}

impl SealedShmBuffer {
    /// Allocate and seal a `len`-byte shared-memory buffer.
    pub fn create(len: usize) -> Result<Self, BridgeError> {
        if len == 0 || (len as u64) > MAX_TEXTURE_BYTES {
            return Err(BridgeError::Invalid("shm buffer length out of bounds"));
        }
        #[cfg(any(target_os = "freebsd", target_os = "linux"))]
        let fd = {
            const SEAL_BITS: libc::c_int =
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            // SAFETY: NUL-terminated static name; valid flags.
            let raw = unsafe {
                libc::memfd_create(
                    c"peregrinus-slot".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                )
            };
            if raw < 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            // SAFETY: `raw` is a fresh owned descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: truncating and sealing our fresh memfd before mapping or sharing.
            let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) };
            if rc != 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            // SAFETY: sealing our own memfd with SHRINK|GROW|SEAL.
            let s_rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, SEAL_BITS) };
            if s_rc != 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            fd
        };

        #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
        let fd = {
            // Host non-FreeBSD/Linux (macOS unit tests): unlinked 0600 O_EXCL temp fd.
            let id = NEXT_ANON_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "peregrinus-shm-{}-{id}.tmp",
                std::process::id()
            ));
            let Ok(cpath) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
                return Err(BridgeError::Invalid("invalid shm temp path"));
            };
            // SAFETY: O_RDWR | O_CREAT | O_EXCL with 0600 permissions, unlinked immediately.
            let raw = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw < 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            // SAFETY: immediately unlink so no directory entry persists.
            unsafe {
                libc::unlink(cpath.as_ptr());
            }
            // SAFETY: `raw` is a fresh owned fd.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: resize to `len`.
            let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) };
            if rc != 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            fd
        };

        Self::map_fd(fd, len, REQUIRED_SHM_SEALS)
    }

    /// Open and validate a received SHM fd against `expected_len` and seals.
    pub fn open_sealed(fd: OwnedFd, expected_len: usize) -> Result<Self, BridgeError> {
        let raw = fd.as_raw_fd();
        // SAFETY: `fstat` on a valid open `OwnedFd` into zeroed `libc::stat`.
        let actual_size = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(raw, &mut st) != 0 {
                return Err(BridgeError::Io(std::io::Error::last_os_error()));
            }
            if st.st_size < 0 {
                return Err(BridgeError::Invalid("negative shm size"));
            }
            st.st_size as u64
        };
        #[cfg(any(target_os = "freebsd", target_os = "linux"))]
        let seals = {
            // SAFETY: querying seals on a valid memfd descriptor.
            let s = unsafe { libc::fcntl(raw, libc::F_GET_SEALS) };
            if s < 0 {
                return Err(BridgeError::Invalid("fd does not support F_GET_SEALS"));
            }
            let mut norm = 0i32;
            if (s & libc::F_SEAL_SEAL) != 0 {
                norm |= SHM_SEAL_SEAL;
            }
            if (s & libc::F_SEAL_SHRINK) != 0 {
                norm |= SHM_SEAL_SHRINK;
            }
            if (s & libc::F_SEAL_GROW) != 0 {
                norm |= SHM_SEAL_GROW;
            }
            norm
        };
        #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
        let seals = 0i32;

        validate_shm_fd_metadata(actual_size, expected_len as u64, seals)?;
        Self::map_fd(fd, expected_len, seals)
    }

    fn map_fd(fd: OwnedFd, len: usize, seals: i32) -> Result<Self, BridgeError> {
        // SAFETY: `mmap` maps `len` bytes of owned `fd`; unmapped in `Drop`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(BridgeError::Io(std::io::Error::last_os_error()));
        }
        Ok(Self {
            fd,
            ptr: ptr as *mut u8,
            len,
            seals,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn seals(&self) -> i32 {
        self.seals
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to a valid `self.len`-byte mmap for `&self`'s lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` points to a valid `self.len`-byte mmap uniquely borrowed by `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for SealedShmBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from `mmap` in `map_fd`.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

#[derive(Debug)]
struct RingEntry {
    buf: SealedShmBuffer,
    in_flight: bool,
    last_seq: u32,
}

/// Double/triple-buffered zero-copy SHM slot ring with explicit release tracking
/// (`EV_SLOT_RELEASED`) and `TextureBudget` accounting (`96 MiB`).
#[derive(Debug)]
pub struct ShmSlotRing {
    pub fresco_slot_id: u32,
    pub fresco_node_id: u32,
    pub width: u32,
    pub height: u32,
    pub frame_bytes: u64,
    entries: Vec<RingEntry>,
    next_cursor: usize,
    next_seq: u32,
}

impl ShmSlotRing {
    /// Allocate a `buffer_count` (`2..=3`) sealed-SHM ring for `(width, height)` RGBA8
    /// and charge `total_bytes` against `budget`.
    #[allow(clippy::too_many_arguments)]
    pub fn allocate(
        budget: &mut TextureBudget,
        budget_window_id: u32,
        guest_slot_id: u32,
        fresco_slot_id: u32,
        fresco_node_id: u32,
        width: u32,
        height: u32,
        buffer_count: usize,
    ) -> Result<Self, BridgeError> {
        if !(MIN_RING_BUFFERS..=MAX_RING_BUFFERS).contains(&buffer_count) {
            return Err(BridgeError::Invalid(
                "SHM ring buffer_count must be 2 (double) or 3 (triple)",
            ));
        }
        let frame_bytes_u64 = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(4))
            .ok_or(BridgeError::Overflow("shm w * h * 4"))?;
        if frame_bytes_u64 == 0 || frame_bytes_u64 > MAX_TEXTURE_BYTES {
            return Err(BridgeError::Invalid("shm frame dimensions out of bounds"));
        }
        let total_ring_bytes = frame_bytes_u64
            .checked_mul(buffer_count as u64)
            .ok_or(BridgeError::Overflow("shm ring total bytes"))?;
        budget.reserve(budget_window_id, guest_slot_id, total_ring_bytes)?;

        let frame_bytes =
            usize::try_from(frame_bytes_u64).map_err(|_| BridgeError::Overflow("frame_bytes"))?;
        let mut entries = Vec::with_capacity(buffer_count);
        for _ in 0..buffer_count {
            match SealedShmBuffer::create(frame_bytes) {
                Ok(buf) => entries.push(RingEntry {
                    buf,
                    in_flight: false,
                    last_seq: 0,
                }),
                Err(e) => {
                    budget.release(budget_window_id, guest_slot_id);
                    return Err(e);
                }
            }
        }
        Ok(Self {
            fresco_slot_id,
            fresco_node_id,
            width,
            height,
            frame_bytes: frame_bytes_u64,
            entries,
            next_cursor: 0,
            next_seq: 1,
        })
    }

    pub fn buffer_count(&self) -> usize {
        self.entries.len()
    }

    pub fn total_bytes(&self) -> u64 {
        self.frame_bytes.saturating_mul(self.entries.len() as u64)
    }

    pub fn in_flight_count(&self) -> usize {
        self.entries.iter().filter(|e| e.in_flight).count()
    }

    /// Copy `rgba` into the next free sealed buffer, mark it in-flight, and return
    /// `(buffer_index, seq, raw_fd)` ready for `OP_SLOT_SET_SHM`.
    pub fn write_next(&mut self, rgba: &[u8]) -> Result<(u32, u32, RawFd), BridgeError> {
        if rgba.len() as u64 != self.frame_bytes {
            return Err(BridgeError::Invalid("shm write_next buffer size mismatch"));
        }
        let n = self.entries.len();
        let chosen = (0..n)
            .map(|off| (self.next_cursor + off) % n)
            .find(|&idx| !self.entries[idx].in_flight)
            .ok_or(BridgeError::Invalid(
                "all SHM ring buffers in flight awaiting EV_SLOT_RELEASED",
            ))?;
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let entry = &mut self.entries[chosen];
        entry.buf.as_mut_slice().copy_from_slice(rgba);
        entry.in_flight = true;
        entry.last_seq = seq;
        self.next_cursor = (chosen + 1) % n;
        Ok((chosen as u32, seq, entry.buf.raw_fd()))
    }

    /// Handle `EV_SLOT_RELEASED { slot_id, buffer_index, seq }`: returns `true` if
    /// an in-flight buffer with matching `(buffer_index, seq)` was released.
    pub fn on_released(&mut self, buffer_index: u32, seq: u32) -> bool {
        let Ok(idx) = usize::try_from(buffer_index) else {
            return false;
        };
        let Some(entry) = self.entries.get_mut(idx) else {
            return false;
        };
        if !entry.in_flight || entry.last_seq != seq {
            return false;
        }
        entry.in_flight = false;
        true
    }

    /// Roll back an in-flight mark when the outbound `OP_SLOT_SET_SHM` IPC failed
    /// before reaching `frescod` (so `EV_SLOT_RELEASED` will never arrive).
    pub fn cancel_in_flight(&mut self, buffer_index: u32, seq: u32) {
        let _ = self.on_released(buffer_index, seq);
    }
}
