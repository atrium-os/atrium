//! Generic bounded, SHA-256-keyed, symlink-safe byte cache for compiled Tier-3 shaders.
//!
//! Uses `O_NOFOLLOW | O_CLOEXEC`, `0600` temp files, atomic rename / `renameat`,
//! pre-opened Capsicum-safe `dirfd` handles, and strict per-entry / per-directory bounds.

#![cfg_attr(not(any(target_os = "freebsd", test)), allow(dead_code))]

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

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
    dirfd: OnceLock<RawFd>,
}

impl ByteDiskCache {
    /// Construct a new cache configuration (does not touch the filesystem until [`Self::init_dirfd`],
    /// [`Self::lookup_bytes`], or [`Self::store_bytes`]).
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
        }
    }

    /// Encode a 32-byte digest key as lowercase hexadecimal.
    pub fn hex_key(key: &[u8; 32]) -> String {
        let mut s = String::with_capacity(64);
        for b in key {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    /// Derive a domain-separated SHA-256 cache key for `kind_tag` and ordered byte slices.
    pub fn compute_key(&self, kind_tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(self.version_tag);
        h.update(&(kind_tag.len() as u64).to_le_bytes());
        h.update(kind_tag);
        for p in parts {
            h.update(&(p.len() as u64).to_le_bytes());
            h.update(p);
        }
        h.finalize().into()
    }

    /// True if caching is disabled via environment variable.
    pub fn is_disabled(&self) -> bool {
        std::env::var_os(self.env_disable_var).is_some_and(|v| v == "1")
    }

    /// Configured cache directory path.
    pub fn cache_dir(&self) -> PathBuf {
        if let Some(p) = std::env::var_os(self.env_dir_var) {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        PathBuf::from(self.default_dir)
    }

    /// Open `dir` with `O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW` for Capsicum `*at()` ops.
    #[cfg(unix)]
    pub fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
        let c_path = CString::new(dir.as_os_str().to_str()?).ok()?;
        // SAFETY: `c_path` is a valid NUL-terminated path; opened with `O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW`.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        (fd >= 0).then_some(fd)
    }

    /// Pre-open the configured cache directory before entering capability mode.
    pub fn init_dirfd(&self) {
        if self.is_disabled() {
            return;
        }
        #[cfg(unix)]
        {
            if self.dirfd.get().is_none() {
                if let Some(fd) = Self::open_dirfd_path(&self.cache_dir()) {
                    if self.dirfd.set(fd).is_err() {
                        // SAFETY: another thread populated `dirfd` first; close duplicate fd.
                        unsafe { libc::close(fd) };
                    }
                }
            }
        }
    }

    fn insert_mem(&self, key: [u8; 32], bytes: Vec<u8>) {
        if let Ok(mut guard) = self.mem.lock() {
            if guard.len() >= self.max_mem_entries && !guard.contains_key(&key) {
                guard.clear();
            }
            guard.insert(key, bytes);
        }
    }

    fn read_bounded_and_cache(
        &self,
        key: &[u8; 32],
        mut file: fs::File,
        hint_len: usize,
    ) -> Option<Vec<u8>> {
        let mut buf = Vec::with_capacity(hint_len.min(self.max_entry_bytes));
        (&mut file)
            .take((self.max_entry_bytes + 1) as u64)
            .read_to_end(&mut buf)
            .ok()?;
        if buf.len() > self.max_entry_bytes || buf.is_empty() {
            return None;
        }
        self.insert_mem(*key, buf.clone());
        Some(buf)
    }

    /// Lookup cached bytes in memory or in `dir`.
    pub fn lookup_dir_bytes(&self, dir: &Path, key: &[u8; 32]) -> Option<Vec<u8>> {
        if let Ok(guard) = self.mem.lock() {
            if let Some(bytes) = guard.get(key) {
                return Some(bytes.clone());
            }
        }
        let path = dir.join(format!("{}.bin", Self::hex_key(key)));
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > self.max_entry_bytes as u64 {
            return None;
        }
        let file = fs::File::open(&path).ok()?;
        self.read_bounded_and_cache(key, file, meta.len() as usize)
    }

    /// Store cached bytes in memory and atomically in `dir`.
    pub fn store_dir_bytes(&self, dir: &Path, key: [u8; 32], bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > self.max_entry_bytes {
            return;
        }
        self.insert_mem(key, bytes.to_vec());

        #[cfg(unix)]
        let mk = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
        #[cfg(not(unix))]
        let mk = fs::create_dir_all(dir);
        if mk.is_err() {
            return;
        }

        if let Ok(rd) = fs::read_dir(dir) {
            if rd.take(self.max_disk_entries).count() >= self.max_disk_entries {
                return;
            }
        }

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!("tmp.{}.{}.bin", std::process::id(), seq));
        let final_path = dir.join(format!("{}.bin", Self::hex_key(&key)));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let Ok(mut f) = opts.open(&tmp_path) else {
            return;
        };
        if f.write_all(bytes).is_err() || f.flush().is_err() {
            drop(f);
            let _ = fs::remove_file(&tmp_path);
            return;
        }
        drop(f);
        if fs::rename(&tmp_path, &final_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }

    /// Lookup cached bytes via a pre-opened `dirfd` using `openat(..., O_NOFOLLOW)`.
    #[cfg(unix)]
    pub fn lookup_dirfd_bytes(&self, dirfd: RawFd, key: &[u8; 32]) -> Option<Vec<u8>> {
        if let Ok(guard) = self.mem.lock() {
            if let Some(bytes) = guard.get(key) {
                return Some(bytes.clone());
            }
        }
        let c_name = CString::new(format!("{}.bin", Self::hex_key(key))).ok()?;
        // SAFETY: `c_name` is a single-component NUL-terminated filename inside pre-opened `dirfd`.
        let fd = unsafe {
            libc::openat(
                dirfd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` was just returned by `openat` and is uniquely owned by `file`.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `file` holds a valid fd and `st` points to writable `libc::stat`.
        if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `fstat` succeeded, initializing `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_size < 0
            || (st.st_size as u64) > (self.max_entry_bytes as u64)
        {
            return None;
        }
        self.read_bounded_and_cache(key, file, st.st_size as usize)
    }

    #[cfg(unix)]
    fn dirfd_at_limit(dirfd: RawFd, limit: usize) -> bool {
        // SAFETY: duplicates pre-opened `dirfd`.
        let dup_fd = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return false;
        }
        // SAFETY: `dup_fd` is valid and ownership transfers to `fdopendir`.
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            // SAFETY: `fdopendir` failed, so we close `dup_fd`.
            unsafe { libc::close(dup_fd) };
            return false;
        }
        let mut count = 0usize;
        loop {
            // SAFETY: `dirp` is a live `DIR*`.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            count += 1;
            if count >= limit + 2 {
                break;
            }
        }
        // SAFETY: closes `dirp` and `dup_fd`.
        unsafe { libc::closedir(dirp) };
        count >= limit + 2
    }

    /// Store cached bytes via a pre-opened `dirfd` using `O_CREAT | O_EXCL | O_NOFOLLOW` + `renameat`.
    #[cfg(unix)]
    pub fn store_dirfd_bytes(&self, dirfd: RawFd, key: [u8; 32], bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > self.max_entry_bytes {
            return;
        }
        self.insert_mem(key, bytes.to_vec());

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

        // SAFETY: fresh single-component temp filename opened with `O_CREAT | O_EXCL | O_NOFOLLOW`.
        let fd = unsafe {
            libc::openat(
                dirfd,
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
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
        if unsafe { libc::renameat(dirfd, c_tmp.as_ptr(), dirfd, c_final.as_ptr()) } != 0 {
            // SAFETY: clean up temp file on failed rename.
            unsafe { libc::unlinkat(dirfd, c_tmp.as_ptr(), 0) };
        }
    }

    /// Lookup cached bytes from the configured cache directory / pre-opened `dirfd`.
    pub fn lookup_bytes(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        if self.is_disabled() {
            return None;
        }
        #[cfg(unix)]
        if let Some(&dirfd) = self.dirfd.get() {
            return self.lookup_dirfd_bytes(dirfd, key);
        }
        self.lookup_dir_bytes(&self.cache_dir(), key)
    }

    /// Store cached bytes into the configured cache directory / pre-opened `dirfd`.
    pub fn store_bytes(&self, key: [u8; 32], bytes: &[u8]) {
        if self.is_disabled() {
            return;
        }
        #[cfg(unix)]
        if let Some(&dirfd) = self.dirfd.get() {
            self.store_dirfd_bytes(dirfd, key, bytes);
            return;
        }
        self.store_dir_bytes(&self.cache_dir(), key, bytes);
    }

    /// Evict an entry from the in-memory layer (used to exercise disk readback in tests).
    #[cfg(test)]
    pub(crate) fn evict_mem(&self, key: &[u8; 32]) {
        if let Ok(mut guard) = self.mem.lock() {
            guard.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_disk_cache_roundtrip_bounds_and_eviction() {
        let cache = ByteDiskCache::new(
            "ATRIUM_TEST_CACHE_DIR",
            "ATRIUM_TEST_CACHE_DISABLE",
            "/tmp/atrium-test-cache",
            b"atrium-common-cache-v1",
            2,
            8,
            64,
        );
        let dir = std::env::temp_dir().join(format!("atrium-common-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let k1 = cache.compute_key(b"compute", &[b"spv1"]);
        cache.store_dir_bytes(&dir, k1, b"compiled-bytes-1");
        cache.evict_mem(&k1);
        assert_eq!(cache.lookup_dir_bytes(&dir, &k1).as_deref(), Some(&b"compiled-bytes-1"[..]));

        // Oversized entries must not be stored or returned.
        let k_big = cache.compute_key(b"compute", &[b"big"]);
        cache.store_dir_bytes(&dir, k_big, &[0xAA; 128]);
        assert!(cache.lookup_dir_bytes(&dir, &k_big).is_none());

        // Memory cache eviction bound: storing 3 distinct keys with max_mem_entries = 2 succeeds cleanly.
        let k2 = cache.compute_key(b"compute", &[b"spv2"]);
        let k3 = cache.compute_key(b"compute", &[b"spv3"]);
        cache.store_dir_bytes(&dir, k2, b"b2");
        cache.store_dir_bytes(&dir, k3, b"b3");
        assert_eq!(cache.lookup_dir_bytes(&dir, &k1).as_deref(), Some(&b"compiled-bytes-1"[..]));

        let _ = fs::remove_dir_all(&dir);
    }
}
