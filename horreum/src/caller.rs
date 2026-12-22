//! Who a peer uid is, for [`crate::wire::allowed`] (backup.md §13.4, §13.7
//! B2-M1): the person's login uid, Curia or Scrinium as the installer put
//! them there, an app or console of one persona, or anyone else.

use portcullis_peer::AppRegistry;
use portcullis_policy::usage::WORKSPACE_PREFIX;

use crate::wire::Caller;

pub const CURIA: &str = "org.atrium.curia";
pub const SCRINIUM: &str = "org.atrium.scrinium";

/// The caller for peer `uid`. `person` is the seat's active person;
/// `login_uid` their account's uid. `system_installed(app)` says whether the
/// installer put `app` there (its id alone proves nothing).
///
/// A login uid is the person only while no registry entry names it: the
/// login uid sees every persona because no app code runs as it, so a uid
/// the registry also lists (an instance, a workspace, a session part)
/// is not the person (§13.7).
pub fn classify(
    reg: &AppRegistry,
    uid: u32,
    person: Option<&str>,
    login_uid: Option<u32>,
    system_installed: &dyn Fn(&str) -> bool,
) -> Caller {
    let Some(person) = person else { return Caller::Other };
    match reg.resolve(uid) {
        None => {
            if login_uid == Some(uid) {
                Caller::Login
            } else {
                Caller::Other
            }
        }
        Some((owner, _)) if owner != person => Caller::Other,
        Some(_) if reg.is_session(uid) => Caller::Other,
        Some((_, app)) if app.starts_with(WORKSPACE_PREFIX) => Caller::Other,
        Some((_, app)) if app == CURIA || app == SCRINIUM => {
            // Its Personal instance only: a persona's Curia is an app of
            // that persona's like any other.
            if !system_installed(app) || reg.persona(uid).flatten().is_some() {
                Caller::Other
            } else if app == CURIA {
                Caller::Curia
            } else {
                Caller::Scrinium
            }
        }
        Some(_) => match reg.persona(uid) {
            Some(p) => Caller::Persona(p.map(String::from)),
            None => Caller::Other,
        },
    }
}

/// May peer `uid` choose which persona goes to a backup disk at
/// dispensatord (`BACKUP_ADOPT`/`BACKUP_STOP`) and list the disks
/// (backup.md §14.1, B3-M1)? Only Settings' Personal instance, put there by
/// the installer: a manifest that declares `backups` proves nothing, and a
/// persona's Settings is that persona's app.
pub fn chooses_backups(reg: &AppRegistry, uid: u32, person: Option<&str>, system_installed: &dyn Fn(&str) -> bool) -> bool {
    classify(reg, uid, person, None, system_installed) == Caller::Curia
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> AppRegistry {
        AppRegistry::parse(
            "2001 alice org.atrium.curia\n\
             2002 alice org.atrium.scrinium\n\
             2003 alice org.atrium.notes\n\
             2004 alice org.atrium.notes persona=work\n\
             2005 bob org.atrium.notes\n\
             2006 alice workspace/dev\n\
             2007 alice org.atrium.curia persona=work\n\
             2008 alice org.atrium.forum-bar session\n\
             1001 alice org.atrium.notes\n",
        )
    }

    #[test]
    fn callers() {
        let r = reg();
        let yes = |_: &str| true;
        let no = |_: &str| false;
        let c = |uid, f: &dyn Fn(&str) -> bool| classify(&r, uid, Some("alice"), Some(1000), f);
        assert_eq!(c(1000, &yes), Caller::Login);
        assert_eq!(c(2001, &yes), Caller::Curia);
        assert_eq!(c(2002, &yes), Caller::Scrinium);
        // Not put there by the installer: nothing special.
        assert_eq!(c(2001, &no), Caller::Other);
        assert_eq!(c(2002, &no), Caller::Other);
        assert_eq!(c(2003, &yes), Caller::Persona(None));
        assert_eq!(c(2004, &yes), Caller::Persona(Some("work".into())));
        // Another person's app, a workspace, a persona's Curia, a stranger.
        assert_eq!(c(2005, &yes), Caller::Other);
        assert_eq!(c(2006, &yes), Caller::Other);
        assert_eq!(c(2007, &yes), Caller::Other);
        assert_eq!(c(4242, &yes), Caller::Other);
        assert_eq!(c(2008, &yes), Caller::Other);
        // No one at the seat.
        assert_eq!(classify(&r, 1000, None, Some(1000), &yes), Caller::Other);
        // A login uid the registry also lists is that entry, not the person.
        assert_eq!(classify(&r, 1001, Some("alice"), Some(1001), &yes), Caller::Persona(None));
    }

    #[test]
    fn only_settings_personal_instance_chooses_backups() {
        let r = reg();
        let curia_only = |a: &str| a == CURIA;
        let everything = |_: &str| true;
        assert!(chooses_backups(&r, 2001, Some("alice"), &curia_only));
        // Installed by the person, whatever its manifest declares.
        assert!(!chooses_backups(&r, 2001, Some("alice"), &|_: &str| false));
        // System-installed apps that aren't Settings, Files included.
        assert!(!chooses_backups(&r, 2003, Some("alice"), &everything));
        assert!(!chooses_backups(&r, 2002, Some("alice"), &everything));
        // Work's Settings, another person's, a workspace, a session part.
        for uid in [2007, 2005, 2006, 2008, 4242] {
            assert!(!chooses_backups(&r, uid, Some("alice"), &everything), "{uid}");
        }
        assert!(!chooses_backups(&r, 2001, None, &everything), "no one at the seat");
    }
}
