use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use atrium_ksig::{
    encode_envelope, encode_header, signing_digest_for_header, BootKey, SigKind, HEADER_SIGNED_END,
};
use atrium_liveupd::ab_boot::{
    collect_ab_status, commit_ab, rollback_ab, stage_ab, AbBootError, AbBootState,
    CommitAbOutcome, CommitAbRequest, HealthChecker, RebootMode, RollbackAbRequest, Slot,
    StageAbRequest, TpmTier, MAX_BUNDLE_TOTAL_BYTES,
};
use atrium_liveupd::klp_driver::{KlpBackend, KlpError, KlpStatusSnapshot};
use atrium_liveupd::sig::{derive_spki_key_id, parse_spki_pem_keys, sha256_bytes};
use atrium_liveupd::status::{read_status_snapshot_bounded, LiveUpdateStatus};
use opifex_catalog::boot::{BootFile, BootManifest};
use opifex_catalog::Root;
use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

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

    fn apply(&self, _elf: &[u8], _sig: &[u8], _timeout_ms: u32) -> Result<(), KlpError> {
        Ok(())
    }

    fn revert(&self, _name: &str, _timeout_ms: u32) -> Result<(), KlpError> {
        Ok(())
    }
}

struct MockHealthChecker {
    result: Result<(), String>,
}

impl MockHealthChecker {
    fn healthy() -> Self {
        Self { result: Ok(()) }
    }

    fn failing(msg: &str) -> Self {
        Self {
            result: Err(msg.to_owned()),
        }
    }
}

