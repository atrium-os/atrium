//! opifexd's work end to end on the host: a catalog with the platform key, a
//! packed and signed app, its archive, sync, describe, install through the
//! worker (unsandboxed here), update, rollback, uninstall, and refusals.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use opifex::daemon::Daemon;
use opifex::proto::{Request, Response};
use opifex::updates::Action;
use opifex_catalog as oc;
use sha2::{Digest, Sha256};

const ID: &str = "org.atrium.hello";

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifexd-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct K { sk: String, pk: String }
fn key(s: u8) -> K { let (sk, pk) = portcullis_sig::new_key([s; 32]).unwrap(); K { sk, pk } }

struct W { d: PathBuf, plat: K, cat: K, daemon: Daemon }

fn world(tag: &str) -> W {
    let d = tmp(tag);
    let (r1, r2, cat, mut plat) = (key(1), key(2), key(3), key(4));
    if std::env::var_os("OPIFEX_TEST_PORTCULLIS").is_some() {
        use std::io::Read;
        let mut seed = [0; 32];
        fs::File::open("/dev/urandom").unwrap().read_exact(&mut seed).unwrap();
        let (sk, pk) = portcullis_sig::new_key(seed).unwrap();
        plat = K { sk, pk };
    }
    let text = format!(
        "schema = \"{}\"\nname = \"Atrium\"\nversion = 1\nexpires = 4000000000\nthreshold = 1\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"font\", \"layer\", \"driver\", \"firmware\", \"runtime\"]\n",
        oc::ROOT_SCHEMA, r1.pk, r2.pk, cat.pk, plat.pk);
    fs::create_dir_all(d.join("cat")).unwrap();
    fs::write(d.join("cat/root.toml"), &text).unwrap();
    fs::write(d.join("root.toml"), &text).unwrap();
    let checker = std::env::var("OPIFEX_TEST_CHECK").unwrap_or_else(|_| env!("CARGO_BIN_EXE_opifex-check").into());
    let fetcher = std::env::var("OPIFEX_TEST_FETCH").unwrap_or_else(|_| env!("CARGO_BIN_EXE_opifex-fetch").into());
    let daemon = Daemon {
        root: d.join("root"), state: d.join("state"), root_toml: d.join("root.toml"),
        check_bin: PathBuf::from(checker), sandbox: false, worker_uid: 0, sheet_uid: Some(65042),
        trust: portcullis_trust::Trust::new(d.join("pubs"), true), require_content: true, lock: Mutex::new(()),
        fetch_cmd: vec![fetcher.clone(), "--dir".into(), d.join("web").display().to_string()],
        fetch_any_cmd: vec![fetcher.clone(), "--dir".into(), d.join("web").display().to_string()],
        catalog_url: "https://example.org/cat/".into(),
        praeco: None, fonts: d.join("fonts"), system: d.join("sys"),
        sysroot: { let s = d.join("sysroot"); fs::create_dir_all(s.join("libexec")).unwrap(); fs::write(s.join("libexec/ld-elf.so.1"), b"rtld").unwrap(); s },
        app_registry: d.join("app-registry"),
    };
    W { d, plat, cat, daemon }
}

/// Build, pack, sign, archive and publish version `v`; returns the archive's sha.
fn publish(w: &W, v: &str, body: &[u8]) -> String { publish_m(w, v, body, "", "clipboard = true\n") }

/// The same, with extra `[app]` lines and the `[capabilities]` body.
fn publish_m(w: &W, v: &str, body: &[u8], app_extra: &str, caps: &str) -> String {
    let b = w.d.join(format!("b{v}"));
    let _ = fs::remove_dir_all(&b);
    fs::create_dir_all(b.join("bin")).unwrap();
    fs::write(b.join("bin/hello"), body).unwrap();
    fs::write(b.join("atrium.toml"), format!(
        "[app]\nid = \"{ID}\"\nname = \"Hello\"\nversion = \"{v}\"\nentry = \"bin/hello\"\ndescription = \"Says hello\"\n{app_extra}\n[capabilities]\n{caps}")).unwrap();
    opifex::app::pack(&b, Some(&w.plat.sk)).unwrap();
    publish_dir(w, &b, opifex_arch(), v)
}

/// Archive a packed, signed folder and publish it; returns the archive's sha.
fn publish_dir(w: &W, b: &Path, arch: &str, v: &str) -> String {
    let bytes = opifex::archive::pack(b).unwrap();
    let sha = oc::hex(&Sha256::digest(&bytes));
    fs::create_dir_all(w.daemon.downloads()).unwrap();
    fs::write(w.daemon.downloads().join(format!("{sha}.insula")), &bytes).unwrap();
    // The same archive "on the web", for the fetcher's --dir.
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join(format!("web/example.org/{v}.insula")), &bytes).unwrap();
    let e = oc::release_entry(b, arch, &sha, bytes.len() as u64,
                              vec![format!("https://example.org/{v}.insula")], &w.plat.pk, 1_800_000_000).unwrap();
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[e]).unwrap();
    log.sign_head(&w.cat.sk, now(), 14).unwrap();
    sha
}

/// A minimal static ELF64 header (no program headers): enough for the
/// side-load closure walk, which finds nothing to resolve.
fn elf(tag: u8) -> Vec<u8> { let mut b = b"\x7fELF\x02\x01\x01".to_vec(); b.resize(64, 0); b.push(tag); b }

fn opifex_arch() -> &'static str { portcullis_toml::layer::host_arch() }
fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }

fn ask(w: &W, uid: u32, r: Request) -> Response { w.daemon.handle(uid, r) }
fn sync(w: &W) -> Response { ask(w, 0, Request::Sync { from: w.d.join("cat").display().to_string() }) }
fn err(r: Response) -> String { match r { Response::Error { message } => message, other => panic!("not an error: {other:?}") } }

#[test]
fn catalog_install_update_rollback() {
    let w = world("cycle");
    publish(&w, "1.0", &elf(1));
    assert!(matches!(sync(&w), Response::Synced { entries: 1, .. }));
    match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => {
            assert_eq!((app.name.as_str(), app.latest.as_str(), app.installed.as_deref()), ("Hello", "1.0", None));
            assert_eq!(app.capabilities, vec!["clipboard".to_string()]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(ask(&w, 1001, Request::Search { text: "says hello".into() }), Response::Found { ids: vec![ID.into()] });
    // A person asks through the sheet, not directly.
    assert!(err(ask(&w, 1001, Request::Install { id: ID.into() })).contains("administrator"));
    assert_eq!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { id: ID.into(), version: "1.0".into() });
    let app = w.daemon.root.join("apps").join(ID);
    assert_eq!(fs::read(app.join("bin/hello")).unwrap(), elf(1));
    let rec = w.daemon.store().get(ID).unwrap().unwrap();
    assert_eq!(rec.source, "catalog:Atrium");
    assert_eq!(rec.publisher, oc::key_id(&w.plat.pk).unwrap());
    // Update, rollback.
    publish(&w, "1.1", &elf(2));
    sync(&w);
    assert_eq!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { id: ID.into(), version: "1.1".into() });
    assert_eq!(fs::read(app.join("bin/hello")).unwrap(), elf(2));
    assert_eq!(ask(&w, 0, Request::Rollback { id: ID.into() }), Response::Done { id: ID.into(), version: "1.0".into() });
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");
    assert!(matches!(ask(&w, 0, Request::Uninstall { id: ID.into() }), Response::Done { .. }));
    assert!(!app.exists());
    assert!(w.daemon.store().get(ID).unwrap().is_none());
    // Nothing left behind in unpack/ or staging/.
    assert_eq!(fs::read_dir(w.daemon.state.join("unpack")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(w.daemon.root.join("opifex/staging")).unwrap().count(), 0);
}

#[test]
fn refusals() {
    let w = world("refuse");
    let sha = publish(&w, "1.0", &elf(1));
    sync(&w);
    // Not downloaded, and not on the web either.
    let dl = w.daemon.downloads().join(format!("{sha}.insula"));
    let good = fs::read(&dl).unwrap();
    fs::remove_file(&dl).unwrap();
    fs::remove_file(w.d.join("web/example.org/1.0.insula")).unwrap();
    assert!(err(ask(&w, 0, Request::Install { id: ID.into() })).contains("download failed"));
    // A different archive under the right name: refused and removed.
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 1] ^= 1;
    fs::write(&dl, &bad).unwrap();
    assert!(err(ask(&w, 0, Request::Install { id: ID.into() })).contains("not the one the catalog names"));
    assert!(!dl.exists());
    // Not in the catalog.
    assert!(err(ask(&w, 0, Request::Install { id: "org.atrium.nope".into() })).contains("not in the catalog"));
    // A side-loaded archive signed by nobody the machine trusts.
    fs::write(w.d.join("x.insula"), &good).unwrap();
    assert!(err(ask(&w, 0, Request::InstallLocal { path: w.d.join("x.insula").display().to_string() })).contains("trust"));
    // ...and with the platform key on the side-load list it installs.
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/p.pem"), &w.plat.pk).unwrap();
    let r = ask(&w, 0, Request::InstallLocal { path: w.d.join("x.insula").display().to_string() });
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().source, "side-load");
    // A garbage archive: the worker refuses, nothing installed changes.
    fs::write(w.d.join("junk.insula"), b"INSB\x02\0\0\0\xff\xff\xff\xff\xff\xff\xff\xff").unwrap();
    assert!(err(ask(&w, 0, Request::InstallLocal { path: w.d.join("junk.insula").display().to_string() })).contains("too many"));
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(1));
    let _ = Path::new("");
}

#[test]
fn the_sheet_installs_what_the_person_saw() {
    let w = world("sheet");
    publish(&w, "1.0", &elf(1));
    sync(&w);
    let shown = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };
    assert_eq!(shown.len(), 64);
    let approved = |m: &str| Request::InstallApproved { id: ID.into(), manifest_sha256: m.into(), for_uid: 1001 };
    // Only the sheet's uid (or root) may send it.
    assert!(err(ask(&w, 1001, approved(&shown))).contains("install sheet"));
    // A release published after the sheet was shown is not what was approved.
    publish(&w, "1.1", &elf(2));
    sync(&w);
    assert!(err(ask(&w, 65042, approved(&shown))).contains("catalog changed"));
    assert!(w.daemon.store().get(ID).unwrap().is_none());
    let now = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };
    assert_eq!(ask(&w, 65042, approved(&now)), Response::Done { id: ID.into(), version: "1.1".into() });
    let rec = w.daemon.store().get(ID).unwrap().unwrap();
    assert_eq!(rec.installed_by, 1001, "recorded for the person, not the sheet");
    // The sheet may not remove, roll back, side-load or sync.
    assert!(err(ask(&w, 65042, Request::Uninstall { id: ID.into() })).contains("administrator"));
    assert!(err(ask(&w, 65042, Request::Install { id: ID.into() })).contains("administrator"));
}

