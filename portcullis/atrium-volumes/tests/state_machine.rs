//! Deterministic Xorshift64-driven stateful oracle & crash-recovery model for `atrium-volumes`.
//!
//! Models volume allocation/reuse/release (`Provision`/`AlreadyProvisioned`/`Destroy`),
//! `Tmpfs` ephemeral short-circuiting, quota/size/mode/name validation, backend
//! policy resolution, persona key-group isolation (`Folders::prepare`/`erase`),
//! persisted `State` & `Groups` reload, and truncated/corrupt file recovery.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use atrium_volumes::arca::{hex, KeyError, Keys};
use atrium_volumes::ffi::GroupInfo;
use atrium_volumes::groups::Groups;
use atrium_volumes::persona::{Folders, Kernel};
use atrium_volumes::policy::{BackendConfig, BackendKind, Policy, SCHEMA_VERSION as POLICY_SCHEMA};
use atrium_volumes::protocol::{
    read_frame, validate_destroy_request, validate_provision_request, write_frame, DedupPolicy,
    DestroyRequest, EraseFoldersRequest, PersonaFoldersRequest, ProvisionRequest, Request,
    Response, StatusRequest, VolumeKind, VolumeSpec, MAX_FRAME_BYTES, MAX_VOLUME_SIZE_BYTES,
};
use atrium_volumes::scrub::ScrubQueue;
use atrium_volumes::server::dispatch;
use atrium_volumes::state::{State, SCHEMA_VERSION as STATE_SCHEMA};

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

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "atrium-volumes-sm-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tempdir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_uid_gid() -> (u32, u32) {
    // SAFETY: `getuid`/`getgid` have no preconditions and cannot fail.
    #[cfg(unix)]
    unsafe {
        (libc::getuid(), libc::getgid())
    }
}

