//! End-to-end tests for Opifex `kind = "klp"` catalog delivery:
//! `opifex-catalog` -> `opifex catalog klp-add` -> `opifexd` sync / updates /
//! bounded checked unpack -> `KlpApplier` dispatch + fail-closed refusals.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use opifex::daemon::{extract_elf_build_id, Daemon, KlpApplier, KlpHost, OsStageArgs, OsStager};
use opifex::proto::{Request, Response};
use opifex_catalog as oc;
use sha2::{Digest, Sha256};

struct K {
    sk: String,
    pk: String,
}

fn key(seed: u8) -> K {
    let (sk, pk) = portcullis_sig::new_key([seed; 32]).unwrap();
    K { sk, pk }
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifex-klp-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn elf_payload(tag: u8) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01".to_vec();
    b.resize(128, tag);
    b
}

fn sign_klp_envelope(
    target_name: &str,
    build_id: &[u8],
    patch_epoch: u64,
    ko_bytes: &[u8],
    sk_pem: &str,
    pk_pem: &str,
) -> Vec<u8> {
    let key_id = oc::key_id(pk_pem).unwrap();
    let payload_sha: [u8; 32] = Sha256::digest(ko_bytes).into();
    let mut env = [0u8; oc::boot::KLP_SIG_ENVELOPE_BYTES];
    env[0..16].copy_from_slice(oc::boot::KLP_SIG_MAGIC);
    env[16..20].copy_from_slice(&1u32.to_be_bytes());
    env[20..24].copy_from_slice(&1u32.to_be_bytes());
    env[24..32].copy_from_slice(&patch_epoch.to_be_bytes());
    env[32..34].copy_from_slice(&(target_name.len() as u16).to_be_bytes());
    env[34..34 + target_name.len()].copy_from_slice(target_name.as_bytes());
    env[98..100].copy_from_slice(&(build_id.len() as u16).to_be_bytes());
    env[100..100 + build_id.len()].copy_from_slice(build_id);
    env[132..140].copy_from_slice(&(ko_bytes.len() as u64).to_be_bytes());
    env[140..172].copy_from_slice(&payload_sha);
    env[172..174].copy_from_slice(&(key_id.len() as u16).to_be_bytes());
    env[174..174 + key_id.len()].copy_from_slice(key_id.as_bytes());

    let mut msg = Vec::with_capacity(oc::boot::KLP_SIG_DOMAIN.len() + oc::boot::KLP_SIG_HEADER_SIGNED_END);
    msg.extend_from_slice(oc::boot::KLP_SIG_DOMAIN);
    msg.extend_from_slice(&env[..oc::boot::KLP_SIG_HEADER_SIGNED_END]);
    let der = portcullis_sig::sign(&msg, sk_pem).unwrap();
    env[238..240].copy_from_slice(&(der.len() as u16).to_be_bytes());
    env[240..240 + der.len()].copy_from_slice(&der);
    env.to_vec()
}