impl HealthChecker for MockHealthChecker {
    fn check_klp_health(&self) -> Result<(), AbBootError> {
        match &self.result {
            Ok(()) => Ok(()),
            Err(m) => Err(AbBootError::HealthCheckFailed(m.clone())),
        }
    }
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

fn build_test_root(boot_pk_pem: &str, plat_pk_pem: &str) -> Root {
    let (_, _, r1_pk, _, _) = gen_keypair(0x01);
    let (_, _, cat_pk, _, _) = gen_keypair(0x02);
    let toml = format!(
        "schema = \"atrium-catalog-root/1\"\n\
         name = \"Atrium\"\n\
         version = 1\n\
         expires = 2000000000\n\
         threshold = 1\n\
         \n[[key]]\npem = \"\"\"{r1_pk}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"{cat_pk}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"{plat_pk_pem}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n\
         \n[[key]]\npem = \"\"\"{boot_pk_pem}\"\"\"\nroles = [\"boot\"]\n"
    );
    Root::parse(&toml).unwrap()
}

struct BundleFixture {
    bundle_dir: PathBuf,
    manifest_path: PathBuf,
    sig_path: PathBuf,
    kernel_bytes: Vec<u8>,
}

fn create_signed_bundle(
    base: &Path,
    release: &str,
    sk_pem: &str,
    pk_pem: &str,
) -> BundleFixture {
    let bundle_dir = base.join(format!("bundle-{release}"));
    let kernel_dir = bundle_dir.join("boot").join("kernel");
    fs::create_dir_all(&kernel_dir).unwrap();

    let mut kernel_bytes = b"\x7fELFkernel-image-".to_vec();
    kernel_bytes.extend_from_slice(release.as_bytes());
    let kmod_bytes = format!("tessera-kmod-{release}").into_bytes();
    let hints_bytes = format!("linker-hints-{release}").into_bytes();

    fs::write(kernel_dir.join("kernel"), &kernel_bytes).unwrap();
    fs::write(kernel_dir.join("tessera_fs.ko"), &kmod_bytes).unwrap();
    fs::write(kernel_dir.join("linker.hints"), &hints_bytes).unwrap();

    let manifest = BootManifest::new(
        release,
        vec![
            BootFile {
                path: "/boot/kernel/kernel".into(),
                sha256: sha256_bytes(&kernel_bytes),
            },
            BootFile {
                path: "/boot/kernel/linker.hints".into(),
                sha256: sha256_bytes(&hints_bytes),
            },
            BootFile {
                path: "/boot/kernel/tessera_fs.ko".into(),
                sha256: sha256_bytes(&kmod_bytes),
            },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = manifest.sign(sk_pem, pk_pem).unwrap();

    let manifest_path = base.join(format!("boot-{release}.manifest"));
    let sig_path = base.join(format!("boot-{release}.manifest.sig"));
    fs::write(&manifest_path, &signed.raw).unwrap();
    fs::write(&sig_path, signed.sig_line()).unwrap();

    BundleFixture {
        bundle_dir,
        manifest_path,
        sig_path,
        kernel_bytes,
    }
}

struct TestPaths {
    boot_dir: PathBuf,
    ab_state_path: PathBuf,
    state_path: PathBuf,
    snapshot_path: PathBuf,
}

impl TestPaths {
    fn new(root: &Path) -> Self {
        Self {
            boot_dir: root.join("boot"),
            ab_state_path: root.join("var/db/atrium/liveupd/private/ab-state.json"),
            state_path: root.join("var/db/atrium/liveupd/private/state.json"),
            snapshot_path: root.join("var/db/atrium/liveupd/status.json"),
        }
    }

    fn seed_slot_a_active(&self, release: &str, sk_pem: &str, pk_pem: &str, root_dir: &Path, bk: &BootKey) {
        let fix = create_signed_bundle(root_dir, release, sk_pem, pk_pem);
        let req = StageAbRequest {
            bundle_dir: &fix.bundle_dir,
            manifest_path: &fix.manifest_path,
            sig_path: &fix.sig_path,
            boot_keys: std::slice::from_ref(bk),
            root: None,
            boot_dir: &self.boot_dir,
            ab_state_path: &self.ab_state_path,
            state_path: &self.state_path,
            snapshot_path: &self.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: Some("initial slot A install"),
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        };
        let out = stage_ab(&req, &MockKlpBackend).unwrap();
        assert_eq!(out.staged_slot, Slot::A);
        let a_bootfile = self.boot_dir.join("kernel.A/kernel");
        let commit_req = CommitAbRequest {
            boot_dir: &self.boot_dir,
            ab_state_path: &self.ab_state_path,
            state_path: &self.state_path,
            snapshot_path: &self.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            health_cmd: None,
        };
        let cout = commit_ab(&commit_req, &MockKlpBackend, &MockHealthChecker::healthy()).unwrap();
        assert!(matches!(cout, CommitAbOutcome::Committed { slot: Slot::A, .. }));
    }
}

#[test]
fn happy_path_stage_nextboot_healthy_commit_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, key_id, bk) = gen_keypair(0x11);
    let (_plat_sk, _plat_sk_pem, plat_pk_pem, _, _) = gen_keypair(0x12);
    let root = build_test_root(&pk_pem, &plat_pk_pem);

    // Seed slot A as currently active.
    paths.seed_slot_a_active("16.0-r1", &sk_pem, &pk_pem, dir.path(), &bk);

    // Stage release 16.0-r2 into inactive slot B (verifying against Root).
    let fix_b = create_signed_bundle(dir.path(), "16.0-r2", &sk_pem, &pk_pem);
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let stage_out = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_b.bundle_dir,
            manifest_path: &fix_b.manifest_path,
            sig_path: &fix_b.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: Some(&root),
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: Some("security kernel update"),
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();

    assert_eq!(stage_out.staged_slot, Slot::B);
    assert_eq!(stage_out.release, "16.0-r2");
    assert_eq!(stage_out.signer_key_id, key_id);
    assert_eq!(stage_out.reboot_mode, RebootMode::ColdReboot);
    assert_eq!(stage_out.file_count, 3);
    assert!(stage_out.status.reboot_required);
    assert!(stage_out
        .status
        .reboot_reason
        .contains("cold reboot required"));

    // Verify nextboot.conf exact format and permissions.
    let nb = fs::read_to_string(paths.boot_dir.join("nextboot.conf")).unwrap();
    assert_eq!(nb, "nextboot_enable=\"YES\"\nkernel=\"kernel.B\"\n");

    // Verify slot permissions and status.json / ab-state.json permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(paths.ab_state_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&paths.ab_state_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&paths.snapshot_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(paths.boot_dir.join("nextboot.conf"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(paths.boot_dir.join("kernel.B"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(paths.boot_dir.join("kernel.B/kernel"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(paths.boot_dir.join("kernel.B/tessera_fs.ko"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(paths.boot_dir.join("kernel.B/linker.hints"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }

    // Verify status.json schema intact & reboot_required=true.
    let snap = read_status_snapshot_bounded(&paths.snapshot_path).unwrap();
    assert!(snap.reboot_required);
    LiveUpdateStatus::from_json_bounded(&fs::read(&paths.snapshot_path).unwrap()).unwrap();

    // Simulate reboot into trial slot B and healthy commit-ab with /usr/bin/true health-cmd.
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let health_bin = Path::new("/usr/bin/true");
    let health_cmd = health_bin.exists().then_some(health_bin);
    let commit_out = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert_eq!(
        commit_out,
        CommitAbOutcome::Committed {
            slot: Slot::B,
            release: Some("16.0-r2".into())
        }
    );

    // Verify loader.conf.d/atrium-ab.conf promoted, nextboot.conf cleared, reboot_required=false.
    let ab_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert_eq!(ab_conf, "kernel=\"kernel.B\"\n");
    assert!(!paths.boot_dir.join("nextboot.conf").exists());

    let ab_st = AbBootState::load_bounded(&paths.ab_state_path).unwrap();
    assert_eq!(ab_st.active_slot, Some(Slot::B));
    assert_eq!(ab_st.pending_slot, None);

    let snap_after = read_status_snapshot_bounded(&paths.snapshot_path).unwrap();
    assert!(!snap_after.reboot_required);
    assert!(snap_after.reboot_reason.is_empty());

    // Verify Tier N marks optional kexec.
    let fix_a2 = create_signed_bundle(dir.path(), "16.0-r3", &sk_pem, &pk_pem);
    let tier_n_out = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_a2.bundle_dir,
            manifest_path: &fix_a2.manifest_path,
            sig_path: &fix_a2.sig_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(tier_n_out.staged_slot, Slot::A);
    assert_eq!(tier_n_out.reboot_mode, RebootMode::KexecOptional);
    assert!(tier_n_out.status.reboot_reason.contains("kexec optional"));
}

#[test]
fn stage_ab_supports_atrium_klp_sig_envelope_and_refuses_signature_and_hash_tamper() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (boot_sk, sk_pem, pk_pem, key_id, bk) = gen_keypair(0x21);
    let (plat_sk, plat_sk_pem, plat_pk_pem, _, plat_bk) = gen_keypair(0x22);
    let root = build_test_root(&pk_pem, &plat_pk_pem);

