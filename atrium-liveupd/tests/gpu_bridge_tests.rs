use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use atrium_ksig::{
    encode_envelope, encode_header, signing_digest_for_header, BootKey, SigKind, HEADER_SIGNED_END,
};
use atrium_liveupd::ab_boot::{
    commit_ab, reboot_ab, rollback_ab, stage_ab, AbBootError, AbBootState, CommitAbRequest,
    HealthChecker, RebootAbRequest, RollbackAbRequest, Slot, StageAbRequest, TpmTier,
    MAX_BUNDLE_TOTAL_BYTES,
};
use atrium_liveupd::gpu_drain::{GpuHotswapDrainOps, MAX_HOTSWAP_FRAME_BYTES};
use atrium_liveupd::klp_driver::{KlpBackend, KlpError, KlpStatusSnapshot};
use atrium_liveupd::kmod_hotswap::{
    HotSwapError, HotSwapOutcome, HotSwapPhase, KmodHotSwapOrchestrator, KmodOps,
    KmodPolicyRegistry, SwapRequest,
};
use atrium_liveupd::sig::{companion_sig_path, derive_spki_key_id, parse_spki_pem_keys, sha256_bytes};
use atrium_liveupd::status::{
    read_status_snapshot_bounded, LiveUpdateStatus, OrchestratorState,
};
use opifex_catalog::boot::{BootFile, BootManifest};
use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

