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
    "moderamen/etc/services.d",
    "stoa/etc/services.d",
    "frescod/etc/services.d",
    "lyra/etc/services.d",
    "choragus/etc/services.d",
    "monstrator/etc/services.d",
    "opifex-sheet/etc/services.d",
    "praeco/etc/services.d",
    "tabula/etc/services.d",
    "limen/etc/services.d",
    "arca/arcad/etc/services.d",
    "arca/arca-ssh-agent/etc/services.d",
    "horreum/etc/services.d",
    "gpu-brokerd/etc/services.d",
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

/// The GPU broker's manifest (docs/spec/gpu-brokerd.md) passes the shipped
/// policy on its own ruleset (38), which is pinned to it; a service under
/// another name or uid that asks for that ruleset is refused; no other ruleset
/// shows any GPU control node; and `atrium_display=23` exposes neither raw
/// `/dev/atrium-gpu0` nor `/dev/atrium-gpu0sched`.
#[test]
fn the_gpu_control_node_is_shown_to_the_gpu_broker_alone() {
    let p = policy();
    let out = load_dir(&repo().join("gpu-brokerd/etc/services.d")).expect("read gpu-brokerd/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-gpu-broker").expect("atrium-gpu-broker manifest");
    let req = m.to_create_request().unwrap();
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-gpu-broker: jaild would refuse it: {e:?}");
    }
    assert_eq!(req.devfs_ruleset, 38);
    assert_eq!(m.exec.as_ref().map(|e| (e.uid, e.gid)), Some((65014, 65014)), "the broker never runs as root");
    let pin = p.devfs_rulesets.pin(38).expect("ruleset 38 is pinned");
    assert_eq!((pin.jail_name.as_str(), pin.exec_path.as_str(), pin.uid),
               ("atrium-gpu-broker", "/usr/local/bin/atrium-gpu-brokerd", 65014));
    assert!(!pin.name_prefix, "one jail, not a family of them");
    assert!(pin.leases.iter().any(|l| l.contains("broker_lease")));

    let mut other = req.clone();
    other.name = "atrium-gpu-broker-2".into();
    assert!(validate_create(&other, &p).is_err(), "another jail name got the broker's ruleset");
    let mut root = req.clone();
    if let Some(exec) = root.exec.as_mut() {
        exec.uid = 0;
    }
    assert!(validate_create(&root, &p).is_err(), "the broker's ruleset was given to root");

    let rules = std::fs::read_to_string(repo().join("etc/atrium.devfs.rules")).expect("etc/atrium.devfs.rules");
    let mut section = String::new();
    let mut shown_in = Vec::new();
    let mut display_gpu_nodes = Vec::new();
    for line in rules.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some(name) = line.strip_prefix('[') {
            section = name.trim_end_matches(']').to_string();
            continue;
        }
        let Some(rest) = line.strip_prefix("add path ") else { continue };
        let pattern = rest.split_whitespace().next().unwrap_or("").trim_matches('\'');
        if devfs_pattern_matches(pattern, "atrium-gpu0ctl") {
            shown_in.push(section.clone());
        }
        if section == "atrium_display=23"
            && (devfs_pattern_matches(pattern, "atrium-gpu0")
                || devfs_pattern_matches(pattern, "atrium-gpu0sched"))
        {
            display_gpu_nodes.push(pattern.to_string());
        }
    }
    shown_in.dedup();
    assert_eq!(shown_in, ["atrium_gpu_broker=38"], "rulesets whose rules reach /dev/atrium-gpu0ctl");
    assert!(display_gpu_nodes.is_empty(), "atrium_display=23 must not expose raw gpu or gpuNsched nodes: {display_gpu_nodes:?}");
}

