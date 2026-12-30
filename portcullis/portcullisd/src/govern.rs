//! Pure assembly & translation helpers for governor `InstanceSnapshot` and
//! transient Game Mode lease forwarding (`portcullisd` contains zero
//! game-specific policy).

use std::collections::HashMap;

use portcullis_ipc::{
    InstanceSnapshotEntry, NetQosTier, Request, Response, ServiceSnapshotEntry, WorkerJailRef,
};
use portcullis_peer::AppRegistry;

/// Assemble the read-only `InstanceSnapshot` response from `jaild` instance
/// records, the Portcullis launch registry, and live worker mappings.
pub fn build_instance_snapshot(
    jaild_jails: Vec<jaild::protocol::JailSnapshotEntry>,
    registry: &AppRegistry,
    workers: &HashMap<String, u32>,
    is_interactive_realtime: impl Fn(&str) -> bool,
) -> Response {
    let mut instances: Vec<InstanceSnapshotEntry> = Vec::new();
    let mut build_jails: Vec<WorkerJailRef> = Vec::new();
    let mut services: Vec<ServiceSnapshotEntry> = Vec::new();
    let mut pending_workers: Vec<(u32, WorkerJailRef)> = Vec::new();

    for j in jaild_jails {
        if j.is_build {
            build_jails.push(WorkerJailRef {
                jail_name: j.jail_name,
                jail_gen: j.jail_gen,
            });
            continue;
        }
        if let Some(&parent_uid) = workers.get(&j.jail_name) {
            pending_workers.push((
                parent_uid,
                WorkerJailRef {
                    jail_name: j.jail_name,
                    jail_gen: j.jail_gen,
                },
            ));
            continue;
        }
        let is_unclassified = j.class.is_none();
        let identity = match j.class {
            Some(jaild::protocol::JailClass::App { owner, app_id, .. }) => Some((owner, app_id)),
            None if j.uid != 0 => registry
                .resolve(j.uid)
                .map(|(owner, app_id)| (owner.to_string(), app_id.to_string())),
            _ => None,
        };
        if let Some((owner, app_id)) = identity {
            let persona = registry.persona(j.uid).flatten().map(String::from);
            let interactive_realtime = is_interactive_realtime(&app_id);
            instances.push(InstanceSnapshotEntry {
                uid: j.uid,
                owner,
                app_id,
                persona,
                jail_name: j.jail_name,
                jid: j.jid,
                jail_gen: j.jail_gen,
                worker_jails: Vec::new(),
                interactive_realtime,
            });
        } else if is_unclassified && j.uid != 0 {
            services.push(ServiceSnapshotEntry {
                jail_name: j.jail_name,
                jid: j.jid,
                jail_gen: j.jail_gen,
                uid: j.uid,
            });
        }
    }

    for (parent_uid, wref) in pending_workers {
        if let Some(parent) = instances
            .iter_mut()
            .find(|e| e.uid == parent_uid && e.jail_name != wref.jail_name)
        {
            parent.worker_jails.push(wref);
        }
    }

    Response::InstanceSnapshot {
        instances,
        build_jails,
        services,
    }
}

