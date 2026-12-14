//! Deterministic seeded stateful crash-recovery & A/B lifecycle tests for `atrium-liveupd`.
//!
//! Exercises alternating A <-> B promotions, health-check rejections,
//! simulated crash / interrupted trials, explicit and pending-trial rollbacks,
//! tampered bundles, and tampered/truncated `ab-state.json` against a reference
//! model and `collect_ab_status`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use atrium_ksig::BootKey;
use atrium_liveupd::ab_boot::{
    collect_ab_status, commit_ab, rollback_ab, stage_ab, AbBootError, AbBootState,
    CommitAbOutcome, CommitAbRequest, HealthChecker, RollbackAbOutcome, RollbackAbRequest, Slot,
    StageAbRequest, TpmTier, MAX_BUNDLE_TOTAL_BYTES,
};
use atrium_liveupd::klp_driver::{KlpBackend, KlpError, KlpStatusSnapshot};
use atrium_liveupd::sig::{derive_spki_key_id, parse_spki_pem_keys, sha256_bytes};
use opifex_catalog::boot::{BootFile, BootManifest};
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        assert_ne!(seed, 0);
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        (self.next_u64() % (bound as u64)) as usize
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

    fn apply(&self, _elf: &[u8], _sig: &[u8], _timeout_ms: u32) -> Result<(), KlpError> {
        Ok(())
    }

    fn revert(&self, _name: &str, _timeout_ms: u32) -> Result<(), KlpError> {
        Ok(())
    }
}

#[derive(Clone)]
struct ConfigurableHealthChecker {
    healthy: Arc<AtomicBool>,
    failure_msg: &'static str,
}

impl ConfigurableHealthChecker {
    fn new(initial: bool) -> Self {
        Self {
            healthy: Arc::new(AtomicBool::new(initial)),
            failure_msg: "injected KLP health check failure",
        }
    }

    fn set_healthy(&self, healthy: bool) {
        self.healthy.store(healthy, Ordering::SeqCst);
    }
}

impl HealthChecker for ConfigurableHealthChecker {
    fn check_klp_health(&self) -> Result<(), AbBootError> {
        if self.healthy.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(AbBootError::HealthCheckFailed(self.failure_msg.to_owned()))
        }
    }
}

fn gen_keypair(seed: u8) -> (String, String, BootKey) {
    let sk = SigningKey::from_bytes(&[seed; 32].into()).unwrap();
    let vk = VerifyingKey::from(&sk);
    let sk_pem = sk.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    let pk_pem = vk.to_public_key_pem(LineEnding::LF).unwrap();
    let _key_id = derive_spki_key_id(&vk).unwrap();
    let bk = parse_spki_pem_keys(&pk_pem).unwrap().remove(0);
    (sk_pem, pk_pem, bk)
}

struct BundleFixture {
    bundle_dir: PathBuf,
    manifest_path: PathBuf,
    sig_path: PathBuf,
    kernel_bytes: Vec<u8>,
}

