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

#[cfg(target_os = "freebsd")]
#[path = "mounted.rs"]
mod mounted;
