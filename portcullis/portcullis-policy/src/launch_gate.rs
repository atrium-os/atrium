//! Who may ask portcullisd's `Launch`, and who may skip the person's
//! approval (portcullis.md §6, review LB-H1).
//!
//! `bypass_policy` (`portcullis launch --no-prompt`) skips the grant check
//! and its `LaunchNeedsApproval`, so only the person's own shell (a login
//! uid with a home that the launch registry doesn't name) or root may send
//! it. A system service's uid is in no registry either, and some reach
//! portcullisd's socket (monstratord takes links from apps), so an
//! unnamed caller that is neither is refused Launch outright (LB-M1). A jailed caller is an
//! app, a console (the app's uid) or a workspace: an app launches only
//! with `app-launch` (the dock), a workspace's terminal launches as the
//! person's shell does but always through the approval, and every other
//! app is refused, whatever socket mount brought it to portcullisd.

use crate::usage::WORKSPACE_PREFIX;

/// `caller`: the registry's app id for the peer uid (`None`: not a
/// launched app). `may_launch`: whether that app's installed manifest
/// holds `app-launch`. `person`: for a caller the registry doesn't name,
/// whether it is root or a person (portcullisd's `is_person`).
pub fn may_launch(caller: Option<&str>, may_launch: bool, person: bool, bypass_policy: bool) -> Result<(), String> {
    let Some(app) = caller else {
        return if person { Ok(()) } else { Err("cap.app_launch.denied: only a person or root launches apps".into()) };
    };
    if bypass_policy {
        return Err(format!("cap.app_launch.denied: {app} can't launch without the person's approval"));
    }
    if may_launch || app.starts_with(WORKSPACE_PREFIX) {
        return Ok(());
    }
    Err(format!("cap.app_launch.denied: {app} may not launch apps"))
}

#[cfg(test)]
mod tests {
    use super::may_launch;

    #[test]
    fn only_the_person_s_own_shell_skips_the_approval() {
        assert!(may_launch(None, false, true, true).is_ok(), "portcullis launch --no-prompt from the person's shell");
        assert!(may_launch(Some("org.atrium.monitor"), false, false, true).is_err(), "an app holding the socket for another verb");
        assert!(may_launch(Some("org.atrium.forum-dock"), true, false, true).is_err(), "not even the dock");
        assert!(may_launch(Some("workspace/personal/dev"), false, false, true).is_err(), "nor a workspace's terminal");
    }

    #[test]
    fn apps_launch_only_with_app_launch_and_workspaces_through_the_approval() {
        assert!(may_launch(Some("org.atrium.forum-dock"), true, false, false).is_ok());
        assert!(may_launch(Some("org.atrium.monitor"), false, false, false).is_err());
        assert!(may_launch(Some("workspace/personal/dev"), false, false, false).is_ok());
        assert!(may_launch(None, false, true, false).is_ok());
    }

    #[test]
    fn a_system_service_in_no_registry_launches_nothing() {
        // monstratord (65038) is in no launch registry and is no person.
        assert!(may_launch(None, false, false, true).is_err(), "no bypass for a service");
        assert!(may_launch(None, false, false, false).is_err(), "nor any Launch");
    }
}
