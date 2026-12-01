//! Live `swtpm` integration tests for `arcad` TPM 2.0 sealing, primary-key pinning,
//! `PolicyAuthorize` PCR enforcement, Tier N fallback, and NV rollback refusal (`tpm-boot.md` §4, §8 P2).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arca_store::codec::Writer;
use arca_store::{KdfParams, Store};
use arcad::label::Label;
use arcad::proto::{op, status, volume_op};
use arcad::server::{State, MACHINE_USER};
use arcad::tpm::{default_pcr_selection, BootPolicyConfig, TpmConfig, DEFAULT_POLICY_REF};
use arcad::volume::MemKeyring;
use atrium_tpm::transport::SwtpmTransport;
use atrium_tpm::wire::{
    build_command, parse_response, AuthCmd, Writer as TpmWriter, TPM_ALG_SHA256,
};
use atrium_tpm::{TpmClient, TpmTransport};
use p256::ecdsa::SigningKey;
use tempfile::TempDir;

const BOND: u16 = 7; // Kind::BluetoothKey
const AFTER_BOOT: u8 = 1;
const TPM_CC_PCR_EXTEND: u32 = 0x0000_0182;

struct SwtpmInstance {
    _dir: TempDir,
    sock_path: PathBuf,
    child: Child,
}

