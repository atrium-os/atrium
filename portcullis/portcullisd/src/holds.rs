//! Whether an app instance holds a person-granted capability now
//! (`Request::AppHolds`, photos.md §13): asked by the file manager before
//! it offers to change a file for an app, e.g. delete a picture.
//!
//! The answer is the person's live grant, never the manifest alone: a
//! manifest says what an app asks for, and the person may have said no or
//! taken it back since. It is about one instance, of the caller's person
//! and of the persona whose folder the file manager resolved.

use portcullis_peer::AppRegistry;
use portcullis_policy::{decide, Policy, PERSONAL};
use portcullis_toml::Capabilities;

/// The only app that may ask.
pub const FILE_MANAGER: &str = "org.atrium.scrinium";

/// The capabilities `app` may use now: `requested` (its installed
/// manifest's) when the person's grant, or a system grant for exactly this
/// manifest, covers all of it; else none. The same rule as the Launch gate.
pub fn live_grant<'a>(app: &str, requested: &'a Capabilities, hash: &str, user: &Policy,
                      system: Result<&Policy, &std::io::Error>) -> Option<&'a Capabilities> {
    decide(app, requested, hash, user, system).by.map(|_| requested)
}

/// Whether instance `asked` holds `capability`, for `caller` (which must be
/// the file manager of `owner`), in `persona`. `granted(app)` gives the
/// app's live grant (see [`live_grant`]). Anything unknown is no.
pub fn app_holds(
    registry: &AppRegistry,
    caller:   u32,
    owner:    &str,
    asked:    u32,
    persona:  &str,
    capability: &str,
    granted:  &dyn Fn(&str) -> Option<Capabilities>,
) -> bool {
    if registry.resolve(caller) != Some((owner, FILE_MANAGER)) || registry.is_session(asked) {
        return false;
    }
    let Some((person, app)) = registry.resolve(asked) else { return false };
    if person != owner || registry.persona(asked).flatten().unwrap_or(PERSONAL) != persona {
        return false;
    }
    granted(app)
        .and_then(|c| toml::Value::try_from(&c).ok())
        .is_some_and(|t| t.get(capability) == Some(&toml::Value::Boolean(true)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use portcullis_policy::Grant;

    const REG: &str = "50001 ada org.atrium.scrinium\n\
                       50002 ada org.atrium.photos\n\
                       50003 ada org.atrium.photos persona=work\n\
                       50004 ada org.example.other\n\
                       50005 bob org.atrium.photos\n";

    fn asks_pictures() -> Capabilities {
        Capabilities { pictures: Some(true), ..Default::default() }
    }

    fn policy(caps: Option<Capabilities>) -> Policy {
        policy_for("sha256:h", caps)
    }

    fn policy_for(hash: &str, caps: Option<Capabilities>) -> Policy {
        let mut p = Policy::default();
        if let Some(capabilities) = caps {
            p.grants.insert("org.atrium.photos".into(), Grant {
                manifest_hash: hash.into(), granted_at: "2026-12-24T00:00:00Z".into(), capabilities,
            });
        }
        p
    }

    /// What portcullisd answers, with the person's policy `p`.
    fn holds(p: &Policy, caller: u32, asked: u32, persona: &str) -> bool {
        let reg = AppRegistry::parse(REG);
        let no_system = std::io::Error::other("no system policy");
        let manifest = asks_pictures();
        let granted = |app: &str| (app == "org.atrium.photos")
            .then(|| live_grant(app, &manifest, "sha256:h", p, Err(&no_system)).cloned())
            .flatten();
        app_holds(&reg, caller, "ada", asked, persona, "pictures", &granted)
    }

    #[test]
    fn only_a_live_grant_in_the_folders_persona_for_the_file_manager_holds() {
        let granted = policy(Some(asks_pictures()));
        assert!(holds(&granted, 50001, 50002, "personal"));
        assert!(holds(&granted, 50001, 50003, "work"));
        // The manifest asks, the person said no (or never answered).
        assert!(!holds(&policy(Some(Capabilities::default())), 50001, 50002, "personal"));
        assert!(!holds(&policy(None), 50001, 50002, "personal"));
        // Granted, then taken back: the same grant without pictures.
        let mut revoked = policy(Some(asks_pictures()));
        if let Some(g) = revoked.grants.get_mut("org.atrium.photos") { g.capabilities.pictures = None; }
        assert!(!holds(&revoked, 50001, 50002, "personal"));
        // A grant for another manifest doesn't carry over.
        assert!(!holds(&policy_for("sha256:old", Some(asks_pictures())), 50001, 50002, "personal"));
        // Work's instance asked about Personal's folder, and the reverse.
        assert!(!holds(&granted, 50001, 50003, "personal"));
        assert!(!holds(&granted, 50001, 50002, "work"));
        // Only the file manager asks; only of its own person's instances.
        assert!(!holds(&granted, 50004, 50002, "personal"));
        assert!(!holds(&granted, 50002, 50002, "personal"));
        assert!(!holds(&granted, 50001, 50005, "personal"));
        assert!(!holds(&granted, 50001, 59999, "personal"));
        // An app with no grant table at all.
        assert!(!holds(&granted, 50001, 50004, "personal"));
    }
}