#[test]
fn over_the_network() {
    let w = world("net");
    let sha = publish(&w, "1.0", &elf(1));
    // The catalog "served" at https://example.org/cat/.
    std::os::unix::fs::symlink(w.d.join("cat"), w.d.join("web/example.org/cat")).unwrap();
    // Nothing downloaded yet: the archive comes through the fetcher.
    fs::remove_file(w.daemon.downloads().join(format!("{sha}.insula"))).unwrap();
    assert!(matches!(ask(&w, 0, Request::Sync { from: String::new() }), Response::Synced { entries: 1, .. }));
    assert_eq!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { id: ID.into(), version: "1.0".into() });
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(1));
    // A server that hands out other bytes: refused, nothing kept.
    let sha2 = publish(&w, "1.1", &elf(2));
    fs::remove_file(w.daemon.downloads().join(format!("{sha2}.insula"))).unwrap();
    fs::write(w.d.join("web/example.org/1.1.insula"), b"INSB not the archive").unwrap();
    assert!(matches!(ask(&w, 0, Request::Sync { from: "https://example.org/cat".into() }), Response::Synced { entries: 2, .. }));
    let e = err(ask(&w, 0, Request::Install { id: ID.into() }));
    assert!(e.contains("not the archive the catalog names"), "{e}");
    assert!(!w.daemon.downloads().join(format!("{sha2}.insula")).exists());
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");
    // A missing file and a catalog that isn't there.
    fs::remove_file(w.d.join("web/example.org/1.1.insula")).unwrap();
    assert!(err(ask(&w, 0, Request::Install { id: ID.into() })).contains("404"));
    assert!(err(ask(&w, 0, Request::Sync { from: "https://example.org/nothing/".into() })).contains("404"));
    // Only https.
    assert!(err(ask(&w, 0, Request::Sync { from: "https://someone@example.org/cat/".into() })).contains("not a plain https URL"));
}

#[test]
fn updates_and_the_daily_round() {
    let w = world("updates");
    publish(&w, "1.0", &elf(1));
    sync(&w);
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));
    let pending = |w: &W| match ask(w, 1001, Request::Updates) {
        Response::Updates { items, .. } => items,
        other => panic!("{other:?}"),
    };
    let tick = |w: &W| match w.daemon.tick(false).unwrap() {
        Response::Ticked { installed, waiting } => (installed, waiting),
        other => panic!("{other:?}"),
    };
    let version = |w: &W| w.daemon.store().get(ID).unwrap().unwrap().version;
    assert!(pending(&w).is_empty());

    // The publisher's default: in the background.
    publish(&w, "1.1", &elf(2));
    sync(&w);
    let p = pending(&w);
    assert_eq!((p.len(), p[0].action, p[0].name.as_str()), (1, Action::Background, "Hello"));
    assert_eq!(tick(&w), (vec![format!("{ID} 1.1")], 0));
    assert_eq!(version(&w), "1.1");

    // The publisher asks to be waited on: nothing installed, one notice.
    publish_m(&w, "1.2", &elf(3), "updates = \"notify\"\n", "clipboard = true\n");
    sync(&w);
    assert_eq!(pending(&w)[0].action, Action::Notify);
    assert_eq!(tick(&w), (vec![], 1));
    assert_eq!(version(&w), "1.1");
    let announced = || opifex::updates::PrefStore::new(&w.daemon.state).load().announced;
    assert_eq!(announced(), vec![format!("{ID} 1.2")]);
    tick(&w);
    assert_eq!(announced().len(), 1, "announced once per version");
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));

    // More capabilities: asked, whatever the class; the sheet sees the additions.
    publish_m(&w, "1.3", &elf(4), "", "clipboard = true\ncamera = true\n");
    sync(&w);
    let p = pending(&w);
    assert_eq!((p[0].action, p[0].added.clone()), (Action::Ask, vec!["camera".to_string()]));
    match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => assert_eq!(app.added, vec!["camera".to_string()]),
        other => panic!("{other:?}"),
    }
    assert_eq!(tick(&w), (vec![], 1));
    assert_eq!(version(&w), "1.2");
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));

    // A person may ask for more care, not less; only the installer or root.
    publish(&w, "1.4", &elf(5));
    sync(&w);
    assert!(err(ask(&w, 1001, Request::SetUpdates { id: ID.into(), care: "notify".into() })).contains("administrator"));
    assert_eq!(ask(&w, 0, Request::SetUpdates { id: ID.into(), care: "notify".into() }), Response::Ok);
    assert_eq!(pending(&w)[0].action, Action::Notify);
    assert!(err(ask(&w, 0, Request::SetUpdates { id: ID.into(), care: "never".into() })).contains("care"));
    assert_eq!(ask(&w, 0, Request::SetUpdates { id: ID.into(), care: "auto".into() }), Response::Ok);
    assert_eq!(pending(&w)[0].action, Action::Background);
    // The daily round is root's.
    assert!(err(ask(&w, 1001, Request::Tick)).contains("administrator"));
}

const FONT: &str = "org.atrium.font.test-jp";

fn font_package(w: &W, v: &str, tag: u8) -> PathBuf {
    let t = w.d.join(format!("font{v}"));
    let _ = fs::remove_dir_all(&t);
    fs::create_dir_all(&t).unwrap();
    for f in ["TestJP-Regular.ttf", "TestJP-Bold.ttf"] {
        fs::write(t.join(f), [&[0u8, 1, 0, 0][..], &[tag; 60]].concat()).unwrap();
    }
    fs::write(t.join("OFL.txt"), "SIL Open Font License 1.1\n").unwrap();
    let m = format!("kind = \"font\"\n[font]\nid = \"{FONT}\"\nname = \"Test JP\"\nversion = \"{v}\"\nlicense = \"OFL-1.1\"\n\
                     description = \"Japanese, sans serif\"\nlanguages = [\"ja\"]\n\n\
                     [[face]]\nfamily = \"Test Sans JP\"\nfile = \"TestJP-Regular.ttf\"\nweight = 400\nranges = \"3040-30FF,4E00-9FFF\"\n\n\
                     [[face]]\nfamily = \"Test Sans JP\"\nfile = \"TestJP-Bold.ttf\"\nweight = 700\nranges = \"3040-30FF,4E00-9FFF\"\n");
    opifex::font::pack(&t, &m, Some(&w.plat.sk)).unwrap();
    t
}

fn layer_package(w: &W, v: &str) -> PathBuf {
    let t = w.d.join(format!("layer{v}"));
    let _ = fs::remove_dir_all(&t);
    fs::create_dir_all(t.join("bin")).unwrap();
    fs::write(t.join("bin/rustc"), elf(9)).unwrap();
    let m = format!("kind = \"layer\"\n[layer]\nname = \"rust\"\nversion = \"{v}\"\narch = \"{}\"\nmount = \"/atrium/toolchains/rust\"\npath = [\"bin\"]\n",
                    opifex_arch());
    opifex::layer::pack(&t, &m, Some(&w.plat.sk)).unwrap();
    t
}