/// Whether a devfs rule's path pattern (`*`, `?`; no classes are used in the
/// shipped rules, and one with `[` counts as matching) reaches `name`.
fn devfs_pattern_matches(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    pattern.contains('[') || go(pattern.as_bytes(), name.as_bytes())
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

/// The services behind the clipboard, notifications and links pass the shipped
/// policy as they are, under accounts of their own, and none sees the
/// machine's account files or another service's state.
#[test]
fn desktop_service_manifests_pass_the_shipped_policy() {
    let p = policy();
    for (dir, name, uid, sockets) in [
        ("tabula", "atrium-tabulad", 65039, 0),
        ("praeco", "atrium-praecod", 65019, 2),
        ("monstrator", "atrium-monstratord", 65038, 0),
        ("opifex-sheet", "atrium-opifex-sheetd", 65042, 0),
    ] {
        let out = load_dir(&repo().join(dir).join("etc/services.d")).unwrap();
        assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
        let m = out.manifests.iter().find(|m| m.name == name).expect(name);
        let req = m.to_create_request().unwrap();
        if let Err(e) = validate_create(&req, &p) {
            panic!("{name}: jaild would refuse it: {e:?}");
        }
        assert_eq!((m.exec.as_ref().map(|e| e.uid), m.sockets.len()), (Some(uid), sockets), "{name}");
        for file in ["/etc/passwd", "/etc/pwd.db", "/var/db/arca", "/var/db/choragus", "/atrium/sockets/lyrad"] {
            assert!(!req.mounts.iter().any(|mount| Path::new(file).starts_with(&mount.source)), "{name} would see {file}");
        }
    }
}

/// Every part of the desktop is named after its app id: the launch refuses a
/// manifest whose name is anything else, and the part never starts.
#[test]
fn session_manifests_are_named_after_their_app_id() {
    let out = load_dir(&repo().join("portcullis/ostiarius/etc/session.d")).unwrap();
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    assert!(out.manifests.len() >= 6, "only {} session manifests", out.manifests.len());
    for m in &out.manifests {
        let id = m.app_id.as_deref().unwrap_or_else(|| panic!("{} names no app", m.name));
        assert_eq!(m.name, format!("app-{}", id.replace('.', "-")));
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
fn horreumd_manifest_passes_the_shipped_policy_and_owns_the_backup_node() {
    let p = policy();
    let out = load_dir(&repo().join("horreum/etc/services.d")).expect("read horreum/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-horreumd").expect("atrium-horreumd manifest");
    let req = m.to_create_request().unwrap();
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-horreumd: jaild would refuse it: {e:?}");
    }
    assert!(req.allow_tessera_backup && req.devfs_ruleset == 37);
    assert!(matches!(req.network, jaild::protocol::NetworkConfig::Disable), "horreumd has no network");
    // No mount reaches a backup disk's files or a persona's.
    for host in ["/var/db/horreum", "/home", "/var/db/atrium"] {
        assert!(!req.mounts.iter().any(|mount| Path::new(host).starts_with(&mount.source)),
            "horreumd would see {host}");
    }
    assert_eq!(m.exec.as_ref().map(|e| e.uid), Some(65064));
    // Another jail asking for the grant is refused.
    let mut other = req.clone();
    other.name = "atrium-other".into();
    assert!(validate_create(&other, &p).is_err());
}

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

#[test]
fn arcad_manifest_passes_the_shipped_policy_and_alone_mounts_its_setup_socket() {
    let p = policy();
    let out = load_dir(&repo().join("arca/arcad/etc/services.d")).expect("read its services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out.manifests.iter().find(|m| m.name == "atrium-arcad").expect("atrium-arcad manifest");
    let req = m.to_create_request().unwrap();
    assert!(req.mounts.iter().any(|x| x.source == "/var/run/arca-setup"), "arcad's setup socket dir is mounted");
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-arcad: jaild would refuse it: {e:?}");
    }
    assert_eq!(m.exec.as_ref().map(|e| e.uid), Some(65020));
    let mut other = req.clone();
    other.name = "atrium-other".into();
    assert!(validate_create(&other, &p).is_err(), "another jail may not mount arcad's setup socket");
}

#[test]
fn moderamend_manifest_passes_the_shipped_policy_and_isolates_wm_socket() {
    let p = policy();
    let out = load_dir(&repo().join("moderamen/etc/services.d")).expect("read moderamen/etc/services.d");
    assert!(out.errors.is_empty(), "unparseable: {:?}", out.errors);
    let m = out
        .manifests
        .iter()
        .find(|m| m.name == "atrium-moderamend")
        .expect("atrium-moderamend manifest");
    let req = m.to_create_request().unwrap();
    if let Err(e) = validate_create(&req, &p) {
        panic!("atrium-moderamend: jaild would refuse it: {e:?}");
    }
    assert_eq!(m.exec.as_ref().map(|e| e.uid), Some(65059));
    assert!(m.capabilities.instance_snapshot, "moderamend needs instance_snapshot");
    assert!(m.capabilities.lease_control, "moderamend needs lease_control");
    let pin = p.devfs_rulesets.pin(34).expect("ruleset 34 is pinned");
    assert_eq!((pin.jail_name.as_str(), pin.uid), ("atrium-moderamend", 65059));
    assert!(
        !req.mounts.iter().any(|mnt| {
            mnt.source.contains("/home") || mnt.source.contains("/arca") || mnt.source == "/var/db/atrium"
        }),
        "moderamend must never mount user homes or secrets"
    );

    // Verify forum-wm mounts /var/run/atrium/moderamen-wm while other session components do not.
    let session_out = load_dir(&repo().join("portcullis/ostiarius/etc/session.d")).expect("read session.d");
    assert!(session_out.errors.is_empty(), "session.d errors: {:?}", session_out.errors);
    let wm = session_out
        .manifests
        .iter()
        .find(|s| s.app_id.as_deref() == Some("org.atrium.forum-wm"))
        .expect("forum-wm session manifest");
    let wm_req = wm.to_create_request().unwrap();
    if let Err(e) = validate_create(&wm_req, &p) {
        panic!("forum-wm: jaild would refuse it: {e:?}");
    }
    assert!(
        wm_req
            .mounts
            .iter()
            .any(|mnt| mnt.source == "/var/run/atrium/moderamen-wm"
                && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
        "forum-wm must ro-mount /var/run/atrium/moderamen-wm"
    );
    for other in session_out
        .manifests
        .iter()
        .filter(|s| s.app_id.as_deref() != Some("org.atrium.forum-wm"))
    {
        assert!(
            !other.mounts.iter().any(|mnt| mnt.source.contains("moderamen-wm")),
            "{:?} ({}) must never mount /var/run/atrium/moderamen-wm",
            other.app_id,
            other.name
        );
    }

    // Verify memoryd mounts /var/run/atrium/moderamen-status ro_nullfs and passes policy.
    let mem_out = load_dir(&repo().join("memoryd/etc/services.d")).expect("read memoryd/etc/services.d");
    let mem_m = mem_out.manifests.iter().find(|s| s.name == "atrium-memoryd").expect("atrium-memoryd");
    let mem_req = mem_m.to_create_request().unwrap();
    if let Err(e) = validate_create(&mem_req, &p) {
        panic!("atrium-memoryd: jaild would refuse it: {e:?}");
    }
    assert!(
        mem_req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-status"
            && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
        "memoryd must ro-mount /var/run/atrium/moderamen-status"
    );

    // Phase 3B: moderamend binds moderamen-power (rw_nullfs) and mounts ostiarius sockets (ro_nullfs),
    // session components mount moderamen-power (ro_nullfs), and ostiarius pins ruleset 35 (/dev/backlight/*).
    assert!(
        req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-power"
            && matches!(mnt.kind, jaild::protocol::MountKind::RwNullfs)),
        "moderamend must rw-mount /var/run/atrium/moderamen-power"
    );
    assert!(
        req.mounts.iter().any(|mnt| mnt.source == "/atrium/sockets/ostiarius"
            && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
        "moderamend must ro-mount /atrium/sockets/ostiarius"
    );
    for id in ["org.atrium.forum-bar", "org.atrium.forum-wm", "org.atrium.vestibulum"] {
        let sess_m = session_out
            .manifests
            .iter()
            .find(|s| s.app_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing session manifest {id}"));
        let sess_req = sess_m.to_create_request().unwrap();
        if let Err(e) = validate_create(&sess_req, &p) {
            panic!("{id}: jaild would refuse it: {e:?}");
        }
        assert!(
            sess_req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-power"
                && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
            "{id} must ro-mount /var/run/atrium/moderamen-power"
        );
    }
    let ostiarius_out = load_dir(&repo().join("portcullis/ostiarius/etc/services.d"))
        .expect("read portcullis/ostiarius/etc/services.d");
    assert!(ostiarius_out.errors.is_empty(), "ostiarius errors: {:?}", ostiarius_out.errors);
    let ostiarius_m = ostiarius_out
        .manifests
        .iter()
        .find(|s| s.name == "atrium-ostiarius")
        .expect("atrium-ostiarius manifest");
    let ostiarius_req = ostiarius_m.to_create_request().unwrap();
    if let Err(e) = validate_create(&ostiarius_req, &p) {
        panic!("atrium-ostiarius: jaild would refuse it: {e:?}");
    }
    assert_eq!(ostiarius_req.devfs_ruleset, 35);
    let ost_pin = p.devfs_rulesets.pin(35).expect("ruleset 35 is pinned");
    assert_eq!((ost_pin.jail_name.as_str(), ost_pin.uid), ("atrium-ostiarius", 50093));
}
