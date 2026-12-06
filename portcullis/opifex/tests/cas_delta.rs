//! Integration tests for Opifex CAS differential downloads (both apps and OS rootfs).

use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use opifex::daemon::{Daemon, KlpApplier, KlpHost, OsStageArgs, OsStager};
use opifex::proto::{Request, Response};
use opifex_catalog as oc;
use sha2::{Digest, Sha256};

const ID: &str = "org.atrium.deltatest";

struct K {
    sk: String,
    pk: String,
}

fn key(s: u8) -> K {
    let (sk, pk) = portcullis_sig::new_key([s; 32]).unwrap();
    K { sk, pk }
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opifex-cas-delta-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn elf(tag: u8) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01".to_vec();
    b.resize(64, 0);
    b.push(tag);
    b
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    let mut out = vec![0u8; len];
    for b in &mut out {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = (s >> 16) as u8;
    }
    out
}

fn make_logged_fetcher(dir: &Path, fetcher_bin: &str, web_dir: &Path, log_path: &Path) -> Vec<String> {
    let wrapper = dir.join("logged-fetch.sh");
    let script = format!(
        "#!/bin/sh\ntee -a \"{}\" | exec \"{}\" --dir \"{}\"\n",
        log_path.display(),
        fetcher_bin,
        web_dir.display()
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    vec![wrapper.display().to_string()]
}

fn sum_fetched_wire_bytes(log_path: &Path, web_dir: &Path) -> (usize, u64, Vec<String>) {
    let text = fs::read_to_string(log_path).unwrap_or_default();
    let mut urls = Vec::new();
    let mut bytes = 0u64;
    for line in text.lines().filter(|l| !l.is_empty()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(u) = v
                .get("get")
                .and_then(|g| g.get("url"))
                .and_then(|x| x.as_str())
            {
                urls.push(u.to_string());
                if let Some(rest) = u.strip_prefix("https://") {
                    let p = web_dir.join(rest);
                    if let Ok(m) = fs::metadata(&p) {
                        bytes = bytes.saturating_add(m.len());
                    }
                }
            }
        }
    }
    (urls.len(), bytes, urls)
}

struct World {
    d: PathBuf,
    plat: K,
    cat: K,
    boot: K,
    fetch_log: PathBuf,
    daemon: Daemon,
}

fn setup_world(tag: &str) -> World {
    let d = tmp(tag);
    let (r1, r2, cat, plat, boot) = (key(1), key(2), key(3), key(4), key(5));
    let root_text = format!(
        "schema = \"{}\"\nname = \"Atrium\"\nversion = 1\nexpires = 4000000000\nthreshold = 1\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"root\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"catalog\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\", \"font\", \"layer\", \"driver\", \"firmware\", \"runtime\"]\n\n\
         [[key]]\npem = \"\"\"{}\"\"\"\nroles = [\"boot\"]\n",
        oc::ROOT_SCHEMA, r1.pk, r2.pk, cat.pk, plat.pk, boot.pk
    );
    fs::create_dir_all(d.join("cat")).unwrap();
    fs::write(d.join("cat/root.toml"), &root_text).unwrap();
    fs::write(
        d.join("cat/root.toml.sig"),
        oc::sign_root(&root_text, &r1.sk, &r1.pk).unwrap(),
    )
    .unwrap();
    fs::write(d.join("root.toml"), &root_text).unwrap();

    let web = d.join("web");
    fs::create_dir_all(&web).unwrap();
    let fetch_log = d.join("fetch-asks.jsonl");
    let fetch_cmd = make_logged_fetcher(&d, env!("CARGO_BIN_EXE_opifex-fetch"), &web, &fetch_log);

    let daemon = Daemon {
        root: d.join("root"),
        state: d.join("state"),
        root_toml: d.join("root.toml"),
        check_bin: PathBuf::from(env!("CARGO_BIN_EXE_opifex-check")),
        sandbox: false,
        worker_uid: 0,
        sheet_uid: Some(65042),
        trust: portcullis_trust::Trust::new(d.join("pubs"), true),
        require_content: true,
        lock: Mutex::new(()),
        fetch_cmd: fetch_cmd.clone(),
        fetch_any_cmd: fetch_cmd,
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
        plat,
        cat,
        boot,
        fetch_log,
        daemon,
    }
}

