//! Descriptors a parent hands its child with a message (limen.md §2.2,
//! §4): only for roles that take one (`media-player`'s `Load`), at most one
//! per message, in the same frame as the message. limend never reads it; it
//! only checks what it is and narrows what it can do.
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

/// A regular file or a pipe, open for reading only: nothing that reaches
/// anywhere else (sockets, devices, directories), and nothing writable.
/// A memory file sealed against every change (`memfd_create` with
/// `F_SEAL_WRITE`, `F_SEAL_GROW` and `F_SEAL_SHRINK`) counts as read-only
/// though it was opened read-write: nobody can change it now. That is how
/// an app hands over a document it made in memory (`pergola::print`).
pub fn check(fd: &OwnedFd) -> Result<(), &'static str> {
    // SAFETY: fstat and fcntl(F_GETFL) on a descriptor we own, into a stat
    // we own.
    let (mode, flags) = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
            return Err("fstat failed");
        }
        (st.st_mode, libc::fcntl(fd.as_raw_fd(), libc::F_GETFL))
    };
    let kind = mode & libc::S_IFMT;
    if kind != libc::S_IFREG && kind != libc::S_IFIFO {
        return Err("not a regular file or a pipe");
    }
    if flags < 0 {
        return Err("fcntl failed");
    }
    // FreeBSD's pipes are bidirectional, both ends open read-write; what
    // makes one read-only there is `narrow`, which every passed descriptor
    // gets. Elsewhere a pipe end says which way it goes.
    let pipe_rw_ok = cfg!(target_os = "freebsd") && kind == libc::S_IFIFO;
    if flags & libc::O_ACCMODE != libc::O_RDONLY && !pipe_rw_ok && !(kind == libc::S_IFREG && sealed(fd)) {
        return Err("not read-only");
    }
    Ok(())
}

/// Seals that make a memory file unchangeable.
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
const SEALED: libc::c_int = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK;

/// Whether `fd` is a memory file sealed against writing, growing and
/// shrinking.
pub fn sealed(fd: &OwnedFd) -> bool {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        // SAFETY: fcntl(F_GET_SEALS) on a descriptor we own; no memory.
        let s = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        s >= 0 && s & SEALED == SEALED
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    {
        let _ = fd;
        false
    }
}

/// A memory file holding `bytes`, sealed against any change: what
/// [`check`] takes as read-only. `name` shows only in debugging.
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
pub fn sealed_file(name: &str, bytes: &[u8]) -> io::Result<OwnedFd> {
    use std::io::Write;
    sealed_file_with(name, |file| file.write_all(bytes))
}

/// Write directly into a memory file, then rewind and seal it for handoff.
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
pub fn sealed_file_with(
    name: &str,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<OwnedFd> {
    use std::io::Seek;
    use std::os::fd::FromRawFd;
    let c = std::ffi::CString::new(name).map_err(|_| io::Error::other("name"))?;
    // SAFETY: a valid C string; the flags are memfd_create's.
    let raw = unsafe { libc::memfd_create(c.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut f = std::fs::File::from(fd);
    write(&mut f)?;
    f.rewind()?;
    // SAFETY: fcntl(F_ADD_SEALS) on a descriptor we own; no memory.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, SEALED | libc::F_SEAL_SEAL) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(f.into())
}

#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
pub fn sealed_file(_name: &str, _bytes: &[u8]) -> io::Result<OwnedFd> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "sealed memfd requires FreeBSD or Linux"))
}

#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
pub fn sealed_file_with(
    _name: &str,
    _write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<OwnedFd> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "sealed memfd requires FreeBSD or Linux"))
}

/// Narrow `fd` to read, seek and fstat (FreeBSD Capsicum); rights travel
/// with the descriptor, so the child can't widen them. Elsewhere a no-op.
pub fn narrow(fd: &OwnedFd) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    // SAFETY: __cap_rights_init takes a zero-terminated list of rights into
    // a cap_rights_t we own; cap_rights_limit only reads it.
    unsafe {
        let mut r: libc::cap_rights_t = std::mem::zeroed();
        libc::__cap_rights_init(libc::CAP_RIGHTS_VERSION, &mut r, libc::CAP_READ, libc::CAP_SEEK, libc::CAP_FSTAT, 0u64);
        if libc::cap_rights_limit(fd.as_raw_fd(), &r) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    let _ = fd;
    Ok(())
}