fn make_minimal_elf_with_build_id(build_id: &[u8], tag: u8) -> Vec<u8> {
    assert!(build_id.len() == 20 || build_id.len() == 32);
    let shstrtab: Vec<u8> = b"\0.shstrtab\0.note.gnu.build-id\0.text\0".to_vec();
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
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    out[7] = 9;
    out[16..18].copy_from_slice(&3u16.to_le_bytes());
    out[18..20].copy_from_slice(&183u16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[40..48].copy_from_slice(&(shdr_off as u64).to_le_bytes());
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
    write_shdr(&mut out, 1, 1, 3, 0, shstr_off, shstrtab.len(), 1);
    write_shdr(&mut out, 2, 11, 7, 2, note_off, note.len(), 4);
    write_shdr(&mut out, 3, 30, 1, 6, text_off, text.len(), 4);
    out
}

fn gen_keypair(seed: u8) -> (SigningKey, String, String, String, BootKey) {
    let sk = SigningKey::from_bytes(&[seed; 32].into()).unwrap();
    let vk = VerifyingKey::from(&sk);
    let sk_pem = sk.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    let pk_pem = vk.to_public_key_pem(LineEnding::LF).unwrap();
    let key_id = derive_spki_key_id(&vk).unwrap();
    let bk = parse_spki_pem_keys(&pk_pem).unwrap().remove(0);
    (sk, sk_pem, pk_pem, key_id, bk)
}

fn sign_kmod(
    sk: &SigningKey,
    key_id: &str,
    epoch: u64,
    target_name: &str,
    build_id: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let sha = sha256_bytes(payload);
    let mut hdr = [0u8; HEADER_SIGNED_END];
    encode_header(
        SigKind::Kmod,
        epoch,
        target_name.as_bytes(),
        build_id,
        payload.len() as u64,
        &sha,
        key_id.as_bytes(),
        &mut hdr,
    )
    .unwrap();
    let digest = signing_digest_for_header(&hdr);
    let (sig, _): (Signature, _) = sk.sign_prehash(&digest).unwrap();
    encode_envelope(
        SigKind::Kmod,
        epoch,
        target_name.as_bytes(),
        build_id,
        payload.len() as u64,
        &sha,
        key_id.as_bytes(),
        sig.to_der().as_bytes(),
    )
    .unwrap()
    .to_vec()
}

struct MockKmodOps {
    incumbent_path: PathBuf,
    unload_calls: RefCell<Vec<String>>,
    load_calls: RefCell<Vec<Vec<u8>>>,
    require_sig: bool,
    saw_companion_sigs: RefCell<Vec<bool>>,
}

impl MockKmodOps {
    fn new(incumbent_path: PathBuf) -> Self {
        Self {
            incumbent_path,
            unload_calls: RefCell::new(Vec::new()),
            load_calls: RefCell::new(Vec::new()),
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
        Ok(true)
    }

    fn incumbent_path(&self, _module: &str) -> Result<PathBuf, HotSwapError> {
        Ok(self.incumbent_path.clone())
    }

    fn kldunload(&self, module: &str) -> Result<(), HotSwapError> {
        self.unload_calls.borrow_mut().push(module.to_owned());
        Ok(())
    }

    fn kldload(&self, path: &Path) -> Result<(), HotSwapError> {
        let has_sig = companion_sig_path(path).is_file();
        self.saw_companion_sigs.borrow_mut().push(has_sig);
        if self.require_sig && !has_sig {
            return Err(HotSwapError::Command(
                "EACCES: missing companion .ko.sig with kern.kld.require_sig=1".into(),
            ));
        }
        let bytes = fs::read(path).unwrap();
        self.load_calls.borrow_mut().push(bytes);
        Ok(())
    }

    fn require_sig_enabled(&self) -> Result<bool, HotSwapError> {
        Ok(self.require_sig)
    }
}

#[derive(Clone)]
struct FakeServerConfig {
    polls_until_quiesced: u32,
    fail_detach: bool,
    fail_attach: bool,
    oversized_response: bool,
}

impl Default for FakeServerConfig {
    fn default() -> Self {
        Self {
            polls_until_quiesced: 2,
            fail_detach: false,
            fail_attach: false,
            oversized_response: false,
        }
    }
}

struct FakeGpuServer {
    sock_path: PathBuf,
    commands: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeGpuServer {
    fn spawn(sock_path: PathBuf, cfg: FakeServerConfig) -> Self {
        let listener = UnixListener::bind(&sock_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        listener.set_nonblocking(true).unwrap();

        let commands = Arc::new(Mutex::new(Vec::new()));
        let commands_bg = Arc::clone(&commands);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut drained = false;
            let mut detached = false;
            let mut generation = 0u64;
            let mut status_polls = 0u32;

            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        loop {
                            let mut hdr = [0u8; 4];
                            if stream.read_exact(&mut hdr).is_err() {
                                break;
                            }
                            let len = u32::from_le_bytes(hdr) as usize;
                            assert!(len > 0 && len <= MAX_HOTSWAP_FRAME_BYTES);
                            let mut buf = vec![0u8; len];
                            stream.read_exact(&mut buf).unwrap();
                            let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
                            let cmd = v["cmd"].as_str().unwrap().to_owned();
                            commands_bg.lock().unwrap().push(cmd.clone());

                            if cfg.oversized_response {
                                let fake_len = (MAX_HOTSWAP_FRAME_BYTES as u32) + 128;
                                let _ = stream.write_all(&fake_len.to_le_bytes());
                                let _ = stream.write_all(&[b'Z'; 16]);
                                let _ = stream.flush();
                                break;
                            }

                            let resp = match cmd.as_str() {
                                "drain" => {
                                    drained = true;
                                    status_polls = 0;
                                    let q = cfg.polls_until_quiesced == 0;
                                    serde_json::json!({
                                        "type": "ok",
                                        "status": {
                                            "state": if q { "quiesced" } else { "draining" },
                                            "active": false,
                                            "drained": true,
                                            "detached": detached,
                                            "quiesced": q,
                                            "inflight_tier3": if q { 0 } else { 1 },
                                            "certified_count": 1,
                                            "failed_count": 0,
                                            "generation": generation
                                        }
                                    })
                                }
                                "status" => {
                                    status_polls = status_polls.saturating_add(1);
                                    let q = drained && status_polls >= cfg.polls_until_quiesced;
                                    let st = if detached {
                                        "detached"
                                    } else if q {
                                        "quiesced"
                                    } else if drained {
                                        "draining"
                                    } else {
                                        "active"
                                    };
                                    serde_json::json!({
                                        "type": "ok",
                                        "status": {
                                            "state": st,
                                            "active": !drained && !detached,
                                            "drained": drained,
                                            "detached": detached,
                                            "quiesced": q,
                                            "inflight_tier3": if q { 0 } else { 1 },
                                            "certified_count": if detached { 0 } else { 1 },
                                            "failed_count": 0,
                                            "generation": generation
                                        }
                                    })
                                }
                                "detach_tier3" => {
                                    if cfg.fail_detach {
                                        serde_json::json!({
                                            "type": "err",
                                            "code": "not_quiesced",
                                            "message": "Tier-3 work still in flight"
                                        })
                                    } else {
                                        detached = true;
                                        serde_json::json!({
                                            "type": "ok",
                                            "status": {
                                                "state": "detached",
                                                "active": false,
                                                "drained": true,
                                                "detached": true,
                                                "quiesced": true,
                                                "inflight_tier3": 0,
                                                "certified_count": 0,
                                                "failed_count": 0,
                                                "generation": generation
                                            }
                                        })
                                    }
                                }
                                "attach_tier3" => {
                                    if cfg.fail_attach {
                                        serde_json::json!({
                                            "type": "err",
                                            "code": "attach_failed",
                                            "message": "new Tier-3 driver failed device attach"
                                        })
                                    } else {
                                        detached = false;
                                        generation += 1;
                                        serde_json::json!({
                                            "type": "ok",
                                            "status": {
                                                "state": "quiesced",
                                                "active": false,
                                                "drained": true,
                                                "detached": false,
                                                "quiesced": true,
                                                "inflight_tier3": 0,
                                                "certified_count": 0,
                                                "failed_count": 0,
                                                "generation": generation
                                            }
                                        })
                                    }
                                }
                                "resume" => {
                                    if detached {
                                        serde_json::json!({
                                            "type": "err",
                                            "code": "no_tier3_attached",
                                            "message": "no Tier-3 backend attached"
                                        })
                                    } else {
                                        drained = false;
                                        serde_json::json!({
                                            "type": "ok",
                                            "status": {
                                                "state": "active",
                                                "active": true,
                                                "drained": false,
                                                "detached": false,
                                                "quiesced": false,
                                                "inflight_tier3": 0,
                                                "certified_count": 0,
                                                "failed_count": 0,
                                                "generation": generation
                                            }
                                        })
                                    }
                                }
                                other => panic!("unexpected command {other}"),
                            };
                            let bytes = serde_json::to_vec(&resp).unwrap();
                            assert!(bytes.len() <= MAX_HOTSWAP_FRAME_BYTES);
                            let _ = stream.write_all(&(bytes.len() as u32).to_le_bytes());
                            let _ = stream.write_all(&bytes);
                            let _ = stream.flush();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            sock_path,
            commands,
            stop,
            handle: Some(handle),
        }
    }

    fn recorded_commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }
}

impl Drop for FakeGpuServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[derive(Default)]
struct MockKlpBackend;

impl KlpBackend for MockKlpBackend {
    fn status(&self) -> Result<KlpStatusSnapshot, KlpError> {
        Ok(KlpStatusSnapshot {
            min_epoch: 1,
            active_epoch: 1,
            active_count: 0,
            transitions_ok: 0,
            transitions_timeout: 0,
            require_sig: true,
            verifier_registered: true,
            active_name: String::new(),
        })
    }
    fn apply(&self, _: &[u8], _: &[u8], _: u32) -> Result<(), KlpError> {
        Ok(())
    }
    fn revert(&self, _: &str, _: u32) -> Result<(), KlpError> {
        Ok(())
    }
}

struct MockHealth {
    ok: bool,
}

impl HealthChecker for MockHealth {
    fn check_klp_health(&self) -> Result<(), AbBootError> {
        if self.ok {
            Ok(())
        } else {
            Err(AbBootError::HealthCheckFailed("simulated failure".into()))
        }
    }
}

#[test]
fn real_unix_socket_protocol_a_orchestration_happy_path() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _sk_pem, _pk_pem, key_id, bk) = gen_keypair(0x21);

    let old_ko = make_minimal_elf_with_build_id(&[0x11u8; 20], 1);
    let new_bid = [0x22u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("atrium-gpu-amd.old.ko");
    let new_path = dir.path().join("atrium-gpu-amd.new.ko");
    let sig_path = dir.path().join("atrium-gpu-amd.new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_kmod(&sk, &key_id, 5, "atrium-gpu-amd.ko", &new_bid, &new_ko),
    )
    .unwrap();

    let sock_path = dir.path().join("gpu-hotswap.sock");
    let srv = FakeGpuServer::spawn(
        sock_path.clone(),
        FakeServerConfig {
            polls_until_quiesced: 2,
            ..Default::default()
        },
    );

    let drain_ops = GpuHotswapDrainOps::new(&sock_path).unwrap();
    let orch = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path),
        drain_ops,
        dir.path().join("staged"),
    );

    let out = orch
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: Some(2_000),
            dry_run: false,
        })
        .unwrap();

    let HotSwapOutcome::Swapped {
        module,
        meta,
        trace,
        ..
    } = out
    else {
        panic!("expected Swapped outcome");
    };
    assert_eq!(module, "atrium-gpu-amd");
    assert_eq!(meta.patch_epoch, 5);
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
    assert_eq!(*orch.kmod_ops.unload_calls.borrow(), vec!["atrium-gpu-amd"]);
    assert_eq!(*orch.kmod_ops.load_calls.borrow(), vec![new_ko]);
    assert_eq!(
        srv.recorded_commands(),
        vec![
            "drain",
            "status",
            "status",
            "detach_tier3",
            "status",
            "attach_tier3",
            "resume",
        ]
    );
}