    let fix = create_signed_bundle(dir.path(), "16.0-r1", &sk_pem, &pk_pem);

    // 1. Tampered manifest text is refused.
    let bad_manifest = dir.path().join("bad.manifest");
    fs::write(
        &bad_manifest,
        fs::read_to_string(&fix.manifest_path)
            .unwrap()
            .replace("16.0-r1", "16.0-evil"),
    )
    .unwrap();
    let err_m = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix.bundle_dir,
            manifest_path: &bad_manifest,
            sig_path: &fix.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: Some(&root),
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_m, AbBootError::Signature(_)));
    assert!(!paths.boot_dir.join("nextboot.conf").exists());

    // 2. Platform key signing boot.manifest is refused by Root role check.
    let manifest_text = fs::read_to_string(&fix.manifest_path).unwrap();
    let parsed_m = BootManifest::parse(&manifest_text).unwrap();
    let plat_signed = parsed_m.sign(&plat_sk_pem, &plat_pk_pem).unwrap();
    let plat_sig_path = dir.path().join("plat.sig");
    fs::write(&plat_sig_path, plat_signed.sig_line()).unwrap();
    let err_role = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix.bundle_dir,
            manifest_path: &fix.manifest_path,
            sig_path: &plat_sig_path,
            boot_keys: &[plat_bk],
            root: Some(&root),
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_role, AbBootError::Signature(_)));

    // 3. Tampered file bytes in bundle-dir fail SHA-256 verification before slot swap.
    let kpath = fix.bundle_dir.join("boot/kernel/tessera_fs.ko");
    let orig_kmod = fs::read(&kpath).unwrap();
    fs::write(&kpath, b"evil-tampered-kmod").unwrap();
    let err_hash = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix.bundle_dir,
            manifest_path: &fix.manifest_path,
            sig_path: &fix.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_hash, AbBootError::HashMismatch(_)));
    assert!(!paths.boot_dir.join("kernel.A").exists());
    // Restore original kmod bytes.
    fs::write(&kpath, orig_kmod).unwrap();

    // 4. atrium-klp-sig/1 envelope over boot.manifest also verifies cleanly with boot key.
    let manifest_bytes = fs::read(&fix.manifest_path).unwrap();
    let sha = sha256_bytes(&manifest_bytes);
    let bid = [0x44u8; 20];
    let mut hdr = [0u8; HEADER_SIGNED_END];
    encode_header(
        SigKind::Klp,
        1,
        b"boot.manifest",
        &bid,
        manifest_bytes.len() as u64,
        &sha,
        key_id.as_bytes(),
        &mut hdr,
    )
    .unwrap();
    let digest = signing_digest_for_header(&hdr);
    let sig: Signature = boot_sk.sign_prehash(&digest).unwrap();
    let env = encode_envelope(
        SigKind::Klp,
        1,
        b"boot.manifest",
        &bid,
        manifest_bytes.len() as u64,
        &sha,
        key_id.as_bytes(),
        sig.to_der().as_bytes(),
    )
    .unwrap();
    let klp_sig_path = dir.path().join("boot.manifest.klp.sig");
    fs::write(&klp_sig_path, &env).unwrap();

    let out = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix.bundle_dir,
            manifest_path: &fix.manifest_path,
            sig_path: &klp_sig_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::M,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(out.staged_slot, Slot::A);
    let _ = plat_sk;
}

