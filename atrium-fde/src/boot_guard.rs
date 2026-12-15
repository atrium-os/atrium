//! Crash-safe RAII `/boot` remount guard and atomic `.tmp` + `.bak` file
//! writer (`docs/spec/tessera-fde.md` §5: plain hardened UFS `/boot`, no `-U`/`-j`,
//! mounted `ro,noatime` by default).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Abstraction over filesystem mount/sync operations so unit tests verify
/// RAII `rw,sync,noatime` -> `ro,noatime` transitions deterministically.
pub trait BootMountOps {
    fn is_separate_mount(&self, dir: &Path) -> io::Result<bool>;
    fn remount_rw_sync_noatime(&self, dir: &Path) -> io::Result<()>;
    fn sync_filesystem(&self, dir: &Path) -> io::Result<()>;
    fn remount_ro_noatime(&self, dir: &Path) -> io::Result<()>;
}

/// Real FreeBSD `/sbin/mount -u` operations (never invokes a shell).
pub struct RealBootMountOps;

impl RealBootMountOps {
    fn run_mount(args: &[&str], dir: &Path) -> io::Result<()> {
        let out = Command::new("/sbin/mount")
            .args(args)
            .arg(dir)
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&out.stderr);
            Err(io::Error::other(format!(
                "/sbin/mount {:?} {} failed: {}",
                args,
                dir.display(),
                msg.trim()
            )))
        }
    }
}

impl BootMountOps for RealBootMountOps {
    fn is_separate_mount(&self, dir: &Path) -> io::Result<bool> {
        let Some(parent) = dir.parent() else {
            return Ok(false);
        };
        let d_meta = fs::metadata(dir)?;
        let p_meta = fs::metadata(parent)?;
        Ok(d_meta.dev() != p_meta.dev())
    }

    fn remount_rw_sync_noatime(&self, dir: &Path) -> io::Result<()> {
        Self::run_mount(&["-u", "-o", "rw,sync,noatime"], dir)
    }

    fn sync_filesystem(&self, dir: &Path) -> io::Result<()> {
        let d = File::open(dir)?;
        d.sync_all()?;
        // SAFETY: POSIX `sync()` flushes kernel buffer cache asynchronously;
        // paired with `dir.sync_all()` above and `-o sync` mount before `-u -o ro`.
        unsafe { libc::sync() };
        Ok(())
    }

    fn remount_ro_noatime(&self, dir: &Path) -> io::Result<()> {
        Self::run_mount(&["-u", "-o", "ro,noatime"], dir)
    }
}

/// RAII guard that temporarily upgrades a separate `/boot` mount to `rw,sync,noatime`,
/// syncs and restores `ro,noatime` on [`Drop`] (including early errors / unwinds).
pub struct BootRwGuard<'a> {
    dir: PathBuf,
    ops: &'a dyn BootMountOps,
    remounted_rw: bool,
}

impl<'a> BootRwGuard<'a> {
    pub fn acquire_default(dir: impl AsRef<Path>) -> io::Result<BootRwGuard<'static>> {
        static REAL: RealBootMountOps = RealBootMountOps;
        BootRwGuard::acquire(dir, &REAL)
    }

    pub fn acquire(dir: impl AsRef<Path>, ops: &'a dyn BootMountOps) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let remounted_rw = if ops.is_separate_mount(&dir)? {
            ops.remount_rw_sync_noatime(&dir)?;
            true
        } else {
            false
        };
        Ok(Self {
            dir,
            ops,
            remounted_rw,
        })
    }

    pub fn boot_dir(&self) -> &Path {
        &self.dir
    }

    pub fn did_remount(&self) -> bool {
        self.remounted_rw
    }

    /// Explicitly sync and return `/boot` to `ro,noatime`, reporting any mount error.
    pub fn commit_ro(mut self) -> io::Result<()> {
        self.restore_ro_inner()
    }

    fn restore_ro_inner(&mut self) -> io::Result<()> {
        if self.remounted_rw {
            let sync_res = self.ops.sync_filesystem(&self.dir);
            let ro_res = self.ops.remount_ro_noatime(&self.dir);
            if ro_res.is_ok() {
                self.remounted_rw = false;
            }
            sync_res?;
            ro_res?;
        }
        Ok(())
    }
}

impl Drop for BootRwGuard<'_> {
    fn drop(&mut self) {
        let _ = self.restore_ro_inner();
    }
}

/// Validate that `name` is a safe single path component (no slashes, NUL, `.` or `..`).
pub fn validate_single_component(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "boot file name must be a single path component",
        ));
    }
    Ok(())
}

fn write_excl_fsync(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    f.write_all(contents)?;
    f.sync_all()?;
    Ok(())
}