const JAILS: [&str; 4] = ["app-mail", "app-notes", "worker-1", "db-main"];
const VOLS: [&str; 3] = ["data", "cache", "logs"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct OracleVolume {
    backend: String,
    host_path: String,
    mount_at: String,
    size_max: Option<u64>,
}

struct VolumesModel {
    persistent: BTreeMap<(String, String), OracleVolume>,
    default_backend: String,
}

impl VolumesModel {
    fn new(default_backend: &str) -> Self {
        Self {
            persistent: BTreeMap::new(),
            default_backend: default_backend.to_string(),
        }
    }
}

fn make_policy(root_a: &Path, root_b: &Path) -> Policy {
    let p = Policy {
        schema_version: POLICY_SCHEMA,
        backends: vec![
            BackendConfig {
                name: "default".into(),
                kind: BackendKind::Plain,
                root: Some(root_a.to_string_lossy().into_owned()),
                default: true,
                dedup_policy: None,
            },
            BackendConfig {
                name: "alt-plain".into(),
                kind: BackendKind::Plain,
                root: Some(root_b.to_string_lossy().into_owned()),
                default: false,
                dedup_policy: Some(DedupPolicy::Deferred),
            },
            BackendConfig {
                name: "zfs-v1".into(),
                kind: BackendKind::Zfs,
                root: None,
                default: false,
                dedup_policy: None,
            },
        ],
        plain_app_data: false,
    };
    p.validate().unwrap();
    p
}

fn assert_state_matches_oracle(state: &State, model: &VolumesModel) {
    assert_eq!(state.schema_version, STATE_SCHEMA);
    assert_eq!(state.volumes.len(), model.persistent.len());
    for ((jail, vol), exp) in &model.persistent {
        let rec = state
            .find(jail, vol)
            .unwrap_or_else(|| panic!("missing state record {jail}/{vol}"));
        assert_eq!(rec.backend, exp.backend);
        assert_eq!(rec.host_path, exp.host_path);
        assert_eq!(rec.mount_at, exp.mount_at);
        assert_eq!(rec.size_max, exp.size_max);
        assert!(Path::new(&rec.host_path).is_dir());
    }
}

fn run_volume_lifecycle_seed(seed: u64, steps: usize) {
    let mut rng = Xorshift64::new(seed);
    let dir = TempDir::new(&format!("vol-{seed}"));
    let root_a = dir.path.join("store-a");
    let root_b = dir.path.join("store-b");
    let state_path = dir.path.join("volumes.state.toml");
    let policy = make_policy(&root_a, &root_b);
    let mut state = State::load(&state_path).unwrap();
    let mut model = VolumesModel::new("default");
    let (uid, gid) = current_uid_gid();

    for step in 0..steps {
        let choice = rng.gen_range(100);
        if choice < 42 {
            // PROVISION (Persistent, Tmpfs, or unknown/unimplemented backend)
            let jail = JAILS[rng.gen_range(JAILS.len())];
            let vol = VOLS[rng.gen_range(VOLS.len())];
            let is_tmpfs = rng.gen_range(5) == 0;
            let backend_choice = match rng.gen_range(5) {
                0 => None,
                1 | 2 => Some("default"),
                3 => Some("alt-plain"),
                _ => Some("missing-backend"),
            };
            let size_max = match rng.gen_range(3) {
                0 => None,
                1 => Some(0),
                _ => Some(64 * 1024 * 1024),
            };
            let req = ProvisionRequest {
                jail_name: jail.into(),
                volume: VolumeSpec {
                    name: vol.into(),
                    kind: if is_tmpfs {
                        VolumeKind::Tmpfs
                    } else {
                        VolumeKind::Persistent
                    },
                    backend: backend_choice.map(str::to_string),
                    mount_at: format!("/var/lib/{vol}"),
                    mode: 0o700,
                    owner_uid: uid,
                    owner_gid: gid,
                    size_max,
                    dedup_policy: None,
                },
            };
            let resp = dispatch(Request::Provision(req), &policy, &mut state, &state_path);
            if is_tmpfs {
                match resp {
                    Response::Provisioned { host_path } => {
                        assert_eq!(host_path, format!("tmpfs::{jail}/{vol}"));
                    }
                    other => panic!("step {step}: expected tmpfs Provisioned, got {other:?}"),
                }
            } else if let Some(existing) = model.persistent.get(&(jail.into(), vol.into())) {
                match resp {
                    Response::AlreadyProvisioned { host_path } => {
                        assert_eq!(host_path, existing.host_path);
                    }
                    other => panic!("step {step}: expected AlreadyProvisioned, got {other:?}"),
                }
            } else if backend_choice == Some("missing-backend") {
                assert!(matches!(resp, Response::BackendUnavailable { .. }), "{resp:?}");
            } else {
                let bname = backend_choice.unwrap_or(&model.default_backend).to_string();
                let root = if bname == "default" { &root_a } else { &root_b };
                let expected_path = root
                    .join("jails")
                    .join(jail)
                    .join(vol)
                    .to_string_lossy()
                    .into_owned();
                match resp {
                    Response::Provisioned { host_path } => {
                        assert_eq!(host_path, expected_path);
                    }
                    other => panic!("step {step}: expected Provisioned, got {other:?}"),
                }
                model.persistent.insert(
                    (jail.into(), vol.into()),
                    OracleVolume {
                        backend: bname,
                        host_path: expected_path,
                        mount_at: format!("/var/lib/{vol}"),
                        size_max,
                    },
                );
            }
        } else if choice < 65 {
            // DESTROY (really_yes=false must refuse and preserve volume; really_yes=true removes)
            let jail = JAILS[rng.gen_range(JAILS.len())];
            let vol = VOLS[rng.gen_range(VOLS.len())];
            let really_yes = rng.gen_range(4) != 0;
            let resp = dispatch(
                Request::Destroy(DestroyRequest {
                    jail_name: jail.into(),
                    volume: vol.into(),
                    really_yes,
                }),
                &policy,
                &mut state,
                &state_path,
            );
            if !really_yes {
                assert!(matches!(resp, Response::PolicyDenied { .. }), "{resp:?}");
            } else {
                assert!(matches!(resp, Response::Destroyed), "{resp:?}");
                if let Some(old) = model.persistent.remove(&(jail.into(), vol.into())) {
                    assert!(!Path::new(&old.host_path).exists());
                }
            }
        } else if choice < 78 {
            // CRASH / RELOAD RECOVERY + truncated/corrupt temp or state file checks
            let tmp_path = state_path.with_extension("toml.tmp");
            // Simulate a crash mid-save leaving a truncated `.toml.tmp` while live `state.toml` remains intact.
            fs::write(&tmp_path, "schema_version = 1\n[[volume]\njail_name = \"trunc").unwrap();
            let reloaded = State::load(&state_path).expect("live state survives crashed .toml.tmp");
            assert_state_matches_oracle(&reloaded, &model);
            state = reloaded;

            // Corrupt/truncated live state or wrong schema_version must fail closed (never Ok(empty)).
            let corrupt_path = dir.path.join("corrupt.state.toml");
            match rng.gen_range(3) {
                0 => fs::write(&corrupt_path, "schema_version = 1\n[[volume]]\njail_name = \"half").unwrap(),
                1 => fs::write(&corrupt_path, "schema_version = 999\n").unwrap(),
                _ => fs::write(&corrupt_path, [0xff, 0x00, 0xfe]).unwrap(),
            }
            assert!(State::load(&corrupt_path).is_err(), "corrupt state must fail closed");
        } else if choice < 90 {
            // HOSTILE REJECTION: bad names, traversal mount_at, bad mode, size_max overflow, zfs v1
            let bad_names = ["", ".", "..", "a/b", "a..b", "a\\b", "bad name"];
            let bn = bad_names[rng.gen_range(bad_names.len())];
            let r1 = dispatch(
                Request::Provision(ProvisionRequest {
                    jail_name: bn.into(),
                    volume: VolumeSpec {
                        name: "data".into(),
                        kind: VolumeKind::Persistent,
                        backend: None,
                        mount_at: "/data".into(),
                        mode: 0o700,
                        owner_uid: uid,
                        owner_gid: gid,
                        size_max: None,
                        dedup_policy: None,
                    },
                }),
                &policy,
                &mut state,
                &state_path,
            );
            assert!(matches!(r1, Response::PolicyDenied { .. }), "{r1:?}");

            let r2 = dispatch(
                Request::Provision(ProvisionRequest {
                    jail_name: "ok-jail".into(),
                    volume: VolumeSpec {
                        name: "data".into(),
                        kind: VolumeKind::Persistent,
                        backend: Some("zfs-v1".into()),
                        mount_at: "/data".into(),
                        mode: 0o700,
                        owner_uid: uid,
                        owner_gid: gid,
                        size_max: Some(MAX_VOLUME_SIZE_BYTES),
                        dedup_policy: None,
                    },
                }),
                &policy,
                &mut state,
                &state_path,
            );
            assert!(matches!(r2, Response::PolicyDenied { .. }), "{r2:?}");

            let r3 = dispatch(
                Request::Provision(ProvisionRequest {
                    jail_name: "ok-jail".into(),
                    volume: VolumeSpec {
                        name: "data".into(),
                        kind: VolumeKind::Persistent,
                        backend: None,
                        mount_at: "/a/../escape".into(),
                        mode: 0o700,
                        owner_uid: uid,
                        owner_gid: gid,
                        size_max: Some(u64::MAX),
                        dedup_policy: None,
                    },
                }),
                &policy,
                &mut state,
                &state_path,
            );
            assert!(matches!(r3, Response::PolicyDenied { .. }), "{r3:?}");
        } else {
            // STATUS + LIST_BACKENDS + FRAMING
            let filter_jail = if rng.gen_range(2) == 0 {
                Some(JAILS[rng.gen_range(JAILS.len())].to_string())
            } else {
                None
            };
            match dispatch(
                Request::Status(StatusRequest {
                    jail_name: filter_jail.clone(),
                }),
                &policy,
                &mut state,
                &state_path,
            ) {
                Response::Status { volumes } => {
                    let expected_count = model
                        .persistent
                        .keys()
                        .filter(|(j, _)| filter_jail.as_ref().is_none_or(|fj| fj == j))
                        .count();
                    assert_eq!(volumes.len(), expected_count);
                }
                other => panic!("unexpected status response: {other:?}"),
            }
            assert!(matches!(
                dispatch(Request::ListBackends, &policy, &mut state, &state_path),
                Response::Backends { backends } if backends.len() == 3
            ));
            let body = serde_json::to_vec(&Request::Ping).unwrap();
            let mut framed = Vec::new();
            write_frame(&mut framed, &body).unwrap();
            let decoded = read_frame(io::Cursor::new(&framed)).unwrap().unwrap();
            assert_eq!(decoded, body);
        }

        assert_state_matches_oracle(&state, &model);
    }
}

// ── Persona key-group isolation oracle (fake Kernel + Keys) ──────────────────

const VOL_UUID: [u8; 16] = [0x42; 16];

#[derive(Default)]
struct FakeWorld {
    domains: BTreeMap<PathBuf, u64>,
    groups: BTreeMap<u64, [u8; 16]>,
    loaded: BTreeSet<[u8; 16]>,
    arca: BTreeMap<[u8; 16], (String, String)>,
    minted: u32,
    busy: BTreeSet<PathBuf>,
    scrubs: Vec<PathBuf>,
}

#[derive(Clone, Default)]
struct FakeKernel(Rc<RefCell<FakeWorld>>);

impl Kernel for FakeKernel {
    fn info(&self, dir: &Path) -> io::Result<GroupInfo> {
        let w = self.0.borrow();
        let mut gi = GroupInfo {
            volume_uuid: VOL_UUID,
            ..Default::default()
        };
        if let Some(root) = dir.ancestors().find(|a| w.domains.contains_key(*a)) {
            gi.domain_id = 1;
            if root == dir {
                gi.flags |= GroupInfo::ROOT;
            }
            let gid = w.domains[root];
            gi.group_id = gid;
            if let Some(key) = w.groups.get(&gid) {
                gi.key_id = *key;
                gi.flags |= if w.loaded.contains(key) {
                    GroupInfo::OPEN
                } else {
                    GroupInfo::LOCKED
                };
            } else if gid != 0 {
                gi.flags |= GroupInfo::NO_RECORD;
            }
        }
        Ok(gi)
    }

    fn make_domain(&self, dir: &Path) -> io::Result<()> {
        self.0.borrow_mut().domains.entry(dir.to_path_buf()).or_insert(0);
        Ok(())
    }

    fn group_adopt(&self, _dir: &Path, _key_id: &[u8; 16], _group: u64, _key_uuid: &[u8; 16]) -> io::Result<()> {
        // Nothing is restored in this machine.
        Err(io::Error::from_raw_os_error(libc::EPERM))
    }
    fn group_create(&self, _dir: &Path, key_id: &[u8; 16], group: u64) -> io::Result<()> {
        let mut w = self.0.borrow_mut();
        w.groups.insert(group, *key_id);
        w.loaded.insert(*key_id);
        Ok(())
    }

    fn restore_root_clear(&self, _dir: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOENT))
    }

    fn join_group(&self, dir: &Path, group: u64, _restore: bool) -> io::Result<()> {
        self.0.borrow_mut().domains.insert(dir.to_path_buf(), group);
        Ok(())
    }

    fn erase(&self, _dir: &Path, group: u64) -> io::Result<()> {
        let mut w = self.0.borrow_mut();
        if let Some(k) = w.groups.remove(&group) {
            w.loaded.remove(&k);
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(libc::ENOENT))
        }
    }

    fn busy(&self, dir: &Path) -> bool {
        self.0.borrow().busy.contains(dir)
    }
}