impl SwtpmInstance {
    fn start() -> Self {
        let bin = find_swtpm_binary();
        let dir = TempDir::new().expect("create temp dir for swtpm state");
        let sock_path = dir.path().join("tpm.sock");
        let ctrl_path = dir.path().join("ctrl.sock");

        let mut child = Command::new(&bin)
            .arg("socket")
            .arg("--tpm2")
            .arg("--tpmstate")
            .arg(format!("dir={}", dir.path().display()))
            .arg("--server")
            .arg(format!("type=unixio,path={}", sock_path.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", ctrl_path.display()))
            .arg("--flags")
            .arg("not-need-init,startup-clear")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", bin.display()));

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sock_path.exists() {
                return Self {
                    _dir: dir,
                    sock_path,
                    child,
                };
            }
            if let Some(status) = child.try_wait().expect("poll swtpm child") {
                panic!("swtpm exited prematurely with status {status}");
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for swtpm socket at {}", sock_path.display());
    }

    fn spec(&self) -> String {
        format!("unix:{}", self.sock_path.display())
    }

    fn extend_pcr(&self, pcr: u32, digest: &[u8; 32]) {
        let transport = SwtpmTransport::connect_unix(&self.sock_path).expect("connect swtpm");
        let mut client = TpmClient::new(transport);
        let mut w = TpmWriter::new();
        w.u32(1).unwrap(); // count = 1
        w.u16(TPM_ALG_SHA256).unwrap();
        w.raw(digest).unwrap();
        let cmd = build_command(
            TPM_CC_PCR_EXTEND,
            &[pcr],
            &[AuthCmd::password(&[])],
            w.as_slice(),
        )
        .unwrap();
        let raw = client.transport_mut().transmit(&cmd).unwrap();
        parse_response(&raw, 0).expect("TPM2_PCR_Extend");
    }
}

impl Drop for SwtpmInstance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_swtpm_binary() -> PathBuf {
    let homebrew = Path::new("/opt/homebrew/bin/swtpm");
    if homebrew.exists() {
        return homebrew.to_path_buf();
    }
    PathBuf::from("swtpm")
}

fn body(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.buf
}

fn vinculum() -> Label {
    Label::Service("vinculumd".into())
}

fn store_bond(s: &mut State, account: &str, value: &[u8]) -> (u8, Vec<u8>) {
    let r = s.handle(
        &vinculum(),
        op::STORE,
        &body(|w| {
            w.u16(BOND);
            w.u8(AFTER_BOOT);
            w.str(account);
            w.bytes(value);
        }),
    );
    (r.status, r.body.bytes().to_vec())
}

fn release_bond(s: &mut State, id: &[u8]) -> (u8, Vec<u8>) {
    let r = s.handle(&vinculum(), op::RELEASE, id);
    (r.status, r.body.bytes().to_vec())
}

fn new_state(dir: &Path, cfg: TpmConfig) -> State {
    let mut s = State::new(dir.into()).unwrap();
    s.kdf_default = KdfParams::TEST;
    s.set_tpm_config(cfg);
    s
}

#[test]
fn machine_key_migration_reopen_and_no_silent_tier_n_downgrade() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    // 1. First boot without TPM (Tier N): creates plaintext machine.key and stores a bond.
    let id1 = {
        let mut s = new_state(dir.path(), TpmConfig::Disabled);
        s.open_machine().unwrap();
        assert!(!s.has_tpm());
        assert!(dir.path().join("machine.key").exists());
        assert!(!dir.path().join("machine.tpm").exists());
        let (st, id) = store_bond(&mut s, "bt-tier-n", b"tier-n-secret-16");
        assert_eq!(st, status::OK);
        id
    };

    // 2. First TPM boot: migrates machine.key into machine.tpm + tpm.pin, overwrites & removes machine.key.
    let id2 = {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.open_machine().unwrap();
        assert!(s.has_tpm());
        assert!(!dir.path().join("machine.key").exists(), "plain machine.key must be removed after migration");
        assert!(dir.path().join("machine.tpm").exists());
        assert!(dir.path().join("tpm.pin").exists());
        assert_eq!(std::fs::metadata(dir.path().join("machine.tpm")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(dir.path().join("tpm.pin")).unwrap().permissions().mode() & 0o777, 0o600);

        let (st, got) = release_bond(&mut s, &id1);
        assert_eq!((st, &got[4..]), (status::OK, &b"tier-n-secret-16"[..]));
        let (st2, id2) = store_bond(&mut s, "bt-tpm", b"tpm-sealed-secret");
        assert_eq!(st2, status::OK);
        id2
    };

    // 3. Subsequent TPM boot: unseals via PolicyAuthorize + pinned SRK and releases both items.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.open_machine().unwrap();
        assert!(s.has_tpm());
        assert_eq!(
            release_bond(&mut s, &id1),
            (status::OK, [&16u32.to_le_bytes()[..], b"tier-n-secret-16"].concat())
        );
        assert_eq!(
            release_bond(&mut s, &id2),
            (status::OK, [&17u32.to_le_bytes()[..], b"tpm-sealed-secret"].concat())
        );
    }

    // 4. Missing TPM after enrollment MUST fail closed (never fall back to Tier N).
    {
        let mut s = new_state(dir.path(), TpmConfig::Disabled);
        assert!(s.open_machine().is_err(), "enrolled TPM store must not fall back to Tier N");
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }
}

#[test]
fn changed_pcr_fails_closed_and_signed_policy_update_recovers() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    // Test 1: Auto-enrolled P2 mode fails closed after PCR 9 changes.
    let auto_dir = dir.path().join("auto");
    let id_auto = {
        let mut s = new_state(&auto_dir, TpmConfig::Swtpm(tpm.spec()));
        s.open_machine().unwrap();
        let (st, id) = store_bond(&mut s, "bt-auto", b"auto-pcr-secret");
        assert_eq!(st, status::OK);
        id
    };

    // Test 2: External boot policy key mode (simulating release-signed PCR policy + update).
    let ext_dir = dir.path().join("ext");
    let boot_sk = SigningKey::from_slice(&[0x51u8; 32]).unwrap();
    let pcrs = default_pcr_selection().unwrap();
    let initial_digest = {
        let transport = SwtpmTransport::connect_unix(&tpm.sock_path).unwrap();
        let mut client = TpmClient::new(transport);
        client.compute_policy_pcr_digest(&[], &pcrs).unwrap()
    };
    let initial_policy = BootPolicyConfig::sign_with_key(
        &boot_sk,
        pcrs.clone(),
        DEFAULT_POLICY_REF.to_vec(),
        initial_digest,
    )
    .unwrap();

    let id_ext = {
        let mut s = new_state(&ext_dir, TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_policy(initial_policy.clone());
        s.open_machine().unwrap();
        let (st, id) = store_bond(&mut s, "bt-ext", b"ext-pcr-secret");
        assert_eq!(st, status::OK);
        id
    };

    // Extend PCR 9 (simulating a modified kernel/loader or boot manifest).
    tpm.extend_pcr(9, &[0xABu8; 32]);

    // Auto-enrolled store MUST fail closed on changed PCR.
    {
        let mut s = new_state(&auto_dir, TpmConfig::Swtpm(tpm.spec()));
        assert!(s.open_machine().is_err(), "changed PCR 9 must refuse auto-enrolled machine store");
        assert_eq!(release_bond(&mut s, &id_auto).0, status::LOCKED);
    }

    // External-key store MUST also fail closed with the old signed policy.
    {
        let mut s = new_state(&ext_dir, TpmConfig::Swtpm(tpm.spec()));
        assert!(s.open_machine().is_err(), "changed PCR 9 must refuse stale signed policy");
        assert_eq!(release_bond(&mut s, &id_ext).0, status::LOCKED);
    }

    // Now sign a new PCR policy with `boot_sk` (same boot key, NO reseal!) and recover!
    let updated_digest = {
        let transport = SwtpmTransport::connect_unix(&tpm.sock_path).unwrap();
        let mut client = TpmClient::new(transport);
        client.compute_policy_pcr_digest(&[], &pcrs).unwrap()
    };
    let updated_policy = BootPolicyConfig::sign_with_key(
        &boot_sk,
        pcrs,
        DEFAULT_POLICY_REF.to_vec(),
        updated_digest,
    )
    .unwrap();

    {
        let mut s = new_state(&ext_dir, TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_policy(updated_policy);
        s.open_machine().unwrap();
        assert_eq!(
            release_bond(&mut s, &id_ext),
            (status::OK, [&14u32.to_le_bytes()[..], b"ext-pcr-secret"].concat())
        );
    }

    // A policy signed by a DIFFERENT boot key must be refused.
    let rogue_sk = SigningKey::from_slice(&[0x77u8; 32]).unwrap();
    let rogue_digest = {
        let transport = SwtpmTransport::connect_unix(&tpm.sock_path).unwrap();
        let mut client = TpmClient::new(transport);
        client.compute_policy_pcr_digest(&[], &default_pcr_selection().unwrap()).unwrap()
    };
    let rogue_policy = BootPolicyConfig::sign_with_key(
        &rogue_sk,
        default_pcr_selection().unwrap(),
        DEFAULT_POLICY_REF.to_vec(),
        rogue_digest,
    )
    .unwrap();
    {
        let mut s = new_state(&ext_dir, TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_policy(rogue_policy);
        assert!(s.open_machine().is_err(), "rogue boot policy key must be refused");
        assert_eq!(release_bond(&mut s, &id_ext).0, status::LOCKED);
    }
}

#[test]
fn swapped_primary_key_fails_closed() {
    let dir = TempDir::new().unwrap();
    let tpm_a = SwtpmInstance::start();
    let tpm_b = SwtpmInstance::start();

    // Enroll on TPM A and create both machine store and user store.
    let id = {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_a.spec()));
        s.open_machine().unwrap();
        let (_, id) = store_bond(&mut s, "bt-pin", b"pinned-secret");
        let r = s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&[1; 32]); w.raw(&[0xA1; 32]); }));
        assert_eq!(r.status, status::OK);
        id
    };

    // Point the same state directory at TPM B (different primary key -> chip swap / MITM).
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_b.spec()));
        assert!(s.open_machine().is_err(), "swapped TPM primary key must be refused");
        assert_eq!(release_bond(&mut s, &id).0, status::LOCKED);
        let r = s.handle(&Label::Vestibulum, op::V_UNLOCK, &body(|w| { w.str("alice"); w.raw(&[1; 32]); }));
        assert_ne!(r.status, status::OK, "user unlock must fail closed on primary key mismatch");
    }

    // Returning to TPM A still works cleanly (pin was never overwritten).
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_a.spec()));
        s.open_machine().unwrap();
        assert_eq!(
            release_bond(&mut s, &id),
            (status::OK, [&13u32.to_le_bytes()[..], b"pinned-secret"].concat())
        );
    }
}

