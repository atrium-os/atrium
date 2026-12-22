//! `/dev/tessera_backup` (tessera/backup.h, backup.md §12.9): the structs as
//! the kernel lays them out, and the calls. Every number the kernel answers
//! is checked before use; the kernel is trusted, a bad answer is still an
//! error, never a panic.

/// `struct tessera_bk_copy`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Copy {
    pub src_uuid: [u8; 16],
    pub domain: u64,
    pub dst_uuid: [u8; 16],
    pub generation: u64,
    pub blobs: u64,
    pub bytes: u64,
}

/// `struct tessera_bk_version`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Version {
    pub generation: u64,
    pub time_ns: u64,
    pub set: [u8; 32],
}

/// `struct tessera_bk_list`.
#[repr(C)]
#[derive(Debug)]
pub struct List {
    pub vol_uuid: [u8; 16],
    pub group: u64,
    pub domain: u64,
    pub cap: u32,
    pub n: u32,
    pub out: *mut Version,
    pub vol_bytes: u64,
    pub vol_free: u64,
}

/// `struct tessera_bk_retire`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Retire {
    pub vol_uuid: [u8; 16],
    pub group: u64,
    pub domain: u64,
    pub generation: u64,
}

/// `struct tessera_bk_restore`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Restore {
    pub vol_uuid: [u8; 16],
    pub group: u64,
    pub domain: u64,
    pub generation: u64,
    pub dir_fd: i32,
    pub pad: u32,
    pub inodes: u64,
}

const _: () = assert!(std::mem::size_of::<Copy>() == 64);
const _: () = assert!(std::mem::size_of::<Version>() == 48);
const _: () = assert!(std::mem::size_of::<Retire>() == 40);
const _: () = assert!(std::mem::size_of::<Restore>() == 56);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<List>() == 64);

/// A BK_LIST answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub versions: Vec<Version>,
    pub bytes: u64,
    pub free: u64,
}

/// The most versions BK_LIST answers at once (backup.h).
pub const LIST_MAX: u32 = 4096;
pub const PATH: &str = "/dev/tessera_backup";

const IOC_IN: u64 = 0x8000_0000;
const IOC_INOUT: u64 = 0xc000_0000;
/// FreeBSD's `_IOC(inout, 'B', n, len)`.
const fn ioc(inout: u64, n: u64, len: usize) -> u64 {
    inout | ((len as u64 & 0x1fff) << 16) | ((b'B' as u64) << 8) | n
}
pub const BK_COPY: u64 = ioc(IOC_INOUT, 1, std::mem::size_of::<Copy>());
pub const BK_LIST: u64 = ioc(IOC_INOUT, 2, std::mem::size_of::<List>());
pub const BK_RETIRE: u64 = ioc(IOC_IN, 3, std::mem::size_of::<Retire>());
pub const BK_RESTORE: u64 = ioc(IOC_INOUT, 4, std::mem::size_of::<Restore>());

/// What a copy or restore call answered: running (EAGAIN), done, or an
/// errno the caller reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<T> {
    Running,
    Done(T),
    Failed(i32),
}

/// Map an ioctl's result: EAGAIN is "still running".
pub fn step<T>(r: Result<T, i32>) -> Step<T> {
    match r {
        Ok(v) => Step::Done(v),
        Err(e) if e == libc::EAGAIN => Step::Running,
        Err(e) => Step::Failed(e),
    }
}

/// The versions in a BK_LIST answer, newest first as the kernel gives
/// them; `n` larger than what was asked for is a broken answer.
pub fn listed(buf: &[Version], n: u32) -> Result<&[Version], i32> {
    let n = usize::try_from(n).map_err(|_| libc::EIO)?;
    buf.get(..n).ok_or(libc::EIO)
}

#[cfg(target_os = "freebsd")]
pub use device::Device;

