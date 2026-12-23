use super::*;

fn library(soname: &str, tag: u8) -> Vec<u8> {
    let mut b = elf(tag);
    b.resize(224, 0);
    b[16..18].copy_from_slice(&3u16.to_le_bytes());
    let machine: u16 = if opifex_arch() == "aarch64" { 183 } else { 62 };
    b[18..20].copy_from_slice(&machine.to_le_bytes());
    b[32..40].copy_from_slice(&64u64.to_le_bytes());
    b[54..56].copy_from_slice(&56u16.to_le_bytes());
    b[56..58].copy_from_slice(&2u16.to_le_bytes());
    b[64..68].copy_from_slice(&1u32.to_le_bytes());
    b[96..104].copy_from_slice(&(225 + soname.len() as u64).to_le_bytes());
    b[120..124].copy_from_slice(&2u32.to_le_bytes());
    b[128..136].copy_from_slice(&176u64.to_le_bytes());
    b[152..160].copy_from_slice(&48u64.to_le_bytes());
    b[176..184].copy_from_slice(&5u64.to_le_bytes());
    b[184..192].copy_from_slice(&224u64.to_le_bytes());
    b[192..200].copy_from_slice(&14u64.to_le_bytes());
    b.extend_from_slice(soname.as_bytes());
    b.push(0);
    b.push(tag);
    b
}

