use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread;

use atrium_ksig::{
    encode_envelope, encode_header, signing_digest_for_header, BootKey, SigKind, ENVELOPE_SIZE,
    HEADER_SIGNED_END,
};
use atrium_liveupd::collect_live_update_status;
use atrium_liveupd::klp_driver::{
    list_klp_receipts_bounded, verify_and_record_klp_receipt, KlpBackend, KlpCoordinator, KlpError,
    KlpStatusSnapshot,
};
use atrium_liveupd::kmod_hotswap::{
    DrainOps, HotSwapError, HotSwapOutcome, HotSwapPhase, KmodHotSwapOrchestrator, KmodOps,
    KmodPolicy, KmodPolicyRegistry, PolicyDrainOps, SwapRequest, SysctlOps, PRESERVE_CRTC_SYSCTL,
};
use atrium_liveupd::service_reload::{
    reload_service_via_socket, ServiceReloadError, MAX_FRAME_BYTES,
};
use atrium_liveupd::sig::{
    cleanup_staged_tx, companion_sig_path, derive_spki_key_id, extract_elf_build_id,
    parse_root_toml_boot_keys, parse_spki_pem_keys, sha256_bytes, stage_verified_kmod,
};
use atrium_liveupd::status::{
    read_status_snapshot_bounded, read_status_socket_bounded, serve_status_socket,
    write_status_snapshot, ActivePatchStatus, HotswappedKmodStatus, LiveUpdateStatus,
    OrchestratorState, MAX_ACTIVE_PATCHES, MAX_STATUS_BYTES, STATUS_SCHEMA_VERSION,
};
use opifex_catalog::{boot::KlpCatalogEntry, Root};
use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use sha2::{Digest, Sha256};

