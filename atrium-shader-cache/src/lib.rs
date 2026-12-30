//! Bounded, SHA-256-keyed, symlink-safe on-disk byte cache for compiled shaders.
//!
//! Designed to be shared by both `aqueduct-gpu-host` and minimal jailed GPU
//! executors without pulling in Vulkan or shader compiler crates.
//!
//! Security invariants:
//! - Every directory and entry open uses `O_NOFOLLOW | O_CLOEXEC` (with
//!   `O_DIRECTORY` for cache roots and `O_NONBLOCK` for entry reads so a FIFO
//!   cannot block the executor) and `fstat` verification — zero TOCTOU
//!   `symlink_metadata` → `File::open` windows.
//! - Pre-opened cache directory descriptors (`adopt_dirfd`) are validated to be
//!   directories with no world permissions (`mode & 0o007 == 0`), no sticky or
//!   setuid bits (`mode & 0o5000 == 0`), and owner/group matching the executor's
//!   effective identity (`0700` owned by `euid`, or `0770`/`02770` matching `egid`).
//! - Jailed executors call [`ByteDiskCache::disable_path_fallback`] so a missing
//!   or rejected `dirfd` fails closed to memory-only mode and never falls back
//!   to `/tmp` or any path-based cache.
//! - Disk writes create `0600` temp files with `O_CREAT | O_EXCL | O_NOFOLLOW |
//!   O_CLOEXEC` and atomically publish them via `renameat`, enforcing bounded
//!   entry size and bounded directory occupancy (failing closed on `readdir`
//!   errors).

#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimum age in seconds before an orphaned `tmp.*.bin` file is opportunistically unlinked.
const STALE_TMP_AGE_SECS: u64 = 60;
/// Maximum number of active `tmp.*.bin` files tolerated before failing closed on new stores.
const MAX_ACTIVE_TMP_FILES: usize = 64;

/// Snapshot of shader cache activity counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Lookups served from the in-memory layer.
    pub mem_hits: u64,
    /// Lookups served from disk and accepted by validation.
    pub disk_hits: u64,
    /// Lookups that did not return a valid cached entry (includes rejects and disabled cache).
    pub misses: u64,
    /// Shader compilations recorded by the caller.
    pub compiles: u64,
    /// Entries successfully written and atomically renamed onto disk.
    pub stores: u64,
    /// On-disk entries rejected due to symlink/type/size/IO/validation errors.
    pub rejects: u64,
}

/// Errors returned when validating or adopting a pre-opened cache directory descriptor.
#[derive(Debug)]
pub enum CacheError {
    /// Descriptor is negative or `fstat`/`fcntl` failed.
    InvalidFd(io::Error),
    /// Descriptor does not refer to a directory (`!S_ISDIR`).
    NotADirectory,
    /// Directory permissions allow world access (`mode & 0o007 != 0`), sticky (`0o1000`),
    /// setuid (`0o4000`), or belong to an unauthorized owner/group.
    InsecurePermissions {
        /// Raw `st_mode` value (widened to `u32` across Unix platforms).
        mode: u32,
        /// Directory owner uid.
        uid: u32,
        /// Directory group gid.
        gid: u32,
    },
    /// A directory descriptor was already initialized or adopted for this cache instance.
    AlreadyInitialized,
    /// Unsupported on non-Unix platforms.
    UnsupportedPlatform,
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFd(e) => write!(f, "invalid cache directory descriptor: {e}"),
            Self::NotADirectory => write!(f, "cache descriptor is not a directory"),
            Self::InsecurePermissions { mode, uid, gid } => write!(
                f,
                "insecure cache directory permissions (mode={:#o}, uid={uid}, gid={gid})",
                mode & 0o7777
            ),
            Self::AlreadyInitialized => write!(f, "cache directory descriptor already initialized"),
            Self::UnsupportedPlatform => {
                write!(f, "pre-opened cache dirfd is not supported on this platform")
            }
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidFd(e) => Some(e),
            _ => None,
        }
    }
}

/// Outcome of reading a single cache entry from a directory descriptor.
#[cfg(unix)]
enum DiskRead {
    Found(Vec<u8>),
    Missing,
    Rejected,
}

/// Reset thread-local `errno` to `0` so `libc::readdir` returning `NULL` can
/// distinguish EOF (`errno == 0`) from an actual I/O or descriptor error.
#[cfg(unix)]
fn clear_errno() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `libc::__errno_location` returns a valid thread-local mutable pointer to `errno`.
        unsafe {
            *libc::__errno_location() = 0;
        }
    }
    #[cfg(any(
        target_os = "freebsd",
        target_os = "macos",
        target_os = "ios",
        target_os = "dragonfly",
    ))]
    {
        // SAFETY: `libc::__error` returns a valid thread-local mutable pointer to `errno`.
        unsafe {
            *libc::__error() = 0;
        }
    }
    #[cfg(target_os = "openbsd")]
    {
        // SAFETY: `libc::__errno` returns a valid thread-local mutable pointer to `errno`.
        unsafe {
            *libc::__errno() = 0;
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "macos",
        target_os = "ios",
        target_os = "dragonfly",
        target_os = "openbsd",
    )))]
    compile_error!("clear_errno: unsupported unix target");
}

/// Bounded SHA-256-keyed in-memory and on-disk byte cache.
pub struct ByteDiskCache {
    env_dir_var: &'static str,
    env_disable_var: &'static str,
    default_dir: &'static str,
    version_tag: &'static [u8],
    max_mem_entries: usize,
    max_disk_entries: usize,
    max_entry_bytes: usize,
    mem: Mutex<HashMap<[u8; 32], Vec<u8>>>,
    #[cfg(unix)]
    dirfd: OnceLock<OwnedFd>,
    path_fallback_disabled: AtomicBool,
    mem_hits: AtomicU64,
    disk_hits: AtomicU64,
    misses: AtomicU64,
    compiles: AtomicU64,
    stores: AtomicU64,
    rejects: AtomicU64,
}

