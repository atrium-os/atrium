//! Live `swtpm` integration tests for `arcad` P3 (TPM-bound user root,
//! passcode change, DA lockout, recovery + re-enrolment, NV rollback) and
//! P4 (TPM-resident DBSC & device-bound P-256 keys, known-bad firmware refusal,
//! and persona wrapping-secret rotation for crypto-erase).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arca_store::codec::{Reader, Writer};
use arca_store::{Access, Class, ItemId, KdfParams, Kind, Recipient, RootKey, Store};
use arcad::label::Label;
use arcad::proto::{self, broker_op, op, sigillum_op, status, volume_op};
use arcad::server::State;
use arcad::tpm::{SealedP256Key, TpmConfig};
use arcad::volume::MemKeyring;
use atrium_tpm::probe::FirmwareAdvisory;
use atrium_tpm::transport::SwtpmTransport;
use atrium_tpm::wire::{build_command, parse_response, AuthCmd, Writer as TpmWriter};
use atrium_tpm::{TpmClient, TpmTransport};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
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
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("swtpm exited early with {status}");
                }
                return Self {
                    _dir: dir,
                    sock_path,
                    child,
                };
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("swtpm did not create {}", sock_path.display());
    }

    fn spec(&self) -> String {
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
    for candidate in [
        "/opt/homebrew/bin/swtpm",
        "/usr/local/bin/swtpm",
        "/usr/bin/swtpm",
    ] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return p;
        }
    }
    panic!("swtpm binary not found; install swtpm for TPM tests");
}

fn new_state(dir: &Path, cfg: TpmConfig) -> State {
    let mut s = State::new(dir.to_path_buf()).unwrap();
    s.kdf_default = KdfParams::TEST;
    s.set_tpm_config(cfg);
    s
}

fn body(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.buf
}

fn set_da_parameters(sock: &Path, new_max_tries: u32, new_recovery_time: u32, lockout_recovery: u32) {
    const TPM_CC_DA_PARAMS: u32 = 0x0000_013A;
    const TPM_RH_LOCKOUT: u32 = 0x4000_000A;

    let transport = SwtpmTransport::connect_unix(sock).unwrap();
    let mut client = TpmClient::new(transport);
    let mut params = TpmWriter::new();
    params.u32(new_max_tries).unwrap();
    params.u32(new_recovery_time).unwrap();
    params.u32(lockout_recovery).unwrap();

    let cmd = build_command(
        TPM_CC_DA_PARAMS,
        &[TPM_RH_LOCKOUT],
        &[AuthCmd::password(&[])],
        params.as_slice(),
    )
    .unwrap();
    let resp = client.transport_mut().transmit(&cmd).unwrap();
    parse_response(&resp, 0).unwrap();
}

