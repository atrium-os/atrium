//! Account numbers that the service launcher resolved outside the jail.
// Only these principals can acquire a role from a launcher-supplied uid.
// The service account names and DEFAULT_CONSUMERS still define the purposes.
pub(crate) const PEER_ACCOUNTS: &[(&str, &str)] = &[
    ("root", "FRESCOD_PEER_PORTCULLIS_UID"),
    ("_tabula", "FRESCOD_PEER_TABULA_UID"),
    ("_share", "FRESCOD_PEER_SHARE_UID"),
    ("_praeco", "FRESCOD_PEER_PRAECO_UID"),
    ("_arca-ui", "FRESCOD_PEER_ARCA_UI_UID"),
    ("_sigillum-ui", "FRESCOD_PEER_SIGILLUM_UI_UID"),
    ("_limen", "FRESCOD_PEER_LIMEN_UID"),
    ("_forum", "FRESCOD_PEER_FORUM_UID"),
    ("_fenestra", "FRESCOD_PEER_FENESTRA_UID"),
];
type PeerIds = std::collections::BTreeMap<&'static str, u32>;

pub(crate) fn read_peer_ids(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Option<PeerIds>, &'static str> {
    let Some(source) = get("FRESCOD_PEER_SOURCE") else {
        if PEER_ACCOUNTS.iter().any(|(_, key)| get(key).is_some()) {
            return Err("peer uids without launcher source");
        }
        return Ok(None);
    };
    if source != "launcher" {
        return Err("unknown peer uid source");
    }
    let mut ids = PeerIds::new();
    for &(name, key) in PEER_ACCOUNTS {
        let Some(value) = get(key) else { continue };
        let uid = value
            .to_str()
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or(key)?;
        if (uid == 0) != (name == "root")
            || uid == u32::MAX
            || ids.values().any(|other| *other == uid)
        {
            return Err(key);
        }
        ids.insert(name, uid);
    }
    Ok(Some(ids))
}

/// An unconfigured standalone daemon retains its existing lookup policy.
/// In launcher mode malformed or missing identities cannot enable that path.
pub(crate) fn launcher_peers() -> Option<&'static PeerIds> {
    static IDS: std::sync::OnceLock<Option<PeerIds>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        read_peer_ids(|key| std::env::var_os(key)).unwrap_or_else(|key| {
            eprintln!(
                "frescod: invalid launcher peer configuration ({key}); denying service roles"
            );
            Some(PeerIds::new())
        })
    })
    .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_service_absence_grants_no_identity() {
        let get = |key: &str| match key {
            "FRESCOD_PEER_SOURCE" => Some("launcher".into()),
            "FRESCOD_PEER_LIMEN_UID" => Some("65022".into()),
            "FRESCOD_SLOT_UIDS" | "FRESCOD_FENESTRA_UIDS" => Some("0".into()),
            _ => None,
        };
        let ids = read_peer_ids(get).unwrap().unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids.get("_limen"), Some(&65022));
        assert_eq!(ids.get("_fenestra"), None);
        assert!(
            read_peer_ids(|key| (key == "FRESCOD_PEER_LIMEN_UID").then(|| "65022".into())).is_err()
        );
    }

    #[test]
    fn invalid_or_aliased_launcher_identities_are_refused() {
        let parse = |source: &str, limen: &str, forum: &str| {
            read_peer_ids(|key| {
                Some(
                    match key {
                        "FRESCOD_PEER_SOURCE" => source,
                        "FRESCOD_PEER_LIMEN_UID" => limen,
                        "FRESCOD_PEER_FORUM_UID" => forum,
                        _ => return None,
                    }
                    .into(),
                )
            })
        };
        assert!(
            read_peer_ids(|_| None).unwrap().is_none(),
            "standalone lookup"
        );
        assert!(parse("typo", "90", "91").is_err());
        assert!(parse("launcher", "90", "90").is_err());
        for bad in [
            "0",
            "",
            "90,91",
            "90=show",
            "-1",
            "+91",
            "4294967295",
            "4294967296",
        ] {
            assert!(parse("launcher", bad, "92").is_err(), "{bad}");
        }
    }
}