/// Build a minimal valid ELF64 little-endian shared object carrying a
/// `.note.gnu.build-id` section so `object::File::parse` extracts `build_id`.
fn make_minimal_elf_with_build_id(build_id: &[u8], tag: u8) -> Vec<u8> {
    assert!(build_id.len() == 20 || build_id.len() == 32);

    // .shstrtab: "\0.shstrtab\0.note.gnu.build-id\0.text\0"
    let shstrtab: Vec<u8> = b"\0.shstrtab\0.note.gnu.build-id\0.text\0".to_vec();
    let shstr_off_shstrtab = 1u32;
    let shstr_off_note = 11u32;
    let shstr_off_text = 30u32;

    // ELF note: namesz=4 ("GNU\0"), descsz=build_id.len(), type=3 (NT_GNU_BUILD_ID)
    let mut note = Vec::new();
    note.extend_from_slice(&4u32.to_le_bytes());
    note.extend_from_slice(&(build_id.len() as u32).to_le_bytes());
    note.extend_from_slice(&3u32.to_le_bytes());
    note.extend_from_slice(b"GNU\0");
    note.extend_from_slice(build_id);

    let text = vec![0xc3, tag, 0x90, 0x90];

    let ehdr_size = 64usize;
    let note_off = ehdr_size;
    let text_off = note_off + note.len();
    let shstr_off = text_off + text.len();
    let shdr_off = (shstr_off + shstrtab.len() + 7) & !7;

    let mut out = vec![0u8; shdr_off + 4 * 64];
    // e_ident
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[7] = 9; // ELFOSABI_FREEBSD
    // e_type = ET_DYN (3), e_machine = EM_AARCH64 (183), e_version = 1
    out[16..18].copy_from_slice(&3u16.to_le_bytes());
    out[18..20].copy_from_slice(&183u16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    // e_shoff
    out[40..48].copy_from_slice(&(shdr_off as u64).to_le_bytes());
    // e_ehsize=64, e_shentsize=64, e_shnum=4, e_shstrndx=1
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[58..60].copy_from_slice(&64u16.to_le_bytes());
    out[60..62].copy_from_slice(&4u16.to_le_bytes());
    out[62..64].copy_from_slice(&1u16.to_le_bytes());

    out[note_off..note_off + note.len()].copy_from_slice(&note);
    out[text_off..text_off + text.len()].copy_from_slice(&text);
    out[shstr_off..shstr_off + shstrtab.len()].copy_from_slice(&shstrtab);

    let write_shdr = |buf: &mut [u8],
                      idx: usize,
                      name: u32,
                      stype: u32,
                      flags: u64,
                      off: usize,
                      size: usize,
                      align: u64| {
        let base = shdr_off + idx * 64;
        buf[base..base + 4].copy_from_slice(&name.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&stype.to_le_bytes());
        buf[base + 8..base + 16].copy_from_slice(&flags.to_le_bytes());
        buf[base + 24..base + 32].copy_from_slice(&(off as u64).to_le_bytes());
        buf[base + 32..base + 40].copy_from_slice(&(size as u64).to_le_bytes());
        buf[base + 48..base + 56].copy_from_slice(&align.to_le_bytes());
    };

    // 1: .shstrtab (SHT_STRTAB = 3)
    write_shdr(&mut out, 1, shstr_off_shstrtab, 3, 0, shstr_off, shstrtab.len(), 1);
    // 2: .note.gnu.build-id (SHT_NOTE = 7, SHF_ALLOC = 2)
    write_shdr(&mut out, 2, shstr_off_note, 7, 2, note_off, note.len(), 4);
    // 3: .text (SHT_PROGBITS = 1, SHF_ALLOC|SHF_EXECINSTR = 6)
    write_shdr(&mut out, 3, shstr_off_text, 1, 6, text_off, text.len(), 4);

    out
}

fn gen_test_keypair(seed: u8) -> (SigningKey, String, String, String, BootKey) {
    let sk = SigningKey::from_bytes(&[seed; 32].into()).unwrap();
    let vk = VerifyingKey::from(&sk);
    let sk_pem = sk.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    let pk_pem = vk.to_public_key_pem(LineEnding::LF).unwrap();
    let key_id = derive_spki_key_id(&vk).unwrap();
    let parsed = parse_spki_pem_keys(&pk_pem).unwrap();
    (sk, sk_pem, pk_pem, key_id, parsed.into_iter().next().unwrap())
}

fn sign_test_envelope(
    sk: &SigningKey,
    key_id: &str,
    kind: SigKind,
    epoch: u64,
    target_name: &str,
    build_id: &[u8],
    payload: &[u8],
) -> [u8; ENVELOPE_SIZE] {
    let payload_sha: [u8; 32] = Sha256::digest(payload).into();
    let mut hdr = [0u8; HEADER_SIGNED_END];
    encode_header(
        kind,
        epoch,
        target_name.as_bytes(),
        build_id,
        payload.len() as u64,
        &payload_sha,
        key_id.as_bytes(),
        &mut hdr,
    )
    .unwrap();
    let digest = signing_digest_for_header(&hdr);
    let sig: Signature = sk.sign_prehash(&digest).unwrap();
    let der = sig.to_der();
    encode_envelope(
        kind,
        epoch,
        target_name.as_bytes(),
        build_id,
        payload.len() as u64,
        &payload_sha,
        key_id.as_bytes(),
        der.as_bytes(),
    )
    .unwrap()
}

struct MockKmodOps {
    loaded: RefCell<bool>,
    loaded_bytes: RefCell<Vec<u8>>,
    incumbent_file: PathBuf,
    unload_calls: RefCell<usize>,
    load_calls: RefCell<usize>,
    fail_load_once: RefCell<bool>,
    fail_rollback_load: RefCell<bool>,
    require_sig: bool,
    saw_companion_sigs: RefCell<Vec<bool>>,
}

impl MockKmodOps {
    fn new(incumbent_file: PathBuf, initial_bytes: Vec<u8>) -> Self {
        Self {
            loaded: RefCell::new(true),
            loaded_bytes: RefCell::new(initial_bytes),
            incumbent_file,
            unload_calls: RefCell::new(0),
            load_calls: RefCell::new(0),
            fail_load_once: RefCell::new(false),
            fail_rollback_load: RefCell::new(false),
            require_sig: false,
            saw_companion_sigs: RefCell::new(Vec::new()),
        }
    }

    fn with_require_sig(mut self, require_sig: bool) -> Self {
        self.require_sig = require_sig;
        self
    }
}

impl KmodOps for MockKmodOps {
    fn is_loaded(&self, _module: &str) -> Result<bool, HotSwapError> {
        Ok(*self.loaded.borrow())
    }

    fn incumbent_path(&self, _module: &str) -> Result<PathBuf, HotSwapError> {
        Ok(self.incumbent_file.clone())
    }

    fn kldunload(&self, _module: &str) -> Result<(), HotSwapError> {
        *self.unload_calls.borrow_mut() += 1;
        *self.loaded.borrow_mut() = false;
        Ok(())
    }

    fn kldload(&self, path: &Path) -> Result<(), HotSwapError> {
        *self.load_calls.borrow_mut() += 1;
        let has_sig = companion_sig_path(path).is_file();
        self.saw_companion_sigs.borrow_mut().push(has_sig);
        if *self.fail_load_once.borrow() {
            *self.fail_load_once.borrow_mut() = false;
            return Err(HotSwapError::Command("injected kldload(new) failure".into()));
        }
        if *self.fail_rollback_load.borrow() {
            return Err(HotSwapError::Command("injected rollback kldload failure".into()));
        }
        if self.require_sig && !has_sig {
            return Err(HotSwapError::Command(
                "EACCES: missing companion .ko.sig with kern.kld.require_sig=1".into(),
            ));
        }
        let bytes = fs::read(path).map_err(|e| HotSwapError::Command(e.to_string()))?;
        *self.loaded_bytes.borrow_mut() = bytes;
        *self.loaded.borrow_mut() = true;
        Ok(())
    }

    fn require_sig_enabled(&self) -> Result<bool, HotSwapError> {
        Ok(self.require_sig)
    }
}

struct MockDrainOps {
    drain_calls: RefCell<usize>,
    quiesce_calls: RefCell<usize>,
    certify_calls: RefCell<usize>,
    resume_calls: RefCell<usize>,
    fail_drain_timeout: bool,
    fail_quiesce: bool,
    fail_certify: bool,
}

impl Default for MockDrainOps {
    fn default() -> Self {
        Self {
            drain_calls: RefCell::new(0),
            quiesce_calls: RefCell::new(0),
            certify_calls: RefCell::new(0),
            resume_calls: RefCell::new(0),
            fail_drain_timeout: false,
            fail_quiesce: false,
            fail_certify: false,
        }
    }
}

impl DrainOps for MockDrainOps {
    fn drain(&self, _policy: &KmodPolicy, timeout_ms: u32) -> Result<(), HotSwapError> {
        *self.drain_calls.borrow_mut() += 1;
        if self.fail_drain_timeout {
            return Err(HotSwapError::DrainTimedOut(timeout_ms));
        }
        Ok(())
    }

    fn quiesce(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        *self.quiesce_calls.borrow_mut() += 1;
        if self.fail_quiesce {
            return Err(HotSwapError::DrainFailed("injected quiesce failure".into()));
        }
        Ok(())
    }

    fn certify(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        *self.certify_calls.borrow_mut() += 1;
        if self.fail_certify {
            return Err(HotSwapError::Command("tier-equivalence certify failed".into()));
        }
        Ok(())
    }

    fn resume(&self, _policy: &KmodPolicy) -> Result<(), HotSwapError> {
        *self.resume_calls.borrow_mut() += 1;
        Ok(())
    }
}

#[test]
fn happy_path_kmod_hotswap_all_supported_policies_and_dry_run() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _sk_pem, _pk_pem, key_id, boot_key) = gen_test_keypair(0x11);
    let registry = KmodPolicyRegistry::with_defaults();

    let expected_modules = [
        "atrium-gpu-amd",
        "atrium_gpu_amd",
        "atrium-gpu-amd-display",
        "atrium_gpu_amd_display",
        "fresco",
        "aura_wlan",
        "hospes_trap",
        "atrium_bootfb",
        "carillon",
    ];
    for m in expected_modules {
        assert!(registry.get(m).is_ok(), "missing default policy for {m}");
    }

    for (idx, module_name) in expected_modules.iter().enumerate() {
        let old_bid = vec![0x10u8 + idx as u8; 20];
        let new_bid = vec![0x80u8 + idx as u8; 32]; // Also test SHA-256 build IDs.
        let old_ko = make_minimal_elf_with_build_id(&old_bid, 1);
        let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);
        assert_eq!(extract_elf_build_id(&new_ko).unwrap(), new_bid);

        let old_path = dir.path().join(format!("{module_name}-old.ko"));
        let new_path = dir.path().join(format!("{module_name}-new.ko"));
        let sig_path = dir.path().join(format!("{module_name}-new.sig"));
        fs::write(&old_path, &old_ko).unwrap();
        fs::write(&new_path, &new_ko).unwrap();

        let env = sign_test_envelope(
            &sk,
            &key_id,
            SigKind::Kmod,
            idx as u64 + 1,
            &format!("{module_name}.ko"),
            &new_bid,
            &new_ko,
        );
        fs::write(&sig_path, env).unwrap();

        let staging_dir = dir.path().join(format!("staged-{idx}"));
        let kmod_ops = MockKmodOps::new(old_path.clone(), old_ko.clone());
        let drain_ops = MockDrainOps::default();
        let orch = KmodHotSwapOrchestrator::new(
            registry.clone(),
            kmod_ops,
            drain_ops,
            staging_dir.clone(),
        );

        // First test dry-run: verifies signature without draining or unloading.
        let dry = orch
            .swap(&SwapRequest {
                module_name,
                candidate_ko_path: &new_path,
                candidate_sig_path: &sig_path,
                min_epoch: 1,
                boot_keys: std::slice::from_ref(&boot_key),
                timeout_ms: Some(2500),
                dry_run: true,
            })
            .unwrap();
        assert!(matches!(dry, HotSwapOutcome::DryRunVerified { .. }));
        assert_eq!(*orch.kmod_ops.unload_calls.borrow(), 0);
        assert_eq!(*orch.drain_ops.drain_calls.borrow(), 0);

        // Now perform full swap.
        let outcome = orch
            .swap(&SwapRequest {
                module_name,
                candidate_ko_path: &new_path,
                candidate_sig_path: &sig_path,
                min_epoch: 1,
                boot_keys: std::slice::from_ref(&boot_key),
                timeout_ms: Some(2500),
                dry_run: false,
            })
            .unwrap();

        match outcome {
            HotSwapOutcome::Swapped {
                module,
                meta,
                staged_new_path,
                trace,
                ..
            } => {
                assert_eq!(module, *module_name);
                assert_eq!(meta.patch_epoch, idx as u64 + 1);
                assert_eq!(meta.payload_sha256, sha256_bytes(&new_ko));
                assert_eq!(
                    trace,
                    vec![
                        HotSwapPhase::VerifyCandidate,
                        HotSwapPhase::BackupIncumbent,
                        HotSwapPhase::Drain,
                        HotSwapPhase::Quiesce,
                        HotSwapPhase::UnloadOld,
                        HotSwapPhase::LoadNew,
                        HotSwapPhase::Certify,
                        HotSwapPhase::Resume,
                    ]
                );
                assert_eq!(*orch.kmod_ops.loaded_bytes.borrow(), new_ko);
                assert_eq!(*orch.kmod_ops.unload_calls.borrow(), 1);
                assert_eq!(*orch.kmod_ops.load_calls.borrow(), 1);
                assert_eq!(*orch.drain_ops.resume_calls.borrow(), 1);

                assert_eq!(
                    staged_new_path.file_name().and_then(|s| s.to_str()),
                    Some(format!("{module_name}.ko").as_str())
                );
                let staged_sig_path = companion_sig_path(&staged_new_path);
                assert_eq!(fs::read(&staged_sig_path).unwrap(), env);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let dmode = fs::metadata(&staging_dir).unwrap().permissions().mode() & 0o777;
                    let tx_mode = fs::metadata(staged_new_path.parent().unwrap())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    let fmode = fs::metadata(&staged_new_path).unwrap().permissions().mode() & 0o777;
                    let smode = fs::metadata(&staged_sig_path).unwrap().permissions().mode() & 0o777;
                    assert_eq!(dmode, 0o700);
                    assert_eq!(tx_mode, 0o700);
                    assert_eq!(fmode, 0o600);
                    assert_eq!(smode, 0o600);
                }
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}

