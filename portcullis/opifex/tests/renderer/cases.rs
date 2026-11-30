use super::*;
use base64::Engine;
use opifex::renderer::{self, Use};
use portcullis_toml::schema::{RendererDependency as Dep, RendererMode as Mode};
use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
};

const NS: &str = "org.fixture.vendor.colour";
const PUBLIC: &str = "org.atrium.fresco.colour";
const A: &str = "org.fixture.game.a";
const B: &str = "org.fixture.game.b";
const VENDOR: &str = "Fixture Studio";
const EXPIRY: u64 = 4000000000;

fn signature(k: &K, bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(portcullis_sig::sign(bytes, &k.sk).unwrap())
}
fn publisher(k: &K) -> String {
    oc::hex(&portcullis_sig::publisher_id(&k.pk).unwrap())
}
fn setup(tag: &str) -> W {
    let w = world(tag);
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();
    fs::create_dir_all(w.daemon.state.join("renderer-authorities")).unwrap();
    w
}
fn snapshot(w: &W, ns: &str, grant_key: &K, withdrawn: &[String], expiry: u64) {
    let policy = serde_json::json!({"vendor": VENDOR, "expires": expiry,
        "package_keys": [key(6).pk], "grant_keys": [&grant_key.pk], "withdrawn": withdrawn});
    fs::write(
        w.daemon
            .state
            .join("renderer-authorities")
            .join(format!("{ns}.toml")),
        toml::to_string(&policy).unwrap(),
    )
    .unwrap();
}
fn dep(mode: Mode, ns: &str, body: &[u8]) -> Dep {
    let mut d = Dep {
        namespace: ns.into(),
        digest: format!("sha256:{}", oc::hex(&Sha256::digest(body))),
        mode,
        project: None,
        purpose: None,
        package_signature: None,
        grant_signature: None,
        expires: None,
    };
    if mode != Mode::TitlePrivate {
        d.package_signature = Some(signature(
            &key(6),
            &renderer::package_statement(VENDOR, &d).unwrap(),
        ));
    }
    d
}
fn grant(
    mut d: Dep,
    k: &K,
    publisher: &str,
    id: &str,
    source: &str,
    purpose: Use,
) -> (Dep, String) {
    d.expires = Some(EXPIRY);
    if let Some(token) = source.strip_prefix("project:") {
        d.project = Some(token.into());
        d.purpose = Some(
            match purpose {
                Use::Preview => "preview",
                Use::Development => "development",
                Use::Release => panic!("invalid test purpose"),
            }
            .into(),
        );
    }
    let bytes = renderer::grant_statement(VENDOR, &d, source, publisher, id, purpose).unwrap();
    d.grant_signature = Some(signature(k, &bytes));
    (d, oc::hex(&Sha256::digest(bytes)))
}
fn manifest(id: &str, v: &str, d: Option<&Dep>) -> String {
    let mut text = format!("[app]\nid = {id:?}\nname = \"Fixture\"\nversion = {v:?}\nentry = \"bin/game\"\n[capabilities]\ngraphics = \"fresco-socket\"\n[bundle]\n");
    if let Some(d) = d {
        text += "[bundle.renderer]\n";
        text += &toml::to_string(d).unwrap();
    }
    text
}
fn sign_project_manifest(tree: &Path, id: &str, decl: &Dep, machine: &K) {
    let text = manifest(id, "1", Some(decl));
    fs::write(
        tree.join("atrium.toml.sig"),
        signature(machine, text.as_bytes()),
    )
    .unwrap();
    fs::write(tree.join("atrium.toml"), text).unwrap();
}

fn packed(
    w: &W,
    id: &str,
    v: &str,
    d: Option<&Dep>,
    artifact: Option<&[u8]>,
    signer: &K,
) -> PathBuf {
    let tree = w.d.join("input").join(format!("{id}-{v}"));
    if tree.exists() {
        fs::remove_dir_all(&tree).unwrap();
    }
    fs::create_dir_all(tree.join("bin")).unwrap();
    fs::write(tree.join("bin/game"), elf(7)).unwrap();
    fs::write(tree.join("atrium.toml"), manifest(id, v, d)).unwrap();
    if let Some(bytes) = artifact {
        fs::write(tree.join("renderer.f3x"), bytes).unwrap();
    }
    opifex::app::pack(&tree, Some(&signer.sk)).unwrap();
    tree
}
fn install(
    w: &W,
    id: &str,
    v: &str,
    d: Option<&Dep>,
    artifact: Option<&[u8]>,
    signer: &K,
) -> Response {
    let tree = packed(w, id, v, d, artifact, signer);
    ask(
        w,
        0,
        Request::InstallLocal {
            path: tree.display().to_string(),
        },
    )
}
fn done(r: Response) {
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
}
fn revision(w: &W, id: &str) -> String {
    opifex::revision::key(&w.daemon.store().get(id).unwrap().unwrap()).unwrap()
}
fn open(w: &W, id: &str, rev: &str) -> Result<(File, [u8; 32]), String> {
    renderer::open_release(&w.daemon.root, &w.daemon.state, id, rev, &w.daemon.trust)
        .map(|p| (p.file, p.digest))
}
fn bytes(f: &File) -> Vec<u8> {
    let mut bytes = vec![0; f.metadata().unwrap().len().try_into().unwrap()];
    f.read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

#[test]
fn private_revision_switch_rollback_and_last_reader() {
    let w = setup("renderer-retain");
    for id in [A, B] {
        done(install(
            &w,
            id,
            "1",
            Some(&dep(Mode::TitlePrivate, NS, b"one")),
            Some(b"one"),
            &w.plat,
        ));
    }
    let rev1 = revision(&w, A);
    let held = open(&w, A, &rev1).unwrap().0;
    for (v, body) in [("2", &b"two"[..]), ("3", &b"three"[..])] {
        let d = dep(Mode::TitlePrivate, NS, body);
        assert!(err(install(&w, A, v, Some(&d), Some(b"bad"), &w.plat)).contains("release pin"));
        done(install(&w, A, v, Some(&d), Some(body), &w.plat));
        assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), body);
    }
    assert!(open(&w, A, &rev1).is_err());
    assert_eq!(bytes(&open(&w, B, &revision(&w, B)).unwrap().0), b"one");
    done(ask(&w, 0, Request::Rollback { id: A.into() }));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), b"two");
    let d = dep(Mode::TitlePrivate, NS, b"one");
    assert!(matches!(
        install(&w, A, "4", Some(&d), None, &w.plat),
        Response::Error { .. }
    ));
    done(ask(&w, 0, Request::Uninstall { id: B.into() }));
    opifex::revision::collect_unused(&w.daemon.root, &w.daemon.state).unwrap();
    assert_eq!(held.metadata().unwrap().nlink(), 0);
    assert_eq!(bytes(&held), b"one");
}

#[test]
fn interrupted_renderer_switch_recovers_exact_pair() {
    let w = setup("renderer-switch");
    for (version, body) in [("1", b"one"), ("2", b"two")] {
        done(install(
            &w,
            A,
            version,
            Some(&dep(Mode::TitlePrivate, NS, body)),
            Some(body),
            &w.plat,
        ));
    }
    let state = &w.daemon.state;
    let root = &w.daemon.root;
    let active = root.join("apps").join(A);
    let package = opifex::app::state(root);
    let previous = package.join("prev").join(A);
    let staged = package.join("staging/resume-renderer");
    let target = revision(&w, A);
    let prior = opifex::revision::at(&previous, state).unwrap().unwrap();
    fs::rename(&active, &staged).unwrap();
    w.daemon.store().put(prior).unwrap();
    let intent = serde_json::json!({"id":A,"staged":"resume-renderer","revision":target,"keep_previous":true});
    opifex::revision::write(
        &state.join(opifex::revision::JOURNAL),
        &serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    assert!(open(&w, A, &target).unwrap_err().contains("in progress"));
    opifex::revision::recover(root, state).unwrap();
    assert_eq!(bytes(&open(&w, A, &target).unwrap().0), b"two");
    done(ask(&w, 0, Request::Rollback { id: A.into() }));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), b"one");
}

