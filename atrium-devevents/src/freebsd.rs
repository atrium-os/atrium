//! FreeBSD backend: parse `devd(8)` notifications from the
//! seqpacket pipe.
//!
//! devd is the FreeBSD userspace daemon that reads kernel newbus
//! events from `/dev/devctl` and republishes them in a parseable
//! line format. We only care about the cdev (devfs) lifecycle
//! subset — when `/dev/hidrawN`, `/dev/dspN`, etc. appear and
//! disappear. The rest (USB attach/detach, PCI probe) is interesting
//! for diagnostics but a layer above what consumers want.
//!
//! Two pipes exist:
//!
//!   /var/run/devd.pipe            — SOCK_STREAM, line-terminated
//!   /var/run/devd.seqpacket.pipe  — SOCK_SEQPACKET, one event per
//!                                   recv()
//!
//! We use the seqpacket variant — message boundaries from the
//! kernel match recv boundaries, no need to scan for newlines.
//!
//! Notification format (the subset we care about):
//!
//!   !system=DEVFS subsystem=CDEV type=CREATE cdev=hidraw0
//!   !system=DEVFS subsystem=CDEV type=DESTROY cdev=hidraw0
//!
//! Plus the older simple form (still emitted for some events):
//!
//!   +ugen0.4 at port=4 ... on usbus0
//!   -ugen0.4 at ...
//!
//! For DEVFS+CDEV events we synthesize `/dev/<cdev>` as the devnode.
//! Other events come through as `Event::Other { raw }`.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::Path;

use crate::Event;

const DEVD_PIPE: &str = "/var/run/devd.seqpacket.pipe";
const MAX_MSG: usize = 8192;

pub struct DeviceWatcher {
    sock: UnixDatagram,
}

impl DeviceWatcher {
    /// Connect to devd's seqpacket pipe. Fails if devd isn't
    /// running (typically only an issue inside heavily-stripped
    /// jails — desktop systems always have it).
    pub fn open() -> io::Result<Self> {
        // SAFETY: `socket` creates a fresh SEQPACKET descriptor checked for `< 0` before wrapping in `UnixDatagram`.
        let sock = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
            if fd < 0 { return Err(io::Error::last_os_error()); }
            std::os::fd::FromRawFd::from_raw_fd(fd)
        };
        let sock: UnixDatagram = sock;
        // devd drops a message a client has no room for, and a burst (a
        // USB stick going: umass, da, its GEOM names) can outrun a reader
        // busy for a moment: room for a few thousand. Best effort: the
        // kernel caps it at kern.ipc.maxsockbuf.
        let room: libc::c_int = 1 << 20;
        // SAFETY: `sock` is a live socket; the option value is a c_int on
        // the stack, passed with its size.
        unsafe {
            libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF,
                (&room as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
        }
        sock.connect(Path::new(DEVD_PIPE))?;
        Ok(Self { sock })
    }

    /// The receive buffer the kernel granted (it caps the 1 MiB asked
    /// for at kern.ipc.maxsockbuf), for the daemon's log.
    pub fn recv_room(&self) -> io::Result<usize> {
        let mut v: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `v` and `len` are live locals of the sizes passed.
        let r = unsafe { libc::getsockopt(self.sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&mut v as *mut libc::c_int).cast(), &mut len) };
        if r < 0 { return Err(io::Error::last_os_error()); }
        usize::try_from(v).map_err(|_| io::Error::other("negative SO_RCVBUF"))
    }

    /// Block for the next event. Use `as_raw_fd` + `kqueue(EVFILT_READ)`
    /// to multiplex with other fds.
    pub fn recv(&self) -> io::Result<Event> {
        let mut buf = vec![0u8; MAX_MSG];
        let n = self.sock.recv(&mut buf)?;
        buf.truncate(n);
        Ok(parse(&buf))
    }

    /// The next devd line, unparsed (for [`crate::devctl::parse_line`]).
    pub fn recv_line(&self) -> io::Result<String> {
        let mut buf = vec![0u8; MAX_MSG];
        let n = self.sock.recv(&mut buf)?;
        buf.truncate(n);
        Ok(String::from_utf8_lossy(&buf).trim_end_matches(['\0', '\n']).to_string())
    }

    /// Non-blocking variant. Returns `Ok(None)` if no event is
    /// pending, mirroring `try_recv` semantics elsewhere in Atrium.
    pub fn try_recv(&self) -> io::Result<Option<Event>> {
        self.sock.set_nonblocking(true)?;
        let mut buf = vec![0u8; MAX_MSG];
        let r = self.sock.recv(&mut buf);
        self.sock.set_nonblocking(false)?;
        match r {
            Ok(n) => { buf.truncate(n); Ok(Some(parse(&buf))) }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl AsRawFd for DeviceWatcher {
    fn as_raw_fd(&self) -> RawFd { self.sock.as_raw_fd() }
}

fn parse(bytes: &[u8]) -> Event {
    /* devd messages are ASCII; lossy decode is safe — anything non-
     * ASCII means a corrupt frame and surfaces as Other. */
    let s = String::from_utf8_lossy(bytes).trim_end_matches(['\0', '\n']).to_string();

    /* Notify form: '!system=A subsystem=B type=C k=v...'
     * We extract DEVFS+CDEV CREATE/DESTROY specifically. */
    if let Some(rest) = s.strip_prefix('!') {
        let mut system = None;
        let mut subsystem = None;
        let mut typ = None;
        let mut cdev = None;
        for kv in rest.split_whitespace() {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "system"    => system = Some(v),
                    "subsystem" => subsystem = Some(v),
                    "type"      => typ = Some(v),
                    "cdev"      => cdev = Some(v),
                    _ => {}
                }
            }
        }
        if system == Some("DEVFS") && subsystem == Some("CDEV") {
            if let Some(name) = cdev {
                let devnode = format!("/dev/{name}");
                return match typ {
                    Some("CREATE")  => Event::Added   { devnode },
                    Some("DESTROY") => Event::Removed { devnode },
                    _ => Event::Other { raw: s },
                };
            }
        }
        if let Some(ev) = crate::acpi::AcpiEvent::parse_devd_line(&s) {
            return Event::Acpi(ev);
        }
    }
    Event::Other { raw: s }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AcpiEvent;

    #[test]
    fn parse_create() {
        let m = parse(b"!system=DEVFS subsystem=CDEV type=CREATE cdev=hidraw0");
        match m {
            Event::Added { devnode } => assert_eq!(devnode, "/dev/hidraw0"),
            _ => panic!("expected Added, got {m:?}"),
        }
    }

    #[test]
    fn parse_destroy() {
        let m = parse(b"!system=DEVFS subsystem=CDEV type=DESTROY cdev=hidraw0");
        match m {
            Event::Removed { devnode } => assert_eq!(devnode, "/dev/hidraw0"),
            _ => panic!("expected Removed, got {m:?}"),
        }
    }

    #[test]
    fn parse_other() {
        let m = parse(b"+ugen0.4 at port=4 on usbus0");
        match m {
            Event::Other { raw } => assert!(raw.starts_with('+')),
            _ => panic!("expected Other, got {m:?}"),
        }
    }

    #[test]
    fn parse_acpi() {
        let m = parse(b"!system=ACPI subsystem=Lid type=\\_SB_.LID_ notify=0x00\0");
        assert_eq!(m, Event::Acpi(AcpiEvent::Lid { open: false }));
    }
}
