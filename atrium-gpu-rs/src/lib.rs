//! Safe Rust bindings for the Atrium GPU ABI ([`docs/spec/gpu-abi.md`]).
//!
//! Two cdevs are wrapped:
//!   * [`Gpu`]     — `/dev/atrium-gpu0`     — buffer objects, command submission, fences
//!   * [`Display`] — `/dev/atrium-display0` — modesetting, page flip
//!
//! [`Bo`] is a buffer object handle paired with its CPU-visible mmap; it
//! frees the underlying kernel memory on drop. [`Display::bind`] ties a
//! display fd to a gpu fd so subsequent display ioctls can resolve BO
//! handles.
//!
//! Errors are surfaced as [`std::io::Error`] from the syscall layer; no
//! string-only error type. Callers that want richer context wrap with
//! `?` plus their own `Context` types.
//!
//! [`docs/spec/gpu-abi.md`]: ../../docs/spec/gpu-abi.md

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod abi;
pub mod virtio_gpu;
/// Canonical v2 GPU/display ABI binding (ioctl group `'A'`/`'D'`), the surface
/// the from-scratch atrium-gpu-amd driver speaks. See `docs/spec/gpu-abi-reconciliation.md`.
/// The handle-based `'G'` binding above is being migrated onto this.
pub mod amd;

use std::ffi::CString;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::ptr;

use libc::{c_int, c_void, ioctl, mmap, munmap, MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE};

/// Validates a character-device path before passing to `CString`/`open`.
pub(crate) fn valid_cdev_path_bytes(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() < 4096 && !bytes.contains(&0)
}

/// Computes a non-zero page-aligned `mmap` length without `sysconf(-1)` or addition overflow.
pub(crate) fn checked_page_aligned_map_len(size: u64, page: libc::c_long) -> Option<usize> {
    if size == 0 || page <= 0 {
        return None;
    }
    let page_usize = usize::try_from(page).ok()?;
    if !page_usize.is_power_of_two() {
        return None;
    }
    let size_usize = usize::try_from(size).ok()?;
    size_usize
        .checked_add(page_usize - 1)
        .map(|aligned| aligned & !(page_usize - 1))
}

/// Ensures an ioctl-returned mmap cookie fits non-negatively in `libc::off_t`.
pub(crate) fn checked_mmap_offset(mmap_offset: u64) -> Option<libc::off_t> {
    libc::off_t::try_from(mmap_offset).ok().filter(|&o| o >= 0)
}

fn open_rdwr(path: &str) -> io::Result<RawFd> {
    if !valid_cdev_path_bytes(path.as_bytes()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid device path"));
    }
    let cpath = CString::new(path)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid device path"))?;
    // SAFETY: `cpath` is a valid NUL-terminated path string.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

fn rc<T>(rc: c_int, ok: T) -> io::Result<T> {
    if rc == 0 {
        Ok(ok)
    } else {
        Err(io::Error::last_os_error())
    }
}

// -------------------------------------------------------------------------
// Gpu
// -------------------------------------------------------------------------

pub struct Gpu {
    fd: RawFd,
}

/// One backend descriptor returned by `Gpu::backends`. The
/// `(vendor_id, generation_id)` pair is a stable key suitable for
/// atrium-pkg's shader-precompile cache; `name` is the kebab-case
/// human-readable identifier (e.g. `"atrium-gpu-v1"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    pub vendor_id:     u32,
    pub generation_id: u32,
    pub name:          String,
    pub feature_flags: u32,
}

impl Gpu {
    pub fn open() -> io::Result<Self> {
        Ok(Self { fd: open_rdwr("/dev/atrium-gpu0")? })
    }

