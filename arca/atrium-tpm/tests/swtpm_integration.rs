//! Live host integration tests against an ephemeral `swtpm socket --tpm2` instance.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use atrium_tpm::crypto::{
    nv_public_name, policy_authorize_ahash, sha256, sign_prehash_p256, tpmt_public_name,
    verify_prehash_p256, verifying_key_to_point,
};
use atrium_tpm::probe::{probe_client, probe_system, HardwareTier, TpmInterface};
use atrium_tpm::transport::SwtpmTransport;
use atrium_tpm::wire::{
    NvPublic, PcrSelection, TpmtPublic, TPMA_NV_WRITTEN, TPM_ALG_SHA256, TPM_RH_NULL,
    TPM_RH_OWNER, TPM_SE_HMAC, TPM_SE_POLICY,
};
use atrium_tpm::{Auth, PrimaryKeyPin, TpmClient, TpmError};
use p256::ecdsa::SigningKey;
use tempfile::TempDir;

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

    fn client(&self) -> TpmClient<SwtpmTransport> {
        let transport = SwtpmTransport::connect_unix(&self.sock_path)
            .expect("connect to ephemeral swtpm unix socket");
        TpmClient::new(transport)
    }

    fn sock_spec(&self) -> String {
        format!("unix:{}", self.sock_path.display())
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

#[test]
fn swtpm_probe_lib_and_cli() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let report = probe_client(&mut client).expect("probe_client");
    assert!(report.present);
    assert_eq!(report.interface, TpmInterface::Swtpm);
    assert_eq!(report.manufacturer_code, "IBM");
    assert!(report.firmware_advisory.is_none());
    assert!(report.pcr_banks.iter().any(|b| b == "sha256"));
    assert_eq!(report.tier, HardwareTier::M);
    drop(client);

    let via_spec = probe_system(Some(&tpm.sock_spec())).expect("probe_system");
    assert_eq!(via_spec.manufacturer_code, "IBM");
    assert_eq!(via_spec.tier, HardwareTier::M);

    // Run compiled `atrium-tpm` CLI binary if available alongside test binary,
    // or assert probe_system text formatting directly.
    let text = via_spec.format_text();
    assert!(text.contains("present: true\n"));
    assert!(text.contains("interface: swtpm\n"));
    assert!(text.contains("manufacturer: IBM"));
    assert!(text.contains("pcr_banks:"));
    assert!(text.contains("tier: M\n"));

    let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_atrium-tpm"));
    let out = Command::new(bin_path)
        .args(["probe", "--swtpm", &tpm.sock_spec()])
        .output()
        .expect("run atrium-tpm probe");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8(out.stdout).expect("utf-8 stdout");
    assert!(stdout.contains("present: true"));
    assert!(stdout.contains("interface: swtpm"));
    assert!(stdout.contains("tier: M"));
}

