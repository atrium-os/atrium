//! tactus-console — hands the PS/2 keyboard between the console and
//! tactusd (docs/spec/atrium-input.md §3.2). Runs as root, unjailed, and
//! does nothing else.
//!
//! At boot the console's keyboard multiplexer (kbdmux) holds `atkbd0`, so
//! tactusd cannot open `/dev/atkbd0`. While tactusd is up this releases
//! atkbd0 from kbdmux (`KBRELKBD`, what `kbdcontrol -A atkbd0` does) and
//! tactusd opens it in `K_RAW`; when tactusd goes away, its fd closes and
//! this gives atkbd0 back to kbdmux (`KBADDKBD`), so the console always
//! has the built-in keyboard when Tactus is not running.
//!
//! A USB or I2C keyboard feeds tactusd and the console at the same time
//! (§3.1). So that what is typed on the desktop is not also typed into the
//! text login behind it, this holds `/dev/ttyv8`, a text screen that has no
//! login, as the one in front while tactusd is up: its keys come as bare key
//! codes (`K_CODE`), which also turns the console's own shortcuts off
//! (Alt-F1, Ctrl-Alt-Del), and are read and dropped. When tactusd goes away
//! the shortcuts work again, and Alt-F1 leads to the text login.
//!
//! "tactusd is up" is a connection to its socket (root is an allowed
//! peer). The events that arrive on it are read and dropped, never kept
//! or logged.
//!
//! Usage: tactus-console [--socket PATH] [--tty /dev/ttyv0] [--keyboard atkbd0] [--desk-tty /dev/ttyv8]

#![deny(clippy::undocumented_unsafe_blocks)]

use std::os::unix::net::UnixStream;
use std::time::Duration;

const DEFAULT_SOCKET: &str = "/atrium/sockets/tactus/tactus.sock";

#[cfg(target_os = "freebsd")]
mod mux {
    use std::os::unix::io::AsRawFd;

    // sys/kbio.h: _IOW('K', 68/69, keyboard_info_t), 36 bytes.
    const KBADDKBD: libc::c_ulong = 0x8024_4b44;
    const KBRELKBD: libc::c_ulong = 0x8024_4b45;

    #[repr(C)]
    struct KeyboardInfo {
        kb_index: libc::c_int,
        kb_name: [u8; 16],
        kb_unit: libc::c_int,
        kb_type: libc::c_int,
        kb_config: libc::c_int,
        kb_flags: libc::c_int,
    }

    /// `atkbd0` into (true) or out of (false) the console's kbdmux, through
    /// vt's ioctl on `tty`.
    pub fn set(tty: &str, keyboard: &str, add: bool) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let split = keyboard.find(|c: char| c.is_ascii_digit()).unwrap_or(keyboard.len());
        let (name, unit) = keyboard.split_at(split);
        let mut ki = KeyboardInfo { kb_index: 0, kb_name: [0; 16], kb_unit: unit.parse().unwrap_or(0), kb_type: 0, kb_config: 0, kb_flags: 0 };
        let n = name.len().min(15);
        ki.kb_name[..n].copy_from_slice(&name.as_bytes()[..n]);
        let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(tty)?;
        let req = if add { KBADDKBD } else { KBRELKBD };
        // SAFETY: ki is a valid keyboard_info_t for the call.
        if unsafe { libc::ioctl(f.as_raw_fd(), req, &mut ki as *mut KeyboardInfo) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(target_os = "freebsd"))]
mod mux {
    pub fn set(_tty: &str, _keyboard: &str, _add: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "kbdmux is FreeBSD's"))
    }
}

/// The desktop's own text screen: nothing is written on it, and what is typed on it is dropped.
#[cfg(target_os = "freebsd")]
mod desk {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    // sys/consio.h, sys/kbio.h: _IOWINT('v', 5), _IOR('v', 7, int), _IOWINT('K', 7).
    const VT_ACTIVATE: libc::c_ulong = 0x2004_7605;
    const VT_GETACTIVE: libc::c_ulong = 0x4004_7607;
    const KDSKBMODE: libc::c_ulong = 0x2004_4b07;
    const K_XLATE: libc::c_int = 1;
    const K_CODE: libc::c_int = 2;