fn create_signed_bundle(
    base: &Path,
    tag: &str,
    release: &str,
    sk_pem: &str,
    pk_pem: &str,
) -> BundleFixture {
    let bundle_dir = base.join(format!("bundle-{tag}"));
    let kernel_dir = bundle_dir.join("boot").join("kernel");
    fs::create_dir_all(&kernel_dir).unwrap();

    let mut kernel_bytes = b"\x7fELFkernel-".to_vec();
    kernel_bytes.extend_from_slice(tag.as_bytes());
    kernel_bytes.push(b'-');
    kernel_bytes.extend_from_slice(release.as_bytes());
    let kmod_bytes = format!("kmod-{tag}-{release}").into_bytes();
    let hints_bytes = format!("hints-{tag}-{release}").into_bytes();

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

    let manifest_path = base.join(format!("boot-{tag}.manifest"));
    let sig_path = base.join(format!("boot-{tag}.manifest.sig"));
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

    fn bootfile_for(&self, slot: Slot) -> String {
        self.boot_dir
            .join(slot.kernel_dir_name())
            .join("kernel")
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn loader_ab_conf_path(&self) -> PathBuf {
        self.boot_dir.join("loader.conf.d").join("atrium-ab.conf")
    }

    fn nextboot_path(&self) -> PathBuf {
        self.boot_dir.join("nextboot.conf")
    }
}

#[derive(Clone, Debug)]
struct AbModel {
    booted_slot: Slot,
    active_slot: Slot,
    pending_slot: Option<Slot>,
    last_failed_slot: Option<Slot>,
    last_fallback_from_slot: Option<Slot>,
    rollback_pending: bool,
    nextboot_present: bool,
    loader_ab_conf_slot: Slot,
    slot_a_release: Option<String>,
    slot_b_release: Option<String>,
    slot_a_kernel: Option<Vec<u8>>,
    slot_b_kernel: Option<Vec<u8>>,
    bundle_seq: u64,
}

impl AbModel {
    fn slot_kernel(&self, slot: Slot) -> Option<&[u8]> {
        match slot {
            Slot::A => self.slot_a_kernel.as_deref(),
            Slot::B => self.slot_b_kernel.as_deref(),
        }
    }

    fn set_slot(&mut self, slot: Slot, release: String, kernel: Vec<u8>) {
        match slot {
            Slot::A => {
                self.slot_a_release = Some(release);
                self.slot_a_kernel = Some(kernel);
            }
            Slot::B => {
                self.slot_b_release = Some(release);
                self.slot_b_kernel = Some(kernel);
            }
        }
    }

    fn next_release(&mut self) -> (String, String) {
        self.bundle_seq += 1;
        let seq = self.bundle_seq;
        (format!("t{seq}"), format!("16.0-r{seq}"))
    }
}

struct Harness {
    dir: tempfile::TempDir,
    paths: TestPaths,
    sk_pem: String,
    pk_pem: String,
    bk: BootKey,
    rogue_sk_pem: String,
    rogue_pk_pem: String,
    health: ConfigurableHealthChecker,
    model: AbModel,
}

impl Harness {
    fn new(key_seed: u8) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = TestPaths::new(dir.path());
        let (sk_pem, pk_pem, bk) = gen_keypair(key_seed);
        let (rogue_sk_pem, rogue_pk_pem, _) = gen_keypair(key_seed.wrapping_add(1));
        let health = ConfigurableHealthChecker::new(true);

        // Seed Slot A as the initial committed active slot.
        let fix = create_signed_bundle(dir.path(), "init", "16.0-r0", &sk_pem, &pk_pem);
        let out = stage_ab(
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
            },
            &MockKlpBackend,
        )
        .unwrap();
        assert_eq!(out.staged_slot, Slot::A);

        let a_bf = paths.bootfile_for(Slot::A);
        let cout = commit_ab(
            &CommitAbRequest {
                boot_dir: &paths.boot_dir,
                ab_state_path: &paths.ab_state_path,
                state_path: &paths.state_path,
                snapshot_path: &paths.snapshot_path,
                bootfile_override: Some(&a_bf),
                health_cmd: None,
                mountfrom_override: None,
                opifex_bin: None,
                skip_refresh_base: true,
            },
            &MockKlpBackend,
            &health,
        )
        .unwrap();
        assert!(matches!(
            cout,
            CommitAbOutcome::Committed {
                slot: Slot::A,
                ..
            }
        ));

        let model = AbModel {
            booted_slot: Slot::A,
            active_slot: Slot::A,
            pending_slot: None,
            last_failed_slot: None,
            last_fallback_from_slot: None,
            rollback_pending: false,
            nextboot_present: false,
            loader_ab_conf_slot: Slot::A,
            slot_a_release: Some("16.0-r0".to_owned()),
            slot_b_release: None,
            slot_a_kernel: Some(fix.kernel_bytes),
            slot_b_kernel: None,
            bundle_seq: 0,
        };

        let h = Self {
            dir,
            paths,
            sk_pem,
            pk_pem,
            bk,
            rogue_sk_pem,
            rogue_pk_pem,
            health,
            model,
        };
        h.verify_invariants();
        h
    }

    fn verify_invariants(&self) {
        let bf = self.paths.bootfile_for(self.model.booted_slot);
        let status = collect_ab_status(
            &self.paths.boot_dir,
            &self.paths.ab_state_path,
            Some(&bf),
        )
        .expect("collect_ab_status must agree with valid state");

        assert_eq!(status.booted_slot, Some(self.model.booted_slot));
        assert_eq!(status.active_slot, Some(self.model.active_slot));
        assert_eq!(status.pending_slot, self.model.pending_slot);
        assert_eq!(status.last_failed_slot, self.model.last_failed_slot);
        assert_eq!(
            status.last_fallback_from_slot,
            self.model.last_fallback_from_slot
        );
        assert_eq!(status.nextboot_present, self.model.nextboot_present);
        assert!(status.loader_ab_conf_present);
        assert_eq!(status.slot_a_present, self.model.slot_a_kernel.is_some());
        assert_eq!(status.slot_b_present, self.model.slot_b_kernel.is_some());
        assert_eq!(
            status.slot_a.as_ref().map(|m| m.release.as_str()),
            self.model.slot_a_release.as_deref()
        );
        assert_eq!(
            status.slot_b.as_ref().map(|m| m.release.as_str()),
            self.model.slot_b_release.as_deref()
        );

        let ab_conf = fs::read_to_string(self.paths.loader_ab_conf_path()).unwrap();
        assert_eq!(
            ab_conf,
            format!("kernel=\"{}\"\n", self.model.loader_ab_conf_slot.kernel_dir_name())
        );

        if self.model.nextboot_present {
            let pending = self.model.pending_slot.expect("nextboot implies pending_slot");
            let nb = fs::read_to_string(self.paths.nextboot_path()).unwrap();
            assert_eq!(
                nb,
                format!(
                    "nextboot_enable=\"YES\"\nkernel=\"{}\"\n",
                    pending.kernel_dir_name()
                )
            );
        } else {
            assert!(!self.paths.nextboot_path().exists());
        }

        for slot in [Slot::A, Slot::B] {
            let kpath = self.paths.boot_dir.join(slot.kernel_dir_name()).join("kernel");
            match self.model.slot_kernel(slot) {
                Some(expected) => {
                    assert_eq!(fs::read(&kpath).unwrap(), expected);
                }
                None => {
                    assert!(!kpath.exists());
                }
            }
        }
    }

    fn stage_valid(&mut self) -> Slot {
        assert_eq!(self.model.booted_slot, self.model.active_slot);
        let inactive = self.model.active_slot.other();
        let active_kernel_before = self
            .model
            .slot_kernel(self.model.active_slot)
            .unwrap()
            .to_vec();
        let ab_conf_before = fs::read(self.paths.loader_ab_conf_path()).unwrap();

        let (tag, release) = self.model.next_release();
        let fix = create_signed_bundle(
            self.dir.path(),
            &tag,
            &release,
            &self.sk_pem,
            &self.pk_pem,
        );
        let bf = self.paths.bootfile_for(self.model.booted_slot);
        let out = stage_ab(
            &StageAbRequest {
                bundle_dir: &fix.bundle_dir,
                manifest_path: &fix.manifest_path,
                sig_path: &fix.sig_path,
                boot_keys: std::slice::from_ref(&self.bk),
                root: None,
                boot_dir: &self.paths.boot_dir,
                ab_state_path: &self.paths.ab_state_path,
                state_path: &self.paths.state_path,
                snapshot_path: &self.paths.snapshot_path,
                bootfile_override: Some(&bf),
                reason: Some("state machine stage"),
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

        assert_eq!(out.staged_slot, inactive);
        assert_eq!(out.release, release);

        // Active slot kernel and loader.conf.d/atrium-ab.conf must remain untouched.
        let active_kpath = self
            .paths
            .boot_dir
            .join(self.model.active_slot.kernel_dir_name())
            .join("kernel");
        assert_eq!(fs::read(&active_kpath).unwrap(), active_kernel_before);
        assert_eq!(
            fs::read(self.paths.loader_ab_conf_path()).unwrap(),
            ab_conf_before
        );

        self.model.pending_slot = Some(inactive);
        self.model.rollback_pending = false;
        self.model.nextboot_present = true;
        self.model.set_slot(inactive, release, fix.kernel_bytes);
        self.verify_invariants();
        inactive
    }

    fn trial_boot_and_commit(&mut self, healthy: bool) {
        let pending = self
            .model
            .pending_slot
            .expect("trial_boot_and_commit requires pending_slot");
        let old_active = self.model.active_slot;
        let old_active_kernel = self.model.slot_kernel(old_active).unwrap().to_vec();
        let ab_conf_before = fs::read(self.paths.loader_ab_conf_path()).unwrap();

        // Simulate booting into the trial slot.
        self.model.booted_slot = pending;
        self.health.set_healthy(healthy);

        let pending_bf = self.paths.bootfile_for(pending);
        let res = commit_ab(
            &CommitAbRequest {
                boot_dir: &self.paths.boot_dir,
                ab_state_path: &self.paths.ab_state_path,
                state_path: &self.paths.state_path,
                snapshot_path: &self.paths.snapshot_path,
                bootfile_override: Some(&pending_bf),
                health_cmd: None,
                mountfrom_override: None,
                opifex_bin: None,
                skip_refresh_base: true,
            },
            &MockKlpBackend,
            &self.health,
        );

        if healthy {
            let outcome = res.expect("healthy commit_ab must succeed");
            assert!(matches!(
                outcome,
                CommitAbOutcome::Committed {
                    slot,
                    base_refreshed: false,
                    ..
                } if slot == pending
            ));
            self.model.active_slot = pending;
            self.model.pending_slot = None;
            self.model.rollback_pending = false;
            self.model.nextboot_present = false;
            self.model.loader_ab_conf_slot = pending;
        } else {
            let err = res.unwrap_err();
            assert!(matches!(err, AbBootError::HealthCheckFailed(_)));
            // Promotion MUST be refused; active_slot and loader.conf.d/atrium-ab.conf preserved.
            assert_eq!(
                fs::read(self.paths.loader_ab_conf_path()).unwrap(),
                ab_conf_before
            );
            assert_eq!(
                fs::read(
                    self.paths
                        .boot_dir
                        .join(old_active.kernel_dir_name())
                        .join("kernel")
                )
                .unwrap(),
                old_active_kernel
            );
            self.model.last_failed_slot = Some(pending);
            self.model.pending_slot = None;
            self.model.nextboot_present = false;

            // Staging while still booted in failed/uncommitted slot MUST be refused.
            let (tag, rel) = self.model.next_release();
            let rogue = create_signed_bundle(
                self.dir.path(),
                &tag,
                &rel,
                &self.sk_pem,
                &self.pk_pem,
            );
            let err_stage = stage_ab(
                &StageAbRequest {
                    bundle_dir: &rogue.bundle_dir,
                    manifest_path: &rogue.manifest_path,
                    sig_path: &rogue.sig_path,
                    boot_keys: std::slice::from_ref(&self.bk),
                    root: None,
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&pending_bf),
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
            assert!(matches!(err_stage, AbBootError::InvalidState(_)));
            self.verify_invariants();

            // Reboot back into the preserved committed fallback slot.
            self.model.booted_slot = old_active;
            let old_bf = self.paths.bootfile_for(old_active);
            let settle = commit_ab(
                &CommitAbRequest {
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&old_bf),
                    health_cmd: None,
                    mountfrom_override: None,
                    opifex_bin: None,
                    skip_refresh_base: true,
                },
                &MockKlpBackend,
                &self.health,
            )
            .unwrap();
            assert_eq!(settle, CommitAbOutcome::NoPending);
        }

        self.verify_invariants();
    }

    /// Simulate crash / interrupted trial where the machine boots back into old `active_slot`,
    /// recovering via either `commit_ab` (`FallbackDetected`) or `rollback_ab` (`cancelled_pending_only`).
    fn interrupted_trial_boot_old_slot(&mut self, use_rollback_ab: bool) {
        let pending = self
            .model
            .pending_slot
            .expect("interrupted_trial requires pending_slot");
        let old_active = self.model.active_slot;
        self.model.booted_slot = old_active;
        let bf = self.paths.bootfile_for(old_active);

        if use_rollback_ab {
            let rb = rollback_ab(
                &RollbackAbRequest {
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&bf),
                },
                &MockKlpBackend,
            )
            .unwrap();
            assert_eq!(
                rb,
                RollbackAbOutcome {
                    target_slot: old_active,
                    previous_slot: Some(pending),
                    cancelled_pending_only: true,
                    reboot_required: false,
                }
            );
        } else {
            let fb = commit_ab(
                &CommitAbRequest {
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&bf),
                    health_cmd: None,
                    mountfrom_override: None,
                    opifex_bin: None,
                    skip_refresh_base: true,
                },
                &MockKlpBackend,
                &self.health,
            )
            .unwrap();
            assert_eq!(
                fb,
                CommitAbOutcome::FallbackDetected {
                    active_slot: Some(old_active),
                    skipped_pending_slot: pending,
                }
            );
        }

        self.model.pending_slot = None;
        self.model.last_fallback_from_slot = Some(pending);
        self.model.nextboot_present = false;
        self.verify_invariants();
    }

    /// Explicit rollback from current committed slot to the opposite verified slot and reboot into it.
    fn explicit_rollback_and_reboot(&mut self) {
        assert!(self.model.pending_slot.is_none());
        assert!(self.model.slot_a_kernel.is_some() && self.model.slot_b_kernel.is_some());
        let from_slot = self.model.booted_slot;
        let target_slot = from_slot.other();
        let from_bf = self.paths.bootfile_for(from_slot);

        let rb = rollback_ab(
            &RollbackAbRequest {
                boot_dir: &self.paths.boot_dir,
                ab_state_path: &self.paths.ab_state_path,
                state_path: &self.paths.state_path,
                snapshot_path: &self.paths.snapshot_path,
                bootfile_override: Some(&from_bf),
            },
            &MockKlpBackend,
        )
        .unwrap();
        assert_eq!(
            rb,
            RollbackAbOutcome {
                target_slot,
                previous_slot: Some(from_slot),
                cancelled_pending_only: false,
                reboot_required: true,
            }
        );

        self.model.active_slot = target_slot;
        self.model.pending_slot = None;
        self.model.rollback_pending = true;
        self.model.nextboot_present = false;
        self.model.loader_ab_conf_slot = target_slot;
        self.verify_invariants();

        // Reboot into target_slot and run commit_ab to clear rollback_pending.
        self.model.booted_slot = target_slot;
        let target_bf = self.paths.bootfile_for(target_slot);
        let settled = commit_ab(
            &CommitAbRequest {
                boot_dir: &self.paths.boot_dir,
                ab_state_path: &self.paths.ab_state_path,
                state_path: &self.paths.state_path,
                snapshot_path: &self.paths.snapshot_path,
                bootfile_override: Some(&target_bf),
                health_cmd: None,
                mountfrom_override: None,
                opifex_bin: None,
                skip_refresh_base: true,
            },
            &MockKlpBackend,
            &self.health,
        )
        .unwrap();
        assert_eq!(settled, CommitAbOutcome::NoPending);
        self.model.rollback_pending = false;
        self.verify_invariants();
    }

    fn inject_tampered_bundle(&mut self, variant: usize) {
        assert_eq!(self.model.booted_slot, self.model.active_slot);
        let inactive = self.model.active_slot.other();
        let active_kpath = self
            .paths
            .boot_dir
            .join(self.model.active_slot.kernel_dir_name())
            .join("kernel");
        let inactive_kpath = self
            .paths
            .boot_dir
            .join(inactive.kernel_dir_name())
            .join("kernel");

        let active_before = fs::read(&active_kpath).unwrap();
        let inactive_before = fs::read(&inactive_kpath).ok();
        let ab_conf_before = fs::read(self.paths.loader_ab_conf_path()).unwrap();
        let ab_state_before = fs::read(&self.paths.ab_state_path).unwrap();
        let nextboot_before = fs::read(self.paths.nextboot_path()).ok();

        let (tag, rel) = self.model.next_release();
        let fix = match variant % 3 {
            0 => {
                // Corrupt kernel bytes relative to signed manifest.
                let fix = create_signed_bundle(
                    self.dir.path(),
                    &tag,
                    &rel,
                    &self.sk_pem,
                    &self.pk_pem,
                );
                let kfile = fix.bundle_dir.join("boot/kernel/kernel");
                let mut bytes = fs::read(&kfile).unwrap();
                bytes[0] ^= 0xff;
                fs::write(&kfile, &bytes).unwrap();
                fix
            }
            1 => {
                // Corrupt boot.manifest.sig line.
                let fix = create_signed_bundle(
                    self.dir.path(),
                    &tag,
                    &rel,
                    &self.sk_pem,
                    &self.pk_pem,
                );
                let mut sig = fs::read(&fix.sig_path).unwrap();
                let last = sig.len() - 2;
                sig[last] = if sig[last] == b'A' { b'B' } else { b'A' };
                fs::write(&fix.sig_path, &sig).unwrap();
                fix
            }
            _ => {
                // Signed by an untrusted key.
                create_signed_bundle(
                    self.dir.path(),
                    &tag,
                    &rel,
                    &self.rogue_sk_pem,
                    &self.rogue_pk_pem,
                )
            }
        };

        let bf = self.paths.bootfile_for(self.model.booted_slot);
        let err = stage_ab(
            &StageAbRequest {
                bundle_dir: &fix.bundle_dir,
                manifest_path: &fix.manifest_path,
                sig_path: &fix.sig_path,
                boot_keys: std::slice::from_ref(&self.bk),
                root: None,
                boot_dir: &self.paths.boot_dir,
                ab_state_path: &self.paths.ab_state_path,
                state_path: &self.paths.state_path,
                snapshot_path: &self.paths.snapshot_path,
                bootfile_override: Some(&bf),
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

        match variant % 3 {
            0 => assert!(matches!(err, AbBootError::HashMismatch(_))),
            _ => assert!(matches!(err, AbBootError::Signature(_))),
        }

        // Active kernel, inactive kernel, loader.conf.d, ab-state, and nextboot must all be untouched.
        assert_eq!(fs::read(&active_kpath).unwrap(), active_before);
        assert_eq!(fs::read(&inactive_kpath).ok(), inactive_before);
        assert_eq!(
            fs::read(self.paths.loader_ab_conf_path()).unwrap(),
            ab_conf_before
        );
        assert_eq!(fs::read(&self.paths.ab_state_path).unwrap(), ab_state_before);
        assert_eq!(fs::read(self.paths.nextboot_path()).ok(), nextboot_before);
        self.verify_invariants();
    }

    fn inject_tampered_or_truncated_ab_state(&mut self, variant: usize) {
        let active_kpath = self
            .paths
            .boot_dir
            .join(self.model.active_slot.kernel_dir_name())
            .join("kernel");
        let active_before = fs::read(&active_kpath).unwrap();
        let ab_conf_before = fs::read(self.paths.loader_ab_conf_path()).unwrap();
        let ab_state_orig = fs::read(&self.paths.ab_state_path).unwrap();
        let nextboot_before = fs::read(self.paths.nextboot_path()).ok();

        let bad_bytes: Vec<u8> = match variant % 3 {
            0 => ab_state_orig[..ab_state_orig.len() / 2].to_vec(), // truncated JSON
            1 => b"{\"schema_version\": 99, \"active_slot\": \"A\"}\n".to_vec(), // unsupported schema
            _ => {
                // Corrupt active_slot token in JSON
                let mut st: AbBootState = serde_json::from_slice(&ab_state_orig).unwrap();
                st.last_reboot_mode = Some("bogus_mode".to_owned());
                serde_json::to_vec_pretty(&st).unwrap()
            }
        };

        fs::write(&self.paths.ab_state_path, &bad_bytes).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&self.paths.ab_state_path, fs::Permissions::from_mode(0o600)).unwrap();

        let bf = self.paths.bootfile_for(self.model.booted_slot);
        assert!(collect_ab_status(&self.paths.boot_dir, &self.paths.ab_state_path, Some(&bf)).is_err());
        assert!(
            commit_ab(
                &CommitAbRequest {
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&bf),
                    health_cmd: None,
                    mountfrom_override: None,
                    opifex_bin: None,
                    skip_refresh_base: true,
                },
                &MockKlpBackend,
                &self.health,
            )
            .is_err()
        );
        assert!(
            rollback_ab(
                &RollbackAbRequest {
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&bf),
                },
                &MockKlpBackend,
            )
            .is_err()
        );

        let (tag, rel) = self.model.next_release();
        let fix = create_signed_bundle(
            self.dir.path(),
            &tag,
            &rel,
            &self.sk_pem,
            &self.pk_pem,
        );
        assert!(
            stage_ab(
                &StageAbRequest {
                    bundle_dir: &fix.bundle_dir,
                    manifest_path: &fix.manifest_path,
                    sig_path: &fix.sig_path,
                    boot_keys: std::slice::from_ref(&self.bk),
                    root: None,
                    boot_dir: &self.paths.boot_dir,
                    ab_state_path: &self.paths.ab_state_path,
                    state_path: &self.paths.state_path,
                    snapshot_path: &self.paths.snapshot_path,
                    bootfile_override: Some(&bf),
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
            .is_err()
        );

        // Active kernel, loader.conf.d/atrium-ab.conf, and nextboot must NOT be mutated!
        assert_eq!(fs::read(&active_kpath).unwrap(), active_before);
        assert_eq!(
            fs::read(self.paths.loader_ab_conf_path()).unwrap(),
            ab_conf_before
        );
        assert_eq!(fs::read(self.paths.nextboot_path()).ok(), nextboot_before);

        // Restore valid ab-state.json and re-verify invariants.
        fs::write(&self.paths.ab_state_path, &ab_state_orig).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&self.paths.ab_state_path, fs::Permissions::from_mode(0o600)).unwrap();
        self.verify_invariants();
    }
}