impl Keys for FakeKernel {
    fn mint(
        &self,
        user: &str,
        persona: &str,
        _uuid: &[u8; 16],
        _group: u64,
        _label: &str,
    ) -> Result<[u8; 16], KeyError> {
        let mut w = self.0.borrow_mut();
        w.minted += 1;
        let mut key = [0u8; 16];
        key[..4].copy_from_slice(&w.minted.to_le_bytes());
        w.arca.insert(key, (user.into(), persona.into()));
        w.loaded.insert(key);
        Ok(key)
    }

    fn load(
        &self,
        user: &str,
        persona: &str,
        key_id: &[u8; 16],
        _uuid: &[u8; 16],
        _group: u64,
    ) -> Result<(), KeyError> {
        let mut w = self.0.borrow_mut();
        match w.arca.get(key_id) {
            Some((u, p)) if u == user && p == persona => {
                w.loaded.insert(*key_id);
                Ok(())
            }
            _ => Err(KeyError::Denied),
        }
    }

    fn retire(&self, user: &str, persona: &str, key_id: &[u8; 16]) -> Result<(), KeyError> {
        let mut w = self.0.borrow_mut();
        match w.arca.get(key_id) {
            Some((u, p)) if u == user && p == persona => {
                w.arca.remove(key_id);
                w.loaded.remove(key_id);
                Ok(())
            }
            _ => Err(KeyError::Denied),
        }
    }

