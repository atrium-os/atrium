//! Run only in the disposable guest, with a fresh, private TMPDIR.
use super::*;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;

#[test]
#[ignore = "requires a disposable FreeBSD guest with real nullfs mounts"]
fn kernel_lower_mount_must_be_read_only_and_match_the_release() {
    assert_eq!(std::env::var("OPIFEX_DISPOSABLE_MOUNT_TEST").unwrap(), "1");
    let mut w = setup("renderer-mount");
    let mut seed = [0; 32];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut seed)
        .unwrap();
    let (sk, pk) = portcullis_sig::new_key(seed).unwrap();
    w.plat = K { sk, pk };
    w.daemon.root = PathBuf::from("/var/lib/atrium");
    w.daemon.state = PathBuf::from(portcullis_trust::OPIFEX_STATE);
    w.daemon.trust = portcullis_trust::Trust::load();
    let id = format!("org.fixture.mount.{}", &publisher(&w.plat)[..16]);
    let tree = w.daemon.root.join("apps").join(&id);
    assert!(!tree.try_exists().unwrap());
    let pubs = Path::new(portcullis_trust::PUBLISHERS_DIR);
    fs::create_dir_all(pubs).unwrap();
    let key_path = pubs.join(format!("{id}.pem"));
    let mut k = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(&key_path)
        .unwrap();
    k.write_all(w.plat.pk.as_bytes()).unwrap();
    k.sync_all().unwrap();
    drop(k);
    let at = w.d.join("lower");
    fs::create_dir(&at).unwrap();
    let mount = |mode: &str| {
        assert!(Command::new("/sbin/mount")
            .args(["-t", "nullfs", "-o", mode])
            .arg(&tree)
            .arg(&at)
            .status()
            .unwrap()
            .success());
        portcullis_mounts::record_lower_revision(&tree, &at).unwrap();
    };
    let unmount = || portcullis_mounts::sys::unmount(&at, false).unwrap();
    let grant = || renderer::for_mounted_title(&id, &at);
    let artifact = fs::read(std::env::var_os("FRESCO_TEST_PUBLIC").unwrap()).unwrap();
    let dependency = dep(Mode::TitlePrivate, PUBLIC, &artifact);
    done(install(
        &w,
        &id,
        "1",
        Some(&dependency),
        Some(&artifact),
        &w.plat,
    ));
    mount("rw");
    assert!(grant().err().unwrap().contains("writable"));
    unmount();
    mount("ro");
    let held = grant().unwrap().unwrap();
    assert_eq!(held.namespace, PUBLIC);
    assert_eq!(bytes(&held.file), artifact);
    done(install(
        &w,
        &id,
        "2",
        Some(&dependency),
        Some(&artifact),
        &w.plat,
    ));
    assert!(grant().err().unwrap().contains("differs from installed"));
    unmount();
    mount("ro");
    assert_eq!(grant().unwrap().unwrap().digest, held.digest);
    unmount();
    done(ask(&w, 0, Request::Uninstall { id }));
    fs::remove_file(key_path).unwrap();
    assert_eq!(bytes(&held.file), artifact);
    println!("mount=FreeBSD/nullfs rw_refused=1 ro_verified=1 stale_mounted_revision_refused=1 replacement_verified=1");
}