fn pack_klp_archive(dir: &Path, ko_bytes: &[u8], sig_bytes: &[u8]) -> (Vec<u8>, String, String) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("patch.klp.ko"), ko_bytes).unwrap();
    fs::set_permissions(dir.join("patch.klp.ko"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::write(dir.join("patch.sig"), sig_bytes).unwrap();
    fs::set_permissions(dir.join("patch.sig"), fs::Permissions::from_mode(0o444)).unwrap();
    let entries = opifex::content::index_tree(dir).unwrap();
    let idx = opifex::content::index_text(&entries);
    let content_digest = opifex::content::digest_text(&idx);
    fs::write(dir.join(opifex::content::CONTENT_INDEX), &idx).unwrap();
    let archive = opifex::archive::pack(dir).unwrap();
    let archive_sha = oc::hex(&Sha256::digest(&archive));
    (archive, archive_sha, content_digest)
}

struct MockHost {
    arch: String,
    min_epoch: RefCell<u64>,
    targets: BTreeMap<String, Vec<u8>>,
}

impl KlpHost for MockHost {
    fn arch(&self) -> &str {
        &self.arch
    }
    fn min_epoch(&self) -> Result<u64, String> {
        Ok(*self.min_epoch.borrow())
    }
    fn target_build_id(&self, target_name: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(self.targets.get(target_name).cloned())
    }
}

struct RecordingApplier {
    applied: RefCell<Vec<(String, u64, Vec<u8>, Vec<u8>)>>,
    fail_with: Option<String>,
}

impl RecordingApplier {
    fn new() -> Self {
        Self {
            applied: RefCell::new(Vec::new()),
            fail_with: None,
        }
    }
}

impl KlpApplier for RecordingApplier {
    fn apply_klp(
        &self,
        ko_path: &Path,
        sig_path: &Path,
        entry: &oc::boot::KlpCatalogEntry,
    ) -> Result<(), String> {
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        let ko = fs::read(ko_path).map_err(|e| e.to_string())?;
        let sig = fs::read(sig_path).map_err(|e| e.to_string())?;
        self.applied
            .borrow_mut()
            .push((entry.id.clone(), entry.patch_epoch, ko, sig));
        Ok(())
    }
}

struct World {
    d: PathBuf,
    cat_k: K,
    plat_k: K,
    boot_k: K,
    r1_k: K,
    daemon: Daemon,
}

fn setup_world(tag: &str) -> World {
    let d = tmp(tag);
    let (r1_k, r2_k, cat_k, plat_k, boot_k) = (key(1), key(2), key(3), key(4), key(5));
    let text = format!(
        "schema = \"{}\"\nname = \"Atrium\"\nversion = 1\nexpires = 4000000000\nthreshold = 1\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"font\", \"layer\", \"driver\", \"firmware\", \"runtime\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n",
        oc::ROOT_SCHEMA, r1_k.pk, r2_k.pk, cat_k.pk, plat_k.pk, boot_k.pk
    );
    fs::create_dir_all(d.join("cat")).unwrap();
    fs::write(d.join("cat/root.toml"), &text).unwrap();
    let sigs = oc::sign_root(&text, &r1_k.sk, &r1_k.pk).unwrap();
    fs::write(d.join("cat/root.toml.sig"), sigs).unwrap();
    fs::write(d.join("root.toml"), &text).unwrap();
    fs::write(d.join("cat.sk.pem"), &cat_k.sk).unwrap();
    fs::write(d.join("boot.sk.pem"), &boot_k.sk).unwrap();

    let checker = env!("CARGO_BIN_EXE_opifex-check");
    let fetcher = env!("CARGO_BIN_EXE_opifex-fetch");
    let daemon = Daemon {
        root: d.join("root"),
        state: d.join("state"),
        root_toml: d.join("root.toml"),
        check_bin: PathBuf::from(checker),
        sandbox: false,
        worker_uid: 0,
        sheet_uid: Some(65042),
        trust: portcullis_trust::Trust::new(d.join("pubs"), true),
        require_content: true,
        lock: Mutex::new(()),
        fetch_cmd: vec![fetcher.into(), "--dir".into(), d.join("web").display().to_string()],
        fetch_any_cmd: vec![fetcher.into(), "--dir".into(), d.join("web").display().to_string()],
        catalog_url: "https://example.org/cat/".into(),
        praeco: None,
        fonts: d.join("fonts"),
        system: d.join("sys"),
        sysroot: {
            let s = d.join("sysroot");
            fs::create_dir_all(s.join("libexec")).unwrap();
            fs::write(s.join("libexec/ld-elf.so.1"), b"rtld").unwrap();
            s
        },
        app_registry: d.join("app-registry"),
    };
    World {
        d,
        cat_k,
        plat_k,
        boot_k,
        r1_k,
        daemon,
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn klp_end_to_end_sync_list_updates_fetch_stage_apply_and_tick() {
    let w = setup_world("e2e");
    let kern_bid = vec![0xaa; 20];
    let tess_bid = vec![0xbb; 32];

    let ko1 = elf_payload(1);
    let sig1 = sign_klp_envelope("kernel", &kern_bid, 1, &ko1, &w.boot_k.sk, &w.boot_k.pk);
    let ko1_p = w.d.join("patch1.klp.ko");
    let sig1_p = w.d.join("patch1.sig");
    fs::write(&ko1_p, &ko1).unwrap();
    fs::write(&sig1_p, &sig1).unwrap();

    fs::create_dir_all(w.d.join("web/example.org/cat")).unwrap();
    let archive1_out = w.d.join("web/example.org/klp-1.insula");

    // Use `opifex catalog klp-add` CLI to verify, pack, and append entry 0.
    let opifex_bin = env!("CARGO_BIN_EXE_opifex");
    let out = Command::new(opifex_bin)
        .args([
            "catalog",
            "klp-add",
            w.d.join("cat").to_str().unwrap(),
            "--id",
            "org.atrium.klp.kern-1",
            "--arch",
            "aarch64",
            "--ko",
            ko1_p.to_str().unwrap(),
            "--sig",
            sig1_p.to_str().unwrap(),
            "--archive",
            archive1_out.to_str().unwrap(),
            "--url",
            "https://example.org/klp-1.insula",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "klp-add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    oc::Log::open(&w.d.join("cat"))
        .sign_head(&w.cat_k.sk, now(), 14)
        .unwrap();

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid.clone());
    targets.insert("tessera_fs.ko".into(), tess_bid.clone());
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier::new();

    // Sync from folder -> 1 KLP release verified.
    let synced = w.daemon.handle_with_klp(
        0,
        Request::Sync {
            from: w.d.join("cat").display().to_string(),
        },
        &applier,
        &host,
    );
    assert!(
        matches!(synced, Response::Synced { entries: 1, releases: 0, klp_releases: 1, .. }),
        "{synced:?}"
    );

    // Updates & KlpList expose pending KLP without touching app items or installed.toml.
    let ups = w.daemon.handle_with_klp(1001, Request::Updates, &applier, &host);
    match ups {
        Response::Updates { items, klp, .. } => {
            assert!(items.is_empty());
            assert_eq!(klp.len(), 1);
            assert_eq!(klp[0].id, "org.atrium.klp.kern-1");
            assert_eq!(klp[0].status, "pending");
            assert_eq!(klp[0].patch_epoch, 1);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        w.daemon.handle_with_klp(1001, Request::KlpList, &applier, &host),
        Response::KlpListed { ref items, min_epoch: 0 } if items.len() == 1 && items[0].status == "pending"
    ));

    // Non-root cannot apply KLP.
    assert!(matches!(
        w.daemon.handle_with_klp(1001, Request::KlpApply { id: None }, &applier, &host),
        Response::Error { ref message } if message.contains("administrator")
    ));

    // Root applies via KlpApply -> downloads over mock fetcher, unpacks via opifex-check,
    // re-hashes, verifies signature, calls KlpApplier, records klp_installed.toml.
    let applied = w.daemon.handle_with_klp(
        0,
        Request::KlpApply {
            id: Some("org.atrium.klp.kern-1".into()),
        },
        &applier,
        &host,
    );
    match applied {
        Response::KlpApplied { applied, min_epoch } => {
            assert_eq!(applied.len(), 1);
            assert_eq!(min_epoch, 1);
            assert_eq!(applied[0].status, "applied");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(applier.applied.borrow().len(), 1);
    assert_eq!(applier.applied.borrow()[0].2, ko1);
    assert_eq!(applier.applied.borrow()[0].3, sig1);
    *host.min_epoch.borrow_mut() = 1;

    // App installed.toml remains untouched.
    assert!(w.daemon.store().load().unwrap().apps.is_empty());
    let klp_st = w.daemon.klp_store().load().unwrap();
    assert_eq!(klp_st.min_epoch, 1);
    assert_eq!(klp_st.applied.len(), 1);

    // Temp unpack and stage dirs are clean.
    assert_eq!(fs::read_dir(w.daemon.state.join("unpack")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(w.daemon.state.join("klp-stage")).unwrap().count(), 0);

    // Publish epoch 2 for tessera_fs.ko into web/example.org/cat for Tick network sync + apply.
    let ko2 = elf_payload(2);
    let sig2 = sign_klp_envelope("tessera_fs.ko", &tess_bid, 2, &ko2, &w.boot_k.sk, &w.boot_k.pk);
    let (arc2, arc2_sha, arc2_content) = pack_klp_archive(&w.d.join("pkg2"), &ko2, &sig2);
    fs::write(w.d.join("web/example.org/klp-2.insula"), &arc2).unwrap();
    let e2 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.tessera-2",
        "aarch64",
        "tessera_fs.ko",
        &oc::hex(&tess_bid),
        2,
        &Sha256::digest(&ko2).into(),
        ko2.len() as u64,
        vec!["https://example.org/klp-2.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&arc2_sha, arc2.len() as u64, &arc2_content)
    .unwrap();
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[oc::klp_entry(e2, now()).unwrap()]).unwrap();
    log.sign_head(&w.cat_k.sk, now(), 14).unwrap();

    // Mirror cat/ to web/example.org/cat/ so Tick syncs over the mock fetcher.
    for rel in ["root.toml", "root.toml.sig", "head", "head.sig", "entries/000000.p2"] {
        let dst = w.d.join("web/example.org/cat").join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(w.d.join("cat").join(rel), dst).unwrap();
    }

    let ticked = w.daemon.handle_with_klp(0, Request::Tick, &applier, &host);
    assert!(
        matches!(ticked, Response::Ticked { ref installed, waiting: 0 } if installed == &vec!["org.atrium.klp.tessera-2 2".to_string()]),
        "{ticked:?}"
    );
    assert_eq!(applier.applied.borrow().len(), 2);
    assert_eq!(w.daemon.klp_store().load().unwrap().min_epoch, 2);
}

#[test]
fn klp_refuses_replay_wrong_build_id_wrong_arch_tampered_archive_and_non_boot() {
    let w = setup_world("refuse");
    let kern_bid = vec![0x11; 20];
    let other_bid = vec![0x22; 20];

    let ko1 = elf_payload(1);
    let sig1 = sign_klp_envelope("kernel", &kern_bid, 1, &ko1, &w.boot_k.sk, &w.boot_k.pk);
    let (arc1, sha1, content1) = pack_klp_archive(&w.d.join("pkg1"), &ko1, &sig1);
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join("web/example.org/klp-1.insula"), &arc1).unwrap();

    let ko_bad_bid = elf_payload(2);
    let sig_bad_bid = sign_klp_envelope("kernel", &other_bid, 2, &ko_bad_bid, &w.boot_k.sk, &w.boot_k.pk);
    let (arc2, sha2, content2) = pack_klp_archive(&w.d.join("pkg2"), &ko_bad_bid, &sig_bad_bid);
    fs::write(w.d.join("web/example.org/klp-2.insula"), &arc2).unwrap();

    let ko_amd64 = elf_payload(3);
    let sig_amd64 = sign_klp_envelope("kernel", &kern_bid, 3, &ko_amd64, &w.boot_k.sk, &w.boot_k.pk);
    let (arc3, sha3, content3) = pack_klp_archive(&w.d.join("pkg3"), &ko_amd64, &sig_amd64);
    fs::write(w.d.join("web/example.org/klp-3.insula"), &arc3).unwrap();

    let e1 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.k1",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        1,
        &Sha256::digest(&ko1).into(),
        ko1.len() as u64,
        vec!["https://example.org/klp-1.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha1, arc1.len() as u64, &content1)
    .unwrap();

    let e2 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.wrong-bid",
        "aarch64",
        "kernel",
        &oc::hex(&other_bid),
        2,
        &Sha256::digest(&ko_bad_bid).into(),
        ko_bad_bid.len() as u64,
        vec!["https://example.org/klp-2.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha2, arc2.len() as u64, &content2)
    .unwrap();

    let e3 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.amd64-only",
        "amd64",
        "kernel",
        &oc::hex(&kern_bid),
        3,
        &Sha256::digest(&ko_amd64).into(),
        ko_amd64.len() as u64,
        vec!["https://example.org/klp-3.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha3, arc3.len() as u64, &content3)
    .unwrap();

    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[
        oc::klp_entry(e1, now()).unwrap(),
        oc::klp_entry(e2, now()).unwrap(),
        oc::klp_entry(e3, now()).unwrap(),
    ])
    .unwrap();
    log.sign_head(&w.cat_k.sk, now(), 14).unwrap();

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid.clone());
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier::new();
    assert!(matches!(
        w.daemon.handle_with_klp(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string()
            },
            &applier,
            &host
        ),
        Response::Synced { klp_releases: 3, .. }
    ));

    // Corrupt the cached/web archive -> refused before applier is called.
    let dl1 = w.daemon.downloads().join(format!("{sha1}.insula"));
    fs::create_dir_all(w.daemon.downloads()).unwrap();
    let mut bad_arc = arc1.clone();
    let last = bad_arc.len() - 1;
    bad_arc[last] ^= 1;
    fs::write(&dl1, &bad_arc).unwrap();
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.k1".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("not the one the catalog names")
    ));
    assert!(!dl1.exists());
    assert!(applier.applied.borrow().is_empty());

    // Wrong build-id and wrong arch are never applied; explicit KlpApply fails loudly.
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.wrong-bid".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("build-id mismatch")
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.amd64-only".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("no klp release for aarch64")
    ));

    // Apply k1 cleanly, then replay (min_epoch >= 1) is refused.
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.k1".into()) }, &applier, &host),
        Response::KlpApplied { min_epoch: 1, .. }
    ));
    *host.min_epoch.borrow_mut() = 1;
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.k1".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("min_epoch")
    ));
    assert_eq!(applier.applied.borrow().len(), 1);

    // Tamper state/catalog/catalog.toml on disk to include a platform-signed KLP entry:
    // opifexd must FAIL CLOSED (never silently skip wrong-signer entries!).
    let bad_sig = sign_klp_envelope("kernel", &kern_bid, 9, &ko1, &w.plat_k.sk, &w.plat_k.pk);
    let mut local = w.daemon.catalog().local().unwrap();
    let bad_entry = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.forged-plat",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        9,
        &Sha256::digest(&ko1).into(),
        ko1.len() as u64,
        vec!["https://example.org/klp-1.insula".into()],
        &w.plat_k.sk,
        &w.plat_k.pk,
    )
    .unwrap();
    let _ = bad_sig;
    local.klps.push(bad_entry);
    fs::write(
        w.daemon.catalog().dir.join(oc::LOCAL),
        toml::to_string(&local).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpList, &applier, &host),
        Response::Error { ref message } if message.contains("platform")
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::Updates, &applier, &host),
        Response::Error { ref message } if message.contains("platform")
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: None }, &applier, &host),
        Response::Error { ref message } if message.contains("platform")
    ));
}

