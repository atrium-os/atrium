//! The machine's root certificates in app jails (TLS.md, peregrinus.md §10.18).
//!
//! An app jail with a full network gets a folder holding one file, `cert.pem`, mounted
//! read-only at `/etc/ssl`. The folder is this machine's, and portcullisd brings the file up to
//! date from `/etc/ssl/cert.pem` before each such launch.
//!
//! A folder and not the file itself: a jail's root is a unionfs, which makes a new vnode for a
//! file at every lookup, so a mount on a file there exists and is never crossed. The app would
//! read the empty placeholder below it.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use portcullis_jail::JailConfig;

/// The folder that is mounted. jaild's policy lists it as a read-only source.
const PUBLISHED: &str = "/var/run/atrium/ssl";
/// The system store, and the places it may be or lead to: certctl's file and the one of the
/// package ca_root_nss.
const STORE: &str = "/etc/ssl/cert.pem";
const PLACES: [&str; 2] = [STORE, "/usr/local/share/certs/ca-root-nss.crt"];
/// A store is a few hundred kilobytes. What reads it in the jail has the same limit.
const MAX_BYTES: u64 = 4 << 20;

/// Give a jail with a full network the machine's root certificates. It comes with the network:
/// the file is public, so nothing asks for it. An app whose signed tree has an `etc/ssl` of its
/// own keeps that. With no usable store the app starts without one, and trusts nobody.
pub fn add_trust_store(jc: &mut JailConfig, tree: &Path) {
    if !wants(jc, tree) {
        return;
    }
    match settled(|| read_store(Path::new(STORE), &PLACES.map(Path::new), 0))
        .and_then(|b| publish(Path::new(PUBLISHED), &b, 0))
    {
        Ok(()) => mount(jc, Path::new(PUBLISHED)),
        Err(e) => {
            // Apps already running lose it too, rather than keep roots the machine has not.
            let _ = fs::remove_file(Path::new(PUBLISHED).join("cert.pem"));
            eprintln!("portcullis: {}: gets no root certificates: {e}", jc.name);
        }
    }
}

fn wants(jc: &JailConfig, tree: &Path) -> bool {
    jc.needs_routed_net.is_some() && fs::symlink_metadata(tree.join("etc/ssl")).is_err()
}

fn mount(jc: &mut JailConfig, from: &Path) {
    let dst = jc.root_path.join("etc/ssl");
    jc.add_mount(from, &dst, "nullfs", &["ro", "nosuid", "noexec"]);
}

/// The machine's store, or its folder, is not in the hands of root alone.
fn refused(p: &Path, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("{}: {why}", p.display()))
}

/// The answer of `read`, asked twice unless the store is `refused`: a tool that rewrites the
/// store in place leaves it missing or cut short for a moment, and that must not take the roots
/// from apps that are running.
fn settled(read: impl Fn() -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
    match read() {
        Err(e) if e.kind() != io::ErrorKind::PermissionDenied => {
            std::thread::sleep(std::time::Duration::from_millis(200));
            read()
        }
        r => r,
    }
}

/// `dir` is a folder that `owner` holds and nobody else can write.
fn check_folder(dir: &Path, owner: u32) -> io::Result<()> {
    let md = fs::symlink_metadata(dir)?;
    if !md.is_dir() || md.uid() != owner || md.mode() & 0o022 != 0 {
        return Err(refused(dir, "not a folder that only root can write"));
    }
    Ok(())
}

/// The store's bytes, links resolved: a regular file in one of `places` that `owner` holds and
/// nobody else can write.
fn read_store(store: &Path, places: &[&Path], owner: u32) -> io::Result<Vec<u8>> {
    let at = |p: &Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", p.display()));
    let p = fs::canonicalize(store).map_err(|e| at(store, e))?;
    if !places.contains(&p.as_path()) {
        return Err(refused(&p, "not a place for the machine's store"));
    }
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&p).map_err(|e| at(&p, e))?;
    let md = f.metadata()?;
    if !md.is_file() || md.uid() != owner || md.mode() & 0o022 != 0 {
        return Err(refused(&p, "not a regular file that only root can write"));
    }
    let mut b = Vec::new();
    f.take(MAX_BYTES + 1).read_to_end(&mut b)?;
    if b.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(format!("{}: too large for a certificate store", p.display())));
    }
    let lines = |what: &[u8]| b.split(|c| *c == b'\n').filter(|l| l.starts_with(what)).count();
    let begun = lines(b"-----BEGIN CERTIFICATE-----");
    if begun == 0 || begun != lines(b"-----END CERTIFICATE-----") {
        return Err(io::Error::other(format!("{}: empty or cut short", p.display())));
    }
    Ok(b)
}