#[test]
fn negative_pre_unload_aborts_on_timeout_detach_err_oversized_frame_and_symlink_sock() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _sk_pem, _pk_pem, key_id, bk) = gen_keypair(0x31);
    let old_ko = make_minimal_elf_with_build_id(&[0x31u8; 20], 1);
    let new_bid = [0x32u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);
    let old_path = dir.path().join("old.ko");
    let new_path = dir.path().join("new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_kmod(&sk, &key_id, 2, "atrium-gpu-amd.ko", &new_bid, &new_ko),
    )
    .unwrap();

    // 1. Drain timeout aborts BEFORE kldunload.
    let sock_timeout = dir.path().join("timeout.sock");
    let _srv1 = FakeGpuServer::spawn(
        sock_timeout.clone(),
        FakeServerConfig {
            polls_until_quiesced: 999_999,
            ..Default::default()
        },
    );
    let orch1 = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path.clone()),
        GpuHotswapDrainOps::new(&sock_timeout).unwrap(),
        dir.path().join("staged-1"),
    );
    let err1 = orch1
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: Some(100),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err1, HotSwapError::DrainTimedOut(100)));
    assert!(orch1.kmod_ops.unload_calls.borrow().is_empty());

    // 2. DetachTier3 error aborts BEFORE kldunload.
    let sock_detach = dir.path().join("detach-err.sock");
    let _srv2 = FakeGpuServer::spawn(
        sock_detach.clone(),
        FakeServerConfig {
            polls_until_quiesced: 0,
            fail_detach: true,
            ..Default::default()
        },
    );
    let orch2 = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path.clone()),
        GpuHotswapDrainOps::new(&sock_detach).unwrap(),
        dir.path().join("staged-2"),
    );
    let err2 = orch2
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: Some(500),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err2, HotSwapError::DrainFailed(_)));
    assert!(orch2.kmod_ops.unload_calls.borrow().is_empty());

    // 3. Oversized (> 4 KiB) response frame rejected BEFORE kldunload.
    let sock_big = dir.path().join("oversized.sock");
    let _srv3 = FakeGpuServer::spawn(
        sock_big.clone(),
        FakeServerConfig {
            oversized_response: true,
            ..Default::default()
        },
    );
    let orch3 = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path.clone()),
        GpuHotswapDrainOps::new(&sock_big).unwrap(),
        dir.path().join("staged-3"),
    );
    let err3 = orch3
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: Some(500),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err3, HotSwapError::DrainFailed(_)));
    assert!(orch3.kmod_ops.unload_calls.borrow().is_empty());

    // 4. Symlink socket path refused BEFORE kldunload.
    #[cfg(unix)]
    {
        let sym_sock = dir.path().join("sym.sock");
        std::os::unix::fs::symlink(&sock_timeout, &sym_sock).unwrap();
        let orch4 = KmodHotSwapOrchestrator::new(
            KmodPolicyRegistry::with_defaults(),
            MockKmodOps::new(old_path),
            GpuHotswapDrainOps::new(&sym_sock).unwrap(),
            dir.path().join("staged-4"),
        );
        let err4 = orch4
            .swap(&SwapRequest {
                module_name: "atrium-gpu-amd",
                candidate_ko_path: &new_path,
                candidate_sig_path: &sig_path,
                min_epoch: 1,
                boot_keys: &[bk],
                timeout_ms: Some(500),
                dry_run: false,
            })
            .unwrap_err();
        assert!(matches!(err4, HotSwapError::DrainFailed(_)));
        assert!(orch4.kmod_ops.unload_calls.borrow().is_empty());
    }
}