    pub fn caps(&self) -> io::Result<abi::atrium_gpu_caps> {
        let mut c = abi::atrium_gpu_caps::default();
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut c` is a valid `atrium_gpu_caps` out-struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_CAPS, &mut c) };
        rc(r, c)
    }

    pub fn family(&self) -> io::Result<String> {
        let c = self.caps()?;
        // SAFETY: `c.family` is a `[c_char; 64]` array of initialized bytes; viewing as `[u8; 64]` is valid.
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(c.family.as_ptr() as *const u8, c.family.len())
        };
        let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[..nul]).into_owned())
    }

    /// Enumerate the (vendor_id, generation_id, name) backend
    /// descriptors this kmod can target. Used by atrium-pkg at
    /// install time to compile shaders for every locally-installed
    /// backend; used by atrium-vk-icd at runtime to pick the right
    /// precompiled blob from a package's shader cache.
    ///
    /// Two-phase under the hood: a probe call learns `count_out`,
    /// then a single fill call returns the backends.
    pub fn backends(&self) -> io::Result<Vec<Backend>> {
        // Phase 1: probe.
        let mut q = abi::atrium_gpu_list_backends {
            count_in: 0,
            count_out: 0,
            backends_ptr: 0,
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut q` is a valid `atrium_gpu_list_backends` probe struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_LIST_BACKENDS, &mut q) };
        rc(r, ())?;
        let n = q.count_out as usize;
        if n == 0 { return Ok(Vec::new()); }

        // Phase 2: fill.
        let mut buf: Vec<abi::atrium_gpu_backend_info> =
            vec![abi::atrium_gpu_backend_info::default(); n];
        q.count_in     = n as u32;
        q.backends_ptr = buf.as_mut_ptr() as u64;
        // SAFETY: `buf` has capacity `n == q.count_in` and stays alive for the duration of the ioctl.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_LIST_BACKENDS, &mut q) };
        rc(r, ())?;

        Ok(buf.iter().map(|b| {
            // SAFETY: `b.name` is a `[c_char; 32]` array of initialized bytes; viewing as `[u8; 32]` is valid.
            let bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(b.name.as_ptr() as *const u8, b.name.len())
            };
            let nul = bytes.iter().position(|&x| x == 0).unwrap_or(bytes.len());
            Backend {
                vendor_id:     b.vendor_id,
                generation_id: b.generation_id,
                name:          String::from_utf8_lossy(&bytes[..nul]).into_owned(),
                feature_flags: b.feature_flags,
            }
        }).collect())
    }

    /// Mint a 32-byte unforgeable token for `bo`. The caller sends the
    /// token to a peer (typically over an aqueduct-gpu protocol socket
    /// in a different Portcullis jail); the peer presents it to
    /// [`Gpu::import_region`] to register its own ref on the same BO.
    ///
    /// The minter's `Bo` continues to own the BO; the token-holder's
    /// ref is independent. The BO is freed when *all* refs are
    /// dropped, so the minter can hand out tokens and exit without
    /// breaking the importer.
    ///
    /// See `docs/spec/aqueduct-gpu.md` (token model) and
    /// `atrium_gpu.h` (wire details).
    pub fn mint_token(&self, bo: &Bo<'_>) -> io::Result<[u8; abi::ATRIUM_GPU_TOKEN_LEN]> {
        let mut m = abi::atrium_gpu_mint_token {
            handle: bo.handle,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut m` is a valid `atrium_gpu_mint_token` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_MINT_TOKEN, &mut m) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(m.token)
    }

    /// Resolve a token (received out-of-band from the minter) into a
    /// `Bo` owned by this fd. The kmod bumps the BO's refcount;
    /// dropping the returned `Bo` calls `IOC_FREE` to drop this fd's
    /// ref (the underlying BO survives if other fds still hold it).
    pub fn import_region(
        &self, token: &[u8; abi::ATRIUM_GPU_TOKEN_LEN],
    ) -> io::Result<Bo<'_>> {
        let mut i = abi::atrium_gpu_import_region {
            token: *token,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut i` is a valid `atrium_gpu_import_region` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_IMPORT_REGION, &mut i) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `sysconf(_SC_PAGE_SIZE)` has no preconditions or pointer arguments.
        let page = unsafe { libc::sysconf(libc::_SC_PAGE_SIZE) };
        let Some(map_len) = checked_page_aligned_map_len(i.size, page) else {
            // SAFETY: best-effort release of the handle imported above on invalid size.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &i.handle) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid imported BO map length"));
        };
        let Some(mmap_off) = checked_mmap_offset(i.mmap_offset) else {
            // SAFETY: best-effort release of the handle imported above on invalid offset.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &i.handle) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid imported BO mmap offset"));
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `mmap_off` / `map_len` came from `IMPORT_REGION` and were validated.
        let p = unsafe {
            mmap(
                ptr::null_mut(),
                map_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                self.fd,
                mmap_off,
            )
        };
        if p == MAP_FAILED {
            let e = io::Error::last_os_error();
            // SAFETY: best-effort release of the handle imported above on `mmap` failure.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &i.handle) };
            return Err(e);
        }
        Ok(Bo {
            gpu: self,
            handle: i.handle,
            map: p as *mut u8,
            map_len,
        })
    }

    /// Allocate a buffer object. The returned [`Bo`] owns the BO and
    /// frees it on drop.
    pub fn alloc(&self, size: u64, flags: u32) -> io::Result<Bo<'_>> {
        let mut a = abi::atrium_gpu_alloc {
            size,
            flags,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut a` is a valid `atrium_gpu_alloc` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_ALLOC, &mut a) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }

        // Round up to page granularity to match kernel's allocation, so
        // mmap covers the full region the kernel sees.
        // SAFETY: `sysconf(_SC_PAGE_SIZE)` has no preconditions or pointer arguments.
        let page = unsafe { libc::sysconf(libc::_SC_PAGE_SIZE) };
        let Some(map_len) = checked_page_aligned_map_len(size, page) else {
            // SAFETY: best-effort release of the handle allocated above on invalid size.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &a.handle) };
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid BO map length"));
        };
        let Some(mmap_off) = checked_mmap_offset(a.mmap_offset) else {
            // SAFETY: best-effort release of the handle allocated above on invalid offset.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &a.handle) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid BO mmap offset"));
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `mmap_off` / `map_len` came from `ALLOC` and were validated.
        let p = unsafe {
            mmap(
                ptr::null_mut(),
                map_len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                self.fd,
                mmap_off,
            )
        };
        if p == MAP_FAILED {
            let e = io::Error::last_os_error();
            // Best-effort free of the BO; caller can't recover it.
            // SAFETY: best-effort release of the handle allocated above on `mmap` failure.
            unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FREE, &a.handle) };
            return Err(e);
        }

        Ok(Bo {
            gpu: self,
            handle: a.handle,
            map: p as *mut u8,
            map_len,
        })
    }

    /// Submit pre-encoded engine bytes from `cmd` (a BO range). v0.1 is
    /// synchronous: the returned fence has already retired.
    pub fn submit(&self, cmd: &Bo<'_>, offset: u64, size: u64) -> io::Result<u64> {
        let mut s = abi::atrium_gpu_submit {
            cmd_handle: cmd.handle,
            cmd_offset: offset,
            cmd_size: size,
            engine: abi::FRESCO_ENGINE_GRAPHICS,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut s` is a valid `atrium_gpu_submit` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_SUBMIT, &mut s) };
        rc(r, s.fence_out)
    }

    pub fn fence_query(&self, engine: u32) -> io::Result<u64> {
        let mut q = abi::atrium_gpu_fence_query { engine, ..Default::default() };
        // SAFETY: `self.fd` is an open GPU cdev fd and `&mut q` is a valid `atrium_gpu_fence_query` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_GPU_IOC_FENCE_QUERY, &mut q) };
        rc(r, q.latest_retired)
    }
}