/// Translate `portcullis-ipc` transient lease verbs into `jaild::protocol::Request`.
pub fn translate_lease_request(req: Request) -> Result<jaild::protocol::Request, Response> {
    match req {
        Request::GovernGameModeRctl {
            jail_name,
            jail_gen,
            ttl_ms,
            memoryuse_mb,
            pcpu,
            readbps,
            writebps,
            readiops,
            writeiops,
        } => Ok(jaild::protocol::Request::SetGameModeRctl(
            jaild::protocol::GameModeRctlRequest {
                jail_name,
                jail_gen,
                ttl_ms,
                memoryuse_mb,
                pcpu,
                readbps,
                writebps,
                readiops,
                writeiops,
            },
        )),
        Request::GovernClearGameModeRctl { jail_name, jail_gen } => {
            Ok(jaild::protocol::Request::ClearGameModeRctl {
                jail_name,
                jail_gen,
            })
        }
        Request::GovernGameModeNetQos {
            jail_name,
            jail_gen,
            tier,
            bw_kbps,
            ttl_ms,
        } => Ok(jaild::protocol::Request::SetGameModeNetQos(
            jaild::protocol::GameModeNetQosRequest {
                jail_name,
                jail_gen,
                tier: match tier {
                    NetQosTier::Priority => jaild::protocol::NetQosTier::Priority,
                    NetQosTier::BulkCap => jaild::protocol::NetQosTier::BulkCap,
                },
                bw_kbps,
                ttl_ms,
            },
        )),
        Request::GovernClearGameModeNetQos { jail_name, jail_gen } => {
            Ok(jaild::protocol::Request::ClearGameModeNetQos {
                jail_name,
                jail_gen,
            })
        }
        _ => Err(Response::Error {
            message: "not a lease request".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_services::load_dir;
    use jaild::protocol::{JailClass, JailSnapshotEntry};
    use jaild::validator::validate_create;
    use jaild_policy::Policy;
    use std::path::Path;

    #[test]
    fn instance_snapshot_maps_owners_personas_workers_and_build_jails() {
        let reg = AppRegistry::parse(
            "50010 ada org.example.game\n\
             50011 ada org.atrium.mail persona=work\n",
        );
        let mut workers = HashMap::new();
        workers.insert("w-dec-50010-1".to_string(), 50010u32);

        let jails = vec![
            JailSnapshotEntry {
                jail_name: "app-org-example-game--0".into(),
                jid: 41,
                jail_gen: 11,
                uid: 50010,
                class: Some(JailClass::App {
                    owner: "ada".into(),
                    app_id: "org.example.game".into(),
                    debug: false,
                }),
                is_build: false,
            },
            JailSnapshotEntry {
                jail_name: "w-dec-50010-1".into(),
                jid: 42,
                jail_gen: 12,
                uid: 65056,
                class: None,
                is_build: false,
            },
            JailSnapshotEntry {
                jail_name: "app-org-atrium-mail--1".into(),
                jid: 43,
                jail_gen: 13,
                uid: 50011,
                class: Some(JailClass::App {
                    owner: "ada".into(),
                    app_id: "org.atrium.mail".into(),
                    debug: false,
                }),
                is_build: false,
            },
            JailSnapshotEntry {
                jail_name: "build-fabrica-0".into(),
                jid: 44,
                jail_gen: 14,
                uid: 65058,
                class: None,
                is_build: true,
            },
            JailSnapshotEntry {
                jail_name: "atrium-frescod".into(),
                jid: 5,
                jail_gen: 2,
                uid: 65010,
                class: None,
                is_build: false,
            },
        ];

        let Response::InstanceSnapshot {
            instances,
            build_jails,
            services,
        } = build_instance_snapshot(jails, &reg, &workers, |app_id| app_id == "org.example.game")
        else {
            panic!("expected InstanceSnapshot");
        };
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0].jail_name, "app-org-example-game--0");
        assert_eq!(instances[0].jid, 41);
        assert_eq!(instances[0].jail_gen, 11);
        assert_eq!(instances[0].persona, None);
        assert!(instances[0].interactive_realtime);
        assert_eq!(instances[0].worker_jails.len(), 1);
        assert_eq!(instances[0].worker_jails[0].jail_name, "w-dec-50010-1");
        assert_eq!(instances[0].worker_jails[0].jail_gen, 12);
        assert_eq!(instances[1].jid, 43);
        assert_eq!(instances[1].persona.as_deref(), Some("work"));
        assert!(!instances[1].interactive_realtime);
        assert!(instances[1].worker_jails.is_empty());
        assert_eq!(build_jails.len(), 1);
        assert_eq!(build_jails[0].jail_name, "build-fabrica-0");
        assert_eq!(build_jails[0].jail_gen, 14);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].jail_name, "atrium-frescod");
        assert_eq!(services[0].jid, 5);
        assert_eq!(services[0].jail_gen, 2);
        assert_eq!(services[0].uid, 65010);
    }

    #[test]
    fn govern_lease_translation_preserves_fields() {
        let jreq = translate_lease_request(Request::GovernGameModeNetQos {
            jail_name: "app-game--0".into(),
            jail_gen: 4,
            tier: NetQosTier::BulkCap,
            bw_kbps: Some(5_000),
            ttl_ms: 5_000,
        })
        .unwrap();
        assert!(matches!(
            jreq,
            jaild::protocol::Request::SetGameModeNetQos(ref r)
                if r.jail_name == "app-game--0" && r.jail_gen == 4 && r.bw_kbps == Some(5_000)
        ));
    }

    #[test]
    fn moderamend_forum_wm_memoryd_and_memfed_manifests_pass_shipped_policy() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let policy =
            Policy::load(repo.join("etc/jaild.policy.toml")).expect("load etc/jaild.policy.toml");

        let mod_out = load_dir(&repo.join("moderamen/etc/services.d")).unwrap();
        assert!(mod_out.errors.is_empty(), "{:?}", mod_out.errors);
        let mod_m = mod_out
            .manifests
            .iter()
            .find(|m| m.name == "atrium-moderamend")
            .unwrap();
        let mod_req = mod_m.to_create_request().unwrap();
        validate_create(&mod_req, &policy).expect("moderamend passes shipped jaild.policy.toml");
        assert_eq!(mod_m.exec.as_ref().map(|e| e.uid), Some(65059));
        assert!(mod_m.capabilities.instance_snapshot);
        assert!(mod_m.capabilities.lease_control);
        assert!(policy.devfs_rulesets.pin(34).is_some_and(|p| p.uid == 65059));

        let sess = load_dir(&repo.join("portcullis/ostiarius/etc/session.d")).unwrap();
        let wm = sess
            .manifests
            .iter()
            .find(|s| s.app_id.as_deref() == Some("org.atrium.forum-wm"))
            .unwrap();
        let wm_req = wm.to_create_request().unwrap();
        validate_create(&wm_req, &policy).expect("forum-wm passes policy");
        assert!(wm_req
            .mounts
            .iter()
            .any(|m| m.source == "/var/run/atrium/moderamen-wm"
                && matches!(m.kind, jaild::protocol::MountKind::RoNullfs)));
        for other in sess
            .manifests
            .iter()
            .filter(|s| s.app_id.as_deref() != Some("org.atrium.forum-wm"))
        {
            assert!(!other
                .mounts
                .iter()
                .any(|m| m.source.contains("moderamen-wm")));
        }

        let memd = load_dir(&repo.join("memoryd/etc/services.d"))
            .unwrap()
            .manifests
            .into_iter()
            .find(|m| m.name == "atrium-memoryd")
            .unwrap();
        let memd_req = memd.to_create_request().unwrap();
        validate_create(&memd_req, &policy).expect("memoryd passes policy");
        assert!(memd_req
            .mounts
            .iter()
            .any(|m| m.source == "/var/run/atrium/moderamen-status"
                && matches!(m.kind, jaild::protocol::MountKind::RoNullfs)));

        let memf = load_dir(&repo.join("memfed/etc/services.d"))
            .unwrap()
            .manifests
            .into_iter()
            .find(|m| m.name == "atrium-memfed")
            .unwrap();
        let memf_req = memf.to_create_request().unwrap();
        validate_create(&memf_req, &policy).expect("memfed passes policy");
        assert!(memf_req
            .mounts
            .iter()
            .any(|m| m.source == "/var/run/atrium/memfed"
                && matches!(m.kind, jaild::protocol::MountKind::RwNullfs)));
    }
}
