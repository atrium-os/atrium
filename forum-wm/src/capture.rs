//! Who may ask for a picture of the screen, and when (screenshot.md §3.2).
//! Reaching forum-wm's capture socket is the `screen-capture` capability;
//! the app is named by the launch registry, never by the request. Here are
//! the rules on top of that, per app instance (an app in one persona): one ask
//! at a time, and after two Cancels in a row no more overlays for it until
//! the person opens it again, so an app can't wear the person down.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Cancels in a row after which an app's asks stop showing.
pub const QUIET_AFTER: u32 = 2;
/// How long a workspace's asks first stay paused. A workspace has no
/// window to open again, so the pause ends with time instead, twice as
/// long each time it comes back before a Take, up to [`WORKSPACE_QUIET_MAX`].
pub const WORKSPACE_QUIET: Duration = Duration::from_secs(600);
pub const WORKSPACE_QUIET_MAX: Duration = Duration::from_secs(86_400);
/// The longest workspace name the overlay shows.
pub const MAX_SHOWN_NAME: usize = 32;

/// How long a workspace's `n`th pause (from 0) lasts.
pub fn workspace_pause(n: u32) -> Duration {
    WORKSPACE_QUIET.saturating_mul(1u32.checked_shl(n.min(31)).unwrap_or(u32::MAX)).min(WORKSPACE_QUIET_MAX)
}

/// Why an ask isn't shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not a launched app: the registry doesn't know the caller.
    Unknown,
    /// This app already has an ask up.
    Busy,
    /// The person cancelled this app's last asks; it must be opened again.
    Quiet,
    /// The person cancelled this workspace's last asks; they show again
    /// after [`WORKSPACE_QUIET`].
    QuietWorkspace,
}