fn publish_cas_app(
    w: &World,
    version: &str,
    elf_tag: u8,
    shared_asset: &[u8],
    provide_full_url: bool,
) -> (String, u64, oc::cas::CasIndex) {
    let b = w.d.join(format!("pkg-{version}"));
    let _ = fs::remove_dir_all(&b);
    fs::create_dir_all(b.join("bin")).unwrap();
    fs::create_dir_all(b.join("share/assets")).unwrap();
    fs::write(b.join("bin/hello"), elf(elf_tag)).unwrap();
    fs::write(b.join("share/assets/data.bin"), shared_asset).unwrap();
    fs::write(
        b.join("atrium.toml"),
        format!(
            "[app]\nid = \"{ID}\"\nname = \"DeltaTest\"\nversion = \"{version}\"\nentry = \"bin/hello\"\ndescription = \"CAS delta app\"\n"
        ),
    )
    .unwrap();
    opifex::app::pack(&b, Some(&w.plat.sk)).unwrap();

    let archive = opifex::archive::pack(&b).unwrap();
    let archive_sha = oc::hex(&Sha256::digest(&archive));
    let archive_size = archive.len() as u64;

    if provide_full_url {
        let full_dst = w.d.join(format!("web/example.org/{version}.insula"));
        fs::create_dir_all(full_dst.parent().unwrap()).unwrap();
        fs::write(&full_dst, &archive).unwrap();
    }

    let cas_root = w.d.join("web/cas.example.org/pkgs");
    let (cas_index, _) = oc::cas::chunk_stream_to_store(
        std::io::Cursor::new(&archive),
        &cas_root,
        oc::cas::FastCdcParams::default(),
        oc::cas::ChunkEncoding::Deflate,
        32 * 1024 * 1024,
    )
    .unwrap();
    let canon = cas_index.to_canonical_string();
    let idx_sha = oc::hex(&Sha256::digest(canon.as_bytes()));
    let idx_dst = cas_root.join(oc::cas::CasIndex::index_rel_path(&idx_sha).unwrap());
    fs::create_dir_all(idx_dst.parent().unwrap()).unwrap();
    fs::write(&idx_dst, canon.as_bytes()).unwrap();

    let mut e = oc::release_entry(
        &b,
        portcullis_toml::layer::host_arch(),
        &archive_sha,
        archive_size,
        vec![format!("https://example.org/{version}.insula")],
        &w.plat.pk,
        1_800_000_000 + elf_tag as u64,
    )
    .unwrap();
    if let Some(rel) = e.release.as_mut() {
        rel.cas_index_sha256 = idx_sha;
        rel.cas_index_size = canon.len() as u64;
        rel.cas_urls = vec!["https://cas.example.org/pkgs".into()];
    }
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[e]).unwrap();
    log.sign_head(
        &w.cat.sk,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        14,
    )
    .unwrap();

    (archive_sha, archive_size, cas_index)
}

#[test]
fn app_cas_delta_upgrade_from_dl_and_installed_tree_seeds() {
    let w = setup_world("app-upgrade");
    let big_asset = pseudo_random(2 * 1024 * 1024, 0x9988_7766_5544_3322);

    // 1. Publish and install 1.0.0 via catalog.
    let (_sha1, _, _) = publish_cas_app(&w, "1.0.0", 1, &big_asset, true);
    assert!(matches!(
        w.daemon.handle(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string(),
            },
        ),
        Response::Synced { .. }
    ));
    assert_eq!(
        w.daemon.handle(0, Request::Install { id: ID.into() }),
        Response::Done {
            id: ID.into(),
            version: "1.0.0".into(),
        }
    );

    // 2. Publish 2.0.0 (CAS only, NO full fallback archive!) and upgrade using `dl/` + installed seeds.
    let (_sha2, size2, _idx2) = publish_cas_app(&w, "2.0.0", 2, &big_asset, false);
    assert!(matches!(
        w.daemon.handle(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string(),
            },
        ),
        Response::Synced { .. }
    ));
    let _ = fs::remove_file(&w.fetch_log);
    assert_eq!(
        w.daemon.handle(0, Request::Install { id: ID.into() }),
        Response::Done {
            id: ID.into(),
            version: "2.0.0".into(),
        }
    );
    let (_, fetched2, urls2) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        fetched2 > 0 && fetched2 < size2 / 5,
        "2.0.0 fetched {fetched2} B vs full {size2} B, urls={urls2:?}"
    );
    assert_eq!(
        fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(),
        elf(2)
    );

    // 3. Delete dl/ and cas/ cache completely so ONLY installed `apps/<id>/share/assets/data.bin` remains as seed,
    //    then publish and install 3.0.0 (CAS only)!
    let _ = fs::remove_dir_all(w.daemon.downloads());
    let _ = fs::remove_dir_all(w.daemon.cas_cache());
    let (_sha3, size3, _idx3) = publish_cas_app(&w, "3.0.0", 3, &big_asset, false);
    assert!(matches!(
        w.daemon.handle(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string(),
            },
        ),
        Response::Synced { .. }
    ));
    let _ = fs::remove_file(&w.fetch_log);
    assert_eq!(
        w.daemon.handle(0, Request::Install { id: ID.into() }),
        Response::Done {
            id: ID.into(),
            version: "3.0.0".into(),
        }
    );
    let (_, fetched3, urls3) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        fetched3 > 0 && fetched3 < size3 / 5,
        "3.0.0 (installed-tree seed only) fetched {fetched3} B vs full {size3} B, urls={urls3:?}"
    );
    assert_eq!(
        fs::read(w.daemon.root.join("apps").join(ID).join("bin/hello")).unwrap(),
        elf(3)
    );
    let _ = fs::remove_dir_all(&w.d);
}