#[test]
fn fonts_and_layers_from_the_catalog() {
    let w = world("kinds");
    let f = font_package(&w, "1.0", 1);
    publish_dir(&w, &f, "any", "f1.0");
    let l = layer_package(&w, "1.100.0");
    publish_dir(&w, &l, opifex_arch(), "l1.100.0");
    assert!(matches!(sync(&w), Response::Synced { entries: 2, .. }));
    assert_eq!(ask(&w, 1001, Request::Search { text: "japanese".into() }), Response::Found { ids: vec![FONT.into()] });

    // A font: any person, through the sheet.
    let sha = match ask(&w, 1001, Request::Describe { id: FONT.into(), for_uid: None }) {
        Response::Described { app } => {
            assert_eq!((app.kind.as_str(), app.name.as_str(), app.description.as_str()), ("font", "Test JP", "Japanese, sans serif"));
            assert!(app.capabilities.is_empty());
            app.manifest_sha256
        }
        other => panic!("{other:?}"),
    };
    let approved = |id: &str, sha: &str| Request::InstallApproved { id: id.into(), manifest_sha256: sha.into(), for_uid: 1001 };
    assert_eq!(ask(&w, 65042, approved(FONT, &sha)), Response::Done { id: FONT.into(), version: "1.0".into() });
    let pins = fs::read_to_string(w.daemon.fonts.join("pins")).unwrap();
    let faces = atrium_fonts::extra::parse(&pins);
    assert_eq!(faces.len(), 2);
    assert_eq!(faces[0].0.file, format!("{FONT}/TestJP-Regular.ttf"));
    let rec = w.daemon.store().get(FONT).unwrap().unwrap();
    assert_eq!((rec.kind.as_str(), rec.installed_by), ("font", 1001));
    assert!(err(ask(&w, 0, Request::Rollback { id: FONT.into() })).contains("only apps"));

    // Its update goes in on the daily round.
    let f2 = font_package(&w, "1.1", 2);
    publish_dir(&w, &f2, "any", "f1.1");
    sync(&w);
    match w.daemon.tick(false).unwrap() {
        Response::Ticked { installed, waiting } => assert_eq!((installed, waiting), (vec![format!("{FONT} 1.1")], 0)),
        other => panic!("{other:?}"),
    }
    assert_ne!(fs::read_to_string(w.daemon.fonts.join("pins")).unwrap(), pins);

    // A layer: an administrator's.
    let lsha = match ask(&w, 1001, Request::Describe { id: "rust".into(), for_uid: None }) {
        Response::Described { app } => { assert_eq!(app.kind, "layer"); app.manifest_sha256 }
        other => panic!("{other:?}"),
    };
    assert!(err(ask(&w, 65042, approved("rust", &lsha))).contains("administrator"));
    assert_eq!(ask(&w, 0, Request::Install { id: "rust".into() }), Response::Done { id: "rust".into(), version: "1.100.0".into() });
    assert!(w.daemon.root.join("layers/rust@1.100.0/bin/rustc").is_file());
    let l2 = layer_package(&w, "1.101.0");
    publish_dir(&w, &l2, opifex_arch(), "l1.101.0");
    sync(&w);
    match ask(&w, 1001, Request::Updates) {
        Response::Updates { items, .. } => {
            assert_eq!(items.len(), 1);
            assert_eq!((items[0].id.as_str(), items[0].action), ("rust", Action::Notify));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(ask(&w, 0, Request::Install { id: "rust".into() }), Response::Done { id: "rust".into(), version: "1.101.0".into() });
    // The version before stays for workspaces that name it.
    assert!(w.daemon.root.join("layers/rust@1.100.0").is_dir());

    // Removing.
    assert!(matches!(ask(&w, 0, Request::Uninstall { id: FONT.into() }), Response::Done { .. }));
    assert_eq!(fs::read_to_string(w.daemon.fonts.join("pins")).unwrap(), "# atrium-fonts pins 1\n");
    assert!(!w.daemon.fonts.join(FONT).exists());
    assert!(matches!(ask(&w, 0, Request::Uninstall { id: "rust".into() }), Response::Done { .. }));
    assert!(!w.daemon.root.join("layers/rust@1.101.0").exists());
}

#[test]
fn a_driver_with_its_firmware() {
    let w = world("driver");
    let drv = "org.atrium.driver.rtl";
    let fw = w.d.join("fwpkg");
    fs::create_dir_all(&fw).unwrap();
    fs::write(fw.join("rtl8153a-4.fw"), b"blob").unwrap();
    opifex::driver::pack_firmware(&fw, "kind = \"firmware\"\n[firmware]\nid = \"org.atrium.firmware.rtl\"\nname = \"RTL firmware\"\n\
        version = \"1\"\nlicense = \"LicenseRef-Realtek\"\nplace = \"jailed\"\ndir = \"rtl8153\"\n", Some(&w.plat.sk)).unwrap();
    publish_dir(&w, &fw, "any", "fw1");
    let t = w.d.join("drvpkg");
    fs::create_dir_all(&t).unwrap();
    fs::write(t.join("rtl"), elf(3)).unwrap();
    fs::write(t.join("devices.toml"), format!("[[rule]]\nname = \"rtl\"\nclass = \"usb\"\nusb_ids = [\"0bda:8153\"]\nnodes = [\"ugen{{bus}}.{{addr}}\"]\n\
        owner = \"driver:rtl\"\n\n[driver.rtl]\nexec = \"/usr/local/libexec/atrium/drivers/{drv}/rtl\"\nargv = [\"rtl\"]\nuid = 61060\ngid = 61060\n\
        jail = \"atrium-driver-rtl-{{usb}}\"\nroot = \"/var/lib/atrium/jails/driver-rtl-{{usb}}\"\ndevfs_ruleset = 33\nsysfil = \"device\"\n")).unwrap();
    opifex::driver::pack_driver(&t, &format!("kind = \"driver\"\n[driver]\nid = \"{drv}\"\nname = \"Realtek USB Ethernet\"\nversion = \"1.0\"\n\
        license = \"BSD-2-Clause\"\nfirmware = [\"org.atrium.firmware.rtl\"]\n\n[[match]]\nclass = \"usb\"\nusb_ids = [\"0bda:8153\"]\n"), Some(&w.plat.sk)).unwrap();
    publish_dir(&w, &t, opifex_arch(), "d1");
    assert!(matches!(sync(&w), Response::Synced { entries: 2, .. }));

    // The lookup is local: devices.idx after the sync.
    let idx = fs::read_to_string(w.daemon.state.join("devices.idx")).unwrap();
    assert_eq!(opifex::driver::lookup(&idx, Some(((0x0bda, 0x8153), [0xff, 0, 0])), &[]), vec![drv.to_string()]);

    // An administrator's: not through the sheet.
    let sha = match ask(&w, 1001, Request::Describe { id: drv.into(), for_uid: None }) {
        Response::Described { app } => { assert_eq!((app.kind.as_str(), app.name.as_str()), ("driver", "Realtek USB Ethernet")); app.manifest_sha256 }
        other => panic!("{other:?}"),
    };
    assert!(err(ask(&w, 65042, Request::InstallApproved { id: drv.into(), manifest_sha256: sha, for_uid: 1001 })).contains("administrator"));
    assert_eq!(ask(&w, 0, Request::Install { id: drv.into() }), Response::Done { id: drv.into(), version: "1.0".into() });
    let sys = &w.daemon.system;
    assert!(sys.join(format!("usr/local/etc/atrium/devices.d/60-{drv}.toml")).is_file());
    assert!(sys.join(format!("usr/local/libexec/atrium/drivers/{drv}/rtl")).is_file());
    assert_eq!(fs::read(sys.join("usr/local/share/atrium/firmware/rtl8153/rtl8153a-4.fw")).unwrap(), b"blob");
    assert_eq!(w.daemon.store().get("org.atrium.firmware.rtl").unwrap().unwrap().kind, "firmware");

    assert!(matches!(ask(&w, 0, Request::Uninstall { id: drv.into() }), Response::Done { .. }));
    assert!(!sys.join(format!("usr/local/etc/atrium/devices.d/60-{drv}.toml")).exists());
    assert!(matches!(ask(&w, 0, Request::Uninstall { id: "org.atrium.firmware.rtl".into() }), Response::Done { .. }));
    assert!(!sys.join("usr/local/share/atrium/firmware/rtl8153").exists());
}

// ── C7: a catalog someone added ─────────────────────────────────────────────

const TP: &str = "com.example.hello";
const SHEET: u32 = 65042;

struct Third { base: PathBuf, cat: K, roots: Vec<K> }

/// A third-party catalog served at https://apps.example.com/cat/.
fn third(w: &W) -> Third {
    let base = w.d.join("web/apps.example.com/cat");
    fs::create_dir_all(&base).unwrap();
    let (r1, r2, cat) = (key(30), key(31), key(32));
    let text = format!(
        "schema = \"{}\"\nname = \"Example Apps\"\nversion = 1\nexpires = 4000000000\nthreshold = 2\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n", oc::ROOT_SCHEMA, r1.pk, r2.pk, cat.pk);
    fs::write(base.join("root.toml"), text).unwrap();
    // The Atrium catalog "on the web" too, so a full sync reaches it.
    let _ = std::os::unix::fs::symlink(w.d.join("cat"), w.d.join("web/example.org/cat"));
    Third { base, cat, roots: vec![r1, r2] }
}

fn pub_entry(t: &Third, action: &str, id: &str, domains: &[&str], k: &K, signers: &[&K]) {
    let mut p = oc::publisher::PublisherEntry {
        id: id.into(), action: action.into(), name: "Example Ltd".into(), domains: domains.iter().map(|d| d.to_string()).collect(),
        kinds: vec!["app".into()], devices: false, key: k.pk.clone(), sigs: vec![] };
    for s in signers {
        p.sign_with(&s.sk, &s.pk).unwrap();
    }
    let log = oc::Log::third_party(&t.base);
    log.append(&[p.entry(now())]).unwrap();
    log.sign_head(&t.cat.sk, now(), 14).unwrap();
}

fn pub_app(w: &W, t: &Third, id: &str, v: &str, k: &K, publisher: &str) {
    let b = w.d.join(format!("tp-{id}-{v}"));
    let _ = fs::remove_dir_all(&b);
    fs::create_dir_all(b.join("bin")).unwrap();
    fs::write(b.join("bin/hello"), elf(v.len() as u8)).unwrap();
    fs::write(b.join("atrium.toml"), format!(
        "[app]\nid = \"{id}\"\nname = \"Example Hello\"\nversion = \"{v}\"\nentry = \"bin/hello\"\n\n[capabilities]\nclipboard = true\nidentity.webauthn = [\"example.com\", \"login.example.com\"]\n")).unwrap();
    opifex::app::pack(&b, Some(&k.sk)).unwrap();
    let bytes = opifex::archive::pack(&b).unwrap();
    let sha = oc::hex(&Sha256::digest(&bytes));
    fs::create_dir_all(w.d.join("web/dl.example.com")).unwrap();
    fs::write(w.d.join(format!("web/dl.example.com/{id}-{v}.insula")), &bytes).unwrap();
    let mut e = oc::release_entry(&b, opifex_arch(), &sha, bytes.len() as u64,
                                  vec![format!("https://dl.example.com/{id}-{v}.insula")], &k.pk, now()).unwrap();
    e.release.as_mut().unwrap().publisher = publisher.into();
    let log = oc::Log::third_party(&t.base);
    log.append(&[e]).unwrap();
    log.sign_head(&t.cat.sk, now(), 14).unwrap();
}

#[test]
fn a_catalog_someone_added() {
    let w = world("third");
    publish(&w, "1.0", &elf(1));
    let t = third(&w);
    let (k1, k2, k3, evil) = (key(40), key(41), key(42), key(43));
    let pid = oc::publisher::publisher_id(&k1.pk).unwrap();
    let eid = oc::publisher::publisher_id(&evil.pk).unwrap();
    pub_entry(&t, "register", &pid, &["example.com"], &k1, &[&k1]);
    pub_app(&w, &t, TP, "1.0", &k1, &pid);
    // A publisher claiming a bank's domain, with no proof there.
    pub_entry(&t, "register", &eid, &["bank.test"], &evil, &[&evil]);
    pub_app(&w, &t, "test.bank.app", "1.0", &evil, &eid);
    // example.com proves its publisher (the .well-known file).
    fs::create_dir_all(w.d.join("web/example.com/.well-known")).unwrap();
    fs::write(w.d.join("web/example.com/.well-known/atrium-publisher"), oc::publisher::proof_text(&pid)).unwrap();
    // example.com lets the app use its passkeys; login.example.com says nothing.
    fs::write(w.d.join("web/example.com/.well-known/atrium-apps"), format!("# ours\n{pid} {TP}\n")).unwrap();

    let url = "https://apps.example.com/cat/";
    let sha = match ask(&w, 1001, Request::PreviewCatalog { url: url.into() }) {
        Response::CatalogPreview { name, root_sha256, warning, .. } => {
            assert_eq!(name, "Example Apps");
            assert!(warning.contains("nobody but its publisher"));
            root_sha256
        }
        other => panic!("{other:?}"),
    };
    let add = |uid, machine, sha: &str| ask(&w, uid, Request::AddCatalog { url: url.into(), root_sha256: sha.into(), machine, for_uid: 1001 });
    assert!(err(add(1001, false, &sha)).contains("administrator"), "a person adds one through the sheet");
    assert!(err(add(SHEET, true, &sha)).contains("administrator"), "everyone's: an administrator's");
    assert!(err(add(SHEET, false, &"00".repeat(32))).contains("changed since"));
    match add(SHEET, false, &sha) {
        Response::CatalogAdded { slug, summary, .. } => {
            assert_eq!(slug, "apps.example.com");
            assert!(summary.contains("1 releases offered") && summary.contains("not proven: bank.test"), "{summary}");
        }
        other => panic!("{other:?}"),
    }
    assert!(err(add(SHEET, false, &sha)).contains("added already"));

    // Only the person who added it sees it; the unproven publisher's app is offered to nobody.
    let described = |uid, for_uid, id: &str| ask(&w, uid, Request::Describe { id: id.into(), for_uid });
    match described(1001, None, TP) {
        Response::Described { app } => {
            assert!(app.third_party);
            assert_eq!((app.publisher.as_str(), app.publisher_name.as_str(), app.catalog.as_str()), (pid.as_str(), "Example Ltd", "Example Apps"));
            assert_eq!(app.publisher_domains, vec!["example.com".to_string()]);
        }
        other => panic!("{other:?}"),
    }
    assert!(err(described(1002, None, TP)).contains("not in the catalog"));
    assert!(err(described(1002, Some(1001), TP)).contains("not in the catalog"), "for_uid only from the sheet");
    assert!(matches!(described(SHEET, Some(1001), TP), Response::Described { .. }));
    assert!(err(described(1001, None, "test.bank.app")).contains("not in the catalog"));
    assert_eq!(ask(&w, 1001, Request::Search { text: "example hello".into() }), Response::Found { ids: vec![TP.into()] });
    assert_eq!(ask(&w, 1002, Request::Search { text: "example hello".into() }), Response::Found { ids: vec![] });
    match ask(&w, 1002, Request::Catalogs) { Response::Catalogs { items } => assert_eq!(items.len(), 1), o => panic!("{o:?}") }
    match ask(&w, 1001, Request::Catalogs) {
        Response::Catalogs { items } => {
            assert_eq!(items.len(), 2);
            assert!(items[1].third_party && !items[1].machine && items[1].added_by == 1001);
            assert!(items[1].publishers.iter().any(|p| p.contains("proven: example.com")));
            assert!(items[1].publishers.iter().any(|p| p.contains("proven: none")));
        }
        o => panic!("{o:?}"),
    }

    // Installed through the sheet, for that person.
    let msha = match described(SHEET, Some(1001), TP) { Response::Described { app } => app.manifest_sha256, o => panic!("{o:?}") };
    assert_eq!(ask(&w, SHEET, Request::InstallApproved { id: TP.into(), manifest_sha256: msha, for_uid: 1001 }),
               Response::Done { id: TP.into(), version: "1.0".into() });
    let rec = w.daemon.store().get(TP).unwrap().unwrap();
    assert_eq!((rec.source.as_str(), rec.publisher.as_str(), rec.installed_by), ("catalog:apps.example.com", pid.as_str(), 1001));
    assert_eq!(rec.verified_rps, vec!["example.com".to_string()]);

    use opifex::advisory::{self, Notice, Snapshot};
    let visible = |uid, note: &str| {
        match ask(&w, uid, Request::AppUpdates { after: String::new() }) {
            Response::AppUpdates { rows } => rows.iter().any(|r| r.id == TP && r.notes.iter().any(|s| s.contains(note))),
            other => panic!("{other:?}"),
        }
    };
    let expires = now() + 3600;
    let notice = Notice { issuer: pid.clone(), id: "publisher-1".into(), sequence: 1,
        component: format!("app:{TP}"), app: TP.into(), affected: vec!["1.0".into()],
        fixed: vec![], withdrawn: false, addresses: None };
    let post = |serial, expires, n: &Notice, signer: &K| {
        let notice = advisory::sign("notice", n.clone(), &signer.sk).unwrap();
        let body = Snapshot { name: "Example Apps".into(), serial, expires, notices: vec![notice] };
        fs::write(t.base.join(advisory::FEED), serde_json::to_vec(&advisory::sign("feed", body, &t.cat.sk).unwrap()).unwrap()).unwrap();
        assert!(matches!(ask(&w, 0, Request::Sync { from: String::new() }), Response::Synced { .. }));
    };
    let atrium = Snapshot { name: "Atrium".into(), serial: 1, expires, notices: vec![] };
    fs::write(w.d.join("cat").join(advisory::FEED), serde_json::to_vec(&advisory::sign("feed", atrium, &w.cat.sk).unwrap()).unwrap()).unwrap();
    post(1, expires, &notice, &k1);
    assert!(visible(1001, "publisher-1") && !visible(1002, "publisher-1"));
    post(2, now()-1, &notice, &k1);
    assert!(visible(1001, "out of date") && visible(1001, "publisher-1"));
    let state = advisory::saved(&w.daemon.catalog().dir).unwrap();
    assert!(state.error.is_empty() && state.last_success > 0);
    // A rotated key is the same publisher: the update goes in the background.
    pub_entry(&t, "rotate", &pid, &["example.com"], &k2, &[&k1, &k2]);
    pub_app(&w, &t, TP, "1.1", &k2, &pid);
    match ask(&w, 0, Request::Sync { from: String::new() }) {
        Response::Synced { others, .. } => assert!(others.iter().any(|o| o.starts_with("apps.example.com: ")), "{others:?}"),
        o => panic!("{o:?}"),
    }
    let mut amendment = notice.clone();
    amendment.withdrawn = true; amendment.sequence = 2;
    post(2, expires, &amendment, &k1);
    assert!(visible(1001, "publisher-1"), "retired issuer cannot withdraw a finding");
    post(2, expires, &amendment, &k2);
    assert!(!visible(1001, "publisher-1") && !visible(1001, "out of date"));
    let ups = match ask(&w, 1001, Request::Updates) { Response::Updates { items, .. } => items, o => panic!("{o:?}") };
    let u = ups.iter().find(|u| u.id == TP).unwrap();
    assert_eq!((u.to.as_str(), u.action), ("1.1", Action::Background));
    assert!(matches!(ask(&w, 0, Request::Tick), Response::Ticked { .. }));
    assert_eq!(w.daemon.store().get(TP).unwrap().unwrap().version, "1.1");

    // A recovery (two root keys): the next update asks the person again.
    pub_entry(&t, "recover", &pid, &["example.com"], &k3, &[&t.roots[0], &t.roots[1], &k3]);
    pub_app(&w, &t, TP, "1.2", &k3, &pid);
    ask(&w, 0, Request::Sync { from: String::new() });
    let ups = match ask(&w, 1001, Request::Updates) { Response::Updates { items, .. } => items, o => panic!("{o:?}") };
    let u = ups.iter().find(|u| u.id == TP).unwrap();
    assert_eq!(u.action, Action::Ask);
    assert!(u.why.contains("recovery"), "{}", u.why);
    match described(SHEET, Some(1001), TP) { Response::Described { app } => assert!(app.recovered), o => panic!("{o:?}") }

    // Removing it: another person may not; the one who added it may. The app stays; its updates stop.
    assert!(err(ask(&w, 1002, Request::RemoveCatalog { slug: "apps.example.com".into() })).contains("only an administrator"));
    assert_eq!(ask(&w, 1001, Request::RemoveCatalog { slug: "apps.example.com".into() }), Response::Ok);
    assert!(w.daemon.root.join("apps").join(TP).is_dir());
    let ups = match ask(&w, 1001, Request::Updates) { Response::Updates { items, .. } => items, o => panic!("{o:?}") };
    assert!(!ups.iter().any(|u| u.id == TP));
}

/// Side-loading through the sheet (§7.4): the file comes as a descriptor,
/// opifexd holds a checked copy, and installs exactly that for the person.
#[test]
fn a_file_opened_through_the_sheet() {
    let w = world("sideload-sheet");
    publish(&w, "1.0", &elf(1));
    let file = w.d.join("web/example.org/1.0.insula");
    let open = || Some(std::os::fd::OwnedFd::from(fs::File::open(&file).unwrap()));
    let preview = |uid: u32| w.daemon.handle_with(uid, Request::PreviewLocal { for_uid: 1001 }, open());
    // Nobody on the side-load list signed it.
    assert!(err(preview(65042)).contains("trust"), "unsigned by a trusted key");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/p.pem"), &w.plat.pk).unwrap();
    // Only the sheet (or root) previews, and only with the file.
    assert!(err(preview(1001)).contains("only the install sheet"));
    assert!(err(ask(&w, 65042, Request::PreviewLocal { for_uid: 1001 })).contains("comes with the file"));
    let (token, app) = match preview(65042) {
        Response::LocalPreview { token, app } => (token, app),
        other => panic!("{other:?}"),
    };
    assert!(app.local && app.kind == "app" && app.id == ID && app.latest == "1.0", "{app:?}");
    assert!(app.capabilities.contains(&"clipboard".to_string()));
    assert_eq!(app.archive_size, fs::metadata(&file).unwrap().len());
    // A different manifest, or another person, installs nothing and uses the token up.
    let approve = |token: &str, sha: &str, uid: u32| ask(&w, 65042, Request::InstallLocalApproved {
        token: token.into(), manifest_sha256: sha.into(), for_uid: uid });
    assert!(err(approve(&token, &"0".repeat(64), 1001)).contains("not the file the sheet showed"));
    assert!(err(approve(&token, &app.manifest_sha256, 1001)).contains("no longer held"));
    assert!(w.daemon.store().get(ID).unwrap().is_none());
    let token = match preview(65042) { Response::LocalPreview { token, .. } => token, other => panic!("{other:?}") };
    assert!(err(approve(&token, &app.manifest_sha256, 1002)).contains("not the file the sheet showed"));
    // A person on the sheet: installed for them, as a side-load.
    let token = match preview(65042) { Response::LocalPreview { token, .. } => token, other => panic!("{other:?}") };
    assert!(err(ask(&w, 1001, Request::InstallLocalApproved { token: token.clone(), manifest_sha256: app.manifest_sha256.clone(), for_uid: 1001 }))
        .contains("install sheet"), "a person can't approve their own");
    let r = approve(&token, &app.manifest_sha256, 1001);
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
    let rec = w.daemon.store().get(ID).unwrap().unwrap();
    assert_eq!((rec.source.as_str(), rec.installed_by), ("side-load", 1001));
    // An app's uid (Files, Artifex) stands for its person; a person's own
    // uid is theirs; an owner with no account, or no readable registry,
    // refuses rather than recording the app.
    fs::write(&w.daemon.app_registry, "50007 root org.atrium.artifex\n50008 no-such-person-here org.atrium.files\n").unwrap();
    assert_eq!(w.daemon.person_for(50007), Ok(0));
    assert_eq!(w.daemon.person_for(1001), Ok(1001));
    assert!(w.daemon.person_for(50008).unwrap_err().contains("no account"));
    fs::create_dir_all(w.daemon.app_registry.with_extension("d")).unwrap();
    let saved = w.daemon.app_registry.with_extension("saved");
    fs::rename(&w.daemon.app_registry, &saved).unwrap();
    std::os::unix::fs::symlink(w.daemon.app_registry.with_extension("d"), &w.daemon.app_registry).unwrap();
    assert!(w.daemon.person_for(50007).unwrap_err().contains("app registry"));
    fs::remove_file(&w.daemon.app_registry).unwrap();
    fs::rename(&saved, &w.daemon.app_registry).unwrap();
    // Approved for an app: recorded for its person.
    let c = w.daemon.store();
    c.remove(ID).unwrap();
    let _ = fs::remove_dir_all(w.daemon.root.join("apps").join(ID));
    let token = match w.daemon.handle_with(65042, Request::PreviewLocal { for_uid: 50007 }, open()) {
        Response::LocalPreview { token, .. } => token, other => panic!("{other:?}") };
    let r = approve(&token, &app.manifest_sha256, 50007);
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().installed_by, 0, "the app's person");
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(1));
    // Nothing is left held.
    assert_eq!(fs::read_dir(w.daemon.state.join("held")).unwrap().count(), 0);
    // An app a catalog keeps up to date doesn't take a file over it.
    sync(&w);
    let c = w.daemon.store();
    let mut rec = c.get(ID).unwrap().unwrap();
    rec.source = "catalog:atrium".into();
    c.put(rec).unwrap();
    assert!(err(preview(65042)).contains("updates from there"));
}