/// Put `bytes` in `dir/cert.pem`, whole or not at all: launches run side by side, and jails
/// that are up have `dir` mounted.
fn publish(dir: &Path, bytes: &[u8], owner: u32) -> io::Result<()> {
    static N: AtomicU32 = AtomicU32::new(0);
    // Whoever can write the folder above could put another one in this one's place.
    check_folder(dir.parent().ok_or_else(|| refused(dir, "no folder above"))?, owner)?;
    match fs::DirBuilder::new().mode(0o755).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    check_folder(dir, owner)?;
    let to = dir.join("cert.pem");
    if fs::read(&to).is_ok_and(|b| b == bytes) {
        return Ok(());
    }
    let tmp = dir.join(format!(".new-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&tmp);
    let written = OpenOptions::new().write(true).create_new(true).mode(0o444).custom_flags(libc::O_NOFOLLOW).open(&tmp)
        .and_then(|mut f| { f.write_all(bytes)?; f.set_permissions(fs::Permissions::from_mode(0o444)) })
        .and_then(|()| fs::rename(&tmp, &to));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atrium-trust-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::canonicalize(d).unwrap()
    }

    #[test]
    fn it_comes_with_a_full_network_unless_the_bundle_has_its_own() {
        let tree = dir("tree");
        fs::create_dir(tree.join("etc")).unwrap();
        let mut jc = JailConfig::new("app".into(), "/jail/app".into());
        assert!(!wants(&jc, &tree), "a jail without a routed network");
        jc.needs_routed_net = Some(Default::default());
        assert!(wants(&jc, &tree));
        mount(&mut jc, Path::new(PUBLISHED));
        let m = jc.mounts.last().unwrap();
        assert_eq!((m.src.as_path(), m.dst.as_path(), m.opts.join(",")),
                   (Path::new(PUBLISHED), Path::new("/jail/app/etc/ssl"), "ro,nosuid,noexec".to_string()));
        std::os::unix::fs::symlink("/nowhere", tree.join("etc/ssl")).unwrap();
        assert!(!wants(&jc, &tree), "the bundle's own would be covered");
        fs::remove_dir_all(&tree).unwrap();
    }

    #[test]
    fn only_a_listed_file_that_only_its_owner_writes_is_read() {
        let d = dir("read");
        let me = fs::metadata(&d).unwrap().uid();
        let (store, pkg, other) = (d.join("cert.pem"), d.join("pkg.crt"), d.join("other.pem"));
        let places = [store.as_path(), pkg.as_path()];
        assert!(read_store(&store, &places, me).is_err(), "missing");
        let pem = |f: &Path| format!("# {}\n-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n", f.display());
        for f in [&store, &pkg, &other] {
            fs::write(f, pem(f)).unwrap();
            fs::set_permissions(f, fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(read_store(&store, &places, me).unwrap(), pem(&store).as_bytes());
        for (bad, why) in [(String::new(), "empty"), ("no certificate\n".into(), "none in it"), (pem(&store).trim_end_matches("-----END CERTIFICATE-----\n").into(), "cut short")] {
            fs::write(&store, bad).unwrap();
            assert_ne!(read_store(&store, &places, me).expect_err(why).kind(), io::ErrorKind::PermissionDenied, "{why}");
        }
        fs::write(&store, pem(&store)).unwrap();
        assert!(read_store(&store, &places, me + 1).is_err(), "another account's file");
        for mode in [0o664, 0o646] {
            fs::set_permissions(&store, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read_store(&store, &places, me).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "mode {mode:o}");
        }
        fs::remove_file(&store).unwrap();
        std::os::unix::fs::symlink(&pkg, &store).unwrap();
        assert_eq!(read_store(&store, &places, me).unwrap(), pem(&pkg).as_bytes());
        fs::write(&pkg, vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        assert!(read_store(&store, &places, me).is_err(), "too large");
        fs::remove_file(&store).unwrap();
        std::os::unix::fs::symlink(&other, &store).unwrap();
        assert!(read_store(&store, &places, me).is_err(), "a link to an unlisted place");
        fs::remove_file(&store).unwrap();
        fs::create_dir(&store).unwrap();
        assert!(read_store(&store, &places, me).is_err(), "a folder");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_store_being_rewritten_is_read_again_and_a_refused_one_is_not() {
        let asked = std::cell::Cell::new(0);
        let ask = |first: io::ErrorKind| {
            asked.set(0);
            settled(|| { asked.set(asked.get() + 1); if asked.get() == 1 { Err(first.into()) } else { Ok(b"roots".to_vec()) } })
        };
        assert_eq!((ask(io::ErrorKind::NotFound).unwrap(), asked.get()), (b"roots".to_vec(), 2));
        assert_eq!((ask(io::ErrorKind::Other).unwrap(), asked.get()), (b"roots".to_vec(), 2));
        assert!(ask(io::ErrorKind::PermissionDenied).is_err());
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn it_is_published_whole_and_follows_changes() {
        let d = dir("publish");
        let me = fs::metadata(&d).unwrap().uid();
        let out = d.join("ssl");
        for text in ["one", "one", "two, longer", "3"] {
            publish(&out, text.as_bytes(), me).unwrap();
            assert_eq!(fs::read_to_string(out.join("cert.pem")).unwrap(), text);
            assert_eq!(fs::read_dir(&out).unwrap().count(), 1, "something was left beside it");
        }
        assert_eq!(fs::metadata(out.join("cert.pem")).unwrap().mode() & 0o777, 0o444);
        fs::set_permissions(&out, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(publish(&out, b"4", me).is_err(), "a folder others can write");
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(publish(&out, b"4", me).is_err(), "the folder above can be written by others");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&d, &out).unwrap();
        assert!(publish(&out, b"4", me).is_err(), "a link in the folder's place");
        fs::remove_dir_all(&d).unwrap();
    }
}