#[test]
fn equal_catalog_names_and_versions_do_not_replace_a_digest() {
    let catalog_ns = "org.atrium.fixture.renderer";
    let title = "org.atrium.fixture.title";
    let d = dep(Mode::Shared, catalog_ns, b"authorized bytes");
    for (tag, body, denial) in [
        ("renderer-catalog-a", &b"authorized bytes"[..], None),
        (
            "renderer-catalog-b",
            &b"other bytes"[..],
            Some("release pin"),
        ),
        (
            "renderer-other-anchor",
            &b"authorized bytes"[..],
            Some("signature"),
        ),
    ] {
        let mut w = setup(tag);
        let initial = fs::read(w.d.join("root.toml")).unwrap();
        let scope = format!("catalog:sha256:{}", oc::hex(&Sha256::digest(&initial)));
        if denial == Some("signature") {
            let second = key(23);
            for path in [w.d.join("root.toml"), w.d.join("cat/root.toml")] {
                let root = fs::read_to_string(&path)
                    .unwrap()
                    .replace(&w.cat.pk, &second.pk)
                    .replace(&key(1).pk, &key(24).pk)
                    .replace(&key(2).pk, &key(25).pk);
                fs::write(path, root).unwrap();
            }
            w.cat = second;
        }
        let k = key(7);
        snapshot(&w, catalog_ns, &k, &[], EXPIRY);
        let pkg = packed(&w, catalog_ns, "1", None, Some(body), &w.plat);
        publish_dir(&w, &pkg, opifex_arch(), "1");
        let (dep, _) = grant(
            d.clone(),
            &k,
            &oc::key_id(&w.plat.pk).unwrap(),
            title,
            &scope,
            Use::Release,
        );
        let game = packed(&w, title, "1", Some(&dep), None, &w.plat);
        publish_dir(&w, &game, opifex_arch(), "1");
        assert!(matches!(sync(&w), Response::Synced { .. }));
        done(ask(
            &w,
            0,
            Request::Install {
                id: catalog_ns.into(),
            },
        ));
        let result = ask(&w, 0, Request::Install { id: title.into() });
        if let Some(reason) = denial {
            assert!(err(result).contains(reason));
        } else {
            done(result);
            assert_eq!(
                bytes(&open(&w, title, &revision(&w, title)).unwrap().0),
                body
            );
            assert!(err(install(&w, title, "1", Some(&dep), None, &w.plat)).contains("signature"));
            let root = key(1);
            let successor = key(27);
            let text = String::from_utf8(initial)
                .unwrap()
                .replace("version = 1\n", "version = 2\n")
                .replace(&root.pk, &successor.pk)
                .replace(&key(2).pk, &key(28).pk);
            fs::write(w.d.join("cat/root.toml"), &text).unwrap();
            fs::write(
                w.d.join("cat/root.toml.sig"),
                oc::sign_root(&text, &root.sk, &root.pk).unwrap()
                    + &oc::sign_root(&text, &successor.sk, &successor.pk).unwrap(),
            )
            .unwrap();
            assert!(matches!(sync(&w), Response::Synced { .. }));
            assert_eq!(
                bytes(&open(&w, title, &revision(&w, title)).unwrap().0),
                body
            );
        }
    }
}

#[test]
fn legacy_catalog_without_original_config_keeps_syncing() {
    let w = setup("renderer-legacy-catalog");
    publish(&w, "1", &elf(1));
    assert!(matches!(sync(&w), Response::Synced { .. }));
    let origin = w.daemon.catalog().dir.join("origin.sha256");
    fs::remove_file(&origin).unwrap();
    fs::remove_file(&w.daemon.root_toml).unwrap();
    publish(&w, "2", &elf(2));
    assert!(matches!(sync(&w), Response::Synced { entries: 2, .. }));
    done(ask(&w, 0, Request::Install { id: ID.into() }));
    assert!(!origin.exists());
}