/// Atomically write `dir/name` using `O_EXCL` `.tmp`, `fsync`, and dual `.bak` maintenance.
pub fn write_boot_file_atomic_with_bak(
    dir: &Path,
    name: &str,
    contents: &[u8],
    mode: u32,
) -> io::Result<()> {
    validate_single_component(name)?;
    fs::create_dir_all(dir)?;

    let pid = std::process::id();
    let target = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp.{pid}"));
    let bak = dir.join(format!("{name}.bak"));
    let bak_tmp = dir.join(format!("{name}.bak.tmp.{pid}"));

    let _ = fs::remove_file(&tmp);
    let _ = fs::remove_file(&bak_tmp);

    if target.exists() {
        let prev = fs::read(&target)?;
        write_excl_fsync(&bak_tmp, &prev, mode)?;
        fs::set_permissions(&bak_tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&bak_tmp, &bak)?;
    } else {
        // Seed initial `.bak` alongside first creation so dual copies always exist.
        write_excl_fsync(&bak_tmp, contents, mode)?;
        fs::set_permissions(&bak_tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&bak_tmp, &bak)?;
    }

    write_excl_fsync(&tmp, contents, mode)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, &target)?;

    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockOps {
        separate: bool,
        fail_rw: bool,
        fail_sync: bool,
        fail_ro_once: RefCell<bool>,
        log: RefCell<Vec<&'static str>>,
    }

    impl MockOps {
        fn new(separate: bool) -> Self {
            Self {
                separate,
                fail_rw: false,
                fail_sync: false,
                fail_ro_once: RefCell::new(false),
                log: RefCell::new(Vec::new()),
            }
        }
    }

    impl BootMountOps for MockOps {
        fn is_separate_mount(&self, _dir: &Path) -> io::Result<bool> {
            Ok(self.separate)
        }
        fn remount_rw_sync_noatime(&self, _dir: &Path) -> io::Result<()> {
            self.log.borrow_mut().push("rw");
            if self.fail_rw {
                Err(io::Error::other("injected rw failure"))
            } else {
                Ok(())
            }
        }
        fn sync_filesystem(&self, _dir: &Path) -> io::Result<()> {
            self.log.borrow_mut().push("sync");
            if self.fail_sync {
                Err(io::Error::other("injected sync failure"))
            } else {
                Ok(())
            }
        }
        fn remount_ro_noatime(&self, _dir: &Path) -> io::Result<()> {
            self.log.borrow_mut().push("ro");
            let mut once = self.fail_ro_once.borrow_mut();
            if *once {
                *once = false;
                Err(io::Error::other("injected ro failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn guard_restores_ro_on_drop_and_skip_on_same_fs() {
        let d = tempfile::tempdir().unwrap();
        let ops_sep = MockOps::new(true);
        {
            let g = BootRwGuard::acquire(d.path(), &ops_sep).unwrap();
            assert!(g.did_remount());
        }
        assert_eq!(*ops_sep.log.borrow(), vec!["rw", "sync", "ro"]);

        let ops_same = MockOps::new(false);
        {
            let g = BootRwGuard::acquire(d.path(), &ops_same).unwrap();
            assert!(!g.did_remount());
        }
        assert!(ops_same.log.borrow().is_empty());
    }

    #[test]
    fn atomic_write_maintains_previous_bak_and_rejects_traversal() {
        let d = tempfile::tempdir().unwrap();
        write_boot_file_atomic_with_bak(d.path(), "fde.hdr", b"v1-header", 0o600).unwrap();
        assert_eq!(fs::read(d.path().join("fde.hdr")).unwrap(), b"v1-header");
        assert_eq!(fs::read(d.path().join("fde.hdr.bak")).unwrap(), b"v1-header");

        write_boot_file_atomic_with_bak(d.path(), "fde.hdr", b"v2-header", 0o600).unwrap();
        assert_eq!(fs::read(d.path().join("fde.hdr")).unwrap(), b"v2-header");
        assert_eq!(fs::read(d.path().join("fde.hdr.bak")).unwrap(), b"v1-header");

        assert!(write_boot_file_atomic_with_bak(d.path(), "../evil", b"x", 0o600).is_err());
        assert!(validate_single_component("fde.hdr").is_ok());
        assert!(validate_single_component("").is_err());
        assert!(validate_single_component(".").is_err());
        assert!(validate_single_component("..").is_err());
        assert!(validate_single_component("a/b").is_err());
        assert!(validate_single_component("a\\b").is_err());
        assert!(validate_single_component("a\0b").is_err());
    }

    #[test]
    fn guard_still_remounts_ro_when_sync_fails() {
        let d = tempfile::tempdir().unwrap();
        let mut ops = MockOps::new(true);
        ops.fail_sync = true;
        let g = BootRwGuard::acquire(d.path(), &ops).unwrap();
        assert!(g.commit_ro().is_err());
        assert_eq!(*ops.log.borrow(), vec!["rw", "sync", "ro"]);
    }

    #[test]
    fn guard_retries_ro_on_drop_if_commit_ro_remount_fails() {
        let d = tempfile::tempdir().unwrap();
        let ops = MockOps::new(true);
        *ops.fail_ro_once.borrow_mut() = true;
        let g = BootRwGuard::acquire(d.path(), &ops).unwrap();
        assert!(g.commit_ro().is_err());
        assert_eq!(*ops.log.borrow(), vec!["rw", "sync", "ro", "sync", "ro"]);
    }
}