/// The platform key was stolen and 1.1 is the thief's: root.toml version 2
/// retires the key at entry 1. The installed 1.1 is revoked, told once,
/// loudly, and the newest release that still counts (the older 1.0) is
/// offered in its place.
#[test]
fn a_revoked_install() {
    let w = world("revoked");
    publish(&w, "1.0", &elf(1));
    publish(&w, "1.1", &elf(2));
    sync(&w);
    assert_eq!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { id: ID.into(), version: "1.1".into() });

    let (r1, new_plat) = (key(1), key(9));
    let old = fs::read_to_string(w.d.join("cat/root.toml")).unwrap();
    let text = old.replace("version = 1\n", "version = 2\n").replace(&w.plat.pk, &new_plat.pk)
        + &format!("\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\nuntil = 1\n", w.plat.pk);
    fs::write(w.d.join("cat/root.toml"), &text).unwrap();
    fs::write(w.d.join("cat/root.toml.sig"), oc::sign_root(&text, &r1.sk, &r1.pk).unwrap()).unwrap();
    oc::Log::open(&w.d.join("cat")).sign_head(&w.cat.sk, now(), 14).unwrap();
    assert!(matches!(sync(&w), Response::Synced { releases: 1, .. }));

    assert_eq!(w.daemon.revoked_installed().unwrap(), vec![format!("{ID} 1.1")]);
    let items = match ask(&w, 1001, Request::Updates) { Response::Updates { items, .. } => items, o => panic!("{o:?}") };
    assert_eq!((items.len(), items[0].to.as_str(), items[0].action), (1, "1.0", Action::Notify));
    assert!(items[0].why.contains("revoked"));
    w.daemon.tick(false).unwrap();
    w.daemon.tick(false).unwrap();
    let announced = opifex::updates::PrefStore::new(&w.daemon.state).load().announced;
    assert_eq!(announced.iter().filter(|a| a.starts_with("revoked ")).count(), 1, "told once");
    assert_eq!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { id: ID.into(), version: "1.0".into() });
    assert!(w.daemon.revoked_installed().unwrap().is_empty());
}