#[test]
fn stage_ab_refuses_symlinks_setuid_traversal_and_oversized_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x31);

    // 1. Symlinked file inside bundle-dir is refused.
    #[cfg(unix)]
    {
        let fix = create_signed_bundle(dir.path(), "16.0-sym", &sk_pem, &pk_pem);
        let kpath = fix.bundle_dir.join("boot/kernel/kernel");
        let real_k = dir.path().join("real_kernel");
        fs::write(&real_k, &fix.kernel_bytes).unwrap();
        fs::remove_file(&kpath).unwrap();
        std::os::unix::fs::symlink(&real_k, &kpath).unwrap();

        let err = stage_ab(
            &StageAbRequest {
                bundle_dir: &fix.bundle_dir,
                manifest_path: &fix.manifest_path,
                sig_path: &fix.sig_path,
                boot_keys: std::slice::from_ref(&bk),
                root: None,
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some("/boot/kernel/kernel"),
                reason: None,
                tpm_tier: TpmTier::T,
                max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            },
            &MockKlpBackend,
        )
        .unwrap_err();
        assert!(matches!(err, AbBootError::UnsafeBundle(_)));
        assert!(!paths.boot_dir.join("kernel.A").exists());
    }

    // 2. Symlinked intermediate directory inside bundle-dir is refused.
    #[cfg(unix)]
    {
        let fix = create_signed_bundle(dir.path(), "16.0-symdir", &sk_pem, &pk_pem);
        let real_dir = dir.path().join("real_kdir");
        fs::create_dir_all(&real_dir).unwrap();
        let kdir = fix.bundle_dir.join("boot/kernel");
        for entry in fs::read_dir(&kdir).unwrap() {
            let e = entry.unwrap();
            fs::rename(e.path(), real_dir.join(e.file_name())).unwrap();
        }
        fs::remove_dir(&kdir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &kdir).unwrap();

        let err = stage_ab(
            &StageAbRequest {
                bundle_dir: &fix.bundle_dir,
                manifest_path: &fix.manifest_path,
                sig_path: &fix.sig_path,
                boot_keys: std::slice::from_ref(&bk),
                root: None,
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some("/boot/kernel/kernel"),
                reason: None,
                tpm_tier: TpmTier::T,
                max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            },
            &MockKlpBackend,
        )
        .unwrap_err();
        assert!(matches!(err, AbBootError::UnsafeBundle(_)));
    }

    // 3. Setuid / setgid bits on bundle file are refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fix = create_signed_bundle(dir.path(), "16.0-suid", &sk_pem, &pk_pem);
        let kpath = fix.bundle_dir.join("boot/kernel/kernel");
        let res = fs::set_permissions(&kpath, fs::Permissions::from_mode(0o4755));
        if res.is_ok() && (fs::metadata(&kpath).unwrap().permissions().mode() & 0o4000) != 0 {
            let err = stage_ab(
                &StageAbRequest {
                    bundle_dir: &fix.bundle_dir,
                    manifest_path: &fix.manifest_path,
                    sig_path: &fix.sig_path,
                    boot_keys: std::slice::from_ref(&bk),
                    root: None,
                    boot_dir: &paths.boot_dir,
                    ab_state_path: &paths.ab_state_path,
                    state_path: &paths.state_path,
                    snapshot_path: &paths.snapshot_path,
                    bootfile_override: Some("/boot/kernel/kernel"),
                    reason: None,
                    tpm_tier: TpmTier::T,
                    max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
                },
                &MockKlpBackend,
            )
            .unwrap_err();
            assert!(matches!(err, AbBootError::UnsafeBundle(_)));
        }
    }

    // 4. Oversized bundle exceeding max_bundle_bytes is refused cleanly.
    let fix_big = create_signed_bundle(dir.path(), "16.0-big", &sk_pem, &pk_pem);
    let err_big = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_big.bundle_dir,
            manifest_path: &fix_big.manifest_path,
            sig_path: &fix_big.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: 16,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_big, AbBootError::BundleTooLarge(_)));

    // 5. `..` traversal in manifest is rejected at parse time.
    let bad_trav = "atrium-boot-manifest/1\nrelease 16.0-trav\nfile /boot/kernel/../evil 0000000000000000000000000000000000000000000000000000000000000000\nfile /boot/kernel/kernel 0000000000000000000000000000000000000000000000000000000000000000\n";
    let trav_manifest = dir.path().join("trav.manifest");
    fs::write(&trav_manifest, bad_trav).unwrap();
    let err_trav = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_big.bundle_dir,
            manifest_path: &trav_manifest,
            sig_path: &fix_big.sig_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some("/boot/kernel/kernel"),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_trav, AbBootError::Manifest(_)));
}