#[test]
fn rollback_refuses_retired_title_publisher_before_switch() {
    let w = setup("renderer-retired-publisher");
    let second = key(10);
    fs::write(w.d.join("pubs/second.pem"), &second.pk).unwrap();
    for (v, body, k) in [("1", b"old", &w.plat), ("2", b"new", &second)] {
        done(install(
            &w,
            A,
            v,
            Some(&dep(Mode::TitlePrivate, NS, body)),
            Some(body),
            k,
        ));
    }
    let current = revision(&w, A);
    let target = opifex::revision::at(
        &opifex::app::state(&w.daemon.root).join("prev").join(A),
        &w.daemon.state,
    )
    .unwrap()
    .unwrap();
    fs::remove_file(w.d.join("pubs/game.pem")).unwrap();
    let denied = ask(
        &w,
        0,
        Request::ConfirmRollback {
            id: A.into(),
            current: current.clone(),
            target: opifex::revision::key(&target).unwrap(),
        },
    );
    assert!(err(denied).contains("untrusted local publisher"));
    assert_eq!(revision(&w, A), current);
    assert_eq!(bytes(&open(&w, A, &current).unwrap().0), b"new");
    assert_eq!(
        fs::read_dir(opifex::app::state(&w.daemon.root).join("staging"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn vendor_withdrawal_rotation_rollback_and_project_use() {
    let w = setup("renderer-grants");
    let k = key(7);
    snapshot(&w, NS, &k, &[], EXPIRY);
    done(install(&w, NS, "1", None, Some(b"vendor package"), &w.plat));
    let d = dep(Mode::Shared, NS, b"vendor package");
    let p = publisher(&w.plat);
    let (a, aid) = grant(d.clone(), &k, &p, A, "side-load", Use::Release);
    let (b, _) = grant(d.clone(), &k, &p, B, "side-load", Use::Release);
    assert!(err(install(&w, B, "1", Some(&a), None, &w.plat)).contains("signature"));
    let other = key(8);
    fs::write(w.d.join("pubs/other.pem"), &other.pk).unwrap();
    assert!(err(install(&w, A, "1", Some(&a), None, &other)).contains("signature"));
    let mut disguised = d.clone();
    disguised.mode = Mode::Public;
    assert!(err(install(&w, A, "1", Some(&disguised), None, &w.plat)).contains("signature"));
    done(install(&w, A, "1", Some(&a), None, &w.plat));
    done(install(&w, B, "1", Some(&b), None, &w.plat));
    let held = open(&w, A, &revision(&w, A)).unwrap().0;
    snapshot(&w, NS, &k, &["malformed".into()], EXPIRY);
    assert!(open(&w, A, &revision(&w, A))
        .unwrap_err()
        .contains("invalid renderer withdrawal digest"));
    snapshot(&w, NS, &k, &[aid.to_ascii_uppercase()], EXPIRY);
    assert!(open(&w, A, &revision(&w, A))
        .unwrap_err()
        .contains("withdrawn"));
    assert_eq!(bytes(&held), b"vendor package");
    assert_eq!(
        bytes(&open(&w, B, &revision(&w, B)).unwrap().0),
        b"vendor package"
    );
    done(install(
        &w,
        A,
        "2",
        Some(&dep(Mode::TitlePrivate, NS, b"private")),
        Some(b"private"),
        &w.plat,
    ));
    assert!(err(ask(&w, 0, Request::Rollback { id: A.into() })).contains("withdrawn"));
    snapshot(&w, NS, &k, &[], EXPIRY);
    done(ask(&w, 0, Request::Rollback { id: A.into() }));
    snapshot(&w, NS, &other, &[], EXPIRY);
    assert!(open(&w, A, &revision(&w, A))
        .unwrap_err()
        .contains("signature"));
    let (new, _) = grant(d.clone(), &other, &p, A, "side-load", Use::Release);
    done(install(&w, A, "3", Some(&new), None, &w.plat));
    assert_eq!(
        bytes(&open(&w, A, &revision(&w, A)).unwrap().0),
        b"vendor package"
    );
    snapshot(&w, NS, &other, &[], 1);
    assert!(open(&w, A, &revision(&w, A))
        .unwrap_err()
        .contains("expired"));
    snapshot(&w, NS, &other, &[], EXPIRY);

    let dev = key(9);
    let devdir = w.d.join("devkey");
    fs::create_dir_all(&devdir).unwrap();
    fs::write(devdir.join("public.pem"), &dev.pk).unwrap();
    let trust = portcullis_trust::Trust::new(w.d.join("pubs"), true).with_dev_dir(devdir);
    let project = [1; 32];
    let source = format!("project:{}", oc::hex(&project));
    let dev_id = "dev.fixture.a";
    let (preview, _) = grant(
        d.clone(),
        &other,
        &publisher(&dev),
        dev_id,
        &source,
        Use::Preview,
    );
    let (development, _) = grant(
        d,
        &other,
        &publisher(&dev),
        dev_id,
        &source,
        Use::Development,
    );
    let tree = w.daemon.root.join("apps").join(dev_id);
    fs::create_dir(&tree).unwrap();
    let sign_dev = |d: &Dep| sign_project_manifest(&tree, dev_id, d, &dev);
    let project_open = |project, purpose| {
        renderer::open_project(
            &w.daemon.root,
            &w.daemon.state,
            dev_id,
            project,
            purpose,
            &trust,
        )
    };
    sign_dev(&new);
    assert!(project_open(project, Use::Preview).is_err());
    sign_dev(&preview);
    assert_eq!(
        bytes(&project_open(project, Use::Preview).unwrap().0),
        b"vendor package"
    );
    assert!(project_open([2; 32], Use::Preview).is_err());
    assert!(project_open(project, Use::Development).is_err());
    assert!(project_open(project, Use::Release).is_err());
    sign_dev(&development);
    assert_eq!(
        bytes(&project_open(project, Use::Development).unwrap().0),
        b"vendor package"
    );
    assert!(project_open(project, Use::Preview).is_err());
}

fn start_worker(
    out: &Path,
    name: &str,
    variant: &str,
    generation: usize,
    pin: renderer::Pinned,
    foreign: &[u8],
) -> (std::process::Child, std::os::unix::net::UnixStream) {
    use std::io::Read;
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use std::time::Duration;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (mut control, child_control) = UnixStream::pair().unwrap();
    control
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    control
        .set_write_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let child = std::process::Command::new("python3")
        .arg(root.join("fresco-3d/fixtures/extension/signed.py"))
        .args([
            std::env::var("FRESCO_RENDERER_WORKER").unwrap(),
            out.join(name).display().to_string(),
            oc::hex(&pin.digest),
            oc::hex(&Sha256::digest(foreign)),
            variant.into(),
            generation.to_string(),
            pin.namespace,
        ])
        .stdin(pin.file)
        .stdout(OwnedFd::from(child_control))
        .spawn()
        .unwrap();
    let mut ready = [0; 1];
    control.read_exact(&mut ready).unwrap();
    assert_eq!(ready, *b"R");
    (child, control)
}

#[test]
#[ignore = "requires the supported-host Vulkan fixture and compiled shaders"]
fn signed_titles_render_their_pinned_implementation() {
    let out = PathBuf::from(std::env::var_os("FRESCO_RENDERER_RECEIPTS").unwrap());
    use std::io::Write;
    let w = setup("renderer-gpu");
    let mut workers = Vec::new();
    let mut withdrawn = Vec::new();
    let k = key(7);
    for (index, (ns, mode, name, variant)) in [
        (PUBLIC, Mode::Public, "public", "swizzle"),
        (NS, Mode::Shared, "shared", "preserve"),
        (NS, Mode::Shared, "sibling", "preserve"),
        (NS, Mode::TitlePrivate, "private", "preserve"),
    ]
    .into_iter()
    .enumerate()
    {
        let body = fs::read(out.join(format!("{variant}.f3x"))).unwrap();
        let foreign = fs::read(out.join(if variant == "preserve" {
            "swizzle.f3x"
        } else {
            "preserve.f3x"
        }))
        .unwrap();
        let id = format!("org.fixture.game.{name}");
        let mut d = dep(mode, ns, &body);
        if mode != Mode::TitlePrivate {
            snapshot(&w, ns, &k, &[], EXPIRY);
            if w.daemon.store().get(ns).unwrap().is_none() {
                done(install(&w, ns, "1", None, Some(&body), &w.plat));
            }
        }
        if mode == Mode::Shared {
            let (signed, grant_id) =
                grant(d, &k, &publisher(&w.plat), &id, "side-load", Use::Release);
            d = signed;
            if name == "shared" {
                withdrawn.push(grant_id);
            }
        }
        done(install(
            &w,
            &id,
            "1",
            Some(&d),
            (mode == Mode::TitlePrivate).then_some(body.as_slice()),
            &w.plat,
        ));
        let pin = renderer::open_release(
            &w.daemon.root,
            &w.daemon.state,
            &id,
            &revision(&w, &id),
            &w.daemon.trust,
        )
        .unwrap();
        let (child, control) = start_worker(&out, name, variant, index + 1, pin, &foreign);
        workers.push((id, child, control));
    }
    snapshot(&w, NS, &k, &withdrawn, EXPIRY);
    let shared = "org.fixture.game.shared";
    assert!(open(&w, shared, &revision(&w, shared))
        .unwrap_err()
        .contains("withdrawn"));
    let sibling = "org.fixture.game.sibling";
    assert!(open(&w, sibling, &revision(&w, sibling)).is_ok());
    for (id, _, _) in &workers {
        done(ask(&w, 0, Request::Uninstall { id: id.clone() }));
    }
    opifex::revision::collect_unused(&w.daemon.root, &w.daemon.state).unwrap();
    assert_eq!(
        fs::read_dir(w.daemon.state.join("renderer-store/objects"))
            .unwrap()
            .count(),
        0
    );
    for (id, mut child, mut control) in workers {
        control.write_all(b"C").unwrap();
        assert!(child.wait().unwrap().success(), "failed {id}");
    }
}

#[test]
#[ignore = "requires the supported-host Vulkan fixture and compiled shaders"]
fn signed_project_purpose_reaches_only_its_render_worker() {
    use std::io::Write;
    let out = PathBuf::from(std::env::var_os("FRESCO_RENDERER_RECEIPTS").unwrap());
    let body = fs::read(out.join("preserve.f3x")).unwrap();
    let foreign = fs::read(out.join("swizzle.f3x")).unwrap();
    let w = setup("renderer-project-gpu");
    let vendor = key(7);
    let machine = key(9);
    let devdir = w.d.join("devkey");
    fs::create_dir(&devdir).unwrap();
    fs::write(devdir.join("public.pem"), &machine.pk).unwrap();
    let trust = portcullis_trust::Trust::new(w.d.join("pubs"), true).with_dev_dir(devdir);
    snapshot(&w, NS, &vendor, &[], EXPIRY);
    done(install(&w, NS, "1", None, Some(&body), &w.plat));

    // The same machine publisher and dev id run two different project builds.
    // Only the trusted launch fixture supplies each project token and purpose.
    let id = "dev.fixture.workspace";
    let tree = w.daemon.root.join("apps").join(id);
    fs::create_dir(&tree).unwrap();
    let pin = |token, purpose| {
        renderer::pin_project(&w.daemon.root, &w.daemon.state, id, token, purpose, &trust)
    };
    let mut workers = Vec::new();
    for (project, other, purpose, other_use, role, generation) in [
        (
            [1; 32],
            [2; 32],
            Use::Preview,
            Use::Development,
            "preview",
            1,
        ),
        (
            [2; 32],
            [1; 32],
            Use::Development,
            Use::Preview,
            "development",
            2,
        ),
    ] {
        let source = format!("project:{}", oc::hex(&project));
        let (decl, _) = grant(
            dep(Mode::Shared, NS, &body),
            &vendor,
            &publisher(&machine),
            id,
            &source,
            purpose,
        );
        // A trusted machine signature cannot retarget an existing vendor grant.
        let mut wrong_project = decl.clone();
        wrong_project.project = Some(oc::hex(&other));
        sign_project_manifest(&tree, id, &wrong_project, &machine);
        assert_eq!(
            pin(other, purpose).err().as_deref(),
            Some("untrusted renderer signature")
        );
        let mut wrong_purpose = decl.clone();
        wrong_purpose.purpose = Some(
            if other_use == Use::Preview {
                "preview"
            } else {
                "development"
            }
            .into(),
        );
        sign_project_manifest(&tree, id, &wrong_purpose, &machine);
        assert_eq!(
            pin(project, other_use).err().as_deref(),
            Some("untrusted renderer signature")
        );

        sign_project_manifest(&tree, id, &decl, &machine);
        assert!(pin(other, purpose).is_err());
        assert!(pin(project, other_use).is_err());
        assert!(pin(project, Use::Release).is_err());
        let pinned = pin(project, purpose).unwrap();
        assert_eq!(pinned.namespace, NS);
        workers.push(start_worker(
            &out, role, "preserve", generation, pinned, &foreign,
        ));
    }
    // The first project's worker keeps its authenticated bytes when the dev id
    // is rebuilt for Play. A fresh preview launch no longer has a matching manifest.
    assert!(pin([1; 32], Use::Preview).is_err());
    for (mut child, mut control) in workers {
        control.write_all(b"C").unwrap();
        assert!(child.wait().unwrap().success());
    }
}

fn publish_third_dir(w: &W, t: &Third, dir: &Path, k: &K, publisher_id: &str) {
    let archive = opifex::archive::pack(dir).unwrap();
    let sha = oc::hex(&Sha256::digest(&archive));
    let url = format!("https://dl.example.com/{sha}.insula");
    fs::create_dir_all(w.d.join("web/dl.example.com")).unwrap();
    fs::write(w.d.join(format!("web/dl.example.com/{sha}.insula")), &archive).unwrap();
    let mut e = oc::release_entry(
        dir,
        opifex_arch(),
        &sha,
        archive.len() as u64,
        vec![url],
        &k.pk,
        now(),
    )
    .unwrap();
    e.release.as_mut().unwrap().publisher = publisher_id.into();
    let log = oc::Log::third_party(&t.base);
    log.append(&[e]).unwrap();
    log.sign_head(&t.cat.sk, now(), 14).unwrap();
}

fn dep_signed_by(mode: Mode, ns: &str, body: &[u8], pkg_key: &K) -> Dep {
    let mut d = Dep {
        namespace: ns.into(),
        digest: format!("sha256:{}", oc::hex(&Sha256::digest(body))),
        mode,
        project: None,
        purpose: None,
        package_signature: None,
        grant_signature: None,
        expires: None,
    };
    if mode != Mode::TitlePrivate {
        d.package_signature = Some(signature(
            pkg_key,
            &renderer::package_statement(VENDOR, &d).unwrap(),
        ));
    }
    d
}

fn authority_toml(
    ns: &str,
    vendor: &str,
    pkg_keys: &[&K],
    grant_keys: &[&K],
    key_epoch: u64,
    active_workers: &str,
    withdrawn: &[String],
    withdrawn_packages: &[String],
    expires: u64,
) -> Vec<u8> {
    let policy = serde_json::json!({
        "namespace": ns,
        "vendor": vendor,
        "package_keys": pkg_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
        "grant_keys": grant_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
        "expires": expires,
        "key_epoch": key_epoch,
        "active_workers": active_workers,
        "withdrawn": withdrawn,
        "withdrawn_packages": withdrawn_packages,
    });
    toml::to_string(&policy).unwrap().into_bytes()
}

fn third_at(w: &W, host: &str, name: &str, seed: u8) -> Third {
    let base = w.d.join("web").join(host).join("cat");
    fs::create_dir_all(&base).unwrap();
    let (r1, r2, cat) = (key(seed), key(seed + 1), key(seed + 2));
    let text = format!(
        "schema = \"{}\"\nname = {name:?}\nversion = 1\nexpires = 4000000000\nthreshold = 2\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n[[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n",
        oc::ROOT_SCHEMA, r1.pk, r2.pk, cat.pk
    );
    fs::write(base.join("root.toml"), text).unwrap();
    Third {
        base,
        cat,
        roots: vec![r1, r2],
    }
}

#[test]
fn two_live_catalogs_same_name_and_version_different_bytes_and_cross_catalog_grant_rejection() {
    let w = world("renderer-two-catalogs");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();
    // Initialize system catalog first so catalogs::all() works cleanly.
    publish(&w, "1", &elf(1));
    assert!(matches!(sync(&w), Response::Synced { .. }));

    let ext_ns = "com.example.fixture.ext";
    let title_a = "com.example.fixture.game.a";
    let title_b = "com.example.fixture.game.b";
    let title_replay = "com.example.fixture.game.replay";
    let bytes_a = b"catalog-one-extension-v1";
    let bytes_b = b"catalog-two-extension-v1";

    let pkg_k = key(6);
    let grant_k = key(7);
    let auth_bytes = authority_toml(
        ext_ns,
        VENDOR,
        &[&pkg_k],
        &[&grant_k],
        1,
        "finish-current",
        &[],
        &[],
        EXPIRY,
    );
    renderer::install_authority(&w.daemon.state, ext_ns, &auth_bytes).unwrap();

    // Wrong-namespace snapshot cannot be installed for ext_ns.
    let bad_ns_auth = authority_toml(
        "org.other.namespace",
        VENDOR,
        &[&pkg_k],
        &[&grant_k],
        2,
        "finish-current",
        &[],
        &[],
        EXPIRY,
    );
    assert!(renderer::install_authority(&w.daemon.state, ext_ns, &bad_ns_auth)
        .unwrap_err()
        .contains("namespace mismatch"));

    // Two live third-party catalogs on the SAME machine, BOTH publishing
    // `com.example.fixture.ext` version `1.0` with DIFFERENT bytes.
    let cat1 = third_at(&w, "cat1.example.com", "Catalog One", 40);
    let cat2 = third_at(&w, "cat2.example.com", "Catalog Two", 50);
    let pub1 = key(60);
    let pub2 = key(61);
    let pid1 = oc::publisher::publisher_id(&pub1.pk).unwrap();
    let pid2 = oc::publisher::publisher_id(&pub2.pk).unwrap();
    pub_entry(&cat1, "register", &pid1, &["example.com"], &pub1, &[&pub1]);
    pub_entry(&cat2, "register", &pid2, &["example.com"], &pub2, &[&pub2]);
    fs::create_dir_all(w.d.join("web/example.com/.well-known")).unwrap();
    fs::write(
        w.d.join("web/example.com/.well-known/atrium-publisher"),
        format!(
            "{}\n{}\n",
            oc::publisher::proof_text(&pid1),
            oc::publisher::proof_text(&pid2),
        ),
    )
    .unwrap();

    let url1 = "https://cat1.example.com/cat/";
    let url2 = "https://cat2.example.com/cat/";
    let root1 = match ask(&w, 0, Request::PreviewCatalog { url: url1.into() }) {
        Response::CatalogPreview { root_sha256, .. } => root_sha256,
        other => panic!("{other:?}"),
    };
    let root2 = match ask(&w, 0, Request::PreviewCatalog { url: url2.into() }) {
        Response::CatalogPreview { root_sha256, .. } => root_sha256,
        other => panic!("{other:?}"),
    };
    assert_ne!(root1, root2);
    let scope1 = format!("catalog:sha256:{root1}");
    let scope2 = format!("catalog:sha256:{root2}");

    // Catalog 1 publishes ext_ns v1.0 (bytes_a) + title_a pinning bytes_a with scope1 grant.
    let pkg1 = packed(&w, ext_ns, "1.0", None, Some(bytes_a), &pub1);
    publish_third_dir(&w, &cat1, &pkg1, &pub1, &pid1);
    let (dep_a, _) = grant(
        dep_signed_by(Mode::Shared, ext_ns, bytes_a, &pkg_k),
        &grant_k,
        &pid1,
        title_a,
        &scope1,
        Use::Release,
    );
    let game_a = packed(&w, title_a, "1.0", Some(&dep_a), None, &pub1);
    publish_third_dir(&w, &cat1, &game_a, &pub1, &pid1);

    // Catalog 2 publishes the SAME name & version (ext_ns v1.0) with DIFFERENT bytes_b,
    // plus title_b pinning bytes_b (scope2) and title_replay replaying scope1's grant.
    let pkg2 = packed(&w, ext_ns, "1.0", None, Some(bytes_b), &pub2);
    publish_third_dir(&w, &cat2, &pkg2, &pub2, &pid2);
    let (dep_b, _) = grant(
        dep_signed_by(Mode::Shared, ext_ns, bytes_b, &pkg_k),
        &grant_k,
        &pid2,
        title_b,
        &scope2,
        Use::Release,
    );
    let game_b = packed(&w, title_b, "1.0", Some(&dep_b), None, &pub2);
    publish_third_dir(&w, &cat2, &game_b, &pub2, &pid2);

    let (dep_replay, _) = grant(
        dep_signed_by(Mode::Shared, ext_ns, bytes_a, &pkg_k),
        &grant_k,
        &pid2,
        title_replay,
        &scope1, // wrong catalog root anchor!
        Use::Release,
    );
    let game_replay = packed(&w, title_replay, "1.0", Some(&dep_replay), None, &pub2);
    publish_third_dir(&w, &cat2, &game_replay, &pub2, &pid2);

    for (url, root_sha256) in [(url1, root1), (url2, root2)] {
        assert!(matches!(
            ask(
                &w,
                0,
                Request::AddCatalog {
                    url: url.into(),
                    root_sha256,
                    machine: true,
                    for_uid: 0,
                }
            ),
            Response::CatalogAdded { .. }
        ));
    }

    // Install ext_ns v1.0 from Catalog 1 (bytes_a) and title_a: succeeds with exact bytes_a.
    done(ask(&w, 0, Request::Install { id: ext_ns.into() }));
    done(ask(&w, 0, Request::Install { id: title_a.into() }));
    assert_eq!(
        bytes(&open(&w, title_a, &revision(&w, title_a)).unwrap().0),
        bytes_a
    );

    // Title B from Catalog 2 pins bytes_b; even though ext_ns v1.0 is installed,
    // its bytes differ from bytes_b, so install is refused (`release pin`).
    assert!(err(ask(&w, 0, Request::Install { id: title_b.into() })).contains("release pin"));

    // Title Replay from Catalog 2 carries a Catalog 1 grant for bytes_a;
    // even though bytes_a are already interned, the catalog anchor differs (`signature`).
    assert!(err(ask(&w, 0, Request::Install { id: title_replay.into() })).contains("signature"));
}

#[test]
fn vendor_package_and_grant_key_rotation_recovery_and_epoch_monotonicity() {
    let w = world("renderer-key-rotation");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k1 = key(6);
    let pkg_k2 = key(16);
    let grant_k1 = key(7);
    let grant_k2 = key(17);
    let pkg_bytes = b"vendor-shared-shader-v1";
    done(install(&w, NS, "1", None, Some(pkg_bytes), &w.plat));

    // Epoch 1: original package and grant keys.
    assert_eq!(
        renderer::install_authority(
            &w.daemon.state,
            NS,
            &authority_toml(NS, VENDOR, &[&pkg_k1], &[&grant_k1], 1, "finish-current", &[], &[], EXPIRY),
        )
        .unwrap(),
        1
    );
    let p = publisher(&w.plat);
    let (dep_a, _) = grant(
        dep_signed_by(Mode::Shared, NS, pkg_bytes, &pkg_k1),
        &grant_k1,
        &p,
        A,
        "side-load",
        Use::Release,
    );
    done(install(&w, A, "1", Some(&dep_a), None, &w.plat));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), pkg_bytes);

    // Epoch 2: dual-key rotation overlap for BOTH package_keys and grant_keys.
    assert_eq!(
        renderer::install_authority(
            &w.daemon.state,
            NS,
            &authority_toml(
                NS,
                VENDOR,
                &[&pkg_k1, &pkg_k2],
                &[&grant_k1, &grant_k2],
                2,
                "finish-current",
                &[],
                &[],
                EXPIRY,
            ),
        )
        .unwrap(),
        2
    );
    let (dep_b, _) = grant(
        dep_signed_by(Mode::Shared, NS, pkg_bytes, &pkg_k2),
        &grant_k2,
        &p,
        B,
        "side-load",
        Use::Release,
    );
    done(install(&w, B, "1", Some(&dep_b), None, &w.plat));
    // Both old-key A and rotated-key B launch offline during overlap.
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), pkg_bytes);
    assert_eq!(bytes(&open(&w, B, &revision(&w, B)).unwrap().0), pkg_bytes);

    // Epoch 3: recovery / retirement removes pkg_k1 and grant_k1.
    assert_eq!(
        renderer::install_authority(
            &w.daemon.state,
            NS,
            &authority_toml(
                NS,
                VENDOR,
                &[&pkg_k2],
                &[&grant_k2],
                3,
                "terminate-running",
                &[],
                &[],
                EXPIRY,
            ),
        )
        .unwrap(),
        3
    );
    // Title A signed by retired/compromised keys is denied on new launch; rotated B still works.
    assert!(open(&w, A, &revision(&w, A))
        .unwrap_err()
        .contains("signature"));
    assert_eq!(bytes(&open(&w, B, &revision(&w, B)).unwrap().0), pkg_bytes);

    // Snapshot rollback to an older key_epoch or vendor rename is refused.
    assert!(renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(NS, VENDOR, &[&pkg_k1], &[&grant_k1], 1, "finish-current", &[], &[], EXPIRY),
    )
    .unwrap_err()
    .contains("key_epoch regressed"));
    assert!(renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(NS, "Other Vendor", &[&pkg_k2], &[&grant_k2], 4, "finish-current", &[], &[], EXPIRY),
    )
    .unwrap_err()
    .contains("vendor identity changed"));
}

