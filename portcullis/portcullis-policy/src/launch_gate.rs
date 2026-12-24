//! Who may ask portcullisd's `Launch`, and who may skip the person's
//! approval (portcullis.md §6, review LB-H1).
//!
//! `bypass_policy` (`portcullis launch --no-prompt`) skips the grant check
//! and its `LaunchNeedsApproval`, so only the person's own shell (a login
//! uid with a home that the launch registry doesn't name) or root may send
//! it, and then only as [`may_bypass`] allows (developer mode, never a
//! system-only capability). A system service's uid is in no registry either, and some reach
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

/// Where root says skipping the approval is allowed for people (review
/// LB-M2): a regular file, root's, writable by root alone. Off when absent.
pub const DEVELOPER_MODE: &str = "/etc/atrium/developer-mode";

/// Whether a Launch that skips the approval may go ahead, once the bundle's
/// signature has been checked as for any launch (review LB-M2). A process
/// running as the person (a downloaded program, `curl | sh`) can send the
/// same request as the person typing it, so outside root on the host it
/// needs developer mode, which only root turns on; and it never gives a
/// capability only the system grants (`restricted`: the manifest's names
/// of those).
pub fn may_bypass(host_root: bool, developer_mode: bool, restricted: &[&str]) -> Result<(), String> {
    if !host_root && !developer_mode {
        return Err(format!("cap.app_launch.denied: --no-prompt needs developer mode ({DEVELOPER_MODE}); \
                            launch it without --no-prompt to be asked"));
    }
    if !restricted.is_empty() {
        return Err(format!("cap.app_launch.denied: --no-prompt can't give {}: only the system grants it", restricted.join(", ")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{may_bypass, may_launch};

    #[test]
    fn skipping_the_approval_needs_developer_mode_and_never_gives_system_capabilities() {
        assert!(may_bypass(false, false, &[]).is_err(), "a person-uid process, developer mode off");
        assert!(may_bypass(false, true, &[]).is_ok(), "developer mode on");
        assert!(may_bypass(true, false, &[]).is_ok(), "root on the host");
        assert!(may_bypass(false, true, &["open-attachments"]).is_err(), "a system-only capability, even in developer mode");
        assert!(may_bypass(true, false, &["usb-hid"]).is_err(), "nor for root: the system policy grants those");
    }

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