#[test]
fn klp_refuses_third_party_catalog_cli_and_disk_injection() {
    let w = setup_world("third");
    let kern_bid = vec![0x33; 20];
    let ko = elf_payload(4);
    let sig = sign_klp_envelope("kernel", &kern_bid, 1, &ko, &w.boot_k.sk, &w.boot_k.pk);
    let (arc, sha, content) = pack_klp_archive(&w.d.join("pkg"), &ko, &sig);
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join("web/example.org/klp.insula"), &arc).unwrap();

    // Third-party catalog directory (root.toml without platform key).
    let third_root = format!(
        "schema = \"{}\"\nname = \"EvilThird\"\nversion = 1\nexpires = 4000000000\nthreshold = 1\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n",
        oc::ROOT_SCHEMA, w.r1_k.pk, w.cat_k.pk, w.boot_k.pk
    );
    let third_cat_dir = w.d.join("third-cat");
    fs::create_dir_all(&third_cat_dir).unwrap();
    fs::write(third_cat_dir.join("root.toml"), &third_root).unwrap();
    let ko_p = w.d.join("k.klp.ko");
    let sig_p = w.d.join("k.sig");
    fs::write(&ko_p, &ko).unwrap();
    fs::write(&sig_p, &sig).unwrap();

    // `opifex catalog klp-add` refuses a third-party catalog.
    let opifex_bin = env!("CARGO_BIN_EXE_opifex");
    let out = Command::new(opifex_bin)
        .args([
            "catalog",
            "klp-add",
            third_cat_dir.to_str().unwrap(),
            "--id",
            "com.evil.klp.1",
            "--arch",
            "aarch64",
            "--ko",
            ko_p.to_str().unwrap(),
            "--sig",
            sig_p.to_str().unwrap(),
            "--url",
            "https://example.org/klp.insula",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("third-party"));

    // Plant a third-party catalog with a valid-looking [[klp]] directly on disk under state/catalogs/evil.example/.
    let added = opifex::catalogs::add(
        &w.daemon.state,
        "https://evil.example/cat",
        &third_root,
        true,
        0,
        now(),
    )
    .unwrap();
    let planted = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.planted",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        1,
        &Sha256::digest(&ko).into(),
        ko.len() as u64,
        vec!["https://example.org/klp.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha, arc.len() as u64, &content)
    .unwrap();
    let mut planted_local = oc::Local {
        name: "EvilThird".into(),
        size: 1,
        ..Default::default()
    };
    planted_local.klps.push(planted);
    fs::write(
        added.client.dir.join(oc::LOCAL),
        toml::to_string(&planted_local).unwrap(),
    )
    .unwrap();

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid);
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier::new();

    // Neither KlpList, Updates, nor KlpApply ever returns or applies the third-party KLP!
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpList, &applier, &host),
        Response::KlpListed { ref items, .. } if items.is_empty()
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::Updates, &applier, &host),
        Response::Updates { ref klp, .. } if klp.is_empty()
    ));
    // Before Atrium catalog is synced, KlpApply refuses ("Atrium catalog not synced yet"),
    // and never reads the planted third-party catalog!
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.planted".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("not synced")
    ));

    // After syncing an empty Atrium catalog, KlpList/Updates/KlpApply still never see
    // or apply the third-party catalog's planted KLP entry!
    oc::Log::open(&w.d.join("cat")).sign_head(&w.cat_k.sk, now(), 14).unwrap();
    w.daemon.handle_with_klp(
        0,
        Request::Sync { from: w.d.join("cat").display().to_string() },
        &applier,
        &host,
    );
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpList, &applier, &host),
        Response::KlpListed { ref items, .. } if items.is_empty()
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::Updates, &applier, &host),
        Response::Updates { ref klp, .. } if klp.is_empty()
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: Some("org.atrium.klp.planted".into()) }, &applier, &host),
        Response::Error { ref message } if message.contains("no klp release")
    ));
    assert!(matches!(
        w.daemon.handle_with_klp(0, Request::KlpApply { id: None }, &applier, &host),
        Response::KlpApplied { ref applied, .. } if applied.is_empty()
    ));
    assert!(applier.applied.borrow().is_empty());
}

