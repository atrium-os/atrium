//! The `screenshot` command (docs/spec/screenshot.md §6), for a workspace:
//! it asks Forum for a picture on the capture socket, the person chooses
//! and presses Take on Forum's overlay, and the picture comes back on the
//! same connection as one sealed memfd, written here as a PNG.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use forum_ctl::FromCapture;

use crate::{encode_png, read_capture, Refused};

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub out: Option<PathBuf>,
    pub json: bool,
    /// Write over a file already there.
    pub force: bool,
}

pub const USAGE: &str = "usage: screenshot [-o FILE.png] [--force] [--json]";

pub fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args { out: None, json: false, force: false };
    let mut it = args.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-o" | "--output" => {
                let p = it.next().ok_or("-o needs a file name")?;
                if a.out.replace(PathBuf::from(p)).is_some() {
                    return Err("one -o only".into());
                }
            }
            "--json" => a.json = true,
            "--force" => a.force = true,
            // The overlay starts on the whole screen: a workspace has no window.
            "--screen" => {}
            "--window" | "--area" | "--delay" => return Err(format!("{x} isn't there yet: choose on Forum's overlay")),
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("{other}? {USAGE}")),
        }
    }
    Ok(a)
}

/// Why the capture socket can't be reached, in words that say what to do.
/// `mounted`: its folder is there (the workspace has screenshots on).
pub fn unreachable(mounted: bool, e: &std::io::Error) -> String {
    if mounted {
        format!("Forum's screenshot service isn't answering ({e})")
    } else {
        "screenshots are off here. In a workspace, turn them on from outside it: \
         `portcullis workspace set NAME --screenshots on` (it restarts the workspace). \
         Anywhere else, press Print Screen."
            .into()
    }
}

/// How an ask ended, from the command's side.
#[derive(Debug)]
pub enum Got {
    Picture { width: u32, height: u32, file: File },
    Cancelled,
    Denied(String),
}

/// The longest answer frame read (Forum's answers are a few bytes).
const MAX_ANSWER: usize = 4096;

/// Read Forum's one answer on `s`: its frame, and with `Picture` the one
/// descriptor sent alongside. Anything else is an error; a descriptor with
/// any other answer is closed.
pub fn answer(s: &mut std::os::unix::net::UnixStream) -> Result<Got, String> {
    let mut buf = vec![0u8; MAX_ANSWER];
    let first = atrium_fdpass::recv(s.as_raw_fd(), &mut buf, 1).map_err(|e| format!("Forum: {e}"))?;
    if first.n == 0 {
        return Err("Forum closed the connection without an answer".into());
    }
    let mut have = first.n;
    while have < 4 {
        let n = s.read(&mut buf[have..]).map_err(|e| format!("Forum: {e}"))?;
        if n == 0 {
            return Err("Forum's answer was cut short".into());
        }
        have += n;
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len == 0 || len > MAX_ANSWER - 4 {
        return Err("Forum's answer is not one this command knows".into());
    }
    while have < 4 + len {
        let n = s.read(&mut buf[have..4 + len]).map_err(|e| format!("Forum: {e}"))?;
        if n == 0 {
            return Err("Forum's answer was cut short".into());
        }
        have += n;
    }
    if have != 4 + len {
        return Err("Forum sent more than one answer".into());
    }
    let msg: FromCapture = forum_ctl::decode(&buf[4..4 + len]).map_err(|_| "Forum's answer is not one this command knows".to_string())?;
    let mut fds = first.fds;
    match msg {
        FromCapture::Picture { width, height } if fds.len() == 1 => {
            let fd = fds.remove(0);
            Ok(Got::Picture { width, height, file: File::from(fd) })
        }
        FromCapture::Picture { .. } => Err("Forum's picture came without its file".into()),
        FromCapture::Cancelled => Ok(Got::Cancelled),
        FromCapture::Denied { message } => Ok(Got::Denied(clean(&message))),
        FromCapture::Taken { .. } => Err("Forum sent the picture somewhere else".into()),
    }
}

/// Forum's words, without control characters and at most 200 of them.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !atrium_chrome::is_bidi_control(*c)).take(200).collect()
}