#[test]
fn tier_n_fallback_when_device_absent_and_unenrolled() {
    let dir = TempDir::new().unwrap();
    let absent = dir.path().join("no-such-tpm0");

    let id = {
        let mut s = new_state(dir.path(), TpmConfig::Device(absent.clone()));
        s.open_machine().unwrap();
        assert!(!s.has_tpm());
        assert!(dir.path().join("machine.key").exists());
        assert!(!dir.path().join("machine.tpm").exists());
        assert!(!dir.path().join("tpm.pin").exists());
        let (st, id) = store_bond(&mut s, "bt-n", b"tier-n-only");
        assert_eq!(st, status::OK);
        id
    };

    // Reopen without TPM still works cleanly on Tier N.
    let mut s = new_state(dir.path(), TpmConfig::Device(absent));
    s.open_machine().unwrap();
    assert_eq!(
        release_bond(&mut s, &id),
        (status::OK, [&11u32.to_le_bytes()[..], b"tier-n-only"].concat())
    );
}

#[test]
fn nv_rollback_counter_increments_and_rejects_rolled_back_stores() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let c1 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert!(c1 >= 1);

    // Create user alice and verify both headers start at c1.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&[2; 32]); w.raw(&[0xA2; 32]); })).status,
        status::OK
    );
    assert_eq!(Store::open(&dir.path().join("machine"), MACHINE_USER).unwrap().rollback_counter(), c1);
    assert_eq!(Store::open(&dir.path().join("users/alice"), "alice").unwrap().rollback_counter(), c1);

    // Snapshot alice and machine headers at c1.
    let alice_hdr_path = dir.path().join("users/alice/header");
    let machine_hdr_path = dir.path().join("machine/header");
    let alice_hdr_c1 = std::fs::read(&alice_hdr_path).unwrap();
    let machine_hdr_c1 = std::fs::read(&machine_hdr_path).unwrap();

    // Locking alice increments the NV counter and updates both open store headers.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );
    let c2 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert_eq!(c2, c1 + 1);
    assert_eq!(Store::open(&dir.path().join("machine"), MACHINE_USER).unwrap().rollback_counter(), c2);
    assert_eq!(Store::open(&dir.path().join("users/alice"), "alice").unwrap().rollback_counter(), c2);

    // Unlocking alice and advancing a Tessera volume generation also increments the NV counter.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_UNLOCK, &body(|w| { w.str("alice"); w.raw(&[2; 32]); })).status,
        status::OK
    );
    let kr = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(kr.clone()));
    let uuid = [0x99u8; 16];
    let r = s.handle(
        &Label::Service("dispensatord".into()),
        volume_op::VK_MINT,
        &body(|w| {
            w.str("alice");
            w.str("main");
            w.raw(&uuid);
            w.u64(0);
            w.str("stick");
        }),
    );
    assert_eq!(r.status, status::OK);
    let key_id: [u8; 16] = r.body.bytes().try_into().unwrap();
    kr.lock().unwrap().generations.push((key_id, 42));
    let r_rec = s.handle(
        &Label::Service("dispensatord".into()),
        volume_op::VK_RECORD,
        &body(|w| {
            w.str("alice");
            w.str("main");
            w.raw(&key_id);
        }),
    );
    assert_eq!(r_rec.status, status::OK);
    let c3 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert_eq!(c3, c2 + 1);
    drop(s);

    // Normal restart at c3 succeeds for both machine and alice.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.open_machine().unwrap();
        assert_eq!(
            s.handle(&Label::Vestibulum, op::V_UNLOCK, &body(|w| { w.str("alice"); w.raw(&[2; 32]); })).status,
            status::OK
        );
    }

    // Roll back alice's header to c1 while TPM NV is c3 -> MUST refuse!
    let alice_hdr_c3 = std::fs::read(&alice_hdr_path).unwrap();
    std::fs::write(&alice_hdr_path, &alice_hdr_c1).unwrap();
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.open_machine().unwrap();
        let r = s.handle(&Label::Vestibulum, op::V_UNLOCK, &body(|w| { w.str("alice"); w.raw(&[2; 32]); }));
        assert_ne!(r.status, status::OK);
        assert_ne!(r.status, status::NO_STORE);
    }
    std::fs::write(&alice_hdr_path, &alice_hdr_c3).unwrap();

    // Roll back machine's header to c1 while TPM NV is c3 -> open_machine MUST refuse!
    let machine_hdr_c3 = std::fs::read(&machine_hdr_path).unwrap();
    std::fs::write(&machine_hdr_path, &machine_hdr_c1).unwrap();
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        assert!(s.open_machine().is_err(), "rolled-back machine header must be refused");
        assert_eq!(store_bond(&mut s, "x", b"y").0, status::LOCKED);
    }
    std::fs::write(&machine_hdr_path, &machine_hdr_c3).unwrap();
}

