//! Who may ask for a picture of the screen, and when (screenshot.md §3.2).
//! Reaching forum-wm's capture socket is the `screen-capture` capability;
//! the app is named by the launch registry, never by the request. Here are
//! the rules on top of that: one ask at a time per app, and after two
//! Cancels in a row no more overlays for that app until the person opens it
//! again, so an app can't wear the person down with asks.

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

/// How an ask ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Taken,
    Cancelled,
}

#[derive(Debug, Default)]
struct PerApp {
    open: bool,
    cancels: u32,
}

/// The asks, per app id.
#[derive(Debug, Default)]
pub struct Asks {
    apps: HashMap<String, PerApp>,
}

impl Asks {
    /// An app (named by the registry, or `None` if it isn't in it) asks.
    pub fn begin(&mut self, app: Option<&str>) -> Result<String, Refusal> {
        let app = app.ok_or(Refusal::Unknown)?;
        let a = self.apps.entry(app.to_string()).or_default();
        if a.cancels >= QUIET_AFTER {
            return Err(Refusal::Quiet);
        }
        if a.open {
            return Err(Refusal::Busy);
        }
        a.open = true;
        Ok(app.to_string())
    }

    /// The ask `begin` allowed has ended. A connection that went away is a
    /// Cancel.
    pub fn end(&mut self, app: &str, how: Outcome) {
        if let Some(a) = self.apps.get_mut(app) {
            a.open = false;
            a.cancels = match how {
                Outcome::Taken => 0,
                Outcome::Cancelled => a.cancels.saturating_add(1),
            };
        }
    }

    /// The ask ended without the person answering it (the overlay couldn't
    /// be shown): it counts neither way.
    pub fn withdraw(&mut self, app: &str) {
        if let Some(a) = self.apps.get_mut(app) {
            a.open = false;
        }
    }

    /// The person opened (focused) the app: its asks may show again.
    pub fn opened(&mut self, app: &str) {
        if let Some(a) = self.apps.get_mut(app) {
            a.cancels = 0;
        }
    }

    /// Whether the bar should say this app's asks are paused.
    pub fn is_quiet(&self, app: &str) -> bool {
        self.apps.get(app).is_some_and(|a| a.cancels >= QUIET_AFTER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_caller_is_refused() {
        assert_eq!(Asks::default().begin(None), Err(Refusal::Unknown));
    }

    #[test]
    fn one_ask_at_a_time_per_app() {
        let mut a = Asks::default();
        assert_eq!(a.begin(Some("org.example.mail")), Ok("org.example.mail".into()));
        assert_eq!(a.begin(Some("org.example.mail")), Err(Refusal::Busy));
        assert!(a.begin(Some("org.example.notes")).is_ok(), "another app isn't held up");
        a.end("org.example.mail", Outcome::Taken);
        assert!(a.begin(Some("org.example.mail")).is_ok());
    }

    #[test]
    fn two_cancels_quiet_an_app_until_it_is_opened() {
        let mut a = Asks::default();
        for _ in 0..QUIET_AFTER {
            a.begin(Some("org.example.nag")).unwrap();
            a.end("org.example.nag", Outcome::Cancelled);
        }
        assert!(a.is_quiet("org.example.nag"));
        assert_eq!(a.begin(Some("org.example.nag")), Err(Refusal::Quiet));
        a.opened("org.example.nag");
        assert!(a.begin(Some("org.example.nag")).is_ok());
    }

    #[test]
    fn a_take_resets_the_count() {
        let mut a = Asks::default();
        a.begin(Some("x")).unwrap();
        a.end("x", Outcome::Cancelled);
        a.begin(Some("x")).unwrap();
        a.end("x", Outcome::Taken);
        a.begin(Some("x")).unwrap();
        a.end("x", Outcome::Cancelled);
        assert!(!a.is_quiet("x"), "one cancel since the last take");
    }
}
