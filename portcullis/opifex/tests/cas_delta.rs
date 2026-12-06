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

fn sum_fetched_wire_bytes(log_path: &Path, web_dir: &Path) -> (usize, usize, u64, Vec<String>) {
    let text = fs::read_to_string(log_path).unwrap_or_default();
    let mut urls = Vec::new();
    let mut batch_calls = 0usize;
    let mut bytes = 0u64;
    let mut record_url = |u: &str| {
        urls.push(u.to_string());
        if let Some(rest) = u.strip_prefix("https://") {
            let p = web_dir.join(rest);
            if let Ok(m) = fs::metadata(&p) {
                bytes = bytes.saturating_add(m.len());
            }
        }
    };
    for line in text.lines().filter(|l| !l.is_empty()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(u) = v
                .get("get")
                .and_then(|g| g.get("url"))
                .and_then(|x| x.as_str())
            {
                record_url(u);
            } else if let Some(items) = v
                .get("get_batch")
                .and_then(|b| b.get("items"))
                .and_then(|x| x.as_array())
            {
                batch_calls += 1;
                for it in items {
                    if let Some(u) = it.get("url").and_then(|x| x.as_str()) {
                        record_url(u);
                    }
                }
            }
        }
    }
    (urls.len(), batch_calls, bytes, urls)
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
    let (_, batches2, fetched2, urls2) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        batches2 >= 1 && fetched2 > 0 && fetched2 < size2 / 5,
        "2.0.0 fetched {fetched2} B (batches={batches2}) vs full {size2} B, urls={urls2:?}"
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
    let (_, batches3, fetched3, urls3) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        batches3 >= 1 && fetched3 > 0 && fetched3 < size3 / 5,
        "3.0.0 (installed-tree seed only) fetched {fetched3} B (batches={batches3}) vs full {size3} B, urls={urls3:?}"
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
    let (_, batches_os, fetched_bytes, urls) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        batches_os >= 1 && fetched_bytes > 0 && fetched_bytes < (v2.len() as u64) / 4,
        "OS CAS delta fetched {fetched_bytes} B (batches={batches_os}) vs {} B",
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

#[test]
fn stage_os_retries_automatically_on_live_slot_mutation() {
    struct MutatingSlotStager {
        attempts: std::cell::Cell<usize>,
        missing_seed_hash: String,
    }
    impl OsStager for MutatingSlotStager {
        fn stage_os(&self, args: &OsStageArgs<'_>) -> Result<String, String> {
            let cur = self.attempts.get() + 1;
            self.attempts.set(cur);
            let store = args.rootfs_cas_store.unwrap();
            let sha_bytes = oc::unhex32_lower(&self.missing_seed_hash).unwrap();
            let rel = oc::cas::CasIndex::chunk_rel_path(&sha_bytes, oc::cas::ChunkEncoding::Deflate);
            if cur == 1 {
                assert!(!store.join(&rel).exists());
                return Err(format!(
                    "{}{} (seed corrupted mid-stage)",
                    oc::cas::CAS_SEED_CHUNK_MISSING_PREFIX,
                    self.missing_seed_hash
                ));
            }
            assert!(store.join(&rel).is_file(), "retry should have fetched {}", rel);
            Ok("staged after live seed retry".into())
        }
    }

    let w = setup_world("stage-os-retry");
    let v1 = pseudo_random(512 * 1024, 0x1234_5678_9abc_def0);
    let mut v2 = v1.clone();
    v2[400 * 1024..416 * 1024].copy_from_slice(&pseudo_random(16 * 1024, 0x0fed_cba9));
    let seed_path = w.d.join("slot-a.img");
    fs::write(&seed_path, &v1).unwrap();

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

    // Pick chunk[0], which is shared identically with `v1` seed!
    let shared_chunk_hex = oc::hex(&cas_idx.chunks[0].sha256);

    let bundle = w.d.join("os-bundle");
    fs::create_dir_all(bundle.join("boot/kernel")).unwrap();
    let kbytes = elf(10);
    fs::write(bundle.join("boot/kernel/kernel"), &kbytes).unwrap();
    let v2_sha = oc::hex(&Sha256::digest(&v2));
    let rm_txt = format!(
        "atrium-rootfs-manifest/1\nrelease 16.0-cas-retry\nfstype tessera\nsha256 {v2_sha}\nsize {}\nmount_options rw\ncas_index_sha256 {cas_sha}\ncas_index_size {}\n",
        v2.len(),
        cas_txt.len()
    );
    fs::write(bundle.join("boot/kernel/rootfs.manifest"), rm_txt.as_bytes()).unwrap();
    let bm = oc::boot::BootManifest::new(
        "16.0-cas-retry",
        vec![
            oc::boot::BootFile { path: "/boot/kernel/kernel".into(), sha256: Sha256::digest(&kbytes).into() },
            oc::boot::BootFile { path: "/boot/kernel/rootfs.manifest".into(), sha256: Sha256::digest(rm_txt.as_bytes()).into() },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = bm.sign(&w.boot.sk, &w.boot.pk).unwrap();
    let man_p = w.d.join("boot.manifest");
    let sig_p = w.d.join("boot.manifest.sig");
    fs::write(&man_p, &signed.raw).unwrap();
    fs::write(&sig_p, signed.sig_line()).unwrap();

    let stager = MutatingSlotStager {
        attempts: std::cell::Cell::new(0),
        missing_seed_hash: shared_chunk_hex,
    };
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
            reason: None,
        },
        &DummyKlp,
        &DummyHost,
        &stager,
    );
    assert_eq!(stager.attempts.get(), 2);
    assert!(
        matches!(resp, Response::OsStaged { ref summary, .. } if summary.contains("live_seed_retries=1")),
        "resp={resp:?}"
    );

    // Negative control: unindexed missing seed hash in error is refused immediately (1 attempt only).
    let bogus = MutatingSlotStager {
        attempts: std::cell::Cell::new(0),
        missing_seed_hash: "f".repeat(64),
    };
    let err_resp = w.daemon.handle_with_all(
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
            reason: None,
        },
        &DummyKlp,
        &DummyHost,
        &bogus,
    );
    assert_eq!(bogus.attempts.get(), 1);
    assert!(matches!(err_resp, Response::Error { ref message } if message.contains("unindexed seed chunk retry refused")), "err_resp={err_resp:?}");

    let _ = fs::remove_dir_all(&w.d);
}

