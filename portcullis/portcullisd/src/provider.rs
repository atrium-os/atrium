//! The caller of a named system-worker rule is a kernel peer. A registered
//! application's inherited owner is used for person policy, not delegation.
use portcullis_policy::{Policy, WorkerRule};
use std::io;

pub const LIMEN: &str = "_limen";
pub const PER_APP: usize = 32;

pub fn is_limen_peer(peer: &str, caller_app: Option<&str>) -> bool {
    peer == LIMEN && caller_app.is_none()
}

/// Whether the peer may have `service`'s doors (`portcullis-doors`): the
/// service's own account, in the jail jaild made for the service. `peer_jail`
/// is the peer's jail as read on the host; `service_jail` asks jaild for the
/// id of a jail of that name that jaild itself made. The host is never the
/// service, and an id that cannot be read is no id.
pub fn doors_subscriber(
    service: &str,
    peer: &str,
    caller_app: Option<&str>,
    peer_jail: Option<i32>,
    service_jail: impl FnOnce(&str) -> Option<i32>,
) -> Result<(), String> {
    let svc = portcullis_doors::service(service).ok_or_else(|| format!("no service {service:?} has doors"))?;
    if peer != svc.server_user || caller_app.is_some() {
        return Err(format!("{service}'s doors are {}'s alone", svc.server_user));
    }
    let peer_jail = peer_jail.ok_or("the peer's jail could not be read")?;
    if peer_jail <= 0 {
        return Err(format!("{service}'s doors are given only in the jail {}", svc.server_jail));
    }
    match service_jail(svc.server_jail) {
        Some(jid) if jid == peer_jail => Ok(()),
        Some(jid) => Err(format!("the peer is in jail {peer_jail}; {} is jail {jid}", svc.server_jail)),
        None => Err(format!("jaild has no running jail {}", svc.server_jail)),
    }
}

pub fn worker_rule(
    policy: io::Result<Policy>,
    app: &str,
    peer: &str,
    caller_app: Option<&str>,
    serves: Option<u32>,
    declares_role: impl FnOnce() -> bool,
) -> Result<Option<WorkerRule>, String> {
    let policy = policy.map_err(|e| format!("cannot authorize {app} from system policy: {e}"))?;
    if peer == LIMEN && caller_app.is_some() {
        return Err("Limen's UID is registered as an app".into());
    }
    let rule = policy.worker_rule_for(app, peer, caller_app);
    if rule.is_some() || !is_limen_peer(peer, caller_app) {
        return Ok(rule.cloned());
    }
    // An explicit rule takes precedence even when it omitted this caller.
    // A manifest-discovered role always serves a registered parent.
    if !policy.workers.contains_key(app) && serves.is_some() && declares_role() {
        return Ok(Some(WorkerRule {
            callers: vec![LIMEN.into()],
            caller_apps: vec![],
            run_as: String::new(),
            per_instance: true,
            concurrent: Some(PER_APP), descriptors: 0,
        }));
    }
    Err(format!("no authorized Limen provider rule for {app}"))
}

/// How many descriptors a one-shot launch takes: its stdio, and past it
/// what an app hands its own worker (`own_worker`, a WorkerCall) or what
/// the system worker rule allows its named callers. One more than this
/// fails the launch at the handoff; none is dropped.
///
/// portcullisd does not look at what an extra descriptor is. A rule that
/// says `descriptors` is trusting its callers with that, so its callers
/// must be system services, never an app.
pub fn most_descriptors(own_worker: bool, rule: Option<&WorkerRule>) -> usize {
    let extra = if own_worker {
        jaild::protocol::MAX_EXTRA_FDS
    } else {
        // The policy loader refuses descriptors on a rule with app
        // callers; a rule built any other way gets none either.
        rule.filter(|r| r.caller_apps.is_empty())
            .map_or(0, |r| r.descriptors.min(jaild::protocol::MAX_EXTRA_FDS))
    };
    3 + extra
}

/// The execution credential comes from a delegation or from the actual
/// peer. A person's policy can authorize their app without running as them.
pub fn execution_account<'a>(rule: Option<&'a WorkerRule>, peer: &'a str) -> &'a str {
    rule.map_or(peer, |r| r.run_as.as_str())
}

pub fn instance_receipt(
    account: &str,
    expected: Option<u32>,
    broker_uid: Option<u32>,
    serves: Option<u32>,
) -> Result<Option<u32>, String> {
    if broker_uid.is_none() && serves.is_none() {
        return Ok(None);
    }
    receipt_uid(account, expected, broker_uid).map(Some)
}

