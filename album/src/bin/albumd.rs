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
    let (user, name, hex, registry, store_dir, socket) = match args.as_slice() {
        [mode, user, name, signer] if mode == "--installed" => (
            user.clone(), name.clone(), signer.clone(),
            "/registry".into(), "/store".into(), "/endpoint/contacts.sock".into(),
        ),
        [] => (
            required("ALBUM_USER")?, required("ALBUM_PERSONA")?, required("ALBUM_PUBLISHER")?,
            env::var("ALBUM_REGISTRY").unwrap_or_else(|_| DEFAULT_REGISTRY.into()),
            required("ALBUM_STORE")?, required("ALBUM_SOCKET")?,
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
    let listener = if installed {
        let (listener, origin) = atrium_listen::listener(&socket)?;
        if origin != atrium_listen::Origin::Inherited {
            return Err(io::Error::other("Album needs its supervisor's socket"));
        }
        listener
    } else {
        // A standalone test owns this endpoint directory and the store lock.
        match fs::symlink_metadata(&socket) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(&socket)?,
            Ok(_) => return Err(io::Error::other("expected a Contacts socket")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        UnixListener::bind(socket)?
    };
    let mut purged = 0i64;
    let mut refused_said = i64::MIN / 2;
    loop {
        let (mut conn, _) = match listener.accept() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let Ok((uid, _)) = portcullis_peer::uid_gid(conn.as_raw_fd()) else { continue };
        // Read each time: an uninstalled or reinstalled Contacts changes uid.
        let Ok(bindings) = AppRegistry::load(&registry) else {
            eprintln!("albumd: the launch registry is unavailable");
            continue;
        };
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
        if let Err(e) = wire::serve(&mut conn, &mut store, t) {
            eprintln!("albumd: reply failed ({:?})", e.kind());
        }
    }
}