/// What a child may hand its parent (`EMIT_FD`, the picker's file): a
/// regular file only, open for reading or for reading and writing. Returns
/// whether it is writable. Not a pipe, socket, device or directory: those
/// reach further than the one file the user picked.
pub fn check_returned(fd: &OwnedFd) -> Result<bool, &'static str> {
    // SAFETY: fstat and fcntl(F_GETFL) on a descriptor we own.
    let (mode, flags) = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
            return Err("fstat failed");
        }
        (st.st_mode, libc::fcntl(fd.as_raw_fd(), libc::F_GETFL))
    };
    if mode & libc::S_IFMT != libc::S_IFREG {
        return Err("not a regular file");
    }
    if flags < 0 {
        return Err("fcntl failed");
    }
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY => Ok(false),
        libc::O_RDWR => Ok(true),
        _ => Err("write-only"),
    }
}

/// Narrow a returned file to read, seek and fstat, plus write, truncate
/// and fsync when `writable` (FreeBSD Capsicum). No `fchmod`, `fchown`,
/// `fexecve` or `mmap` beyond that: the parent gets the file's bytes, not
/// its metadata. Elsewhere a no-op.
pub fn narrow_returned(fd: &OwnedFd, writable: bool) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    // SAFETY: as in `narrow`.
    unsafe {
        let mut r: libc::cap_rights_t = std::mem::zeroed();
        if writable {
            libc::__cap_rights_init(libc::CAP_RIGHTS_VERSION, &mut r, libc::CAP_READ, libc::CAP_SEEK, libc::CAP_FSTAT, libc::CAP_WRITE, libc::CAP_FTRUNCATE, libc::CAP_FSYNC, 0u64);
        } else {
            libc::__cap_rights_init(libc::CAP_RIGHTS_VERSION, &mut r, libc::CAP_READ, libc::CAP_SEEK, libc::CAP_FSTAT, 0u64);
        }
        if libc::cap_rights_limit(fd.as_raw_fd(), &r) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    let _ = (fd, writable);
    Ok(())
}

/// What the picker hands over for [`crate::picker::Kind::NewFolder`]: a
/// directory, open for reading only (a directory can't be opened for
/// writing), with nothing in it but `.` and `..`: the folder it just made.
/// Anything with entries could be a folder the user never picked for this.
pub fn check_new_folder(fd: &OwnedFd) -> Result<(), &'static str> {
    // SAFETY: fstat and fcntl(F_GETFL) on a descriptor we own.
    let (mode, flags) = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
            return Err("fstat failed");
        }
        (st.st_mode, libc::fcntl(fd.as_raw_fd(), libc::F_GETFL))
    };
    if mode & libc::S_IFMT != libc::S_IFDIR {
        return Err("not a directory");
    }
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Err("not open for reading");
    }
    // A fresh descriptor of our own to list it with, so the child's offset
    // is left alone.
    let dot = c".";
    // SAFETY: openat on a descriptor we own with a NUL-terminated name;
    // fdopendir takes the new descriptor (closedir closes it); readdir's
    // entries are read before the next call and closedir.
    unsafe {
        let own = libc::openat(fd.as_raw_fd(), dot.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
        if own < 0 {
            return Err("can't be listed");
        }
        let d = libc::fdopendir(own);
        if d.is_null() {
            libc::close(own);
            return Err("can't be listed");
        }
        let mut seen = 0usize;
        loop {
            let e = libc::readdir(d);
            if e.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*e).d_name.as_ptr()).to_bytes();
            if name != b"." && name != b".." {
                seen += 1;
                break;
            }
        }
        libc::closedir(d);
        if seen > 0 {
            return Err("not empty");
        }
    }
    Ok(())
}

