//! Every service manifest that ships in this repo must be accepted by the
//! jaild policy that ships beside it — checked here, not discovered at boot.
//!
//! WHY: jaild refuses `path = "/"` (portcullis.md §9.1: a host-root jail has no
//! filesystem or device isolation). Until 2026-09-13 the validator special-cased
//! `/` in, "because smoke tests use it", and ten shipped manifests did. A
//! manifest regressing onto `/`, or declaring a mount the policy would refuse,
//! should fail `cargo test` rather than a supervisor log line after a reboot.

use std::path::{Path, PathBuf};

use jaild::protocol::MountSpec;
use jaild::validator::validate_create;
use jaild_policy::Policy;
use portcullisd::system_services::load_dir;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().to_path_buf()
}

fn policy() -> Policy {
    Policy::load(repo().join("etc/jaild.policy.toml")).expect("load shipped jaild policy")
}

/// Every directory in the tree that holds service or session manifests.
const MANIFEST_DIRS: &[&str] = &[
    "etc/services.d",
    "portcullis/ostiarius/etc/services.d",
    "portcullis/ostiarius/etc/session.d",
    "memoryd/etc/services.d",
    "memfed/etc/services.d",
    "stoa/etc/services.d",
    "frescod/etc/services.d",
    "lyra/etc/services.d",
    "choragus/etc/services.d",
    "limen/etc/services.d",
    "arca/arca-ssh-agent/etc/services.d",
];

#[test]
fn no_shipped_manifest_uses_the_host_root() {
    let mut seen = 0;
    for d in MANIFEST_DIRS {
        let out = load_dir(&repo().join(d)).expect("read manifest dir");
        assert!(out.errors.is_empty(), "{d}: unparseable manifests {:?}", out.errors);
        for m in out.manifests {
            seen += 1;
            assert_ne!(m.path, "/", "{d}/{}: path = \"/\" has no isolation", m.name);
            assert!(m.path.starts_with("/var/lib/atrium/jails/"),
                "{d}/{}: jail root {:?} is not a per-jail root", m.name, m.path);
        }
    }
    assert!(seen >= 10, "only {seen} manifests found — MANIFEST_DIRS is stale");
}

#[test]
fn shipped_smoke_manifests_pass_the_shipped_policy() {
    // The smoke set exercises exec, restart, give-up, slow-fail, network,
    // volumes, init, relaunch and aqueduct. Full validation, including the
    // mounts bootstrap adds itself (capability sockets).
    let p = policy();
    let out = load_dir(&repo().join("etc/services.d")).expect("read etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    assert_eq!(out.manifests.len(), 10, "expected the ten smoke manifests");
    for m in out.manifests {
        let mut req = m.to_create_request().unwrap();
        if m.capabilities.attach_mount {
            req.mounts.push(MountSpec { noexec: false,
                source: "/var/run/atrium/caps/portcullisd/".into(),
                dest:   "/atrium/sockets/portcullisd/".into(),
                kind:   jaild::protocol::MountKind::RoNullfs,
                size_mb: None,
                owner: None,
            });
        }
        if let Err(e) = validate_create(&req, &p) {
            panic!("{}: jaild would refuse it: {e:?}", m.name);
        }
    }
}

/// lyrad's manifest (lyra-v1.md §3) passes the shipped policy, including the
/// pin on the atrium_audio ruleset (24): the sound card is lyrad's alone.
#[test]
fn lyrad_manifest_passes_the_shipped_policy_and_owns_the_audio_ruleset() {
    let p = policy();
    let out = load_dir(&repo().join("lyra/etc/services.d")).expect("read lyra/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-lyrad").expect("atrium-lyrad manifest");
    let req = m.to_create_request().unwrap();
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-lyrad: jaild would refuse it: {e:?}");
    }
    let pin = p.devfs_rulesets.pin(24).expect("ruleset 24 is pinned");
    assert_eq!((pin.jail_name.as_str(), pin.uid), ("atrium-lyrad", 65016));
}

/// choragusd's manifest (lyra-v1.md §3) passes the shipped policy.
#[test]
fn choragusd_manifest_passes_the_shipped_policy() {
    let p = policy();
    let out = load_dir(&repo().join("choragus/etc/services.d")).expect("read choragus/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-choragusd").expect("atrium-choragusd manifest");
    if let Err(e) = validate_create(&m.to_create_request().unwrap(), &p) {
        panic!("atrium-choragusd: jaild would refuse it: {e:?}");
    }
}

/// limend's manifest (limen.md §1) passes the shipped policy: its socket is
/// supervisor-bound under its own rw mount, it runs as _limen, and it has no
/// network.
#[test]
fn limend_manifest_passes_the_shipped_policy() {
    let p = policy();
    let out = load_dir(&repo().join("limen/etc/services.d")).expect("read limen/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-limend").expect("atrium-limend manifest");
    let req = m.to_create_request().unwrap();
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-limend: jaild would refuse it: {e:?}");
    }
    for file in ["/etc/passwd", "/etc/master.passwd", "/etc/pwd.db", "/etc/spwd.db"] {
        assert!(!req.mounts.iter().any(|mount| Path::new(file).starts_with(&mount.source)),
            "limend would receive host account file {file}");
    }
    assert_eq!(m.exec.as_ref().map(|e| e.uid), Some(65022));
    assert!(m.sockets.iter().any(|s| s.path == "/atrium/sockets/limen/limend.sock"),
        "limend.sock is not supervisor-bound");
}

/// Arca's SSH agent (arca.md §9.1): jaild takes it as shipped, as _arca-ssh.
#[test]
fn ssh_agent_manifest_passes_the_shipped_policy() {
    let p = policy();
    let out = load_dir(&repo().join("arca/arca-ssh-agent/etc/services.d")).expect("read its services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-ssh-agent").expect("atrium-ssh-agent manifest");
    if let Err(e) = validate_create(&m.to_create_request().unwrap(), &p) {
        panic!("atrium-ssh-agent: jaild would refuse it: {e:?}");
    }
    assert_eq!(m.exec.as_ref().map(|e| e.uid), Some(65047));
}
