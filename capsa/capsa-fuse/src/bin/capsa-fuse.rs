//! atrium-capsa-fuse: serve one removable FAT/exFAT partition over FUSE.
//!
//! ```text
//! atrium-capsa-fuse --dev-fd N --fuse-fd M [--uid U --gid G] [--ro]
//! atrium-capsa-fuse --dev PATH --fuse-fd M ...
//!     [--control-fd N]    grants arrive on N, a Unix socket (§4.8)
//! ```
//!
//! In Atrium jaild opens the partition and `/dev/fuse`, mounts fusefs on
//! the session's media directory from outside the jail, and starts this in
//! a jail with only those two descriptors (docs/spec/device-assignment.md
//! §4.6). FAT12/16/32 and exFAT are served read-write unless `--ro`;
//! Tessera read-only.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::File;
use std::os::fd::FromRawFd;
use std::process::ExitCode;

use capsa_fat::exfat::ExVolume;
use capsa_fat::{Aligned, BlockDev, Error, Volume};
use capsa_fuse::server::serve_with;
use capsa_fuse::Options;
use std::os::unix::net::UnixStream;

fn usage() -> ExitCode {
    eprintln!("usage: atrium-capsa-fuse (--dev PATH | --dev-fd N) --fuse-fd N [--uid U] [--gid G] [--ro] [--umask OCTAL]");
    ExitCode::from(2)
}

/// Sector size and length of a disk device, or of a plain file.
fn geometry(f: &File) -> (u64, u64) {
    #[cfg(target_os = "freebsd")]
    {
        use std::os::fd::AsRawFd;
        const DIOCGSECTORSIZE: libc::c_ulong = 0x4004_6480;
        const DIOCGMEDIASIZE: libc::c_ulong = 0x4008_6481;
        let (mut ss, mut ms): (libc::c_uint, libc::off_t) = (0, 0);
        // SAFETY: both ioctls fill the integer we pass; on a non-disk they fail.
        let ok = unsafe { libc::ioctl(f.as_raw_fd(), DIOCGSECTORSIZE, &mut ss) == 0 && libc::ioctl(f.as_raw_fd(), DIOCGMEDIASIZE, &mut ms) == 0 };
        if ok && ss > 0 && ms > 0 {
            return (u64::from(ss), ms as u64);
        }
    }
    (512, f.metadata().map(|m| m.len()).unwrap_or(0))
}

fn main() -> ExitCode {
    let mut dev: Option<File> = None;
    let mut fuse: Option<File> = None;
    let mut opts = Options::default();
    let mut control: Option<UnixStream> = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = || it.next();
        let fd = |v: Option<String>| v.and_then(|s| s.parse::<i32>().ok()).filter(|&n| n > 2);
        match a.as_str() {
            "--dev-fd" => match fd(val()) {
                // SAFETY: the caller handed us this descriptor and nothing else owns it.
                Some(n) => dev = Some(unsafe { File::from_raw_fd(n) }),
                None => return usage(),
            },
            "--dev" => match val().map(|p| std::fs::OpenOptions::new().read(true).write(true).open(&p).or_else(|_| File::open(&p))) {
                Some(Ok(f)) => dev = Some(f),
                _ => return usage(),
            },
            "--fuse-fd" => match fd(val()) {
                // SAFETY: the caller handed us this descriptor and nothing else owns it.
                Some(n) => fuse = Some(unsafe { File::from_raw_fd(n) }),
                None => return usage(),
            },
            "--uid" => match val().and_then(|s| s.parse().ok()) {
                Some(u) => opts.uid = u,
                None => return usage(),
            },
            "--gid" => match val().and_then(|s| s.parse().ok()) {
                Some(g) => opts.gid = g,
                None => return usage(),
            },
            "--ro" => opts.read_only = true,
            "--control-fd" => match fd(val()) {
                // SAFETY: the caller handed us this descriptor and nothing else owns it; jaild checked it is a socket.
                Some(n) => control = Some(unsafe { UnixStream::from_raw_fd(n) }),
                None => return usage(),
            },
            // Octal, e.g. 077: the volume is the owner's alone.
            "--umask" => match val().and_then(|s| u32::from_str_radix(&s, 8).ok()).filter(|m| *m <= 0o777) {
                Some(m) => opts.umask = m,
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    let (Some(dev), Some(fuse)) = (dev, fuse) else { return usage() };
    let (sector, len) = geometry(&dev);
    // Capability mode from here on (device-assignment.md §4.6): the two
    // descriptors are all this process ever touches again.
    #[cfg(target_os = "freebsd")]
    // SAFETY: cap_enter takes no arguments and only restricts this process.
    if unsafe { libc::cap_enter() } != 0 {
        eprintln!("atrium-capsa-fuse: cap_enter: {}", std::io::Error::last_os_error());
        return ExitCode::FAILURE;
    }
    let Ok(mut dev) = Aligned::new(dev, sector, len) else { return usage() };
    let mut head = [0u8; 11];
    if let Err(e) = dev.read_at(0, &mut head) {
        eprintln!("atrium-capsa-fuse: {e}");
        return ExitCode::FAILURE;
    }
    #[cfg(feature = "tessera")]
    if capsa_fuse::tessera::is_tessera(&mut dev) {
        // Read-only until Tessera's encryption can vouch for a disk.
        let r = match capsa_fuse::tessera::TesseraVolume::open(dev) {
            Ok(v) => serve_with(v, fuse, Options { read_only: true, ..opts }, control),
            Err(e) => return fail(e),
        };
        return match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("atrium-capsa-fuse: /dev/fuse: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let r = if &head[3..11] == b"EXFAT   " {
        match ExVolume::open(dev) {
            Ok(v) => serve_with(v, fuse, opts, control),
            Err(e) => return fail(e),
        }
    } else {
        match Volume::open(dev) {
            Ok(v) => serve_with(v, fuse, opts, control),
            Err(e) => return fail(e),
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("atrium-capsa-fuse: /dev/fuse: {e}");
            ExitCode::FAILURE
        }
    }
}

fn fail(e: Error) -> ExitCode {
    eprintln!("atrium-capsa-fuse: {e}");
    ExitCode::FAILURE
}