impl ByteDiskCache {
    /// Construct a new cache configuration (does not touch the filesystem until
    /// [`Self::init_dirfd`], [`Self::lookup_bytes`], [`Self::lookup_validated`],
    /// or [`Self::store_bytes`]).
    ///
    /// Pass `max_mem_entries = 0` when the caller keeps its own decoded in-memory
    /// cache and wants to avoid storing a duplicate raw byte copy.
    pub fn new(
        env_dir_var: &'static str,
        env_disable_var: &'static str,
        default_dir: &'static str,
        version_tag: &'static [u8],
        max_mem_entries: usize,
        max_disk_entries: usize,
        max_entry_bytes: usize,
    ) -> Self {
        Self {
            env_dir_var,
            env_disable_var,
            default_dir,
            version_tag,
            max_mem_entries,
            max_disk_entries,
            max_entry_bytes,
            mem: Mutex::new(HashMap::new()),
            #[cfg(unix)]
            dirfd: OnceLock::new(),
            path_fallback_disabled: AtomicBool::new(false),
            mem_hits: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            compiles: AtomicU64::new(0),
            stores: AtomicU64::new(0),
            rejects: AtomicU64::new(0),
        }
    }

    /// Encode a 32-byte digest key as lowercase hexadecimal.
    pub fn hex_key(key: &[u8; 32]) -> String {
        let mut s = String::with_capacity(64);
        for b in key {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    /// Derive a domain-separated SHA-256 cache key for `kind_tag` and ordered byte slices.
    pub fn compute_key(&self, kind_tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(self.version_tag);
        h.update((kind_tag.len() as u64).to_le_bytes());
        h.update(kind_tag);
        for p in parts {
            h.update((p.len() as u64).to_le_bytes());
            h.update(p);
        }
        h.finalize().into()
    }

    /// True if caching is disabled via environment variable (`== "1"`).
    pub fn is_disabled(&self) -> bool {
        std::env::var_os(self.env_disable_var).is_some_and(|v| v == "1")
    }

    /// Configured cache directory path from the environment variable or default.
    pub fn cache_dir(&self) -> PathBuf {
        if let Some(p) = std::env::var_os(self.env_dir_var) {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        PathBuf::from(self.default_dir)
    }

    /// Disable path-based cache fallback so this cache uses ONLY an adopted `dirfd`
    /// (failing closed to memory-only when no `dirfd` is adopted).
    pub fn disable_path_fallback(&self) {
        self.path_fallback_disabled.store(true, Ordering::Release);
    }

    /// True if path-based cache fallback has been disabled.
    pub fn path_fallback_disabled(&self) -> bool {
        self.path_fallback_disabled.load(Ordering::Acquire)
    }

    /// True if a pre-opened cache directory descriptor is currently active.
    #[cfg(unix)]
    pub fn has_dirfd(&self) -> bool {
        self.dirfd.get().is_some()
    }

    /// Validate that `fd` is an open directory descriptor with safe non-world permissions
    /// matching this process's effective uid (`0700`) or effective gid (`0770`/`02770`).
    #[cfg(unix)]
    pub fn validate_dirfd(fd: RawFd) -> Result<(), CacheError> {
        if fd < 0 {
            return Err(CacheError::InvalidFd(io::Error::from_raw_os_error(
                libc::EBADF,
            )));
        }
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` points to writable `libc::stat`; `fstat` validates `fd` in the kernel.
        if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
            return Err(CacheError::InvalidFd(io::Error::last_os_error()));
        }
        // SAFETY: `fstat` returned 0, so `st` is fully initialized.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(CacheError::NotADirectory);
        }
        // `mode_t` is `u16` on FreeBSD and `u32` on Linux.
        #[allow(clippy::useless_conversion)]
        let mode = u32::from(st.st_mode);
        // Never allow world access (0o007), sticky bit (0o1000), or setuid (0o4000)
        // on a cache directory; retain setgid (0o2000, e.g. 02770) for group sharing.
        if (mode & 0o5007) != 0 {
            return Err(CacheError::InsecurePermissions {
                mode,
                uid: st.st_uid,
                gid: st.st_gid,
            });
        }
        // SAFETY: `geteuid` and `getegid` have no failure modes or preconditions.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if !Self::dirfd_owner_group_authorized(mode, st.st_uid, st.st_gid, euid, egid) {
            return Err(CacheError::InsecurePermissions {
                mode,
                uid: st.st_uid,
                gid: st.st_gid,
            });
        }
        Ok(())
    }

    /// Check owner/group authorization for a validated cache directory mode.
    ///
    /// - `0700` (no group bits): must be owned by `euid`.
    /// - `0770` / `02770` (group bits set): must match `egid` AND be owned by
    ///   `euid`, `root` (`0`), or the dedicated service account matching `egid`
    ///   (e.g., broker `_aqueduct-gpu` `65014:65014` -> executor `_aqueduct-gpu-app`
    ///   `65015:65014`), rejecting directories owned by unrelated UIDs in the group.
    #[cfg(unix)]
    fn dirfd_owner_group_authorized(
        mode: u32,
        uid: u32,
        gid: u32,
        euid: u32,
        egid: u32,
    ) -> bool {
        if (mode & 0o070) == 0 {
            uid == euid
        } else {
            gid == egid && (uid == euid || uid == 0 || uid == egid)
        }
    }

    /// Adopt an already-owned pre-opened cache directory descriptor (for example
    /// fd 4 handed by the broker and wrapped once at process startup).
    ///
    /// Ownership contract: takes ownership of `fd`. On `Ok(())`, sets `FD_CLOEXEC`
    /// and stores `fd` for the lifetime of this cache. On any `Err(_)`, `fd` is
    /// dropped and closed automatically.
    #[cfg(unix)]
    pub fn adopt_owned_dirfd(&self, fd: OwnedFd) -> Result<(), CacheError> {
        if self.dirfd.get().is_some() {
            return Err(CacheError::AlreadyInitialized);
        }
        Self::validate_dirfd(fd.as_raw_fd())?;
        // SAFETY: `fd` is an open, owned descriptor just verified by `fstat` in `validate_dirfd`.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(CacheError::InvalidFd(io::Error::last_os_error()));
        }
        self.dirfd
            .set(fd)
            .map_err(|_| CacheError::AlreadyInitialized)
    }

    /// Unsupported stub for non-Unix platforms.
    #[cfg(not(unix))]
    pub fn adopt_owned_dirfd(&self, _fd: i32) -> Result<(), CacheError> {
        Err(CacheError::UnsupportedPlatform)
    }

    /// Adopt a pre-opened cache directory descriptor by borrowing `fd` and
    /// atomically duplicating it with `F_DUPFD_CLOEXEC`.
    ///
    /// Ownership contract: borrows `fd` without mutating, closing, or taking
    /// ownership of it (on either `Ok(())` or `Err(_)`). The cache stores only
    /// its own private duplicated descriptor with `FD_CLOEXEC` set.
    #[cfg(unix)]
    pub fn adopt_dirfd(&self, fd: RawFd) -> Result<(), CacheError> {
        if self.dirfd.get().is_some() {
            return Err(CacheError::AlreadyInitialized);
        }
        Self::validate_dirfd(fd)?;
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` validates and duplicates `fd` without mutating
        // or closing it, returning `-1` or a brand-new uniquely owned descriptor `>= 3`
        // with `FD_CLOEXEC` atomically set.
        let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3 as libc::c_int) };
        if dup_fd < 0 {
            return Err(CacheError::InvalidFd(io::Error::last_os_error()));
        }
        // SAFETY: `dup_fd >= 3` was just created by `F_DUPFD_CLOEXEC` and has no other owner.
        let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
        self.dirfd
            .set(owned)
            .map_err(|_| CacheError::AlreadyInitialized)
    }

    /// Unsupported stub for non-Unix platforms.
    #[cfg(not(unix))]
    pub fn adopt_dirfd(&self, _fd: i32) -> Result<(), CacheError> {
        Err(CacheError::UnsupportedPlatform)
    }

    /// Open `dir` with `O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW` and validate
    /// its ownership and permissions, returning an owned descriptor.
    #[cfg(unix)]
    fn open_dirfd_owned(dir: &Path, create: bool) -> Option<OwnedFd> {
        if create {
            let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
        }
        let c_path = CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c_path` is a NUL-terminated path; opened with `O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW`.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` was just returned by `open` and is uniquely owned here.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        Self::validate_dirfd(owned.as_raw_fd()).ok()?;
        Some(owned)
    }

    /// Open (creating `0700` if needed) `dir` with `O_RDONLY | O_DIRECTORY | O_CLOEXEC |
    /// O_NOFOLLOW` and validate its permissions. Caller owns the returned raw fd.
    #[cfg(unix)]
    pub fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
        use std::os::unix::io::IntoRawFd;
        Self::open_dirfd_owned(dir, true).map(IntoRawFd::into_raw_fd)
    }