#[cfg(target_os = "freebsd")]
mod device {
    use super::*;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};

    /// One session: an open of the node (a copy and a restore belong to
    /// it, and closing it cancels them).
    pub struct Device(File);

    impl Device {
        pub fn open() -> io::Result<Device> {
            Ok(Device(std::fs::OpenOptions::new().read(true).write(true).open(PATH)?))
        }

        fn ioctl<T>(&self, cmd: u64, arg: &mut T) -> Result<(), i32> {
            // SAFETY: arg is a live #[repr(C)] struct whose size is the one
            // encoded in cmd (asserted above); the kernel writes only it,
            // and for BK_LIST the `out` buffer it names, which `list` sizes.
            let r = unsafe { libc::ioctl(self.0.as_raw_fd(), cmd as libc::c_ulong, arg as *mut T) };
            if r == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
            }
        }

        /// Start or poll a copy (EAGAIN while it runs).
        pub fn copy(&self, src: [u8; 16], domain: u64, dst: [u8; 16]) -> Step<Copy> {
            let mut c = Copy { src_uuid: src, domain, dst_uuid: dst, ..Copy::default() };
            step(self.ioctl(BK_COPY, &mut c).map(|()| c))
        }

        /// The versions of one domain of the group on `vol` (the domain by
        /// its id on the origin volume), newest first, and the disk's size
        /// and free bytes.
        pub fn list(&self, vol: [u8; 16], group: u64, domain: u64) -> Result<Listed, i32> {
            let mut buf = vec![Version::default(); LIST_MAX as usize];
            let mut l = List {
                vol_uuid: vol,
                group,
                domain,
                cap: LIST_MAX,
                n: 0,
                out: buf.as_mut_ptr(),
                vol_bytes: 0,
                vol_free: 0,
            };
            self.ioctl(BK_LIST, &mut l)?;
            Ok(Listed { versions: listed(&buf, l.n)?.to_vec(), bytes: l.vol_bytes, free: l.vol_free })
        }

        pub fn retire(&self, vol: [u8; 16], group: u64, domain: u64, generation: u64) -> Result<(), i32> {
            let mut r = Retire { vol_uuid: vol, group, domain, generation };
            self.ioctl(BK_RETIRE, &mut r)
        }

        /// Start a restore into `dir` (CAP_FSTAT only; the kernel closes it
        /// in this process's table on the first call), or poll it with -1.
        pub fn restore(&self, vol: [u8; 16], group: u64, domain: u64, generation: u64, dir: RawFd) -> Step<u64> {
            let mut r = Restore { vol_uuid: vol, group, domain, generation, dir_fd: dir, ..Restore::default() };
            step(self.ioctl(BK_RESTORE, &mut r).map(|()| r.inodes))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers backup.h's `_IOWR('B', 1, struct tessera_bk_copy)` and
    /// the rest make on FreeBSD (len 64, 64, 40, 56).
    #[test]
    fn ioctl_numbers() {
        assert_eq!(BK_COPY, 0xc040_4201);
        assert_eq!(BK_LIST, 0xc040_4202);
        assert_eq!(BK_RETIRE, 0x8028_4203);
        assert_eq!(BK_RESTORE, 0xc038_4204);
    }

    #[test]
    fn a_list_answer_is_bounded() {
        let buf = [Version::default(); 3];
        assert_eq!(listed(&buf, 2).unwrap().len(), 2);
        assert_eq!(listed(&buf, 3).unwrap().len(), 3);
        assert_eq!(listed(&buf, 4), Err(libc::EIO));
        assert_eq!(listed(&buf, u32::MAX), Err(libc::EIO));
    }

    #[test]
    fn eagain_is_running() {
        assert_eq!(step::<u8>(Err(libc::EAGAIN)), Step::Running);
        assert_eq!(step::<u8>(Err(libc::EPERM)), Step::Failed(libc::EPERM));
        assert_eq!(step(Ok(3u8)), Step::Done(3));
    }
}
