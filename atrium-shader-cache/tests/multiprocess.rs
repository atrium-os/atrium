//! Multi-process cold-vs-warm and security tests for `atrium-shader-cache`.
//!
//! Spawns real OS child processes (re-execing `std::env::current_exe()`) so
//! warm hits are guaranteed to come from disk with a completely empty in-memory
//! cache and fresh `OnceLock` state.

#![deny(clippy::undocumented_unsafe_blocks)]

use atrium_shader_cache::{ByteDiskCache, CacheError};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const SHADER_COUNT: usize = 5;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "atrium-shader-cache-mp-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .expect("create temp dir");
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

fn new_test_cache() -> ByteDiskCache {
    ByteDiskCache::new(
        "ATRIUM_MP_SHADER_CACHE_DIR",
        "ATRIUM_MP_SHADER_CACHE_DISABLE",
        "/nonexistent/atrium-mp-shader-cache-default",
        b"atrium-mp-shader-cache-v1",
        32,
        64,
        4096,
    )
}

fn shader_fixture(i: usize) -> ([u8; 32], Vec<u8>) {
    let cache = new_test_cache();
    let tag = format!("shader-{i}");
    let key = cache.compute_key(b"mp-stage", &[tag.as_bytes()]);
    let payload: Vec<u8> = (0..64)
        .map(|b| ((i * 31 + b * 17) & 0xff) as u8)
        .collect();
    (key, payload)
}