#[test]
fn failed_health_check_preserves_fallback_and_subsequent_fallback_boot_clears_pending() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x41);

    paths.seed_slot_a_active("16.0-r1", &sk_pem, &pk_pem, dir.path(), &bk);
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");

    // Stage B.
    let fix_b = create_signed_bundle(dir.path(), "16.0-r2-bad", &sk_pem, &pk_pem);
    stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_b.bundle_dir,
            manifest_path: &fix_b.manifest_path,
            sig_path: &fix_b.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();

    // Trial boot into B fails KLP health check.
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let err = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::failing("kern.klp.verifier_registered=0, expected 1"),
    )
    .unwrap_err();
    assert!(matches!(err, AbBootError::HealthCheckFailed(_)));

    // loader.conf.d/atrium-ab.conf MUST still point to kernel.A!
    let ab_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert_eq!(ab_conf, "kernel=\"kernel.A\"\n");
    // nextboot.conf removed so next reboot restores fallback A.
    assert!(!paths.boot_dir.join("nextboot.conf").exists());

    let st = AbBootState::load_bounded(&paths.ab_state_path).unwrap();
    assert_eq!(st.active_slot, Some(Slot::A));
    assert_eq!(st.pending_slot, None);
    assert_eq!(st.last_failed_slot, Some(Slot::B));

    let snap = read_status_snapshot_bounded(&paths.snapshot_path).unwrap();
    assert!(snap.reboot_required);
    assert_eq!(
        snap.reboot_reason,
        "Trial slot failed health check; reboot to restore fallback slot"
    );

    // Attempting to stage while still booted in failed/uncommitted slot B MUST fail closed
    // so active fallback slot A cannot be overwritten.
    let fix_overwrite = create_signed_bundle(dir.path(), "16.0-r2-overwrite", &sk_pem, &pk_pem);
    let err_overwrite = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_overwrite.bundle_dir,
            manifest_path: &fix_overwrite.manifest_path,
            sig_path: &fix_overwrite.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(err_overwrite, AbBootError::InvalidState(_)));
    assert_eq!(
        fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap(),
        "kernel=\"kernel.A\"\n"
    );

    // Reboot back into fallback slot A -> commit-ab clears reboot_required.
    let after_fallback = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            health_cmd: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert_eq!(after_fallback, CommitAbOutcome::NoPending);
    let snap_clean = read_status_snapshot_bounded(&paths.snapshot_path).unwrap();
    assert!(!snap_clean.reboot_required);

    // Also test failing --health-cmd (/usr/bin/false) keeps fallback slot intact,
    // and test FallbackDetected when pending_slot is set but machine booted old active_slot A.
    let false_bin = Path::new("/usr/bin/false");
    if false_bin.exists() {
        let fix_b2 = create_signed_bundle(dir.path(), "16.0-r3-cmdfail", &sk_pem, &pk_pem);
        stage_ab(
            &StageAbRequest {
                bundle_dir: &fix_b2.bundle_dir,
                manifest_path: &fix_b2.manifest_path,
                sig_path: &fix_b2.sig_path,
                boot_keys: std::slice::from_ref(&bk),
                root: None,
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some(a_bootfile.to_str().unwrap()),
                reason: None,
                tpm_tier: TpmTier::T,
                max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            },
            &MockKlpBackend,
        )
        .unwrap();
        let err_cmd = commit_ab(
            &CommitAbRequest {
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some(b_bootfile.to_str().unwrap()),
                health_cmd: Some(false_bin),
            },
            &MockKlpBackend,
            &MockHealthChecker::healthy(),
        )
        .unwrap_err();
        assert!(matches!(err_cmd, AbBootError::HealthCheckFailed(_)));
        assert_eq!(
            fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap(),
            "kernel=\"kernel.A\"\n"
        );
    }

    // Stage B again, then boot old slot A directly -> FallbackDetected clears pending_slot.
    let fix_b3 = create_signed_bundle(dir.path(), "16.0-r4-skip", &sk_pem, &pk_pem);
    stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_b3.bundle_dir,
            manifest_path: &fix_b3.manifest_path,
            sig_path: &fix_b3.sig_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();
    let fb = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            health_cmd: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert_eq!(
        fb,
        CommitAbOutcome::FallbackDetected {
            active_slot: Some(Slot::A),
            skipped_pending_slot: Slot::B,
        }
    );
    let st_fb = AbBootState::load_bounded(&paths.ab_state_path).unwrap();
    assert_eq!(st_fb.active_slot, Some(Slot::A));
    assert_eq!(st_fb.pending_slot, None);
    assert_eq!(st_fb.last_fallback_from_slot, Some(Slot::B));
}