/// A dynamic executable linked to the test library runs in the FreeBSD gate.
/// The host suite uses the same publication flow with a small ELF fixture.
#[test]
fn shared_runtimes_follow_each_apps_consent_and_revision() {
    use opifex::{advisory, revision};
    use std::os::unix::fs::MetadataExt;
    const AUTO: &str = "org.atrium.runtimeauto";
    const NOTIFY: &str = "org.atrium.runtimenotify";
    const PRIVATE: &str = "org.atrium.runtimeprivate";
    const RT: &str = "org.atrium.runtime.codec";
    const LIB: &str = "libopifexgate.so.1";
    const PROJECT: &str = "org.atrium.decoder:codec";
    let mut w = world("shared-runtime");
    let fixtures = std::env::var_os("OPIFEX_RUNTIME_FIXTURES").map(PathBuf::from);
    if fixtures.is_some() {
        w.daemon.sysroot = "/".into();
        w.daemon.root = "/var/lib/atrium".into();
        for id in [AUTO, NOTIFY, PRIVATE] {
            assert!(!w.daemon.root.join("apps").join(id).exists());
        }
    }
    let bytes = |tag: u8| {
        if let Some(dir) = &fixtures {
            return fs::read(dir.join(format!("codec-{tag}"))).unwrap();
        }
        library(LIB, tag)
    };
    let publish_runtime = |v: &str, abi: &str, tag: u8| {
        let b = w.d.join(format!("runtime-{v}"));
        fs::create_dir(&b).unwrap();
        fs::write(b.join(LIB), bytes(tag)).unwrap();
        let manifest = format!("kind='runtime'\n[runtime]\nid='{RT}'\nversion='{v}'\nabi='{abi}'\narch='{}'\nproject='{PROJECT}'\nlibraries=['{LIB}']\n",opifex_arch());
        opifex::shared_runtime::pack(&b, &manifest, Some(&w.plat.sk)).unwrap();
        let sha = publish_dir(&w, &b, opifex_arch(), &format!("codec-{v}"));
        fs::remove_file(w.daemon.downloads().join(format!("{sha}.insula"))).unwrap();
        sha
    };
    let old_archive = publish_runtime("1", "stable", 1);
    let cache = w.daemon.root.join("opifex/runtimes");
    let app = |id: &str| w.daemon.root.join("apps").join(id);
    let requirement = format!(
        "[[shared-runtime]]\nid='{RT}'\ncatalog='atrium'\npublisher='platform'\nabi='stable'\n"
    );
    let build = |id: &str, version: &str, requirement: &str| {
        let b = w.d.join(format!("{id}-{version}"));
        fs::create_dir_all(b.join("bin")).unwrap();
        if let Some(dir) = &fixtures {
            fs::copy(dir.join("probe"), b.join("bin/core")).unwrap();
        } else {
            fs::write(b.join("bin/core"), elf(8)).unwrap();
        }
        let care = if id == NOTIFY { "notify" } else { "auto" };
        let commands = if id == AUTO { "commands = ['bin/backported-codec']\n" } else { "" };
        fs::write(b.join("atrium.toml"),format!("[app]\nid='{id}'\nname='Decoder'\nversion='{version}'\nentry='bin/core'\nupdates='{care}'\n{commands}[capabilities]\n{requirement}")).unwrap();
        let mut input =
            format!("atrium-components-v1\ncomponent\tapp:{id}\t{version}\t-\tbin/core\n");
        if id == AUTO {
            fs::write(b.join("bin/backported-codec"), elf(7)).unwrap();
            input.push_str(&format!(
                "component\t{PROJECT}\t1\t-\tbin/backported-codec\n"
            ));
        }
        if id == PRIVATE {
            fs::create_dir_all(b.join("usr/lib")).unwrap();
            fs::write(b.join("usr/lib").join(LIB), bytes(1)).unwrap();
            input.push_str(&format!("component\t{PROJECT}\t1\t-\tusr/lib/{LIB}\n"));
        }
        let inputs = w.d.join("inputs");
        fs::write(&inputs, input).unwrap();
        opifex::app::pack_with_components(&b, Some(&w.plat.sk), Some(&inputs)).unwrap();
        publish_dir(&w, &b, opifex_arch(), &format!("{id}-{version}"));
    };
    let install = |id: &str, token: &str| {
        ask(
            &w,
            65042,
            Request::InstallApproved {
                id: id.into(),
                for_uid: 1001,
                manifest_sha256: token.into(),
            },
        )
    };
    let desc = |id: &str| w.daemon.describe(id, 1001).unwrap();
    let rec = |id: &str| w.daemon.store().get(id).unwrap().unwrap();
    let notes = |id: &str| {
        let Response::AppUpdates { rows } = ask(
            &w,
            1001,
            Request::AppUpdates {
                after: String::new(),
            },
        ) else {
            panic!("update page failed")
        };
        rows.into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .notes
            .join(" ")
    };
    let other = "org.atrium.runtime.transform";
    let other_project = "org.atrium.transform:filter";
    let secondary = w.d.join("secondary-runtime");
    fs::create_dir(&secondary).unwrap();
    fs::write(
        secondary.join("libtransform.so.1"),
        library("libtransform.so.1", 1),
    )
    .unwrap();
    let template = format!("kind='runtime'\n[runtime]\nid='{other}'\nversion='1'\nabi='stable'\narch='{}'\nproject='{other_project}'\nlibraries=['libtransform.so.1']\n",opifex_arch());
    opifex::shared_runtime::pack(&secondary, &template, Some(&w.plat.sk)).unwrap();
    publish_dir(&w, &secondary, opifex_arch(), "other-1");
    build(AUTO, "1", &requirement);
    build(
        NOTIFY,
        "1",
        &format!("{requirement}{}", requirement.replace(RT, other)),
    );
    build(PRIVATE, "1", "");
    let notice = advisory::Notice {
        issuer: "platform".into(),
        id: "codec-fix".into(),
        sequence: 1,
        component: PROJECT.into(),
        app: String::new(),
        affected: vec!["1".into()],
        fixed: vec![],
        addresses: None,
        withdrawn: false,
    };
    let other_notice = advisory::Notice {
        id: "transform-fix".into(),
        component: other_project.into(),
        ..notice.clone()
    };
    let app_digest = oc::hex(&Sha256::digest(
        fs::read(w.d.join(format!("{AUTO}-1/atrium.toml"))).unwrap(),
    ));
    let backport = advisory::Notice {
        app: AUTO.into(),
        id: "codec-backport".into(),
        fixed: vec![app_digest],
        affected: vec![],
        addresses: Some(("platform".into(), "codec-fix".into())),
        ..notice.clone()
    };
    let feed = advisory::Snapshot {
        name: "Atrium".into(),
        serial: 1,
        expires: now() + 3600,
        notices: [notice, other_notice, backport]
            .into_iter()
            .map(|n| advisory::sign("notice", n, &w.plat.sk).unwrap())
            .collect(),
    };
    fs::write(
        w.d.join("cat").join(advisory::FEED),
        serde_json::to_vec(&advisory::sign("feed", feed, &w.cat.sk).unwrap()).unwrap(),
    )
    .unwrap();
    assert!(matches!(sync(&w), Response::Synced { .. }));
    assert!(err(ask(&w, 0, Request::Install { id: AUTO.into() })).contains("consent"));
    for id in [AUTO, NOTIFY, PRIVATE] {
        let d = desc(id);
        assert_eq!(
            d.capabilities.iter().any(|s| s.starts_with("runtime:")),
            id != PRIVATE
        );
        assert!(matches!(
            install(id, &d.manifest_sha256),
            Response::Done { .. }
        ));
        if id == AUTO {
            fs::remove_file(w.d.join("web/example.org/codec-1.insula")).unwrap();
        }
        assert!(notes(id).contains("codec-fix"));
    }
    let ino = |id: &str| {
        fs::metadata(app(id).join("usr/lib").join(LIB))
            .unwrap()
            .ino()
    };
    assert_eq!(ino(AUTO), ino(NOTIFY));
    assert_ne!(ino(AUTO), ino(PRIVATE));
    // A side-loaded consumer binds an exact runtime manifest and keeps it after a newer release.
    let pinned = "org.atrium.runtimepinned";
    let pin = rec(AUTO).runtimes[0].manifest_sha256.clone();
    build(pinned, "1", &format!("{requirement}pin='{pin}'\n"));
    let path = w.d.join(format!("web/example.org/{pinned}-1.insula"));
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/test.pem"), &w.plat.pk).unwrap();
    let preview = w.daemon.handle_with(
        65042,
        Request::PreviewLocal { for_uid: 1001 },
        Some(fs::File::open(path).unwrap().into()),
    );
    let Response::LocalPreview {
        token,
        app: description,
    } = preview
    else {
        panic!("{preview:?}")
    };
    assert!(matches!(
        ask(
            &w,
            65042,
            Request::InstallLocalApproved {
                token,
                manifest_sha256: description.manifest_sha256,
                for_uid: 1001
            }
        ),
        Response::Done { .. }
    ));
    assert_eq!(rec(pinned).source, "side-load");
    let before = rec(pinned);
    let rebuilt = w.d.join(format!("{pinned}-1"));
    let mut core = fs::OpenOptions::new()
        .append(true)
        .open(rebuilt.join("bin/core"))
        .unwrap();
    std::io::Write::write_all(&mut core, b"same version rebuild").unwrap();
    drop(core);
    opifex::app::pack(&rebuilt, Some(&w.plat.sk)).unwrap();
    let file = w.d.join("rebuilt.insula");
    fs::write(&file, opifex::archive::pack(&rebuilt).unwrap()).unwrap();
    let preview = w.daemon.handle_with(
        SHEET,
        Request::PreviewLocal { for_uid: 1001 },
        Some(fs::File::open(file).unwrap().into()),
    );
    let Response::LocalPreview {
        token,
        app: description,
    } = preview
    else {
        panic!("{preview:?}")
    };
    assert!(
        description.local && !description.runtime_only && !description.runtime_updates.is_empty()
    );
    assert!(matches!(
        ask(
            &w,
            SHEET,
            Request::InstallLocalApproved {
                token,
                manifest_sha256: description.manifest_sha256,
                for_uid: 1001
            }
        ),
        Response::Done { .. }
    ));
    assert_eq!(rec(pinned).version, before.version);
    assert_ne!(rec(pinned).manifest_sha256, before.manifest_sha256);
    assert!(fs::read(app(pinned).join("bin/core"))
        .unwrap()
        .ends_with(b"same version rebuild"));
    let archived = rec(AUTO);
    let mount = w.d.join("running");
    if fixtures.is_some() {
        fs::create_dir(&mount).unwrap();
        let tree = app(AUTO);
        let lock = portcullis_mounts::hold_installed(&tree).unwrap();
        portcullis_mounts::sys::nmount(
            &[
                ("fstype", "nullfs"),
                ("fspath", mount.to_str().unwrap()),
                ("target", tree.to_str().unwrap()),
            ],
            1,
        )
        .unwrap();
        portcullis_mounts::record_lower_revision(&tree, &mount).unwrap();
        drop(lock);
    }
    let old = rec(NOTIFY);
    let new_archive = publish_runtime("2", "stable", 2);
    publish_runtime("3", "different", 2);
    assert!(matches!(sync(&w), Response::Synced { .. }));
    let health = notes(NOTIFY);
    assert!(
        health.contains(&format!(
            "codec-fix · {PROJECT} · Shared runtime update available"
        )),
        "{health}"
    );
    assert!(
        health.contains(&format!(
            "transform-fix · {other_project} · Waiting for the publisher"
        )),
        "{health}"
    );
    let items = w.daemon.updates().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .any(|p| p.id == NOTIFY && p.action == Action::Notify));
    assert!(items
        .iter()
        .any(|p| p.id == AUTO && p.action == Action::Background));
    assert!(
        matches!(w.daemon.tick(false).unwrap(),Response::Ticked{installed,..} if installed.len()==1)
    );
    assert_eq!(rec(AUTO).runtimes[0].archive_sha256, new_archive);
    assert_eq!(rec(NOTIFY), old);
    assert_eq!(rec(pinned).runtimes[0].manifest_sha256, pin);
    fs::remove_file(w.d.join("web/example.org/codec-2.insula")).unwrap();
    assert!(matches!(
        install(NOTIFY, &desc(NOTIFY).manifest_sha256),
        Response::Done { .. }
    ));
    assert_eq!(ino(AUTO), ino(NOTIFY));
    assert!(!notes(AUTO).contains("Waiting for the publisher"));
    assert!(notes(PRIVATE).contains("Waiting for the publisher"));
    if fixtures.is_some() {
        assert!(notes(AUTO).contains("Reopen"));
        for (tree, version) in [(&mount, 1), (&app(AUTO), 2), (&app(PRIVATE), 1)] {
            let s = std::process::Command::new("/usr/sbin/chroot")
                .arg(tree)
                .arg("/bin/core")
                .status()
                .unwrap();
            assert_eq!(s.code(), Some(version));
        }
    }
    // Retiring the previous release in the already verified catalog state is sufficient
    // to deny reactivation, even when advisory metadata is unavailable.
    let local_path = w.daemon.state.join("catalog").join(oc::LOCAL);
    let local = fs::read(&local_path).unwrap();
    let mut revoked: oc::Local = toml::from_str(std::str::from_utf8(&local).unwrap()).unwrap();
    revoked
        .revoked
        .push((RT.into(), "1".into(), opifex_arch().into()));
    fs::write(&local_path, toml::to_string(&revoked).unwrap()).unwrap();
    assert!(err(ask(&w, 0, Request::Rollback { id: AUTO.into() })).contains("no verified"));
    assert_eq!(rec(AUTO).runtimes[0].version, "2");
    fs::write(&local_path, local).unwrap();
    assert!(err(ask(&w, 0, Request::Rollback { id: AUTO.into() })).contains("confirmation"));
    let current = revision::key(&rec(AUTO)).unwrap();
    assert!(matches!(
        ask(
            &w,
            0,
            Request::ConfirmRollback {
                id: AUTO.into(),
                current,
                target: revision::key(&archived).unwrap()
            }
        ),
        Response::Done { .. }
    ));
    assert_eq!(rec(AUTO), archived);
    assert_eq!(
        fs::read(app(AUTO).join("usr/lib").join(LIB)).unwrap(),
        bytes(1)
    );
    let wrong = requirement.replace("platform", "pub:1111111111111111");
    build(AUTO, "2", &wrong);
    sync(&w);
    // The refused app release must not divert the update offered for the installed tree.
    assert!(desc(AUTO)
        .runtime_updates
        .iter()
        .any(|s| s.contains("codec 2")));
    assert!(matches!(
        install(AUTO, &desc(AUTO).manifest_sha256),
        Response::Done { .. }
    ));
    assert_eq!(rec(AUTO).runtimes[0].archive_sha256, new_archive);
    assert!(w.daemon.describe(AUTO, 1001).is_err());
    assert!(matches!(
        ask(&w, 0, Request::Install { id: AUTO.into() }),
        Response::Error { .. }
    ));
    assert_eq!(rec(AUTO).version, "1");
    assert!(cache.join(&old_archive).is_dir());
    for id in [AUTO, NOTIFY, PRIVATE, pinned] {
        assert!(matches!(
            ask(&w, 0, Request::Uninstall { id: id.into() }),
            Response::Done { .. }
        ));
    }
    w.daemon.tick(false).unwrap();
    assert!(!cache.join(&new_archive).exists());
    if fixtures.is_some() {
        assert!(cache.join(&old_archive).exists());
        portcullis_mounts::sys::unmount(&mount, false).unwrap();
        w.daemon.tick(false).unwrap();
    }
    assert!(!cache.join(old_archive).exists());
}