#[test]
fn tampered_cas_chunk_is_rejected_and_falls_back_or_fails_closed() {
    let w = setup_world("tamper");
    let big_asset = pseudo_random(1024 * 1024, 0x1122_3344_5566_7788);
    let (_sha1, _sz1, idx1) = publish_cas_app(&w, "1.0.0", 1, &big_asset, false);

    assert!(matches!(
        w.daemon.handle(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string(),
            },
        ),
        Response::Synced { .. }
    ));

    // Tamper 1 byte in chunk 0 in CAS mirror; no full fallback file exists yet -> fail closed!
    let cas_root = w.d.join("web/cas.example.org/pkgs");
    let ch0 = &idx1.chunks[0];
    let c0_path = cas_root.join(oc::cas::CasIndex::chunk_rel_path(&ch0.sha256, idx1.encoding));
    let mut wire = fs::read(&c0_path).unwrap();
    let mid = wire.len() / 2;
    wire[mid] ^= 0xff;
    fs::write(&c0_path, &wire).unwrap();

    let err_res = w.daemon.handle(0, Request::Install { id: ID.into() });
    assert!(matches!(err_res, Response::Error { ref message } if message.contains("download failed")), "{err_res:?}");

    // Now publish the valid full fallback archive at `https://example.org/1.0.0.insula`:
    // CAS tamper rejects the bad CAS mirror cleanly and falls back to full verified archive!
    let b1 = w.d.join("pkg-1.0.0");
    let full_bytes = opifex::archive::pack(&b1).unwrap();
    let full_dst = w.d.join("web/example.org/1.0.0.insula");
    fs::create_dir_all(full_dst.parent().unwrap()).unwrap();
    fs::write(&full_dst, &full_bytes).unwrap();
    let ok_res = w.daemon.handle(0, Request::Install { id: ID.into() });
    assert_eq!(
        ok_res,
        Response::Done {
            id: ID.into(),
            version: "1.0.0".into(),
        }
    );
    let _ = fs::remove_dir_all(&w.d);
}

#[derive(Default)]
struct RecordingOsStager {
    seen_stores: RefCell<Vec<(PathBuf, usize)>>,
}

impl OsStager for RecordingOsStager {
    fn stage_os(&self, args: &OsStageArgs<'_>) -> Result<String, String> {
        let store = args.rootfs_cas_store.expect("rootfs_cas_store missing");
        let idx = args.rootfs_cas_index.expect("rootfs_cas_index missing");
        assert!(idx.is_file());
        assert!(store.is_dir());
        let mut count = 0usize;
        for top in fs::read_dir(store.join("chunks")).into_iter().flatten().flatten() {
            for sub in fs::read_dir(top.path()).into_iter().flatten().flatten() {
                count += fs::read_dir(sub.path()).into_iter().flatten().count();
            }
        }
        self.seen_stores.borrow_mut().push((store.to_path_buf(), count));
        Ok("staged slot B from CAS".into())
    }
}

struct DummyKlp;
impl KlpApplier for DummyKlp {
    fn apply_klp(&self, _: &Path, _: &Path, _: &oc::boot::KlpCatalogEntry) -> Result<(), String> {
        Ok(())
    }
}
struct DummyHost;
impl KlpHost for DummyHost {
    fn arch(&self) -> &str { "aarch64" }
    fn min_epoch(&self) -> Result<u64, String> { Ok(0) }
    fn target_build_id(&self, _: &str) -> Result<Option<Vec<u8>>, String> { Ok(None) }
}

