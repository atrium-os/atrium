//! A stand-in for sigillumd's client socket, for VM checks of the path a
//! yes on Sigillum's sheet takes through arcad (passwords.md §13). Not
//! shipped.
//!
//! ```text
//! sigillum-stand-in SOCK DIR
//! ```
//!
//! Binds SOCK (0666, so arcad's uid can connect through its jail's mount),
//! prints `SERVING`, then answers each `VerifyUser` by DIR/sheet: `yes`
//! (Verified by passcode), `weak` (Verified, a plain sensor: below what a
//! verify-each-use item takes), `other` (Verified, strong, for another
//! ceremony), anything else or missing (Refused). Each
//! request is logged to DIR/sheets.log as `uid=PEER user=USER PURPOSE`.

use std::fs;
use std::io::{self, Write};
#[cfg(target_os = "freebsd")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;

use sigillum_proto::client::{Method, Refusal, Reply, Request, Strength, MAX_MESSAGE};

#[cfg(not(target_os = "freebsd"))]
fn peer_uid(_: &UnixStream) -> Option<u32> {
    None
}

#[cfg(target_os = "freebsd")]
fn peer_uid(c: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: a live socket descriptor and two out-parameters on the stack.
    (unsafe { libc::getpeereid(c.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

fn serve(sock: &Path, dir: &Path) -> io::Result<()> {
    let _ = fs::remove_file(sock);
    let l = UnixListener::bind(sock)?;
    fs::set_permissions(sock, fs::Permissions::from_mode(0o666))?;
    println!("SERVING");
    io::stdout().flush()?;
    for mut c in l.incoming().flatten() {
        let uid = peer_uid(&c);
        let Ok(Some(Request::VerifyUser(v))) = sigillum_proto::read_msg::<Request>(&mut c, MAX_MESSAGE) else { continue };
        if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(dir.join("sheets.log")) {
            let _ = writeln!(log, "uid={} user={} {:?}", uid.map_or("?".into(), |u| u.to_string()), v.user, v.purpose);
        }
        let answer = fs::read_to_string(dir.join("sheet")).unwrap_or_default();
        let reply = match answer.trim() {
            "yes" => Reply::Verified { ceremony: v.ceremony, method: Method::Passcode, strength: Strength::Passcode },
            "other" => Reply::Verified { ceremony: v.ceremony ^ 1, method: Method::Passcode, strength: Strength::Passcode },
            "weak" => Reply::Verified { ceremony: v.ceremony, method: Method::Passcode, strength: Strength::BiometricPlain },
            _ => Reply::Refused { ceremony: v.ceremony, reason: Refusal::NotAllowed },
        };
        let _ = sigillum_proto::write_msg(&mut c, &reply, MAX_MESSAGE);
    }
    Ok(())
}

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().collect();
    let [_, sock, dir] = a.as_slice() else {
        eprintln!("usage: sigillum-stand-in SOCK DIR");
        return ExitCode::from(2);
    };
    match serve(Path::new(sock), Path::new(dir)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sigillum-stand-in: {e}");
            ExitCode::FAILURE
        }
    }
}