#[test]
fn explicit_rollback_requires_verified_fallback_kernel_and_switches_slot() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x51);

    paths.seed_slot_a_active("16.0-r1", &sk_pem, &pk_pem, dir.path(), &bk);
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");

    // Stage & commit B.
    let fix_b = create_signed_bundle(dir.path(), "16.0-r2", &sk_pem, &pk_pem);
    stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_b.bundle_dir,
            manifest_path: &fix_b.manifest_path,
            sig_path: &fix_b.sig_path,
            boot_keys: &[bk],
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        },
        &MockKlpBackend,
    )
    .unwrap();
    commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();

    // Tamper kernel.A/kernel on disk -> rollback-ab refuses!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let orig_a = fs::read(&a_bootfile).unwrap();
        fs::set_permissions(&a_bootfile, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&a_bootfile, b"corrupted-kernel-A").unwrap();
        let err_tamper = rollback_ab(
            &RollbackAbRequest {
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some(b_bootfile.to_str().unwrap()),
            },
            &MockKlpBackend,
        )
        .unwrap_err();
        assert!(matches!(
            err_tamper,
            AbBootError::RollbackIneligible(Slot::A, _)
        ));
        fs::write(&a_bootfile, orig_a).unwrap();
        fs::set_permissions(&a_bootfile, fs::Permissions::from_mode(0o555)).unwrap();
    }

    // Valid rollback from B -> A succeeds and sets loader.conf.d/atrium-ab.conf to kernel.A.
    let rb = rollback_ab(
        &RollbackAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(rb.target_slot, Slot::A);
    assert_eq!(rb.previous_slot, Some(Slot::B));
    assert!(!rb.cancelled_pending_only);
    assert!(rb.reboot_required);
    assert_eq!(
        fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap(),
        "kernel=\"kernel.A\"\n"
    );
    assert!(read_status_snapshot_bounded(&paths.snapshot_path)
        .unwrap()
        .reboot_required);

    // Reboot into A -> commit-ab clears rollback_pending and reboot_required=false.
    commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            health_cmd: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert!(!read_status_snapshot_bounded(&paths.snapshot_path)
        .unwrap()
        .reboot_required);

    // ab-status reports accurate state.
    let report = collect_ab_status(
        &paths.boot_dir,
        &paths.ab_state_path,
        Some(a_bootfile.to_str().unwrap()),
    )
    .unwrap();
    assert_eq!(report.booted_slot, Some(Slot::A));
    assert_eq!(report.active_slot, Some(Slot::A));
    assert_eq!(report.pending_slot, None);
    assert!(report.slot_a_present);
    assert!(report.slot_b_present);
}