#[test]
fn p3_user_root_mix_requires_recovery_and_refuses_silent_downgrade() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    assert!(s.has_tpm());

    // TPM-enrolled stores MUST require a Vestibulum recovery key.
    let no_rec = s.handle(
        &Label::Vestibulum,
        op::V_CREATE,
        &body(|w| {
            w.str("alice");
            w.raw(&[0x11; 32]);
        }),
    );
    assert_eq!(no_rec.status, status::RECOVERY_REQUIRED);

    // With recovery key: succeeds, writes user.tpm and ARCAHDR4 (v3 plus the backup key).
    let rec_key = [0xAAu8; 32];
    let pass_a = [0x11u8; 32];
    let created = s.handle(
        &Label::Vestibulum,
        op::V_CREATE,
        &body(|w| {
            w.str("alice");
            w.raw(&pass_a);
            w.raw(&rec_key);
        }),
    );
    assert_eq!(created.status, status::OK);

    let user_dir = dir.path().join("users/alice");
    assert!(user_dir.join("user.tpm").exists());
    assert!(std::fs::read(user_dir.join("header"))
        .unwrap()
        .starts_with(b"ARCAHDR4"));
    let mode = std::fs::metadata(user_dir.join("user.tpm"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let store_disk = Store::open(&user_dir, "alice").unwrap();
    assert!(store_disk.is_tpm_enrolled());
    assert!(store_disk.has_recovery());

    // Argon2id passcode key `a` alone CANNOT open the store directly without TPM unseal `s`.
    let mut direct = Store::open(&user_dir, "alice").unwrap();
    let a_only = RootKey::from_bytes(&pass_a).unwrap();
    assert!(direct.unlock(&a_only).is_err());

    // Store something and verify lock / wrong passcode / right passcode cycle.
    let item = s.handle(
        &Label::App {
            user: "alice".into(),
            publisher: [0x22; 32],
            app_id: "org.example.app".into(),
            persona: None,
        },
        op::STORE,
        &body(|w| {
            w.u16(Kind::Password as u16);
            w.u8(Class::WhileUnlocked as u8);
            w.str("acct");
            w.bytes(b"top-secret-pw");
        }),
    );
    assert_eq!(item.status, status::OK);
    let item_id: [u8; 16] = item.body.bytes().try_into().unwrap();

    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );

    // Wrong passcode returns WRONG_ROOT cleanly without breaking TPM runtime.
    let bad = s.handle(
        &Label::Vestibulum,
        op::V_UNLOCK,
        &body(|w| {
            w.str("alice");
            w.raw(&[0x99; 32]);
        }),
    );
    assert_eq!(bad.status, status::WRONG_ROOT);
    assert!(s.has_tpm());

    // Right passcode unlocks and releases secret.
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&pass_a);
            })
        )
        .status,
        status::OK
    );
    let app_label = Label::App {
        user: "alice".into(),
        publisher: [0x22; 32],
        app_id: "org.example.app".into(),
        persona: None,
    };
    assert_eq!(
        s.handle(
            &Label::TrustedUi,
            op::U_GRANT,
            &body(|w| {
                w.str("alice");
                w.raw(&[0x22; 32]);
                w.str("org.example.app");
                w.raw(&item_id);
            })
        )
        .status,
        status::OK
    );
    let rel = s.handle(&app_label, op::RELEASE, &body(|w| w.raw(&item_id)));
    assert_eq!(rel.status, status::OK);
    assert_eq!(&rel.body.bytes()[4..], b"top-secret-pw");
    drop(s);

    // Refuses silent Tier N downgrade when TPM is Disabled or absent on an enrolled store.
    {
        let mut s_disabled = new_state(dir.path(), TpmConfig::Disabled);
        assert!(s_disabled.open_machine().is_err());
        let r = s_disabled.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&pass_a);
            }),
        );
        assert_ne!(r.status, status::OK);
    }

    // Even if user.tpm is deleted while header records tpm_enrolled=true, V_UNLOCK refuses.
    let saved_user_tpm = std::fs::read(user_dir.join("user.tpm")).unwrap();
    std::fs::remove_file(user_dir.join("user.tpm")).unwrap();
    {
        let mut s2 = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
        s2.open_machine().unwrap();
        let r = s2.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&pass_a);
            }),
        );
        assert_ne!(r.status, status::OK);
    }
    std::fs::write(user_dir.join("user.tpm"), saved_user_tpm).unwrap();
}

#[test]
fn p3_wrong_passcode_da_lockout_surfaces_tpm_lockout() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    // Configure swtpm DA threshold to 2 failures BEFORE State opens its persistent swtpm socket.
    set_da_parameters(&tpm.sock_path, 2, 60, 60);

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let pass = [0x31u8; 32];
    let rec = [0x32u8; 32];
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_CREATE,
            &body(|w| {
                w.str("alice");
                w.raw(&pass);
                w.raw(&rec);
            })
        )
        .status,
        status::OK
    );
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );

    for _ in 0..2 {
        let r = s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&[0x77; 32]);
            }),
        );
        assert!(
            matches!(r.status, status::WRONG_ROOT | status::TPM_LOCKOUT),
            "unexpected status {}",
            r.status
        );
    }

    // Now even the RIGHT passcode hits TPM DA lockout cleanly without failing TPM runtime.
    let locked_out = s.handle(
        &Label::Vestibulum,
        op::V_UNLOCK,
        &body(|w| {
            w.str("alice");
            w.raw(&pass);
        }),
    );
    assert_eq!(locked_out.status, status::TPM_LOCKOUT);
    assert!(s.has_tpm());
}

