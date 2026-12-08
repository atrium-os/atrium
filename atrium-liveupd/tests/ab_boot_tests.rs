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
use opifex_catalog::cas::{
    chunk_stream_to_store, encode_chunk, ChunkEncoding, FastCdcParams,
};
use opifex_catalog::Root;
use sha2::{Digest, Sha256};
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
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert_eq!(
        commit_out,
        CommitAbOutcome::Committed {
            slot: Slot::B,
            release: Some("16.0-r2".into()),
            base_refreshed: false,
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
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
        let err_cmd = commit_ab(
            &CommitAbRequest {
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some(b_bootfile.to_str().unwrap()),
                health_cmd: Some(false_bin),
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
    let fb = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
    commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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
            mountfrom_override: None,
            opifex_bin: None,
            skip_refresh_base: true,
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

fn create_signed_bundle_with_rootfs(
    root_dir: &Path,
    release: &str,
    rootfs_bytes: &[u8],
    fstype: &str,
    mount_options: &str,
    sk_pem: &str,
    pk_pem: &str,
) -> (BundleFixture, PathBuf, String) {
    let fix = create_signed_bundle(root_dir, release, sk_pem, pk_pem);
    let rfs_img = root_dir.join(format!("rootfs-{release}.img"));
    fs::write(&rfs_img, rootfs_bytes).unwrap();
    let rfs_sha = hex::encode(sha256_bytes(rootfs_bytes));
    let rfs_manifest_text = format!(
        "atrium-rootfs-manifest/1\nrelease {release}\nfstype {fstype}\nsha256 {rfs_sha}\nsize {}\nmount_options {mount_options}\n",
        rootfs_bytes.len()
    );
    let kdir = fix.bundle_dir.join("boot").join("kernel");
    fs::write(kdir.join("rootfs.manifest"), rfs_manifest_text.as_bytes()).unwrap();

    let manifest = BootManifest::new(
        release,
        vec![
            BootFile {
                path: "/boot/kernel/kernel".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("kernel")).unwrap()),
            },
            BootFile {
                path: "/boot/kernel/linker.hints".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("linker.hints")).unwrap()),
            },
            BootFile {
                path: "/boot/kernel/rootfs.manifest".into(),
                sha256: sha256_bytes(rfs_manifest_text.as_bytes()),
            },
            BootFile {
                path: "/boot/kernel/tessera_fs.ko".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("tessera_fs.ko")).unwrap()),
            },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = manifest.sign(sk_pem, pk_pem).unwrap();
    fs::write(&fix.manifest_path, &signed.raw).unwrap();
    fs::write(&fix.sig_path, signed.sig_line()).unwrap();
    (fix, rfs_img, rfs_sha)
}

#[test]
fn lockstep_rootfs_stage_commit_refresh_base_and_rollback() {
    use atrium_liveupd::ab_boot::collect_ab_status;

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x55);

    let root_a_img = dir.path().join("atrium-root-a.img");
    let root_b_img = dir.path().join("atrium-root-b.img");
    let v1_bytes = b"atrium-tessera-v1-world-payload-0123456789";
    let v2_bytes = b"atrium-tessera-v2-world-payload-9876543210-extra";
    fs::write(&root_a_img, v1_bytes).unwrap();
    fs::write(&root_b_img, vec![0u8; 4096]).unwrap();

    // Seed slot A active.
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    // Stage lockstep v2 kernel + rootfs into slot B (allow_file_target=true for unit test).
    let (fix_b, v2_img, v2_sha) = create_signed_bundle_with_rootfs(
        dir.path(),
        "16.0-v2",
        v2_bytes,
        "tessera",
        "rw",
        &sk_pem,
        &pk_pem,
    );
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let a_dev = root_a_img.to_str().unwrap();
    let b_dev = root_b_img.to_str().unwrap();
    let mf_a = format!("tessera:{a_dev}");
    let mf_b = format!("tessera:{b_dev}");

    // Mock opifex & fsck scripts recording invocations.
    let marker = dir.path().join("opifex_refresh.called");
    let opifex_sh = dir.path().join("mock-opifex.sh");
    fs::write(
        &opifex_sh,
        format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > \"{}\"\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&opifex_sh, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = stage_ab(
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
            reason: Some("lockstep v2"),
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: Some(&v2_img),
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(out.staged_slot, Slot::B);
    assert_eq!(&fs::read(&root_b_img).unwrap()[..v2_bytes.len()], v2_bytes);
    assert!(paths.boot_dir.join("kernel.B/boot.manifest").is_file());
    assert!(paths.boot_dir.join("kernel.B/boot.manifest.sig").is_file());

    let nb = fs::read_to_string(paths.boot_dir.join("nextboot.conf")).unwrap();
    assert_eq!(
        nb,
        format!(
            "nextboot_enable=\"YES\"\nkernel=\"kernel.B\"\nvfs.root.mountfrom=\"tessera:{b_dev}\"\nvfs.root.mountfrom.options=\"rw\"\n"
        )
    );

    // Mismatched mountfrom on commit-ab MUST fail health check and preserve atrium-ab.conf=kernel.A.
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let bad_commit = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: Some(&mf_a),
            opifex_bin: Some(&opifex_sh),
            skip_refresh_base: false,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    );
    assert!(bad_commit.is_err());
    assert!(!marker.exists());

    // Re-stage slot B after failed trial, then commit cleanly with matching mountfrom.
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
            reason: Some("lockstep v2 retry"),
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: Some(&v2_img),
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .unwrap();

    let good_commit = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: Some(&mf_b),
            opifex_bin: Some(&opifex_sh),
            skip_refresh_base: false,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    assert_eq!(
        good_commit,
        CommitAbOutcome::Committed {
            slot: Slot::B,
            release: Some("16.0-v2".into()),
            base_refreshed: true,
        }
    );
    assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "refresh-base");
    let ab_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert_eq!(
        ab_conf,
        format!(
            "kernel=\"kernel.B\"\nvfs.root.mountfrom=\"tessera:{b_dev}\"\nvfs.root.mountfrom.options=\"rw\"\n"
        )
    );

    let ab_rep = collect_ab_status(&paths.boot_dir, &paths.ab_state_path, Some(b_bootfile.to_str().unwrap())).unwrap();
    assert_eq!(
        ab_rep.slot_b.unwrap().rootfs_sha256.as_deref(),
        Some(v2_sha.as_str())
    );

    // Explicit rollback restores BOTH kernel.A AND vfs.root.mountfrom for Slot A.
    rollback_ab(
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
    let rb_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert_eq!(
        rb_conf,
        format!(
            "kernel=\"kernel.A\"\nvfs.root.mountfrom=\"tessera:{a_dev}\"\nvfs.root.mountfrom.options=\"rw\"\n"
        )
    );
}