#[test]
fn klp_archive_refuses_symlinks_and_unindexed_files() {
    let w = setup_world("symlink");
    let kern_bid = vec![0x44; 20];
    let ko = elf_payload(7);
    let sig = sign_klp_envelope("kernel", &kern_bid, 1, &ko, &w.boot_k.sk, &w.boot_k.pk);

    // Craft an INSB v2 archive that includes a symlink alongside patch.klp.ko & patch.sig.
    let pkg = w.d.join("sympkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("patch.klp.ko"), &ko).unwrap();
    fs::write(pkg.join("patch.sig"), &sig).unwrap();
    std::os::unix::fs::symlink("patch.klp.ko", pkg.join("evil.link")).unwrap();
    let entries = opifex::content::index_tree(&pkg).unwrap();
    let idx = opifex::content::index_text(&entries);
    let content_digest = opifex::content::digest_text(&idx);
    fs::write(pkg.join(opifex::content::CONTENT_INDEX), &idx).unwrap();
    let arc = opifex::archive::pack(&pkg).unwrap();
    let sha = oc::hex(&Sha256::digest(&arc));
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join("web/example.org/sym.insula"), &arc).unwrap();

    let e = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.sym",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        1,
        &Sha256::digest(&ko).into(),
        ko.len() as u64,
        vec!["https://example.org/sym.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha, arc.len() as u64, &content_digest)
    .unwrap();
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[oc::klp_entry(e, now()).unwrap()]).unwrap();
    log.sign_head(&w.cat_k.sk, now(), 14).unwrap();

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid);
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier::new();
    w.daemon.handle_with_klp(
        0,
        Request::Sync {
            from: w.d.join("cat").display().to_string(),
        },
        &applier,
        &host,
    );
    let resp = w.daemon.handle_with_klp(
        0,
        Request::KlpApply {
            id: Some("org.atrium.klp.sym".into()),
        },
        &applier,
        &host,
    );
    assert!(
        matches!(resp, Response::Error { ref message } if message.contains("forbids directories, symlinks")),
        "{resp:?}"
    );
    assert!(applier.applied.borrow().is_empty());
}