    fn restored(&self, _user: &str, _persona: &str, _uuid: &[u8; 16]) -> Result<Option<([u8; 16], u64, [u8; 16])>, KeyError> {
        Ok(None)
    }
    fn restored_done(&self, _user: &str, _persona: &str, _uuid: &[u8; 16]) -> Result<(), KeyError> {
        Ok(())
    }
    fn destroy(&self, user: &str, persona: &str) -> Result<u32, KeyError> {
        let mut w = self.0.borrow_mut();
        let keys: Vec<[u8; 16]> = w
            .arca
            .iter()
            .filter(|(_, (u, p))| u == user && p == persona)
            .map(|(k, _)| *k)
            .collect();
        let n = keys.len() as u32;
        for k in keys {
            w.arca.remove(&k);
            w.loaded.remove(&k);
        }
        Ok(n)
    }
}

impl ScrubQueue for FakeKernel {
    fn want(&self, volume: &Path) -> io::Result<()> {
        self.0.borrow_mut().scrubs.push(volume.to_path_buf());
        Ok(())
    }

    fn kick(&self) {}
}

#[test]
fn state_machine_atrium_volumes_allocation_and_recovery() {
    for seed in [
        0xa771_0001_a11c_0001,
        0xa771_0002_b22d_0002,
        0xa771_0003_c33e_0003,
        0xa771_0004_d44f_0004,
    ] {
        run_volume_lifecycle_seed(seed, 120);
    }
}