#[test]
fn lockstep_rootfs_fail_closed_negative_controls() {
    use atrium_liveupd::ab_boot::RootfsManifest;

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x56);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    let root_a_img = dir.path().join("a.img");
    let root_b_img = dir.path().join("b.img");
    let orig_b = b"ORIGINAL-B-UNTOUCHED";
    fs::write(&root_a_img, b"A").unwrap();
    fs::write(&root_b_img, orig_b).unwrap();

    let (fix_b, v2_img, _v2_sha) = create_signed_bundle_with_rootfs(
        dir.path(),
        "16.0-v2",
        b"NEW-V2-PAYLOAD",
        "tessera",
        "rw",
        &sk_pem,
        &pk_pem,
    );
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let a_dev = root_a_img.to_str().unwrap();
    let b_dev = root_b_img.to_str().unwrap();

    // 1. Refuse overwriting currently booted device (`mountfrom_override` matches target slot B).
    let mf_b = format!("tessera:{b_dev}");
    let err_mounted = stage_ab(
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
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: Some(&v2_img),
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_b),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    );
    assert!(err_mounted.is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);
    assert!(!paths.boot_dir.join("nextboot.conf").exists());

    // 2. Refuse tampered rootfs image (hash mismatch) before writing target slot.
    let bad_img = dir.path().join("tampered.img");
    fs::write(&bad_img, b"TAMPER-PAYLOAD").unwrap();
    let mf_a = format!("tessera:{a_dev}");
    let err_tamper = stage_ab(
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
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: Some(&bad_img),
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    );
    assert!(err_tamper.is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);
    assert!(!paths.boot_dir.join("kernel.B").exists());

    // 3. RootfsManifest parser rejects bad fstype, quotes, or unknown keys.
    assert!(RootfsManifest::parse(
        b"atrium-rootfs-manifest/1\nrelease 16.0\nfstype ext4\nsha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 1024\n"
    ).is_err());
    assert!(RootfsManifest::parse(
        b"atrium-rootfs-manifest/1\nrelease 16.0\nfstype tessera\nsha256 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 1024\nmount_options rw;rm\n"
    ).is_err());
}

fn create_signed_chunked_bundle(
    root_dir: &Path,
    release: &str,
    full_bytes: &[u8],
    chunk_size: usize,
    override_full_sha: Option<String>,
    sk_pem: &str,
    pk_pem: &str,
) -> (BundleFixture, PathBuf, String) {
    let fix = create_signed_bundle(root_dir, release, sk_pem, pk_pem);
    let chunks_dir = root_dir.join(format!("chunks-{release}"));
    fs::create_dir_all(&chunks_dir).unwrap();

    let full_sha = override_full_sha.unwrap_or_else(|| hex::encode(sha256_bytes(full_bytes)));
    let mut rfs_txt = format!(
        "atrium-rootfs-manifest/1\nrelease {release}\nfstype tessera\nsha256 {full_sha}\nsize {}\nmount_options rw\nchunk_size {chunk_size}\n",
        full_bytes.len()
    );
    for (idx, chunk) in full_bytes.chunks(chunk_size).enumerate() {
        let cpath = chunks_dir.join(format!("chunk-{idx:04}.bin"));
        fs::write(&cpath, chunk).unwrap();
        let csha = hex::encode(sha256_bytes(chunk));
        rfs_txt.push_str(&format!("chunk {idx} {} {csha}\n", chunk.len()));
    }

    let kdir = fix.bundle_dir.join("boot").join("kernel");
    fs::write(kdir.join("rootfs.manifest"), rfs_txt.as_bytes()).unwrap();
    let manifest = BootManifest::new(
        release,
        vec![
            BootFile {
                path: "/boot/kernel/kernel".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("kernel")).unwrap()),
            },
            BootFile {
                path: "/boot/kernel/linker.hints".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("linker.hints")).unwrap()),
            },
            BootFile {
                path: "/boot/kernel/rootfs.manifest".into(),
                sha256: sha256_bytes(rfs_txt.as_bytes()),
            },
            BootFile {
                path: "/boot/kernel/tessera_fs.ko".into(),
                sha256: sha256_bytes(&fs::read(kdir.join("tessera_fs.ko")).unwrap()),
            },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = manifest.sign(sk_pem, pk_pem).unwrap();
    fs::write(&fix.manifest_path, &signed.raw).unwrap();
    fs::write(&fix.sig_path, signed.sig_line()).unwrap();
    (fix, chunks_dir, full_sha)
}

