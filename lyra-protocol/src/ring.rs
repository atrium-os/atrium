//! Zero-copy SPSC audio ring — the graph **edge** between adjacent nodes
//! (`docs/spec/atrium-lyra-architecture.md` §5.2).
//!
//! One producer, one consumer, lock-free: the producer owns `head`, the consumer
//! owns `tail`, each only reads the other's index (a single-producer/
//! single-consumer ring needs no locks, only release/acquire ordering). Backed by
//! POSIX shared memory (`shm_open`/`mmap`) so a **jailed effect node** and lyrad
//! share the buffer across a Portcullis boundary with no copy — the data plane
//! the deadline graph runs on. The SPSC algorithm is host-testable over any
//! backing pointer; only `create`/`open` are FreeBSD/unix-specific.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

/// Header at the base of the shared segment, followed by the float data.
#[repr(C)]
struct Header {
    capacity_frames: u64, // ring depth in frames (power of two)
    frame_floats: u64,    // floats per frame (channels)
    head: AtomicU64,      // producer write position (monotonic frames)
    tail: AtomicU64,      // consumer read position (monotonic frames)
}

/// A handle to one end of the ring. `producer` selects which index this end
/// advances. The backing memory is shared; dropping unmaps it.
pub struct Ring {
    hdr: *mut Header,
    data: *mut f32,
    capacity: u64,
    frame_floats: u64,
    map: *mut libc::c_void,
    map_len: usize,
    producer: bool,
    owns_map: bool,                      // unmap on drop (false for shared test maps)
    owns_shm: Option<std::ffi::CString>, // Some(name) on the creator → unlink on drop
    /// This end's own position, kept in ITS OWN memory: the read position on
    /// the consumer, the write position on the producer. The shared header's
    /// copy is only published for the other end to see and never read back,
    /// so a hostile peer that rewrites it can't move this end (lyra-v1.md §5;
    /// lyra-external-device.md §4 for a hostile consumer).
    cursor: AtomicU64,
}

// SAFETY: `Ring` owns/references a shared memory mapping whose atomic cursors and data slots are accessed via SPSC protocol; it is safe to move across threads (though not `Sync`).
unsafe impl Send for Ring {}

impl Ring {
    fn from_map(
        map: *mut libc::c_void,
        map_len: usize,
        capacity: u64,
        frame_floats: u64,
        producer: bool,
        owns_map: bool,
    ) -> Self {
        let hdr = map as *mut Header;
        // SAFETY: `map` is a valid mapping of at least `size_of::<Header>()` bytes, so `add(size_of::<Header>())` stays within the mapped object and is 8-byte aligned (>= align_of::<f32>()).
        let data = unsafe { (map as *mut u8).add(std::mem::size_of::<Header>()) as *mut f32 };
        // SAFETY: `hdr` points to an initialized `Header` within `map`; `head`/`tail` are `AtomicU64`.
        let own = unsafe {
            let own = if producer { &(*hdr).head } else { &(*hdr).tail };
            own.load(Ordering::Acquire)
        };
        Ring {
            hdr,
            data,
            capacity,
            frame_floats,
            map,
            map_len,
            producer,
            owns_map,
            owns_shm: None,
            cursor: AtomicU64::new(own),
        }
    }

    /// Check a header read from a mapping someone else initialised: a power-of-two
    /// capacity, 1 to 8 channels, and a ring that fits inside the mapping. Without
    /// this a peer that wrote the header could make this end index past the map.
    /// Returns the validated `(capacity_frames, frame_floats)` once so callers do
    /// not re-read mutable shared header fields (preventing TOCTOU).
    fn header_fits(map: *mut libc::c_void, len: usize) -> io::Result<(u64, u64)> {
        let hdr = map as *const Header;
        // SAFETY: `map` has at least `size_of::<Header>()` mapped bytes; volatile reads capture a single snapshot of each field.
        let (cap, ff) = unsafe {
            (
                std::ptr::addr_of!((*hdr).capacity_frames).read_volatile(),
                std::ptr::addr_of!((*hdr).frame_floats).read_volatile(),
            )
        };
        let ok = Self::header_params_fit(cap, ff, len);
        if ok {
            Ok((cap, ff))
        } else {
            // SAFETY: `map` was mapped via `mmap` with length `len` and is unmapped on validation failure.
            unsafe { libc::munmap(map, len) };
            Err(io::Error::new(io::ErrorKind::InvalidData, "ring header does not fit its mapping"))
        }
    }

