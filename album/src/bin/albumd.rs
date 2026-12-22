//! albumd: one persona's Album. Installed, portcullisd launches it in its
//! jail with that persona's store at /store and hands it the listener;
//! only the Contacts instance of that person and persona is answered.
//! Standalone (tests), the same comes from ALBUM_* variables.

#![deny(clippy::undocumented_unsafe_blocks)]

use album::{store::Store, wire};
use portcullis_peer::{AppRegistry, DEFAULT_REGISTRY};
use std::{
    env, fs, io,
    os::{
        fd::AsRawFd,
        unix::{fs::FileTypeExt, net::UnixListener},
    },
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const CONTACTS: &str = "org.atrium.contacts";

fn required(key: &str) -> io::Result<String> {
    env::var(key).ok().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::other(format!("missing {key}")))
}

fn publisher(hex: &str) -> io::Result<[u8; 32]> {
    let mut out = [0; 32];
    if hex.len() != 64 || !hex.is_ascii() {
        return Err(io::Error::other("invalid Contacts publisher"));
    }
    for (i, b) in out.iter_mut().enumerate() {
        let pair = hex.get(i * 2..i * 2 + 2).ok_or_else(|| io::Error::other("invalid Contacts publisher"))?;
        *b = u8::from_str_radix(pair, 16).map_err(|_| io::Error::other("invalid Contacts publisher"))?;
    }
    Ok(out)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)).unwrap_or(0)
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let installed = !args.is_empty();
    let (user, name, hex, registry, store_dir, socket, read_socket) = match args.as_slice() {
        [mode, user, name, signer] if mode == "--installed" => (
            user.clone(), name.clone(), signer.clone(),
            "/registry".into(), "/store".into(), "/endpoint/contacts.sock".into(),
            Some("/endpoint/read/contacts-read.sock".to_string()),
        ),
        [] => (
            required("ALBUM_USER")?, required("ALBUM_PERSONA")?, required("ALBUM_PUBLISHER")?,
            env::var("ALBUM_REGISTRY").unwrap_or_else(|_| DEFAULT_REGISTRY.into()),
            required("ALBUM_STORE")?, required("ALBUM_SOCKET")?,
            env::var("ALBUM_READ_SOCKET").ok().filter(|s| !s.is_empty()),
        ),
        _ => return Err(io::Error::other("invalid Album launch arguments")),
    };
    let persona = match name.as_str() {
        "personal" => None,
        named if portcullis_peer::valid_person_persona(named) => Some(named),
        _ => return Err(io::Error::other("invalid Album persona")),
    };
    let publisher = publisher(&hex)?;
    let mut store = Store::open(Path::new(&store_dir)).map_err(|e| io::Error::other(e.to_string()))?;
    let open = |socket: &str| -> io::Result<UnixListener> {
        if installed {
            let (listener, origin) = atrium_listen::listener(socket)?;
            if origin != atrium_listen::Origin::Inherited {
                return Err(io::Error::other("Album needs its supervisor's socket"));
            }
            return Ok(listener);
        }
        // A standalone test owns this endpoint directory and the store lock.
        match fs::symlink_metadata(socket) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(socket)?,
            Ok(_) => return Err(io::Error::other("expected a Contacts socket")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        UnixListener::bind(socket)
    };
    let listener = open(&socket)?;
    // The read-only socket (contacts.md §14, C3-L1): the same peer check,
    // and only requests that change nothing.
    let reader = read_socket.as_deref().map(open).transpose()?;
    let mut purged = 0i64;
    let mut known: Option<((u64, u64, i64, i64, i64, i64), AppRegistry)> = None;
    let mut refused_said = i64::MIN / 2;
    loop {
        let read_only = match &reader {
            None => false,
            Some(r) => match ready(&listener, r) {
                Ok(read_only) => read_only,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            },
        };
        let accepted = if read_only { reader.as_ref().map(UnixListener::accept) } else { Some(listener.accept()) };
        let (mut conn, _) = match accepted {
            Some(Ok(c)) => c,
            Some(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Some(Err(e)) => return Err(e),
            None => continue,
        };
        let Ok((uid, _)) = portcullis_peer::uid_gid(conn.as_raw_fd()) else { continue };
        // Read again whenever it changed: a reinstalled Contacts changes
        // uid. Unchanged (same size, change time and inode), the last
        // reading stands, so a burst of connections doesn't re-parse it.
        let stamp = fs::metadata(&registry).ok().map(|m| {
            use std::os::unix::fs::MetadataExt;
            (m.ino(), m.len(), m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec())
        });
        if stamp.is_none() || stamp != known.as_ref().map(|k| k.0) {
            known = match (stamp, AppRegistry::load(&registry)) {
                (Some(s), Ok(b)) => Some((s, b)),
                _ => {
                    eprintln!("albumd: the launch registry is unavailable");
                    None
                }
            };
        }
        let Some((_, bindings)) = known.as_ref() else { continue };
        if bindings.uid_for_instance(&user, CONTACTS, Some(&publisher), persona) != Some(uid) {
            // Said at most once a minute, so a registry or publisher
            // mismatch shows in the log without a peer filling it.
            let t = now();
            if t - refused_said >= 60 {
                refused_said = t;
                eprintln!("albumd: refused uid {uid}: not this person's and persona's Contacts");
            }
            continue;
        }
        let t = now();
        if t - purged > 3600 {
            purged = t;
            if let Err(e) = store.purge(t) {
                eprintln!("albumd: Recently deleted not emptied: {e}");
            }
        }
        let served = if read_only { wire::serve_read(&mut conn, &mut store) } else { wire::serve(&mut conn, &mut store, t) };
        if let Err(e) = served {
            eprintln!("albumd: reply failed ({:?})", e.kind());
        }
    }
}

/// Wait for a connection on either listener; true when it is on the
/// read-only one. The writing socket goes first when both have one.
fn ready(main: &UnixListener, read: &UnixListener) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd { fd: main.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    // SAFETY: `fds` is a live array of two pollfd and the count says two;
    // poll writes only their `revents`.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fds[0].revents == 0 && fds[1].revents != 0)
}