/// The account is the one handed to the executor. A per-instance allocation
/// or settings pane has an independently authorized expected numeric UID.
pub fn receipt_uid(
    account: &str,
    expected: Option<u32>,
    broker_uid: Option<u32>,
) -> Result<u32, String> {
    let uid = portcullis_peer::account_uid(account)
        .map_err(|e| format!("resolving worker account {account}: {e}"))?
        .ok_or_else(|| format!("worker account {account} not found"))?;
    portcullis_oneshot::check_run_uid(account, uid, expected)?;
    if Some(uid) == broker_uid {
        return Err(format!(
            "provider account {account} resolves to the broker UID {uid}"
        ));
    }
    Ok(uid)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_services_doors_go_only_to_its_account_in_its_own_jail() {
        let gpu = "aqueduct-gpu";
        let is_12 = |name: &str| (name == "atrium-aqueduct-gpu").then_some(12);
        assert_eq!(doors_subscriber(gpu, "_aqueduct-gpu", None, Some(12), is_12), Ok(()));
        // The account outside the service's jail: on the host, or elsewhere.
        assert!(doors_subscriber(gpu, "_aqueduct-gpu", None, Some(0), is_12).is_err(), "the host was served");
        assert!(doors_subscriber(gpu, "_aqueduct-gpu", None, Some(13), is_12).is_err(), "another jail was served");
        assert!(doors_subscriber(gpu, "_aqueduct-gpu", None, None, is_12).is_err(), "an unread jail was served");
        // Root, in the jail or out of it, and an app.
        assert!(doors_subscriber(gpu, "root", None, Some(12), is_12).is_err());
        assert!(doors_subscriber(gpu, "_aqueduct-gpu-app", None, Some(12), is_12).is_err());
        assert!(doors_subscriber(gpu, "_aqueduct-gpu", Some("org.example.app"), Some(12), is_12).is_err());
        // No such jail of jaild's, and a service without doors.
        assert!(doors_subscriber(gpu, "_aqueduct-gpu", None, Some(12), |_| None).is_err());
        assert!(doors_subscriber("fresco", "_frescod", None, Some(12), is_12).is_err());
    }

    use super::*;

    const APP: &str = "org.atrium.provider";

    #[test]
    fn fixed_and_manifest_providers_require_the_actual_caller_and_system_policy() {
        let policy = || {
            toml::from_str(
                "[workers.'org.atrium.provider']\ncallers=['_limen']\nrun_as='_provider'",
            )
            .unwrap()
        };
        let fixed = worker_rule(Ok(policy()), APP, LIMEN, None, None, || false)
            .unwrap()
            .unwrap();
        assert_eq!(fixed.run_as, "_provider");
        assert!(!fixed.per_instance);
        assert!(worker_rule(
            Ok(policy()),
            APP,
            "atr50000",
            Some("org.atrium.unrelated"),
            None,
            || true
        )
        .unwrap()
        .is_none());
        assert!(worker_rule(
            Ok(policy()),
            APP,
            LIMEN,
            Some("org.atrium.unrelated"),
            None,
            || true
        )
        .is_err());
        let declared = || Ok(Policy::default());
        assert!(
            worker_rule(declared(), APP, LIMEN, None, Some(50000), || true)
                .unwrap()
                .unwrap()
                .per_instance
        );
        assert!(worker_rule(declared(), APP, LIMEN, None, None, || true).is_err());
        assert!(worker_rule(declared(), APP, LIMEN, None, Some(50000), || false).is_err());
        let denied = toml::from_str(
            "[workers.'org.atrium.provider']\ncallers=['_other']\nrun_as='_provider'",
        )
        .unwrap();
        assert!(worker_rule(Ok(denied), APP, LIMEN, None, Some(50000), || true).is_err());
        assert!(worker_rule(
            Err(io::Error::other("unreadable")),
            APP,
            LIMEN,
            None,
            Some(50000),
            || true
        )
        .is_err());
    }

    #[test]
    fn ordinary_registered_app_keeps_its_peer_identity_and_bare_handshake() {
        let peer = "atr50000";
        let caller_app = Some("org.atrium.example");
        let rule = worker_rule(
            Ok(Policy::default()),
            "org.atrium.example.converter",
            peer,
            caller_app,
            None,
            || false,
        )
        .unwrap();
        let account = execution_account(rule.as_ref(), peer);
        assert_eq!(account, peer);
        assert_eq!(instance_receipt(account, None, None, None).unwrap(), None);
        assert!(!is_limen_peer(peer, caller_app));
    }

    #[test]
    fn ready_uid_matches_the_execution_account_and_allocation() {
        let uid = portcullis_peer::account_uid("nobody").unwrap().unwrap();
        assert_eq!(receipt_uid("nobody", None, None).unwrap(), uid);
        assert_eq!(receipt_uid("nobody", Some(uid), None).unwrap(), uid);
        assert!(receipt_uid("nobody", Some(uid - 1), None).is_err());
        assert!(receipt_uid("nobody", None, Some(uid)).is_err());
        assert!(receipt_uid("root", None, None).is_err());
        assert!(receipt_uid("_atrium_fixture_unknown", None, None).is_err());
    }

    #[test]
    fn a_rule_without_descriptors_takes_stdio_alone() {
        let mut rule = WorkerRule {
            callers: vec!["_aqueduct-gpu".into()], caller_apps: vec![], run_as: "_aqueduct-gpu-app".into(),
            per_instance: false, concurrent: None, descriptors: 0,
        };
        assert_eq!(most_descriptors(false, None), 3);
        assert_eq!(most_descriptors(false, Some(&rule)), 3);
        rule.descriptors = 1;
        assert_eq!(most_descriptors(false, Some(&rule)), 4);
        assert_eq!(most_descriptors(false, Some(&rule.clone().without_descriptors())), 3);
        rule.descriptors = 1000;
        assert_eq!(most_descriptors(false, Some(&rule)), 3 + jaild::protocol::MAX_EXTRA_FDS);
        assert_eq!(most_descriptors(true, None), 3 + jaild::protocol::MAX_EXTRA_FDS);
        rule.caller_apps = vec!["org.example.app".into()];
        assert_eq!(most_descriptors(false, Some(&rule)), 3, "never for a rule an app may call");
    }
}