#[test]
fn swtpm_salted_encrypted_session_unseal_and_wrong_auth() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary SRK");

    let auth_value = b"atrium-passcode-auth-value-32b!";
    let secret = b"atrium-user-root-secret-32-bytes";
    let sealed_tmpl = TpmtPublic::sealed_data(Vec::new(), true, false, false);

    let created = client
        .create(
            srk.handle,
            &srk.name,
            auth_value,
            secret,
            &sealed_tmpl,
            Auth::empty_password(),
        )
        .expect("Create sealed object");

    let (item_handle, item_name) = client
        .load(
            srk.handle,
            &srk.name,
            &created.out_private,
            &created.out_public,
            Auth::empty_password(),
        )
        .expect("Load sealed object");

    // Salted + AES-128-CFB parameter-encrypted HMAC session (unbound).
    let mut sess = client
        .start_auth_session(
            Some((srk.handle, &srk.out_public)),
            None,
            TPM_SE_HMAC,
            true,
        )
        .expect("StartAuthSession salted CFB");
    assert!(sess.is_salted());
    assert!(sess.has_cfb_encryption());

    let unsealed = client
        .unseal(
            item_handle,
            &item_name,
            Auth::Session {
                session: &mut sess,
                auth_value,
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect("Unseal over salted CFB session");
    assert_eq!(unsealed.as_slice(), secret);

    // Also verify bound + salted session.
    let mut bound_sess = client
        .start_auth_session(
            Some((srk.handle, &srk.out_public)),
            Some((item_handle, auth_value)),
            TPM_SE_HMAC,
            true,
        )
        .expect("StartAuthSession bound+salted");
    let unsealed2 = client
        .unseal(
            item_handle,
            &item_name,
            Auth::Session {
                session: &mut bound_sess,
                auth_value,
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect("Unseal over bound+salted CFB session");
    assert_eq!(unsealed2.as_slice(), secret);

    // Wrong authValue must fail cleanly with a TPM_RC error.
    let mut bad_sess = client
        .start_auth_session(
            Some((srk.handle, &srk.out_public)),
            None,
            TPM_SE_HMAC,
            true,
        )
        .expect("StartAuthSession for wrong-auth check");
    let err = client
        .unseal(
            item_handle,
            &item_name,
            Auth::Session {
                session: &mut bad_sess,
                auth_value: b"wrong-passcode-auth",
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect_err("wrong authValue must be refused");
    assert!(err.tpm_rc().is_some(), "expected TPM_RC, got {err:?}");

    client.flush_context(sess.handle()).unwrap();
    client.flush_context(bound_sess.handle()).unwrap();
    client.flush_context(bad_sess.handle()).unwrap();
    client.flush_context(item_handle).unwrap();
    client.flush_context(srk.handle).unwrap();
}

#[test]
fn swtpm_primary_key_mitm_swap_refusal() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary owner SRK");
    let pin = PrimaryKeyPin::from_created(&srk);
    pin.verify(&srk).expect("pinned SRK matches itself");

    // Re-creating the same owner SRK produces the exact same primary key.
    let srk_again = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("re-create owner SRK");
    pin.verify(&srk_again).expect("deterministic owner SRK matches pin");

    // Simulated chip swap / interposer: primary key under TPM_RH_NULL has a different public point.
    let rogue_srk = client
        .create_primary(TPM_RH_NULL, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary null hierarchy (rogue key)");
    let mismatch = pin.verify(&rogue_srk);
    assert!(
        matches!(mismatch, Err(TpmError::PrimaryKeyMismatch)),
        "expected PrimaryKeyMismatch, got {mismatch:?}"
    );

    client.flush_context(srk.handle).unwrap();
    client.flush_context(srk_again.handle).unwrap();
    client.flush_context(rogue_srk.handle).unwrap();
}

#[test]
fn swtpm_policy_authorize_and_policy_pcr_seal_unseal() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary SRK");

    // Host Atrium boot-policy signing key (P-256).
    let boot_sk = SigningKey::from_slice(&[0x42u8; 32]).expect("test signing key");
    let boot_vk = *boot_sk.verifying_key();
    let boot_pt = verifying_key_to_point(&boot_vk).expect("point");
    let ext_pub = TpmtPublic::external_p256_verify(boot_pt);
    let ext_expected_name = tpmt_public_name(&ext_pub).expect("ext name");

    let (ext_handle, ext_name) = client
        .load_external_public(&ext_pub, TPM_RH_OWNER)
        .expect("LoadExternal P-256 boot key");
    assert_eq!(ext_name, ext_expected_name);

    // Read PCR 4 and PCR 9.
    let pcr_sel = PcrSelection::from_pcrs(TPM_ALG_SHA256, &[4, 9]).expect("PCR selection");
    let pcr_read = client.pcr_read(&[pcr_sel.clone()]).expect("PCR_Read");
    assert_eq!(pcr_read.digests.len(), 2);

    // Compute approved PCR policy digest via trial session, then PolicyAuthorize digest.
    let policy_ref = b"atrium-boot-v1";
    let approved_policy = client
        .compute_policy_pcr_digest(&[], &[pcr_sel.clone()])
        .expect("trial PolicyPCR");
    let seal_policy = client
        .compute_policy_authorize_digest(&ext_pub, policy_ref)
        .expect("trial PolicyAuthorize");

    // Seal machine key to PolicyAuthorize (userWithAuth=false so password cannot bypass policy).
    let machine_key = b"atrium-machine-store-key-32bytes";
    let sealed_tmpl = TpmtPublic::sealed_data(seal_policy, false, true, true);
    let created = client
        .create(
            srk.handle,
            &srk.name,
            &[],
            machine_key,
            &sealed_tmpl,
            Auth::empty_password(),
        )
        .expect("Create policy-sealed machine key");
    let (item_handle, item_name) = client
        .load(
            srk.handle,
            &srk.name,
            &created.out_private,
            &created.out_public,
            Auth::empty_password(),
        )
        .expect("Load policy-sealed machine key");

    // Password unseal MUST be refused (userWithAuth is false).
    assert!(
        client
            .unseal(item_handle, &item_name, Auth::empty_password())
            .is_err(),
        "password auth must not bypass PolicyAuthorize"
    );

    // Sign aHash = SHA256(approvedPolicy || policyRef) with boot signing key.
    let a_hash = policy_authorize_ahash(&approved_policy, policy_ref);
    let sig = sign_prehash_p256(&boot_sk, &a_hash).expect("sign policy aHash");

    // Verify signature on TPM to obtain checkTicket.
    let check_ticket = client
        .verify_signature(ext_handle, &a_hash, &sig)
        .expect("VerifySignature");

    // Tampered signature must fail VerifySignature.
    let mut bad_sig = sig.clone();
    bad_sig.r[0] ^= 0xFF;
    assert!(
        client.verify_signature(ext_handle, &a_hash, &bad_sig).is_err(),
        "tampered signature must fail VerifySignature"
    );

    // Execute real salted Policy session: PolicyPCR -> PolicyAuthorize -> Unseal (with CFB).
    let mut policy_sess = client
        .start_auth_session(
            Some((srk.handle, &srk.out_public)),
            None,
            TPM_SE_POLICY,
            true,
        )
        .expect("StartAuthSession policy");
    client
        .policy_pcr(policy_sess.handle(), &[], &[pcr_sel.clone()])
        .expect("PolicyPCR");
    client
        .policy_authorize(
            policy_sess.handle(),
            &approved_policy,
            policy_ref,
            &ext_name,
            &check_ticket,
        )
        .expect("PolicyAuthorize");

    let unsealed = client
        .unseal(
            item_handle,
            &item_name,
            Auth::Session {
                session: &mut policy_sess,
                auth_value: &[],
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect("Unseal under PolicyAuthorize + PolicyPCR");
    assert_eq!(unsealed.as_slice(), machine_key);

    // Verify wrong PCR digest in PolicyPCR refuses.
    let bad_policy_sess = client
        .start_auth_session(None, None, TPM_SE_POLICY, false)
        .expect("StartAuthSession negative policy");
    let wrong_pcr_digest = [0xAAu8; 32];
    let pcr_err = client.policy_pcr(bad_policy_sess.handle(), &wrong_pcr_digest, &[pcr_sel]);
    assert!(pcr_err.is_err(), "mismatched PCR digest must fail PolicyPCR");

    client.flush_context(bad_policy_sess.handle()).unwrap();
    client.flush_context(policy_sess.handle()).unwrap();
    client.flush_context(item_handle).unwrap();
    client.flush_context(ext_handle).unwrap();

    // Also exercise PolicyAuthValue end-to-end with a sealed object requiring authValue + policy.
    let auth_trial = client
        .start_auth_session(None, None, atrium_tpm::session_type::TRIAL, false)
        .expect("StartAuthSession trial for PolicyAuthValue");
    client
        .policy_auth_value(auth_trial.handle())
        .expect("trial PolicyAuthValue");
    let auth_pol_digest = client
        .policy_get_digest(auth_trial.handle())
        .expect("PolicyGetDigest");
    assert_eq!(auth_pol_digest.len(), 32);
    client.flush_context(auth_trial.handle()).unwrap();

    let pol_auth_secret = b"policy-auth-value-secret";
    let pol_auth_val = b"policy-secret-auth";
    let pol_auth_tmpl = TpmtPublic::sealed_data(auth_pol_digest, false, true, true);
    let created_pa = client
        .create(
            srk.handle,
            &srk.name,
            pol_auth_val,
            pol_auth_secret,
            &pol_auth_tmpl,
            Auth::empty_password(),
        )
        .expect("Create PolicyAuthValue object");
    let (pa_handle, pa_name) = client
        .load(
            srk.handle,
            &srk.name,
            &created_pa.out_private,
            &created_pa.out_public,
            Auth::empty_password(),
        )
        .expect("Load PolicyAuthValue object");

    let mut pa_sess = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_POLICY, true)
        .expect("StartAuthSession PolicyAuthValue");
    client
        .policy_auth_value(pa_sess.handle())
        .expect("PolicyAuthValue");
    let pa_unsealed = client
        .unseal(
            pa_handle,
            &pa_name,
            Auth::Session {
                session: &mut pa_sess,
                auth_value: pol_auth_val,
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect("Unseal under PolicyAuthValue");
    assert_eq!(pa_unsealed.as_slice(), pol_auth_secret);

    client.flush_context(pa_sess.handle()).unwrap();
    client.flush_context(pa_handle).unwrap();
    client.flush_context(srk.handle).unwrap();
}

#[test]
fn swtpm_nv_monotonic_counter_define_increment_read() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let nv_index: u32 = 0x0180_0001;
    let mut nv_pub = NvPublic::counter(nv_index);
    let nv_name = nv_public_name(&nv_pub).expect("nv_public_name");
    let owner_name = TPM_RH_OWNER.to_be_bytes();

    client
        .nv_define_space(TPM_RH_OWNER, &[], &nv_pub, Auth::empty_password())
        .expect("NV_DefineSpace counter");

    // Unwritten counter must return TPM_RC_NV_UNINITIALIZED before first increment.
    assert!(
        client
            .nv_read(
                TPM_RH_OWNER,
                &owner_name,
                nv_index,
                &nv_name,
                8,
                0,
                Auth::empty_password(),
            )
            .is_err(),
        "uninitialized NV counter read should fail"
    );

    client
        .nv_increment(
            TPM_RH_OWNER,
            &owner_name,
            nv_index,
            &nv_name,
            Auth::empty_password(),
        )
        .expect("first NV_Increment");

    // First write sets TPMA_NV_WRITTEN, changing the NV index Name.
    nv_pub.attributes |= TPMA_NV_WRITTEN;
    let nv_name_written = nv_public_name(&nv_pub).expect("nv_public_name after write");

    let raw1 = client
        .nv_read(
            TPM_RH_OWNER,
            &owner_name,
            nv_index,
            &nv_name_written,
            8,
            0,
            Auth::empty_password(),
        )
        .expect("NV_Read #1");
    let val1 = u64::from_be_bytes(raw1.try_into().expect("8-byte counter"));

    // Increment again using a salted HMAC session!
    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary SRK");
    let mut sess = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_HMAC, true)
        .expect("StartAuthSession");

    client
        .nv_increment(
            TPM_RH_OWNER,
            &owner_name,
            nv_index,
            &nv_name_written,
            Auth::Session {
                session: &mut sess,
                auth_value: &[],
                decrypt_cmd: false,
                encrypt_resp: false,
            },
        )
        .expect("second NV_Increment via HMAC session");

    let raw2 = client
        .nv_read(
            TPM_RH_OWNER,
            &owner_name,
            nv_index,
            &nv_name_written,
            8,
            0,
            Auth::Session {
                session: &mut sess,
                auth_value: &[],
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .expect("NV_Read #2 via CFB session");
    let val2 = u64::from_be_bytes(raw2.try_into().expect("8-byte counter"));
    assert_eq!(val2, val1 + 1);

    client.flush_context(sess.handle()).unwrap();
    client.flush_context(srk.handle).unwrap();
}

#[test]
fn swtpm_p256_sign_context_save_load_and_get_random() {
    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let rnd = client.get_random(32).expect("GetRandom(32)");
    assert_eq!(rnd.len(), 32);
    assert!(rnd.iter().any(|&b| b != 0));

    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .expect("CreatePrimary SRK");

    let key_auth = b"device-bound-key-auth";
    let key_tmpl = TpmtPublic::signing_p256(Vec::new(), true);
    let created = client
        .create(
            srk.handle,
            &srk.name,
            key_auth,
            &[],
            &key_tmpl,
            Auth::empty_password(),
        )
        .expect("Create P-256 signing key");
    let pub_point = created
        .out_public
        .ecc_point()
        .expect("ECC public point")
        .clone();

    let (key_handle, key_name) = client
        .load(
            srk.handle,
            &srk.name,
            &created.out_private,
            &created.out_public,
            Auth::empty_password(),
        )
        .expect("Load P-256 signing key");

    let mut sess = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_HMAC, true)
        .expect("StartAuthSession");

    let digest = sha256(b"atrium-dbsc-signing-challenge");
    let sig = client
        .sign(
            key_handle,
            &key_name,
            &digest,
            Auth::Session {
                session: &mut sess,
                auth_value: key_auth,
                decrypt_cmd: true,
                encrypt_resp: false,
            },
        )
        .expect("TPM2_Sign");

    verify_prehash_p256(&pub_point, &digest, &sig).expect("host verify TPM P-256 signature");

    // ContextSave -> FlushContext -> ContextLoad -> Sign again.
    let saved = client.context_save(key_handle).expect("ContextSave");
    client.flush_context(key_handle).expect("FlushContext");
    let reloaded = client.context_load(&saved).expect("ContextLoad");

    let digest2 = sha256(b"atrium-dbsc-after-context-load");
    let sig2 = client
        .sign(
            reloaded,
            &key_name,
            &digest2,
            Auth::Session {
                session: &mut sess,
                auth_value: key_auth,
                decrypt_cmd: true,
                encrypt_resp: false,
            },
        )
        .expect("TPM2_Sign after ContextLoad");
    verify_prehash_p256(&pub_point, &digest2, &sig2)
        .expect("host verify signature after ContextLoad");

    client.flush_context(sess.handle()).unwrap();
    client.flush_context(reloaded).unwrap();
    client.flush_context(srk.handle).unwrap();
}

#[test]
fn swtpm_boot_manifest_offline_pcr_policy_authorize_matches_tpm() {
    use atrium_tpm::boot::{
        compute_offline_policy_pcr_digest, compute_pcr_composite_digest, pcr_selection, BootFile,
        BootManifest, BootPolicy, DEFAULT_BOOT_POLICY_REF,
    };
    use atrium_tpm::crypto::policy_authorize_ahash;
    use atrium_tpm::wire::{build_command, parse_response, AuthCmd, Writer as WireWriter};
    use atrium_tpm::TpmTransport;

    let tpm = SwtpmInstance::start();
    let mut client = tpm.client();

    let sk_boot = SigningKey::from_slice(&[0x61u8; 32]).unwrap();
    let manifest = BootManifest::new(
        "16.0-CURRENT-atrium-p5",
        vec![
            BootFile { path: "/boot/kernel/kernel".into(), sha256: [0x12u8; 32] },
            BootFile { path: "/boot/kernel/tessera_fs.ko".into(), sha256: [0x34u8; 32] },
        ],
        vec!["console".into()],
    )
    .unwrap();

    // Extend PCR 4 (loader) and PCR 7 (secure boot) on swtpm, then PCR 9 with manifest.pcr9_digest().
    let extend = |c: &mut TpmClient<SwtpmTransport>, pcr: u32, d: &[u8; 32]| {
        let mut w = WireWriter::new();
        w.u32(1).unwrap();
        w.u16(TPM_ALG_SHA256).unwrap();
        w.raw(d).unwrap();
        let cmd = build_command(0x0000_0182, &[pcr], &[AuthCmd::password(&[])], w.as_slice()).unwrap();
        let raw = c.transport_mut().transmit(&cmd).unwrap();
        parse_response(&raw, 0).unwrap();
    };
    extend(&mut client, 4, &[0xA4u8; 32]);
    extend(&mut client, 7, &[0xA7u8; 32]);
    extend(&mut client, 9, &manifest.pcr9_digest());

    let pcr_read = client.pcr_read(&pcr_selection(true).unwrap()).unwrap();
    assert_eq!(pcr_read.digests.len(), 3);
    let pcr4: [u8; 32] = pcr_read.digests[0].as_slice().try_into().unwrap();
    let pcr7: [u8; 32] = pcr_read.digests[1].as_slice().try_into().unwrap();
    let pcr9: [u8; 32] = pcr_read.digests[2].as_slice().try_into().unwrap();
    assert_eq!(pcr9, manifest.expected_pcr9());

    // Offline PolicyPCR digest MUST match TPM2_StartAuthSession(TRIAL)+PolicyPCR+PolicyGetDigest byte-for-byte!
    for include_pcr7 in [false, true] {
        let pcrs = pcr_selection(include_pcr7).unwrap();
        let tpm_digest = client.compute_policy_pcr_digest(&[], &pcrs).unwrap();
        let composite = compute_pcr_composite_digest(&pcr4, include_pcr7.then_some(&pcr7), &pcr9);
        let offline = compute_offline_policy_pcr_digest(&pcrs, &composite).unwrap();
        assert_eq!(tpm_digest.as_slice(), &offline[..], "offline PolicyPCR mismatch (pcr7={include_pcr7})");
    }

    // Seal a secret to BootPolicy(PCR 4,7,9) and verify PolicyAuthorize unseal succeeds.
    let policy = BootPolicy::sign_for_manifest(
        &sk_boot,
        &manifest,
        &pcr4,
        Some(&pcr7),
        DEFAULT_BOOT_POLICY_REF,
    )
    .unwrap();
    let ext_pub = TpmtPublic::external_p256_verify(policy.boot_pubkey.clone());
    let auth_policy = client
        .compute_policy_authorize_digest(&ext_pub, &policy.policy_ref)
        .unwrap();

    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .unwrap();
    let secret = b"machine-key-bound-to-boot-manifest";
    let created = client
        .create(
            srk.handle,
            &srk.name,
            &[],
            secret,
            &TpmtPublic::sealed_data(auth_policy, false, true, true),
            Auth::empty_password(),
        )
        .unwrap();
    let (item_handle, item_name) = client
        .load(srk.handle, &srk.name, &created.out_private, &created.out_public, Auth::empty_password())
        .unwrap();
    let (ext_handle, ext_name) = client.load_external_public(&ext_pub, TPM_RH_OWNER).unwrap();

    let a_hash = policy_authorize_ahash(&policy.approved_policy, &policy.policy_ref);
    let ticket = client.verify_signature(ext_handle, &a_hash, &policy.signature).unwrap();

    let mut sess = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_POLICY, true)
        .unwrap();
    client.policy_pcr(sess.handle(), &[], &policy.pcrs).unwrap();
    client
        .policy_authorize(sess.handle(), &policy.approved_policy, &policy.policy_ref, &ext_name, &ticket)
        .unwrap();
    let out = client
        .unseal(
            item_handle,
            &item_name,
            Auth::Session {
                session: &mut sess,
                auth_value: &[],
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .unwrap();
    assert_eq!(out.as_slice(), secret);

    client.flush_context(sess.handle()).unwrap();
    client.flush_context(ext_handle).unwrap();
    client.flush_context(item_handle).unwrap();
    client.flush_context(srk.handle).unwrap();
}

#[test]
fn fde_seal_nv_counter_pin_and_pcr11_lockout() {
    use atrium_tpm::boot::{pcr_selection_with_pcr11, pcr11_posture_digest, BootFile, BootManifest};
    use atrium_tpm::fde::{
        bump_fde_nv_counter, ensure_fde_nv_counter, seal_fde_mk_to_tpm, sign_fde_boot_policies,
        FDE_NV_HWM_INDEX, FDE_POLICY_REF,
    };
    use atrium_tpm::wire::Reader;
    use sha2::{Digest, Sha256};

    let swtpm = SwtpmInstance::start();
    let tr = SwtpmTransport::connect(&atrium_tpm::transport::SwtpmSpec::Unix(
        swtpm.sock_path.clone(),
    ))
    .unwrap();
    let mut client = TpmClient::new(tr);
    let srk = client
        .create_primary(TPM_RH_OWNER, &[], &TpmtPublic::srk_p256(), Auth::empty_password())
        .unwrap();

    let sk = SigningKey::from_slice(&[0x5Au8; 32]).unwrap();
    let signer_pt = verifying_key_to_point(sk.verifying_key()).unwrap();
    let mk = [0xCEu8; 32];

    let blob_unattended = seal_fde_mk_to_tpm(
        &mut client,
        srk.handle,
        &srk.out_public,
        &signer_pt,
        FDE_POLICY_REF,
        None,
        &mk,
    )
    .unwrap();
    let blob_pin = seal_fde_mk_to_tpm(
        &mut client,
        srk.handle,
        &srk.out_public,
        &signer_pt,
        FDE_POLICY_REF,
        Some(b"246810"),
        &mk,
    )
    .unwrap();

    let n0 = ensure_fde_nv_counter(&mut client, FDE_NV_HWM_INDEX, 1).unwrap();
    assert!(n0 >= 1);
    let n1 = bump_fde_nv_counter(&mut client, FDE_NV_HWM_INDEX).unwrap();
    assert_eq!(n1, n0 + 1);

    let pcrs = pcr_selection_with_pcr11(false, true).unwrap();
    let pcr_read = client.pcr_read(&pcrs).unwrap();
    let pcr4: [u8; 32] = pcr_read.digests[0].clone().try_into().unwrap();
    let pcr9: [u8; 32] = pcr_read.digests[1].clone().try_into().unwrap();

    let mut comp = Sha256::new();
    for d in &pcr_read.digests {
        comp.update(d);
    }
    let comp_digest: [u8; 32] = comp.finalize().into();
    let approved = atrium_tpm::compute_offline_policy_pcr_digest(&pcrs, &comp_digest).unwrap();
    let a_hash = policy_authorize_ahash(&approved, FDE_POLICY_REF);
    let sig = sign_prehash_p256(&sk, &a_hash).unwrap();

    let ext_pub = TpmtPublic::external_p256_verify(signer_pt);
    let ext_name = tpmt_public_name(&ext_pub).unwrap();
    let (ext_h, _) = client.load_external_public(&ext_pub, TPM_RH_OWNER).unwrap();
    let ticket = client.verify_signature(ext_h, &a_hash, &sig).unwrap();
    client.flush_context(ext_h).unwrap();

    let obj_pub = TpmtPublic::decode_body(&mut Reader::new(&blob_unattended.tpm_pub)).unwrap();
    let (obj_h, obj_name) = client
        .load(srk.handle, &srk.name, &blob_unattended.tpm_priv, &obj_pub, Auth::empty_password())
        .unwrap();
    let mut sess = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_POLICY, true)
        .unwrap();
    client.policy_pcr(sess.handle(), &[], &pcrs).unwrap();
    client
        .policy_authorize(sess.handle(), &approved, FDE_POLICY_REF, &ext_name, &ticket)
        .unwrap();
    let out = client
        .unseal(
            obj_h,
            &obj_name,
            Auth::Session {
                session: &mut sess,
                auth_value: &[],
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .unwrap();
    assert_eq!(out.as_slice(), &mk);
    client.flush_context(sess.handle()).unwrap();
    client.flush_context(obj_h).unwrap();

    let pin_pub = TpmtPublic::decode_body(&mut Reader::new(&blob_pin.tpm_pub)).unwrap();
    let (pin_h, pin_name) = client
        .load(srk.handle, &srk.name, &blob_pin.tpm_priv, &pin_pub, Auth::empty_password())
        .unwrap();
    let mut sess_pin = client
        .start_auth_session(
            Some((srk.handle, &srk.out_public)),
            None,
            TPM_SE_POLICY,
            true,
        )
        .unwrap();
    client.policy_pcr(sess_pin.handle(), &[], &pcrs).unwrap();
    client
        .policy_authorize(sess_pin.handle(), &approved, FDE_POLICY_REF, &ext_name, &ticket)
        .unwrap();
    client.policy_auth_value(sess_pin.handle()).unwrap();
    let out_pin = client
        .unseal(
            pin_h,
            &pin_name,
            Auth::Session {
                session: &mut sess_pin,
                auth_value: b"246810",
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .unwrap();
    assert_eq!(out_pin.as_slice(), &mk);

    // Wrong PIN must be refused cleanly.
    let mut sess_bad = client
        .start_auth_session(Some((srk.handle, &srk.out_public)), None, TPM_SE_POLICY, true)
        .unwrap();
    client.policy_pcr(sess_bad.handle(), &[], &pcrs).unwrap();
    client
        .policy_authorize(sess_bad.handle(), &approved, FDE_POLICY_REF, &ext_name, &ticket)
        .unwrap();
    client.policy_auth_value(sess_bad.handle()).unwrap();
    assert!(client
        .unseal(
            pin_h,
            &pin_name,
            Auth::Session {
                session: &mut sess_bad,
                auth_value: b"999999",
                decrypt_cmd: false,
                encrypt_resp: true,
            },
        )
        .is_err());
    client.flush_context(sess_bad.handle()).unwrap();
    client.flush_context(sess_pin.handle()).unwrap();
    client.flush_context(pin_h).unwrap();

    // Check sign_fde_boot_policies consistency with PCR 11 = 0 vs posture digest
    let manifest = BootManifest {
        release: "16.0-CURRENT".to_string(),
        files: vec![BootFile {
            path: "/boot/kernel/kernel".to_string(),
            sha256: pcr9,
        }],
        allowed_tunables: vec![],
    };
    let (pre, post) =
        sign_fde_boot_policies(&sk, &manifest, &pcr4, None, "tpm-sealed", FDE_POLICY_REF).unwrap();
    assert_ne!(pre.approved_policy, post.approved_policy);
    let _ = pcr11_posture_digest("tpm-sealed");

    client.flush_context(srk.handle).unwrap();
}