#[test]
fn a_fault_after_the_passcode_was_used_counts_and_a_tpm_that_is_not_there_does_not() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();
    let (pass, rec) = ([0x31u8; 32], [0x32u8; 32]);
    let ask = |s: &mut State, op: u16| s.handle(&Label::Vestibulum, op, &body(|w| { w.str("alice"); w.raw(&pass); })).status;

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let made = s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&pass); w.raw(&rec); }));
    assert_eq!(made.status, status::OK);
    drop(s);

    // No TPM to ask: refused as often as one likes, and not counted.
    let mut s = new_state(dir.path(), TpmConfig::Swtpm("unix:/nonexistent/tpm.sock".into()));
    for _ in 0..8 {
        assert_eq!(ask(&mut s, op::V_VERIFY), status::INTERNAL);
    }
    assert!(!dir.path().join("users/alice/guesses").exists());

    // The sealed secret is damaged: found with the passcode in hand.
    let sealed = dir.path().join("users/alice/user.tpm");
    let good = std::fs::read(&sealed).unwrap();
    std::fs::write(&sealed, b"junk").unwrap();
    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    for i in 0..5 {
        assert_eq!(ask(&mut s, if i % 2 == 0 { op::V_VERIFY } else { op::V_UNLOCK }), status::INTERNAL);
    }
    assert_eq!(ask(&mut s, op::V_VERIFY), status::TOO_MANY_GUESSES);

    // A new passcode set with the recovery key ends the wait.
    std::fs::write(&sealed, good).unwrap();
    let r = s.handle(&Label::Vestibulum, op::V_RECOVER, &body(|w| { w.str("alice"); w.raw(&rec); w.raw(&pass); }));
    assert_eq!(r.status, status::OK);
    assert_eq!(ask(&mut s, op::V_VERIFY), status::OK);
}

#[test]
fn p3_passcode_change_rewrap_invalidates_old_and_bumps_counter() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let old_pass = [0x41u8; 32];
    let new_pass = [0x42u8; 32];
    let rec = [0x43u8; 32];
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_CREATE,
            &body(|w| {
                w.str("alice");
                w.raw(&old_pass);
                w.raw(&rec);
            })
        )
        .status,
        status::OK
    );

    // Store a bearer secret before changing passcode.
    let app = Label::App {
        user: "alice".into(),
        publisher: [0x55; 32],
        app_id: "org.example.notes".into(),
        persona: None,
    };
    let st = s.handle(
        &app,
        op::STORE,
        &body(|w| {
            w.u16(Kind::ApiKey as u16);
            w.u8(Class::WhileUnlocked as u8);
            w.str("k1");
            w.bytes(b"api-key-value");
        }),
    );
    assert_eq!(st.status, status::OK);
    let item_id: [u8; 16] = st.body.bytes().try_into().unwrap();

    let c_before = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();

    // Wrong old passcode must refuse rewrap cleanly.
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_REWRAP,
            &body(|w| {
                w.str("alice");
                w.raw(&[0xFF; 32]);
                w.raw(&new_pass);
            })
        )
        .status,
        status::WRONG_ROOT
    );

    // Correct old passcode re-seals user.tpm under new auth, rewraps master, bumps NV counter.
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_REWRAP,
            &body(|w| {
                w.str("alice");
                w.raw(&old_pass);
                w.raw(&new_pass);
            })
        )
        .status,
        status::OK
    );
    let c_after = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert_eq!(c_after, c_before + 1);

    // Lock and verify old passcode is rejected and new passcode unlocks + decrypts.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&old_pass);
            })
        )
        .status,
        status::WRONG_ROOT
    );
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&new_pass);
            })
        )
        .status,
        status::OK
    );
    assert_eq!(
        s.handle(
            &Label::TrustedUi,
            op::U_GRANT,
            &body(|w| {
                w.str("alice");
                w.raw(&[0x55; 32]);
                w.str("org.example.notes");
                w.raw(&item_id);
            })
        )
        .status,
        status::OK
    );
    let rel = s.handle(&app, op::RELEASE, &body(|w| w.raw(&item_id)));
    assert_eq!(rel.status, status::OK);
    assert_eq!(&rel.body.bytes()[4..], b"api-key-value");
}