#[test]
fn a_private_runtime_pin_survives_rotation_and_stays_with_its_installer() {
    let w = world("runtime-rotation");
    let t = third(&w);
    let (key1, key2, alternate) = (key(41), key(42), key(43));
    let publisher = oc::publisher::publisher_id(&key1.pk).unwrap();
    let other = oc::publisher::publisher_id(&alternate.pk).unwrap();
    let log = oc::Log::third_party(&t.base);
    let scope = |action: &str, id: &str, domain: &str, key: &K, signers: &[&K]| {
        let mut p = oc::publisher::PublisherEntry {
            id: id.into(),
            action: action.into(),
            name: domain.into(),
            domains: vec![domain.into()],
            kinds: vec!["runtime".into()],
            devices: false,
            key: key.pk.clone(),
            sigs: vec![],
        };
        for k in signers {
            p.sign_with(&k.sk, &k.pk).unwrap();
        }
        log.append(&[p.entry(now())]).unwrap();
        let folder = w.d.join("web").join(domain).join(".well-known");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("atrium-publisher"),
            oc::publisher::proof_text(id),
        )
        .unwrap();
    };
    scope("register", &publisher, "example.com", &key1, &[&key1]);
    scope(
        "register",
        &other,
        "code.example.com",
        &alternate,
        &[&alternate],
    );
    let rt = "com.example.code.shared";
    let release = |v: &str, id: &str, key: &K| {
        let b = w.d.join(format!("rt-{v}"));
        fs::create_dir(&b).unwrap();
        let lib = "libopifexrot.so.1";
        fs::write(b.join(lib), library(lib, 1)).unwrap();
        let manifest = format!("kind='runtime'\n[runtime]\nid='{rt}'\nversion='{v}'\nabi='v1'\narch='{}'\nproject='com.example.code:shared'\nlibraries=['{lib}']\n",opifex_arch());
        opifex::shared_runtime::pack(&b, &manifest, Some(&key.sk)).unwrap();
        let bytes = opifex::archive::pack(&b).unwrap();
        let sha = oc::hex(&Sha256::digest(&bytes));
        fs::write(w.d.join(format!("web/apps.example.com/rt-{v}")), &bytes).unwrap();
        let mut e = oc::release_entry(
            &b,
            opifex_arch(),
            &sha,
            bytes.len() as u64,
            vec![format!("https://apps.example.com/rt-{v}")],
            &key.pk,
            now(),
        )
        .unwrap();
        e.release.as_mut().unwrap().publisher = id.into();
        log.append(&[e]).unwrap();
        oc::hex(&Sha256::digest(fs::read(b.join("atrium.toml")).unwrap()))
    };
    let digest = release("1", &publisher, &key1);
    scope("rotate", &publisher, "example.com", &key2, &[&key1, &key2]);
    release("9", &other, &alternate);
    log.sign_head(&t.cat.sk, now(), 14).unwrap();
    let cat = oc::hex(&Sha256::digest(fs::read(t.base.join("root.toml")).unwrap()));
    let add = Request::AddCatalog {
        url: "https://apps.example.com/cat/".into(),
        root_sha256: cat.clone(),
        machine: false,
        for_uid: 1001,
    };
    assert!(matches!(ask(&w, SHEET, add), Response::CatalogAdded { .. }));
    let req = format!("[[shared-runtime]]\nid='{rt}'\ncatalog='sha256:{cat}'\npublisher='{publisher}'\nabi='v1'\n");
    let exact = format!("{req}pin='{digest}'\n");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/app.pem"), &w.plat.pk).unwrap();
    let side = "org.atrium.rotationfile";
    let build = |id: &str, v: &str, grant: &str| {
        let b = w.d.join(format!("{id}-{v}"));
        fs::create_dir_all(b.join("bin")).unwrap();
        fs::write(b.join("bin/core"), elf(1)).unwrap();
        fs::write(b.join("atrium.toml"),format!("[app]\nid='{id}'\nname='Rotation'\nversion='{v}'\nentry='bin/core'\n[capabilities]\n{grant}")).unwrap();
        opifex::app::pack(&b, Some(&w.plat.sk)).unwrap();
        publish_dir(&w, &b, opifex_arch(), &format!("{id}-{v}"));
    };
    let local = |uid, v: &str| {
        let archive =
            fs::File::open(w.d.join(format!("web/example.org/{side}-{v}.insula"))).unwrap();
        let preview = w.daemon.handle_with(
            SHEET,
            Request::PreviewLocal { for_uid: uid },
            Some(archive.into()),
        );
        match preview {
            Response::LocalPreview { token, app } => ask(
                &w,
                SHEET,
                Request::InstallLocalApproved {
                    token,
                    manifest_sha256: app.manifest_sha256,
                    for_uid: uid,
                },
            ),
            other => other,
        }
    };
    for (v, grant) in [
        ("1", ""),
        ("2", exact.as_str()),
        ("3", req.as_str()),
        ("4", ""),
    ] {
        for id in [ID, side] {
            build(id, v, grant);
        }
        assert!(matches!(sync(&w), Response::Synced { .. }));
        let reviewed = w.daemon.describe(ID, 1001).unwrap();
        if v != "1" {
            assert!(w.daemon.describe(ID, 1002).is_err());
            assert!(matches!(
                ask(
                    &w,
                    SHEET,
                    Request::InstallApproved {
                        id: ID.into(),
                        for_uid: 1002,
                        manifest_sha256: reviewed.manifest_sha256.clone()
                    }
                ),
                Response::Error { .. }
            ));
            assert!(matches!(local(1002, v), Response::Error { .. }));
        }
        // The administrator approves on the owner's behalf during the two runtime changes.
        let uid = if v == "1" { 1001 } else { 0 };
        assert!(matches!(
            ask(
                &w,
                SHEET,
                Request::InstallApproved {
                    id: ID.into(),
                    for_uid: uid,
                    manifest_sha256: reviewed.manifest_sha256
                }
            ),
            Response::Done { .. }
        ));
        assert!(matches!(local(uid, v), Response::Done { .. }));
        for id in [ID, side] {
            let rec = w.daemon.store().get(id).unwrap().unwrap();
            assert_eq!(rec.installed_by, 1001);
            if !grant.is_empty() {
                assert_eq!(rec.runtimes[0].manifest_sha256, digest);
                assert_eq!(rec.runtimes[0].version, "1");
            } else {
                assert!(rec.runtimes.is_empty());
            }
        }
    }
}