    fn header_params_fit(cap: u64, ff: u64, len: usize) -> bool {
        cap.is_power_of_two()
            && cap <= 1 << 24
            && (1..=8).contains(&ff)
            && Self::bytes_for(cap, ff).is_some_and(|need| need <= len)
    }

    fn bytes_for(capacity_frames: u64, frame_floats: u64) -> Option<usize> {
        let samples = capacity_frames.checked_mul(frame_floats)?;
        let sample_bytes = usize::try_from(samples)
            .ok()?
            .checked_mul(std::mem::size_of::<f32>())?;
        let total = std::mem::size_of::<Header>().checked_add(sample_bytes)?;
        if total > isize::MAX as usize {
            return None;
        }
        Some(total)
    }

    fn params_valid(capacity_frames: u64, frame_floats: u64) -> Option<usize> {
        if !capacity_frames.is_power_of_two()
            || capacity_frames > (1 << 24)
            || !(1..=8).contains(&frame_floats)
        {
            return None;
        }
        Self::bytes_for(capacity_frames, frame_floats)
    }

    fn validate_params(capacity_frames: u64, frame_floats: u64) -> io::Result<usize> {
        assert!(capacity_frames.is_power_of_two(), "capacity must be 2^n");
        if capacity_frames > (1 << 24) || !(1..=8).contains(&frame_floats) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ring capacity or channel count",
            ));
        }
        Self::params_valid(capacity_frames, frame_floats)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ring size overflow"))
    }

    /// Create the shared ring (producer side). `capacity_frames` must be a power
    /// of two. The segment is `shm_unlink`ed when this handle drops.
    pub fn create(name: &str, capacity_frames: u64, frame_floats: u64) -> io::Result<Self> {
        let len = Self::validate_params(capacity_frames, frame_floats)?;
        let cname = std::ffi::CString::new(name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: `cname` is a valid NUL-terminated C string; `O_CREAT | O_EXCL` includes the required `mode_t` argument.
        let fd = unsafe {
            libc::shm_open(cname.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_EXCL, 0o600)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly created open shm descriptor resized to `len` (`<= isize::MAX`).
        let r = unsafe { libc::ftruncate(fd, len as libc::off_t) };
        if r != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `fd` is open and `cname` is a valid C string created above.
            unsafe { libc::close(fd); libc::shm_unlink(cname.as_ptr()); }
            return Err(e);
        }
        // SAFETY: `fd` is open and sized to `len` bytes; `MAP_SHARED` maps `len` bytes at offset 0.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        // SAFETY: `fd` is open and no longer needed after `mmap`.
        unsafe { libc::close(fd) };
        if map == libc::MAP_FAILED {
            let e = io::Error::last_os_error();
            // SAFETY: `cname` is a valid C string for the shm segment created above.
            unsafe { libc::shm_unlink(cname.as_ptr()); }
            return Err(e);
        }
        // initialise the header.
        let hdr = map as *mut Header;
        // SAFETY: `map` is a fresh page-aligned mapping of `len >= size_of::<Header>()` bytes with exclusive creator access.
        unsafe {
            (*hdr).capacity_frames = capacity_frames;
            (*hdr).frame_floats = frame_floats;
            (*hdr).head = AtomicU64::new(0);
            (*hdr).tail = AtomicU64::new(0);
        }
        let mut ring = Self::from_map(map, len, capacity_frames, frame_floats, true, true);
        ring.owns_shm = Some(cname);
        Ok(ring)
    }

    /// Open an existing ring (consumer side, e.g. the jailed effect process).
    pub fn open(name: &str, producer: bool) -> io::Result<Self> {
        let cname = std::ffi::CString::new(name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: `cname` is a valid NUL-terminated C string.
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // size the mapping from the segment length (ftruncate'd by the creator).
        // fstat works on a POSIX shm fd everywhere; read() does NOT (macOS forbids
        // it), so probe via fstat and read the header out of the mapping itself.
        // SAFETY: `libc::stat` is a C POD struct; zero-initialization is valid before `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is a valid open descriptor and `st` is writable.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(e);
        }
        if st.st_size < std::mem::size_of::<Header>() as libc::off_t {
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short header"));
        }
        let Ok(len) = usize::try_from(st.st_size) else {
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized ring"));
        };
        if len > isize::MAX as usize {
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized ring"));
        }
        // SAFETY: `fd` is open with size `len >= size_of::<Header>()`; `MAP_SHARED` maps `len` bytes.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        // SAFETY: `fd` is open and no longer needed after `mmap`.
        unsafe { libc::close(fd) };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let (cap, ff) = Self::header_fits(map, len)?;
        Ok(Self::from_map(map, len, cap, ff, producer, true))
    }

    /// Create an **anonymous** shared ring (FreeBSD `SHM_ANON`; a memfd on
    /// Linux, for host tests) and return the handle plus the fd to hand the
    /// peer over `SCM_RIGHTS`. There is **no name**, so no name-reuse race,
    /// and the fd itself is the capability to access the ring (the data-plane
    /// analog of the doorbell grant). This end is `producer`; the peer maps the
    /// other end via [`Ring::from_fd`].
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    pub fn create_anon(
        capacity_frames: u64,
        frame_floats: u64,
        producer: bool,
    ) -> io::Result<(Self, std::os::fd::OwnedFd)> {
        use std::os::fd::FromRawFd;
        let len = Self::validate_params(capacity_frames, frame_floats)?;
        // A nameless segment shared only by fd-passing.
        #[cfg(target_os = "freebsd")]
        // SAFETY: `SHM_ANON` creates an anonymous POSIX shared memory object with the provided flags and mode.
        let fd = unsafe { libc::shm_open(libc::SHM_ANON, libc::O_RDWR | libc::O_CREAT, 0o600) };
        #[cfg(target_os = "linux")]
        // SAFETY: `"lyra-ring"` is a static NUL-terminated C string literal.
        let fd = unsafe { libc::memfd_create(c"lyra-ring".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid open descriptor resized to `len`.
        if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(e);
        }
        // SAFETY: `fd` is open and sized to `len` bytes.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        if map == libc::MAP_FAILED {
            let e = io::Error::last_os_error();
            // SAFETY: `fd` is open.
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let hdr = map as *mut Header;
        // SAFETY: `map` is a fresh page-aligned mapping of `len >= size_of::<Header>()` bytes.
        unsafe {
            (*hdr).capacity_frames = capacity_frames;
            (*hdr).frame_floats = frame_floats;
            (*hdr).head = AtomicU64::new(0);
            (*hdr).tail = AtomicU64::new(0);
        }
        // SAFETY: `fd` is a valid open descriptor not owned anywhere else.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        Ok((Self::from_map(map, len, capacity_frames, frame_floats, producer, true), owned))
    }

    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    pub fn create_anon(_capacity_frames: u64, _frame_floats: u64, _producer: bool) -> io::Result<(Self, std::os::fd::OwnedFd)> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no anonymous shared memory on this host"))
    }

    /// Map a ring from a received fd (the peer of [`Ring::create_anon`]). Sizes
    /// the mapping by `fstat` and reads the already-initialised header. This end
    /// is `producer`. The fd may be closed after mapping (the mapping persists).
    pub fn from_fd(fd: std::os::fd::OwnedFd, producer: bool) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let raw = fd.as_raw_fd();
        // SAFETY: `libc::stat` is a C POD struct; zero-initialization is valid before `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `raw` is a valid open descriptor and `st` is writable.
        if unsafe { libc::fstat(raw, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_size < std::mem::size_of::<Header>() as libc::off_t {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short ring"));
        }
        let len = usize::try_from(st.st_size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "oversized ring"))?;
        if len > isize::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized ring"));
        }
        // SAFETY: `raw` is open with size `len >= size_of::<Header>()`; `MAP_SHARED` maps `len` bytes.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, raw, 0)
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        drop(fd); // mapping outlives the fd
        let (cap, ff) = Self::header_fits(map, len)?;
        Ok(Self::from_map(map, len, cap, ff, producer, true))
    }

    fn head(&self) -> u64 {
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe { (*self.hdr).head.load(Ordering::Acquire) }
    }
    fn tail(&self) -> u64 {
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe { (*self.hdr).tail.load(Ordering::Acquire) }
    }

    /// Overwrite the shared header as a hostile producer could (it maps the
    /// segment read-write anyway): for the VM's hostile-stream test only. The
    /// consumer must not care (lyra-v1.md §8 test 2).
    #[doc(hidden)]
    pub fn scribble_header(&self, capacity: u64, frame_floats: u64, head: u64, tail: u64) {
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe {
            std::ptr::write_volatile(std::ptr::addr_of_mut!((*self.hdr).capacity_frames), capacity);
            std::ptr::write_volatile(std::ptr::addr_of_mut!((*self.hdr).frame_floats), frame_floats);
            (*self.hdr).head.store(head, Ordering::Release);
            (*self.hdr).tail.store(tail, Ordering::Release);
        }
    }

    /// Frames available to read. On the consumer this is measured from its own
    /// cursor and capped at the capacity, whatever the producer wrote to `head`.
    pub fn readable(&self) -> u64 {
        if self.producer {
            // A consumer claiming to have read more than was written, or less
            // than a ring ago, reads as a full ring: nothing more is written.
            let used = self.cursor.load(Ordering::Relaxed).wrapping_sub(self.tail());
            used.min(self.capacity)
        } else {
            self.head().wrapping_sub(self.cursor.load(Ordering::Relaxed)).min(self.capacity)
        }
    }

    /// Consumer: drop everything queued (a flush). Returns the new position,
    /// which the next frame the producer writes will have.
    pub fn discard(&self) -> u64 {
        debug_assert!(!self.producer);
        let pos = self.cursor.load(Ordering::Relaxed).wrapping_add(self.readable());
        self.cursor.store(pos, Ordering::Relaxed);
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe { (*self.hdr).tail.store(pos, Ordering::Release) };
        pos
    }

    /// Consumer: frames read since the ring was mapped, from its own cursor (the
    /// stream position lyrad's clock counts; never anything the producer wrote).
    pub fn consumed(&self) -> u64 {
        self.cursor.load(Ordering::Relaxed)
    }
    /// Producer: how far the consumer says it has read, kept within the last
    /// ring's worth of what was written (lyrad's clock for an external
    /// device; the consumer is not trusted).
    pub fn peer_consumed(&self) -> u64 {
        debug_assert!(self.producer);
        let head = self.cursor.load(Ordering::Relaxed);
        head - self.readable().min(head)
    }

    /// Producer: frames written since the ring was made, from its own cursor.
    pub fn written(&self) -> u64 {
        debug_assert!(self.producer);
        self.cursor.load(Ordering::Relaxed)
    }

    /// Frames of free space to write.
    pub fn writable(&self) -> u64 {
        self.capacity - self.readable()
    }

    /// Producer: write up to `frames.len()/frame_floats` frames; returns frames
    /// written (bounded by free space). Only the producer end may call this.
    pub fn write(&self, frames: &[f32]) -> u64 {
        debug_assert!(self.producer);
        let want = frames.len() as u64 / self.frame_floats;
        let n = want.min(self.writable());
        let head = self.cursor.load(Ordering::Relaxed);
        let mask = self.capacity - 1;
        for i in 0..n {
            let slot = (head.wrapping_add(i) & mask) * self.frame_floats;
            for c in 0..self.frame_floats {
                // SAFETY: `slot < capacity * frame_floats` and `c < frame_floats`, so `slot + c` is within the validated mapped sample region (`bytes_for(capacity, frame_floats) <= map_len`).
                unsafe {
                    *self.data.add((slot + c) as usize) =
                        frames[(i * self.frame_floats + c) as usize];
                }
            }
        }
        let next_head = head.wrapping_add(n);
        self.cursor.store(next_head, Ordering::Relaxed);
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe { (*self.hdr).head.store(next_head, Ordering::Release) };
        n
    }

    /// Consumer: read up to `out.len()/frame_floats` frames; returns frames read.
    /// Only the consumer end may call this.
    pub fn read(&self, out: &mut [f32]) -> u64 {
        debug_assert!(!self.producer);
        let want = out.len() as u64 / self.frame_floats;
        let n = want.min(self.readable());
        let tail = self.cursor.load(Ordering::Relaxed);
        let mask = self.capacity - 1;
        for i in 0..n {
            let slot = (tail.wrapping_add(i) & mask) * self.frame_floats;
            for c in 0..self.frame_floats {
                // SAFETY: `slot < capacity * frame_floats` and `c < frame_floats`, so `slot + c` is within the validated mapped sample region (`bytes_for(capacity, frame_floats) <= map_len`).
                unsafe {
                    out[(i * self.frame_floats + c) as usize] =
                        *self.data.add((slot + c) as usize);
                }
            }
        }
        let next_tail = tail.wrapping_add(n);
        self.cursor.store(next_tail, Ordering::Relaxed);
        // SAFETY: `self.hdr` points to the mapped `Header` valid for the lifetime of `self`.
        unsafe { (*self.hdr).tail.store(next_tail, Ordering::Release) };
        n
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        if self.owns_map {
            // SAFETY: `self.map` was mapped via `mmap` with length `self.map_len` and is unmapped once here.
            unsafe { libc::munmap(self.map, self.map_len) };
        }
        if let Some(name) = &self.owns_shm {
            // SAFETY: `name` is a valid C string owned by the creator of the shm segment.
            unsafe { libc::shm_unlink(name.as_ptr()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a ring pair over a heap segment (no shm) to test the SPSC algorithm
    /// on host. Producer and consumer share the same backing.
    fn pair(capacity: u64, frame_floats: u64) -> (Ring, Ring, *mut libc::c_void) {
        let len = Ring::bytes_for(capacity, frame_floats).unwrap();
        // SAFETY: anonymous private mapping for unit test backing.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0)
        };
        assert_ne!(map, libc::MAP_FAILED);
        let hdr = map as *mut Header;
        // SAFETY: `map` is a freshly allocated anonymous mapping of `len >= size_of::<Header>()` bytes.
        unsafe {
            (*hdr).capacity_frames = capacity;
            (*hdr).frame_floats = frame_floats;
            (*hdr).head = AtomicU64::new(0);
            (*hdr).tail = AtomicU64::new(0);
        }
        let prod = Ring::from_map(map, len, capacity, frame_floats, true, false);
        let cons = Ring::from_map(map, len, capacity, frame_floats, false, false);
        (prod, cons, map)
    }

    /// ★ A hostile producer rewrites the shared `tail` and sets `head` far ahead:
    /// the consumer's position only moves by what it read, and it never reads
    /// more than the ring holds.
    #[test]
    fn consumer_ignores_a_rewritten_tail_and_a_wild_head() {
        let (p, c, m) = pair(8, 1);
        assert_eq!(p.write(&[1.0, 2.0, 3.0]), 3);
        let hdr = m as *mut Header;
        // SAFETY: `hdr` points to the test mapping kept alive for the test's duration.
        unsafe { (*hdr).tail.store(1_000_000, Ordering::Release) };
        let mut out = [0.0f32; 8];
        assert_eq!(c.read(&mut out), 3, "reads what was written, from its own cursor");
        assert_eq!(&out[..3], &[1.0, 2.0, 3.0]);
        assert_eq!(c.consumed(), 3);
        // SAFETY: `hdr` points to the test mapping kept alive for the test's duration.
        unsafe { (*hdr).head.store(u64::MAX / 2, Ordering::Release) };
        assert_eq!(c.readable(), 8, "capped at capacity");
        assert_eq!(c.read(&mut out), 8);
        assert_eq!(c.consumed(), 11, "moves forward by what it read, nothing else");
    }

    #[test]
    fn a_header_that_does_not_fit_its_mapping_is_refused() {
        for (cap, ff) in [(3u64, 2u64), (8, 0), (8, 9), (1 << 20, 2)] {
            let len = Ring::bytes_for(8, 2).unwrap();
            // SAFETY: anonymous private mapping for unit test backing.
            let map = unsafe {
                libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0)
            };
            assert_ne!(map, libc::MAP_FAILED);
            let hdr = map as *mut Header;
            // SAFETY: `map` is a valid mapping of `len >= size_of::<Header>()` bytes.
            unsafe { (*hdr).capacity_frames = cap; (*hdr).frame_floats = ff; }
            assert!(Ring::header_fits(map, len).is_err(), "cap {cap} ff {ff}");
        }
    }

    /// A hostile consumer rewrites `tail` (and `head`): the producer never
    /// writes past what the ring holds, and reports only a sane position.
    #[test]
    fn producer_ignores_a_wild_tail_and_head() {
        let (p, _c, m) = pair(8, 1);
        assert_eq!(p.write(&[1.0; 5]), 5);
        let hdr = m as *mut Header;
        // SAFETY: `hdr` points to the test mapping kept alive for the test's duration.
        unsafe { (*hdr).tail.store(1_000_000, Ordering::Release) };
        assert_eq!(p.writable(), 0, "a tail beyond the head reads as full");
        assert_eq!(p.peer_consumed(), 0);
        // SAFETY: `hdr` points to the test mapping kept alive for the test's duration.
        unsafe { (*hdr).tail.store(3, Ordering::Release); (*hdr).head.store(0, Ordering::Release) };
        assert_eq!(p.peer_consumed(), 3);
        assert_eq!(p.writable(), 6, "from its own cursor, not the rewritten head");
        assert_eq!(p.write(&[2.0; 8]), 6);
        assert_eq!(p.written(), 11);
    }

    #[test]
    fn discard_drops_what_is_queued() {
        let (p, c, _m) = pair(8, 1);
        p.write(&[1.0, 2.0, 3.0]);
        assert_eq!(c.discard(), 3);
        assert_eq!(c.readable(), 0);
        p.write(&[4.0]);
        let mut o = [0.0f32; 2];
        assert_eq!(c.read(&mut o), 1);
        assert_eq!(o[0], 4.0);
    }

    #[test]
    fn write_then_read_round_trips_frames() {
        let (p, c, _m) = pair(8, 2); // 8-frame, stereo
        let inb = [1.0, -1.0, 2.0, -2.0, 3.0, -3.0]; // 3 frames
        assert_eq!(p.write(&inb), 3);
        assert_eq!(c.readable(), 3);
        let mut out = [0.0f32; 6];
        assert_eq!(c.read(&mut out), 3);
        assert_eq!(out, inb);
        assert_eq!(c.readable(), 0);
    }

    #[test]
    fn write_is_bounded_by_free_space() {
        let (p, _c, _m) = pair(4, 1); // 4-frame mono
        let big = [0.0f32; 10];
        assert_eq!(p.write(&big), 4, "fills exactly the capacity");
        assert_eq!(p.write(&big), 0, "full: no more space");
    }

    #[test]
    fn read_is_bounded_by_available() {
        let (p, c, _m) = pair(8, 1);
        assert_eq!(p.write(&[1.0, 2.0]), 2);
        let mut out = [0.0f32; 8];
        assert_eq!(c.read(&mut out), 2, "only what was written");
    }

    #[test]
    fn wraps_around_the_ring() {
        let (p, c, _m) = pair(4, 1);
        // fill, drain, fill again across the wrap boundary.
        assert_eq!(p.write(&[1.0, 2.0, 3.0]), 3);
        let mut out = [0.0f32; 3];
        assert_eq!(c.read(&mut out), 3);
        assert_eq!(out, [1.0, 2.0, 3.0]);
        // head=3, tail=3; write 3 more wraps past index 4.
        assert_eq!(p.write(&[4.0, 5.0, 6.0]), 3);
        let mut out2 = [0.0f32; 3];
        assert_eq!(c.read(&mut out2), 3);
        assert_eq!(out2, [4.0, 5.0, 6.0], "data correct across the wrap");
    }

    #[test]
    fn concurrent_producer_consumer_lose_no_frames() {
        // the SPSC guarantee: a producer thread and consumer thread streaming
        // 100k frames through a small ring transfer every frame in order.
        let len = Ring::bytes_for(64, 1).unwrap();
        // SAFETY: anonymous private mapping for unit test backing.
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0)
        };
        assert_ne!(map, libc::MAP_FAILED);
        let hdr = map as *mut Header;
        // SAFETY: `map` is a fresh anonymous mapping of `len >= size_of::<Header>()` bytes.
        unsafe {
            (*hdr).capacity_frames = 64;
            (*hdr).frame_floats = 1;
            (*hdr).head = AtomicU64::new(0);
            (*hdr).tail = AtomicU64::new(0);
        }
        let addr = map as usize;
        let n = 100_000u64;
        let prod = std::thread::spawn(move || {
            let p = Ring::from_map(addr as *mut libc::c_void, len, 64, 1, true, false);
            let mut i = 0u64;
            while i < n {
                if p.write(&[i as f32]) == 1 {
                    i += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        let cons = Ring::from_map(map, len, 64, 1, false, false);
        let mut got = 0u64;
        let mut buf = [0.0f32; 1];
        while got < n {
            if cons.read(&mut buf) == 1 {
                assert_eq!(buf[0], got as f32, "in-order, no loss");
                got += 1;
            } else {
                std::hint::spin_loop();
            }
        }
        prod.join().unwrap();
        // SAFETY: `map` was mapped in this test with length `len` and all users have joined.
        unsafe { libc::munmap(map, len) };
    }

    #[test]
    fn bytes_for_overflow_and_invalid_params_are_rejected() {
        assert!(Ring::bytes_for(u64::MAX, 2).is_none());
        assert!(Ring::bytes_for(1 << 62, 8).is_none());
        assert!(Ring::create("/ring\0nul", 8, 2).is_err());
        assert!(Ring::create("/ring-zero-ch", 8, 0).is_err());
        assert!(Ring::open("/ring\0nul", false).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_bytes_for_overflow_and_isize_bound() {
        let cap: u64 = kani::any();
        let ff: u64 = kani::any();

        if let Some(total) = Ring::bytes_for(cap, ff) {
            assert!(total >= std::mem::size_of::<Header>());
            assert!(total <= isize::MAX as usize);
        }

        // Any capacity above the maximum possible frame count for 1+ floats must reject.
        if ff >= 1 && cap > (isize::MAX as u64 - std::mem::size_of::<Header>() as u64) / 4 {
            assert!(Ring::bytes_for(cap, ff).is_none());
        }
    }

    #[kani::proof]
    fn prove_param_validation_rejects_invalid() {
        let cap: u64 = kani::any();
        let ff: u64 = kani::any();
        let len: usize = kani::any();

        let fits = Ring::header_params_fit(cap, ff, len);
        let valid = Ring::params_valid(cap, ff);
        if ff == 0 || ff > 8 || !cap.is_power_of_two() || cap > (1 << 24) {
            assert!(!fits);
            assert!(valid.is_none());
        } else {
            let need = valid.expect("valid cap/ff must succeed");
            assert!(need <= isize::MAX as usize);
            assert!(need >= std::mem::size_of::<Header>());
            assert_eq!(fits, need <= len);
        }
    }

    #[kani::proof]
    fn prove_ring_index_mask_and_wrapping_bounds() {
        let cap: u64 = kani::any();
        let ff: u64 = kani::any();
        kani::assume(cap.is_power_of_two() && cap <= (1 << 24));
        kani::assume((1..=8).contains(&ff));

        let cursor: u64 = kani::any();
        let n: u64 = kani::any();
        kani::assume(n <= cap);
        let i: u64 = kani::any();
        kani::assume(i < n);
        let c: u64 = kani::any();
        kani::assume(c < ff);

        let mask = cap - 1;
        let frame_idx = cursor.wrapping_add(i) & mask;
        assert!(frame_idx < cap);

        let slot = frame_idx * ff;
        assert!(slot + c < cap * ff);

        let total = Ring::bytes_for(cap, ff).expect("valid ring size");
        let byte_off = std::mem::size_of::<Header>()
            + ((slot + c) as usize) * std::mem::size_of::<f32>();
        assert!(byte_off + std::mem::size_of::<f32>() <= total);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_ring_read_write_hostile_peer_and_wrap() {
        #[repr(C)]
        struct Backing {
            hdr: Header,
            samples: [f32; 8],
        }

        const CAP: u64 = 4;
        const FF: u64 = 2;

        let init_head: u64 = kani::any();
        let init_tail: u64 = kani::any();
        let mut backing = Backing {
            hdr: Header {
                capacity_frames: CAP,
                frame_floats: FF,
                head: AtomicU64::new(init_head),
                tail: AtomicU64::new(init_tail),
            },
            samples: [0.0f32; 8],
        };
        let len = std::mem::size_of::<Backing>();
        let map = (&mut backing as *mut Backing).cast::<libc::c_void>();

        let prod = Ring::from_map(map, len, CAP, FF, true, false);
        let cons = Ring::from_map(map, len, CAP, FF, false, false);

        assert!(prod.readable() <= CAP);
        assert!(prod.writable() <= CAP);
        assert_eq!(prod.readable() + prod.writable(), CAP);
        assert!(prod.peer_consumed() <= prod.written());

        assert!(cons.readable() <= CAP);
        assert!(cons.writable() <= CAP);
        assert_eq!(cons.readable() + cons.writable(), CAP);

        let in_buf: [f32; 8] = kani::any();
        let in_len: usize = kani::any();
        kani::assume(in_len <= in_buf.len());
        let written = prod.write(&in_buf[..in_len]);
        assert!(written <= CAP);

        let mut out_buf = [0.0f32; 8];
        let out_len: usize = kani::any();
        kani::assume(out_len <= out_buf.len());
        let read = cons.read(&mut out_buf[..out_len]);
        assert!(read <= CAP);
    }
}