#[test]
fn p3_tpm_loss_recovery_reenrolls_fresh_tpm_and_preserves_data() {
    let dir = TempDir::new().unwrap();
    let tpm_a = SwtpmInstance::start();
    let tpm_b = SwtpmInstance::start();

    let pass_old = [0x61u8; 32];
    let pass_new = [0x62u8; 32];
    let rec = [0x63u8; 32];

    let app = Label::App {
        user: "alice".into(),
        publisher: [0x64; 32],
        app_id: "org.example.vault".into(),
        persona: None,
    };

    let item_id = {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_a.spec()));
        s.open_machine().unwrap();
        assert_eq!(
            s.handle(
                &Label::Vestibulum,
                op::V_CREATE,
                &body(|w| {
                    w.str("alice");
                    w.raw(&pass_old);
                    w.raw(&rec);
                })
            )
            .status,
            status::OK
        );
        let st = s.handle(
            &app,
            op::STORE,
            &body(|w| {
                w.u16(Kind::Password as u16);
                w.u8(Class::AfterFirstUnlock as u8);
                w.str("email");
                w.bytes(b"survives-tpm-replacement");
            }),
        );
        assert_eq!(st.status, status::OK);
        let id: [u8; 16] = st.body.bytes().try_into().unwrap();
        assert_eq!(
            s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
            status::OK
        );
        id
    };

    // Simulate TPM loss / motherboard swap: attach same state dir to TPM B.
    let pin_before = std::fs::read(dir.path().join("tpm.pin")).unwrap();
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_b.spec()));
        // Machine fails closed on TPM B before recovery.
        assert!(s.open_machine().is_err());

        // Normal unlock fails on TPM B.
        assert_ne!(
            s.handle(
                &Label::Vestibulum,
                op::V_UNLOCK,
                &body(|w| {
                    w.str("alice");
                    w.raw(&pass_old);
                })
            )
            .status,
            status::OK
        );

        // Wrong recovery key MUST refuse BEFORE touching tpm.pin!
        let bad_rec = s.handle(
            &Label::Vestibulum,
            op::V_RECOVER,
            &body(|w| {
                w.str("alice");
                w.raw(&[0xEE; 32]);
                w.raw(&pass_new);
            }),
        );
        assert_eq!(bad_rec.status, status::WRONG_ROOT);
        assert_eq!(std::fs::read(dir.path().join("tpm.pin")).unwrap(), pin_before);

        // Right recovery key re-enrolls TPM B, recovers personas + user.tpm, sets pass_new.
        let ok_rec = s.handle(
            &Label::Vestibulum,
            op::V_RECOVER,
            &body(|w| {
                w.str("alice");
                w.raw(&rec);
                w.raw(&pass_new);
            }),
        );
        assert_eq!(ok_rec.status, status::OK);
        assert_ne!(std::fs::read(dir.path().join("tpm.pin")).unwrap(), pin_before);

        assert_eq!(
            s.handle(
                &Label::TrustedUi,
                op::U_GRANT,
                &body(|w| {
                    w.str("alice");
                    w.raw(&[0x64; 32]);
                    w.str("org.example.vault");
                    w.raw(&item_id);
                })
            )
            .status,
            status::OK
        );
        let rel = s.handle(&app, op::RELEASE, &body(|w| w.raw(&item_id)));
        assert_eq!(rel.status, status::OK);
        assert_eq!(&rel.body.bytes()[4..], b"survives-tpm-replacement");
    }

    // Fresh arcad restart on TPM B unlocks cleanly with pass_new, refuses pass_old.
    {
        let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm_b.spec()));
        assert!(s.open_machine().is_err()); // machine.tpm was for TPM A until re-sealed; user still unlocks
        assert_eq!(
            s.handle(
                &Label::Vestibulum,
                op::V_UNLOCK,
                &body(|w| {
                    w.str("alice");
                    w.raw(&pass_old);
                })
            )
            .status,
            status::WRONG_ROOT
        );
        assert_eq!(
            s.handle(
                &Label::Vestibulum,
                op::V_UNLOCK,
                &body(|w| {
                    w.str("alice");
                    w.raw(&pass_new);
                })
            )
            .status,
            status::OK
        );
        assert_eq!(
            s.handle(
                &Label::TrustedUi,
                op::U_GRANT,
                &body(|w| {
                    w.str("alice");
                    w.raw(&[0x64; 32]);
                    w.str("org.example.vault");
                    w.raw(&item_id);
                })
            )
            .status,
            status::OK
        );
        let rel = s.handle(&app, op::RELEASE, &body(|w| w.raw(&item_id)));
        assert_eq!(rel.status, status::OK);
        assert_eq!(&rel.body.bytes()[4..], b"survives-tpm-replacement");
    }
}