#[test]
fn klp_elf_build_id_extraction_sha1_and_sha256() {
    // 1. PT_NOTE with 20-byte SHA-1 NT_GNU_BUILD_ID.
    let bid20 = vec![0xab; 20];
    let mut note = Vec::new();
    note.extend_from_slice(&4u32.to_le_bytes()); // namesz = 4 ("GNU\0")
    note.extend_from_slice(&20u32.to_le_bytes()); // descsz = 20
    note.extend_from_slice(&3u32.to_le_bytes()); // NT_GNU_BUILD_ID
    note.extend_from_slice(b"GNU\0");
    note.extend_from_slice(&bid20);

    let ph_off = 64usize;
    let note_off = 64 + 56;
    let mut elf = vec![0u8; note_off + note.len()];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELF64
    elf[5] = 1; // LE
    elf[0x20..0x28].copy_from_slice(&(ph_off as u64).to_le_bytes());
    elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
    elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
    elf[ph_off..ph_off + 4].copy_from_slice(&4u32.to_le_bytes()); // PT_NOTE
    elf[ph_off + 8..ph_off + 16].copy_from_slice(&(note_off as u64).to_le_bytes());
    elf[ph_off + 32..ph_off + 40].copy_from_slice(&(note.len() as u64).to_le_bytes());
    elf[note_off..].copy_from_slice(&note);
    assert_eq!(extract_elf_build_id(&elf).unwrap(), bid20);

    // 2. SHT_NOTE (no phdrs) with 32-byte SHA-256 NT_GNU_BUILD_ID.
    let bid32 = vec![0xcd; 32];
    let mut note32 = Vec::new();
    note32.extend_from_slice(&4u32.to_le_bytes());
    note32.extend_from_slice(&32u32.to_le_bytes());
    note32.extend_from_slice(&3u32.to_le_bytes());
    note32.extend_from_slice(b"GNU\0");
    note32.extend_from_slice(&bid32);

    let sh_off = 64usize;
    let sec_off = 64 + 64;
    let mut ko = vec![0u8; sec_off + note32.len()];
    ko[0..4].copy_from_slice(b"\x7fELF");
    ko[4] = 2;
    ko[5] = 1;
    ko[0x28..0x30].copy_from_slice(&(sh_off as u64).to_le_bytes());
    ko[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
    ko[0x3c..0x3e].copy_from_slice(&1u16.to_le_bytes());
    ko[sh_off + 4..sh_off + 8].copy_from_slice(&7u32.to_le_bytes()); // SHT_NOTE
    ko[sh_off + 24..sh_off + 32].copy_from_slice(&(sec_off as u64).to_le_bytes());
    ko[sh_off + 32..sh_off + 40].copy_from_slice(&(note32.len() as u64).to_le_bytes());
    ko[sec_off..].copy_from_slice(&note32);
    assert_eq!(extract_elf_build_id(&ko).unwrap(), bid32);

    // 3. Missing build-id fails closed.
    assert!(extract_elf_build_id(&elf_payload(1)).is_err());
}

struct FakePraeco {
    sock: PathBuf,
    notices: std::sync::Arc<Mutex<Vec<(u8, String, String)>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FakePraeco {
    fn start(sock: PathBuf) -> Self {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let notices = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let notices_bg = notices.clone();
        let stop_bg = stop.clone();

        let handle = std::thread::spawn(move || {
            let mut next_id = 1u64;
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut hdr = [0u8; 10];
                        if stream.read_exact(&mut hdr).is_err() {
                            continue;
                        }
                        if hdr[0] != 1 || hdr[1] != praeco::proto::CLASS {
                            continue;
                        }
                        let op = u16::from_le_bytes([hdr[2], hdr[3]]);
                        let len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                        if len > 64 * 1024 {
                            continue;
                        }
                        let mut payload = vec![0u8; len];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        let (status, id) = if op == praeco::proto::op::POST {
                            if let Some((urgency, title, body)) = praeco::proto::decode_post(&payload) {
                                notices_bg.lock().unwrap().push((
                                    urgency,
                                    String::from_utf8_lossy(title).into_owned(),
                                    String::from_utf8_lossy(body).into_owned(),
                                ));
                                let id = next_id;
                                next_id += 1;
                                (praeco::proto::status::OK, id)
                            } else {
                                (praeco::proto::status::MALFORMED, 0)
                            }
                        } else {
                            (praeco::proto::status::MALFORMED, 0)
                        };
                        let mut resp_hdr = [0u8; 10];
                        resp_hdr[0] = 1;
                        resp_hdr[1] = praeco::proto::CLASS;
                        resp_hdr[2..4].copy_from_slice(&op.to_le_bytes());
                        resp_hdr[4..6].copy_from_slice(&4u16.to_le_bytes()); // flag::IS_RESPONSE
                        resp_hdr[6..10].copy_from_slice(&9u32.to_le_bytes());
                        let mut resp_body = [0u8; 9];
                        resp_body[0] = status;
                        resp_body[1..9].copy_from_slice(&id.to_le_bytes());
                        let _ = stream.write_all(&resp_hdr);
                        let _ = stream.write_all(&resp_body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            sock,
            notices,
            stop,
            handle: Some(handle),
        }
    }

    fn received(&self) -> Vec<(u8, String, String)> {
        self.notices.lock().unwrap().clone()
    }
}

impl Drop for FakePraeco {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock);
    }
}

fn mirror_cat_to_web(w: &World) {
    let entries_dir = w.d.join("cat/entries");
    for rel in ["root.toml", "root.toml.sig", "head", "head.sig"] {
        let dst = w.d.join("web/example.org/cat").join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(w.d.join("cat").join(rel), dst).unwrap();
    }
    if entries_dir.is_dir() {
        for e in fs::read_dir(&entries_dir).unwrap().flatten() {
            let dst = w.d.join("web/example.org/cat/entries").join(e.file_name());
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(e.path(), dst).unwrap();
        }
    }
}

#[test]
fn tick_auto_applies_klp_and_posts_single_praeco_notice_without_duplicates() {
    let mut w = setup_world("tick-praeco");
    let praeco = FakePraeco::start(w.d.join("praecod.sock"));
    let sock = praeco.sock.clone();
    w.daemon.praeco = Some(Box::new(move || sock.clone()));

    let kern_bid = vec![0x55; 20];
    let other_bid = vec![0x66; 20];

    let ko1 = elf_payload(11);
    let sig1 = sign_klp_envelope("kernel", &kern_bid, 1, &ko1, &w.boot_k.sk, &w.boot_k.pk);
    let (arc1, sha1, content1) = pack_klp_archive(&w.d.join("pkg1"), &ko1, &sig1);
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join("web/example.org/auto-1.insula"), &arc1).unwrap();

    let ko_arch = elf_payload(12);
    let sig_arch = sign_klp_envelope("kernel", &kern_bid, 2, &ko_arch, &w.boot_k.sk, &w.boot_k.pk);
    let (arc2, sha2, content2) = pack_klp_archive(&w.d.join("pkg2"), &ko_arch, &sig_arch);
    fs::write(w.d.join("web/example.org/amd64-2.insula"), &arc2).unwrap();

    let ko_bid = elf_payload(13);
    let sig_bid = sign_klp_envelope("kernel", &other_bid, 3, &ko_bid, &w.boot_k.sk, &w.boot_k.pk);
    let (arc3, sha3, content3) = pack_klp_archive(&w.d.join("pkg3"), &ko_bid, &sig_bid);
    fs::write(w.d.join("web/example.org/wrong-bid-3.insula"), &arc3).unwrap();

    let e1 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.auto-1",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        1,
        &Sha256::digest(&ko1).into(),
        ko1.len() as u64,
        vec!["https://example.org/auto-1.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha1, arc1.len() as u64, &content1)
    .unwrap();
    let e2 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.amd64-2",
        "amd64",
        "kernel",
        &oc::hex(&kern_bid),
        2,
        &Sha256::digest(&ko_arch).into(),
        ko_arch.len() as u64,
        vec!["https://example.org/amd64-2.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha2, arc2.len() as u64, &content2)
    .unwrap();
    let e3 = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.wrong-bid-3",
        "aarch64",
        "kernel",
        &oc::hex(&other_bid),
        3,
        &Sha256::digest(&ko_bid).into(),
        ko_bid.len() as u64,
        vec!["https://example.org/wrong-bid-3.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha3, arc3.len() as u64, &content3)
    .unwrap();

    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[
        oc::klp_entry(e1, now()).unwrap(),
        oc::klp_entry(e2, now()).unwrap(),
        oc::klp_entry(e3, now()).unwrap(),
    ])
    .unwrap();
    log.sign_head(&w.cat_k.sk, now(), 14).unwrap();
    mirror_cat_to_web(&w);

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid);
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier::new();

    // First Tick auto-applies only the matching entry and posts exactly one Praeco notice.
    let t1 = w.daemon.handle_with_klp(0, Request::Tick, &applier, &host);
    assert!(
        matches!(t1, Response::Ticked { ref installed, waiting: 0 } if installed == &vec!["org.atrium.klp.auto-1 1".to_string()]),
        "{t1:?}"
    );
    assert_eq!(applier.applied.borrow().len(), 1);
    assert_eq!(w.daemon.klp_store().load().unwrap().min_epoch, 1);
    assert_eq!(
        praeco.received(),
        vec![(
            praeco::proto::urgency::NORMAL,
            "Updates".to_string(),
            "Kernel patch org.atrium.klp.auto-1 (epoch 1) applied live — no reboot needed.".to_string(),
        )]
    );

    // Second Tick is idempotent: no re-apply and zero duplicate Praeco notices.
    *host.min_epoch.borrow_mut() = 1;
    let t2 = w.daemon.handle_with_klp(0, Request::Tick, &applier, &host);
    assert!(
        matches!(t2, Response::Ticked { ref installed, waiting: 0 } if installed.is_empty()),
        "{t2:?}"
    );
    assert_eq!(applier.applied.borrow().len(), 1);
    assert_eq!(praeco.received().len(), 1);
}

#[test]
fn tick_posts_klp_error_notice_once_when_apply_fails() {
    let mut w = setup_world("tick-praeco-err");
    let praeco = FakePraeco::start(w.d.join("praecod.sock"));
    let sock = praeco.sock.clone();
    w.daemon.praeco = Some(Box::new(move || sock.clone()));

    let kern_bid = vec![0x77; 20];
    let ko = elf_payload(21);
    let sig = sign_klp_envelope("kernel", &kern_bid, 1, &ko, &w.boot_k.sk, &w.boot_k.pk);
    let (arc, sha, content) = pack_klp_archive(&w.d.join("pkg"), &ko, &sig);
    fs::create_dir_all(w.d.join("web/example.org")).unwrap();
    fs::write(w.d.join("web/example.org/fail-1.insula"), &arc).unwrap();

    let e = oc::boot::KlpCatalogEntry::sign_new(
        "org.atrium.klp.fail-1",
        "aarch64",
        "kernel",
        &oc::hex(&kern_bid),
        1,
        &Sha256::digest(&ko).into(),
        ko.len() as u64,
        vec!["https://example.org/fail-1.insula".into()],
        &w.boot_k.sk,
        &w.boot_k.pk,
    )
    .unwrap()
    .with_archive(&sha, arc.len() as u64, &content)
    .unwrap();

    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[oc::klp_entry(e, now()).unwrap()]).unwrap();
    log.sign_head(&w.cat_k.sk, now(), 14).unwrap();
    mirror_cat_to_web(&w);

    let mut targets = BTreeMap::new();
    targets.insert("kernel".into(), kern_bid);
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets,
    };
    let applier = RecordingApplier {
        applied: RefCell::new(Vec::new()),
        fail_with: Some("kldload failed".into()),
    };

    let t1 = w.daemon.handle_with_klp(0, Request::Tick, &applier, &host);
    assert!(matches!(t1, Response::Ticked { ref installed, waiting: 0 } if installed.is_empty()));
    assert_eq!(w.daemon.klp_store().load().unwrap().min_epoch, 0);
    assert_eq!(
        praeco.received(),
        vec![(
            praeco::proto::urgency::NORMAL,
            "Updates".to_string(),
            "Kernel live patch failed: kldload failed".to_string(),
        )]
    );

    // Repeat Tick with the same failure does not spam Praeco.
    let t2 = w.daemon.handle_with_klp(0, Request::Tick, &applier, &host);
    assert!(matches!(t2, Response::Ticked { ref installed, waiting: 0 } if installed.is_empty()));
    assert_eq!(praeco.received().len(), 1);
}