/// A base update reaches installed apps: `refresh-base` swaps in a tree with
/// the base's new rtld, once, and a rollback gets the current one too.
#[test]
fn base_files_follow_the_base() {
    let w = world("rebase");
    publish(&w, "1.0", &elf(1));
    sync(&w);
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));
    publish(&w, "1.1", &elf(2));
    sync(&w);
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));
    let app = w.daemon.root.join("apps").join(ID);
    assert_eq!(fs::read(app.join("libexec/ld-elf.so.1")).unwrap(), b"rtld");
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().base.len(), 1);
    assert_eq!(ask(&w, 0, Request::RefreshBase), Response::Refreshed { apps: vec![], failed: vec![] });

    fs::write(w.daemon.sysroot.join("libexec/ld-elf.so.1"), b"rtld 2").unwrap();
    assert!(err(ask(&w, 1001, Request::RefreshBase)).contains("administrator"));
    assert_eq!(ask(&w, 0, Request::RefreshBase), Response::Refreshed { apps: vec![ID.into()], failed: vec![] });
    assert_eq!(fs::read(app.join("libexec/ld-elf.so.1")).unwrap(), b"rtld 2");
    assert_eq!(fs::read(app.join("bin/hello")).unwrap(), elf(2));
    assert_eq!(ask(&w, 0, Request::RefreshBase), Response::Refreshed { apps: vec![], failed: vec![] });

    // The kept 1.0 tree has the old rtld; rolling back refreshes it.
    assert_eq!(ask(&w, 0, Request::Rollback { id: ID.into() }), Response::Done { id: ID.into(), version: "1.0".into() });
    assert_eq!(fs::read(app.join("libexec/ld-elf.so.1")).unwrap(), b"rtld 2");
    assert_eq!(fs::read(app.join("bin/hello")).unwrap(), elf(1));
    assert_eq!(fs::read_dir(w.daemon.root.join("opifex/staging")).unwrap().count(), 0);
}

/// Two independently published app trees carry the same decoder. The optional
/// FreeBSD gate pins two lower mounts just as parent and worker jails do.
#[test]
fn app_updates_follow_each_installed_and_mounted_build() {
    use opifex::{advisory::{self, Notice, Snapshot}, health::AppStatus, revision};
    const LIB: &str = "org.atrium.gatelibrary";
    const WORKER: &str = "org.atrium.gateworker";
    let mut w = world("component-updates");
    let live = std::env::var_os("OPIFEX_GATE_MOUNTS").is_some();
    struct GateKey(PathBuf);
    impl Drop for GateKey { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
    let launcher = std::env::var_os("OPIFEX_TEST_PORTCULLIS");
    let _key = launcher.as_ref().map(|_| {
        assert!(live);
        w.daemon.sysroot = PathBuf::from("/");
        let dir = Path::new(portcullis_trust::PUBLISHERS_DIR);
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("opifex-gate-{}.pem", std::process::id()));
        let mut file = fs::File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut file, w.plat.pk.as_bytes()).unwrap();
        GateKey(path)
    });
    if live {
        assert!(cfg!(target_os = "freebsd"));
        w.daemon.root = "/var/lib/atrium".into();
        for id in [LIB, WORKER] { assert!(!w.daemon.root.join("apps").join(id).exists()); }
    }
    let build = |id: &str, v: &str| {
        let b = w.d.join(format!("{id}-{v}"));
        let container = if id == LIB { "usr/lib/libdecoder.so" } else { "bin/worker" };
        fs::create_dir_all(b.join("bin")).unwrap();
        fs::create_dir_all(b.join("usr/lib")).unwrap();
        fs::write(b.join("bin/core"), elf(1)).unwrap();
        fs::write(b.join(container), elf(if v == "1" { 1 } else { 2 })).unwrap();
        let entry = if launcher.is_some() && id == WORKER { "bin/worker" } else { "bin/core" };
        // The bundle's other program under bin/ is named too.
        let other = match (id == WORKER, entry) {
            (true, "bin/worker") => "commands = [\"bin/core\"]\n",
            (true, _) => "commands = [\"bin/worker\"]\n",
            _ => "",
        };
        if launcher.is_some() {
            fs::copy("/bin/cat", b.join(entry)).unwrap();
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(b.join(entry)).unwrap(), v.as_bytes()).unwrap();
        }
        fs::write(b.join("atrium.toml"), format!(
            "[app]\nid = \"{id}\"\nname = \"Decoder\"\nversion = \"{v}\"\nentry = \"{entry}\"\nupdates = \"notify\"\n{other}[capabilities]\n")).unwrap();
        let input = w.d.join("build-inputs");
        fs::write(&input, format!("atrium-components-v1\ncomponent\tapp:{id}\t{v}\t-\tbin/core\ncomponent\torg.atrium.decoder:codec\t{v}\t-\t{container}\n")).unwrap();
        opifex::app::pack_with_components(&b, Some(&w.plat.sk), Some(&input)).unwrap();
        publish_dir(&w, &b, opifex_arch(), &format!("{id}-{v}"));
    };
    let notice = Notice { issuer: "platform".into(), id: "decoder-1".into(), sequence: 1,
        component: "org.atrium.decoder:codec".into(), app: String::new(), affected: vec!["1".into()],
        fixed: vec![], addresses: None, withdrawn: false };
    let feed = |serial, expires, n: Notice, signer: &str| {
        let body = Snapshot { name: "Atrium".into(), serial, expires, notices: vec![advisory::sign("notice", n, signer).unwrap()] };
        fs::write(w.d.join("cat").join(advisory::FEED), serde_json::to_vec(&advisory::sign("feed", body, &w.cat.sk).unwrap()).unwrap()).unwrap();
        assert!(matches!(sync(&w), Response::Synced { .. }));
    };
    let rows = || -> Vec<AppStatus> {
        let r = ask(&w, 1001, Request::AppUpdates { after: String::new() });
        match r { Response::AppUpdates { rows } => rows, other => panic!("{other:?}") }
    };
    let has = |id: &str, s: &str| rows().iter().any(|r| r.id == id && r.notes.iter().any(|n| n.contains(s)));
    let install = |id: &str, version: &str| assert_eq!(ask(&w, 0, Request::Install { id: id.into() }),
        Response::Done { id: id.into(), version: version.into() });
    build(LIB, "1"); build(WORKER, "1");
    let expires = now() + 3600;
    feed(1, expires, notice.clone(), &w.plat.sk);
    install(LIB, "1"); install(WORKER, "1");
    assert!(has(LIB, "decoder-1") && has(WORKER, "Waiting for the publisher"));
    assert_eq!(ask(&w, 1001, Request::ComponentUsers { project: "org.atrium.decoder:codec".into(), after: String::new() }),
        Response::Found { ids: vec![LIB.into(), WORKER.into()] });
    // An amended advisory with an unauthorized signature cannot clear either finding.
    let mut withdrawal = notice.clone();
    withdrawal.sequence = 2; withdrawal.withdrawn = true;
    feed(2, expires, withdrawal.clone(), &w.cat.sk);
    assert!(has(WORKER, "decoder-1") && has(WORKER, "out of date"));
    feed(1, expires, notice.clone(), &w.plat.sk);
    let pin = |id: &str, label: &str| {
        let dir = w.d.join(label);
        fs::create_dir_all(&dir).unwrap();
        let tree = w.daemon.root.join("apps").join(id);
        let lock = portcullis_mounts::hold_installed(&tree).unwrap();
        portcullis_mounts::sys::nmount(&[("fstype","nullfs"),("fspath",dir.to_str().unwrap()),("target",tree.to_str().unwrap())], 1).unwrap();
        portcullis_mounts::record_lower_revision(&tree, &dir).unwrap();
        drop(lock);
        dir
    };
    let launch = |id: &str, tag: &str| launcher.as_ref().map(|cli| {
        use std::{io::{BufRead, Write}, process::{Command, Stdio}, sync::mpsc};
        let mut child = Command::new(cli).args(["exec", "--user", "opifexgate", "--instance", tag, id])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            std::io::BufReader::new(stdout).read_line(&mut line).unwrap();
            let _ = tx.send(line);
        });
        writeln!(child.stdin.as_mut().unwrap(), "ready-{tag}").unwrap();
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap(), format!("ready-{tag}\n"));
        child
    });
    let stop = |mut child: std::process::Child| {
        drop(child.stdin.take());
        for _ in 0..200 {
            if let Some(status) = child.try_wait().unwrap() { assert!(status.success()); return; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("one-shot worker failed to exit");
    };
    let running_parent = launch(LIB, "inventoryparent");
    let running_worker = launch(WORKER, "inventoryworker");
    let parent = live.then(|| pin(LIB, "parent"));
    let worker = live.then(|| pin(WORKER, "worker-old"));
    build(LIB, "2"); sync(&w);
    let appdir = w.daemon.root.join("apps").join(LIB);
    let verified = revision::at(&appdir, &w.daemon.state).unwrap();
    let guard = portcullis_mounts::revision_lock(&w.daemon.root, false).unwrap();
    std::thread::scope(|threads| {
        let update = threads.spawn(|| install(LIB, "2"));
        let staged = opifex::app::state(&w.daemon.root).join("staging").join(format!("{LIB}.{}", std::process::id())).join(revision::MARKER);
        for _ in 0..500 {
            if staged.is_file() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(staged.is_file(), "update reached activation");
        assert_eq!(revision::at(&appdir, &w.daemon.state).unwrap(), verified);
        if live {
            let target = w.d.join("paused-launch");
            fs::create_dir(&target).unwrap();
            portcullis_mounts::sys::nmount(&[("fstype","nullfs"),("fspath", target.to_str().unwrap()),("target", appdir.to_str().unwrap())], 1).unwrap();
            assert_eq!(revision::at(&target, &w.daemon.state).unwrap(), verified);
            portcullis_mounts::record_lower_revision(&appdir, &target).unwrap();
            portcullis_mounts::sys::unmount(&target, false).unwrap();
        }
        drop(guard);
        update.join().unwrap();
    });
    assert!(!has(LIB, "Waiting for the publisher") && has(WORKER, "Waiting for the publisher"));
    if let Some(parent) = parent {
        assert!(has(LIB, "Reopen"));
        portcullis_mounts::sys::unmount(&parent, false).unwrap();
        if let Some(child) = running_parent {
            assert!(has(LIB, "Reopen")); stop(child);
        }
        assert!(has(LIB, "Updated"));
    }
    let old = revision::at(&opifex::app::state(&w.daemon.root).join("prev").join(LIB), &w.daemon.state).unwrap().unwrap();
    assert!(has(LIB, "Rolling back"));
    assert!(err(ask(&w, 0, Request::Rollback { id: LIB.into() })).contains("confirmation"));
    let active = w.daemon.store().get(LIB).unwrap().unwrap();
    for (uid, target) in [(0, String::from("wrong")), (1001, revision::key(&old).unwrap())] {
        assert!(matches!(ask(&w, uid, Request::ConfirmRollback { id: LIB.into(), current: revision::key(&active).unwrap(), target }), Response::Error { .. }));
        assert_eq!(w.daemon.store().get(LIB).unwrap(), Some(active.clone()));
    }
    assert!(matches!(ask(&w, 0, Request::ConfirmRollback { id: LIB.into(), current: revision::key(&active).unwrap(), target: revision::key(&old).unwrap() }), Response::Done { .. }));
    assert_eq!(w.daemon.store().get(LIB).unwrap(), Some(old));
    assert!(has(LIB, "decoder-1"));
    build(WORKER, "2"); sync(&w); install(WORKER, "2");
    if let Some(worker) = worker {
        let parent = pin(WORKER, "parent-new");
        assert!(has(WORKER, "Reopen"));
        let new_parent = launch(WORKER, "inventorynew");
        if launcher.is_none() { assert_eq!(fs::read(worker.join("bin/worker")).unwrap(), elf(1)); }
        portcullis_mounts::sys::unmount(&worker, false).unwrap();
        if let Some(child) = running_worker {
            assert!(has(WORKER, "Reopen")); stop(child);
        }
        assert!(has(WORKER, "Updated"));
        if let Some(child) = new_parent { stop(child); }
        portcullis_mounts::sys::unmount(&parent, false).unwrap();
    }
    feed(2, now() - 1, withdrawal.clone(), &w.plat.sk);
    assert!(has(LIB, "out of date") && has(LIB, "decoder-1"));
    feed(2, expires, withdrawal, &w.plat.sk);
    assert!(!has(LIB, "decoder-1") && !has(LIB, "out of date"));
    feed(1, expires, notice, &w.plat.sk);
    assert!(has(LIB, "out of date") && !has(LIB, "decoder-1"));
    for id in [LIB, WORKER] { assert!(matches!(ask(&w, 0, Request::Uninstall { id: id.into() }), Response::Done { .. })); }
}

#[test]
fn activation_recovers_at_each_durable_rename_and_receipt_boundary() {
    use opifex::revision;
    let w = world("revision-recovery");
    let root = &w.daemon.root;
    let state = &w.daemon.state;
    for v in ["1", "2"] {
        publish(&w, v, &elf(v.as_bytes()[0]));
        sync(&w);
        assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));
    }
    let active = root.join("apps").join(ID);
    let retained = opifex::app::state(root).join("prev").join(ID);
    let staging = opifex::app::state(root).join("staging");
    let staged = staging.join("recovery-test");
    let new = revision::at(&active, state).unwrap().unwrap();
    let old = revision::at(&retained, state).unwrap().unwrap();
    for keep_previous in [true, false] {
        let previous = if keep_previous { retained.clone() } else { staging.join(format!(".retired-{ID}")) };
        for boundary in 0..4 {
            // Start with the two verified trees. Reconstruct the durable
            // filesystem state immediately after each step in the switch.
            fs::rename(&active, &staged).unwrap();
            fs::rename(&retained, &active).unwrap();
            w.daemon.store().put(old.clone()).unwrap();
            let intent = serde_json::json!({"id":ID, "staged":"recovery-test", "revision":revision::key(&new).unwrap(), "keep_previous":keep_previous});
            revision::write(&state.join(revision::JOURNAL), &serde_json::to_vec(&intent).unwrap()).unwrap();
            if boundary >= 1 { fs::rename(&active, &previous).unwrap(); }
            if boundary >= 2 { fs::rename(&staged, &active).unwrap(); }
            if boundary >= 3 { w.daemon.store().put(new.clone()).unwrap(); }
            // A base refresh may safely discard its old tree once no jail holds it.
            let saved = staging.join("old-fixture");
            if !keep_previous {
                let from = if boundary == 0 { &active } else { &previous };
                opifex::runtime::rebase(from, &saved, "bin/hello", &w.daemon.sysroot, false).unwrap();
            }
            revision::recover(root, state).unwrap();
            revision::recover(root, state).unwrap();
            assert_eq!(w.daemon.store().get(ID).unwrap().as_ref(), Some(&new));
            assert_eq!(revision::at(&active, state).unwrap().as_ref(), Some(&new));
            assert_eq!(fs::read(active.join("bin/hello")).unwrap(), elf(b'2'));
            if !keep_previous { fs::rename(&saved, &retained).unwrap(); }
            assert_eq!(revision::at(&retained, state).unwrap().as_ref(), Some(&old));
        }
    }
}