#[test]
fn p4_dbsc_and_device_bound_passkeys_plus_firmware_advisory() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let pass = [0x71u8; 32];
    let rec = [0x72u8; 32];
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_CREATE,
            &body(|w| {
                w.str("alice");
                w.raw(&pass);
                w.raw(&rec);
            })
        )
        .status,
        status::OK
    );

    // 1. DBSC TPM-resident P-256 signing key.
    let broker = Label::WebBroker {
        user: "alice".into(),
        publisher: [0x12; 32],
        app_id: "org.atrium.navigator".into(),
    };
    let created = s.handle(
        &broker,
        broker_op::W_DBSC_CREATE,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.str("sess-42");
        }),
    );
    assert_eq!(created.status, status::OK);
    let created_bytes = created.body.bytes();
    assert_eq!(created_bytes.len(), 16 + 65);
    let dbsc_id: [u8; 16] = created_bytes[..16].try_into().unwrap();
    let dbsc_sec1 = created_bytes[16..].to_vec();

    // Verify Arca store holds wrapped ATRMKEY1 blob, NOT raw 32-byte P-256 scalar.
    let web_rec = Recipient::endpoint(arca_store::Scheme::Https, "login.example.com", 443, Some("default")).unwrap();
    let web_access = Access {
        persona: broker_op::WEB_PERSONA,
        recipient: &web_rec,
    };
    let mut disk_store = Store::open(&dir.path().join("users/alice"), "alice").unwrap();
    let a = RootKey::from_bytes(&pass).unwrap();
    let auth = arcad::tpm::derive_user_tpm_auth(&a);
    let tpm_s = s
        .tpm_runtime_mut()
        .unwrap()
        .unseal_user_secret(&dir.path().join("users/alice"), &auth)
        .unwrap();
    let final_root = arcad::tpm::derive_user_root(&a, &tpm_s, None).unwrap();
    let persona_secrets = s
        .tpm_runtime_mut()
        .unwrap()
        .unseal_all_persona_secrets(&dir.path().join("users/alice"))
        .unwrap();
    disk_store
        .unlock_with_personas(&final_root, &persona_secrets)
        .unwrap();
    let (meta, raw_blob) = disk_store
        .release(&ItemId(dbsc_id), &web_access, None)
        .unwrap();
    assert_eq!(meta.kind, Kind::DbscKey);
    assert!(SealedP256Key::is_tpm_blob(raw_blob.as_ref()));
    drop(raw_blob);

    // W_DBSC_PUBKEY matches W_DBSC_CREATE pubkey.
    let pk_rep = s.handle(
        &broker,
        broker_op::W_DBSC_PUBKEY,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.raw(&dbsc_id);
        }),
    );
    assert_eq!(pk_rep.status, status::OK);
    assert_eq!(pk_rep.body.bytes(), dbsc_sec1.as_slice());

    // W_DBSC_SIGN runs TPM2_Sign and produces valid ECDSA DER signature.
    let challenge = b"dbsc-jwt-signing-input-0123456789";
    let sig_rep = s.handle(
        &broker,
        broker_op::W_DBSC_SIGN,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.raw(&dbsc_id);
            w.bytes(challenge);
        }),
    );
    assert_eq!(sig_rep.status, status::OK);
    let dbsc_vk = VerifyingKey::from_sec1_bytes(&dbsc_sec1).unwrap();
    let dbsc_sig = Signature::from_der(sig_rep.body.bytes()).unwrap();
    dbsc_vk.verify(challenge, &dbsc_sig).unwrap();

    // 2. Device-bound passkey (`device_bound=1`, `BE=0`) + software passkey (`device_bound=0`, `BE=1`).
    let sigillum = Label::Service("sigillumd".into());
    let hw_create = s.handle(
        &sigillum,
        sigillum_op::P_CREATE,
        &body(|w| {
            w.str("alice");
            w.str("bank.example.com");
            w.bytes(b"handle-hw");
            w.str("alice@bank");
            w.str("Alice HW");
            w.u8(1); // uv
            w.u8(1); // device_bound
        }),
    );
    assert_eq!(hw_create.status, status::OK);
    let mut r = Reader::new(hw_create.body.bytes());
    let hw_id = r.array::<16>().unwrap();
    let hw_ad = r.bytes(1024).unwrap().to_vec();
    r.end().unwrap();
    // BE bit (0x08) MUST be 0 on device-bound passkey, UP (0x01) + UV (0x04) + AT (0x40) set.
    assert_eq!(hw_ad[32] & 0x08, 0, "device-bound passkey must have BE=0");
    assert_ne!(hw_ad[32] & 0x45, 0);

    // Inspect stored passkey item: must be Kind::DeviceBoundP256 with ATRMKEY1 blob.
    let bank_rec = Recipient::rp_id("bank.example.com").unwrap();
    let mut disk_store2 = Store::open(&dir.path().join("users/alice"), "alice").unwrap();
    let persona_secrets2 = s
        .tpm_runtime_mut()
        .unwrap()
        .unseal_all_persona_secrets(&dir.path().join("users/alice"))
        .unwrap();
    disk_store2
        .unlock_with_personas(&final_root, &persona_secrets2)
        .unwrap();
    let (pk_meta, pk_blob) = disk_store2
        .release(
            &ItemId(hw_id),
            &Access {
                persona: "main",
                recipient: &bank_rec,
            },
            None,
        )
        .unwrap();
    assert_eq!(pk_meta.kind, Kind::DeviceBoundP256);
    assert!(SealedP256Key::is_tpm_blob(pk_blob.as_ref()));
    drop(pk_blob);

    // P_LIST shows the device-bound passkey.
    let listed = s.handle(
        &sigillum,
        sigillum_op::P_LIST,
        &body(|w| {
            w.str("alice");
            w.str("bank.example.com");
        }),
    );
    assert_eq!(listed.status, status::OK);
    let mut lr = Reader::new(listed.body.bytes());
    assert_eq!(lr.u32().unwrap(), 1);
    assert_eq!(lr.array::<16>().unwrap(), hw_id);

    // P_ASSERT executes TPM2_Sign with BE=0.
    let cdh = [0x5Au8; 32];
    let hw_assert = s.handle(
        &sigillum,
        sigillum_op::P_ASSERT,
        &body(|w| {
            w.str("alice");
            w.str("bank.example.com");
            w.raw(&hw_id);
            w.u8(1);
            w.raw(&cdh);
        }),
    );
    assert_eq!(hw_assert.status, status::OK);
    let mut ar = Reader::new(hw_assert.body.bytes());
    let assert_ad = ar.bytes(256).unwrap().to_vec();
    let assert_sig_der = ar.bytes(256).unwrap().to_vec();
    let assert_handle = ar.bytes(64).unwrap().to_vec();
    ar.end().unwrap();
    assert_eq!(assert_ad[32] & 0x08, 0, "assertion BE must be 0");
    assert_eq!(assert_handle, b"handle-hw");
    assert!(!assert_sig_der.is_empty());

    // Extract COSE X/Y from attested credential data in hw_ad to verify assertion signature!
    let x = &hw_ad[37 + 16 + 2 + 16 + 10..37 + 16 + 2 + 16 + 10 + 32];
    let y = &hw_ad[37 + 16 + 2 + 16 + 10 + 32 + 3..37 + 16 + 2 + 16 + 10 + 32 + 3 + 32];
    let mut sec1_uncomp = Vec::with_capacity(65);
    sec1_uncomp.push(0x04);
    sec1_uncomp.extend_from_slice(x);
    sec1_uncomp.extend_from_slice(y);
    let hw_vk = VerifyingKey::from_sec1_bytes(&sec1_uncomp).unwrap();
    let mut signed = assert_ad.clone();
    signed.extend_from_slice(&cdh);
    hw_vk
        .verify(&signed, &Signature::from_der(&assert_sig_der).unwrap())
        .unwrap();

    // 3. Known-bad TPM firmware refuses Sign key creation & use, while still allowing sealing!
    s.tpm_runtime_mut()
        .unwrap()
        .set_firmware_advisory_override(Some(FirmwareAdvisory {
            id: "CVE-TEST-ROCA-ECDSA",
            summary: "test known-vulnerable TPM ECDSA firmware",
            allow_sealing: true,
            allow_device_bound_signing: false,
        }));

    // Sealing/lock/unlock MUST STILL SUCCEED!
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&pass);
            })
        )
        .status,
        status::OK
    );

    // P-256 Sign / Create MUST BE REFUSED with TPM_FIRMWARE_UNTRUSTED!
    assert_eq!(
        s.handle(
            &broker,
            broker_op::W_DBSC_CREATE,
            &body(|w| {
                proto::write_endpoint(w, "other.example.com", 443);
                w.str("default");
                w.str("sess-99");
            })
        )
        .status,
        status::TPM_FIRMWARE_UNTRUSTED
    );
    assert_eq!(
        s.handle(
            &broker,
            broker_op::W_DBSC_SIGN,
            &body(|w| {
                proto::write_endpoint(w, "login.example.com", 443);
                w.str("default");
                w.raw(&dbsc_id);
                w.bytes(b"challenge-blocked");
            })
        )
        .status,
        status::TPM_FIRMWARE_UNTRUSTED
    );
    assert_eq!(
        s.handle(
            &sigillum,
            sigillum_op::P_CREATE,
            &body(|w| {
                w.str("alice");
                w.str("blocked.example.com");
                w.bytes(b"h");
                w.str("u");
                w.str("U");
                w.u8(1);
                w.u8(1);
            })
        )
        .status,
        status::TPM_FIRMWARE_UNTRUSTED
    );
    assert_eq!(
        s.handle(
            &sigillum,
            sigillum_op::P_ASSERT,
            &body(|w| {
                w.str("alice");
                w.str("bank.example.com");
                w.raw(&hw_id);
                w.u8(1);
                w.raw(&cdh);
            })
        )
        .status,
        status::TPM_FIRMWARE_UNTRUSTED
    );

    // Clear advisory override -> W_DBSC_SIGN and W_DBSC_DELETE work again.
    s.tpm_runtime_mut()
        .unwrap()
        .set_firmware_advisory_override(None);
    assert_eq!(
        s.handle(
            &broker,
            broker_op::W_DBSC_DELETE,
            &body(|w| {
                proto::write_endpoint(w, "login.example.com", 443);
                w.str("default");
                w.raw(&dbsc_id);
            })
        )
        .status,
        status::OK
    );
    assert_eq!(
        s.handle(
            &broker,
            broker_op::W_DBSC_SIGN,
            &body(|w| {
                proto::write_endpoint(w, "login.example.com", 443);
                w.str("default");
                w.raw(&dbsc_id);
                w.bytes(b"deleted");
            })
        )
        .status,
        status::DENIED
    );

    // W_DBSC_DELETE MUST NOT delete a non-DbscKey item (e.g. a Kind::Cookie in WEB_PERSONA).
    let set_cookie = s.handle(
        &broker,
        broker_op::W_SCRIPT_SET_COOKIE,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.str("/");
            w.str("sid=keepme");
        }),
    );
    assert_eq!(set_cookie.status, status::OK);

    let mut disk_store3 = Store::open(&dir.path().join("users/alice"), "alice").unwrap();
    let persona_secrets3 = s
        .tpm_runtime_mut()
        .unwrap()
        .unseal_all_persona_secrets(&dir.path().join("users/alice"))
        .unwrap();
    disk_store3
        .unlock_with_personas(&final_root, &persona_secrets3)
        .unwrap();
    let cookie_id = disk_store3
        .list(&web_access)
        .unwrap()
        .into_iter()
        .find(|m| m.kind == Kind::Cookie)
        .expect("cookie stored in WEB_PERSONA")
        .id;

    let del_cookie = s.handle(
        &broker,
        broker_op::W_DBSC_DELETE,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.raw(&cookie_id.0);
        }),
    );
    assert_eq!(del_cookie.status, status::DENIED);

    let got_cookie = s.handle(
        &broker,
        broker_op::W_SCRIPT_COOKIES,
        &body(|w| {
            proto::write_endpoint(w, "login.example.com", 443);
            w.str("default");
            w.str("/");
        }),
    );
    assert_eq!(got_cookie.status, status::OK);
    assert_eq!(got_cookie.body.bytes(), b"sid=keepme");
}