#[test]
fn withdrawn_grant_and_package_enforce_active_worker_policy_and_preserve_sibling() {
    let w = world("renderer-active-policy");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k = key(6);
    let grant_k = key(7);
    let pkg_bytes = b"shared-vendor-artifact";
    let pkg_digest = format!("sha256:{}", oc::hex(&Sha256::digest(pkg_bytes)));
    done(install(&w, NS, "1", None, Some(pkg_bytes), &w.plat));

    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
    )
    .unwrap();

    let p = publisher(&w.plat);
    let base_dep = dep_signed_by(Mode::Shared, NS, pkg_bytes, &pkg_k);
    let (dep_a, grant_a_id) = grant(base_dep.clone(), &grant_k, &p, A, "side-load", Use::Release);
    let (dep_b, _) = grant(base_dep, &grant_k, &p, B, "side-load", Use::Release);
    done(install(&w, A, "1", Some(&dep_a), None, &w.plat));
    done(install(&w, B, "1", Some(&dep_b), None, &w.plat));

    // Launch both titles while authorized (old games & extension package remain installed).
    let pin_a = renderer::open_release(&w.daemon.root, &w.daemon.state, A, &revision(&w, A), &w.daemon.trust).unwrap();
    let pin_b = renderer::open_release(&w.daemon.root, &w.daemon.state, B, &revision(&w, B), &w.daemon.trust).unwrap();
    assert_eq!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_a.receipt),
        renderer::ActiveWorkerDecision::Continue
    );

    // Withdraw A's grant with declared `finish-current` active-worker policy.
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(
            NS,
            VENDOR,
            &[&pkg_k],
            &[&grant_k],
            2,
            "finish-current",
            &[grant_a_id.clone()],
            &[],
            EXPIRY,
        ),
    )
    .unwrap();
    // New launch of A is refused; already-running A gets FinishCurrent; sibling B stays authorized.
    assert!(open(&w, A, &revision(&w, A)).unwrap_err().contains("withdrawn"));
    assert!(matches!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_a.receipt),
        renderer::ActiveWorkerDecision::FinishCurrent { ref reason } if reason.contains("withdrawn")
    ));
    assert_eq!(bytes(&pin_a.file), pkg_bytes);
    assert_eq!(bytes(&open(&w, B, &revision(&w, B)).unwrap().0), pkg_bytes);
    assert_eq!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_b.receipt),
        renderer::ActiveWorkerDecision::Continue
    );

    // Escalate snapshot to `terminate-running`: already-running A must terminate; sibling B still continues.
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(
            NS,
            VENDOR,
            &[&pkg_k],
            &[&grant_k],
            3,
            "terminate-running",
            &[grant_a_id],
            &[],
            EXPIRY,
        ),
    )
    .unwrap();
    assert!(matches!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_a.receipt),
        renderer::ActiveWorkerDecision::Terminate { ref reason } if reason.contains("withdrawn")
    ));
    assert_eq!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_b.receipt),
        renderer::ActiveWorkerDecision::Continue
    );

    // Withdraw the entire package digest: sibling B is now blocked on new launch AND terminated if running.
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(
            NS,
            VENDOR,
            &[&pkg_k],
            &[&grant_k],
            4,
            "terminate-running",
            &[],
            &[pkg_digest],
            EXPIRY,
        ),
    )
    .unwrap();
    assert!(open(&w, B, &revision(&w, B))
        .unwrap_err()
        .contains("withdrawn renderer package"));
    assert!(matches!(
        renderer::evaluate_active_worker(&w.daemon.state, &pin_b.receipt),
        renderer::ActiveWorkerDecision::Terminate { ref reason } if reason.contains("withdrawn renderer package")
    ));
}