#[test]
fn private_legacy_records_and_large_component_pages() {
    use opifex::inventory::{self, Component, Inventory};
    let w = world("inventory-visibility");
    let mut rec: opifex::installed::Record = toml::from_str(
        "id='org.example.personal'\nversion='1'\nkind='app'\npublisher='local'\nsource='side-load'\ninstalled_by=1001\ntime=0\n"
    ).unwrap();
    w.daemon.store().put(rec.clone()).unwrap();
    let request = || Request::AppUpdates { after: String::new() };
    assert!(matches!(ask(&w, 1002, request()), Response::AppUpdates { rows } if rows.is_empty()));
    assert!(matches!(ask(&w, 1001, request()), Response::AppUpdates { rows } if rows[0].notes.iter().any(|n| n == "Component information unavailable") && rows[0].notes.iter().any(|n| n == "Manual updates")));
    rec.inventory = Some(Inventory { incomplete: vec![], components: (0..900).map(|i| Component {
        project: format!("org.example:codec{i}"), revision: "abc".into(), patch: "-".into(), path: "bin/decoder".into(), sha256: "a".repeat(64),
    }).collect() });
    w.daemon.store().put(rec.clone()).unwrap();
    assert!(serde_json::to_vec(&ask(&w, 1001, Request::Installed)).unwrap().len() < 1024);
    let mut offset = 0;
    let mut revision = String::new();
    loop {
        let page = ask(&w, 1001, Request::Components { id: rec.id.clone(), offset, revision: revision.clone() });
        assert!(serde_json::to_vec(&page).unwrap().len() < opifex::proto::MAX_LINE);
        let Response::Components { rows, next, revision: key, .. } = page else { panic!("{page:?}") };
        assert!(!rows.is_empty());
        offset += rows.len();
        revision = key;
        if next.is_none() { break; }
        assert_eq!(next, Some(offset));
    }
    assert_eq!(offset, 900);
    assert!(inventory::page(&rec, 1, "other").is_err());
    // These individually valid inventories together exceed the client reply limit.
    let apps: Vec<_> = (0..128).map(|i| {
        let mut app = rec.clone();
        app.id = format!("org.example.app{i}");
        app
    }).collect();
    assert!(serde_json::to_vec(&apps).unwrap().len() > 16 * 1024 * 1024);
    let list = Response::Installed { apps: apps.into_iter().map(opifex::installed::Record::list_entry).collect() };
    assert!(serde_json::to_vec(&list).unwrap().len() < opifex::proto::MAX_LINE);
}

#[test]
fn a_backport_only_clears_its_own_build_and_never_a_base_finding() {
    use opifex::advisory::{self, Notice, Snapshot};
    let w = world("backport");
    publish(&w, "1.0", &elf(1));
    sync(&w);
    assert!(matches!(ask(&w, 0, Request::Install { id: ID.into() }), Response::Done { .. }));
    let mut rec = w.daemon.store().get(ID).unwrap().unwrap();
    let inv = rec.inventory.as_mut().unwrap();
    inv.components[0].project = "org.atrium.decoder:codec".into();
    rec.base = vec![("lib/libc.so.7".into(), "b".repeat(64))];
    w.daemon.store().put(rec.clone()).unwrap();
    let upstream = Notice { issuer:"platform".into(), id:"upstream-1".into(), sequence:1, component:"org.atrium.decoder:codec".into(),
        app:String::new(), affected:vec!["1.0".into()], fixed:vec![], addresses:None, withdrawn:false };
    let base = Notice { component:"base:lib/libc.so.7".into(), id:"base-1".into(), affected:vec!["b".repeat(64)], ..upstream.clone() };
    let backport = Notice { app:ID.into(), id:"fix-1".into(), fixed:vec![rec.manifest_sha256.clone()], affected:vec![],
        addresses:Some(("platform".into(), "upstream-1".into())), ..upstream.clone() };
    let notices = [upstream, base, backport].into_iter().map(|n| advisory::sign("notice", n, &w.plat.sk).unwrap()).collect();
    let snapshot = Snapshot { name:"Atrium".into(), serial:1, expires:now()+3600, notices };
    fs::write(w.d.join("cat").join(advisory::FEED), serde_json::to_vec(&advisory::sign("feed", snapshot, &w.cat.sk).unwrap()).unwrap()).unwrap();
    sync(&w);
    let notes = || match ask(&w, 1001, Request::AppUpdates { after:String::new() }) {
        Response::AppUpdates { rows } => rows[0].notes.join("\n"), other => panic!("{other:?}"),
    };
    assert!(notes().contains("Requires a base update") && !notes().contains("upstream-1"));
    rec.manifest_sha256 = "c".repeat(64);
    w.daemon.store().put(rec.clone()).unwrap();
    assert!(notes().contains("upstream-1"));
    rec.inventory.as_mut().unwrap().components[0].project = "org.example.fork:codec".into();
    w.daemon.store().put(rec).unwrap();
    assert!(!notes().contains("upstream-1"));
}

#[test]
fn bootstrap_install_rechecks_ownership_under_the_activation_lock() {
    let w = world("bootstrap-race");
    publish(&w, "1.0", &elf(1));
    let root = &w.daemon.root;
    let lock = portcullis_mounts::revision_lock(root, true).unwrap();
    let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_opifex"))
        .arg("install").arg(w.d.join("b1.0")).arg("--root").arg(root)
        .arg("--sysroot").arg(&w.daemon.sysroot).arg("--allow-unsigned")
        .stderr(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(cli.try_wait().unwrap().is_none());
    // The first managed install publishes its marker before releasing the lock.
    let active = root.join("apps").join(ID);
    fs::create_dir_all(&active).unwrap();
    fs::write(active.join(opifex::revision::MARKER), "a".repeat(64)).unwrap();
    drop(lock);
    let output = cli.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("managed by opifexd"));
    assert!(!active.join("bin/hello").exists());
}

fn sample_provenance(commit_hex_pair: &str) -> oc::source::SourceProvenance {
    oc::source::SourceProvenance {
        url: "https://github.com/atrium-os/atrium.git".into(),
        commit: commit_hex_pair.repeat(20),
        archive_sha256: String::new(),
        lock_sha256: "ab".repeat(32),
        toolchains: vec!["rust@1.91.0".into()],
        build_kind: "cargo".into(),
        subdir: "apps/hello".into(),
        vendor_url: String::new(),
        vendor_sha256: String::new(),
        source_date_epoch: 1_796_572_800,
    }
}