#[test]
fn p5_boot_manifest_policy_authorize_and_refusals() {
    use arcad::tpm::BootTrustConfig;
    use atrium_tpm::boot::{
        pcr_selection, verifying_key_to_pem, BootFile, BootManifest, BootPolicy,
        DEFAULT_BOOT_POLICY_REF,
    };

    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let sk_root = SigningKey::from_slice(&[0x11u8; 32]).unwrap();
    let sk_cat = SigningKey::from_slice(&[0x22u8; 32]).unwrap();
    let sk_plat = SigningKey::from_slice(&[0x33u8; 32]).unwrap();
    let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();

    let pem_root = verifying_key_to_pem(sk_root.verifying_key()).unwrap();
    let pem_cat = verifying_key_to_pem(sk_cat.verifying_key()).unwrap();
    let pem_plat = verifying_key_to_pem(sk_plat.verifying_key()).unwrap();
    let pem_boot = verifying_key_to_pem(sk_boot.verifying_key()).unwrap();

    let root_toml = format!(
        "schema = \"atrium-catalog-root/1\"\nname = \"Atrium\"\nversion = 1\nexpires = 2000000000\nthreshold = 1\n\
         \n[[key]]\npem = \"\"\"\n{pem_root}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_cat}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_plat}\"\"\"\nroles = [\"platform\"]\nprefixes = [\"org.atrium.\"]\nkinds = [\"app\"]\n\
         \n[[key]]\npem = \"\"\"\n{pem_boot}\"\"\"\nroles = [\"boot\"]\n"
    );

    let manifest = BootManifest::new(
        "16.0-CURRENT-atrium-p5",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: [0x12u8; 32] },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: [0x34u8; 32] },
        ],
        vec!["autoboot_delay".into(), "console".into()],
    )
    .unwrap();
    let signed_manifest = manifest.sign(&sk_boot).unwrap();

    // Simulate loader measuring PCR 4 (loader.efi), PCR 7 (SB state), and PCR 9 (manifest).
    tpm.extend_pcr(4, &[0xA4u8; 32]);
    tpm.extend_pcr(7, &[0xA7u8; 32]);
    tpm.extend_pcr(9, &manifest.pcr9_digest());

    let (pcr4, pcr7) = {
        let transport = SwtpmTransport::connect_unix(&tpm.sock_path).unwrap();
        let mut client = TpmClient::new(transport);
        let res = client.pcr_read(&pcr_selection(true).unwrap()).unwrap();
        let p4: [u8; 32] = res.digests[0].as_slice().try_into().unwrap();
        let p7: [u8; 32] = res.digests[1].as_slice().try_into().unwrap();
        (p4, p7)
    };

    let policy = BootPolicy::sign_for_manifest(
        &sk_boot,
        &manifest,
        &pcr4,
        Some(&pcr7),
        DEFAULT_BOOT_POLICY_REF,
    )
    .unwrap();
    let trust = BootTrustConfig {
        root_toml: root_toml.clone(),
        manifest_text: signed_manifest.raw.clone(),
        manifest_sig: signed_manifest.sig_line(),
    };

    // 1. First boot seals machine.tpm under boot-role PolicyAuthorize and stores a bond.
    let id1 = {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(policy.clone());
        s.open_machine().unwrap();
        let (st, id) = store_bond(&mut s, "bt-p5", b"p5-boot-secret");
        assert_eq!(st, status::OK);
        id
    };

    // 2. Subsequent boot with verified boot manifest + policy reopens cleanly.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(policy.clone());
        s.open_machine().unwrap();
        assert_eq!(
            release_bond(&mut s, &id1),
            (status::OK, [&14u32.to_le_bytes()[..], b"p5-boot-secret"].concat())
        );
    }

    // 3. BootTrustConfig without BootPolicy must fail closed.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        assert!(s.open_machine().is_err());
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }

    // 4. Boot manifest signed by a platform key (wrong role!) must fail closed.
    {
        let bad_manifest = manifest.sign(&sk_plat).unwrap();
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        let bad_sig = bad_manifest.sig_line();
        s.set_boot_trust(BootTrustConfig {
            root_toml: root_toml.clone(),
            manifest_text: bad_manifest.raw,
            manifest_sig: bad_sig,
        });
        s.set_boot_policy_v2(policy.clone());
        assert!(s.open_machine().is_err());
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }

    // 5. Boot policy signed by a platform key (wrong role!) must fail closed.
    {
        let bad_policy = BootPolicy::sign_for_manifest(
            &sk_plat,
            &manifest,
            &pcr4,
            Some(&pcr7),
            DEFAULT_BOOT_POLICY_REF,
        )
        .unwrap();
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(bad_policy);
        assert!(s.open_machine().is_err());
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }

    // 6. Boot config load failure latch must fail closed.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.fail_boot_config();
        assert!(s.open_machine().is_err());
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }

    // 7. Altered kernel / PCR 9 extension causes software pre-check AND TPM PolicyPCR to fail closed.
    tpm.extend_pcr(9, &[0xDEu8; 32]);
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust);
        s.set_boot_policy_v2(policy.clone());
        assert!(s.open_machine().is_err());
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }
    // 8. Without BootTrustConfig (exercising the TPM-sealed machine.tpm PolicyPCR directly),
    // the TPM hardware/swtpm itself refuses unseal (`TPM_RC_VALUE` / `Error::Unsealed`).
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_policy_v2(policy);
        let err = s.open_machine().unwrap_err();
        assert!(matches!(err, arca_store::Error::Unsealed), "expected TPM PolicyPCR Unsealed, got {err:?}");
        assert_eq!(release_bond(&mut s, &id1).0, status::LOCKED);
    }
    // Also verify forbidden tunables and relative paths are refused at BootManifest::new.
    for bad_t in [
        "boot_single",
        "kern.securelevel",
        "loader_conf_files",
        "loader_conf_dirs",
        "local_loader_conf_files",
        "nextboot_enable",
        "nextboot_conf",
        "module_blacklist",
    ] {
        assert!(BootManifest::new(
            "16.0-CURRENT-atrium-p5",
            vec![BootFile { path: "/boot/kernel/kernel".into(), sha256: [0x12u8; 32] }],
            vec![bad_t.into()],
        )
        .is_err());
    }
    assert!(BootManifest::new(
        "16.0-CURRENT-atrium-p5",
        vec![BootFile { path: "kernel".into(), sha256: [0x12u8; 32] }],
        vec![],
    )
    .is_err());
}