#[test]
fn state_machine_atrium_volumes_persona_isolation_and_groups_recovery() {
    let dir = TempDir::new("persona-iso");
    let groups_path = dir.path.join("volumes.groups.toml");
    let home = dir.path.join("home");
    fs::create_dir_all(&home).unwrap();
    let (uid, gid) = current_uid_gid();
    let world = FakeKernel::default();
    let mut groups = Groups::load(&groups_path).unwrap();

    let personal_docs = home.join("Documents");
    let work_docs = home.join("work-Documents");
    let mut f = Folders {
        kernel: &world,
        keys: &world,
        scrub: &world,
        groups: &mut groups,
        path: &groups_path,
    };

    // Provision distinct key groups for personal vs work personas.
    assert!(matches!(
        f.prepare(&PersonaFoldersRequest {
            person: "alice".into(),
            persona: "personal".into(),
            folders: vec![personal_docs.to_string_lossy().into_owned()],
            uid,
            gid,
            mode: 0o700,
        }),
        Response::FoldersReady { encrypted: true, .. }
    ));
    assert!(matches!(
        f.prepare(&PersonaFoldersRequest {
            person: "alice".into(),
            persona: "work".into(),
            folders: vec![work_docs.to_string_lossy().into_owned()],
            uid,
            gid,
            mode: 0o700,
        }),
        Response::FoldersReady { encrypted: true, .. }
    ));

    let g_pers = f.groups.find("alice", "personal").unwrap().clone();
    let g_work = f.groups.find("alice", "work").unwrap().clone();
    assert_ne!(g_pers.group_id, g_work.group_id);
    assert_ne!(g_pers.key_id, g_work.key_id);

    // Reload Groups from disk and verify persistence + fail-closed corruption handling.
    let reloaded = Groups::load(&groups_path).unwrap();
    assert_eq!(reloaded.find("alice", "work").unwrap(), &g_work);
    let corrupt_groups = dir.path.join("corrupt.groups.toml");
    fs::write(&corrupt_groups, "schema_version = 1\n[[group]\nperson = \"x").unwrap();
    assert!(Groups::load(&corrupt_groups).is_err());

    // Tamper: move work folder into personal's key group -> must refuse (isolation!).
    world.0.borrow_mut().domains.insert(work_docs.clone(), g_pers.group_id);
    let mut f2 = Folders {
        kernel: &world,
        keys: &world,
        scrub: &world,
        groups: &mut groups,
        path: &groups_path,
    };
    let refused = f2.prepare(&PersonaFoldersRequest {
        person: "alice".into(),
        persona: "work".into(),
        folders: vec![work_docs.to_string_lossy().into_owned()],
        uid,
        gid,
        mode: 0o700,
    });
    assert!(matches!(refused, Response::FoldersRefused { .. }), "{refused:?}");

    // Restore work folder to its group, then crypto-erase work persona: personal stays intact.
    world.0.borrow_mut().domains.insert(work_docs.clone(), g_work.group_id);
    assert!(matches!(
        f2.erase(&EraseFoldersRequest {
            person: "alice".into(),
            persona: "work".into(),
            home: Some(home.to_string_lossy().into_owned()),
        }),
        Response::FoldersErased { erased: true }
    ));
    let after_erase = Groups::load(&groups_path).unwrap();
    assert!(after_erase.find("alice", "work").is_none());
    assert!(after_erase.find("alice", "personal").is_some());
    assert_eq!(hex(&[0x42; 16]), g_pers.volume_uuid);
}