    /// Pre-open the configured cache directory before entering capability mode.
    ///
    /// Returns the active `dirfd` if one was already adopted or successfully opened,
    /// or `None` if caching is disabled, path fallback is disabled, or opening/validation failed.
    #[cfg(unix)]
    pub fn init_dirfd(&self) -> Option<RawFd> {
        if self.is_disabled() {
            return None;
        }
        if let Some(fd) = self.dirfd.get() {
            return Some(fd.as_raw_fd());
        }
        if self.path_fallback_disabled() {
            return None;
        }
        let owned = Self::open_dirfd_owned(&self.cache_dir(), true)?;
        let _ = self.dirfd.set(owned);
        self.dirfd.get().map(AsRawFd::as_raw_fd)
    }

    /// Unsupported stub for non-Unix platforms.
    #[cfg(not(unix))]
    pub fn init_dirfd(&self) -> Option<i32> {
        None
    }

    fn insert_mem(&self, key: [u8; 32], bytes: Vec<u8>) {
        if self.max_mem_entries == 0 {
            return;
        }
        if let Ok(mut guard) = self.mem.lock() {
            if guard.len() >= self.max_mem_entries && !guard.contains_key(&key) {
                guard.clear();
            }
            guard.insert(key, bytes);
        }
    }

    fn lookup_mem_validated<T>(
        &self,
        key: &[u8; 32],
        decode: &mut Option<impl FnOnce(&[u8]) -> Option<T>>,
    ) -> Option<Option<T>> {
        if self.max_mem_entries == 0 {
            return None;
        }
        let cached = self
            .mem
            .lock()
            .ok()
            .and_then(|guard| guard.get(key).cloned())?;
        let decoder = decode.take()?;
        if let Some(val) = decoder(&cached) {
            self.mem_hits.fetch_add(1, Ordering::Relaxed);
            Some(Some(val))
        } else {
            self.evict_mem(key);
            self.rejects.fetch_add(1, Ordering::Relaxed);
            self.misses.fetch_add(1, Ordering::Relaxed);
            Some(None)
        }
    }