impl AsRawFd for Gpu {
    fn as_raw_fd(&self) -> RawFd { self.fd }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned exclusively by `Gpu` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

// -------------------------------------------------------------------------
// Bo
// -------------------------------------------------------------------------

pub struct Bo<'a> {
    gpu: &'a Gpu,
    handle: u32,
    map: *mut u8,
    map_len: usize,
}

impl<'a> Bo<'a> {
    pub fn handle(&self) -> u32 { self.handle }
    pub fn len(&self) -> usize { self.map_len }
    pub fn is_empty(&self) -> bool { self.map_len == 0 }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.map` is a valid shared `mmap` region of `self.map_len` bytes until `Drop`.
        unsafe { std::slice::from_raw_parts(self.map, self.map_len) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.map` is a valid writable shared `mmap` region of `self.map_len` bytes and `&mut self` prevents aliasing.
        unsafe { std::slice::from_raw_parts_mut(self.map, self.map_len) }
    }

    /// Reinterpret the BO as a slice of `T`. Caller asserts alignment +
    /// size are sane for the layout.
    pub fn as_mut_typed<T>(&mut self) -> &mut [T] {
        let n = self.map_len / std::mem::size_of::<T>();
        // SAFETY: `self.map` is page-aligned (`mmap`) and covers `self.map_len >= n * size_of::<T>()` writable bytes; `&mut self` ensures exclusivity.
        unsafe { std::slice::from_raw_parts_mut(self.map as *mut T, n) }
    }
}