#[test]
fn running_v1_through_v2_v3_sibling_interrupted_install_rollback_and_output_lease_gc() {
    let w = world("renderer-lifecycle-gc");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k = key(6);
    let grant_k = key(7);
    let p = publisher(&w.plat);
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, "finish-current", &[], &[], EXPIRY),
    )
    .unwrap();

    let b1 = b"ext-bytes-v1";
    let b2 = b"ext-bytes-v2";
    let b3 = b"ext-bytes-v3";
    let h1 = oc::hex(&Sha256::digest(b1));
    let h2 = oc::hex(&Sha256::digest(b2));
    let h3 = oc::hex(&Sha256::digest(b3));
    let obj = |h: &str| w.daemon.state.join("renderer-store/objects").join(h);

    // Install v1 of the extension package and two titles A (v1) and B (v1).
    done(install(&w, NS, "1", None, Some(b1), &w.plat));
    let (dep_a1, _) = grant(dep_signed_by(Mode::Shared, NS, b1, &pkg_k), &grant_k, &p, A, "side-load", Use::Release);
    let (dep_b1, _) = grant(dep_signed_by(Mode::Shared, NS, b1, &pkg_k), &grant_k, &p, B, "side-load", Use::Release);
    done(install(&w, A, "1", Some(&dep_a1), None, &w.plat));
    done(install(&w, B, "1", Some(&dep_b1), None, &w.plat));

    // Launch Title A v1 -> hold a running generation lease AND an independent compositor/GPU output lease.
    let rev_a1 = revision(&w, A);
    let pin_a1 = renderer::open_release(&w.daemon.root, &w.daemon.state, A, &rev_a1, &w.daemon.trust).unwrap();
    assert_eq!(bytes(&pin_a1.file), b1);
    let gen_a1 = pin_a1.acquire_generation_lease(&w.daemon.root, &w.daemon.state).unwrap();
    let out_a1 = gen_a1.derive_output_lease().unwrap();
    assert_eq!(out_a1.kind, renderer::LeaseKind::Output);
    drop(pin_a1);

    // Upgrade extension and Title A through v2 and v3; verify exact bytes & grant on each revision.
    done(install(&w, NS, "2", None, Some(b2), &w.plat));
    let (dep_a2, _) = grant(dep_signed_by(Mode::Shared, NS, b2, &pkg_k), &grant_k, &p, A, "side-load", Use::Release);
    done(install(&w, A, "2", Some(&dep_a2), None, &w.plat));
    let rev_a2 = revision(&w, A);
    assert_eq!(bytes(&open(&w, A, &rev_a2).unwrap().0), b2);

    done(install(&w, NS, "3", None, Some(b3), &w.plat));
    let (dep_a3, _) = grant(dep_signed_by(Mode::Shared, NS, b3, &pkg_k), &grant_k, &p, A, "side-load", Use::Release);
    done(install(&w, A, "3", Some(&dep_a3), None, &w.plat));
    let rev_a3 = revision(&w, A);
    assert_eq!(bytes(&open(&w, A, &rev_a3).unwrap().0), b3);
    assert!(open(&w, A, &rev_a1).is_err(), "superseded v1 revision is no longer active for A");

    // Second title B on v1 still launches with exact v1 bytes even after NS upgraded to v3!
    assert_eq!(bytes(&open(&w, B, &revision(&w, B)).unwrap().0), b1);

    // Interrupted install of A v4: journal written, staged directory lost before replacing apps/A.
    let intent = serde_json::json!({
        "id": A,
        "staged": "interrupted-v4-missing",
        "revision": rev_a2,
        "keep_previous": true
    });
    opifex::revision::write(
        &w.daemon.state.join(opifex::revision::JOURNAL),
        &serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    assert!(open(&w, A, &rev_a3).unwrap_err().contains("in progress"));
    // Recovery discards the unapplied journal and preserves the previous usable v3/v2 pair.
    opifex::revision::recover(&w.daemon.root, &w.daemon.state).unwrap();
    assert_eq!(revision(&w, A), rev_a3);
    assert_eq!(bytes(&open(&w, A, &rev_a3).unwrap().0), b3);

    // Retire A's v1 worker AND uninstall B: now ONLY `out_a1` (v1 output import) holds D1.
    gen_a1.retire().unwrap();
    done(ask(&w, 0, Request::Uninstall { id: B.into() }));
    opifex::revision::collect_unused(&w.daemon.root, &w.daemon.state).unwrap();
    assert!(obj(&h1).exists(), "v1 object must remain retained while v1 output lease is held");
    assert_eq!(bytes(&out_a1.file), b1);

    // Roll back Title A from v3 -> v2 while v1 output lease is still held.
    done(ask(&w, 0, Request::Rollback { id: A.into() }));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), b2);
    assert!(obj(&h1).exists());
    assert_eq!(bytes(&out_a1.file), b1);

    // Retire the last v1 reference (`out_a1`) and collect: D1 is now reclaimed, D2 & D3 stay.
    out_a1.retire().unwrap();
    opifex::revision::collect_unused(&w.daemon.root, &w.daemon.state).unwrap();
    assert!(!obj(&h1).exists(), "v1 object must be collected once last output lease retires");
    assert!(obj(&h2).exists(), "active v2 object must remain");
    assert!(obj(&h3).exists(), "rollback v3 object must remain");
}