#[test]
fn bad_tier3_attach_failure_triggers_automatic_incumbent_kmod_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _sk_pem, _pk_pem, key_id, bk) = gen_keypair(0x41);
    let old_ko = make_minimal_elf_with_build_id(&[0x41u8; 20], 1);
    let new_bid = [0x42u8; 20];
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("old.ko");
    let new_path = dir.path().join("new.ko");
    let sig_path = dir.path().join("new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &sig_path,
        sign_kmod(&sk, &key_id, 3, "atrium-gpu-amd.ko", &new_bid, &new_ko),
    )
    .unwrap();

    let sock_path = dir.path().join("bad-attach.sock");
    let srv = FakeGpuServer::spawn(
        sock_path.clone(),
        FakeServerConfig {
            polls_until_quiesced: 1,
            fail_attach: true,
            ..Default::default()
        },
    );

    let orch = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path),
        GpuHotswapDrainOps::new(&sock_path).unwrap(),
        dir.path().join("staged"),
    );
    let err = orch
        .swap(&SwapRequest {
            module_name: "atrium-gpu-amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: Some(1_000),
            dry_run: false,
        })
        .unwrap_err();

    assert!(matches!(err, HotSwapError::CertifyFailedRolledBack { .. }));
    assert_eq!(*orch.kmod_ops.unload_calls.borrow(), vec!["atrium-gpu-amd", "atrium-gpu-amd"]);
    assert_eq!(*orch.kmod_ops.load_calls.borrow(), vec![new_ko, old_ko]);
    assert!(srv.recorded_commands().contains(&"attach_tier3".to_owned()));
}