    #[cfg(unix)]
    fn read_dirfd_raw(&self, dirfd: RawFd, key: &[u8; 32]) -> DiskRead {
        let Ok(c_name) = CString::new(format!("{}.bin", Self::hex_key(key))) else {
            return DiskRead::Rejected;
        };
        // SAFETY: `c_name` is a single-component NUL-terminated filename inside `dirfd`.
        // `O_NONBLOCK` ensures opening a FIFO never blocks before `fstat` rejects `!S_IFREG`.
        let fd = unsafe {
            libc::openat(
                dirfd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            // On Linux `O_NOFOLLOW` on a symlink returns `ELOOP`; on FreeBSD it returns `EMLINK`.
            // Treat `ENOENT` as a normal miss and any other error as a rejection.
            return if io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                DiskRead::Missing
            } else {
                DiskRead::Rejected
            };
        }
        // SAFETY: `fd` was just returned by `openat` and is uniquely owned by `file`.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `file` holds a valid fd and `st` points to writable `libc::stat`.
        if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return DiskRead::Rejected;
        }
        // SAFETY: `fstat` succeeded, initializing `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return DiskRead::Rejected;
        }
        let Ok(sz) = usize::try_from(st.st_size) else {
            return DiskRead::Rejected;
        };
        if sz == 0 || sz > self.max_entry_bytes {
            return DiskRead::Rejected;
        }
        let mut buf = Vec::with_capacity(sz.min(self.max_entry_bytes));
        if (&mut file)
            .take((self.max_entry_bytes as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .is_err()
        {
            return DiskRead::Rejected;
        }
        if buf.is_empty() || buf.len() > self.max_entry_bytes {
            return DiskRead::Rejected;
        }
        DiskRead::Found(buf)
    }

    #[cfg(unix)]
    fn lookup_dirfd_disk_validated<T>(
        &self,
        dirfd: RawFd,
        key: &[u8; 32],
        decode: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        match self.read_dirfd_raw(dirfd, key) {
            DiskRead::Missing => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            DiskRead::Rejected => {
                self.rejects.fetch_add(1, Ordering::Relaxed);
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            DiskRead::Found(buf) => match decode(&buf) {
                Some(val) => {
                    if self.max_mem_entries > 0 {
                        self.insert_mem(*key, buf);
                    }
                    self.disk_hits.fetch_add(1, Ordering::Relaxed);
                    Some(val)
                }
                None => {
                    self.rejects.fetch_add(1, Ordering::Relaxed);
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            },
        }
    }

    /// Lookup and validate an entry via a pre-opened `dirfd` using `openat(..., O_NOFOLLOW | O_CLOEXEC)`.
    ///
    /// Increments `disk_hits` ONLY when `decode` returns `Some`. Any symlink, type/size error,
    /// or `decode` returning `None` increments `rejects` and `misses`.
    #[cfg(unix)]
    pub fn lookup_dirfd_validated<T>(
        &self,
        dirfd: RawFd,
        key: &[u8; 32],
        decode: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        let mut decode = Some(decode);
        if let Some(res) = self.lookup_mem_validated(key, &mut decode) {
            return res;
        }
        let decode = decode?;
        self.lookup_dirfd_disk_validated(dirfd, key, decode)
    }

    /// Lookup and validate an entry in `dir`, opening `dir` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
    /// and validating directory permissions before performing `openat`.
    pub fn lookup_dir_validated<T>(
        &self,
        dir: &Path,
        key: &[u8; 32],
        decode: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        let mut decode = Some(decode);
        if let Some(res) = self.lookup_mem_validated(key, &mut decode) {
            return res;
        }
        let decode = decode?;
        #[cfg(unix)]
        {
            let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
                self.rejects.fetch_add(1, Ordering::Relaxed);
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            // SAFETY: `c_dir` is a NUL-terminated path; opened with `O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW`.
            let fd = unsafe {
                libc::open(
                    c_dir.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                    self.misses.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.rejects.fetch_add(1, Ordering::Relaxed);
                    self.misses.fetch_add(1, Ordering::Relaxed);
                }
                return None;
            }
            // SAFETY: `fd` was just opened by `libc::open` and is uniquely owned here.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            if Self::validate_dirfd(owned.as_raw_fd()).is_err() {
                self.rejects.fetch_add(1, Ordering::Relaxed);
                self.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            self.lookup_dirfd_disk_validated(owned.as_raw_fd(), key, decode)
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, decode);
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Lookup and validate an entry from the configured cache directory or adopted `dirfd`.
    pub fn lookup_validated<T>(
        &self,
        key: &[u8; 32],
        decode: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        if self.is_disabled() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        #[cfg(unix)]
        if let Some(dirfd) = self.dirfd.get() {
            return self.lookup_dirfd_validated(dirfd.as_raw_fd(), key, decode);
        }
        if self.path_fallback_disabled() {
            let mut decode = Some(decode);
            if let Some(res) = self.lookup_mem_validated(key, &mut decode) {
                return res;
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.lookup_dir_validated(&self.cache_dir(), key, decode)
    }

    /// Lookup cached bytes in memory or in `dir`.
    pub fn lookup_dir_bytes(&self, dir: &Path, key: &[u8; 32]) -> Option<Vec<u8>> {
        self.lookup_dir_validated(dir, key, |b| Some(b.to_vec()))
    }

    /// Lookup cached bytes via a pre-opened `dirfd` using `openat(..., O_NOFOLLOW | O_CLOEXEC)`.
    #[cfg(unix)]
    pub fn lookup_dirfd_bytes(&self, dirfd: RawFd, key: &[u8; 32]) -> Option<Vec<u8>> {
        self.lookup_dirfd_validated(dirfd, key, |b| Some(b.to_vec()))
    }

    /// Lookup cached bytes from the configured cache directory / pre-opened `dirfd`.
    pub fn lookup_bytes(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        self.lookup_validated(key, |b| Some(b.to_vec()))
    }

    /// Fail-closed occupancy check on `dirfd`.
    ///
    /// Returns `true` if the directory already holds at least `limit` entries, if too many
    /// entries are scanned, if too many active `tmp.*.bin` files exist, or if `fcntl`/`fdopendir`
    /// fails. Opportunistically unlinks stale `tmp.*.bin` regular files older than 60 seconds.
    #[cfg(unix)]
    fn dirfd_at_limit(dirfd: RawFd, limit: usize) -> bool {
        // Open an independent open file description for "." so concurrent or repeated
        // scans never share or inherit an EOF directory offset from `dirfd`.
        let dot = c".";
        // SAFETY: `dot` is a valid NUL-terminated relative name inside `dirfd`.
        let scan_fd = unsafe {
            libc::openat(
                dirfd,
                dot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        let scan_fd = if scan_fd >= 0 {
            scan_fd
        } else {
            // SAFETY: fallback duplicates `dirfd` with `FD_CLOEXEC`.
            let dup_fd = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return true;
            }
            dup_fd
        };
        // SAFETY: `scan_fd` is valid and ownership transfers to `fdopendir`.
        let dirp = unsafe { libc::fdopendir(scan_fd) };
        if dirp.is_null() {
            // SAFETY: `fdopendir` failed, so we close `scan_fd`.
            unsafe { libc::close(scan_fd) };
            return true;
        }
        // SAFETY: `dirp` is a live `DIR*`; rewind ensures offset starts at 0 even on dup fallback.
        unsafe { libc::rewinddir(dirp) };

        let max_scan = limit.saturating_mul(4).saturating_add(128);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs());

        let mut entries = 0usize;
        let mut tmp_count = 0usize;
        let mut scanned = 0usize;
        let mut readdir_err = false;

        while scanned < max_scan {
            clear_errno();
            // SAFETY: `dirp` is a live `DIR*`.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                if io::Error::last_os_error().raw_os_error() != Some(0) {
                    readdir_err = true;
                }
                break;
            }
            scanned += 1;
            // SAFETY: `d_name` is a NUL-terminated C string inside the live `dirent`.
            let name_ptr = unsafe { (*ent).d_name.as_ptr() };
            // SAFETY: `name_ptr` points to the NUL-terminated entry name returned by `readdir`.
            let name = unsafe { std::ffi::CStr::from_ptr(name_ptr) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if name.starts_with(b"tmp.") && name.ends_with(b".bin") {
                let mut unlinked = false;
                if let Some(now) = now_secs {
                    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
                    // SAFETY: `name_ptr` is a single-component NUL-terminated name inside `dirfd`.
                    let st_rc = unsafe {
                        libc::fstatat(dirfd, name_ptr, st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
                    };
                    if st_rc == 0 {
                        // SAFETY: `fstatat` succeeded, initializing `st`.
                        let st = unsafe { st.assume_init() };
                        if (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                            && st.st_mtime >= 0
                            && now.saturating_sub(st.st_mtime as u64) >= STALE_TMP_AGE_SECS
                        {
                            // SAFETY: removes stale orphaned temporary file inside `dirfd`.
                            if unsafe { libc::unlinkat(dirfd, name_ptr, 0) } == 0 {
                                unlinked = true;
                            }
                        }
                    }
                }
                if !unlinked {
                    tmp_count += 1;
                    if tmp_count >= MAX_ACTIVE_TMP_FILES {
                        break;
                    }
                }
            } else {
                entries += 1;
                if entries >= limit {
                    break;
                }
            }
        }

        // SAFETY: closes `dirp` and its owned `scan_fd`.
        unsafe { libc::closedir(dirp) };
        readdir_err || entries >= limit || scanned >= max_scan || tmp_count >= MAX_ACTIVE_TMP_FILES
    }

    #[cfg(unix)]
    fn store_dirfd_disk_only(&self, dirfd: RawFd, key: [u8; 32], bytes: &[u8]) {
        if Self::dirfd_at_limit(dirfd, self.max_disk_entries) {
            return;
        }

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let Ok(c_tmp) = CString::new(format!("tmp.{}.{}.bin", std::process::id(), seq)) else {
            return;
        };
        let Ok(c_final) = CString::new(format!("{}.bin", Self::hex_key(&key))) else {
            return;
        };

        // SAFETY: fresh single-component temp filename opened with `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
        // Mode is passed as `libc::c_uint` so variadic promotion is valid on FreeBSD where `mode_t` is `u16`.
        let fd = unsafe {
            libc::openat(
                dirfd,
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return;
        }
        // SAFETY: `fd` was just opened exclusively above.
        let mut f = unsafe { fs::File::from_raw_fd(fd) };
        if f.write_all(bytes).is_err() || f.flush().is_err() {
            drop(f);
            // SAFETY: unlinks our failed temporary file inside `dirfd`.
            unsafe { libc::unlinkat(dirfd, c_tmp.as_ptr(), 0) };
            return;
        }
        drop(f);
        // SAFETY: atomic rename within `dirfd`.
        if unsafe { libc::renameat(dirfd, c_tmp.as_ptr(), dirfd, c_final.as_ptr()) } == 0 {
            self.stores.fetch_add(1, Ordering::Relaxed);
        } else {
            // SAFETY: clean up temp file on failed rename.
            unsafe { libc::unlinkat(dirfd, c_tmp.as_ptr(), 0) };
        }
    }

    /// Store cached bytes via a pre-opened `dirfd` using `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`
    /// (`0600`) and atomic `renameat`.
    #[cfg(unix)]
    pub fn store_dirfd_bytes(&self, dirfd: RawFd, key: [u8; 32], bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > self.max_entry_bytes {
            return;
        }
        if self.max_mem_entries > 0 {
            self.insert_mem(key, bytes.to_vec());
        }
        self.store_dirfd_disk_only(dirfd, key, bytes);
    }

    /// Store cached bytes in memory and atomically in `dir` (validated `O_DIRECTORY | O_NOFOLLOW`).
    pub fn store_dir_bytes(&self, dir: &Path, key: [u8; 32], bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > self.max_entry_bytes {
            return;
        }
        if self.max_mem_entries > 0 {
            self.insert_mem(key, bytes.to_vec());
        }
        #[cfg(unix)]
        if let Some(owned) = Self::open_dirfd_owned(dir, true) {
            self.store_dirfd_disk_only(owned.as_raw_fd(), key, bytes);
        }
        #[cfg(not(unix))]
        let _ = dir;
    }

    /// Store cached bytes into the configured cache directory / pre-opened `dirfd`.
    pub fn store_bytes(&self, key: [u8; 32], bytes: &[u8]) {
        if self.is_disabled() {
            return;
        }
        if bytes.is_empty() || bytes.len() > self.max_entry_bytes {
            return;
        }
        #[cfg(unix)]
        if let Some(dirfd) = self.dirfd.get() {
            self.store_dirfd_bytes(dirfd.as_raw_fd(), key, bytes);
            return;
        }
        if self.path_fallback_disabled() {
            if self.max_mem_entries > 0 {
                self.insert_mem(key, bytes.to_vec());
            }
            return;
        }
        self.store_dir_bytes(&self.cache_dir(), key, bytes);
    }

    /// Evict an entry from the in-memory layer.
    pub fn evict_mem(&self, key: &[u8; 32]) {
        if let Ok(mut guard) = self.mem.lock() {
            guard.remove(key);
        }
    }

    /// Record an in-memory cache hit served by a higher-level decoded cache.
    pub fn record_mem_hit(&self) {
        self.mem_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a cache miss.
    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a shader compilation performed after a cache miss.
    pub fn record_compile(&self) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a rejected cache entry.
    pub fn record_reject(&self) {
        self.rejects.fetch_add(1, Ordering::Relaxed);
    }

    /// Return a snapshot of cache counters.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            mem_hits: self.mem_hits.load(Ordering::Relaxed),
            disk_hits: self.disk_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            compiles: self.compiles.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
            rejects: self.rejects.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "atrium-shader-cache-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .expect("create temp cache dir");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_cache(max_mem: usize, max_disk: usize, max_bytes: usize) -> ByteDiskCache {
        ByteDiskCache::new(
            "ATRIUM_TEST_SHADER_CACHE_DIR_UNUSED",
            "ATRIUM_TEST_SHADER_CACHE_DISABLE_UNUSED",
            "/nonexistent/atrium-shader-cache-default",
            b"atrium-shader-cache-test-v1",
            max_mem,
            max_disk,
            max_bytes,
        )
    }

    fn open_raw_dir(dir: &Path) -> RawFd {
        let c_path = CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path opened as directory.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert!(fd >= 0, "open dir failed: {}", io::Error::last_os_error());
        fd
    }

    #[test]
    fn roundtrip_stats_file_mode_and_eviction() {
        let tmp = TempDirGuard::new("roundtrip");
        let cache = make_cache(2, 8, 64);

        let k1 = cache.compute_key(b"compute", &[b"spv1"]);
        assert!(cache.lookup_dir_bytes(tmp.path(), &k1).is_none());
        assert_eq!(cache.stats().misses, 1);

        cache.record_compile();
        cache.store_dir_bytes(tmp.path(), k1, b"compiled-bytes-1");
        assert_eq!(cache.stats().stores, 1);
        assert_eq!(cache.stats().compiles, 1);

        // Verify written file mode is strictly 0600.
        let entry_path = tmp
            .path()
            .join(format!("{}.bin", ByteDiskCache::hex_key(&k1)));
        let mode = fs::metadata(&entry_path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600, "cache entry must be 0600, got {mode:#o}");

        // Memory hit.
        assert_eq!(
            cache.lookup_dir_bytes(tmp.path(), &k1).as_deref(),
            Some(&b"compiled-bytes-1"[..])
        );
        assert_eq!(cache.stats().mem_hits, 1);
        assert_eq!(cache.stats().disk_hits, 0);

        // Evict memory -> disk hit.
        cache.evict_mem(&k1);
        assert_eq!(
            cache.lookup_dir_bytes(tmp.path(), &k1).as_deref(),
            Some(&b"compiled-bytes-1"[..])
        );
        assert_eq!(cache.stats().disk_hits, 1);

        // Oversized entries must not be stored.
        let k_big = cache.compute_key(b"compute", &[b"big"]);
        cache.store_dir_bytes(tmp.path(), k_big, &[0xAA; 128]);
        assert!(cache.lookup_dir_bytes(tmp.path(), &k_big).is_none());
    }

    #[test]
    fn adopt_dirfd_permissions_and_ownership_checks() {
        // Negative / invalid fd.
        let cache = make_cache(4, 16, 1024);
        assert!(matches!(cache.adopt_dirfd(-1), Err(CacheError::InvalidFd(_))));

        // Regular file fd rejected as NotADirectory (and NOT closed by adopt_dirfd).
        let tmp = TempDirGuard::new("adopt-perms");
        let file_path = tmp.path().join("not-a-dir");
        fs::write(&file_path, b"hello").unwrap();
        let file = fs::File::open(&file_path).unwrap();
        let raw_file = file.as_raw_fd();
        assert!(matches!(
            cache.adopt_dirfd(raw_file),
            Err(CacheError::NotADirectory)
        ));
        // Caller's fd must still be open after Err.
        assert!(file.metadata().is_ok());
        drop(file);

        // Pipe fd rejected as NotADirectory.
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-element fd array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert!(matches!(
            cache.adopt_dirfd(fds[0]),
            Err(CacheError::NotADirectory)
        ));
        // SAFETY: close pipe fds we still own.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }

        // World-accessible, sticky, or setuid modes rejected.
        for bad_mode in [
            0o755u32, 0o775, 0o777, 0o707, 0o751, 0o701, 0o1700, 0o1770, 0o4700,
        ] {
            let sub = TempDirGuard::new(&format!("bad-{bad_mode:o}"));
            if fs::set_permissions(sub.path(), fs::Permissions::from_mode(bad_mode)).is_err() {
                continue;
            }
            let fd = open_raw_dir(sub.path());
            let res = cache.adopt_dirfd(fd);
            assert!(
                matches!(res, Err(CacheError::InsecurePermissions { .. })),
                "mode {bad_mode:#o} should be rejected, got {res:?}"
            );
            // SAFETY: adopt_dirfd did not take ownership on Err.
            assert_eq!(unsafe { libc::close(fd) }, 0);
        }

        // Valid 0770 directory with matching egid accepted.
        let grp_dir = TempDirGuard::new("good-770");
        fs::set_permissions(grp_dir.path(), fs::Permissions::from_mode(0o770)).unwrap();
        let meta = fs::metadata(grp_dir.path()).unwrap();
        // SAFETY: `getegid` has no failure modes.
        let egid = unsafe { libc::getegid() };
        if meta.gid() == egid {
            let c770 = make_cache(4, 16, 1024);
            let fd = open_raw_dir(grp_dir.path());
            assert!(c770.adopt_dirfd(fd).is_ok());
            assert!(c770.has_dirfd());
            // SAFETY: `adopt_dirfd` borrows and duplicates `fd`; caller still owns `fd`.
            assert_eq!(unsafe { libc::close(fd) }, 0);
        }

        // Valid 0700 directory accepted; second adopt_dirfd returns AlreadyInitialized
        // without closing caller's fds.
        let ok_dir = TempDirGuard::new("good-700");
        let fd1 = open_raw_dir(ok_dir.path());
        assert!(cache.adopt_dirfd(fd1).is_ok());
        assert!(cache.has_dirfd());

        // Verify FD_CLOEXEC was set on the adopted (private duplicate) fd, and caller still owns fd1.
        let adopted = cache.init_dirfd().expect("adopted dirfd active");
        assert_ne!(adopted, fd1, "adopt_dirfd must store a private duplicate");
        // SAFETY: `adopted` is owned by `cache` and live for the duration of this test.
        let flags = unsafe { libc::fcntl(adopted, libc::F_GETFD) };
        assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
        // SAFETY: `adopt_dirfd` borrows `fd1`; caller still owns and closes it cleanly.
        assert_eq!(unsafe { libc::close(fd1) }, 0);

        let fd2 = open_raw_dir(ok_dir.path());
        assert!(matches!(
            cache.adopt_dirfd(fd2),
            Err(CacheError::AlreadyInitialized)
        ));
        // Second fd must still be open (caller still owns it).
        // SAFETY: `fd2` was not adopted on Err.
        assert_eq!(unsafe { libc::close(fd2) }, 0);
    }

    #[test]
    fn reject_symlink_oversize_empty_and_validation_failure() {
        let tmp = TempDirGuard::new("rejects");
        let cache = make_cache(0, 16, 64);
        let dirfd = ByteDiskCache::open_dirfd_path(tmp.path()).expect("open dirfd");

        // Target file outside cache dir.
        let target = tmp.path().join("target.txt");
        fs::write(&target, b"secret-bytes").unwrap();

        // Symlink entry rejected in both dirfd and path modes.
        let k_sym = cache.compute_key(b"k", &[b"sym"]);
        let sym_path = tmp
            .path()
            .join(format!("{}.bin", ByteDiskCache::hex_key(&k_sym)));
        std::os::unix::fs::symlink(&target, &sym_path).unwrap();

        assert!(cache.lookup_dirfd_bytes(dirfd, &k_sym).is_none());
        assert!(cache.lookup_dir_bytes(tmp.path(), &k_sym).is_none());
        let s = cache.stats();
        assert_eq!(s.disk_hits, 0);
        assert_eq!(s.rejects, 2);
        assert_eq!(s.misses, 2);

        // Oversized entry rejected in both modes.
        let k_big = cache.compute_key(b"k", &[b"big"]);
        fs::write(
            tmp.path()
                .join(format!("{}.bin", ByteDiskCache::hex_key(&k_big))),
            vec![0x55u8; 65],
        )
        .unwrap();
        assert!(cache.lookup_dirfd_bytes(dirfd, &k_big).is_none());
        assert!(cache.lookup_dir_bytes(tmp.path(), &k_big).is_none());
        assert_eq!(cache.stats().rejects, 4);

        // Empty entry rejected in both modes.
        let k_empty = cache.compute_key(b"k", &[b"empty"]);
        fs::write(
            tmp.path()
                .join(format!("{}.bin", ByteDiskCache::hex_key(&k_empty))),
            b"",
        )
        .unwrap();
        assert!(cache.lookup_dirfd_bytes(dirfd, &k_empty).is_none());
        assert!(cache.lookup_dir_bytes(tmp.path(), &k_empty).is_none());
        assert_eq!(cache.stats().rejects, 6);

        // Validation callback returning None increments rejects + misses, NOT disk_hits.
        let k_val = cache.compute_key(b"k", &[b"val"]);
        cache.store_dirfd_bytes(dirfd, k_val, b"payload");
        let got: Option<Vec<u8>> = cache.lookup_dirfd_validated(dirfd, &k_val, |_| None);
        assert!(got.is_none());
        let s2 = cache.stats();
        assert_eq!(s2.disk_hits, 0);
        assert_eq!(s2.rejects, 7);
        assert_eq!(s2.misses, 7);

        // Symlinked cache root rejected in both open_dirfd_path and lookup_dir_bytes.
        let root_sym = tmp.path().with_file_name(format!(
            "{}-symlink",
            tmp.path().file_name().unwrap().to_str().unwrap()
        ));
        let _ = fs::remove_file(&root_sym);
        std::os::unix::fs::symlink(tmp.path(), &root_sym).unwrap();
        assert!(ByteDiskCache::open_dirfd_path(&root_sym).is_none());
        assert!(cache.lookup_dir_bytes(&root_sym, &k_val).is_none());
        assert_eq!(cache.stats().rejects, 8);
        let _ = fs::remove_file(&root_sym);

        // SAFETY: `dirfd` was opened above.
        unsafe { libc::close(dirfd) };
    }

    #[test]
    fn disable_path_fallback_never_touches_disk() {
        let tmp = TempDirGuard::new("no-fallback");
        let nonexistent = tmp.path().join("must-not-be-created");
        let leaked: &'static str = Box::leak(nonexistent.to_string_lossy().into_owned().into_boxed_str());
        let cache = ByteDiskCache::new(
            "ATRIUM_TEST_NO_FALLBACK_DIR_UNSET",
            "ATRIUM_TEST_NO_FALLBACK_DIS_UNSET",
            leaked,
            b"atrium-no-fallback-v1",
            4,
            16,
            256,
        );
        cache.disable_path_fallback();
        assert!(cache.path_fallback_disabled());
        assert!(cache.init_dirfd().is_none());

        let k = cache.compute_key(b"k", &[b"a"]);
        assert!(cache.lookup_bytes(&k).is_none());
        cache.store_bytes(k, b"mem-only-data");
        assert!(!nonexistent.exists(), "path fallback created a directory!");
        assert_eq!(cache.lookup_bytes(&k).as_deref(), Some(&b"mem-only-data"[..]));
        assert_eq!(cache.stats().mem_hits, 1);
        assert_eq!(cache.stats().disk_hits, 0);
        assert_eq!(cache.stats().stores, 0);
    }

    #[test]
    fn tmp_files_do_not_exhaust_entry_limit_and_limit_is_enforced() {
        let tmp = TempDirGuard::new("limit");
        let cache = make_cache(0, 3, 64);
        let dirfd = ByteDiskCache::open_dirfd_path(tmp.path()).expect("open dirfd");

        // Pre-populate 5 active tmp.*.bin files (should NOT count against max_disk_entries=3).
        for i in 0..5 {
            fs::write(tmp.path().join(format!("tmp.99999.{i}.bin")), b"partial").unwrap();
        }

        // Storing 3 real entries must succeed despite the 5 tmp files.
        for i in 0u8..3 {
            let k = cache.compute_key(b"k", &[&[i]]);
            cache.store_dirfd_bytes(dirfd, k, &[i + 1; 8]);
        }
        assert_eq!(cache.stats().stores, 3);

        // 4th entry must be dropped because max_disk_entries = 3 is reached.
        let k4 = cache.compute_key(b"k", &[&[99]]);
        cache.store_dirfd_bytes(dirfd, k4, b"fourth");
        assert_eq!(cache.stats().stores, 3);
        assert!(cache.lookup_dirfd_bytes(dirfd, &k4).is_none());

        // SAFETY: `dirfd` was opened above.
        unsafe { libc::close(dirfd) };
    }

    #[test]
    fn reject_fifo_entry_nonblocking_in_dirfd_and_path_modes() {
        let tmp = TempDirGuard::new("fifo");
        let cache = make_cache(0, 16, 64);
        let key = cache.compute_key(b"k", &[b"fifo"]);
        let fifo_path = tmp
            .path()
            .join(format!("{}.bin", ByteDiskCache::hex_key(&key)));
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path in our temp directory.
        let mkfifo_rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(
            mkfifo_rc,
            0,
            "mkfifo failed: {}",
            io::Error::last_os_error()
        );

        // Path mode must reject immediately without blocking on the FIFO.
        assert!(cache.lookup_dir_bytes(tmp.path(), &key).is_none());
        let s1 = cache.stats();
        assert_eq!(s1.disk_hits, 0);
        assert_eq!(s1.rejects, 1);
        assert_eq!(s1.misses, 1);

        // Direct dirfd mode must also reject immediately without blocking.
        let dirfd = ByteDiskCache::open_dirfd_path(tmp.path()).expect("open dirfd");
        assert!(cache.lookup_dirfd_bytes(dirfd, &key).is_none());
        let s2 = cache.stats();
        assert_eq!(s2.disk_hits, 0);
        assert_eq!(s2.rejects, 2);
        assert_eq!(s2.misses, 2);

        // Adopted dirfd (`lookup_bytes`) mode must also reject immediately without blocking.
        cache.disable_path_fallback();
        cache.adopt_dirfd(dirfd).expect("adopt dirfd");
        // SAFETY: `adopt_dirfd` borrows and duplicates `dirfd`; caller still owns `dirfd`.
        assert_eq!(unsafe { libc::close(dirfd) }, 0);
        assert!(cache.lookup_bytes(&key).is_none());
        let s3 = cache.stats();
        assert_eq!(s3.disk_hits, 0);
        assert_eq!(s3.rejects, 3);
        assert_eq!(s3.misses, 3);
    }

    #[test]
    fn adopt_dirfd_safe_aliasing_and_adopt_owned_dirfd() {
        // Safe-Rust aliasing regression test: pass the raw fd of a live `File`
        // to TWO separate `ByteDiskCache` instances, drop `File`, and verify
        // both caches still read and write via their own private duplicated fds.
        let ok_dir = TempDirGuard::new("safe-alias");
        let dir_file = fs::File::open(ok_dir.path()).expect("open 0700 dir");
        let raw = dir_file.as_raw_fd();

        let c1 = make_cache(0, 16, 256);
        let c2 = make_cache(0, 16, 256);
        c1.disable_path_fallback();
        c2.disable_path_fallback();
        c1.adopt_dirfd(raw).expect("c1 adopt_dirfd");
        c2.adopt_dirfd(raw).expect("c2 adopt_dirfd");

        let fd_c1 = c1.init_dirfd().expect("c1 dirfd");
        let fd_c2 = c2.init_dirfd().expect("c2 dirfd");
        assert_ne!(fd_c1, raw, "c1 must hold a private duplicate");
        assert_ne!(fd_c2, raw, "c2 must hold a private duplicate");
        assert_ne!(fd_c1, fd_c2, "c1 and c2 must hold distinct duplicates");

        // Drop the original `File` so `raw` is closed; both caches must remain usable.
        drop(dir_file);

        let k1 = c1.compute_key(b"alias", &[b"one"]);
        let k2 = c2.compute_key(b"alias", &[b"two"]);
        c1.store_bytes(k1, b"written-by-c1");
        assert_eq!(c2.lookup_bytes(&k1).as_deref(), Some(&b"written-by-c1"[..]));
        c2.store_bytes(k2, b"written-by-c2");
        assert_eq!(c1.lookup_bytes(&k2).as_deref(), Some(&b"written-by-c2"[..]));

        // `adopt_owned_dirfd`: sets FD_CLOEXEC on Ok and takes ownership directly.
        let owned_raw = open_raw_dir(ok_dir.path());
        // SAFETY: `owned_raw` was opened above without `O_CLOEXEC`; uniquely owned here.
        let owned_dir = unsafe { OwnedFd::from_raw_fd(owned_raw) };
        let c3 = make_cache(0, 16, 256);
        c3.disable_path_fallback();
        c3.adopt_owned_dirfd(owned_dir).expect("adopt_owned_dirfd");
        assert_eq!(c3.init_dirfd(), Some(owned_raw));
        // SAFETY: `owned_raw` is owned by `c3` and live for the duration of this test.
        let flags = unsafe { libc::fcntl(owned_raw, libc::F_GETFD) };
        assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
        assert_eq!(c3.lookup_bytes(&k1).as_deref(), Some(&b"written-by-c1"[..]));

        // `adopt_owned_dirfd` on an already-initialized cache returns AlreadyInitialized
        // and automatically closes the passed `OwnedFd`.
        let extra_file = fs::File::open(ok_dir.path()).expect("open dir again");
        let extra_meta = extra_file.metadata().expect("dir metadata");
        let extra_raw = extra_file.as_raw_fd();
        let extra_owned = OwnedFd::from(extra_file);
        assert!(matches!(
            c3.adopt_owned_dirfd(extra_owned),
            Err(CacheError::AlreadyInitialized)
        ));
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: probing whether `extra_raw` was closed (or recycled to a different inode).
        let rc = unsafe { libc::fstat(extra_raw, st.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: `fstat` succeeded, so `st` is initialized.
            let st = unsafe { st.assume_init() };
            #[allow(clippy::unnecessary_cast)]
            let probed = (st.st_dev as u64, st.st_ino as u64);
            assert_ne!(
                probed,
                (extra_meta.dev(), extra_meta.ino()),
                "adopt_owned_dirfd must close rejected OwnedFd on AlreadyInitialized"
            );
        } else {
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        }

        // `adopt_owned_dirfd` on a non-directory returns NotADirectory and auto-closes it.
        let reg_path = ok_dir.path().join("regular.txt");
        fs::write(&reg_path, b"not a directory").expect("write regular file");
        let reg_file = fs::File::open(&reg_path).expect("open regular file");
        let reg_meta = reg_file.metadata().expect("regular metadata");
        let reg_raw = reg_file.as_raw_fd();
        let reg_owned = OwnedFd::from(reg_file);
        let c4 = make_cache(0, 16, 256);
        assert!(matches!(
            c4.adopt_owned_dirfd(reg_owned),
            Err(CacheError::NotADirectory)
        ));
        let mut st2 = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: probing whether `reg_raw` was closed (or recycled to a different inode).
        let rc2 = unsafe { libc::fstat(reg_raw, st2.as_mut_ptr()) };
        if rc2 == 0 {
            // SAFETY: `fstat` succeeded, so `st2` is initialized.
            let st2 = unsafe { st2.assume_init() };
            #[allow(clippy::unnecessary_cast)]
            let probed2 = (st2.st_dev as u64, st2.st_ino as u64);
            assert_ne!(
                probed2,
                (reg_meta.dev(), reg_meta.ino()),
                "adopt_owned_dirfd must close rejected OwnedFd on NotADirectory"
            );
        } else {
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
        }
    }

    #[cfg(unix)]
    #[test]
    fn dirfd_owner_group_authorization_rules() {
        // 0700: only exact euid match is allowed.
        assert!(ByteDiskCache::dirfd_owner_group_authorized(
            0o700, 65015, 65014, 65015, 65014
        ));
        assert!(!ByteDiskCache::dirfd_owner_group_authorized(
            0o700, 65014, 65014, 65015, 65014
        ));
        assert!(!ByteDiskCache::dirfd_owner_group_authorized(
            0o700, 0, 0, 65015, 65014
        ));

        // 0770 / 02770: broker (65014:65014) -> executor (65015:65014), root, or self allowed.
        assert!(ByteDiskCache::dirfd_owner_group_authorized(
            0o2770, 65014, 65014, 65015, 65014
        ));
        assert!(ByteDiskCache::dirfd_owner_group_authorized(
            0o770, 0, 65014, 65015, 65014
        ));
        assert!(ByteDiskCache::dirfd_owner_group_authorized(
            0o770, 65015, 65014, 65015, 65014
        ));

        // 0770 / 02770: foreign UID sharing egid (or wrong gid) must be rejected.
        assert!(!ByteDiskCache::dirfd_owner_group_authorized(
            0o770, 9999, 65014, 65015, 65014
        ));
        assert!(!ByteDiskCache::dirfd_owner_group_authorized(
            0o2770, 65014, 1000, 65015, 65014
        ));
    }
}