#[test]
fn unsigned_wrong_key_tampered_and_replay_refused_before_unload() {
    let dir = tempfile::tempdir().unwrap();
    let (good_sk, _gsk, _gpk, good_id, good_bk) = gen_test_keypair(0x21);
    let (wrong_sk, _wsk, _wpk, wrong_id, _wrong_bk) = gen_test_keypair(0x22);

    let old_ko = make_minimal_elf_with_build_id(&[0x11u8; 20], 1);
    let new_bid = [0x33u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("old.ko");
    let new_path = dir.path().join("new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();

    let run_expect_refused = |sig_bytes: &[u8], ko_bytes: &[u8], min_epoch: u64, mod_name: &str| {
        fs::write(&new_path, ko_bytes).unwrap();
        fs::write(&sig_path, sig_bytes).unwrap();
        let orch = KmodHotSwapOrchestrator::new(
            KmodPolicyRegistry::with_defaults(),
            MockKmodOps::new(old_path.clone(), old_ko.clone()),
            MockDrainOps::default(),
            dir.path().join("staged"),
        );
        let res = orch.swap(&SwapRequest {
            module_name: mod_name,
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch,
            boot_keys: std::slice::from_ref(&good_bk),
            timeout_ms: None,
            dry_run: false,
        });
        assert!(res.is_err(), "expected refusal");
        assert_eq!(*orch.kmod_ops.unload_calls.borrow(), 0, "must NEVER unload before verify");
        assert_eq!(*orch.drain_ops.drain_calls.borrow(), 0);
        assert_eq!(*orch.kmod_ops.loaded_bytes.borrow(), old_ko);
    };

    // 1. Garbage / unsigned sig.
    run_expect_refused(b"not-a-valid-sig", &new_ko, 0, "atrium-gpu-amd");

    // 2. Signed with wrong P-256 key.
    let wrong_sig = sign_test_envelope(
        &wrong_sk,
        &wrong_id,
        SigKind::Kmod,
        5,
        "atrium-gpu-amd.ko",
        &new_bid,
        &new_ko,
    );
    run_expect_refused(&wrong_sig, &new_ko, 0, "atrium-gpu-amd");

    // 3. Valid signature, then 1-byte tampered .ko payload.
    let good_sig = sign_test_envelope(
        &good_sk,
        &good_id,
        SigKind::Kmod,
        5,
        "atrium-gpu-amd.ko",
        &new_bid,
        &new_ko,
    );
    let mut tampered_ko = new_ko.clone();
    let last = tampered_ko.len() - 1;
    tampered_ko[last] ^= 0x5a;
    run_expect_refused(&good_sig, &tampered_ko, 0, "atrium-gpu-amd");

    // 4. Epoch replay (patch_epoch 5 < min_epoch 6).
    run_expect_refused(&good_sig, &new_ko, 6, "atrium-gpu-amd");

    // 5. Wrong kind (KLP instead of KMOD).
    let klp_sig = sign_test_envelope(
        &good_sk,
        &good_id,
        SigKind::Klp,
        6,
        "atrium-gpu-amd.ko",
        &new_bid,
        &new_ko,
    );
    run_expect_refused(&klp_sig, &new_ko, 0, "atrium-gpu-amd");

    // 6. Disallowed / shell-injection module token.
    run_expect_refused(&good_sig, &new_ko, 0, "fresco;rm -rf /");
    run_expect_refused(&good_sig, &new_ko, 0, "-fresco");
}

#[test]
fn drain_timeout_aborts_cleanly_without_unloading() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _skp, _pkp, key_id, bk) = gen_test_keypair(0x31);
    let old_ko = make_minimal_elf_with_build_id(&[0x01u8; 20], 1);
    let new_bid = [0x02u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("old.ko");
    let new_path = dir.path().join("new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_test_envelope(
            &sk,
            &key_id,
            SigKind::Kmod,
            2,
            "fresco.ko",
            &new_bid,
            &new_ko,
        ),
    )
    .unwrap();

    let mut drain = MockDrainOps::default();
    drain.fail_drain_timeout = true;
    let orch = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path, old_ko.clone()),
        drain,
        dir.path().join("staged"),
    );

    let err = orch
        .swap(&SwapRequest {
            module_name: "fresco",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: Some(750),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err, HotSwapError::DrainTimedOut(750)));
    assert_eq!(*orch.kmod_ops.unload_calls.borrow(), 0);
    assert_eq!(*orch.kmod_ops.load_calls.borrow(), 0);
    assert_eq!(*orch.kmod_ops.loaded_bytes.borrow(), old_ko);
}

