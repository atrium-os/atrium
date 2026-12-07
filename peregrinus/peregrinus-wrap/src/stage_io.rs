//! Hardened `dirfd`/`openat` stage reader and clean-stage copier.
//!
//! Security invariants:
//! - Walks every path segment with `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
//!   so an untrusted/compromised inspector cannot plant an intermediate symlink to escape `stage_dir`.
//! - Opens leaf files with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (preventing FIFO blocks
//!   and leaf symlink following) and enforces `is_file()`, `nlink() == 1`, and exact `expected_size`.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use peregrinus_manifest::validate_rel_path;

use crate::inspect_report::ExtractedFile;
use crate::zip_safe::{MAX_FILE_BYTES, MAX_TOTAL_BYTES, MAX_ZIP_ENTRIES};

const COPY_CHUNK: usize = 32 * 1024;

pub fn open_stage_root_dir(stage_dir: &Path) -> Result<File, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(stage_dir)
        .map_err(|e| format!("open stage dir {}: {e}", stage_dir.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat stage dir {}: {e}", stage_dir.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "stage path {} is not a directory",
            stage_dir.display()
        ));
    }
    Ok(f)
}

fn dup_fd(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is an open directory fd borrowed from caller; `F_DUPFD_CLOEXEC`
    // yields an independent descriptor owned by `OwnedFd`.
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `new_fd` is a valid open fd >= 0.
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

/// Open a staged file relative to `stage_root_fd` without following symlinks in ANY component,
/// without blocking on FIFOs, and refusing hardlinks (`nlink != 1`) or size mismatches.
pub fn open_staged_file_nofollow(
    stage_root_fd: RawFd,
    rel_path: &str,
    expected_size: u64,
) -> Result<File, String> {
    validate_rel_path("staged_file", rel_path).map_err(|e| e.to_string())?;
    if expected_size > MAX_FILE_BYTES {
        return Err(format!(
            "staged {rel_path:?} exceeds MAX_FILE_BYTES ({MAX_FILE_BYTES})"
        ));
    }

    let segments: Vec<&str> = rel_path.split('/').collect();
    let (leaf, parents) = segments
        .split_last()
        .ok_or_else(|| format!("empty staged path {rel_path:?}"))?;

    let mut cur = dup_fd(stage_root_fd).map_err(|e| format!("dup stage dirfd: {e}"))?;
    for &seg in parents {
        let c_seg = CString::new(seg).map_err(|_| "NUL in path segment".to_owned())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `cur` is a valid open directory fd, `c_seg` is a NUL-terminated single segment,
        // and `O_DIRECTORY | O_NOFOLLOW` refuses symlinks and non-directories atomically.
        let next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), flags) };
        if next < 0 {
            return Err(format!(
                "openat stage dir {seg:?} in {rel_path:?}: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `next` is a freshly opened directory fd >= 0.
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }

    let c_leaf = CString::new(*leaf).map_err(|_| "NUL in leaf filename".to_owned())?;
    let leaf_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `cur` is an open directory fd, `c_leaf` is a validated single segment,
    // and `O_NOFOLLOW | O_NONBLOCK` prevents symlink following and FIFO blocking.
    let fd = unsafe { libc::openat(cur.as_raw_fd(), c_leaf.as_ptr(), leaf_flags) };
    if fd < 0 {
        return Err(format!(
            "openat staged file {rel_path:?}: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` is a freshly opened file descriptor owned by us.
    let file = unsafe { File::from_raw_fd(fd) };

    let meta = file
        .metadata()
        .map_err(|e| format!("fstat staged {rel_path:?}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("staged {rel_path:?} is not a regular file"));
    }
    if meta.nlink() != 1 {
        return Err(format!(
            "staged {rel_path:?} has nlink={} (hardlinks are refused)",
            meta.nlink()
        ));
    }
    if meta.len() != expected_size {
        return Err(format!(
            "staged {rel_path:?} size {} differs from reported {expected_size}",
            meta.len()
        ));
    }

    Ok(file)
}

fn ensure_dst_subdir_fd(dst_root_fd: RawFd, dirs: &[&str]) -> Result<OwnedFd, String> {
    let mut cur = dup_fd(dst_root_fd).map_err(|e| format!("dup dst dirfd: {e}"))?;
    for &seg in dirs {
        let c_seg = CString::new(seg).map_err(|_| "NUL in dir segment".to_owned())?;
        // SAFETY: `cur` is an open directory fd and `c_seg` is a validated single segment.
        let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o755) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(format!("mkdirat {seg:?}: {err}"));
            }
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `cur` is a valid directory fd and `O_DIRECTORY | O_NOFOLLOW` prevents symlink traversal.
        let next = unsafe { libc::openat(cur.as_raw_fd(), c_seg.as_ptr(), flags) };
        if next < 0 {
            return Err(format!("openat {seg:?}: {}", io::Error::last_os_error()));
        }
        // SAFETY: `next` is a freshly opened fd >= 0.
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

/// Copy ONLY the validated `files` list from `src_stage_dir` into `dst_clean_dir`
/// using segment-by-segment `openat(O_NOFOLLOW | O_NONBLOCK)` and explicit bounds.
pub fn copy_validated_stage_files(
    src_stage_dir: &Path,
    dst_clean_dir: &Path,
    files: &[ExtractedFile],
) -> Result<(), String> {
    if files.len() > MAX_ZIP_ENTRIES {
        return Err("file count exceeds MAX_ZIP_ENTRIES".into());
    }
    let src_root = open_stage_root_dir(src_stage_dir)?;
    let dst_root = open_stage_root_dir(dst_clean_dir)?;

    let mut total: u64 = 0;
    let mut buf = [0u8; COPY_CHUNK];

    for f in files {
        total = total
            .checked_add(f.size)
            .ok_or_else(|| "staged file total overflow".to_owned())?;
        if total > MAX_TOTAL_BYTES {
            return Err("staged files exceed MAX_TOTAL_BYTES".into());
        }

        let src_file = open_staged_file_nofollow(src_root.as_raw_fd(), &f.path, f.size)?;
        let segments: Vec<&str> = f.path.split('/').collect();
        let (leaf, parents) = segments
            .split_last()
            .ok_or_else(|| format!("invalid path {:?}", f.path))?;
        let dst_parent = ensure_dst_subdir_fd(dst_root.as_raw_fd(), parents)?;

        let c_leaf = CString::new(*leaf).map_err(|_| "NUL in leaf filename".to_owned())?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `dst_parent` is a clean directory fd we created and `O_CREAT | O_EXCL | O_NOFOLLOW` fails on collisions/symlinks.
        let out_fd = unsafe {
            libc::openat(
                dst_parent.as_raw_fd(),
                c_leaf.as_ptr(),
                flags,
                0o644 as libc::c_uint,
            )
        };
        if out_fd < 0 {
            return Err(format!(
                "openat clean dst {:?}: {}",
                f.path,
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `out_fd` is a freshly created regular file descriptor owned by us.
        let mut out = unsafe { File::from_raw_fd(out_fd) };

        let mut reader = src_file.take(f.size + 1);
        let mut copied: u64 = 0;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("read staged {:?}: {e}", f.path))?;
            if n == 0 {
                break;
            }
            let n_u64 = u64::try_from(n).map_err(|_| "copy len overflow".to_owned())?;
            copied = copied
                .checked_add(n_u64)
                .ok_or_else(|| "copied len overflow".to_owned())?;
            if copied > f.size {
                return Err(format!("staged {:?} grew during copy", f.path));
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("write clean dst {:?}: {e}", f.path))?;
        }
        if copied != f.size {
            return Err(format!(
                "staged {:?} shrank during copy ({copied} != {})",
                f.path, f.size
            ));
        }
        let mode: libc::mode_t = if f.executable { 0o755 } else { 0o644 };
        // SAFETY: `out` is a valid open file descriptor owned by us.
        if unsafe { libc::fchmod(out.as_raw_fd(), mode) } != 0 {
            return Err(format!(
                "fchmod clean dst {:?}: {}",
                f.path,
                io::Error::last_os_error()
            ));
        }
        out.flush()
            .map_err(|e| format!("flush clean dst {:?}: {e}", f.path))?;
    }

    Ok(())
}