fn publish_with_source(w: &W, v: &str, body: &[u8], prov: oc::source::SourceProvenance) -> PathBuf {
    let b = w.d.join(format!("b{v}"));
    let _ = fs::remove_dir_all(&b);
    fs::create_dir_all(b.join("bin")).unwrap();
    fs::write(b.join("bin/hello"), body).unwrap();
    fs::write(
        b.join("atrium.toml"),
        format!(
            "[app]\nid = \"{ID}\"\nname = \"Hello\"\nversion = \"{v}\"\nentry = \"bin/hello\"\ndescription = \"Says hello\"\n\n[capabilities]\nclipboard = true\n"
        ),
    )
    .unwrap();
    opifex::app::pack(&b, Some(&w.plat.sk)).unwrap();
    let bytes = opifex::archive::pack(&b).unwrap();
    let sha = oc::hex(&Sha256::digest(&bytes));
    fs::create_dir_all(w.daemon.downloads()).unwrap();
    fs::write(w.daemon.downloads().join(format!("{sha}.insula")), &bytes).unwrap();
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join(format!("web/example.org/{v}.insula")), &bytes).unwrap();
    let e = oc::release_entry_with_source(
        &b,
        opifex_arch(),
        &sha,
        bytes.len() as u64,
        vec![format!("https://example.org/{v}.insula")],
        &w.plat.pk,
        1_800_000_000,
        prov,
    )
    .unwrap();
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[e]).unwrap();
    log.sign_head(&w.cat.sk, now(), 14).unwrap();
    b
}

fn write_stub_fabrica(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn rebuild_source_approved_enforces_auth_binding_provenance_and_verified_match() {
    use opifex::daemon::SourceRebuildConfig;
    let mut w = world("rebuild-match");
    let bin_dir = w.d.join("stub-bin");
    let src_dir = w.d.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    let marker = w.d.join("fabrica-called.txt");

    let sentinel_fabrica = write_stub_fabrica(
        &bin_dir,
        "sentinel-fabrica",
        &format!("echo called > '{}'\nexit 99", marker.display()),
    );
    let sentinel_cfg = SourceRebuildConfig {
        fabrica_bin: Some(sentinel_fabrica),
        source_dir: Some(src_dir.clone()),
        ..SourceRebuildConfig::default()
    };

    // 1.0 has NO [release.source] provenance.
    publish(&w, "1.0", &elf(1));
    assert!(matches!(sync(&w), Response::Synced { entries: 1, .. }));
    let sha10 = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => {
            assert_eq!(app.source_summary, None);
            app.manifest_sha256
        }
        other => panic!("{other:?}"),
    };

    let req = |id: &str, sha: &str, for_uid: u32| Request::RebuildSourceApproved {
        id: id.into(),
        manifest_sha256: sha.into(),
        for_uid,
    };

    // Non-sheet, non-root caller is refused.
    assert!(
        err(w.daemon.handle_with_rebuild(1001, req(ID, &sha10, 1001), &sentinel_cfg))
            .contains("install sheet")
    );
    // When sheet_uid is None, even 65042 is refused.
    w.daemon.sheet_uid = None;
    assert!(
        err(w.daemon.handle_with_rebuild(65042, req(ID, &sha10, 1001), &sentinel_cfg))
            .contains("install sheet")
    );
    w.daemon.sheet_uid = Some(65042);

    // Invalid app ids and invalid manifest_sha256 are rejected before invoking fabrica.
    for bad_id in ["dev.local.org.atrium.hello", "../etc.passwd", "nodot", ""] {
        assert!(
            err(w.daemon.handle_with_rebuild(65042, req(bad_id, &sha10, 1001), &sentinel_cfg))
                .contains("source rebuild")
        );
    }
    for bad_sha in ["short", &"AB".repeat(32), &"zz".repeat(32)] {
        assert!(
            err(w.daemon.handle_with_rebuild(65042, req(ID, bad_sha, 1001), &sentinel_cfg))
                .contains("manifest_sha256")
        );
    }

    // Release without [release.source] fails closed with "source not published".
    let no_src_err = err(w.daemon.handle_with_rebuild(65042, req(ID, &sha10, 1001), &sentinel_cfg));
    assert!(no_src_err.contains("source not published"), "got: {no_src_err}");
    assert!(!marker.exists(), "fabrica must never be invoked when source is absent");

    // 1.1 publishes signed [release.source] provenance.
    let bundle11 = publish_with_source(&w, "1.1", &elf(11), sample_provenance("a1"));
    assert!(matches!(sync(&w), Response::Synced { entries: 2, .. }));
    let sha11 = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => {
            assert_eq!(
                app.source_summary.as_deref(),
                Some("Source: github.com/atrium-os/atrium@a1a1a1a1a1a1 (cargo)")
            );
            app.manifest_sha256
        }
        other => panic!("{other:?}"),
    };
    assert_ne!(sha10, sha11);

    // Stale manifest_sha256 from 1.0 is refused after 1.1 synced.
    let stale_err = err(w.daemon.handle_with_rebuild(65042, req(ID, &sha10, 1001), &sentinel_cfg));
    assert!(stale_err.contains("catalog changed"), "got: {stale_err}");
    assert!(!marker.exists(), "fabrica must never be invoked on stale manifest_sha256");

    // VerifiedMatch stub: audits temp file/dir modes (0600 release.toml, 0700 parent, 0700 --out),
    // checks scrubbed ambient secret env var, and copies verified b1.1 into --out.
    let audit_log = w.d.join("fabrica-audit.txt");
    let match_fabrica = write_stub_fabrica(
        &bin_dir,
        "match-fabrica",
        &format!(
            r#"
mode_of() {{ stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }}
sub="$1"; shift
rel="$1"; shift
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --source-dir|--vendor-dir|--vendor-archive|--fetch-cmd|--fetch-dir|--jaild-socket) shift 2 ;;
    *) shift ;;
  esac
done
parent="$(dirname "$rel")"
printf 'sub=%s rel=%s parent=%s out=%s secret=%s\n' \
  "$sub" "$(mode_of "$rel")" "$(mode_of "$parent")" "$(mode_of "$out")" "${{ARCA_TEST_SECRET:-absent}}" \
  > '{}'
cp -R '{}'/. "$out"/
"#,
            audit_log.display(),
            bundle11.display()
        ),
    );
    let match_cfg = SourceRebuildConfig {
        fabrica_bin: Some(match_fabrica),
        source_dir: Some(src_dir),
        ..SourceRebuildConfig::default()
    };

    // Ensure ambient secrets are scrubbed when opifexd invokes fabrica.
    std::env::set_var("ARCA_TEST_SECRET", "must-not-leak");
    let resp = w.daemon.handle_with_rebuild(65042, req(ID, &sha11, 1001), &match_cfg);
    std::env::remove_var("ARCA_TEST_SECRET");
    assert_eq!(resp, Response::Done { id: ID.into(), version: "1.1".into() });

    let audit = fs::read_to_string(&audit_log).unwrap();
    assert_eq!(
        audit.trim(),
        "sub=rebuild-release rel=600 parent=700 out=700 secret=absent",
        "unexpected fabrica invocation environment/permissions: {audit}"
    );

    // Installed binary and record preserve publisher identity and record for_uid (1001).
    let app_dir = w.daemon.root.join("apps").join(ID);
    assert_eq!(fs::read(app_dir.join("bin/hello")).unwrap(), elf(11));
    let rec = w.daemon.store().get(ID).unwrap().unwrap();
    assert_eq!(rec.version, "1.1");
    assert_eq!(rec.source, "catalog:Atrium");
    assert_eq!(rec.publisher, oc::key_id(&w.plat.pk).unwrap());
    assert_eq!(rec.installed_by, 1001, "must be recorded for the person, not the sheet");

    // Temp job directory cleaned up via RAII Drop.
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);
}

#[test]
fn rebuild_source_approved_refuses_diverged_and_tampered_outputs_without_mutating_apps() {
    use opifex::daemon::SourceRebuildConfig;
    let w = world("rebuild-diverge");
    let bin_dir = w.d.join("stub-bin");
    let src_dir = w.d.join("src");
    fs::create_dir_all(&src_dir).unwrap();

    // Install 1.0 first so we can verify installed apps remain completely untouched.
    publish(&w, "1.0", &elf(1));
    sync(&w);
    assert_eq!(
        ask(&w, 0, Request::Install { id: ID.into() }),
        Response::Done { id: ID.into(), version: "1.0".into() }
    );

    // Publish 1.1 with signed provenance.
    let bundle11 = publish_with_source(&w, "1.1", &elf(11), sample_provenance("b2"));
    sync(&w);
    let sha11 = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };

    // Prepare a diverged unsigned dev.local.org.atrium.hello fixture matching fabrica's Diverged output.
    let dev_fixture = w.d.join("diverged-dev");
    fs::create_dir_all(dev_fixture.join("bin")).unwrap();
    fs::write(dev_fixture.join("bin/hello"), elf(99)).unwrap();
    let dev_entries = opifex::content::index_tree(&dev_fixture).unwrap();
    let dev_idx = opifex::content::index_text(&dev_entries);
    let dev_digest = opifex::content::digest_text(&dev_idx);
    fs::write(dev_fixture.join("content.index"), &dev_idx).unwrap();
    fs::write(
        dev_fixture.join("atrium.toml"),
        format!(
            "[app]\nid = \"dev.local.{ID}\"\nname = \"Hello\"\nversion = \"1.1\"\nentry = \"bin/hello\"\ndescription = \"Says hello\"\n\n[bundle]\ncontent = \"{dev_digest}\"\n\n[capabilities]\nclipboard = true\n"
        ),
    )
    .unwrap();

    let copy_script = |src: &Path, extra: &str| {
        format!(
            r#"
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --source-dir|--vendor-dir|--vendor-archive|--fetch-cmd|--fetch-dir|--jaild-socket) shift 2 ;;
    *) shift ;;
  esac