#[test]
fn kldload_new_failure_and_certify_failure_trigger_automatic_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _skp, _pkp, key_id, bk) = gen_test_keypair(0x41);
    let old_ko = make_minimal_elf_with_build_id(&[0x44u8; 20], 1);
    let new_bid = [0x55u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("old.ko");
    let new_path = dir.path().join("new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_test_envelope(
            &sk,
            &key_id,
            SigKind::Kmod,
            3,
            "atrium-gpu-amd.ko",
            &new_bid,
            &new_ko,
        ),
    )
    .unwrap();

    // Case A: kldload(new) fails -> reloads old.ko and resumes.
    let kmod_a = MockKmodOps::new(old_path.clone(), old_ko.clone());
    *kmod_a.fail_load_once.borrow_mut() = true;
    let orch_a = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_a,
        MockDrainOps::default(),
        dir.path().join("staged-a"),
    );
    let err_a = orch_a
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_a, HotSwapError::LoadNewRolledBack { .. }));
    assert!(*orch_a.kmod_ops.loaded.borrow());
    assert_eq!(*orch_a.kmod_ops.loaded_bytes.borrow(), old_ko);
    assert_eq!(*orch_a.kmod_ops.load_calls.borrow(), 2); // failed new + rollback old
    assert_eq!(*orch_a.drain_ops.resume_calls.borrow(), 1);

    // Case B: kldload(new) succeeds, Certify fails -> kldunload(new) + kldload(old) + resume.
    let kmod_b = MockKmodOps::new(old_path, old_ko.clone());
    let mut drain_b = MockDrainOps::default();
    drain_b.fail_certify = true;
    let orch_b = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_b,
        drain_b,
        dir.path().join("staged-b"),
    );
    let err_b = orch_b
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_b, HotSwapError::CertifyFailedRolledBack { .. }));
    assert!(*orch_b.kmod_ops.loaded.borrow());
    assert_eq!(*orch_b.kmod_ops.loaded_bytes.borrow(), old_ko);
    assert_eq!(*orch_b.kmod_ops.unload_calls.borrow(), 2); // unload old + unload failed new
    assert_eq!(*orch_b.kmod_ops.load_calls.borrow(), 2); // load new + rollback old
    assert_eq!(*orch_b.drain_ops.resume_calls.borrow(), 1);
}

#[test]
fn klp_coordinator_and_opifex_receipt_enforce_boot_keys_only() {
    let dir = tempfile::tempdir().unwrap();
    let (boot_sk, boot_sk_pem, boot_pk_pem, boot_id, _boot_bk) = gen_test_keypair(0x51);
    let (_plat_sk, plat_sk_pem, plat_pk_pem, _plat_id, _plat_bk) = gen_test_keypair(0x52);
    let (_r_sk, _r_sk_pem, r_pk_pem, _, _) = gen_test_keypair(0x53);
    let (_c_sk, _c_sk_pem, c_pk_pem, _, _) = gen_test_keypair(0x54);

    let root_toml = format!(
        "schema = \"atrium-catalog-root/1\"\n\
         name = \"Atrium\"\n\
         version = 1\n\
         expires = 2000000000\n\
         threshold = 1\n\
         \n[[key]]\npem = \"\"\"{r_pk_pem}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{c_pk_pem}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"{plat_pk_pem}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n\
         \n[[key]]\npem = \"\"\"{boot_pk_pem}\"\"\"\nroles = [\"boot\"]\n"
    );

    // parse_root_toml_boot_keys extracts ONLY the boot key.
    let boot_keys = parse_root_toml_boot_keys(&root_toml).unwrap();
    assert_eq!(boot_keys.len(), 1);
    assert_eq!(boot_keys[0].key_id(), boot_id.as_bytes());

    let root = Root::parse(&root_toml).unwrap();
    let payload_sha: [u8; 32] = [0xaa; 32];
    let bid_hex = "11".repeat(20);
    let receipts_dir = dir.path().join("receipts");

    let valid_entry = KlpCatalogEntry::sign_new(
        "org.atrium.klp.sec-1",
        "aarch64",
        "kernel",
        &bid_hex,
        4,
        &payload_sha,
        4096,
        vec!["https://updates.atrium.example/p4.klp.ko".into()],
        &boot_sk_pem,
        &boot_pk_pem,
    )
    .unwrap();

    let receipt = verify_and_record_klp_receipt(&valid_entry, &root, 3, &receipts_dir).unwrap();
    assert_eq!(receipt.key_role, "boot");
    assert_eq!(receipt.patch_epoch, 4);
    let listed = list_klp_receipts_bounded(&receipts_dir).unwrap();
    assert_eq!(listed, vec![receipt]);

    // Platform key entry must be refused!
    let plat_entry = KlpCatalogEntry::sign_new(
        "org.atrium.klp.bad",
        "aarch64",
        "kernel",
        &bid_hex,
        5,
        &payload_sha,
        4096,
        vec!["https://updates.atrium.example/p5.klp.ko".into()],
        &plat_sk_pem,
        &plat_pk_pem,
    )
    .unwrap();
    assert!(verify_and_record_klp_receipt(&plat_entry, &root, 3, &receipts_dir).is_err());

    // KlpCoordinator apply/revert with mock backend + status merge.
    struct MockKlpBackend {
        st: RefCell<KlpStatusSnapshot>,
    }
    impl KlpBackend for MockKlpBackend {
        fn status(&self) -> Result<KlpStatusSnapshot, KlpError> {
            Ok(self.st.borrow().clone())
        }
        fn apply(&self, _elf: &[u8], sig: &[u8], _timeout_ms: u32) -> Result<(), KlpError> {
            let env = atrium_ksig::SignedEnvelope::parse(sig).unwrap();
            let mut st = self.st.borrow_mut();
            st.active_count = 1;
            st.active_epoch = env.patch_epoch;
            st.min_epoch = env.patch_epoch;
            st.transitions_ok += 1;
            st.active_name = "kern-sec-1".into();
            Ok(())
        }
        fn revert(&self, _name: &str, _timeout_ms: u32) -> Result<(), KlpError> {
            let mut st = self.st.borrow_mut();
            st.active_count = 0;
            st.active_epoch = 0;
            st.active_name.clear();
            st.transitions_ok += 1;
            Ok(())
        }
    }

    let backend = MockKlpBackend {
        st: RefCell::new(KlpStatusSnapshot {
            min_epoch: 3,
            active_epoch: 0,
            active_count: 0,
            transitions_ok: 0,
            transitions_timeout: 0,
            require_sig: true,
            verifier_registered: true,
            active_name: String::new(),
        }),
    };
    let coord = KlpCoordinator::new(backend);
    let klp_bytes = make_minimal_elf_with_build_id(&[0x11; 20], 9);
    let klp_sig = sign_test_envelope(
        &boot_sk,
        &boot_id,
        SigKind::Klp,
        4,
        "kernel",
        &[0x11; 20],
        &klp_bytes,
    );
    let klp_p = dir.path().join("p4.klp.ko");
    let klp_s = dir.path().join("p4.sig");
    fs::write(&klp_p, &klp_bytes).unwrap();
    fs::write(&klp_s, klp_sig).unwrap();

    let applied = coord
        .apply_files(&klp_p, &klp_s, Some(&boot_keys), 5_000)
        .unwrap();
    assert_eq!(applied.patch_name, "kern-sec-1");
    assert_eq!(applied.status.min_epoch, 4);

    let mut state = OrchestratorState::default();
    state.record_active_patch(ActivePatchStatus {
        name: applied.patch_name,
        target: applied.target_name,
        epoch: applied.patch_epoch,
        key_id: applied.key_id,
        key_role: "boot".into(),
    });
    state.record_hotswapped_kmod(HotswappedKmodStatus {
        name: "atrium-gpu-amd".into(),
        epoch: 2,
        key_id: boot_id,
        key_role: "boot".into(),
    });
    state.record_reloaded_service("atrium-frescod");

    let live = collect_live_update_status(&coord.backend, &state);
    assert!(live.klp_enabled);
    assert!(live.klp_active);
    assert_eq!(live.active_patches.len(), 1);
    assert_eq!(live.hotswapped_kmods.len(), 1);
    assert_eq!(live.reloaded_services, vec!["atrium-frescod"]);
}