    pub struct Desk {
        tty: std::fs::File,
        /// Its number for VT_ACTIVATE: ttyv0 is 1.
        window: libc::c_int,
    }

    impl Desk {
        /// Opens `path` (`/dev/ttyvN`) and starts dropping what is typed on it. None where there is no such screen.
        pub fn open(path: &str) -> Option<Self> {
            use std::os::unix::fs::OpenOptionsExt;
            let window = libc::c_int::from_str_radix(path.strip_prefix("/dev/ttyv")?, 16).ok()? + 1;
            let tty = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(path).ok()?;
            // SAFETY: an all-zero termios is a valid value for tcgetattr to fill in.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: tty is open and t outlives the calls.
            let raw = unsafe {
                libc::tcgetattr(tty.as_raw_fd(), &mut t) == 0 && {
                    libc::cfmakeraw(&mut t);
                    libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &t) == 0
                }
            };
            if !raw {
                // Not raw, it would show what is typed on it.
                return None;
            }
            let mut keys = tty.try_clone().ok()?;
            std::thread::spawn(move || {
                let mut b = [0u8; 64];
                loop {
                    if !matches!(keys.read(&mut b), Ok(n) if n > 0) {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
            });
            Some(Self { tty, window })
        }

        /// In front, with bare key codes (`on`); or the console's shortcuts back, the screen as it is.
        pub fn hold(&self, on: bool) -> std::io::Result<()> {
            let fd = self.tty.as_raw_fd();
            let done = |r: libc::c_int| if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) };
            // SAFETY: KDSKBMODE takes its int by value.
            done(unsafe { libc::ioctl(fd, KDSKBMODE, if on { K_CODE } else { K_XLATE }) })?;
            let mut front: libc::c_int = 0;
            // SAFETY: VT_GETACTIVE writes one int to front.
            done(unsafe { libc::ioctl(fd, VT_GETACTIVE, &mut front as *mut libc::c_int) })?;
            // Only when it is not in front already: a switch paints the screen black, over the desktop's picture.
            if on && front != self.window {
                // SAFETY: VT_ACTIVATE takes its int by value.
                done(unsafe { libc::ioctl(fd, VT_ACTIVATE, self.window) })?;
            }
            Ok(())
        }
    }
}

#[cfg(not(target_os = "freebsd"))]
mod desk {
    pub struct Desk;
    impl Desk {
        pub fn open(_path: &str) -> Option<Self> {
            None
        }
        pub fn hold(&self, _on: bool) -> std::io::Result<()> {
            Ok(())
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str, d: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| d.into());
    let sock = arg("--socket", DEFAULT_SOCKET);
    let tty = arg("--tty", "/dev/ttyv0");
    let kbd = arg("--keyboard", "atkbd0");
    let desk = desk::Desk::open(&arg("--desk-tty", "/dev/ttyv8"));
    if desk.is_none() {
        eprintln!("tactus-console: no text screen to put in front: keys may also reach a text login");
    }
    let hold = |on: bool| {
        if let Some(Err(e)) = desk.as_ref().map(|d| d.hold(on)) {
            eprintln!("tactus-console: the desktop's text screen: {e}");
        }
    };
    let mut said = false;
    // The console has the keyboard until tactusd is seen.
    let _ = mux::set(&tty, &kbd, true);
    loop {
        if let Ok(mut c) = UnixStream::connect(&sock) {
            if tactus::wire::read(&mut c).is_ok() {
                hold(true);
                match mux::set(&tty, &kbd, false) {
                    Ok(()) => eprintln!("tactus-console: {kbd} to tactusd"),
                    Err(e) => eprintln!("tactus-console: release {kbd} from kbdmux: {e}"),
                }
                said = false;
                // Drop everything until tactusd goes away.
                while tactus::wire::read(&mut c).is_ok() {}
                hold(false);
                match mux::set(&tty, &kbd, true) {
                    Ok(()) => eprintln!("tactus-console: tactusd gone; {kbd} back to the console"),
                    Err(e) => eprintln!("tactus-console: add {kbd} to kbdmux: {e}"),
                }
            }
        } else if !said {
            eprintln!("tactus-console: waiting for tactusd at {sock}");
            said = true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