impl Refusal {
    pub fn words(&self) -> &'static str {
        match self {
            Refusal::Unknown => "not a launched app",
            Refusal::Busy => "a screenshot request from this app is already open",
            Refusal::Quiet => "screenshot requests from this app are paused until you open it again",
            Refusal::QuietWorkspace => "screenshot requests from this workspace are paused for a while; try again later",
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

impl Caller {
    /// A workspace (`workspace/<name>`): its `screenshot` command gets the
    /// picture on the connection, since it has no document channel.
    pub fn workspace(&self) -> Option<&str> {
        self.app_id.strip_prefix(forum_ctl::WORKSPACE_PREFIX)
    }
}

#[derive(Debug)]
struct PerInstance {
    /// Who the uid named when this was recorded: a uid given to another
    /// app or persona later starts afresh.
    caller: Caller,
    open: bool,
    cancels: u32,
    /// When the cancels reached [`QUIET_AFTER`].
    quiet_at: Option<Instant>,
    /// Pauses since the last Take (a workspace's grow each time).
    pauses: u32,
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
        self.begin_at(caller, Instant::now())
    }

    /// [`Asks::begin`] at `now`.
    pub fn begin_at(&mut self, caller: Option<&Caller>, now: Instant) -> Result<(), Refusal> {
        let c = caller.ok_or(Refusal::Unknown)?;
        let fresh = || PerInstance { caller: c.clone(), open: false, cancels: 0, quiet_at: None, pauses: 0 };
        let a = self.instances.entry(c.uid).or_insert_with(fresh);
        if a.caller != *c {
            *a = fresh();
        }
        if a.cancels >= QUIET_AFTER {
            if c.workspace().is_none() {
                return Err(Refusal::Quiet);
            }
            if a.quiet_at.is_some_and(|t| now.saturating_duration_since(t) < workspace_pause(a.pauses)) {
                return Err(Refusal::QuietWorkspace);
            }
            a.cancels = 0;
            a.quiet_at = None;
            a.pauses = a.pauses.saturating_add(1);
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
            if how == Outcome::Taken {
                a.pauses = 0;
            }
            a.quiet_at = (a.cancels >= QUIET_AFTER).then(|| a.quiet_at.unwrap_or_else(Instant::now));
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

/// The overlay's surface (0: none up), so the layout puts it over the
/// whole screen, above everything frescod lets a layout put above.
static OVERLAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The overlay's layer: above dialogs (0) and every other role.
pub const OVERLAY_LAYER: i32 = -2;

/// The overlay is surface `id` now (0: it went).
pub fn set_overlay(id: u32) {
    OVERLAY.store(id, std::sync::atomic::Ordering::SeqCst);
}

/// Whether surface `id` is the overlay.
pub fn is_overlay(id: u32) -> bool {
    id != 0 && OVERLAY.load(std::sync::atomic::Ordering::SeqCst) == id
}

/// How long after the overlay shows before a press on Take counts.
pub const ARM_AFTER: Duration = Duration::from_millis(500);

/// The press on Take is the person's consent, so it must be one the person
/// meant (screenshot.md §3.2): from a real device (frescod minted it an
/// activation token; injected input gets none), at least [`ARM_AFTER`]
/// after the overlay showed, and after the pointer moved onto Take since
/// then. A pointer that was already over Take when it showed must leave
/// and come back, so a click aimed at what was under it can't land on Take.
#[derive(Debug, Clone)]
pub struct Guard {
    shown: Instant,
    /// Where the pointer was at the last motion seen: over Take or not.
    over: Option<bool>,
    /// The pointer entered Take after the overlay showed.
    entered: bool,
}

impl Guard {
    pub fn new(shown: Instant) -> Guard {
        Guard { shown, over: None, entered: false }
    }

    /// The pointer moved at `now`; `over_take` says whether it is on Take
    /// now. Only an entry onto Take once the guard is armed counts.
    pub fn motion(&mut self, now: Instant, over_take: bool) {
        if over_take && self.over == Some(false) && now.duration_since(self.shown) >= ARM_AFTER {
            self.entered = true;
        }
        if !over_take {
            self.entered = false;
        }
        self.over = Some(over_take);
    }

    /// Whether a press on Take at `now` takes the picture.
    pub fn press(&self, now: Instant, over_take: bool, real: bool) -> bool {
        real && over_take && self.entered && self.over == Some(true) && now.duration_since(self.shown) >= ARM_AFTER
    }
}

/// Whether input carrying `activation` came from a real device.
pub fn real(activation: &[u8; 16]) -> bool {
    activation.iter().any(|&b| b != 0)
}

/// A rect, `[x, y, w, h]` in screen pixels.
pub type Rect = [i32; 4];

/// What the person can press on the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Window,
    Screen,
    Cancel,
    Take,
}

/// Where the overlay's parts go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The panel holding the words and the buttons.
    pub panel: Rect,
    /// Where the words go, inside the panel.
    pub label: Rect,
    pub buttons: Vec<(Button, Rect)>,
}

const BUTTON_W: i32 = 96;
const BUTTON_H: i32 = 32;
const GAP: i32 = 8;
const PANEL_H: i32 = 48;
const LABEL_W: i32 = 360;

/// The overlay over `screen` (w, h) with `region` outlined: a panel just
/// below the region, or inside its bottom edge when there's no room, kept
/// on the screen. `window` offers the app's window as a choice.
pub fn layout(screen: (i32, i32), region: Rect, window: bool) -> Layout {
    let kinds: Vec<Button> = [Button::Window, Button::Screen, Button::Cancel, Button::Take]
        .into_iter()
        .filter(|b| window || *b != Button::Window)
        .collect();
    let n = kinds.len() as i32;
    let w = LABEL_W + n * (BUTTON_W + GAP) + GAP;
    let below = region[1].saturating_add(region[3]).saturating_add(GAP);
    let y = if below + PANEL_H <= screen.1 { below } else { (region[1] + region[3] - PANEL_H - GAP).max(0) };
    let x = (region[0] + region[2] / 2 - w / 2).clamp(0, (screen.0 - w).max(0));
    let y = y.clamp(0, (screen.1 - PANEL_H).max(0));
    let by = y + (PANEL_H - BUTTON_H) / 2;
    let buttons = kinds
        .into_iter()
        .enumerate()
        .map(|(i, b)| (b, [x + GAP + LABEL_W + i as i32 * (BUTTON_W + GAP), by, BUTTON_W, BUTTON_H]))
        .collect();
    Layout { panel: [x, y, w, PANEL_H], label: [x + GAP * 2, y, LABEL_W - GAP * 2, PANEL_H], buttons }
}

impl Layout {
    /// The button at screen point (x, y).
    pub fn hit(&self, x: i32, y: i32) -> Option<Button> {
        self.buttons
            .iter()
            .find(|(_, r)| x >= r[0] && y >= r[1] && x < r[0] + r[2] && y < r[1] + r[3])
            .map(|(b, _)| *b)
    }
}

/// The overlay's words: who the picture is for, and its size.
pub fn label(caller: Option<&Caller>, size: (i32, i32)) -> String {
    let who = match caller {
        None => "Screenshot".to_string(),
        Some(c) if c.workspace().is_some() => {
            // Any program in the workspace can ask, not only the command.
            let mut name: String = c.workspace().unwrap_or_default().chars().filter(|ch| !is_bidi_control(*ch) && !ch.is_control()).take(MAX_SHOWN_NAME + 1).collect();
            if name.chars().count() > MAX_SHOWN_NAME {
                name = name.chars().take(MAX_SHOWN_NAME - 1).chain(['\u{2026}']).collect();
            }
            match &c.persona {
                Some(p) => format!("a program in workspace {name} ({p})"),
                None => format!("a program in workspace {name}"),
            }
        }
        Some(c) => {
            let name = c.app_id.rsplit('.').next().unwrap_or(&c.app_id);
            let mut name: Vec<char> = name.chars().filter(|ch| !is_bidi_control(*ch)).collect();
            if let Some(f) = name.first_mut() {
                *f = f.to_ascii_uppercase();
            }
            let name: String = name.into_iter().collect();
            match &c.persona {
                Some(p) => format!("{name} ({p})"),
                None => name,
            }
        }
    };
    format!("Take for {who} \u{b7} {} \u{d7} {}", size.0, size.1)
}

/// Whether the overlay starts with a choice made and Take ready. An app's
/// ask starts on its own window. A workspace's may come from any program
/// in it, unseen, so nothing is chosen until the person presses Screen.
pub fn starts_chosen(caller: Option<&Caller>) -> bool {
    caller.is_none_or(|c| c.workspace().is_none())
}

/// App ids and persona names are validated tokens; this keeps a bidi
/// control out of the overlay's words all the same.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}')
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
    fn a_workspace_s_pause_ends_with_time_and_an_app_s_does_not() {
        let mut a = Asks::default();
        let ws = Caller { uid: 50050, app_id: "workspace/scratch".into(), persona: None };
        let app = caller(50051, None);
        for c in [&ws, &app] {
            for _ in 0..QUIET_AFTER {
                a.begin(Some(c)).unwrap();
                a.end(c.uid, Outcome::Cancelled);
            }
        }
        let now = Instant::now();
        assert_eq!(a.begin_at(Some(&ws), now), Err(Refusal::QuietWorkspace));
        assert_eq!(a.begin_at(Some(&ws), now + WORKSPACE_QUIET / 2), Err(Refusal::QuietWorkspace));
        let later = now + WORKSPACE_QUIET + Duration::from_secs(1);
        assert_eq!(a.begin_at(Some(&app), later), Err(Refusal::Quiet), "an app waits to be opened");
        assert_eq!(a.begin_at(Some(&ws), later), Ok(()));
        a.end(ws.uid, Outcome::Cancelled);
        assert!(a.begin_at(Some(&ws), later).is_ok(), "one cancel since the pause");
        // Paused again before a Take: twice as long.
        a.end(ws.uid, Outcome::Cancelled);
        let again = Instant::now();
        assert_eq!(a.begin_at(Some(&ws), again + WORKSPACE_QUIET + Duration::from_secs(1)), Err(Refusal::QuietWorkspace));
        assert_eq!(a.begin_at(Some(&ws), again + WORKSPACE_QUIET * 2 + Duration::from_secs(1)), Ok(()));
        a.end(ws.uid, Outcome::Taken);
        for _ in 0..QUIET_AFTER {
            a.end(ws.uid, Outcome::Cancelled);
        }
        let after_take = Instant::now();
        assert_eq!(a.begin_at(Some(&ws), after_take + WORKSPACE_QUIET + Duration::from_secs(1)), Ok(()), "a Take resets the growth");
        assert_eq!(workspace_pause(0), WORKSPACE_QUIET);
        assert_eq!(workspace_pause(3), WORKSPACE_QUIET * 8);
        assert_eq!(workspace_pause(40), WORKSPACE_QUIET_MAX);
    }

    #[test]
    fn the_overlay_names_a_workspace_s_program_and_starts_with_nothing_chosen() {
        let ws = Caller { uid: 1, app_id: "workspace/scratch".into(), persona: Some("work".into()) };
        assert_eq!(label(Some(&ws), (10, 10)), "Take for a program in workspace scratch (work) \u{b7} 10 \u{d7} 10");
        let long = Caller { app_id: format!("workspace/{}", "a".repeat(200)), persona: None, ..ws.clone() };
        let l = label(Some(&long), (1, 1));
        assert!(l.contains(&format!("{}\u{2026}", "a".repeat(MAX_SHOWN_NAME - 1))) && !l.contains(&"a".repeat(MAX_SHOWN_NAME)), "{l}");
        assert!(!starts_chosen(Some(&ws)), "a workspace's ask waits for Screen");
        assert!(starts_chosen(Some(&Caller { uid: 2, app_id: "org.example.mail".into(), persona: None })));
        assert!(starts_chosen(None), "the person's own (the keys)");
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
        for r in [Refusal::Unknown, Refusal::Busy, Refusal::Quiet, Refusal::QuietWorkspace] {
            assert!(!r.words().contains("org."), "{}", r.words());
        }
    }

    #[test]
    fn take_counts_only_after_the_pointer_moves_onto_it_late_enough() {
        let t0 = Instant::now();
        let late = t0 + ARM_AFTER;
        // Already over Take when shown: a click there does nothing.
        let mut g = Guard::new(t0);
        g.motion(late, true);
        assert!(!g.press(late, true, true), "it was under the pointer already");
        g.motion(late, false);
        g.motion(late, true);
        assert!(g.press(late, true, true), "left and came back");
        assert!(!g.press(t0 + Duration::from_millis(499), true, true), "too soon");
        assert!(!g.press(late, true, false), "injected input");
        assert!(!g.press(late, false, true), "not on Take");
        g.motion(late, false);
        assert!(!g.press(late, true, true), "it moved off again");
        // An entry before the guard armed doesn't count, even pressed late.
        let mut g = Guard::new(t0);
        g.motion(t0, false);
        g.motion(t0 + Duration::from_millis(100), true);
        assert!(!g.press(late, true, true), "entered before it armed");
        // No motion seen at all.
        assert!(!Guard::new(t0).press(late, true, true));
        assert!(real(&[1; 16]) && !real(&[0; 16]));
    }

    #[test]
    fn the_overlay_stays_on_screen_and_names_who_it_is_for() {
        let l = layout((1280, 800), [100, 100, 400, 300], true);
        assert_eq!(l.buttons.len(), 4);
        assert_eq!(l.panel[1], 408, "just below the region");
        let l = layout((1280, 800), [0, 0, 1280, 800], false);
        assert_eq!(l.buttons.iter().map(|b| b.0).collect::<Vec<_>>(), [Button::Screen, Button::Cancel, Button::Take]);
        assert!(l.panel[1] + l.panel[3] <= 800 && l.panel[0] >= 0 && l.panel[0] + l.panel[2] <= 1280);
        let take = l.buttons.iter().find(|b| b.0 == Button::Take).unwrap().1;
        assert_eq!(l.hit(take[0] + 1, take[1] + 1), Some(Button::Take));
        assert_eq!(l.hit(-5, -5), None);
        let c = Caller { uid: 1, app_id: "org.example.mail".into(), persona: Some("Work".into()) };
        assert_eq!(label(Some(&c), (640, 480)), "Take for Mail (Work) \u{b7} 640 \u{d7} 480");
        assert_eq!(label(None, (1, 2)), "Take for Screenshot \u{b7} 1 \u{d7} 2");
    }

}