#[test]
fn service_reload_ipc_roundtrip_and_hostile_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("supervisor.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"hello\""));
            stream.write_all(b"{\"kind\":\"hello\",\"version\":1}\n").unwrap();

            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.contains("frescod") {
                stream
                    .write_all(
                        b"{\"kind\":\"service_reloaded\",\"name\":\"frescod\",\"rolled_back\":false,\"pid\":4321}\n",
                    )
                    .unwrap();
            } else {
                stream
                    .write_all(
                        b"{\"kind\":\"service_reloaded\",\"name\":\"lyrad\",\"rolled_back\":true,\"pid\":1111,\"reason\":\"health check failed\"}\n",
                    )
                    .unwrap();
            }
        }
    });

    let ok = reload_service_via_socket(&sock, "frescod", 5000).unwrap();
    assert!(!ok.rolled_back);
    assert_eq!(ok.pid, Some(4321));

    let rb = reload_service_via_socket(&sock, "lyrad", 5000).unwrap();
    assert!(rb.rolled_back);
    assert_eq!(rb.reason.as_deref(), Some("health check failed"));
    handle.join().unwrap();

    // Validation rejections.
    assert!(matches!(
        reload_service_via_socket(&sock, "../bad", 5000),
        Err(ServiceReloadError::InvalidInput(_))
    ));
    assert!(matches!(
        reload_service_via_socket(&sock, "frescod", 499),
        Err(ServiceReloadError::InvalidInput(_))
    ));
    assert!(matches!(
        reload_service_via_socket(&sock, "frescod", 30_001),
        Err(ServiceReloadError::InvalidInput(_))
    ));

    // Oversized peer response (> 16 KiB) rejected cleanly without OOM.
    let sock_big = dir.path().join("big.sock");
    let listener_big = UnixListener::bind(&sock_big).unwrap();
    let h_big = thread::spawn(move || {
        let (mut stream, _) = listener_big.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let big = "a".repeat(MAX_FRAME_BYTES + 100);
        let _ = stream.write_all(big.as_bytes());
        let _ = stream.write_all(b"\n");
    });
    let err_big = reload_service_via_socket(&sock_big, "frescod", 5000).unwrap_err();
    assert!(matches!(err_big, ServiceReloadError::Protocol(_)));
    h_big.join().unwrap();
}

#[test]
fn status_snapshot_socket_and_hostile_json_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let snap = dir.path().join("status.json");
    let sock = dir.path().join("liveupd.sock");

    let status = LiveUpdateStatus {
        schema_version: STATUS_SCHEMA_VERSION,
        klp_enabled: true,
        verifier_registered: true,
        require_sig: true,
        klp_active: true,
        active_count: 1,
        min_epoch: 6,
        active_epoch: 6,
        transitions_ok: 12,
        transitions_timeout: 0,
        active_patches: vec![ActivePatchStatus {
            name: "kern-mib-v1".into(),
            target: "kernel".into(),
            epoch: 6,
            key_id: "aa".repeat(32),
            key_role: "boot".into(),
        }],
        hotswapped_kmods: vec![HotswappedKmodStatus {
            name: "atrium-gpu-amd".into(),
            epoch: 2,
            key_id: "bb".repeat(32),
            key_role: "boot".into(),
        }],
        reloaded_services: vec!["atrium-frescod".into()],
        reboot_required: false,
        reboot_reason: String::new(),
        ab_active_slot: None,
        ab_pending_slot: None,
        ab_last_failed_slot: None,
        ..LiveUpdateStatus::default()
    };

    write_status_snapshot(&snap, &status).unwrap();
    let read_back = read_status_snapshot_bounded(&snap).unwrap();
    assert_eq!(read_back, status);

    let sock_clone = sock.clone();
    let status_clone = status.clone();
    let srv = thread::spawn(move || {
        serve_status_socket(&sock_clone, Some(1), move || status_clone.clone()).unwrap();
    });
    while !sock.exists() {
        thread::sleep(std::time::Duration::from_millis(10));
    }
    let from_sock = read_status_socket_bounded(&sock).unwrap();
    assert_eq!(from_sock, status);
    srv.join().unwrap();

    // Hostile JSON checks.
    let huge = vec![b' '; MAX_STATUS_BYTES + 1];
    assert!(LiveUpdateStatus::from_json_bounded(&huge).is_err());

    let mut bad_ver = status.clone();
    bad_ver.schema_version = 99;
    assert!(bad_ver.validate().is_err());

    let mut bad_role = status.clone();
    bad_role.hotswapped_kmods[0].key_role = "platform".into();
    assert!(bad_role.validate().is_err());

    let mut bad_reason = status.clone();
    bad_reason.reboot_reason = "line1\nline2".into();
    assert!(bad_reason.validate().is_err());

    let mut too_many = status;
    for i in 0..=MAX_ACTIVE_PATCHES {
        too_many.active_patches.push(ActivePatchStatus {
            name: format!("p-{i}"),
            target: "kernel".into(),
            epoch: i as u64 + 1,
            key_id: "cc".repeat(32),
            key_role: "boot".into(),
        });
    }
    assert!(too_many.validate().is_err());
}