/// Narrow a new folder to making and writing files and folders beneath
/// it (FreeBSD Capsicum: lookups stay beneath the descriptor, no `..` out
/// of it, no `fexecve`, no `fchown`, and no `fchmod`: files made beneath
/// inherit these rights, so a setuid bit could never be set on one; the
/// mode is given when the file is made). Elsewhere a no-op.
pub fn narrow_new_folder(fd: &OwnedFd) -> io::Result<()> {
    #[cfg(target_os = "freebsd")]
    // SAFETY: as in `narrow`.
    unsafe {
        let mut r: libc::cap_rights_t = std::mem::zeroed();
        libc::__cap_rights_init(
            libc::CAP_RIGHTS_VERSION, &mut r,
            libc::CAP_LOOKUP, libc::CAP_READ, libc::CAP_WRITE, libc::CAP_SEEK, libc::CAP_FSTAT, libc::CAP_FSTATAT,
            libc::CAP_FSTATFS, libc::CAP_CREATE, libc::CAP_MKDIRAT, libc::CAP_FTRUNCATE, libc::CAP_FSYNC,
            libc::CAP_FUTIMES, libc::CAP_LINKAT_SOURCE, libc::CAP_LINKAT_TARGET,
            libc::CAP_RENAMEAT_SOURCE, libc::CAP_RENAMEAT_TARGET, libc::CAP_UNLINKAT, 0u64,
        );
        if libc::cap_rights_limit(fd.as_raw_fd(), &r) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    let _ = fd;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    #[test]
    fn a_sealed_memory_file_counts_as_read_only() {
        let fd = sealed_file("doc.pdf", b"%PDF-1.7").unwrap();
        assert!(sealed(&fd));
        assert_eq!(check(&fd), Ok(()));
        // Not sealed: refused like any read-write file.
        let c = std::ffi::CString::new("open").unwrap();
        // SAFETY: as in sealed_file.
        let raw = unsafe { libc::memfd_create(c.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        assert!(raw >= 0);
        use std::os::fd::FromRawFd;
        // SAFETY: `raw >= 0` is a newly created descriptor nothing else owns.
        let open = unsafe { OwnedFd::from_raw_fd(raw) };
        assert_eq!(check(&open), Err("not read-only"));
    }

    #[test]
    fn only_an_empty_directory_passes_as_a_new_folder() {
        let d = std::env::temp_dir().join(format!("limen-newfolder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let open = |p: &std::path::Path| -> OwnedFd { std::fs::File::open(p).unwrap().into() };
        assert_eq!(check_new_folder(&open(&d)), Ok(()));
        let f = open(&d);
        assert_eq!(check_new_folder(&f), Ok(()), "a second look lists again from the start");
        std::fs::write(d.join(".hidden"), b"x").unwrap();
        assert_eq!(check_new_folder(&open(&d)), Err("not empty"), "a folder with anything in it");
        assert_eq!(check_new_folder(&open(&d.join(".hidden"))), Err("not a directory"));
        assert!(check_returned(&open(&d)).is_err(), "and a folder never passes as a file");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The narrowed folder keeps every lookup beneath it (FreeBSD: a
    /// rights-limited directory descriptor resolves strictly relative,
    /// even outside capability mode). Runs in the VM (review A3-L2).
    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_narrowed_new_folder_reaches_nothing_above_it() {
        use std::os::fd::FromRawFd;
        let d = std::env::temp_dir().join(format!("limen-beneath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("made")).unwrap();
        std::fs::write(d.join("outside"), b"x").unwrap();
        let fd: OwnedFd = std::fs::File::open(d.join("made")).unwrap().into();
        assert_eq!(check_new_folder(&fd), Ok(()));
        narrow_new_folder(&fd).unwrap();
        let open = |path: &str, flags: i32| -> Result<OwnedFd, i32> {
            let c = std::ffi::CString::new(path).unwrap();
            // SAFETY: openat on a descriptor we own with a NUL-terminated name.
            let r = unsafe { libc::openat(fd.as_raw_fd(), c.as_ptr(), flags | libc::O_CLOEXEC, 0o644) };
            // SAFETY: a new descriptor nothing else owns.
            if r >= 0 { Ok(unsafe { OwnedFd::from_raw_fd(r) }) } else { Err(io::Error::last_os_error().raw_os_error().unwrap_or(0)) }
        };
        let mk = |path: &str| {
            let c = std::ffi::CString::new(path).unwrap();
            // SAFETY: as above.
            unsafe { libc::mkdirat(fd.as_raw_fd(), c.as_ptr(), 0o755) }
        };
        assert_eq!(open("../outside", libc::O_RDONLY).err(), Some(libc::ENOTCAPABLE));
        assert_eq!(open("/etc/passwd", libc::O_RDONLY).err(), Some(libc::ENOTCAPABLE));
        let up = std::ffi::CString::new("..").unwrap();
        let link = std::ffi::CString::new("in").unwrap();
        // SAFETY: symlinkat with NUL-terminated strings on our descriptor.
        assert_eq!(unsafe { libc::symlinkat(up.as_ptr(), fd.as_raw_fd(), link.as_ptr()) }, 0);
        assert_eq!(open("in/outside", libc::O_RDONLY).err(), Some(libc::ENOTCAPABLE), "a link out is refused");
        assert_eq!(mk("a"), 0);
        let f = open("a/b", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL).expect("beneath it works");
        // SAFETY: fchmod on a descriptor we own.
        assert_eq!(unsafe { libc::fchmod(f.as_raw_fd(), 0o4755) }, -1, "no setuid through it (A3-L1)");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
