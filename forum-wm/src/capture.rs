//! Who may ask for a picture of the screen, and when (screenshot.md §3.2).
//! Reaching forum-wm's capture socket is the `screen-capture` capability;
//! the app is named by the launch registry, never by the request. Here are
//! the rules on top of that, per app instance (an app in one persona): one ask
//! at a time, and after two Cancels in a row no more overlays for it until
//! the person opens it again, so an app can't wear the person down.

use std::collections::HashMap;

/// Cancels in a row after which an app's asks stop showing.
pub const QUIET_AFTER: u32 = 2;

/// Why an ask isn't shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not a launched app: the registry doesn't know the caller.
    Unknown,
    /// This app already has an ask up.
    Busy,
    /// The person cancelled this app's last asks; it must be opened again.
    Quiet,
}

impl Refusal {
    pub fn words(&self) -> &'static str {
        match self {
            Refusal::Unknown => "not a launched app",
            Refusal::Busy => "a screenshot request from this app is already open",
            Refusal::Quiet => "screenshot requests from this app are paused until you open it again",
        }
    }
}

/// How an ask ended. The person not answering within
/// `forum_ctl::CAPTURE_ASK_SECS` counts as a Cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Taken,
    Cancelled,
}

/// The app instance that asked, as the launch registry names its uid. Each
/// instance (an app in one persona) has a uid of its own, so asks, pauses
/// and, from S2, delivery are per instance: a picture taken for an app's
/// Work instance can't go to its Personal one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub uid: u32,
    pub app_id: String,
    /// `None` for an app with no persona.
    pub persona: Option<String>,
}

#[derive(Debug)]
struct PerInstance {
    /// Who the uid named when this was recorded: a uid given to another
    /// app or persona later starts afresh.
    caller: Caller,
    open: bool,
    cancels: u32,
}

/// The asks, per instance uid.
#[derive(Debug, Default)]
pub struct Asks {
    instances: HashMap<u32, PerInstance>,
}

impl Asks {
    /// An instance (named by the registry, or `None` if it isn't in it)
    /// asks.
    pub fn begin(&mut self, caller: Option<&Caller>) -> Result<(), Refusal> {
        let c = caller.ok_or(Refusal::Unknown)?;
        let fresh = || PerInstance { caller: c.clone(), open: false, cancels: 0 };
        let a = self.instances.entry(c.uid).or_insert_with(fresh);
        if a.caller != *c {
            *a = fresh();
        }
        if a.cancels >= QUIET_AFTER {
            return Err(Refusal::Quiet);
        }
        if a.open {
            return Err(Refusal::Busy);
        }
        a.open = true;
        Ok(())
    }

    /// The ask `begin` allowed has ended. A connection that went away is a
    /// Cancel.
    pub fn end(&mut self, uid: u32, how: Outcome) {
        if let Some(a) = self.instances.get_mut(&uid) {
            a.open = false;
            a.cancels = match how {
                Outcome::Taken => 0,
                Outcome::Cancelled => a.cancels.saturating_add(1),
            };
        }
    }

    /// The ask ended without the person answering it (the overlay couldn't
    /// be shown): it counts neither way.
    pub fn withdraw(&mut self, uid: u32) {
        if let Some(a) = self.instances.get_mut(&uid) {
            a.open = false;
        }
    }

    /// The person focused the instance with real input (a press or a key
    /// in it, never a window mapping with focus): its asks may show again.
    pub fn opened(&mut self, uid: u32) {
        if let Some(a) = self.instances.get_mut(&uid) {
            a.cancels = 0;
        }
    }

    /// Whether the bar should say this instance's asks are paused.
    pub fn is_quiet(&self, uid: u32) -> bool {
        self.instances.get(&uid).is_some_and(|a| a.cancels >= QUIET_AFTER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(uid: u32, persona: Option<&str>) -> Caller {
        Caller { uid, app_id: "org.example.mail".into(), persona: persona.map(String::from) }
    }

    #[test]
    fn an_unknown_caller_is_refused() {
        assert_eq!(Asks::default().begin(None), Err(Refusal::Unknown));
    }

    #[test]
    fn one_ask_at_a_time_per_instance() {
        let mut a = Asks::default();
        let mail = caller(50010, None);
        assert_eq!(a.begin(Some(&mail)), Ok(()));
        assert_eq!(a.begin(Some(&mail)), Err(Refusal::Busy));
        assert!(a.begin(Some(&caller(50011, None))).is_ok(), "another instance isn't held up");
        a.end(mail.uid, Outcome::Taken);
        assert!(a.begin(Some(&mail)).is_ok());
    }

    #[test]
    fn two_personas_of_one_app_are_separate() {
        let mut a = Asks::default();
        let (work, home) = (caller(50020, Some("work")), caller(50021, Some("personal")));
        a.begin(Some(&work)).unwrap();
        assert!(a.begin(Some(&home)).is_ok(), "the Personal instance has its own ask");
        for _ in 0..QUIET_AFTER {
            a.end(work.uid, Outcome::Cancelled);
            let _ = a.begin(Some(&work));
        }
        assert!(a.is_quiet(work.uid));
        assert!(!a.is_quiet(home.uid), "pausing Work doesn't pause Personal");
    }

    #[test]
    fn a_reused_uid_starts_afresh() {
        let mut a = Asks::default();
        let old = caller(50040, None);
        for _ in 0..QUIET_AFTER {
            a.begin(Some(&old)).unwrap();
            a.end(old.uid, Outcome::Cancelled);
        }
        assert_eq!(a.begin(Some(&old)), Err(Refusal::Quiet));
        let new = Caller { uid: 50040, app_id: "org.example.other".into(), persona: None };
        assert_eq!(a.begin(Some(&new)), Ok(()), "another app on the same uid isn't paused");
        let moved = Caller { persona: Some("work".into()), ..new.clone() };
        assert_eq!(a.begin(Some(&moved)), Ok(()), "nor is it busy with the other's ask");
    }

    #[test]
    fn two_cancels_quiet_an_instance_until_it_is_opened() {
        let mut a = Asks::default();
        let nag = caller(50030, None);
        for _ in 0..QUIET_AFTER {
            a.begin(Some(&nag)).unwrap();
            a.end(nag.uid, Outcome::Cancelled);
        }
        assert!(a.is_quiet(nag.uid));
        assert_eq!(a.begin(Some(&nag)), Err(Refusal::Quiet));
        a.opened(nag.uid);
        assert!(a.begin(Some(&nag)).is_ok());
    }

    #[test]
    fn a_take_resets_the_count() {
        let mut a = Asks::default();
        let x = caller(1, None);
        a.begin(Some(&x)).unwrap();
        a.end(1, Outcome::Cancelled);
        a.begin(Some(&x)).unwrap();
        a.end(1, Outcome::Taken);
        a.begin(Some(&x)).unwrap();
        a.end(1, Outcome::Cancelled);
        assert!(!a.is_quiet(1), "one cancel since the last take");
    }

    #[test]
    fn refusals_name_no_other_app() {
        for r in [Refusal::Unknown, Refusal::Busy, Refusal::Quiet] {
            assert!(!r.words().contains("org."), "{}", r.words());
        }
    }
}
