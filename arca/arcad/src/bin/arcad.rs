//! `arcad` — Arca, the system secret store (docs/spec/arca.md).
//!
//! Environment:
//! - `ARCA_DIR` (default `/var/db/arca`): the per-user stores and audit log.
//! - `ARCA_SOCKET` (default `/atrium/sockets/arca/arcad.sock`).
//! - `ARCA_APP_REGISTRY` (default the launch registry).
//! - `ARCA_WEB_BROKER`: `app_id publisher-hex`, the app that issues web
//!   tickets (arca.md §8.2); unset, no web courier gets a cookie.
//! - `ARCA_FILE_MANAGER`: `app_id publisher-hex`, the file manager that may
//!   save network shares' credentials (network-shares.md §5.2).
//! - `ARCA_PASSWORDS`: `app_id publisher-hex`, the Passwords app
//!   (passwords.md §2), set in root's rc.conf; it is served only while the
//!   system policy grants its installed manifest.
//! - `ARCA_SHARE_REGISTRY` (default `/var/run/atrium/share-registry`): the
//!   share servers' labels, written by dispensatord.
//! - `ARCA_VESTIBULUM_UID`, `ARCA_UI_UID`: the system uids allowed the
//!   Vestibulum and trusted-UI ops. Unset = nobody.
//! - `ARCA_SIGILLUM_SOCKET` (default `/atrium/sockets/sigillum/sigillumd.sock`):
//!   sigillumd, which verifies the user before each use of a
//!   verify-each-use item (sigillum.md §8); `none`: those items stay
//!   unusable (`NEEDS_VERIFICATION`).
//! - `ARCA_TESSERA_KEYRING` (default `/dev/tesserakeys`, FreeBSD only): the
//!   kernel keyring Tessera volume keys are loaded into.
//! - `ARCA_TPM_PATH` (default `/dev/tpm0`, FreeBSD only): TPM 2.0 device node.
//! - `ARCA_TPM_SWTPM`: `swtpm` endpoint (`unix:/path` or `tcp:host:port`,
//!   or `none`), overriding `ARCA_TPM_PATH`.
//! - `ARCA_BOOT_DIR`: boot directory searched for active slot policy/manifest auto-discovery (default `/boot`).
//! - `ARCA_BOOT_POLICY`: optional signed boot PCR policy file (`ATRMBPL1` or `ATRMBPL2`).
//! - `ARCA_BOOT_MANIFEST`: optional signed Atrium boot manifest file (companion `<path>.sig` or `ARCA_BOOT_MANIFEST_SIG`).
//! - `ARCA_ROOT_TOML`: Opifex `root.toml` holding `"boot"` keys (default `/etc/atrium/opifex/root.toml`, fallback `<boot_dir>/root.toml`).
//! - `ARCA_ALLOW_UNSIGNED=1`: development only; serves apps launched without
//!   a verified publisher. Logged loudly.
//!
//! arcad hardens itself before reading anything: no core dumps, not
//! traceable. It never opens a network socket.

use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arcad::label::{Label, Resolver};

const MAX_CONNS: usize = 256;