#[test]
fn lockstep_chunked_rootfs_stage_commit_and_rollback() {
    use atrium_liveupd::ab_boot::collect_ab_status;

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x61);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    let root_a_img = dir.path().join("atrium-root-a.img");
    let root_b_img = dir.path().join("atrium-root-b.img");
    fs::write(&root_a_img, b"V1-SLOT-A-ROOTFS").unwrap();
    fs::write(&root_b_img, vec![0u8; 4096]).unwrap();

    // 2.5 MiB image split into 1 MiB + 1 MiB + 512 KiB chunks.
    let chunk_size = 1024 * 1024;
    let total_len = 2 * chunk_size + 512 * 1024;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    let (fix_b, chunks_dir, v2_sha) = create_signed_chunked_bundle(
        dir.path(),
        "16.0-v2-chunked",
        &payload,
        chunk_size,
        None,
        &sk_pem,
        &pk_pem,
    );

    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let a_dev = root_a_img.to_str().unwrap();
    let b_dev = root_b_img.to_str().unwrap();
    let mf_a = format!("tessera:{a_dev}");
    let mf_b = format!("tessera:{b_dev}");

    let staged = stage_ab(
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
            reason: Some("chunked rootfs upgrade"),
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: Some(&chunks_dir),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(staged.staged_slot, Slot::B);
    assert_eq!(fs::read(&root_b_img).unwrap(), payload);

    // Simulate booted Slot B commit and subsequent rollback.
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let committed = commit_ab(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            mountfrom_override: Some(&mf_b),
            opifex_bin: None,
            skip_refresh_base: true,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
    )
    .unwrap();
    match committed {
        CommitAbOutcome::Committed { slot, .. } => assert_eq!(slot, Slot::B),
        other => panic!("expected Committed, got {other:?}"),
    }

    let st = collect_ab_status(
        &paths.boot_dir,
        &paths.ab_state_path,
        Some(b_bootfile.to_str().unwrap()),
    )
    .unwrap();
    assert_eq!(st.active_slot, Some(Slot::B));
    assert_eq!(
        st.slot_b.and_then(|m| m.rootfs_sha256),
        Some(v2_sha)
    );

    rollback_ab(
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
    let rb_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert!(rb_conf.contains("kernel=\"kernel.A\""));
    assert!(rb_conf.contains(&format!("vfs.root.mountfrom=\"tessera:{a_dev}\"")));
}

#[test]
fn lockstep_chunked_rootfs_negative_controls() {
    use atrium_liveupd::ab_boot::RootfsManifest;

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x62);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    let root_a_img = dir.path().join("a.img");
    let root_b_img = dir.path().join("b.img");
    let orig_b = b"ORIGINAL-CHUNKED-B-UNTOUCHED";
    fs::write(&root_a_img, b"A").unwrap();
    fs::write(&root_b_img, orig_b).unwrap();

    let chunk_size = 1024 * 1024;
    let payload = vec![0x5a_u8; 2 * chunk_size + 4096];
    let (fix_b, chunks_dir, _) = create_signed_chunked_bundle(
        dir.path(),
        "16.0-v2-bad",
        &payload,
        chunk_size,
        None,
        &sk_pem,
        &pk_pem,
    );
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let a_dev = root_a_img.to_str().unwrap();
    let b_dev = root_b_img.to_str().unwrap();
    let mf_a = format!("tessera:{a_dev}");

    // 1. Refuse passing both rootfs_image and rootfs_chunks_dir.
    let dummy_img = dir.path().join("dummy.img");
    fs::write(&dummy_img, b"x").unwrap();
    assert!(stage_ab(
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
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: Some(&dummy_img),
            rootfs_chunks_dir: Some(&chunks_dir),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());

    // 2. Tamper 1 byte in chunk-0001.bin -> refused before modifying root_b_img or kernel.B.
    let c1_path = chunks_dir.join("chunk-0001.bin");
    let orig_c1 = fs::read(&c1_path).unwrap();
    let mut bad_c1 = orig_c1.clone();
    bad_c1[17] ^= 0xff;
    fs::write(&c1_path, &bad_c1).unwrap();
    assert!(stage_ab(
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
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: Some(&chunks_dir),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);
    assert!(!paths.boot_dir.join("kernel.B").exists());

    // 3. Symlink chunk refused.
    #[cfg(unix)]
    {
        fs::remove_file(&c1_path).unwrap();
        let target_c1 = dir.path().join("real-c1.bin");
        fs::write(&target_c1, &orig_c1).unwrap();
        std::os::unix::fs::symlink(&target_c1, &c1_path).unwrap();
        assert!(stage_ab(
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
                tpm_tier: TpmTier::N,
                max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
                rootfs_image: None,
                rootfs_chunks_dir: Some(&chunks_dir),
                rootfs_cas_index: None,
                rootfs_cas_store: None,
                rootfs_seed: None,
                slot_a_root: Some(a_dev),
                slot_b_root: Some(b_dev),
                fsck_bin: None,
                mountfrom_override: Some(&mf_a),
                allow_file_target: true,
            staged_fde_rootfs: false,
            },
            &MockKlpBackend,
        )
        .is_err());
        fs::remove_file(&c1_path).unwrap();
        fs::write(&c1_path, &orig_c1).unwrap();
    }

    // 4. Missing chunk refused.
    let c2_path = chunks_dir.join("chunk-0002.bin");
    fs::remove_file(&c2_path).unwrap();
    assert!(stage_ab(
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
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: Some(&chunks_dir),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());

    // 5. Combined SHA-256 mismatch refused even when each chunk matches its own SHA.
    let wrong_sha = "f".repeat(64);
    let (fix_mismatch, bad_chunks_dir, _) = create_signed_chunked_bundle(
        dir.path(),
        "16.0-v2-sha-mismatch",
        &payload,
        chunk_size,
        Some(wrong_sha),
        &sk_pem,
        &pk_pem,
    );
    assert!(stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_mismatch.bundle_dir,
            manifest_path: &fix_mismatch.manifest_path,
            sig_path: &fix_mismatch.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: Some(&bad_chunks_dir),
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);

    // 6. Manifest validation rejects non-contiguous chunks, missing chunk_size, unaligned chunk_size.
    let z = "0".repeat(64);
    assert!(RootfsManifest::parse(
        format!("atrium-rootfs-manifest/1\nrelease 16.0\nfstype tessera\nsha256 {z}\nsize 1048576\nchunk_size 1048576\nchunk 1 1048576 {z}\n").as_bytes()
    ).is_err());
    assert!(RootfsManifest::parse(
        format!("atrium-rootfs-manifest/1\nrelease 16.0\nfstype tessera\nsha256 {z}\nsize 1048576\nchunk 0 1048576 {z}\n").as_bytes()
    ).is_err());
    assert!(RootfsManifest::parse(
        format!("atrium-rootfs-manifest/1\nrelease 16.0\nfstype tessera\nsha256 {z}\nsize 1048577\nchunk_size 1048577\nchunk 0 1048577 {z}\n").as_bytes()
    ).is_err());
}

#[test]
fn lockstep_cas_delta_rootfs_stage_seed_bitrot_and_negative_controls() {
    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x63);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    let root_a_img = dir.path().join("root-a.raw");
    let root_b_img = dir.path().join("root-b.raw");
    // Build a deterministic 2.5 MiB v1 rootfs and a v2 rootfs where only 24 KiB near the middle changes.
    let mut v1_bytes = vec![0u8; 2_560 * 1024];
    let mut s = 0x55aa_1234_9876_fedcu64;
    for b in &mut v1_bytes {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = (s >> 16) as u8;
    }
    let mut v2_bytes = v1_bytes.clone();
    for (idx, b) in v2_bytes[1_200 * 1024..1_224 * 1024].iter_mut().enumerate() {
        *b ^= ((idx.wrapping_mul(17).wrapping_add(31)) & 0xff) as u8;
    }

    fs::write(&root_a_img, &v1_bytes).unwrap();
    let orig_b = vec![0xEEu8; v2_bytes.len()];
    fs::write(&root_b_img, &orig_b).unwrap();

    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let a_dev = root_a_img.to_str().unwrap();
    let b_dev = root_b_img.to_str().unwrap();
    let mf_a = format!("ufs:{a_dev}");

    // Pack v2 into a CAS store + canonical .casidx.
    let cas_store = dir.path().join("cas-store");
    let (cas_idx, _) = chunk_stream_to_store(
        std::io::Cursor::new(&v2_bytes),
        &cas_store,
        FastCdcParams::default(),
        ChunkEncoding::Deflate,
        16 * 1024 * 1024,
    )
    .unwrap();
    let cas_idx_text = cas_idx.to_canonical_string();
    let cas_idx_sha = hex::encode(Sha256::digest(cas_idx_text.as_bytes()));
    let cas_idx_path = dir.path().join("v2.casidx");
    fs::write(&cas_idx_path, cas_idx_text.as_bytes()).unwrap();

    // Sign v2 boot.manifest with rootfs.manifest naming cas_index_sha256 + cas_index_size.
    let fix_v2 = create_signed_bundle(dir.path(), "16.0-v2", &sk_pem, &pk_pem);
    let kdir = fix_v2.bundle_dir.join("boot/kernel");
    let v2_sha = hex::encode(Sha256::digest(&v2_bytes));
    let rm_text = format!(
        "atrium-rootfs-manifest/1\nrelease 16.0-v2\nfstype ufs\nsha256 {v2_sha}\nsize {}\nmount_options rw\ncas_index_sha256 {cas_idx_sha}\ncas_index_size {}\n",
        v2_bytes.len(),
        cas_idx_text.len()
    );
    fs::write(kdir.join("rootfs.manifest"), rm_text.as_bytes()).unwrap();
    let bm = BootManifest::new(
        "16.0-v2",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: sha256_bytes(&fs::read(kdir.join("kernel")).unwrap()) },
            BootFile { path: "/boot/kernel/linker.hints".into(), sha256: sha256_bytes(&fs::read(kdir.join("linker.hints")).unwrap()) },
            BootFile { path: "/boot/kernel/rootfs.manifest".into(), sha256: sha256_bytes(rm_text.as_bytes()) },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: sha256_bytes(&fs::read(kdir.join("tessera_fs.ko")).unwrap()) },
        ],
        vec!["kern.hz".into()],
    )
    .unwrap();
    let signed = bm.sign(&sk_pem, &pk_pem).unwrap();
    fs::write(&fix_v2.manifest_path, &signed.raw).unwrap();
    fs::write(&fix_v2.sig_path, signed.sig_line()).unwrap();

    // 1. Negative control: CAS index SHA mismatch against signed rootfs.manifest refused BEFORE touching Slot B.
    let bad_idx_path = dir.path().join("bad.casidx");
    fs::write(&bad_idx_path, cas_idx_text.as_bytes()).unwrap();
    let mut wrong_idx_bytes = fs::read(&bad_idx_path).unwrap();
    let last_i = wrong_idx_bytes.len() - 2;
    wrong_idx_bytes[last_i] = if wrong_idx_bytes[last_i] == b'a' { b'b' } else { b'a' };
    fs::write(&bad_idx_path, &wrong_idx_bytes).unwrap();
    assert!(stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: Some(&bad_idx_path),
            rootfs_cas_store: Some(&cas_store),
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);
    assert!(!paths.boot_dir.join("nextboot.conf").exists());

    // 2. Negative control: decompression bomb in missing CAS chunk refused BEFORE touching Slot B.
    let v1_cuts = opifex_catalog::cas::fastcdc_split(&v1_bytes, FastCdcParams::default()).unwrap();
    let v1_hashes: std::collections::HashSet<[u8; 32]> = v1_cuts
        .iter()
        .map(|&(a, b)| sha256_bytes(&v1_bytes[a..b]))
        .collect();
    let missing_chunk = cas_idx
        .chunks
        .iter()
        .find(|c| !v1_hashes.contains(&c.sha256))
        .cloned()
        .expect("changed slice must yield a missing chunk");
    let missing_rel = opifex_catalog::cas::CasIndex::chunk_rel_path(&missing_chunk.sha256, cas_idx.encoding);
    let missing_path = cas_store.join(&missing_rel);
    let orig_missing_wire = fs::read(&missing_path).unwrap();
    let bomb_wire = encode_chunk(&vec![b'B'; missing_chunk.size as usize + 4096], ChunkEncoding::Deflate).unwrap();
    fs::write(&missing_path, &bomb_wire).unwrap();
    assert!(stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: None,
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: Some(&cas_idx_path),
            rootfs_cas_store: Some(&cas_store),
            rootfs_seed: None,
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .is_err());
    assert_eq!(fs::read(&root_b_img).unwrap(), orig_b);
    fs::write(&missing_path, &orig_missing_wire).unwrap();

    // 3. Corrupt 1 byte inside v1 seed BEFORE staging (simulated on-disk bitrot in one seed chunk):
    //    Pass 1 misses that chunk in seed_index and pulls the clean copy from cas_store!
    let mut corrupt_seed_bytes = v1_bytes.clone();
    corrupt_seed_bytes[100] ^= 0xff;
    let corrupt_seed_path = dir.path().join("corrupt-seed.raw");
    fs::write(&corrupt_seed_path, &corrupt_seed_bytes).unwrap();

    let out = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: Some("cas delta rootfs v2".into()),
            tpm_tier: TpmTier::N,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: Some(&cas_idx_path),
            rootfs_cas_store: Some(&cas_store),
            rootfs_seed: Some(&corrupt_seed_path),
            slot_a_root: Some(a_dev),
            slot_b_root: Some(b_dev),
            fsck_bin: None,
            mountfrom_override: Some(&mf_a),
            allow_file_target: true,
            staged_fde_rootfs: false,
        },
        &MockKlpBackend,
    )
    .unwrap();
    let ds = out.delta_stats.expect("expected CAS delta stats");
    assert!(
        ds.reused_seed_bytes > (v2_bytes.len() as u64) * 70 / 100,
        "ds={ds:?}"
    );
    assert!(ds.remote_wire_bytes < (v2_bytes.len() as u64) / 3, "ds={ds:?}");
    assert_eq!(fs::read(&root_b_img).unwrap(), v2_bytes);
}