#[test]
fn stage_os_with_cas_url_fetches_only_delta_chunks() {
    let w = setup_world("stage-os-cas");

    let mut v1 = pseudo_random(2 * 1024 * 1024, 0xaaaa_bbbb_cccc_dddd);
    let mut v2 = v1.clone();
    v2[1_024 * 1024..1_040 * 1024].copy_from_slice(&pseudo_random(16 * 1024, 0x1111_2222));
    let seed_path = w.d.join("slot-a.img");
    fs::write(&seed_path, &v1).unwrap();
    let _ = &mut v1;

    let cas_root = w.d.join("web/cas.example.org/os");
    let (cas_idx, _) = oc::cas::chunk_stream_to_store(
        std::io::Cursor::new(&v2),
        &cas_root,
        oc::cas::FastCdcParams::default(),
        oc::cas::ChunkEncoding::Deflate,
        16 * 1024 * 1024,
    )
    .unwrap();
    let cas_txt = cas_idx.to_canonical_string();
    let cas_sha = oc::hex(&Sha256::digest(cas_txt.as_bytes()));
    let idx_dst = cas_root.join(oc::cas::CasIndex::index_rel_path(&cas_sha).unwrap());
    fs::create_dir_all(idx_dst.parent().unwrap()).unwrap();
    fs::write(&idx_dst, cas_txt.as_bytes()).unwrap();

    let bundle = w.d.join("os-bundle");
    fs::create_dir_all(bundle.join("boot/kernel")).unwrap();
    let kbytes = elf(9);
    fs::write(bundle.join("boot/kernel/kernel"), &kbytes).unwrap();
    let v2_sha = oc::hex(&Sha256::digest(&v2));
    let rm_txt = format!(
        "atrium-rootfs-manifest/1\nrelease 16.0-cas-v2\nfstype tessera\nsha256 {v2_sha}\nsize {}\nmount_options rw\ncas_index_sha256 {cas_sha}\ncas_index_size {}\n",
        v2.len(),
        cas_txt.len()
    );
    fs::write(bundle.join("boot/kernel/rootfs.manifest"), rm_txt.as_bytes()).unwrap();

    let bm = oc::boot::BootManifest::new(
        "16.0-cas-v2",
        vec![
            oc::boot::BootFile {
                path: "/boot/kernel/kernel".into(),
                sha256: Sha256::digest(&kbytes).into(),
            },
            oc::boot::BootFile {
                path: "/boot/kernel/rootfs.manifest".into(),
                sha256: Sha256::digest(rm_txt.as_bytes()).into(),
            },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = bm.sign(&w.boot.sk, &w.boot.pk).unwrap();
    let man_p = w.d.join("boot.manifest");
    let sig_p = w.d.join("boot.manifest.sig");
    fs::write(&man_p, &signed.raw).unwrap();
    fs::write(&sig_p, signed.sig_line()).unwrap();

    let stager = RecordingOsStager::default();
    let resp = w.daemon.handle_with_all(
        0,
        Request::StageOs {
            bundle_dir: bundle.display().to_string(),
            manifest: man_p.display().to_string(),
            sig: sig_p.display().to_string(),
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_cas_url: Some("https://cas.example.org/os".into()),
            rootfs_seed: Some(seed_path.display().to_string()),
            slot_a_root: Some("/dev/gpt/atrium-root-a".into()),
            slot_b_root: Some("/dev/gpt/atrium-root-b".into()),
            reason: Some("cas os delta".into()),
        },
        &DummyKlp,
        &DummyHost,
        &stager,
    );
    assert!(
        matches!(resp, Response::OsStaged { ref release, .. } if release == "16.0-cas-v2"),
        "resp={resp:?}"
    );
    let (_, fetched_bytes, urls) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        fetched_bytes > 0 && fetched_bytes < (v2.len() as u64) / 4,
        "OS CAS delta fetched {fetched_bytes} B vs {} B",
        v2.len()
    );
    let unique_chunks_count: HashSet<[u8; 32]> = cas_idx.unique_hashes();
    let seen = stager.seen_stores.borrow();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1 > 0 && seen[0].1 < unique_chunks_count.len(), "urls={urls:?}");
    // RAII CasStageGuard cleaned up the temporary staging dir cleanly after stage_os returned.
    assert!(!seen[0].0.exists());

    let _ = fs::remove_dir_all(&w.d);
}