done
cp -R '{}'/. "$out"/
{extra}
"#,
            src.display()
        )
    };

    let req = Request::RebuildSourceApproved {
        id: ID.into(),
        manifest_sha256: sha11,
        for_uid: 1001,
    };

    // Case 1: Diverged -> dev.local.* unsigned bundle: MUST fail and leave 1.0 untouched.
    let div_fabrica = write_stub_fabrica(&bin_dir, "div-fabrica", &copy_script(&dev_fixture, ""));
    let div_cfg = SourceRebuildConfig {
        fabrica_bin: Some(div_fabrica),
        source_dir: Some(src_dir.clone()),
        ..SourceRebuildConfig::default()
    };
    let div_err = err(w.daemon.handle_with_rebuild(65042, req.clone(), &div_cfg));
    assert!(div_err.contains("diverged"), "got: {div_err}");
    assert!(!w.daemon.root.join("apps").join(format!("dev.local.{ID}")).exists());
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(1));
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);

    // Case 2: Missing atrium.toml.sig on matching manifest -> refused.
    let nosig_fabrica = write_stub_fabrica(
        &bin_dir,
        "nosig-fabrica",
        &copy_script(&bundle11, r#"rm -f "$out/atrium.toml.sig""#),
    );
    let nosig_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(nosig_fabrica),
            source_dir: Some(src_dir.clone()),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(nosig_err.contains("atrium.toml.sig"), "got: {nosig_err}");
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");

    // Case 3: Wrong signer's atrium.toml.sig -> refused.
    let rogue = key(99);
    let manifest11 = fs::read(bundle11.join("atrium.toml")).unwrap();
    let rogue_sig_der = portcullis_sig::sign(&manifest11, &rogue.sk).unwrap();
    let rogue_sig_path = w.d.join("rogue.sig");
    fs::write(&rogue_sig_path, rogue_sig_der).unwrap();
    let badsig_fabrica = write_stub_fabrica(
        &bin_dir,
        "badsig-fabrica",
        &copy_script(
            &bundle11,
            &format!(r#"cp '{}' "$out/atrium.toml.sig""#, rogue_sig_path.display()),
        ),
    );
    let badsig_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(badsig_fabrica),
            source_dir: Some(src_dir.clone()),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(badsig_err.contains("signature"), "got: {badsig_err}");
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");

    // Case 4: Tampered binary after content.index -> caught by verified staging, 1.0 untouched.
    let tamper_fabrica = write_stub_fabrica(
        &bin_dir,
        "tamper-fabrica",
        &copy_script(&bundle11, r#"printf 'X' >> "$out/bin/hello""#),
    );
    let tamper_err = err(w.daemon.handle_with_rebuild(
        65042,
        req,
        &SourceRebuildConfig {
            fabrica_bin: Some(tamper_fabrica),
            source_dir: Some(src_dir),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(
        tamper_err.contains("bigger than the index") || tamper_err.contains("not the file"),
        "got: {tamper_err}"
    );
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(1));
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);
}

#[test]
fn rebuild_source_approved_bounds_timeout_output_and_rejects_unsafe_fabrica() {
    use opifex::daemon::SourceRebuildConfig;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let w = world("rebuild-hardening");
    let bin_dir = w.d.join("stub-bin");
    let src_dir = w.d.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    publish_with_source(&w, "1.0", &elf(1), sample_provenance("c3"));
    sync(&w);
    let sha = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };
    let req = Request::RebuildSourceApproved {
        id: ID.into(),
        manifest_sha256: sha,
        for_uid: 1001,
    };

    // Bare name ($PATH lookup), symlink, and world-writable fabrica binaries are all refused.
    let ok_stub = write_stub_fabrica(&bin_dir, "ok-stub", "exit 0");
    let link_stub = bin_dir.join("link-stub");
    std::os::unix::fs::symlink(&ok_stub, &link_stub).unwrap();
    let ww_stub = write_stub_fabrica(&bin_dir, "ww-stub", "exit 0");
    fs::set_permissions(&ww_stub, fs::Permissions::from_mode(0o777)).unwrap();
    for bad in [PathBuf::from("fabrica"), link_stub, ww_stub] {
        let e = err(w.daemon.handle_with_rebuild(
            65042,
            req.clone(),
            &SourceRebuildConfig {
                fabrica_bin: Some(bad.clone()),
                source_dir: Some(src_dir.clone()),
                ..SourceRebuildConfig::default()
            },
        ));
        assert!(e.contains("source rebuild"), "expected refusal for {}: {e}", bad.display());
    }

    // Hanging fabrica is killed by bounded wall-clock timeout without wedging opifexd.
    let hang_stub = write_stub_fabrica(&bin_dir, "hang-stub", "sleep 30");
    let start = Instant::now();
    let hang_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(hang_stub),
            source_dir: Some(src_dir.clone()),
            timeout: Duration::from_secs(1),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(hang_err.contains("timed out"), "got: {hang_err}");
    assert!(start.elapsed() < Duration::from_secs(8), "timeout wait took too long: {:?}", start.elapsed());
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);

    // Chatty failing fabrica emitting >128 KiB + ANSI escapes produces bounded printable-ASCII error.
    let chatty_stub = write_stub_fabrica(
        &bin_dir,
        "chatty-stub",
        "printf '\\033[31mboom ' >&2; dd if=/dev/zero bs=1024 count=160 2>/dev/null | tr '\\0' 'A' >&2; exit 2",
    );
    let chatty_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(chatty_stub),
            source_dir: Some(src_dir.clone()),
            timeout: Duration::from_secs(10),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(chatty_err.contains("status 2"), "got: {chatty_err}");
    assert!(chatty_err.len() <= 600, "diagnostic unbounded: {}", chatty_err.len());
    assert!(!chatty_err.contains('\x1b'));
    assert!(chatty_err.bytes().all(|b| (0x20..=0x7e).contains(&b)));
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);

    // Pre-existing world-writable or symlinked state/rebuild directory is refused fail-closed.
    let rebuild_dir = w.daemon.state.join("rebuild");
    fs::set_permissions(&rebuild_dir, fs::Permissions::from_mode(0o777)).unwrap();
    let ww_dir_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(ok_stub.clone()),
            source_dir: Some(src_dir.clone()),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(ww_dir_err.contains("world-writable"), "got: {ww_dir_err}");
    fs::remove_dir_all(&rebuild_dir).unwrap();
    let real_target = w.d.join("symlink-target");
    fs::create_dir_all(&real_target).unwrap();
    std::os::unix::fs::symlink(&real_target, &rebuild_dir).unwrap();
    let link_dir_err = err(w.daemon.handle_with_rebuild(
        65042,
        req.clone(),
        &SourceRebuildConfig {
            fabrica_bin: Some(ok_stub),
            source_dir: Some(src_dir.clone()),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(link_dir_err.contains("not a non-symlink directory"), "got: {link_dir_err}");
    fs::remove_file(&rebuild_dir).unwrap();

    // Detached grandchild holding stdout/stderr open cannot block run_fabrica_bounded past grace.
    let grandchild_stub = write_stub_fabrica(&bin_dir, "grandchild-stub", "(sleep 3 &) ; echo fail >&2 ; exit 3");
    let g_start = Instant::now();
    let g_err = err(w.daemon.handle_with_rebuild(
        65042,
        req,
        &SourceRebuildConfig {
            fabrica_bin: Some(grandchild_stub),
            source_dir: Some(src_dir),
            timeout: Duration::from_secs(10),
            ..SourceRebuildConfig::default()
        },
    ));
    assert!(g_err.contains("status 3"), "got: {g_err}");
    assert!(g_start.elapsed() < Duration::from_secs(2), "grandchild blocked wait: {:?}", g_start.elapsed());
}

#[test]
fn rebuild_source_approved_releases_lock_during_build_and_rejects_concurrent_catalog_change() {
    use opifex::daemon::SourceRebuildConfig;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let w = Arc::new(world("rebuild-concurrent"));
    let bin_dir = w.d.join("stub-bin");
    let src_dir = w.d.join("src");
    fs::create_dir_all(&src_dir).unwrap();

    let bundle10 = publish_with_source(&w, "1.0", &elf(10), sample_provenance("d4"));
    assert!(matches!(sync(&w), Response::Synced { entries: 1, .. }));
    let sha10 = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };

    // Part A: slow stub fabrica signals `started` then waits for `release`; while it runs,
    // concurrent read-only requests MUST complete without blocking on Daemon::lock.
    let started_a = w.d.join("started-a");
    let release_a = w.d.join("release-a");
    let gated_stub = |name: &str, started: &Path, release: &Path, bundle: &Path| {
        write_stub_fabrica(
            &bin_dir,
            name,
            &format!(
                r#"
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --source-dir|--vendor-dir|--vendor-archive|--fetch-cmd|--fetch-dir|--jaild-socket) shift 2 ;;
    *) shift ;;
  esac
done
touch '{}'
i=0
while [ ! -f '{}' ] && [ "$i" -lt 200 ]; do
  sleep 0.05
  i=$((i + 1))
done
cp -R '{}'/. "$out"/
"#,
                started.display(),
                release.display(),
                bundle.display()
            ),
        )
    };

    let stub_a = gated_stub("gated-a", &started_a, &release_a, &bundle10);
    let w_bg = Arc::clone(&w);
    let src_bg = src_dir.clone();
    let sha10_bg = sha10.clone();
    let rebuild_thr = std::thread::spawn(move || {
        w_bg.daemon.handle_with_rebuild(
            65042,
            Request::RebuildSourceApproved {
                id: ID.into(),
                manifest_sha256: sha10_bg,
                for_uid: 1001,
            },
            &SourceRebuildConfig {
                fabrica_bin: Some(stub_a),
                source_dir: Some(src_bg),
                timeout: Duration::from_secs(15),
                ..SourceRebuildConfig::default()
            },
        )
    });

    let wait_start = Instant::now();
    while !started_a.exists() {
        assert!(wait_start.elapsed() < Duration::from_secs(5), "stub A did not start");
        std::thread::sleep(Duration::from_millis(20));
    }

    // While stub A is paused mid-build, read-only requests complete immediately (no lock held).
    let ro_start = Instant::now();
    assert!(matches!(ask(&w, 1001, Request::Installed), Response::Installed { .. }));
    assert!(matches!(
        ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }),
        Response::Described { .. }
    ));
    assert!(matches!(ask(&w, 1001, Request::Updates), Response::Updates { .. }));
    assert!(ro_start.elapsed() < Duration::from_secs(2), "read-only ops blocked: {:?}", ro_start.elapsed());

    fs::write(&release_a, b"go").unwrap();
    assert_eq!(rebuild_thr.join().unwrap(), Response::Done { id: ID.into(), version: "1.0".into() });
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");

    // Part B: TOCTOU guard — while 1.1 is rebuilding unlocked, 1.2 is published and synced;
    // Phase 3 re-check under lock MUST fail closed and never install stale 1.1.
    let bundle11 = publish_with_source(&w, "1.1", &elf(11), sample_provenance("e5"));
    assert!(matches!(sync(&w), Response::Synced { entries: 2, .. }));
    let sha11 = match ask(&w, 1001, Request::Describe { id: ID.into(), for_uid: None }) {
        Response::Described { app } => app.manifest_sha256,
        other => panic!("{other:?}"),
    };

    let started_b = w.d.join("started-b");
    let release_b = w.d.join("release-b");
    let stub_b = gated_stub("gated-b", &started_b, &release_b, &bundle11);
    let w_bg2 = Arc::clone(&w);
    let src_bg2 = src_dir;
    let rebuild_thr2 = std::thread::spawn(move || {
        w_bg2.daemon.handle_with_rebuild(
            65042,
            Request::RebuildSourceApproved {
                id: ID.into(),
                manifest_sha256: sha11,
                for_uid: 1001,
            },
            &SourceRebuildConfig {
                fabrica_bin: Some(stub_b),
                source_dir: Some(src_bg2),
                timeout: Duration::from_secs(15),
                ..SourceRebuildConfig::default()
            },
        )
    });

    let wait_start2 = Instant::now();
    while !started_b.exists() {
        assert!(wait_start2.elapsed() < Duration::from_secs(5), "stub B did not start");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Publish and sync 1.2 while 1.1 is mid-rebuild, then release stub B.
    publish_with_source(&w, "1.2", &elf(12), sample_provenance("f6"));
    assert!(matches!(sync(&w), Response::Synced { entries: 3, .. }));
    fs::write(&release_b, b"go").unwrap();

    let toctou_err = err(rebuild_thr2.join().unwrap());
    assert!(toctou_err.contains("catalog changed"), "got: {toctou_err}");
    // Installed app must remain 1.0 (stale 1.1 never committed).
    assert_eq!(w.daemon.store().get(ID).unwrap().unwrap().version, "1.0");
    assert_eq!(fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(), elf(10));
    assert_eq!(fs::read_dir(w.daemon.state.join("rebuild")).unwrap().count(), 0);
}

#[path = "renderer/cases.rs"]
mod renderer_cases;

#[path = "runtimes/cases.rs"]
mod runtime_cases;