#[test]
fn fde_refuses_kexec_on_tier_n_stages_policies_with_bak_and_bumps_hwm_on_commit() {
    use atrium_liveupd::ab_boot::{reboot_ab_with_kexec_options, RebootAbRequest};
    use atrium_liveupd::fde::{is_fde_active, FdeUpdateBackend};
    use atrium_tpm::fde::{
        derive_fde_subkeys, seal_passphrase_or_recovery_slot, FdeHeader, FdeHwm, FdeVolumeEntry,
        FDE_ARGON2_MIN_MEM_KIB, FDE_ARGON2_MIN_TIME, FDE_HDR_ROOT_REQUIRED, FDE_HDR_VERSION,
        FDE_HWM_VERSION, FDE_NV_HWM_INDEX, FDE_ROLE_ROOT, FDE_SLOT_PASSPHRASE,
        FDE_SUITE_XCHACHA20_POLY,
    };
    use std::sync::Mutex;

    struct MockFdeBackend {
        fde_mk: [u8; 32],
        fde_key_id: [u8; 16],
        bumps: Mutex<Vec<(u64, bool)>>,
    }

    impl FdeUpdateBackend for MockFdeBackend {
        fn update_hdr_mac(
            &self,
            hdr_raw: &[u8],
            nv_counter: u64,
            gen_root: u64,
            gen_root_a: u64,
            gen_root_b: u64,
            gen_data: u64,
            bump_tpm_nv: bool,
        ) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
            self.bumps.lock().unwrap().push((nv_counter, bump_tpm_nv));
            let mut hdr = FdeHeader::decode(hdr_raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            let new_hdr = hdr
                .seal_and_encode(&self.fde_mk)
                .map_err(|e| std::io::Error::other(e))?;
            let (k_hdr, _, _) = derive_fde_subkeys(&self.fde_mk, &self.fde_key_id);
            let mut hwm = FdeHwm {
                version: FDE_HWM_VERSION,
                fde_key_id: self.fde_key_id,
                nv_counter,
                gen_root,
                gen_root_a,
                gen_root_b,
                gen_data,
                hwm_mac: [0; 32],
            };
            let new_hwm = hwm.seal_and_encode(&k_hdr);
            Ok((new_hdr.to_vec(), new_hwm.to_vec()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x71);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);

    // Seed /boot/fde.hdr and /boot/fde.hwm at nv_counter = 1.
    let fde_mk = [0x42u8; 32];
    let fde_key_id = [0x11u8; 16];
    let (k_hdr, _, _) = derive_fde_subkeys(&fde_mk, &fde_key_id);
    let mut hdr = FdeHeader {
        version: FDE_HDR_VERSION,
        flags: FDE_HDR_ROOT_REQUIRED,
        fde_key_id,
        fde_check: [0; 32],
        tpm_nv_index: FDE_NV_HWM_INDEX,
        enc_suite: FDE_SUITE_XCHACHA20_POLY,
        srk_pub_x: [0; 32],
        srk_pub_y: [0; 32],
        vols: vec![FdeVolumeEntry::set_label(FDE_ROLE_ROOT, [0x22; 16], [0x33; 16], "atrium-root").unwrap()],
        slots: vec![seal_passphrase_or_recovery_slot(
            FDE_SLOT_PASSPHRASE,
            &fde_key_id,
            b"test-pass-99",
            &fde_mk,
            FDE_ARGON2_MIN_MEM_KIB,
            FDE_ARGON2_MIN_TIME,
        )
        .unwrap()],
        hdr_mac: [0; 32],
    };
    let hdr_raw = hdr.seal_and_encode(&fde_mk).unwrap();
    let mut hwm = FdeHwm {
        version: FDE_HWM_VERSION,
        fde_key_id,
        nv_counter: 1,
        gen_root: 10,
        gen_root_a: 11,
        gen_root_b: 0,
        gen_data: 12,
        hwm_mac: [0; 32],
    };
    let hwm_raw = hwm.seal_and_encode(&k_hdr);
    fs::write(paths.boot_dir.join("fde.hdr"), &hdr_raw).unwrap();
    fs::write(paths.boot_dir.join("fde.hwm"), &hwm_raw).unwrap();
    assert!(is_fde_active(&paths.boot_dir));

    // Bundle v2 includes boot.policy and boot-post.policy for co-staging.
    let fix_v2 = create_signed_bundle(dir.path(), "16.0-v2-fde", &sk_pem, &pk_pem);
    fs::write(fix_v2.bundle_dir.join("boot.policy"), b"BOOT_POLICY_V2").unwrap();
    fs::write(fix_v2.bundle_dir.join("boot-post.policy"), b"BOOT_POST_V2").unwrap();

    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");
    let staged = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: Some("FDE A/B upgrade".into()),
            tpm_tier: TpmTier::N,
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
    assert_eq!(staged.staged_slot, Slot::B);
    assert_eq!(staged.reboot_mode, RebootMode::ColdReboot);
    assert!(paths.boot_dir.join("nextboot.conf.bak").is_file());
    assert_eq!(fs::read(paths.boot_dir.join("boot.policy")).unwrap(), b"BOOT_POLICY_V2");
    assert_eq!(fs::read(paths.boot_dir.join("boot.policy.bak")).unwrap(), b"BOOT_POLICY_V2");
    assert_eq!(fs::read(paths.boot_dir.join("boot-post.policy")).unwrap(), b"BOOT_POST_V2");
    assert_eq!(fs::read(paths.boot_dir.join("boot-post.policy.bak")).unwrap(), b"BOOT_POST_V2");
    assert_eq!(fs::read(paths.boot_dir.join("kernel.B/boot.policy")).unwrap(), b"BOOT_POLICY_V2");
    assert_eq!(fs::read(paths.boot_dir.join("kernel.B/boot-post.policy")).unwrap(), b"BOOT_POST_V2");

    // --kexec MUST be refused under FDE even on Tier N!
    let kexec_err = reboot_ab_with_kexec_options(
        &RebootAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            tpm_dev_path: Path::new("/nonexistent-tpm"),
            tier_aware: true,
            prefer_kexec: true,
            dry_run: true,
        },
        &MockKlpBackend,
        Some(TpmTier::N),
        None,
        false,
    )
    .unwrap_err();
    assert!(matches!(kexec_err, AbBootError::RefusedFdeRequiresColdReboot(_)));

    let cold_out = reboot_ab_with_kexec_options(
        &RebootAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            tpm_dev_path: Path::new("/nonexistent-tpm"),
            tier_aware: true,
            prefer_kexec: false,
            dry_run: true,
        },
        &MockKlpBackend,
        Some(TpmTier::N),
        None,
        false,
    )
    .unwrap();
    assert_eq!(cold_out.reboot_mode, "cold_reboot");
    assert_eq!(cold_out.allowed_modes, vec!["cold_reboot".to_string()]);

    // commit_ab under FDE bumps fde.hwm + TPM NV and preserves .bak copies.
    let fde_backend = MockFdeBackend {
        fde_mk,
        fde_key_id,
        bumps: Mutex::new(Vec::new()),
    };
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let cout = atrium_liveupd::ab_boot::commit_ab_with_fde_backend(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            opifex_bin: None,
            skip_refresh_base: true,
            mountfrom_override: None,
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
        Some(&fde_backend),
    )
    .unwrap();
    assert!(matches!(cout, CommitAbOutcome::Committed { slot: Slot::B, .. }));
    assert_eq!(*fde_backend.bumps.lock().unwrap(), vec![(2, true)]);
    let new_hwm = FdeHwm::decode_unverified(&fs::read(paths.boot_dir.join("fde.hwm")).unwrap()).unwrap();
    assert_eq!(new_hwm.nv_counter, 2);
    assert!(paths.boot_dir.join("fde.hwm.bak").is_file());
    assert!(paths.boot_dir.join("fde.hdr.bak").is_file());
    assert!(paths.boot_dir.join("loader.conf.d/atrium-ab.conf.bak").is_file());
}