#[test]
fn p4_persona_wrapping_secret_rotation_crypto_erase() {
    let dir = TempDir::new().unwrap();
    let tpm = SwtpmInstance::start();

    let mut s = new_state(dir.path(), TpmConfig::Swtpm(tpm.spec()));
    s.open_machine().unwrap();
    let kr = Arc::new(Mutex::new(MemKeyring::default()));
    s.keyring = Some(Box::new(kr));

    let pass = [0x81u8; 32];
    let rec = [0x82u8; 32];
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_CREATE,
            &body(|w| {
                w.str("alice");
                w.raw(&pass);
                w.raw(&rec);
            })
        )
        .status,
        status::OK
    );

    // Mint a volume key under persona "work" (AfterFirstUnlock).
    let uuid = [0x99u8; 16];
    let minted = s.handle(
        &Label::Service("dispensatord".into()),
        volume_op::VK_MINT,
        &body(|w| {
            w.str("alice");
            w.str("work");
            w.raw(&uuid);
            w.u64(0);
            w.str("work-disk");
        }),
    );
    assert_eq!(minted.status, status::OK);

    // Find the persona .tpm blob for "work" and snapshot both .tpm and groups/.
    let personas_dir = dir.path().join("users/alice/personas");
    let groups_dir = dir.path().join("users/alice/groups");
    let tpm_files: Vec<PathBuf> = std::fs::read_dir(&personas_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "tpm"))
        .collect();
    assert_eq!(tpm_files.len(), 1);
    let work_tpm_path = tpm_files[0].clone();
    let work_tpm_v1 = std::fs::read(&work_tpm_path).unwrap();
    let work_groups_v1: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&groups_dir)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap()))
        .collect();
    assert!(!work_groups_v1.is_empty());

    let c1 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();

    // Rotate wrapping secret for persona "work" -> bumps NV counter, rewrites .tpm & group ciphertexts.
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_ROTATE_PERSONA,
            &body(|w| {
                w.str("alice");
                w.str("work");
            })
        )
        .status,
        status::OK
    );
    let c2 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert_eq!(c2, c1 + 1);
    let work_tpm_v2 = std::fs::read(&work_tpm_path).unwrap();
    assert_ne!(work_tpm_v1, work_tpm_v2);

    // Item under "work" still opens after lock + unlock using the rotated .tpm secret.
    assert_eq!(
        s.handle(&Label::Vestibulum, op::V_LOCK, &body(|w| w.str("alice"))).status,
        status::OK
    );
    assert_eq!(
        s.handle(
            &Label::Vestibulum,
            op::V_UNLOCK,
            &body(|w| {
                w.str("alice");
                w.raw(&pass);
            })
        )
        .status,
        status::OK
    );
    let loaded = s.handle(
        &Label::Service("dispensatord".into()),
        volume_op::VK_LOAD,
        &body(|w| {
            w.str("alice");
            w.str("work");
            w.raw(&minted.body.bytes()[..16]);
            w.raw(&uuid);
            w.u64(0);
        }),
    );
    assert_eq!(loaded.status, status::OK);

    // Restore OLD group ciphertext BEFORE opening/unlocking with the rotated persona secret -> MUST FAIL to unwrap!
    for (p, data) in &work_groups_v1 {
        let a = RootKey::from_bytes(&pass).unwrap();
        let auth = arcad::tpm::derive_user_tpm_auth(&a);
        let tpm_s = s.tpm_runtime_mut().unwrap().unseal_user_secret(&dir.path().join("users/alice"), &auth).unwrap();
        let final_root = arcad::tpm::derive_user_root(&a, &tpm_s, None).unwrap();
        let persona_secrets = s.tpm_runtime_mut().unwrap().unseal_all_persona_secrets(&dir.path().join("users/alice")).unwrap();

        let cur = std::fs::read(p).unwrap();
        std::fs::write(p, data).unwrap();
        let mut s_check = Store::open(&dir.path().join("users/alice"), "alice").unwrap();
        let unlock_or_list_res = s_check
            .unlock_with_personas(&final_root, &persona_secrets)
            .and_then(|()| {
                let rec_vol = Recipient::service("atrium-volumes").unwrap();
                s_check.list(&Access {
                    persona: "work",
                    recipient: &rec_vol,
                })
            });
        std::fs::write(p, cur).unwrap();
        assert!(unlock_or_list_res.is_err(), "old pre-rotation group ciphertext must fail with rotated persona secret");
    }

    // PERSONA_DESTROY removes all items and rotates the persona secret again (crypto-erase).
    let c_before_destroy = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    let destroyed = s.handle(
        &Label::Service("atrium-volumes".into()),
        volume_op::PERSONA_DESTROY,
        &body(|w| {
            w.str("alice");
            w.str("work");
        }),
    );
    assert_eq!(destroyed.status, status::OK);
    let c3 = s.tpm_runtime_mut().unwrap().read_nv_counter().unwrap();
    assert_eq!(c3, c_before_destroy + 1);
    assert_ne!(std::fs::read(&work_tpm_path).unwrap(), work_tpm_v2);
}