#[test]
fn symlink_inputs_backup_failure_and_rollback_failure_handled_safely() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _skp, _pkp, key_id, bk) = gen_test_keypair(0x61);
    let old_ko = make_minimal_elf_with_build_id(&[0x61u8; 20], 1);
    let new_bid = [0x62u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("old.ko");
    let real_new_path = dir.path().join("real_new.ko");
    let sym_new_path = dir.path().join("sym_new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&real_new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_test_envelope(
            &sk,
            &key_id,
            SigKind::Kmod,
            2,
            "aura_wlan.ko",
            &new_bid,
            &new_ko,
        ),
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&real_new_path, &sym_new_path).unwrap();
        let orch = KmodHotSwapOrchestrator::new(
            KmodPolicyRegistry::with_defaults(),
            MockKmodOps::new(old_path.clone(), old_ko.clone()),
            MockDrainOps::default(),
            dir.path().join("staged-sym"),
        );
        let err = orch
            .swap(&SwapRequest {
                module_name: "aura_wlan",
                candidate_ko_path: &sym_new_path,
                candidate_sig_path: &sig_path,
                min_epoch: 1,
                boot_keys: std::slice::from_ref(&bk),
                timeout_ms: None,
                dry_run: false,
            })
            .unwrap_err();
        assert!(matches!(err, HotSwapError::Verification(_)));
        assert_eq!(*orch.kmod_ops.unload_calls.borrow(), 0);
    }

    // Missing incumbent .ko prevents BackupIncumbent and aborts BEFORE kldunload.
    let orch_missing_inc = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(dir.path().join("does-not-exist.ko"), old_ko.clone()),
        MockDrainOps::default(),
        dir.path().join("staged-inc"),
    );
    let err_inc = orch_missing_inc
        .swap(&SwapRequest {
            module_name: "aura_wlan",
            candidate_ko_path: &real_new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_inc, HotSwapError::BackupFailed(_)));
    assert_eq!(*orch_missing_inc.kmod_ops.unload_calls.borrow(), 0);

    // Double failure (kldload(new) fails AND rollback kldload(old) fails) returns RollbackFailed
    // and marks reboot_required in OrchestratorState.
    let kmod_double = MockKmodOps::new(old_path, old_ko);
    *kmod_double.fail_load_once.borrow_mut() = true;
    *kmod_double.fail_rollback_load.borrow_mut() = true;
    let orch_double = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_double,
        MockDrainOps::default(),
        dir.path().join("staged-double"),
    );
    let err_double = orch_double
        .swap(&SwapRequest {
            module_name: "aura_wlan",
            candidate_ko_path: &real_new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_double, HotSwapError::RollbackFailed { .. }));

    let mut st = OrchestratorState::default();
    st.mark_reboot_required("aura_wlan swap and rollback failed");
    assert!(st.reboot_required);
    assert_eq!(st.reboot_reason, "aura_wlan swap and rollback failed");

    // Verify private state.json (0700/0600) and public status.json (0755/0644)
    // live in distinct directories without clobbering permissions.
    let liveupd_root = dir.path().join("liveupd");
    let state_file = liveupd_root.join("private").join("state.json");
    let snap_file = liveupd_root.join("status.json");
    st.save_root_only(&state_file).unwrap();
    let pub_status = LiveUpdateStatus {
        reboot_required: st.reboot_required,
        reboot_reason: st.reboot_reason.clone(),
        ..LiveUpdateStatus::default()
    };
    write_status_snapshot(&snap_file, &pub_status).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(state_file.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&state_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(snap_file.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&snap_file).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}