fn authority_toml_with_dev_policy(
    ns: &str,
    vendor: &str,
    pkg_keys: &[&K],
    grant_keys: &[&K],
    key_epoch: u64,
    allow_preview: bool,
    allow_development: bool,
    expires: u64,
) -> Vec<u8> {
    let policy = serde_json::json!({
        "namespace": ns,
        "vendor": vendor,
        "package_keys": pkg_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
        "grant_keys": grant_keys.iter().map(|k| &k.pk).collect::<Vec<_>>(),
        "expires": expires,
        "key_epoch": key_epoch,
        "active_workers": "finish-current",
        "allow_preview": allow_preview,
        "allow_development": allow_development,
        "withdrawn": [],
        "withdrawn_packages": [],
    });
    toml::to_string(&policy).unwrap().into_bytes()
}

#[test]
fn clean_install_of_exported_game_without_editor_and_signing_outside_scripts() {
    // Clean target machine: no editor installed and no dev keys configured.
    let w = world("renderer-clean-export");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    let release_signer = key(19);
    fs::write(w.d.join("pubs/release.pem"), &release_signer.pk).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k = key(6);
    let grant_k = key(7);
    let shared_bytes = b"vendor-shared-export-artifact";
    let priv_bytes = b"title-private-export-artifact";

    // Provision vendor authority and extension package on clean target (still no editor).
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml_with_dev_policy(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, false, false, EXPIRY),
    )
    .unwrap();
    done(install(&w, NS, "1", None, Some(shared_bytes), &w.plat));

    let src_dir = w.d.join("export-artifacts");
    fs::create_dir_all(&src_dir).unwrap();
    let priv_src = src_dir.join("private.f3x");
    let shared_src = src_dir.join("shared.f3x");
    let wrong_src = src_dir.join("wrong.f3x");
    fs::write(&priv_src, priv_bytes).unwrap();
    fs::write(&shared_src, shared_bytes).unwrap();
    fs::write(&wrong_src, b"tampered-bytes").unwrap();

    // Helper to create an unsigned export staging tree (as the exporter does before external signing).
    let make_stage = |name: &str, app_id: &str| {
        let dir = w.d.join("export-stage").join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bin/game"), elf(7)).unwrap();
        fs::write(dir.join("atrium.toml"), manifest(app_id, "1.0", None)).unwrap();
        dir
    };

    // 1. Exporter refuses dev.* app IDs, project/preview fields, tampered bytes, and private file in Shared export.
    let dev_stage = make_stage("dev-id", "dev.fixture.exported");
    let priv_dep = dep(Mode::TitlePrivate, NS, priv_bytes);
    assert!(renderer::write_export_declaration(&dev_stage, &priv_dep, Some(&priv_src))
        .unwrap_err()
        .contains("dev.*"));

    let preview_stage = make_stage("preview-leak", A);
    let (leaked_preview, _) = grant(
        dep_signed_by(Mode::Shared, NS, shared_bytes, &pkg_k),
        &grant_k,
        &publisher(&release_signer),
        A,
        &format!("project:{}", oc::hex(&[0xAA; 32])),
        Use::Preview,
    );
    assert!(renderer::write_export_declaration(&preview_stage, &leaked_preview, Some(&shared_src))
        .unwrap_err()
        .contains("project preview or development"));

    let bad_bytes_stage = make_stage("bad-bytes", A);
    assert!(renderer::write_export_declaration(&bad_bytes_stage, &priv_dep, Some(&wrong_src))
        .unwrap_err()
        .contains("differ from declared digest"));

    let (shared_dep, _) = grant(
        dep_signed_by(Mode::Shared, NS, shared_bytes, &pkg_k),
        &grant_k,
        &publisher(&release_signer),
        A,
        "side-load",
        Use::Release,
    );
    let stray_priv_stage = make_stage("stray-private", A);
    fs::write(stray_priv_stage.join("renderer.f3x"), shared_bytes).unwrap();
    assert!(renderer::write_export_declaration(&stray_priv_stage, &shared_dep, Some(&shared_src))
        .unwrap_err()
        .contains("must not bundle a private renderer.f3x"));

    // 2. Clean Shared export: exporter records exact digest & grant WITHOUT any signing key,
    //    then external signer signs & packs into an .insula archive installed on the clean target.
    let shared_stage = make_stage("shared-clean", A);
    let digest = renderer::write_export_declaration(&shared_stage, &shared_dep, Some(&shared_src)).unwrap();
    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(shared_bytes)));
    opifex::app::pack(&shared_stage, Some(&release_signer.sk)).unwrap();
    let archive_bytes = opifex::archive::pack(&shared_stage).unwrap();
    let archive_path = w.d.join("shared-export.insula");
    fs::write(&archive_path, &archive_bytes).unwrap();
    done(ask(
        &w,
        0,
        Request::InstallLocal {
            path: archive_path.display().to_string(),
        },
    ));
    let pin = renderer::open_release(&w.daemon.root, &w.daemon.state, A, &revision(&w, A), &w.daemon.trust).unwrap();
    assert_eq!(bytes(&pin.file), shared_bytes);
    assert_eq!(pin.namespace, NS);
    assert_eq!(pin.receipt.purpose, Use::Release);

    // 3. Clean TitlePrivate export: exporter writes verified renderer.f3x + manifest,
    //    external signer signs & packs, clean target installs & runs with zero editor presence.
    let priv_stage = make_stage("private-clean", B);
    let priv_digest = renderer::write_export_declaration(&priv_stage, &priv_dep, Some(&priv_src)).unwrap();
    assert_eq!(priv_digest, <[u8; 32]>::from(Sha256::digest(priv_bytes)));
    opifex::app::pack(&priv_stage, Some(&release_signer.sk)).unwrap();
    let priv_archive = w.d.join("private-export.insula");
    fs::write(&priv_archive, opifex::archive::pack(&priv_stage).unwrap()).unwrap();
    done(ask(
        &w,
        0,
        Request::InstallLocal {
            path: priv_archive.display().to_string(),
        },
    ));
    let pin_b = renderer::open_release(&w.daemon.root, &w.daemon.state, B, &revision(&w, B), &w.daemon.trust).unwrap();
    assert_eq!(bytes(&pin_b.file), priv_bytes);
    assert_eq!(pin_b.receipt.purpose, Use::Release);
}