#[test]
fn stage_ab_with_fde_slot_rootfs_wires_nextboot_and_requires_active_fde() {
    use atrium_tpm::fde::{
        derive_fde_subkeys, seal_passphrase_or_recovery_slot, FdeHeader, FdeHwm, FdeVolumeEntry,
        FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME, FDE_HDR_ROOT_REQUIRED, FDE_HDR_VERSION,
        FDE_HWM_VERSION, FDE_NV_HWM_INDEX, FDE_ROLE_ROOT_A, FDE_SLOT_RECOVERY,
        FDE_SUITE_XCHACHA20_POLY,
    };
    use std::sync::Mutex;

    struct MockFdeBackend {
        fde_mk: [u8; 32],
        fde_key_id: [u8; 16],
        bumps: Mutex<Vec<(u64, bool)>>,
    }

    impl atrium_liveupd::fde::FdeUpdateBackend for MockFdeBackend {
        fn update_hdr_mac(
            &self,
            hdr_raw: &[u8],
            nv_counter: u64,
            gen_root: u64,
            gen_root_a: u64,
            gen_root_b: u64,
            gen_data: u64,
            bump_tpm_nv: bool,
        ) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
            self.bumps.lock().unwrap().push((nv_counter, bump_tpm_nv));
            let mut hdr = FdeHeader::decode(hdr_raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            let new_hdr = hdr
                .seal_and_encode(&self.fde_mk)
                .map_err(|e| std::io::Error::other(e))?;
            let (k_hdr, _, _) = derive_fde_subkeys(&self.fde_mk, &self.fde_key_id);
            let mut hwm = FdeHwm {
                version: FDE_HWM_VERSION,
                fde_key_id: self.fde_key_id,
                nv_counter,
                gen_root,
                gen_root_a,
                gen_root_b,
                gen_data,
                hwm_mac: [0; 32],
            };
            let new_hwm = hwm.seal_and_encode(&k_hdr);
            Ok((new_hdr.to_vec(), new_hwm.to_vec()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let paths = TestPaths::new(dir.path());
    let (_sk, sk_pem, pk_pem, _key_id, bk) = gen_keypair(0x72);
    paths.seed_slot_a_active("16.0-v1", &sk_pem, &pk_pem, dir.path(), &bk);
    let fix_v2 = create_signed_bundle(dir.path(), "16.0-v2-fde-rootfs", &sk_pem, &pk_pem);
    let a_bootfile = paths.boot_dir.join("kernel.A/kernel");

    // Without active FDE, staged_fde_rootfs MUST fail closed.
    let no_fde_err = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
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
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a-test"),
            slot_b_root: Some("/dev/gpt/atrium-root-b-test"),
            fsck_bin: None,
            mountfrom_override: Some("tessera:/dev/gpt/atrium-root-a-test"),
            allow_file_target: true,
            staged_fde_rootfs: true,
        },
        &MockKlpBackend,
    )
    .unwrap_err();
    assert!(matches!(no_fde_err, AbBootError::InvalidState(_)));

    // Seed active FDE header + HWM.
    let fde_mk = [0x43u8; 32];
    let fde_key_id = [0x22u8; 16];
    let (k_hdr, _, _) = derive_fde_subkeys(&fde_mk, &fde_key_id);
    let mut hdr = FdeHeader {
        version: FDE_HDR_VERSION,
        flags: FDE_HDR_ROOT_REQUIRED,
        fde_key_id,
        fde_check: [0; 32],
        tpm_nv_index: FDE_NV_HWM_INDEX,
        enc_suite: FDE_SUITE_XCHACHA20_POLY,
        srk_pub_x: [0; 32],
        srk_pub_y: [0; 32],
        vols: vec![FdeVolumeEntry::set_label(
            FDE_ROLE_ROOT_A,
            [0x55u8; 16],
            [0x66u8; 16],
            "atrium-root-a-test",
        )
        .unwrap()],
        slots: vec![seal_passphrase_or_recovery_slot(
            FDE_SLOT_RECOVERY,
            &fde_key_id,
            &[0x99u8; 16],
            &fde_mk,
            FDE_ARGON2_MEM_KIB,
            FDE_ARGON2_TIME,
        )
        .unwrap()],
        hdr_mac: [0; 32],
    };
    let hdr_raw = hdr.seal_and_encode(&fde_mk).unwrap();
    let mut hwm = FdeHwm {
        version: FDE_HWM_VERSION,
        fde_key_id,
        nv_counter: 1,
        gen_root: 10,
        gen_root_a: 11,
        gen_root_b: 0,
        gen_data: 12,
        hwm_mac: [0; 32],
    };
    let hwm_raw = hwm.seal_and_encode(&k_hdr);
    fs::write(paths.boot_dir.join("fde.hdr"), &hdr_raw).unwrap();
    fs::write(paths.boot_dir.join("fde.hwm"), &hwm_raw).unwrap();

    let staged = stage_ab(
        &StageAbRequest {
            bundle_dir: &fix_v2.bundle_dir,
            manifest_path: &fix_v2.manifest_path,
            sig_path: &fix_v2.sig_path,
            boot_keys: std::slice::from_ref(&bk),
            root: None,
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(a_bootfile.to_str().unwrap()),
            reason: Some("FDE Slot B rootfs upgrade".into()),
            tpm_tier: TpmTier::T,
            max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
            rootfs_image: None,
            rootfs_chunks_dir: None,
            rootfs_cas_index: None,
            rootfs_cas_store: None,
            rootfs_seed: None,
            slot_a_root: Some("/dev/gpt/atrium-root-a-test"),
            slot_b_root: Some("/dev/gpt/atrium-root-b-test"),
            fsck_bin: None,
            mountfrom_override: Some("tessera:/dev/gpt/atrium-root-a-test"),
            allow_file_target: true,
            staged_fde_rootfs: true,
        },
        &MockKlpBackend,
    )
    .unwrap();
    assert_eq!(staged.staged_slot, Slot::B);
    assert_eq!(staged.reboot_mode, RebootMode::ColdReboot);
    let nextboot = fs::read_to_string(paths.boot_dir.join("nextboot.conf")).unwrap();
    assert!(nextboot.contains("kernel=\"kernel.B\""));
    assert!(nextboot.contains("vfs.root.mountfrom=\"tessera:/dev/gpt/atrium-root-b-test\""));
    assert!(nextboot.contains("vfs.root.mountfrom.options=\"rw\""));
    let ab_state = AbBootState::load_bounded(&paths.ab_state_path).unwrap();
    let meta_b = ab_state.slot_b.as_ref().unwrap();
    assert_eq!(meta_b.rootfs_fstype.as_deref(), Some("tessera"));
    assert_eq!(meta_b.rootfs_dev.as_deref(), Some("/dev/gpt/atrium-root-b-test"));
    assert_eq!(meta_b.rootfs_mount_options.as_deref(), Some("rw"));
    assert!(meta_b.rootfs_sha256.is_none());
    assert!(meta_b.rootfs_size.is_none());

    let fde_backend = MockFdeBackend {
        fde_mk,
        fde_key_id,
        bumps: Mutex::new(Vec::new()),
    };
    let b_bootfile = paths.boot_dir.join("kernel.B/kernel");
    let cout = atrium_liveupd::ab_boot::commit_ab_with_fde_backend(
        &CommitAbRequest {
            boot_dir: &paths.boot_dir,
            ab_state_path: &paths.ab_state_path,
            state_path: &paths.state_path,
            snapshot_path: &paths.snapshot_path,
            bootfile_override: Some(b_bootfile.to_str().unwrap()),
            health_cmd: None,
            opifex_bin: None,
            skip_refresh_base: true,
            mountfrom_override: Some("tessera:/dev/gpt/atrium-root-b-test"),
        },
        &MockKlpBackend,
        &MockHealthChecker::healthy(),
        Some(&fde_backend),
    )
    .unwrap();
    assert!(matches!(cout, CommitAbOutcome::Committed { slot: Slot::B, .. }));
    assert_eq!(*fde_backend.bumps.lock().unwrap(), vec![(2, true)]);
    let ab_conf = fs::read_to_string(paths.boot_dir.join("loader.conf.d/atrium-ab.conf")).unwrap();
    assert!(ab_conf.contains("kernel=\"kernel.B\""));
    assert!(ab_conf.contains("vfs.root.mountfrom=\"tessera:/dev/gpt/atrium-root-b-test\""));
    let new_hwm = FdeHwm::decode_unverified(&fs::read(paths.boot_dir.join("fde.hwm")).unwrap()).unwrap();
    assert_eq!(new_hwm.nv_counter, 2);
}