#[test]
fn require_sig_1_co_stages_incumbent_sig_for_rollback_and_refuses_missing_sig_pre_drain() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _skp, _pkp, key_id, bk) = gen_test_keypair(0x71);

    let old_bid = [0x71u8; 20];
    let new_bid = [0x72u8; 20];
    let old_ko = make_minimal_elf_with_build_id(&old_bid, 1);
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_sig = sign_test_envelope(
        &sk,
        &key_id,
        SigKind::Kmod,
        1,
        "atrium_gpu_amd.ko",
        &old_bid,
        &old_ko,
    );
    let new_sig = sign_test_envelope(
        &sk,
        &key_id,
        SigKind::Kmod,
        2,
        "atrium_gpu_amd.ko",
        &new_bid,
        &new_ko,
    );

    let old_path = dir.path().join("atrium_gpu_amd.ko");
    let old_sig_path = companion_sig_path(&old_path);
    let new_path = dir.path().join("atrium_gpu_amd.new.ko");
    let new_sig_path = dir.path().join("atrium_gpu_amd.new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(&new_sig_path, &new_sig).unwrap();

    // 1. require_sig=true and <incumbent>.ko.sig missing -> BackupFailed BEFORE Drain/Unload,
    //    and staged new tx_dir (both .ko and .ko.sig) is cleaned up.
    let staged_missing = dir.path().join("staged-missing-sig");
    let orch_missing = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path.clone(), old_ko.clone()).with_require_sig(true),
        MockDrainOps::default(),
        staged_missing.clone(),
    );
    let err_missing = orch_missing
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &new_sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_missing, HotSwapError::BackupFailed(_)));
    assert_eq!(*orch_missing.drain_ops.drain_calls.borrow(), 0);
    assert_eq!(*orch_missing.kmod_ops.unload_calls.borrow(), 0);
    assert_eq!(fs::read_dir(&staged_missing).unwrap().count(), 0);

    // 2. Symlink at <incumbent>.ko.sig must be refused before Drain/Unload.
    #[cfg(unix)]
    {
        let real_sig = dir.path().join("real.sig");
        fs::write(&real_sig, &old_sig).unwrap();
        std::os::unix::fs::symlink(&real_sig, &old_sig_path).unwrap();
        let staged_sym = dir.path().join("staged-sym-sig");
        let orch_sym = KmodHotSwapOrchestrator::new(
            KmodPolicyRegistry::with_defaults(),
            MockKmodOps::new(old_path.clone(), old_ko.clone()).with_require_sig(true),
            MockDrainOps::default(),
            staged_sym.clone(),
        );
        let err_sym = orch_sym
            .swap(&SwapRequest {
                module_name: "atrium_gpu_amd",
                candidate_ko_path: &new_path,
                candidate_sig_path: &new_sig_path,
                min_epoch: 1,
                boot_keys: std::slice::from_ref(&bk),
                timeout_ms: None,
                dry_run: false,
            })
            .unwrap_err();
        assert!(matches!(err_sym, HotSwapError::BackupFailed(_)));
        assert_eq!(*orch_sym.drain_ops.drain_calls.borrow(), 0);
        assert_eq!(*orch_sym.kmod_ops.unload_calls.borrow(), 0);
        assert_eq!(fs::read_dir(&staged_sym).unwrap().count(), 0);
        fs::remove_file(&old_sig_path).unwrap();
    }

    // 3. With regular <incumbent>.ko.sig present & require_sig=true, rollback on Certify failure
    //    reloads the staged old.ko WITH companion <old_tx>/atrium_gpu_amd.ko.sig present!
    fs::write(&old_sig_path, &old_sig).unwrap();
    let kmod_rb = MockKmodOps::new(old_path, old_ko.clone()).with_require_sig(true);
    let mut drain_rb = MockDrainOps::default();
    drain_rb.fail_certify = true;
    let staged_rb = dir.path().join("staged-rb");
    let orch_rb = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_rb,
        drain_rb,
        staged_rb,
    );
    let err_rb = orch_rb
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &new_sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_rb, HotSwapError::CertifyFailedRolledBack { .. }));
    assert_eq!(*orch_rb.kmod_ops.load_calls.borrow(), 2);
    assert_eq!(*orch_rb.kmod_ops.saw_companion_sigs.borrow(), vec![true, true]);
    assert_eq!(*orch_rb.kmod_ops.loaded_bytes.borrow(), old_ko);

    // 4. stage_verified_kmod + cleanup_staged_tx removes both .ko, .ko.sig, and tx_dir.
    let tx_root = dir.path().join("tx-cleanup");
    let staged_ko = stage_verified_kmod(
        &tx_root,
        "new",
        "atrium_gpu_amd",
        &new_ko,
        &sha256_bytes(&new_ko),
        Some(&new_sig),
    )
    .unwrap();
    let staged_sig = companion_sig_path(&staged_ko);
    assert!(staged_ko.is_file());
    assert!(staged_sig.is_file());
    cleanup_staged_tx(&staged_ko);
    assert!(!staged_ko.exists());
    assert!(!staged_sig.exists());
    assert!(!staged_ko.parent().unwrap().exists());
}

#[derive(Clone)]
struct MockProtocolBKmodOps {
    loaded: std::rc::Rc<RefCell<bool>>,
    loaded_bytes: std::rc::Rc<RefCell<Vec<u8>>>,
    incumbent_file: PathBuf,
    unload_calls: std::rc::Rc<RefCell<usize>>,
    load_calls: std::rc::Rc<RefCell<usize>>,
    fail_unload: bool,
    fail_load_once: std::rc::Rc<RefCell<bool>>,
    report_unloaded_on_certify: bool,
    preserve_sysctl: std::rc::Rc<RefCell<Option<i32>>>,
    consume_on_unload: bool,
}

impl MockProtocolBKmodOps {
    fn new(
        incumbent_file: PathBuf,
        initial_bytes: Vec<u8>,
        preserve_sysctl: std::rc::Rc<RefCell<Option<i32>>>,
    ) -> Self {
        Self {
            loaded: std::rc::Rc::new(RefCell::new(true)),
            loaded_bytes: std::rc::Rc::new(RefCell::new(initial_bytes)),
            incumbent_file,
            unload_calls: std::rc::Rc::new(RefCell::new(0)),
            load_calls: std::rc::Rc::new(RefCell::new(0)),
            fail_unload: false,
            fail_load_once: std::rc::Rc::new(RefCell::new(false)),
            report_unloaded_on_certify: false,
            preserve_sysctl,
            consume_on_unload: true,
        }
    }
}

impl KmodOps for MockProtocolBKmodOps {
    fn is_loaded(&self, _module: &str) -> Result<bool, HotSwapError> {
        if self.report_unloaded_on_certify && *self.load_calls.borrow() == 1 {
            return Ok(false);
        }
        Ok(*self.loaded.borrow())
    }

    fn incumbent_path(&self, _module: &str) -> Result<PathBuf, HotSwapError> {
        Ok(self.incumbent_file.clone())
    }

    fn kldunload(&self, module: &str) -> Result<(), HotSwapError> {
        *self.unload_calls.borrow_mut() += 1;
        if self.fail_unload {
            return Err(HotSwapError::UnloadFailed(
                module.to_owned(),
                "device busy".into(),
            ));
        }
        *self.loaded.borrow_mut() = false;
        if self.consume_on_unload {
            // Simulate atrium_display_detach() atomic_swap_int(&preserve_crtc_on_detach, 0).
            if self.preserve_sysctl.borrow().is_some() {
                *self.preserve_sysctl.borrow_mut() = Some(0);
            }
        }
        Ok(())
    }

    fn kldload(&self, path: &Path) -> Result<(), HotSwapError> {
        *self.load_calls.borrow_mut() += 1;
        if *self.fail_load_once.borrow() {
            *self.fail_load_once.borrow_mut() = false;
            return Err(HotSwapError::Command("injected kldload failure".into()));
        }
        let bytes = fs::read(path).map_err(|e| HotSwapError::Command(e.to_string()))?;
        *self.loaded_bytes.borrow_mut() = bytes;
        *self.loaded.borrow_mut() = true;
        Ok(())
    }
}

struct MockSysctlOps {
    preserve_val: std::rc::Rc<RefCell<Option<i32>>>,
    writes: std::rc::Rc<RefCell<Vec<(String, i32)>>>,
}