fn run_explicit_cycles() {
    let mut h = Harness::new(0x31);

    // 1. Alternating A -> B -> A -> B promotions.
    for expected_slot in [Slot::B, Slot::A, Slot::B] {
        let staged = h.stage_valid();
        assert_eq!(staged, expected_slot);
        h.trial_boot_and_commit(true);
        assert_eq!(h.model.active_slot, expected_slot);
    }

    // 2. stage -> fail health -> fallback -> stage -> commit cycle (currently active B, staging A).
    let staged_a = h.stage_valid();
    assert_eq!(staged_a, Slot::A);
    h.trial_boot_and_commit(false);
    assert_eq!(h.model.active_slot, Slot::B);
    assert_eq!(h.model.last_failed_slot, Some(Slot::A));
    let staged_a2 = h.stage_valid();
    assert_eq!(staged_a2, Slot::A);
    h.trial_boot_and_commit(true);
    assert_eq!(h.model.active_slot, Slot::A);

    // 3. stage -> crash/fallback to A -> rollback_ab cleans up nextboot -> stage -> commit.
    let staged_b = h.stage_valid();
    assert_eq!(staged_b, Slot::B);
    h.interrupted_trial_boot_old_slot(true);
    assert_eq!(h.model.active_slot, Slot::A);
    assert_eq!(h.model.pending_slot, None);
    let staged_b2 = h.stage_valid();
    assert_eq!(staged_b2, Slot::B);
    h.trial_boot_and_commit(true);
    assert_eq!(h.model.active_slot, Slot::B);

    // 4. Explicit rollback B -> A -> B.
    h.explicit_rollback_and_reboot();
    assert_eq!(h.model.active_slot, Slot::A);
    h.explicit_rollback_and_reboot();
    assert_eq!(h.model.active_slot, Slot::B);

    // 5. Tampered bundle & tampered/truncated ab-state.json fail closed without mutating active files.
    for v in 0..3 {
        h.inject_tampered_bundle(v);
        h.inject_tampered_or_truncated_ab_state(v);
    }
}