#[test]
fn os_catalog_list_tick_and_apply_with_cas_delta() {
    struct RunningOsHost {
        release: Option<String>,
    }
    impl KlpHost for RunningOsHost {
        fn arch(&self) -> &str {
            portcullis_toml::layer::host_arch()
        }
        fn min_epoch(&self) -> Result<u64, String> {
            Ok(0)
        }
        fn target_build_id(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
        fn running_os_release(&self) -> Option<String> {
            self.release.clone()
        }
    }

    let w = setup_world("os-catalog-cas");

    // Create a 2 MiB synthetic rootfs image where chunks are valid FastCDC blocks and
    // compress cleanly so wire bytes via get_batch stay well under the image size.
    let mut v2 = vec![0x41u8; 2 * 1024 * 1024];
    v2[1024 * 1024..1024 * 1024 + 4096]
        .copy_from_slice(&pseudo_random(4096, 0xface_b00c_1234_5678));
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

    // Build signed OS bundle (content.index + boot.manifest indexed files) and pack .os.insula.
    let bundle = w.d.join("os-v2-bundle");
    fs::create_dir_all(bundle.join("boot/kernel")).unwrap();
    let kbytes = elf(11);
    fs::write(bundle.join("boot/kernel/kernel"), &kbytes).unwrap();
    let v2_sha = oc::hex(&Sha256::digest(&v2));
    let rm_txt = format!(
        "atrium-rootfs-manifest/1\nrelease 16.0-atrium-v2\nfstype tessera\nsha256 {v2_sha}\nsize {}\nmount_options rw\ncas_index_sha256 {cas_sha}\ncas_index_size {}\n",
        v2.len(),
        cas_txt.len()
    );
    fs::write(bundle.join("boot/kernel/rootfs.manifest"), rm_txt.as_bytes()).unwrap();
    let idx_entries = opifex::content::index_tree(&bundle).unwrap();
    fs::write(
        bundle.join(opifex::content::CONTENT_INDEX),
        opifex::content::index_text(&idx_entries),
    )
    .unwrap();
    let archive_bytes = opifex::archive::pack(&bundle).unwrap();
    let archive_sha = oc::hex(&Sha256::digest(&archive_bytes));
    let arc_dst = w.d.join("web/example.org/os-16.0-atrium-v2.insula");
    fs::create_dir_all(arc_dst.parent().unwrap()).unwrap();
    fs::write(&arc_dst, &archive_bytes).unwrap();

    let bm = oc::boot::BootManifest::new(
        "16.0-atrium-v2",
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

    // Negative control: OS catalog entry signed with platform key must be refused.
    let root = oc::Root::parse(&fs::read_to_string(&w.daemon.root_toml).unwrap()).unwrap();
    let plat_signed = bm.sign(&w.plat.sk, &w.plat.pk).unwrap();
    let forged_os = oc::boot::OsCatalogEntry {
        kind: oc::boot::OS_KIND.into(),
        id: "atrium-os".into(),
        release: "16.0-atrium-v2".into(),
        arch: portcullis_toml::layer::host_arch().into(),
        boot_manifest_sig: plat_signed.sig_line(),
        boot_manifest: plat_signed.raw,
        bundle_archive_sha256: archive_sha.clone(),
        bundle_archive_size: archive_bytes.len() as u64,
        bundle_urls: vec!["https://example.org/os-16.0-atrium-v2.insula".into()],
        rootfs_cas_index_sha256: cas_sha.clone(),
        rootfs_cas_index_size: cas_txt.len() as u64,
        rootfs_cas_urls: vec!["https://cas.example.org/os".into()],
        publisher: String::new(),
    };
    assert!(forged_os.verify_with_root(&root).is_err());

    // Valid boot-key signed OS catalog entry.
    let boot_signed = bm.sign(&w.boot.sk, &w.boot.pk).unwrap();
    let os_cat = oc::boot::OsCatalogEntry {
        kind: oc::boot::OS_KIND.into(),
        id: "atrium-os".into(),
        release: "16.0-atrium-v2".into(),
        arch: portcullis_toml::layer::host_arch().into(),
        boot_manifest_sig: boot_signed.sig_line(),
        boot_manifest: boot_signed.raw,
        bundle_archive_sha256: archive_sha,
        bundle_archive_size: archive_bytes.len() as u64,
        bundle_urls: vec!["https://example.org/os-16.0-atrium-v2.insula".into()],
        rootfs_cas_index_sha256: cas_sha,
        rootfs_cas_index_size: cas_txt.len() as u64,
        rootfs_cas_urls: vec!["https://cas.example.org/os".into()],
        publisher: String::new(),
    };
    os_cat.verify_with_root(&root).unwrap();

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let log = oc::Log::open(&w.d.join("cat"));
    log.append(&[oc::os_entry(os_cat, ts).unwrap()]).unwrap();
    log.sign_head(&w.cat.sk, ts, 14).unwrap();

    assert!(matches!(
        w.daemon.handle(
            0,
            Request::Sync {
                from: w.d.join("cat").display().to_string(),
            },
        ),
        Response::Synced { .. }
    ));

    let v1_host = RunningOsHost {
        release: Some("16.0-atrium-v1".into()),
    };
    let (updates, running) = w.daemon.os_updates_with(&v1_host).unwrap();
    assert_eq!(running, "16.0-atrium-v1");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].release, "16.0-atrium-v2");
    assert_eq!(updates[0].status, "available");
    assert!(updates[0].has_cas_delta);

    let v2_host = RunningOsHost {
        release: Some("16.0-atrium-v2".into()),
    };
    let (same_updates, _) = w.daemon.os_updates_with(&v2_host).unwrap();
    assert_eq!(same_updates.len(), 1);
    assert_eq!(same_updates[0].status, "current");

    // Negative control: unknown running release marks status "unknown" and refuses auto-stage.
    let unknown_host = RunningOsHost { release: None };
    let (unk_updates, unk_running) = w.daemon.os_updates_with(&unknown_host).unwrap();
    assert_eq!(unk_running, "");
    assert_eq!(unk_updates[0].status, "unknown");
    let stager = RecordingOsStager::default();
    let t_unk = w
        .daemon
        .tick_with_all(false, &DummyKlp, &unknown_host, &stager, true)
        .unwrap();
    assert!(matches!(t_unk, Response::Ticked { ref installed, .. } if installed.is_empty()));
    assert_eq!(stager.seen_stores.borrow().len(), 0);

    // 1. Tick without auto-stage discovers the release and records the notice without staging.
    let t1 = w
        .daemon
        .tick_with_all(false, &DummyKlp, &v1_host, &stager, false)
        .unwrap();
    assert!(matches!(t1, Response::Ticked { ref installed, .. } if installed.is_empty()));
    assert!(
        w.daemon
            .prefs()
            .load()
            .announced
            .contains(&"os-avail 16.0-atrium-v2".to_string())
    );
    assert_eq!(stager.seen_stores.borrow().len(), 0);

    // 2. Tick with auto_stage_os = true automatically stages via CAS delta using get_batch.
    let t2 = w
        .daemon
        .tick_with_all(false, &DummyKlp, &v1_host, &stager, true)
        .unwrap();
    assert!(
        matches!(t2, Response::Ticked { ref installed, .. } if installed.iter().any(|s| s == "os 16.0-atrium-v2")),
        "t2={t2:?}"
    );
    assert!(
        w.daemon
            .prefs()
            .load()
            .announced
            .contains(&"os-staged 16.0-atrium-v2".to_string())
    );
    assert_eq!(stager.seen_stores.borrow().len(), 1);
    let (_, batches_tick, wire_tick, _) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(
        batches_tick >= 1 && wire_tick > 0 && wire_tick < (v2.len() as u64) / 2,
        "tick auto-stage wire={wire_tick} B batches={batches_tick}"
    );

    // 3. Explicit Request::OsApply / apply_os_with stages on demand via get_batch.
    let _ = fs::write(&w.fetch_log, b"");
    let apply_resp = w
        .daemon
        .apply_os_with(Some("16.0-atrium-v2"), None, None, &v1_host, &stager)
        .unwrap();
    assert!(
        matches!(apply_resp, Response::OsStaged { ref release, .. } if release == "16.0-atrium-v2"),
        "apply_resp={apply_resp:?}"
    );
    let (_, batches_apply, wire_apply, _) = sum_fetched_wire_bytes(&w.fetch_log, &w.d.join("web"));
    assert!(batches_apply >= 1 && wire_apply < (v2.len() as u64) / 2);

    let _ = fs::remove_dir_all(&w.d);
}