#[test]
fn two_projects_under_same_editor_publisher_only_authorized_project_previews() {
    let w = world("renderer-two-projects");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k = key(6);
    let grant_k = key(7);
    let editor_machine = key(9);
    let devdir = w.d.join("devkey");
    fs::create_dir_all(&devdir).unwrap();
    fs::write(devdir.join("public.pem"), &editor_machine.pk).unwrap();
    let trust = portcullis_trust::Trust::new(w.d.join("pubs"), true).with_dev_dir(devdir);

    let ext_bytes = b"restricted-vendor-shader-bytes";
    done(install(&w, NS, "1", None, Some(ext_bytes), &w.plat));
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml_with_dev_policy(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, true, true, EXPIRY),
    )
    .unwrap();

    let dev_id = "dev.editor.preview";
    let tree = w.daemon.root.join("apps").join(dev_id);
    fs::create_dir_all(&tree).unwrap();

    let project_a = [0xAA; 32];
    let project_b = [0xBB; 32];
    let source_a = format!("project:{}", oc::hex(&project_a));
    let (grant_a_preview, _) = grant(
        dep_signed_by(Mode::Shared, NS, ext_bytes, &pkg_k),
        &grant_k,
        &publisher(&editor_machine),
        dev_id,
        &source_a,
        Use::Preview,
    );
    sign_project_manifest(&tree, dev_id, &grant_a_preview, &editor_machine);

    // Authorized project A previews the restricted operation cleanly.
    match renderer::resolve_project_launch(
        &w.daemon.root,
        &w.daemon.state,
        dev_id,
        Some(project_a),
        Use::Preview,
        &trust,
    )
    .unwrap()
    {
        renderer::ProjectLaunchOutcome::Authorized(pin) => {
            assert_eq!(bytes(&pin.file), ext_bytes);
            assert_eq!(pin.namespace, NS);
            assert_eq!(pin.receipt.purpose, Use::Preview);
        }
        other => panic!("expected Authorized for project A, got {other:?}"),
    }

    // Sibling project B under the SAME editor publisher is refused on project A's manifest.
    assert!(renderer::resolve_project_launch(
        &w.daemon.root,
        &w.daemon.state,
        dev_id,
        Some(project_b),
        Use::Preview,
        &trust,
    )
    .is_err());

    // Even if the editor re-signs the manifest with project B's token, the vendor grant signature fails.
    let mut retargeted = grant_a_preview.clone();
    retargeted.project = Some(oc::hex(&project_b));
    sign_project_manifest(&tree, dev_id, &retargeted, &editor_machine);
    assert!(renderer::resolve_project_launch(
        &w.daemon.root,
        &w.daemon.state,
        dev_id,
        Some(project_b),
        Use::Preview,
        &trust,
    )
    .unwrap_err()
    .contains("untrusted renderer signature"));

    // Project A's preview grant cannot be used for Development (explicit Unsupported) or Release (Err).
    sign_project_manifest(&tree, dev_id, &grant_a_preview, &editor_machine);
    assert!(matches!(
        renderer::resolve_project_launch(
            &w.daemon.root,
            &w.daemon.state,
            dev_id,
            Some(project_a),
            Use::Development,
            &trust,
        )
        .unwrap(),
        renderer::ProjectLaunchOutcome::Unsupported { .. }
    ));
    assert!(renderer::resolve_project_launch(
        &w.daemon.root,
        &w.daemon.state,
        dev_id,
        Some(project_a),
        Use::Release,
        &trust,
    )
    .is_err());
}