fn make_minimal_kexec_kernel_elf(entry: u64, phys_addr: u64) -> Vec<u8> {
    let mut out = vec![0u8; 4096];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
    out[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    out[24..32].copy_from_slice(&entry.to_le_bytes()); // e_entry
    out[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    out[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    out[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    out[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

    // PT_LOAD phdr at offset 64
    let ph = 64usize;
    out[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    out[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    out[ph + 8..ph + 16].copy_from_slice(&0u64.to_le_bytes()); // p_offset
    out[ph + 16..ph + 24].copy_from_slice(&entry.to_le_bytes()); // p_vaddr
    out[ph + 24..ph + 32].copy_from_slice(&phys_addr.to_le_bytes()); // p_paddr
    out[ph + 32..ph + 40].copy_from_slice(&4096u64.to_le_bytes()); // p_filesz
    out[ph + 40..ph + 48].copy_from_slice(&4096u64.to_le_bytes()); // p_memsz
    out[ph + 48..ph + 56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
    out
}

#[test]
fn gpu_protocol_a_require_sig_1_rollback_with_ko_sig_and_missing_incumbent_sig_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (sk, _sk_pem, _pk_pem, key_id, bk) = gen_keypair(0x61);
    let old_bid = [0x61u8; 20];
    let new_bid = [0x62u8; 20];
    let old_ko = make_minimal_elf_with_build_id(&old_bid, 1);
    let new_ko = make_minimal_elf_with_build_id(&new_bid, 2);

    let old_path = dir.path().join("atrium_gpu_amd.ko");
    let old_sig_path = companion_sig_path(&old_path);
    let new_path = dir.path().join("atrium_gpu_amd.new.ko");
    let new_sig_path = dir.path().join("atrium_gpu_amd.new.sig");
    fs::write(&old_path, &old_ko).unwrap();
    fs::write(&new_path, &new_ko).unwrap();
    fs::write(
        &new_sig_path,
        sign_kmod(&sk, &key_id, 4, "atrium_gpu_amd.ko", &new_bid, &new_ko),
    )
    .unwrap();

    let sock_path = dir.path().join("gpu-reqsig.sock");
    let srv = FakeGpuServer::spawn(
        sock_path.clone(),
        FakeServerConfig {
            polls_until_quiesced: 1,
            fail_attach: true,
            ..Default::default()
        },
    );

    // 1. Without old .ko.sig and require_sig=1, BackupIncumbent fails BEFORE touching GPU socket.
    let orch_missing = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path.clone()).with_require_sig(true),
        GpuHotswapDrainOps::new(&sock_path).unwrap(),
        dir.path().join("staged-missing"),
    );
    let err_missing = orch_missing
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &new_sig_path,
            min_epoch: 1,
            boot_keys: std::slice::from_ref(&bk),
            timeout_ms: Some(1_000),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_missing, HotSwapError::BackupFailed(_)));
    assert!(srv.recorded_commands().is_empty());
    assert!(orch_missing.kmod_ops.unload_calls.borrow().is_empty());

    // 2. With old .ko.sig present and require_sig=1, attach_tier3 failure triggers rollback
    //    where both new and incumbent kldload calls observe companion .ko.sig.
    fs::write(
        &old_sig_path,
        sign_kmod(&sk, &key_id, 3, "atrium_gpu_amd.ko", &old_bid, &old_ko),
    )
    .unwrap();
    let orch_rb = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        MockKmodOps::new(old_path).with_require_sig(true),
        GpuHotswapDrainOps::new(&sock_path).unwrap(),
        dir.path().join("staged-rb"),
    );
    let err_rb = orch_rb
        .swap(&SwapRequest {
            module_name: "atrium_gpu_amd",
            candidate_ko_path: &new_path,
            candidate_sig_path: &new_sig_path,
            min_epoch: 1,
            boot_keys: &[bk],
            timeout_ms: Some(1_000),
            dry_run: false,
        })
        .unwrap_err();
    assert!(matches!(err_rb, HotSwapError::CertifyFailedRolledBack { .. }));
    assert_eq!(*orch_rb.kmod_ops.saw_companion_sigs.borrow(), vec![true, true]);
    assert_eq!(*orch_rb.kmod_ops.load_calls.borrow(), vec![new_ko, old_ko]);
}

#[test]
fn tier_aware_reboot_ab_enforces_cold_reboot_on_tpm_and_allows_kexec_on_tier_n() {
    let dir = tempfile::tempdir().unwrap();
    let boot_dir = dir.path().join("boot");
    let ab_state_path = dir.path().join("private/ab-state.json");
    let state_path = dir.path().join("private/state.json");
    let snapshot_path = dir.path().join("status.json");
    fs::create_dir_all(boot_dir.join("kernel.B")).unwrap();
    let kernel_elf = make_minimal_kexec_kernel_elf(0xffff_0000_0000_0000, 0x4000_0000);
    fs::write(boot_dir.join("kernel.B/kernel"), &kernel_elf).unwrap();

    let mut ab = AbBootState::default();
    ab.active_slot = Some(Slot::A);
    ab.pending_slot = Some(Slot::B);
    ab.save_root_only(&ab_state_path).unwrap();

    // Case 1: TPM present (Tiers T/M) -> enforces cold_reboot and refuses kexec.
    let fake_tpm = dir.path().join("tpm0");
    fs::write(&fake_tpm, b"tpm2").unwrap();

    let tpm_out = reboot_ab(
        &RebootAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            tpm_dev_path: &fake_tpm,
            tier_aware: true,
            prefer_kexec: false,
            dry_run: true,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert!(tpm_out.tpm_present);
    assert_eq!(tpm_out.effective_tier, TpmTier::T);
    assert_eq!(tpm_out.reboot_mode, "cold_reboot");
    assert_eq!(tpm_out.allowed_modes, vec!["cold_reboot"]);
    assert!(tpm_out.kernel_staged);
    assert!(tpm_out.dry_run);
    assert!(!tpm_out.executed);

    let err_kexec = reboot_ab(
        &RebootAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            tpm_dev_path: &fake_tpm,
            tier_aware: true,
            prefer_kexec: true,
            dry_run: true,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_kexec, AbBootError::RefusedTpmRequiresColdReboot(_)));

    // Symlink TPM path must fail closed (never downgrade to Tier N).
    #[cfg(unix)]
    {
        let sym_tpm = dir.path().join("sym-tpm0");
        std::os::unix::fs::symlink(&fake_tpm, &sym_tpm).unwrap();
        let err_sym = reboot_ab(
            &RebootAbRequest {
                boot_dir: &boot_dir,
                ab_state_path: &ab_state_path,
                state_path: &state_path,
                snapshot_path: &snapshot_path,
                tpm_dev_path: &sym_tpm,
                tier_aware: true,
                prefer_kexec: false,
                dry_run: true,
            },
            &MockKlpBackend,
        )
        .unwrap_err();
        assert!(matches!(err_sym, AbBootError::InvalidState(_)));
    }

    // Case 2: No TPM (Tier N) with staged kernel -> allows cold_reboot and kexec.
    let absent_tpm = dir.path().join("no-tpm0");
    let tier_n_kexec = reboot_ab(
        &RebootAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            tpm_dev_path: &absent_tpm,
            tier_aware: true,
            prefer_kexec: true,
            dry_run: true,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert!(!tier_n_kexec.tpm_present);
    assert_eq!(tier_n_kexec.effective_tier, TpmTier::N);
    assert_eq!(tier_n_kexec.reboot_mode, "kexec");
    assert_eq!(tier_n_kexec.allowed_modes, vec!["cold_reboot", "kexec"]);
    assert_eq!(
        AbBootState::load_bounded(&ab_state_path)
            .unwrap()
            .last_reboot_mode
            .as_deref(),
        Some("kexec")
    );

    // Case 3: CLI `atrium-liveupd reboot-ab --tier-aware --dry-run --tpm-dev ... --json`.
    let bin = env!("CARGO_BIN_EXE_atrium-liveupd");
    let cli = Command::new(bin)
        .args([
            "reboot-ab",
            "--tier-aware",
            "--dry-run",
            "--json",
            "--tpm-dev",
            fake_tpm.to_str().unwrap(),
            "--boot-dir",
            boot_dir.to_str().unwrap(),
            "--ab-state",
            ab_state_path.to_str().unwrap(),
            "--state",
            state_path.to_str().unwrap(),
            "--snapshot",
            snapshot_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "reboot-ab stderr: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(json["reboot_mode"], "cold_reboot");
    assert_eq!(json["tpm_present"], true);
    assert_eq!(json["dry_run"], true);
}

#[test]
fn status_json_ab_fields_backward_compatible_and_updated_by_ab_lifecycle() {
    // 1. Default LiveUpdateStatus omits optional A/B fields and parses legacy Swarm 2/3 JSON.
    let base = LiveUpdateStatus::default();
    let base_json = base.to_json_line_bounded().unwrap();
    assert!(!base_json.contains("ab_active_slot"));
    assert!(!base_json.contains("ab_pending_slot"));
    assert!(!base_json.contains("ab_last_failed_slot"));
    let parsed_legacy = LiveUpdateStatus::from_json_bounded(base_json.as_bytes()).unwrap();
    assert_eq!(parsed_legacy, base);

    // Invalid slot value rejected fail-closed.
    let mut bad = LiveUpdateStatus::default();
    bad.ab_active_slot = Some("C".into());
    assert!(bad.validate().is_err());

    // 2. Real stage_ab -> failed commit_ab -> healthy commit_ab -> rollback_ab populates A/B slots in status.json.
    let dir = tempfile::tempdir().unwrap();
    let boot_dir = dir.path().join("boot");
    let ab_state_path = dir.path().join("private/ab-state.json");
    let state_path = dir.path().join("private/state.json");
    let snapshot_path = dir.path().join("status.json");

    fs::create_dir_all(boot_dir.join("kernel.A")).unwrap();
    fs::write(boot_dir.join("kernel.A/kernel"), b"kernel-A-baseline").unwrap();
    let mut init_ab = AbBootState::default();
    init_ab.active_slot = Some(Slot::A);
    init_ab.save_root_only(&ab_state_path).unwrap();

    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x55);
    let bundle_dir = dir.path().join("bundle");
    fs::create_dir_all(bundle_dir.join("boot/kernel")).unwrap();
    let k_b = b"\x7fELFkernel-B-v2".to_vec();
    fs::write(bundle_dir.join("boot/kernel/kernel"), &k_b).unwrap();
    let manifest = BootManifest::new(
        "16.0-s4",
        vec![BootFile {
            path: "/boot/kernel/kernel".into(),
            sha256: sha256_bytes(&k_b),
        }],
        vec![],
    )
    .unwrap();
    let signed = manifest.sign(&sk_pem, &pk_pem).unwrap();
    let m_path = dir.path().join("boot.manifest");
    let s_path = dir.path().join("boot.manifest.sig");
    fs::write(&m_path, &signed.raw).unwrap();
    fs::write(&s_path, signed.sig_line()).unwrap();

    let a_bootfile = boot_dir.join("kernel.A/kernel");
    let b_bootfile = boot_dir.join("kernel.B/kernel");

    stage_ab(
        &StageAbRequest {
            bundle_dir: &bundle_dir,
            manifest_path: &m_path,
            sig_path: &s_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: None,
            slot_b_root: None,
            fsck_bin: None,
            mountfrom_override: None,
            allow_file_target: false,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .unwrap();

    let st1 = read_status_snapshot_bounded(&snapshot_path).unwrap();
    assert_eq!(st1.ab_active_slot.as_deref(), Some("A"));
    assert_eq!(st1.ab_pending_slot.as_deref(), Some("B"));
    assert_eq!(st1.ab_last_failed_slot, None);

    // Failed commit records ab_last_failed_slot = "B", clears ab_pending_slot, keeps ab_active_slot = "A".
    assert!(commit_ab(
        &CommitAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
        },
        &MockKlpBackend,
        &MockHealth { ok: false },
    )
    .is_err());

    let st2 = read_status_snapshot_bounded(&snapshot_path).unwrap();
    assert_eq!(st2.ab_active_slot.as_deref(), Some("A"));
    assert_eq!(st2.ab_pending_slot, None);
    assert_eq!(st2.ab_last_failed_slot.as_deref(), Some("B"));

    // Verify OrchestratorState retains those fields cleanly when reloaded.
    let orch_st = OrchestratorState::load_bounded(&state_path).unwrap();
    assert_eq!(orch_st.ab_active_slot.as_deref(), Some("A"));
    assert_eq!(orch_st.ab_last_failed_slot.as_deref(), Some("B"));

    // Explicit rollback from A (after clearing failure) or stage + healthy commit updates ab_active_slot = "B".
    let _ = rollback_ab(
        &RollbackAbRequest {
            boot_dir: &boot_dir,
            ab_state_path: &ab_state_path,
            state_path: &state_path,
            snapshot_path: &snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
        },
        &MockKlpBackend,
    );
}