#[test]
fn p6a_machine_pk_archival_signing_and_p5_fail_closed() {
    use arca_store::codec::Reader as StoreReader;
    use arcad::proto::sb_op;
    use atrium_tpm::boot::{verifying_key_to_pem, BootFile, BootManifest, BootPolicy, DEFAULT_BOOT_POLICY_REF};
    use atrium_tpm::secureboot::{
        encode_esl_lists, generate_p256_cert_der, inspect_and_verify_auth_var, EfiSignatureList,
        EfiTime, MicrosoftCaPolicy, SecureBootVarKind, ATRIUM_SIGNATURE_OWNER_GUID,
    };

    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let sk_root = SigningKey::from_slice(&[0x11u8; 32]).unwrap();
    let sk_cat = SigningKey::from_slice(&[0x22u8; 32]).unwrap();
    let sk_boot = SigningKey::from_slice(&[0x44u8; 32]).unwrap();
    let root_toml = format!(
        "schema = \"atrium-catalog-root/1\"\nname = \"Atrium\"\nversion = 1\nexpires = 2000000000\nthreshold = 1\n\
         \n[[key]]\npem = \"\"\"\n{}\"\"\"\nroles = [\"root\"]\n\
         \n[[key]]\npem = \"\"\"\n{}\"\"\"\nroles = [\"catalog\"]\n\
         \n[[key]]\npem = \"\"\"\n{}\"\"\"\nroles = [\"boot\"]\n",
        verifying_key_to_pem(sk_root.verifying_key()).unwrap(),
        verifying_key_to_pem(sk_cat.verifying_key()).unwrap(),
        verifying_key_to_pem(sk_boot.verifying_key()).unwrap(),
    );
    let manifest = BootManifest::new(
        "16.0-CURRENT-atrium-p6",
        vec![BootFile { path: "/boot/kernel/kernel".into(), sha256: [0x55u8; 32] }],
        vec!["autoboot_delay".into()],
    )
    .unwrap();
    let signed_manifest = manifest.sign(&sk_boot).unwrap();
    tpm.extend_pcr(9, &manifest.pcr9_digest());

    let pcr_read = {
        let transport = SwtpmTransport::connect_unix(&tpm.sock_path).unwrap();
        let mut client = TpmClient::new(transport);
        client.pcr_read(&atrium_tpm::boot::pcr_selection(false).unwrap()).unwrap()
    };
    let pcr4: [u8; 32] = pcr_read.digests[0].as_slice().try_into().unwrap();
    let policy = BootPolicy::sign_for_manifest(&sk_boot, &manifest, &pcr4, None, DEFAULT_BOOT_POLICY_REF).unwrap();
    let trust = arcad::tpm::BootTrustConfig {
        root_toml,
        manifest_text: signed_manifest.raw.clone(),
        manifest_sig: signed_manifest.sig_line(),
    };

    let sb_label = Label::Service(sb_op::SERVICE.into());
    let wrong_svc = Label::Service("vinculumd".into());
    let wrong_app = Label::App {
        user: "alice".into(),
        publisher: [0x11u8; 32],
        app_id: "org.example.app".into(),
        persona: Some("main".into()),
    };

    // 1. Mint machine PK inside arcad (TPM + P5 trust active).
    let (pk_id, pk_cert_der) = {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(policy.clone());
        s.open_machine().unwrap();
        assert!(!dir.path().join("machine.key").exists());

        // Unauthorized callers MUST get DENIED.
        let r_bad_svc = s.handle(&wrong_svc, sb_op::SB_PK_MINT, &body(|w| { w.u8(0); w.str("Bad"); }));
        assert_eq!(r_bad_svc.status, status::DENIED);
        let r_bad_app = s.handle(&wrong_app, sb_op::SB_PK_INFO, &[]);
        assert_eq!(r_bad_app.status, status::DENIED);

        // Mint PK.
        let r_mint = s.handle(&sb_label, sb_op::SB_PK_MINT, &body(|w| {
            w.u8(0);
            w.str("Atrium Machine PK");
        }));
        assert_eq!(r_mint.status, status::OK);
        let mut rd = StoreReader::new(r_mint.body.bytes());
        let id = rd.array::<16>().unwrap();
        let _pk = rd.array::<65>().unwrap();
        let _sha = rd.array::<32>().unwrap();
        let cert = rd.bytes(sb_op::PK_CERT_MAX).unwrap().to_vec();
        rd.end().unwrap();

        // Duplicate mint without replace=1 MUST return EXISTS.
        let r_dup = s.handle(&sb_label, sb_op::SB_PK_MINT, &body(|w| {
            w.u8(0);
            w.str("Dup PK");
        }));
        assert_eq!(r_dup.status, status::EXISTS);

        // op::RELEASE on PK ItemId MUST be refused (Shape::Key -> NOT_RELEASABLE).
        let r_rel = s.handle(&sb_label, op::RELEASE, &id);
        assert_eq!(r_rel.status, status::NOT_RELEASABLE);

        (id, cert)
    };

    // 2. Restart arcad: PK info persists and signs KEK auth var, while Atrium-only db is refused.
    let sk_kek = SigningKey::from_slice(&[0x77u8; 32]).unwrap();
    let kek_cert = generate_p256_cert_der(&sk_kek, "Atrium KEK", &[1], true, "260101000000Z", "360101000000Z").unwrap();
    let kek_esl = encode_esl_lists(&[
        EfiSignatureList::new_x509(ATRIUM_SIGNATURE_OWNER_GUID, &kek_cert).unwrap(),
    ])
    .unwrap();
    let atrium_only_db = encode_esl_lists(&[
        EfiSignatureList::new_x509(ATRIUM_SIGNATURE_OWNER_GUID, &kek_cert).unwrap(),
    ])
    .unwrap();
    let ts = EfiTime::new(2026, 12, 1, 10, 0, 0).unwrap().to_bytes().unwrap();

    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(policy.clone());
        s.open_machine().unwrap();

        let r_info = s.handle(&sb_label, sb_op::SB_PK_INFO, &[]);
        assert_eq!(r_info.status, status::OK);
        let mut rd = StoreReader::new(r_info.body.bytes());
        assert_eq!(rd.array::<16>().unwrap(), pk_id);
        let _ = rd.array::<65>().unwrap();
        let _ = rd.array::<32>().unwrap();
        assert_eq!(rd.bytes(sb_op::PK_CERT_MAX).unwrap(), pk_cert_der.as_slice());

        let r_sign_kek = s.handle(&sb_label, sb_op::SB_PK_SIGN_AUTH, &body(|w| {
            w.u8(2); // KEK
            w.raw(&ts);
            w.bytes(&kek_esl);
        }));
        assert_eq!(r_sign_kek.status, status::OK);
        inspect_and_verify_auth_var(
            SecureBootVarKind::Kek,
            r_sign_kek.body.bytes(),
            &[&pk_cert_der],
            &MicrosoftCaPolicy::Pinned2011And2023,
        )
        .expect("PK-signed KEK bundle must verify");

        // Signing an Atrium-only db ESL missing Microsoft CAs MUST fail closed.
        let r_sign_bad_db = s.handle(&sb_label, sb_op::SB_PK_SIGN_AUTH, &body(|w| {
            w.u8(3); // db
            w.raw(&ts);
            w.bytes(&atrium_only_db);
        }));
        assert_eq!(r_sign_bad_db.status, status::DENIED);
    }

    // 3. Explicit archive with replace=1 validates scalar vs cert and rejects mismatched cert.
    let sk_pk2 = SigningKey::from_slice(&[0x88u8; 32]).unwrap();
    let pk2_cert = generate_p256_cert_der(&sk_pk2, "Atrium Machine PK v2", &[2], true, "260101000000Z", "460101000000Z").unwrap();
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust.clone());
        s.set_boot_policy_v2(policy.clone());
        s.open_machine().unwrap();

        // Mismatched scalar & cert refused.
        let r_bad_arch = s.handle(&sb_label, sb_op::SB_PK_ARCHIVE, &body(|w| {
            w.u8(1);
            w.raw(&[0x89u8; 32]);
            w.bytes(&pk2_cert);
        }));
        assert_eq!(r_bad_arch.status, status::MALFORMED);

        let scalar_bytes: [u8; 32] = sk_pk2.to_bytes().into();
        let r_arch = s.handle(&sb_label, sb_op::SB_PK_ARCHIVE, &body(|w| {
            w.u8(1);
            w.raw(&scalar_bytes);
            w.bytes(&pk2_cert);
        }));
        assert_eq!(r_arch.status, status::OK);
    }

    // 4. Tampered PCR 9 / failed P5 boot trust refuses all PK ops with status::LOCKED.
    tpm.extend_pcr(9, &[0xBBu8; 32]);
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s.set_boot_trust(trust);
        s.set_boot_policy_v2(policy);
        assert!(s.open_machine().is_err());

        assert_eq!(s.handle(&sb_label, sb_op::SB_PK_INFO, &[]).status, status::LOCKED);
        assert_eq!(
            s.handle(&sb_label, sb_op::SB_PK_SIGN_AUTH, &body(|w| { w.u8(2); w.raw(&ts); w.bytes(&kek_esl); })).status,
            status::LOCKED
        );
        assert_eq!(
            s.handle(&sb_label, sb_op::SB_PK_MINT, &body(|w| { w.u8(1); w.str("Locked"); })).status,
            status::LOCKED
        );
    }
}