/// The PNG of the picture in `file`, checked as the app checks one.
pub fn png_of(file: &File, width: u32, height: u32) -> Result<Vec<u8>, Refused> {
    let rgba = read_capture(file, width, height)?;
    encode_png(width, height, &rgba).map_err(Refused::Read)
}

/// Write `png` to `path`: a new file, or over one with `force`.
pub fn write_png(path: &std::path::Path, png: &[u8], force: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true);
    if force {
        o.create(true).truncate(true);
    } else {
        o.create_new(true);
    }
    let mut f = o.open(path)?;
    f.write_all(png)?;
    f.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn args(a: &[&str]) -> Result<Args, String> {
        parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_arguments() {
        assert_eq!(args(&["-o", "a.png", "--json"]), Ok(Args { out: Some("a.png".into()), json: true, force: false }));
        assert_eq!(args(&[]).map(|a| a.out), Ok(None));
        assert!(args(&["-o"]).is_err());
        assert!(args(&["-o", "a", "-o", "b"]).is_err());
        assert!(args(&["--delay", "3"]).is_err());
        assert!(args(&["--bogus"]).is_err());
    }

    fn frame(m: &FromCapture) -> Vec<u8> {
        let b = forum_ctl::encode(m).unwrap();
        let mut f = (b.len() as u32).to_le_bytes().to_vec();
        f.extend_from_slice(&b);
        f
    }

    #[test]
    fn the_picture_comes_with_its_frame() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let file = tempfile();
        atrium_fdpass::send_on(&a, &frame(&FromCapture::Picture { width: 2, height: 1 }), &[file.as_raw_fd()]).unwrap();
        assert!(matches!(answer(&mut b), Ok(Got::Picture { width: 2, height: 1, .. })));

        let (a, mut b) = UnixStream::pair().unwrap();
        atrium_fdpass::send_on(&a, &frame(&FromCapture::Picture { width: 2, height: 1 }), &[]).unwrap();
        assert!(answer(&mut b).is_err(), "no descriptor");

        let (a, mut b) = UnixStream::pair().unwrap();
        atrium_fdpass::send_on(&a, &frame(&FromCapture::Denied { message: "no\u{1b}[2J\u{202e}pe".into() }), &[file.as_raw_fd()]).unwrap();
        assert!(matches!(answer(&mut b), Ok(Got::Denied(m)) if m == "no[2Jpe"), "words cleaned, descriptor closed");

        let (a, mut b) = UnixStream::pair().unwrap();
        atrium_fdpass::send_on(&a, &frame(&FromCapture::Taken { width: 1, height: 1 }), &[]).unwrap();
        assert!(answer(&mut b).is_err(), "a picture sent elsewhere is not this command's");

        let (a, mut b) = UnixStream::pair().unwrap();
        atrium_fdpass::send_on(&a, &(u32::MAX).to_le_bytes(), &[]).unwrap();
        assert!(answer(&mut b).is_err(), "a length past the bound");

        let (a, mut b) = UnixStream::pair().unwrap();
        let mut two = frame(&FromCapture::Cancelled);
        two.extend(frame(&FromCapture::Cancelled));
        atrium_fdpass::send_on(&a, &two, &[]).unwrap();
        assert!(answer(&mut b).is_err(), "one answer only");

        let (a, mut b) = UnixStream::pair().unwrap();
        atrium_fdpass::send_on(&a, &frame(&FromCapture::Cancelled), &[]).unwrap();
        assert!(matches!(answer(&mut b), Ok(Got::Cancelled)));
    }

    fn tempfile() -> File {
        let p = std::env::temp_dir().join(format!("shot-cli-{}", std::process::id()));
        let f = File::create(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        f
    }

    #[test]
    fn with_screenshots_off_it_says_how_to_turn_them_on() {
        let e = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(unreachable(false, &e).contains("--screenshots on") && unreachable(false, &e).contains("Print Screen"));
        assert!(!unreachable(true, &e).contains("--screenshots"));
    }

    #[test]
    fn an_existing_file_is_kept_unless_forced() {
        let p = std::env::temp_dir().join(format!("shot-cli-out-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&p);
        write_png(&p, b"one", false).unwrap();
        assert!(write_png(&p, b"two", false).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        write_png(&p, b"three", true).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"three");
        let _ = std::fs::remove_file(&p);
    }
}