#[test]
fn unsupported_preview_returns_explicit_unsupported_outcome_without_fallback_or_leak() {
    let w = world("renderer-unsupported-preview");
    fs::create_dir_all(w.d.join("pubs")).unwrap();
    fs::write(w.d.join("pubs/game.pem"), &w.plat.pk).unwrap();

    let pkg_k = key(6);
    let grant_k = key(7);
    let editor_machine = key(9);
    let devdir = w.d.join("devkey");
    fs::create_dir_all(&devdir).unwrap();
    fs::write(devdir.join("public.pem"), &editor_machine.pk).unwrap();
    let trust = portcullis_trust::Trust::new(w.d.join("pubs"), true).with_dev_dir(devdir);

    let ext_bytes = b"vendor-policy-gated-shader";
    done(install(&w, NS, "1", None, Some(ext_bytes), &w.plat));
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml_with_dev_policy(NS, VENDOR, &[&pkg_k], &[&grant_k], 1, true, true, EXPIRY),
    )
    .unwrap();

    let dev_id = "dev.editor.sandbox";
    let tree = w.daemon.root.join("apps").join(dev_id);
    fs::create_dir_all(&tree).unwrap();
    let project = [0xCC; 32];
    let source = format!("project:{}", oc::hex(&project));

    // 1. No launcher-attested project binding (`None`) -> explicit Unsupported outcome.
    let ungranted_dep = dep_signed_by(Mode::Shared, NS, ext_bytes, &pkg_k);
    sign_project_manifest(&tree, dev_id, &ungranted_dep, &editor_machine);
    assert!(matches!(
        renderer::resolve_project_launch(&w.daemon.root, &w.daemon.state, dev_id, None, Use::Preview, &trust).unwrap(),
        renderer::ProjectLaunchOutcome::Unsupported { ref reason } if reason.contains("project identity binding")
    ));

    // 2. Shared manifest with no preview grant provisioned -> explicit Unsupported outcome (no fallback).
    assert!(matches!(
        renderer::resolve_project_launch(&w.daemon.root, &w.daemon.state, dev_id, Some(project), Use::Preview, &trust).unwrap(),
        renderer::ProjectLaunchOutcome::Unsupported { ref reason } if reason.contains("no vendor preview grant")
    ));

    // 3. Vendor authority disables `allow_preview` while still permitting `allow_development` and `Release`.
    let (preview_dep, _) = grant(
        dep_signed_by(Mode::Shared, NS, ext_bytes, &pkg_k),
        &grant_k,
        &publisher(&editor_machine),
        dev_id,
        &source,
        Use::Preview,
    );
    let (dev_dep, _) = grant(
        dep_signed_by(Mode::Shared, NS, ext_bytes, &pkg_k),
        &grant_k,
        &publisher(&editor_machine),
        dev_id,
        &source,
        Use::Development,
    );
    let (rel_dep, _) = grant(
        dep_signed_by(Mode::Shared, NS, ext_bytes, &pkg_k),
        &grant_k,
        &publisher(&w.plat),
        A,
        "side-load",
        Use::Release,
    );
    done(install(&w, A, "1", Some(&rel_dep), None, &w.plat));

    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml_with_dev_policy(NS, VENDOR, &[&pkg_k], &[&grant_k], 2, false, true, EXPIRY),
    )
    .unwrap();
    sign_project_manifest(&tree, dev_id, &preview_dep, &editor_machine);
    assert!(matches!(
        renderer::resolve_project_launch(&w.daemon.root, &w.daemon.state, dev_id, Some(project), Use::Preview, &trust).unwrap(),
        renderer::ProjectLaunchOutcome::Unsupported { ref reason } if reason.contains("preview use not permitted")
    ));
    assert!(renderer::pin_project(&w.daemon.root, &w.daemon.state, dev_id, project, Use::Preview, &trust)
        .unwrap_err()
        .contains("preview use not permitted"));

    // Development (Play) and signed Release still work under `allow_preview = false, allow_development = true`.
    sign_project_manifest(&tree, dev_id, &dev_dep, &editor_machine);
    assert!(matches!(
        renderer::resolve_project_launch(&w.daemon.root, &w.daemon.state, dev_id, Some(project), Use::Development, &trust).unwrap(),
        renderer::ProjectLaunchOutcome::Authorized(pin) if bytes(&pin.file) == ext_bytes
    ));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), ext_bytes);

    // 4. Vendor authority disables both `allow_preview` and `allow_development`: Development becomes Unsupported, Release still works.
    renderer::install_authority(
        &w.daemon.state,
        NS,
        &authority_toml_with_dev_policy(NS, VENDOR, &[&pkg_k], &[&grant_k], 3, false, false, EXPIRY),
    )
    .unwrap();
    assert!(matches!(
        renderer::resolve_project_launch(&w.daemon.root, &w.daemon.state, dev_id, Some(project), Use::Development, &trust).unwrap(),
        renderer::ProjectLaunchOutcome::Unsupported { ref reason } if reason.contains("development use not permitted")
    ));
    assert_eq!(bytes(&open(&w, A, &revision(&w, A)).unwrap().0), ext_bytes);
}

#[cfg(target_os = "freebsd")]
#[path = "mounted.rs"]
mod mounted;