impl MockSysctlOps {
    fn new(initial: Option<i32>) -> Self {
        Self {
            preserve_val: std::rc::Rc::new(RefCell::new(initial)),
            writes: std::rc::Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl SysctlOps for MockSysctlOps {
    fn read_int(&self, name: &str) -> Result<i32, HotSwapError> {
        if name != PRESERVE_CRTC_SYSCTL {
            return Err(HotSwapError::DrainFailed(format!("unknown oid {name}")));
        }
        self.preserve_val
            .borrow()
            .ok_or_else(|| HotSwapError::DrainFailed(format!("sysctl {name} unknown oid")))
    }

    fn write_int(&self, name: &str, value: i32) -> Result<(), HotSwapError> {
        if name != PRESERVE_CRTC_SYSCTL {
            return Err(HotSwapError::DrainFailed(format!("unknown oid {name}")));
        }
        if self.preserve_val.borrow().is_none() {
            return Err(HotSwapError::DrainFailed(format!("sysctl {name} unknown oid")));
        }
        if value != 0 && value != 1 {
            return Err(HotSwapError::DrainFailed("EINVAL".into()));
        }
        *self.preserve_val.borrow_mut() = Some(value);
        self.writes.borrow_mut().push((name.to_owned(), value));
        Ok(())
    }
}

#[test]
fn protocol_b_hold_scanout_crtc_normal_swap_rollback_reset_and_missing_sysctl_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _skp, _pkp, key_id, bk) = gen_test_keypair(0x81);

    let old_bid = [0x81u8; 20];
    let new_bid = [0x82u8; 20];
    let old_ko = make_minimal_elf_with_build_id(&old_bid, 1);
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("atrium_gpu_amd_display.ko");
    let new_path = dir.path().join("atrium_gpu_amd_display.new.ko");
    let sig_path = dir.path().join("atrium_gpu_amd_display.new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_test_envelope(
            &sk,
            &key_id,
            SigKind::Kmod,
            10,
            "atrium_gpu_amd_display.ko",
            &new_bid,
            &new_ko,
        ),
    )
    .unwrap();

    // 1. Missing sysctl -> fail-closed DrainFailed BEFORE kldunload.
    let sysctl_missing = MockSysctlOps::new(None);
    let kmod_missing = MockProtocolBKmodOps::new(
        old_path.clone(),
        old_ko.clone(),
        std::rc::Rc::clone(&sysctl_missing.preserve_val),
    );
    let drain_missing = PolicyDrainOps::new(kmod_missing.clone(), sysctl_missing);
    let orch_missing = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_missing,
        drain_missing,
        dir.path().join("staged-missing"),
    );
    let err_missing = orch_missing
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd_display",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_missing, HotSwapError::DrainFailed(_)));
    assert_eq!(*orch_missing.kmod_ops.unload_calls.borrow(), 0);

    // 2. Normal Protocol B swap: drain sets 1, quiesce verifies 1, detach consumes -> 0,
    //    certify checks module loaded, resume confirms 0.
    let sysctl_ok = MockSysctlOps::new(Some(0));
    let kmod_ok = MockProtocolBKmodOps::new(
        old_path.clone(),
        old_ko.clone(),
        std::rc::Rc::clone(&sysctl_ok.preserve_val),
    );
    let writes_ok = std::rc::Rc::clone(&sysctl_ok.writes);
    let drain_ok = PolicyDrainOps::new(kmod_ok.clone(), sysctl_ok);
    let orch_ok = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_ok,
        drain_ok,
        dir.path().join("staged-ok"),
    );
    let out = orch_ok
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd_display",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(out, HotSwapOutcome::Swapped { .. }));
    assert_eq!(*orch_ok.kmod_ops.loaded_bytes.borrow(), new_ko);
    assert_eq!(*writes_ok.borrow(), vec![(PRESERVE_CRTC_SYSCTL.to_owned(), 1)]);
    assert_eq!(*orch_ok.drain_ops.sysctl_ops.preserve_val.borrow(), Some(0));

    // 3. Rollback on kldunload failure (flag still 1) -> resume MUST reset sysctl back to 0!
    let sysctl_unload_fail = MockSysctlOps::new(Some(0));
    let mut kmod_unload_fail = MockProtocolBKmodOps::new(
        old_path.clone(),
        old_ko.clone(),
        std::rc::Rc::clone(&sysctl_unload_fail.preserve_val),
    );
    kmod_unload_fail.fail_unload = true;
    let writes_uf = std::rc::Rc::clone(&sysctl_unload_fail.writes);
    let drain_uf = PolicyDrainOps::new(kmod_unload_fail.clone(), sysctl_unload_fail);
    let orch_uf = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_unload_fail,
        drain_uf,
        dir.path().join("staged-uf"),
    );
    let err_uf = orch_uf
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd_display",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_uf, HotSwapError::UnloadFailed(_, _)));
    assert_eq!(
        *writes_uf.borrow(),
        vec![
            (PRESERVE_CRTC_SYSCTL.to_owned(), 1),
            (PRESERVE_CRTC_SYSCTL.to_owned(), 0),
        ]
    );
    assert_eq!(*orch_uf.drain_ops.sysctl_ops.preserve_val.borrow(), Some(0));

    // 4. Rollback on kldload(new) failure (even if flag wasn't consumed) -> reloads old.ko and resets 1 -> 0!
    let sysctl_rb = MockSysctlOps::new(Some(0));
    let mut kmod_rb = MockProtocolBKmodOps::new(
        old_path,
        old_ko.clone(),
        std::rc::Rc::clone(&sysctl_rb.preserve_val),
    );
    *kmod_rb.fail_load_once.borrow_mut() = true;
    kmod_rb.consume_on_unload = false;
    let writes_rb = std::rc::Rc::clone(&sysctl_rb.writes);
    let drain_rb = PolicyDrainOps::new(kmod_rb.clone(), sysctl_rb);
    let orch_rb = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        kmod_rb,
        drain_rb,
        dir.path().join("staged-rb-b"),
    );
    let err_rb = orch_rb
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd_display",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: None,
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_rb, HotSwapError::LoadNewRolledBack { .. }));
    assert_eq!(*orch_rb.kmod_ops.loaded_bytes.borrow(), old_ko);
    assert_eq!(
        *writes_rb.borrow(),
        vec![
            (PRESERVE_CRTC_SYSCTL.to_owned(), 1),
            (PRESERVE_CRTC_SYSCTL.to_owned(), 0),
        ]
    );
    assert_eq!(*orch_rb.drain_ops.sysctl_ops.preserve_val.borrow(), Some(0));
}