#[test]
fn cli_stage_ab_rollback_ab_and_ab_status_json_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_atrium-liveupd");
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, _bk) = gen_keypair(0x61);
    let pk_path = dir.path().join("boot.pem");
    fs::write(&pk_path, &pk_pem).unwrap();

    let fix = create_signed_bundle(dir.path(), "16.0-cli1", &sk_pem, &pk_pem);

    let stage = Command::new(bin)
        .args([
            "stage-ab",
            "--bundle-dir",
            fix.bundle_dir.to_str().unwrap(),
            "--manifest",
            fix.manifest_path.to_str().unwrap(),
            "--sig",
            fix.sig_path.to_str().unwrap(),
            "--boot-key",
            pk_path.to_str().unwrap(),
            "--boot-dir",
            paths.boot_dir.to_str().unwrap(),
            "--ab-state",
            paths.ab_state_path.to_str().unwrap(),
            "--state",
            paths.state_path.to_str().unwrap(),
            "--snapshot",
            paths.snapshot_path.to_str().unwrap(),
            "--bootfile",
            "/boot/kernel/kernel",
            "--tpm-tier",
            "N",
        ])
        .output()
        .unwrap();
    assert!(
        stage.status.success(),
        "stage-ab stderr: {}",
        String::from_utf8_lossy(&stage.stderr)
    );

    let status = Command::new(bin)
        .args([
            "ab-status",
            "--json",
            "--boot-dir",
            paths.boot_dir.to_str().unwrap(),
            "--ab-state",
            paths.ab_state_path.to_str().unwrap(),
            "--bootfile",
            "/boot/kernel/kernel",
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["pending_slot"], "A");
    assert_eq!(json["reboot_mode"], "kexec_optional");
    assert_eq!(json["nextboot_present"], true);
    assert_eq!(json["slot_a_present"], true);

    // Cancel pending trial via rollback-ab CLI.
    let rb = Command::new(bin)
        .args([
            "rollback-ab",
            "--boot-dir",
            paths.boot_dir.to_str().unwrap(),
            "--ab-state",
            paths.ab_state_path.to_str().unwrap(),
            "--state",
            paths.state_path.to_str().unwrap(),
            "--snapshot",
            paths.snapshot_path.to_str().unwrap(),
            "--bootfile",
            "/boot/kernel/kernel",
        ])
        .output()
        .unwrap();
    assert!(
        rb.status.success(),
        "rollback-ab stderr: {}",
        String::from_utf8_lossy(&rb.stderr)
    );
    assert!(!paths.boot_dir.join("nextboot.conf").exists());
    assert!(!read_status_snapshot_bounded(&paths.snapshot_path)
        .unwrap()
        .reboot_required);
}