#[derive(Default)]
struct RecordingOsStager {
    calls: RefCell<Vec<String>>,
}

impl OsStager for RecordingOsStager {
    fn stage_os(&self, args: &OsStageArgs<'_>) -> Result<String, String> {
        self.calls.borrow_mut().push(format!(
            "{}|{}|{}",
            args.bundle_dir.display(),
            args.rootfs_chunks_dir
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            args.slot_b_root.unwrap_or("")
        ));
        Ok("staged A/B slot B".into())
    }
}

#[test]
fn stage_os_verifies_boot_key_and_dispatches_to_stager() {
    let mut w = setup_world("stage-os");
    let praeco = FakePraeco::start(w.d.join("praecod-os.sock"));
    let sock = praeco.sock.clone();
    w.daemon.praeco = Some(Box::new(move || sock.clone()));

    let bundle_dir = w.d.join("os-bundle");
    fs::create_dir_all(bundle_dir.join("boot/kernel")).unwrap();
    let kbytes = elf_payload(42);
    fs::write(bundle_dir.join("boot/kernel/kernel"), &kbytes).unwrap();
    let chunks_dir = w.d.join("chunks");
    fs::create_dir_all(&chunks_dir).unwrap();
    let fake_img = w.d.join("fake.img");
    fs::write(&fake_img, b"img").unwrap();

    let bm = oc::boot::BootManifest::new(
        "16.0-atrium-v2",
        vec![oc::boot::BootFile {
            path: "/boot/kernel/kernel".into(),
            sha256: Sha256::digest(&kbytes).into(),
        }],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let boot_signed = bm.sign(&w.boot_k.sk, &w.boot_k.pk).unwrap();
    let plat_signed = bm.sign(&w.plat_k.sk, &w.plat_k.pk).unwrap();
    let man_path = w.d.join("boot.manifest");
    let sig_boot_path = w.d.join("boot.manifest.sig");
    let sig_plat_path = w.d.join("boot-plat.manifest.sig");
    fs::write(&man_path, &boot_signed.raw).unwrap();
    fs::write(&sig_boot_path, boot_signed.sig_line()).unwrap();
    fs::write(&sig_plat_path, plat_signed.sig_line()).unwrap();

    let applier = RecordingApplier {
        applied: RefCell::new(Vec::new()),
        fail_with: None,
    };
    let host = MockHost {
        arch: "aarch64".into(),
        min_epoch: RefCell::new(0),
        targets: BTreeMap::new(),
    };
    let stager = RecordingOsStager::default();

    // 1. Non-root refused.
    let unpriv = w.daemon.handle_with_all(
        1001,
        Request::StageOs {
            bundle_dir: bundle_dir.display().to_string(),
            manifest: man_path.display().to_string(),
            sig: sig_boot_path.display().to_string(),
            rootfs_image: None,
            rootfs_chunks_dir: Some(chunks_dir.display().to_string()),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: None,
        },
        &applier,
        &host,
        &stager,
    );
    assert!(matches!(unpriv, Response::Error { .. }));
    assert!(stager.calls.borrow().is_empty());

    // 2. Non-boot key (platform key) refused before stager invocation.
    let wrong_key = w.daemon.handle_with_all(
        0,
        Request::StageOs {
            bundle_dir: bundle_dir.display().to_string(),
            manifest: man_path.display().to_string(),
            sig: sig_plat_path.display().to_string(),
            rootfs_image: None,
            rootfs_chunks_dir: Some(chunks_dir.display().to_string()),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: None,
        },
        &applier,
        &host,
        &stager,
    );
    assert!(matches!(wrong_key, Response::Error { .. }));
    assert!(stager.calls.borrow().is_empty());

    // 3. Reject both rootfs_image and rootfs_chunks_dir, and reject non-/dev root paths.
    let both = w.daemon.handle_with_all(
        0,
        Request::StageOs {
            bundle_dir: bundle_dir.display().to_string(),
            manifest: man_path.display().to_string(),
            sig: sig_boot_path.display().to_string(),
            rootfs_image: Some(fake_img.display().to_string()),
            rootfs_chunks_dir: Some(chunks_dir.display().to_string()),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: None,
        },
        &applier,
        &host,
        &stager,
    );
    assert!(matches!(both, Response::Error { .. }));
    let bad_dev = w.daemon.handle_with_all(
        0,
        Request::StageOs {
            bundle_dir: bundle_dir.display().to_string(),
            manifest: man_path.display().to_string(),
            sig: sig_boot_path.display().to_string(),
            rootfs_image: None,
            rootfs_chunks_dir: Some(chunks_dir.display().to_string()),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: None,
            rootfs_seed: None,
            slot_a_root: Some("/tmp/not-a-dev".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: None,
        },
        &applier,
        &host,
        &stager,
    );
    assert!(matches!(bad_dev, Response::Error { .. }));
    assert!(stager.calls.borrow().is_empty());

    // 4. Valid boot-key-signed manifest with chunks dispatches and notifies Praeco.
    let ok = w.daemon.handle_with_all(
        0,
        Request::StageOs {
            bundle_dir: bundle_dir.display().to_string(),
            manifest: man_path.display().to_string(),
            sig: sig_boot_path.display().to_string(),
            rootfs_image: None,
            rootfs_chunks_dir: Some(chunks_dir.display().to_string()),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: Some("lockstep v2 chunks".into()),
        },
        &applier,
        &host,
        &stager,
    );
    assert!(matches!(
        ok,
        Response::OsStaged { ref release, .. } if release == "16.0-atrium-v2"
    ));
    assert_eq!(stager.calls.borrow().len(), 1);
    assert_eq!(
        praeco.received(),
        vec![(
            praeco::proto::urgency::NORMAL,
            "Updates".to_string(),
            "OS update 16.0-atrium-v2 staged in inactive A/B slot — restart to try it.".to_string(),
        )]
    );
}