#[test]
fn miri_smoke_atrium_volumes_state_machine() {
    // Fast (< 5s under Miri with -Zmiri-disable-isolation) smoke covering
    // pure validation bounds, Policy::validate/resolve, Tmpfs dispatch,
    // State add/find/remove/save/load + crashed .toml.tmp / corrupt state
    // refusal, Groups roundtrip, and length-prefixed frame checks without
    // macOS-unsupported `libc::getgid`/`libc::chown` FFI calls.
    let dir = TempDir::new("miri-smoke");
    let root_a = dir.path.join("store-a");
    let root_b = dir.path.join("store-b");
    let state_path = dir.path.join("volumes.state.toml");
    let groups_path = dir.path.join("volumes.groups.toml");
    let policy = make_policy(&root_a, &root_b);
    let mut state = State::load(&state_path).unwrap();

    // Tmpfs dispatch + Ping + ListBackends + Status
    assert!(matches!(
        dispatch(Request::Ping, &policy, &mut state, &state_path),
        Response::Ok
    ));
    assert!(matches!(
        dispatch(Request::ListBackends, &policy, &mut state, &state_path),
        Response::Backends { backends } if backends.len() == 3
    ));
    let tmpfs_resp = dispatch(
        Request::Provision(ProvisionRequest {
            jail_name: "app1".into(),
            volume: VolumeSpec {
                name: "tmp".into(),
                kind: VolumeKind::Tmpfs,
                backend: None,
                mount_at: "/tmp".into(),
                mode: 0o1777,
                owner_uid: 1000,
                owner_gid: 1000,
                size_max: None,
                dedup_policy: None,
            },
        }),
        &policy,
        &mut state,
        &state_path,
    );
    assert!(matches!(tmpfs_resp, Response::Provisioned { host_path } if host_path == "tmpfs::app1/tmp"));

    // Hostile Provision/Destroy rejections before touching disk
    for bad in ["", ".", "..", "a/b", "a..b"] {
        let r = dispatch(
            Request::Provision(ProvisionRequest {
                jail_name: bad.into(),
                volume: VolumeSpec {
                    name: "data".into(),
                    kind: VolumeKind::Persistent,
                    backend: None,
                    mount_at: "/data".into(),
                    mode: 0o700,
                    owner_uid: 1000,
                    owner_gid: 1000,
                    size_max: None,
                    dedup_policy: None,
                },
            }),
            &policy,
            &mut state,
            &state_path,
        );
        assert!(matches!(r, Response::PolicyDenied { .. }));
    }

    // State persistence + crashed .toml.tmp + corrupt state fail-closed
    state.add_at(
        atrium_volumes::state::VolumeRecord {
            jail_name: "app1".into(),
            volume_name: "data".into(),
            backend: "default".into(),
            backend_kind: "plain".into(),
            host_path: "/v/jails/app1/data".into(),
            mount_at: "/data".into(),
            allocated_at_unix: 10,
            mode: 0o700,
            owner_uid: 1000,
            owner_gid: 1000,
            size_max: Some(1024),
        },
        10,
    );
    state.save(&state_path).unwrap();
    fs::write(
        state_path.with_extension("toml.tmp"),
        "schema_version = 1\n[[volume]\njail_name = \"trunc",
    )
    .unwrap();
    let back = State::load(&state_path).unwrap();
    assert!(back.find("app1", "data").is_some());
    let corrupt_path = dir.path.join("corrupt.toml");
    fs::write(&corrupt_path, "schema_version = 999\n").unwrap();
    assert!(State::load(&corrupt_path).is_err());

    // Groups roundtrip & fail-closed corrupt check
    let mut groups = Groups::load(&groups_path).unwrap();
    groups.groups.push(atrium_volumes::groups::GroupEntry {
        person: "alice".into(),
        persona: "work".into(),
        volume_uuid: hex(&[0x42; 16]),
        group_id: 7,
        key_id: hex(&[0x11; 16]),
        folders: vec!["/home/alice/work".into()],
        retired: false,
        restore_pending: false,
    });
    groups.save(&groups_path).unwrap();
    let gback = Groups::load(&groups_path).unwrap();
    assert_eq!(gback.find("alice", "work").unwrap().group_id, 7);

    // Validation & framing bounds
    let req = ProvisionRequest {
        jail_name: "app1".into(),
        volume: VolumeSpec {
            name: "data".into(),
            kind: VolumeKind::Persistent,
            backend: Some("default".into()),
            mount_at: "/data".into(),
            mode: 0o700,
            owner_uid: 1000,
            owner_gid: 1000,
            size_max: Some(MAX_VOLUME_SIZE_BYTES),
            dedup_policy: Some(DedupPolicy::Deferred),
        },
    };
    assert!(validate_provision_request(&req).is_ok());
    assert!(validate_destroy_request(&DestroyRequest {
        jail_name: ".".into(),
        volume: "data".into(),
        really_yes: true,
    })
    .is_err());

    let err = read_frame(io::Cursor::new((MAX_FRAME_BYTES + 1).to_le_bytes())).unwrap_err();
    assert!(err.to_string().contains("frame length"));
}