fn env_uid(name: &str) -> Option<u32> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn main() -> ExitCode {
    if let Err(e) = arca_store::secret::harden_process() {
        eprintln!("arcad: cannot harden process: {e}");
        return ExitCode::FAILURE;
    }
    let dir = std::env::var("ARCA_DIR").unwrap_or_else(|_| "/var/db/arca".into());
    let sock = std::env::var("ARCA_SOCKET").unwrap_or_else(|_| "/atrium/sockets/arca/arcad.sock".into());
    let resolver = Resolver {
        registry: std::env::var("ARCA_APP_REGISTRY")
            .unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into())
            .into(),
        vestibulum_uid: env_uid("ARCA_VESTIBULUM_UID"),
        ui_uid: env_uid("ARCA_UI_UID"),
        allow_unsigned: std::env::var("ARCA_ALLOW_UNSIGNED").as_deref() == Ok("1"),
        courier_registry: Some(
            std::env::var("ARCA_COURIER_REGISTRY").unwrap_or_else(|_| arcad::courier::DEFAULT_REGISTRY.into()).into(),
        ),
        web_broker: std::env::var("ARCA_WEB_BROKER").ok().and_then(|s| arcad::label::parse_web_broker(&s)),
        share_registry: Some(
            std::env::var("ARCA_SHARE_REGISTRY").unwrap_or_else(|_| arcad::share::DEFAULT_REGISTRY.into()).into(),
        ),
        file_manager: std::env::var("ARCA_FILE_MANAGER").ok().and_then(|s| arcad::label::parse_web_broker(&s)),
        services: std::env::var("ARCA_SERVICES").ok().map(|s| arcad::label::parse_services(&s)).unwrap_or_default(),
        passwords: std::env::var("ARCA_PASSWORDS").ok().and_then(|s| arcad::label::parse_web_broker(&s)).map(|(publisher, app_id)| {
            arcad::label::PasswordsApp { publisher, app_id, granted: arcad::label::passwords_granted }
        }),
    };
    if resolver.allow_unsigned {
        eprintln!("arcad: WARNING ARCA_ALLOW_UNSIGNED=1: unsigned apps are served; development only");
    }
    let state = match arcad::server::State::new(dir.clone().into()) {
        Ok(mut s) => {
            s.mail_sign_ins.registration = std::env::var("ARCA_MICROSOFT_CLIENT_ID").ok().filter(|id| arcad::oauth::client_id_ok(id));
            s.mail_sign_ins.mail_publisher = std::env::var("ARCA_MAIL_PUBLISHER").ok()
                .and_then(|hex| arcad::label::parse_web_broker(&format!("org.atrium.mail {hex}")))
                .map(|(publisher, _)| publisher);
            #[cfg(all(target_os = "freebsd", feature = "legacy-smime-integration"))]
            if std::env::var("ARCA_LEGACY_SMIME_SYNTHETIC_USER").as_deref()
                == Ok(arcad::server::integration::SYNTHETIC_USER)
            {
                s.legacy_smime_registry = Some(resolver.registry.clone());
            }
            // TPM 2.0 configuration (`tpm-boot.md` §4, §8 P2): owns `/dev/tpm0`
            // (or `ARCA_TPM_SWTPM`), seals the machine store key, and enforces
            // the NV monotonic rollback counter. Falls back to Tier N only when
            // no TPM is present and no TPM-enrolled store exists.
            s.set_tpm_config(arcad::tpm::TpmConfig::from_env());
            let explicit_policy = env_opt("ARCA_BOOT_POLICY");
            let explicit_manifest = env_opt("ARCA_BOOT_MANIFEST");
            let explicit_root_toml = env_opt("ARCA_ROOT_TOML");
            let boot_dir = env_opt("ARCA_BOOT_DIR").unwrap_or_else(|| "/boot".into());
            let has_boot_manifest = explicit_manifest.is_some();
            if let Some(ref bp_path) = explicit_policy {
                match arcad::tpm::BootPolicyConfig::load_any_file(std::path::Path::new(bp_path)) {
                    Ok((_cfg, Some(v2))) => {
                        if !has_boot_manifest {
                            eprintln!("arcad: ARCA_BOOT_POLICY ({bp_path}) is ATRMBPL2 (release-bound) but ARCA_BOOT_MANIFEST is unset; refusing");
                            s.fail_boot_config();
                        } else {
                            s.set_boot_policy_v2(v2);
                        }
                    }
                    Ok((cfg, None)) => s.set_boot_policy(cfg),
                    Err(e) => {
                        eprintln!("arcad: ARCA_BOOT_POLICY ({bp_path}): {e:?}");
                        s.fail_boot_config();
                    }
                }
            }
            if let Some(ref bm_path) = explicit_manifest {
                let sig_path = env_opt("ARCA_BOOT_MANIFEST_SIG")
                    .unwrap_or_else(|| format!("{bm_path}.sig"));
                let root_path = explicit_root_toml
                    .clone()
                    .unwrap_or_else(|| "/etc/atrium/opifex/root.toml".into());
                match arcad::tpm::BootTrustConfig::load_files(
                    std::path::Path::new(&root_path),
                    std::path::Path::new(bm_path),
                    std::path::Path::new(&sig_path),
                ) {
                    Ok(bt) => s.set_boot_trust(bt),
                    Err(e) => {
                        eprintln!("arcad: ARCA_BOOT_MANIFEST ({bm_path}): {e:?}");
                        s.fail_boot_config();
                    }
                }
            }
            // Open the Tessera kernel keyring BEFORE `open_machine()` so FDE systems
            // can query `TKEY_FDE_GET_ARCA_BIND` and bind `machine.tpm` to boot FDE.
            #[cfg(target_os = "freebsd")]
            {
                let path = std::env::var("ARCA_TESSERA_KEYRING").unwrap_or_else(|_| arcad::volume::dev::PATH.into());
                match arcad::volume::dev::Device::open(&path) {
                    Ok(d) => {
                        eprintln!("arcad: Tessera keyring {path} open");
                        s.keyring = Some(Box::new(d));
                    }
                    Err(e) => eprintln!("arcad: {path}: {e}; volume keys unavailable"),
                }
            }
            // Auto-discover the active A/B slot's boot-post.policy + boot.manifest(.sig)
            // when `ARCA_BOOT_POLICY` is unset (`docs/spec/tessera-fde.md` §4.2).
            if explicit_policy.is_none() {
                let bootfile = arcad::tpm::query_kern_bootfile();
                if let Some(disc) = arcad::tpm::discover_slot_boot_files(
                    std::path::Path::new(&boot_dir),
                    bootfile.as_deref(),
                    explicit_root_toml.as_deref().map(std::path::Path::new),
                    std::path::Path::new("/etc/atrium/opifex/root.toml"),
                ) {
                    match arcad::tpm::BootPolicyConfig::load_any_file(&disc.policy_path) {
                        Ok((_cfg, Some(v2))) => {
                            if has_boot_manifest {
                                s.set_boot_policy_v2(v2);
                                eprintln!(
                                    "arcad: auto-loaded boot policy {}",
                                    disc.policy_path.display()
                                );
                            } else if let (Some(mp), Some(sp), Some(rp)) =
                                (&disc.manifest_path, &disc.sig_path, &disc.root_toml_path)
                            {
                                match arcad::tpm::BootTrustConfig::load_files(rp, mp, sp) {
                                    Ok(bt) => {
                                        s.set_boot_trust(bt);
                                        s.set_boot_policy_v2(v2);
                                        eprintln!(
                                            "arcad: auto-loaded boot policy {} + manifest {}",
                                            disc.policy_path.display(),
                                            mp.display()
                                        );
                                    }
                                    Err(e) => {
                                        eprintln!(
                                            "arcad: auto-discovered boot manifest ({}): {e:?}",
                                            mp.display()
                                        );
                                        s.fail_boot_config();
                                    }
                                }
                            } else {
                                eprintln!(
                                    "arcad: auto-discovered {} is ATRMBPL2 (release-bound) but boot.manifest(.sig)/root.toml are missing; refusing",
                                    disc.policy_path.display()
                                );
                                s.fail_boot_config();
                            }
                        }
                        Ok((cfg, None)) => {
                            s.set_boot_policy(cfg);
                            eprintln!(
                                "arcad: auto-loaded boot policy {}",
                                disc.policy_path.display()
                            );
                        }
                        Err(e) => {
                            eprintln!(
                                "arcad: auto-discovered boot policy ({}): {e:?}",
                                disc.policy_path.display()
                            );
                            s.fail_boot_config();
                        }
                    }
                }
            }
            // The machine store (§6.4) serves system services at the login
            // screen; a failure here leaves users' stores working.
            if let Err(e) = s.open_machine() {
                eprintln!("arcad: machine store: {e:?}");
            }
            Arc::new(Mutex::new(s))
        }
        Err(e) => {
            eprintln!("arcad: state dir {dir}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let _ = std::fs::remove_file(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("arcad: bind {sock}: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Anyone may connect: identity is the peer uid, checked per connection.
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666));
    eprintln!("arcad: listening on {sock}, stores in {dir}");
    let verifier: Option<Arc<dyn arcad::verify::Verify>> = match std::env::var("ARCA_SIGILLUM_SOCKET") {
        Ok(v) if v == "none" => None,
        v => Some(Arc::new(arcad::verify::Sigillum::new(v.unwrap_or_else(|_| "/atrium/sockets/sigillum/sigillumd.sock".into())))),
    };
    let live = Arc::new(AtomicUsize::new(0));
    // First-boot restore's socket (backup.md §15.8), when its directory is
    // mounted here: root only, one connection at a time, RS_* only.
    let setup_sock = std::env::var("ARCA_SETUP_SOCKET").unwrap_or_else(|_| "/var/run/arca-setup/arcad-setup.sock".into());
    if std::path::Path::new(&setup_sock).parent().is_some_and(|d| d.is_dir()) {
        let _ = std::fs::remove_file(&setup_sock);
        match UnixListener::bind(&setup_sock) {
            Ok(l) => {
                let _ = std::fs::set_permissions(&setup_sock, std::fs::Permissions::from_mode(0o600));
                let state = state.clone();
                std::thread::spawn(move || {
                    for stream in l.incoming() {
                        let Ok(stream) = stream else { continue };
                        if !matches!(portcullis_peer::uid_gid(stream.as_raw_fd()), Ok((0, _))) {
                            continue;
                        }
                        if let Err(e) = arcad::serve_conn_with(stream, &Label::Setup, &state, None) {
                            eprintln!("arcad: setup connection ended: {:?}", e.kind());
                        }
                    }
                });
                eprintln!("arcad: setup socket {setup_sock}");
            }
            Err(e) => eprintln!("arcad: bind {setup_sock}: {e} (no first-boot restore)"),
        }
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if live.load(Ordering::SeqCst) >= MAX_CONNS {
            continue; // dropped: the client sees the connection close
        }
        let (uid, label) = match portcullis_peer::uid_gid(stream.as_raw_fd()) {
            Ok((uid, _)) => (uid, resolver.resolve(uid)),
            Err(_) => (u32::MAX, Label::Unknown),
        };
        let state = state.clone();
        let live = live.clone();
        let verifier = verifier.clone();
        live.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            if let Err(e) = arcad::serve_conn_with(stream, &label, &state, verifier.as_deref()) {
                // No content, only the kind of failure and the peer uid.
                eprintln!("arcad: connection from uid {uid} ended: {:?}", e.kind());
            }
            live.fetch_sub(1, Ordering::SeqCst);
        });
    }
    ExitCode::SUCCESS
}