impl<'a> Drop for Bo<'a> {
    fn drop(&mut self) {
        // SAFETY: `self.map` / `self.map_len` came from `mmap`, and `self.handle` is owned on `self.gpu.fd`.
        unsafe {
            munmap(self.map as *mut c_void, self.map_len);
            ioctl(self.gpu.fd, abi::ATRIUM_GPU_IOC_FREE, &self.handle);
        }
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn gpu_open_and_mmap_bounds_never_panic_or_wrap() {
        assert!(!valid_cdev_path_bytes(b""));
        assert!(!valid_cdev_path_bytes(b"/dev/atrium\x00gpu"));
        assert!(!valid_cdev_path_bytes(&[b'a'; 4096]));
        assert!(valid_cdev_path_bytes(b"/dev/atrium-gpu0"));
        assert_eq!(open_rdwr("bad\0path").unwrap_err().kind(), io::ErrorKind::InvalidInput);

        assert_eq!(checked_page_aligned_map_len(4096, -1), None);
        assert_eq!(checked_page_aligned_map_len(0, 4096), None);
        assert_eq!(checked_page_aligned_map_len(1, 4096), Some(4096));
        assert_eq!(checked_page_aligned_map_len(4097, 4096), Some(8192));
        assert_eq!(checked_page_aligned_map_len(u64::MAX, 4096), None);
        assert_eq!(checked_page_aligned_map_len(1024, 3000), None);

        assert_eq!(checked_mmap_offset(0), Some(0));
        assert_eq!(checked_mmap_offset(u64::MAX), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_cdev_path_bytes_nul_free_and_bounded() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if valid_cdev_path_bytes(slice) {
            assert!(!slice.is_empty());
            let mut i = 0;
            while i < slice.len() {
                assert!(slice[i] != 0);
                i += 1;
            }
        }
    }

    #[kani::proof]
    fn prove_checked_page_aligned_map_len_aligned_and_ge_size() {
        let size: u64 = kani::any();
        let page: libc::c_long = kani::any();
        kani::assume(page == -1 || page == 0 || page == 4096 || page == 16384 || page == 3000);
        if let Some(aligned) = checked_page_aligned_map_len(size, page) {
            let p = page as usize;
            assert!(size > 0 && page > 0 && p.is_power_of_two());
            assert!(aligned >= size as usize);
            assert_eq!(aligned & (p - 1), 0);
        }
    }

    #[kani::proof]
    fn prove_checked_mmap_offset_nonnegative() {
        let cookie: u64 = kani::any();
        match checked_mmap_offset(cookie) {
            Some(off) => {
                assert!(off >= 0);
                assert_eq!(off as u64, cookie);
            }
            None => {
                assert!(cookie > libc::off_t::MAX as u64);
            }
        }
    }
}

// -------------------------------------------------------------------------
// Display
// -------------------------------------------------------------------------

pub struct Display {
    fd: RawFd,
}

#[derive(Debug, Clone)]
pub struct Connector {
    pub id: u32,
    pub kind: u16,
    pub flags: u16,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub flags: u16,
}

impl Display {
    pub fn open() -> io::Result<Self> {
        Ok(Self { fd: open_rdwr("/dev/atrium-display0")? })
    }

    /// Bind a Gpu cdev fd so subsequent ioctls can resolve BO handles.
    pub fn bind(&self, gpu: &Gpu) -> io::Result<()> {
        let mut b = abi::atrium_display_bind_gpu { gpu_fd: gpu.as_raw_fd(), _pad0: 0 };
        // SAFETY: `self.fd` is an open display cdev fd and `&mut b` is a valid `atrium_display_bind_gpu` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_BIND_GPU, &mut b) };
        rc(r, ())
    }

    pub fn connectors(&self) -> io::Result<Vec<Connector>> {
        let mut probe = abi::atrium_display_enum::default();
        // SAFETY: `self.fd` is an open display cdev fd and `&mut probe` is a valid `atrium_display_enum` probe struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_ENUM_CONNECTORS, &mut probe) };
        if r != 0 { return Err(io::Error::last_os_error()); }

        let n = probe.count_out as usize;
        let mut buf: Vec<abi::atrium_display_connector> =
            vec![Default::default(); n.max(1)];
        let mut q = abi::atrium_display_enum {
            count_in: n as u32,
            count_out: 0,
            connectors_ptr: buf.as_mut_ptr() as u64,
        };
        // SAFETY: `buf` has capacity `>= q.count_in` and stays alive for the duration of the ioctl.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_ENUM_CONNECTORS, &mut q) };
        if r != 0 { return Err(io::Error::last_os_error()); }

        Ok(buf.into_iter().take(q.count_out as usize).map(|c| Connector {
            id: c.id, kind: c.r#type, flags: c.flags,
        }).collect())
    }

    pub fn preferred_mode(&self, connector_id: u32) -> io::Result<Mode> {
        let mut m = abi::atrium_display_mode::default();
        let mut q = abi::atrium_display_modes_query {
            connector_id,
            count_in: 1,
            modes_ptr: &mut m as *mut _ as u64,
            ..Default::default()
        };
        // SAFETY: `m` stays alive for the ioctl and `q.count_in == 1` matches the single `atrium_display_mode` slot.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_MODES, &mut q) };
        if r != 0 { return Err(io::Error::last_os_error()); }
        Ok(Mode {
            width: m.width, height: m.height,
            refresh_mhz: m.refresh_mhz, flags: m.flags,
        })
    }

    pub fn set_mode(&self, connector_id: u32, scanout: &Bo<'_>, m: Mode) -> io::Result<()> {
        let mut s = abi::atrium_display_set_mode {
            connector_id,
            scanout_handle: scanout.handle,
            mode: abi::atrium_display_mode {
                width: m.width, height: m.height,
                refresh_mhz: m.refresh_mhz, flags: m.flags,
                ..Default::default()
            },
        };
        // SAFETY: `self.fd` is an open display cdev fd and `&mut s` is a valid `atrium_display_set_mode` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_SET_MODE, &mut s) };
        rc(r, ())
    }

    pub fn page_flip(&self, connector_id: u32, scanout: &Bo<'_>) -> io::Result<()> {
        let mut p = abi::atrium_display_page_flip {
            connector_id,
            scanout_handle: scanout.handle,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display cdev fd and `&mut p` is a valid `atrium_display_page_flip` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_PAGE_FLIP, &mut p) };
        rc(r, ())
    }

    /// Vsync-aligned (queued) page-flip. Returns immediately after the
    /// kmod validates + auto-promotes the BO; the actual scanout
    /// rebind + flush happens in a kthread at the connector's next
    /// vblank tick. `flip_id` lets userspace tag the request — if a
    /// second queued flip arrives before the first fires, the newer
    /// one wins (single-deep queue, DRM atomic-modeset style).
    ///
    /// Compared to the call pattern of `page_flip` + `wait_vblank`:
    ///
    /// ```text
    /// // immediate-flip path:
    /// render(frame_n);
    /// page_flip(...);         // synchronous SET_SCANOUT + FLUSH
    /// wait_vblank(conn);      // block to pace next frame
    /// render(frame_n + 1);
    ///
    /// // queued-flip path:
    /// render(frame_n);
    /// page_flip_queued(..., flip_id_n);  // returns immediately
    /// render(frame_n + 1);    // overlaps with vblank wait
    /// wait_vblank(conn);
    /// ```
    ///
    /// See `docs/spec/aqueduct-gpu.md` §6.5.5.c.
    pub fn page_flip_queued(
        &self,
        connector_id: u32,
        scanout: &Bo<'_>,
        flip_id: u64,
    ) -> io::Result<()> {
        let mut p = abi::atrium_display_page_flip {
            connector_id,
            scanout_handle: scanout.handle,
            flip_id,
            flags: abi::ATRIUM_PAGE_FLIP_QUEUE_VBLANK,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display cdev fd and `&mut p` is a valid `atrium_display_page_flip` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_PAGE_FLIP, &mut p) };
        rc(r, ())
    }

    /// Block until the next vblank tick for `connector_id`. Returns
    /// the kmod's sequence counter after the wait. Callers can
    /// detect missed vblanks by comparing successive `seq` values
    /// (a gap > 1 means a frame slot was skipped).
    ///
    /// Today's kmod emulates vblank with a `callout` at the
    /// connector's mode refresh interval (set_mode-time). When D5+
    /// native drivers land, the source becomes a real GPU IRQ; the
    /// userspace ABI is unchanged.
    pub fn wait_vblank(&self, connector_id: u32) -> io::Result<u64> {
        let mut w = abi::atrium_display_wait_vblank {
            connector_id,
            _pad0: 0,
            seq: 0,
        };
        // SAFETY: `self.fd` is an open display cdev fd and `&mut w` is a valid `atrium_display_wait_vblank` struct.
        let r = unsafe { ioctl(self.fd, abi::ATRIUM_DISPLAY_IOC_WAIT_VBLANK, &mut w) };
        rc(r, w.seq)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned exclusively by `Display` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}