fn run_seeded_state_machine(seed: u64, key_seed: u8, steps: usize) {
    let mut rng = Xorshift64::new(seed);
    let mut h = Harness::new(key_seed);

    for step in 0..steps {
        if h.model.pending_slot.is_some() {
            // Either trial boot (healthy or failing) or crash back to old active slot.
            match rng.gen_range(10) {
                0..=4 => h.trial_boot_and_commit(true),
                5..=6 => h.trial_boot_and_commit(false),
                7..=8 => h.interrupted_trial_boot_old_slot(true),
                _ => h.interrupted_trial_boot_old_slot(false),
            }
        } else {
            // Steady state (`booted_slot == active_slot`).
            let can_explicit_rb =
                h.model.slot_a_kernel.is_some() && h.model.slot_b_kernel.is_some();
            match rng.gen_range(10) {
                0..=4 => {
                    h.stage_valid();
                }
                5..=6 if can_explicit_rb => {
                    h.explicit_rollback_and_reboot();
                }
                7 => {
                    h.inject_tampered_bundle(step);
                }
                8 => {
                    h.inject_tampered_or_truncated_ab_state(step);
                }
                _ => {
                    h.stage_valid();
                }
            }
        }
    }

    // Finish cleanly: if a pending trial remains, commit it or recover it and re-verify.
    if h.model.pending_slot.is_some() {
        h.trial_boot_and_commit(true);
    }
    h.verify_invariants();
}

#[test]
fn ab_state_machine_stage_trial_rollback_commit_and_crash_recovery() {
    run_explicit_cycles();

    for (idx, seed) in [
        0xa11ce_0001_u64,
        0xb0b00_0002_u64,
        0xcafe0_0003_u64,
    ]
    .into_iter()
    .enumerate()
    {
        run_seeded_state_machine(seed, 0x61 + (idx as u8) * 3, 35);
    }
}