fn open_dir_raw(dir: &Path) -> RawFd {
    let c_path = CString::new(dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path opened as directory.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(fd >= 0, "open dir failed: {}", std::io::Error::last_os_error());
    fd
}

#[test]
fn child_entrypoint() {
    let Ok(role) = std::env::var("ATRIUM_CACHE_CHILD_ROLE") else {
        return;
    };
    let cache = new_test_cache();
    match role.as_str() {
        "cold_path" => {
            for i in 0..SHADER_COUNT {
                let (key, payload) = shader_fixture(i);
                assert!(
                    cache.lookup_bytes(&key).is_none(),
                    "cold child saw unexpected hit for shader {i}"
                );
                cache.record_compile();
                cache.store_bytes(key, &payload);
            }
            let s = cache.stats();
            assert_eq!(s.mem_hits, 0);
            assert_eq!(s.disk_hits, 0);
            assert_eq!(s.misses, SHADER_COUNT as u64);
            assert_eq!(s.compiles, SHADER_COUNT as u64);
            assert_eq!(s.stores, SHADER_COUNT as u64);
            assert_eq!(s.rejects, 0);
        }
        "warm_path" => {
            for i in 0..SHADER_COUNT {
                let (key, expected) = shader_fixture(i);
                let got = cache
                    .lookup_bytes(&key)
                    .expect("warm child missed shader on disk");
                assert_eq!(got, expected, "warm child byte mismatch for shader {i}");
            }
            let s1 = cache.stats();
            assert_eq!(s1.mem_hits, 0);
            assert_eq!(s1.disk_hits, SHADER_COUNT as u64);
            assert_eq!(s1.misses, 0);
            assert_eq!(s1.compiles, 0);
            assert_eq!(s1.stores, 0);
            assert_eq!(s1.rejects, 0);

            // Second lookup inside same warm child hits memory.
            for i in 0..SHADER_COUNT {
                let (key, expected) = shader_fixture(i);
                let got = cache.lookup_bytes(&key).expect("second lookup hit");
                assert_eq!(got, expected);
            }
            let s2 = cache.stats();
            assert_eq!(s2.mem_hits, SHADER_COUNT as u64);
            assert_eq!(s2.disk_hits, SHADER_COUNT as u64);
        }
        "cold_dirfd" => {
            let fd: RawFd = std::env::var("ATRIUM_CACHE_FD")
                .expect("ATRIUM_CACHE_FD")
                .parse()
                .expect("valid fd");
            cache.disable_path_fallback();
            cache.adopt_dirfd(fd).expect("adopt_dirfd in cold child");
            let adopted = cache.init_dirfd().expect("adopted dirfd active");
            assert_ne!(adopted, fd, "adopt_dirfd must store a private duplicate");
            // SAFETY: `adopted` is owned by `cache` and live for the duration of this test.
            let flags = unsafe { libc::fcntl(adopted, libc::F_GETFD) };
            assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
            // SAFETY: `adopt_dirfd` borrowed and duplicated `fd`; closing inherited `fd`
            // verifies the cache operates strictly on its private duplicate.
            assert_eq!(unsafe { libc::close(fd) }, 0);
            for i in 0..SHADER_COUNT {
                let (key, payload) = shader_fixture(i);
                assert!(cache.lookup_bytes(&key).is_none());
                cache.record_compile();
                cache.store_bytes(key, &payload);
            }
            let s = cache.stats();
            assert_eq!(s.mem_hits, 0);
            assert_eq!(s.disk_hits, 0);
            assert_eq!(s.misses, SHADER_COUNT as u64);
            assert_eq!(s.compiles, SHADER_COUNT as u64);
            assert_eq!(s.stores, SHADER_COUNT as u64);
            assert_eq!(s.rejects, 0);
        }
        "warm_dirfd" => {
            let fd: RawFd = std::env::var("ATRIUM_CACHE_FD")
                .expect("ATRIUM_CACHE_FD")
                .parse()
                .expect("valid fd");
            cache.disable_path_fallback();
            cache.adopt_dirfd(fd).expect("adopt_dirfd in warm child");
            let adopted = cache.init_dirfd().expect("adopted dirfd active");
            assert_ne!(adopted, fd, "adopt_dirfd must store a private duplicate");
            // SAFETY: `adopted` is owned by `cache` and live for the duration of this test.
            let flags = unsafe { libc::fcntl(adopted, libc::F_GETFD) };
            assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
            // SAFETY: `adopt_dirfd` borrowed and duplicated `fd`; closing inherited `fd`
            // verifies the cache operates strictly on its private duplicate.
            assert_eq!(unsafe { libc::close(fd) }, 0);
            for i in 0..SHADER_COUNT {
                let (key, expected) = shader_fixture(i);
                let got = cache
                    .lookup_bytes(&key)
                    .expect("warm dirfd child missed shader on disk");
                assert_eq!(got, expected, "warm dirfd byte mismatch for shader {i}");
            }
            let s = cache.stats();
            assert_eq!(s.mem_hits, 0);
            assert_eq!(s.disk_hits, SHADER_COUNT as u64);
            assert_eq!(s.misses, 0);
            assert_eq!(s.compiles, 0);
            assert_eq!(s.stores, 0);
            assert_eq!(s.rejects, 0);
        }
        other => panic!("unexpected ATRIUM_CACHE_CHILD_ROLE={other}"),
    }
}

fn run_child(role: &str, dir: Option<&Path>, inherit_dirfd_as_4: Option<RawFd>) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg("child_entrypoint")
        .arg("--nocapture")
        .env("ATRIUM_CACHE_CHILD_ROLE", role);
    if let Some(d) = dir {
        cmd.env("ATRIUM_MP_SHADER_CACHE_DIR", d);
    } else {
        cmd.env_remove("ATRIUM_MP_SHADER_CACHE_DIR");
    }
    if let Some(src_fd) = inherit_dirfd_as_4 {
        cmd.env("ATRIUM_CACHE_FD", "4");
        // SAFETY: `pre_exec` runs between `fork` and `exec` using only async-signal-safe
        // `dup2` / `fcntl` calls to place `src_fd` at fd 4 with `FD_CLOEXEC` cleared.
        unsafe {
            cmd.pre_exec(move || {
                if src_fd != 4 && libc::dup2(src_fd, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let out = cmd.output().expect("spawn child test process");
    assert!(
        out.status.success(),
        "child role {role} failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cold_then_warm_path_mode_multiprocess() {
    let tmp = TempDirGuard::new("path");
    run_child("cold_path", Some(tmp.path()), None);

    // Verify 5 persisted `.bin` files with mode 0600.
    let mut count = 0usize;
    for ent in fs::read_dir(tmp.path()).unwrap() {
        let ent = ent.unwrap();
        let name = ent.file_name();
        if name.to_string_lossy().ends_with(".bin") {
            let mode = ent.metadata().unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600, "persisted file {:?} mode {mode:#o}", name);
            count += 1;
        }
    }
    assert_eq!(count, SHADER_COUNT);

    run_child("warm_path", Some(tmp.path()), None);
}

#[test]
fn cold_then_warm_inherited_dirfd_multiprocess() {
    let tmp = TempDirGuard::new("dirfd");
    let dirfd = open_dir_raw(tmp.path());

    // Simulate broker -> executor handoff of fd 4 across execve (with path fallback disabled).
    run_child("cold_dirfd", None, Some(dirfd));
    run_child("warm_dirfd", None, Some(dirfd));

    // SAFETY: `dirfd` was opened above in this parent process.
    assert_eq!(unsafe { libc::close(dirfd) }, 0);
}

#[test]
fn adopt_dirfd_rejects_unsafe_descriptors_and_modes() {
    let tmp = TempDirGuard::new("adopt-matrix");
    let cache = new_test_cache();

    // Closed fd.
    let closed_fd = open_dir_raw(tmp.path());
    // SAFETY: close fd intentionally to test EBADF.
    assert_eq!(unsafe { libc::close(closed_fd) }, 0);
    assert!(matches!(
        cache.adopt_dirfd(closed_fd),
        Err(CacheError::InvalidFd(_))
    ));

    // World-accessible directory.
    let bad = TempDirGuard::new("world-readable");
    fs::set_permissions(bad.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let bad_fd = open_dir_raw(bad.path());
    assert!(matches!(
        cache.adopt_dirfd(bad_fd),
        Err(CacheError::InsecurePermissions { .. })
    ));
    // SAFETY: caller still owns `bad_fd` after Err.
    assert_eq!(unsafe { libc::close(bad_fd) }, 0);

    // Valid 0700 directory succeeds and leaves caller owning `ok_fd`.
    let ok_fd = open_dir_raw(tmp.path());
    assert!(cache.adopt_dirfd(ok_fd).is_ok());
    let adopted = cache.init_dirfd().expect("adopted dirfd active");
    assert_ne!(adopted, ok_fd, "adopt_dirfd must store a private duplicate");
    // SAFETY: `adopted` is owned by `cache` and live for the duration of this test.
    let flags = unsafe { libc::fcntl(adopted, libc::F_GETFD) };
    assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
    // SAFETY: `adopt_dirfd` borrowed and duplicated `ok_fd`; caller still owns it.
    assert_eq!(unsafe { libc::close(ok_fd) }, 0);
}
