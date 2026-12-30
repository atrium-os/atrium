//! The lock screen (docs/spec/lock-screen.md §3).
//!
//! While locked, only windows whose owner uid is in the lock's list are on
//! screen: the lock screen's and Sigillum's sheets. Every other window is
//! taken out of the z-order and marked hidden, so it is not drawn, hit,
//! focused, raised or laid out (every path that shows a window acts only on
//! windows in the z-order, or refuses hidden ones), and its owner cannot
//! bring it back. An unresolved owner (uid 0) is never allowed. The check
//! runs after every change to the z-order, so a window created or shown
//! while locked never reaches the screen; unlocking puts the hidden ones
//! back in the order they had.
//!
//! With several people signed in, every window of those who are not at the
//! machine is kept off screen the same way ([`Seat`]). Notification windows
//! have a stricter rule on top: only those of uids known to be the seated
//! person's shelf (or granted by hand) are shown.

use super::{Compositor, DisplayEvent, WindowId};

/// Whom a uid runs for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whose {
    Person(String),
    /// The machine's own: the login screen, a trusted sheet, a system
    /// service. Its windows are for whoever is there.
    System,
    /// It can't be told, so nobody at the machine may see its windows.
    Unknown,
}

/// Who is at the machine, and whose each uid is.
#[derive(Clone)]
pub struct Seat {
    /// `None`: nobody (the login screen).
    pub person: Option<String>,
    pub of: fn(u32) -> Whose,
}

impl Seat {
    /// Whether `uid` runs for somebody who isn't at the machine, or for
    /// nobody can say whom.
    pub fn away(&self, uid: u32) -> bool {
        match (self.of)(uid) {
            Whose::Person(p) => self.person.as_ref() != Some(&p),
            Whose::System => false,
            Whose::Unknown => true,
        }
    }
}

impl Compositor {
    /// Lock to the windows of `uids` (`Some`), or unlock (`None`). Called
    /// by frescod as the seat's lock file says; repeating it is harmless.
    pub fn set_lock(&mut self, uids: Option<Vec<u32>>) {
        match uids {
            Some(u) => {
                self.lock = Some(u);
                self.apply_lock();
            }
            None => {
                if self.lock.take().is_none() {
                    return;
                }
                let mut restored = Vec::new();
                for id in std::mem::take(&mut self.lock_hidden) {
                    if self.windows.contains_key(&id) && self.kept_out(id) {
                        self.lock_hidden.push(id);
                        continue;
                    }
                    let Some(w) = self.windows.get_mut(&id) else { continue };
                    if !w.hidden {
                        continue;
                    }
                    w.hidden = false;
                    // A slot goes back above its parent (place_slots).
                    if w.slot.is_none() && !self.z_order.contains(&id) {
                        self.z_order.push(id);
                    }
                    if w.effectively_visible() {
                        restored.push(id as u32);
                    }
                }
                for window_id in restored {
                    self.emit(DisplayEvent::WindowVisibilityChanged { window_id, visible: true });
                }
                self.layer_notifications();
                self.place_slots();
            }
        }
    }

    /// Show the notification windows of `uids` only. Called by frescod as
    /// the seat's file says; repeating it is harmless.
    pub fn set_notifiers(&mut self, uids: Vec<u32>) {
        self.notifiers = Some(uids);
        self.apply_lock();
        self.layer_notifications();
    }

    /// Put the person `seat` names at the machine; `None` where there is no
    /// session layer: anyone's windows are shown. Called by frescod as the
    /// seat's file says; repeating it is harmless.
    ///
    /// When the person changes, a `WindowCreated` for one window that came
    /// back tells their WM, which heard nothing while they were away, to
    /// look at the windows again.
    pub fn set_seat(&mut self, seat: Option<Seat>) {
        let same = match (&self.seat, &seat) {
            (None, None) => true,
            (Some(a), Some(b)) => a.person == b.person,
            _ => false,
        };
        self.seat = seat;
        let hidden = self.lock_hidden.clone();
        self.apply_lock();
        if same {
            return;
        }
        self.layer_chrome();
        self.layer_notifications();
        self.place_slots();
        if let Some(&id) = hidden.iter().find(|id| self.z_order.contains(id)) {
            self.emit(DisplayEvent::WindowCreated { window_id: id as u32 });
        }
    }

    /// Who is at the machine, as [`Compositor::set_seat`] was told.
    pub fn seat(&self) -> Option<Seat> {
        self.seat.clone()
    }

    /// Whether `uid` runs for somebody who isn't at the machine.
    pub fn away(&self, uid: u32) -> bool {
        self.seat.as_ref().is_some_and(|s| s.away(uid))
    }

    /// Whether window `id` is `person`'s and off screen only because the
    /// lock or the seat keeps it so.
    pub fn kept_for(&self, id: WindowId, person: &str) -> bool {
        self.lock_hidden.contains(&id)
            && self.seat.as_ref().zip(self.windows.get(&id)).is_some_and(|(s, w)| matches!((s.of)(w.owner_uid), Whose::Person(p) if p == person))
    }

    /// Whether window `id` may not be on screen now: the lock's, somebody's
    /// who isn't at the machine, or a notification not known to be the
    /// seated person's.
    pub(super) fn kept_out(&self, id: WindowId) -> bool {
        self.locked_out(id)
            || (id != 0 && self.windows.get(&id).is_some_and(|w| self.away(w.owner_uid)))
            || self.notifiers.as_ref().is_some_and(|n| {
                self.windows.get(&id).is_some_and(|w| w.role == fresco_protocol::WmRole::Notification && !n.contains(&w.owner_uid))
            })
    }

    /// Whether the screen is locked.
    pub fn locked(&self) -> bool {
        self.lock.is_some()
    }

    /// Whether window `id` is kept off screen by the lock. The screen
    /// (window 0) never is; frescod draws it blank while locked.
    pub fn locked_out(&self, id: WindowId) -> bool {
        let Some(uids) = &self.lock else { return false };
        if id == 0 {
            return false;
        }
        !self.windows.get(&id).is_some_and(|w| w.owner_uid != 0 && uids.contains(&w.owner_uid))
    }

    /// Take every kept-out window off screen, and bring back those hidden
    /// here that are allowed now (a window whose owner uid was not yet
    /// known when it was created).
    pub(super) fn apply_lock(&mut self) {
        if self.lock.is_none() && self.notifiers.is_none() && self.seat.is_none() && self.lock_hidden.is_empty() {
            return;
        }
        let out: Vec<WindowId> = self.z_order.iter().copied().filter(|&id| self.kept_out(id)).collect();
        let mut hidden_now = Vec::new();
        for id in out {
            self.z_order.retain(|&z| z != id);
            let w = self.windows.get_mut(&id).expect("in z_order");
            let was_visible = w.effectively_visible();
            w.hidden = true;
            if w.focus {
                w.focus = false;
            }
            if !self.lock_hidden.contains(&id) {
                self.lock_hidden.push(id);
            }
            if was_visible {
                hidden_now.push(id as u32);
            }
            if self.focus == Some(id) {
                self.focus = None;
                self.emit(DisplayEvent::WindowFocusChanged { window_id: id as u32, gained: false, cause: fresco_protocol::focus_cause::UNKNOWN });
            }
        }
        for window_id in hidden_now {
            self.emit(DisplayEvent::WindowVisibilityChanged { window_id, visible: false });
        }
        let back: Vec<WindowId> = self.lock_hidden.iter().copied().filter(|&id| self.windows.contains_key(&id) && !self.kept_out(id)).collect();
        let mut shown_now = Vec::new();
        let mut slot_back = false;
        for id in back {
            self.lock_hidden.retain(|&h| h != id);
            let w = self.windows.get_mut(&id).expect("checked");
            if w.hidden {
                w.hidden = false;
                // A slot goes back above its parent (place_slots).
                slot_back |= w.slot.is_some();
                if w.slot.is_none() {
                    self.z_order.push(id);
                }
                if w.effectively_visible() {
                    shown_now.push(id as u32);
                }
            }
        }
        for window_id in shown_now {
            self.emit(DisplayEvent::WindowVisibilityChanged { window_id, visible: true });
        }
        self.lock_hidden.retain(|id| self.windows.contains_key(id));
        // Ends: those that came back are no longer in lock_hidden.
        if slot_back {
            self.place_slots();
        }
    }

    /// The keyboard while locked: the focused window if the lock allows
    /// it, else the topmost allowed one, else none (0, which frescod drops
    /// while locked rather than give the WM).
    pub(super) fn lock_keyboard_window(&self) -> u32 {
        if let Some(f) = self.focus.filter(|&f| f != 0 && self.z_order.contains(&f) && !self.locked_out(f)) {
            return f as u32;
        }
        self.z_order
            .iter()
            .rev()
            .find(|&&id| id != 0 && !self.locked_out(id) && self.windows.get(&id).is_some_and(|w| w.popup.is_none()))
            .copied()
            .unwrap_or(0) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_seated_persons_notifications_are_on_screen() {
        // Ana's shelf (uid 71) and Ben's (72), with an app's window.
        let (mut c, a, _, l) = setup();
        let mut shelf = |c: &mut Compositor, uid| {
            let id = c.create(uid, (100, 100));
            let w = c.windows.get_mut(&id).unwrap();
            (w.owner_uid, w.role) = (uid, fresco_protocol::WmRole::Notification);
            id
        };
        let (ana, ben) = (shelf(&mut c, 71), shelf(&mut c, 72));
        let on = |c: &Compositor, id| c.z_order.contains(&id) && !c.windows[&id].hidden;
        c.set_notifiers(vec![71]);
        assert!(on(&c, ana) && !on(&c, ben) && on(&c, a));
        // One that opens while its person is away never gets there.
        let late = shelf(&mut c, 72);
        c.set_notifiers(vec![71]);
        assert!(!on(&c, late));
        c.raise(ben);
        assert!(!on(&c, ben), "raising it doesn't bring it back");
        // The lock comes and goes; Ben's stay away.
        c.set_lock(Some(vec![500]));
        assert!(!on(&c, ana) && !on(&c, ben) && on(&c, l));
        c.set_lock(None);
        assert!(on(&c, ana) && !on(&c, ben) && !on(&c, late) && on(&c, a));
        // Ben takes the seat: his come back on top, Ana's go.
        c.set_notifiers(vec![72]);
        assert!(!on(&c, ana) && on(&c, ben) && on(&c, late));
        let at = |id| c.z_order.iter().position(|&z| z == id);
        assert!(at(ben) > at(a));
        c.set_notifiers(vec![]);
        assert!(!on(&c, ana) && !on(&c, ben) && on(&c, a));
    }

    /// 71 and 73 are Ana's, 72 and 74 Ben's.
    fn of(uid: u32) -> Whose {
        match uid {
            71 | 73 => Whose::Person("ana".into()),
            72 | 74 => Whose::Person("ben".into()),
            75 => Whose::Unknown,
            _ => Whose::System,
        }
    }

    #[test]
    fn only_the_seated_persons_windows_are_on_screen() {
        // Windows a, b (nobody's: 1001) and l (500) of the machine.
        let (mut c, a, _, l) = setup();
        let (tx, rx) = std::sync::mpsc::channel();
        let seat = |p: Option<&str>| Some(Seat { person: p.map(Into::into), of });
        let on = |c: &Compositor, id| c.z_order.contains(&id) && !c.windows[&id].hidden;
        let ana = c.create_for(3, 71, (100, 100));
        let ben = c.create_for(4, 72, (100, 100));
        assert!(on(&c, ana) && on(&c, ben), "no session layer, no rule");
        c.raise(ben);
        c.set_seat(seat(Some("ana")));
        assert!(on(&c, ana) && !on(&c, ben) && on(&c, a) && on(&c, l));
        assert_ne!(c.focus, Some(ben));
        assert_ne!(c.keyboard_window(), ben as u32);
        // What Ben's apps open while Ben is away never gets there.
        c.event_sink = Some(tx);
        let late = c.create_for(5, 74, (100, 100));
        assert!(!on(&c, late));
        assert!(c.raise(ben).is_none() && c.raise(late).is_none());
        c.set_focus_no_raise(Some(ben));
        c.place_slots();
        assert!(!on(&c, ben) && !on(&c, late) && c.focus != Some(ben));
        assert!(c.kept_for(ben, "ben") && !c.kept_for(ben, "ana") && !c.kept_for(ana, "ana"));
        // The lock comes and goes; Ben's stay away.
        c.set_lock(Some(vec![500]));
        assert!(!on(&c, ana) && !on(&c, ben) && on(&c, l));
        c.set_lock(None);
        assert!(on(&c, ana) && !on(&c, ben) && !on(&c, late));
        // Ben sits down: both come back, Ana's go, and Ben's WM is told once.
        rx.try_iter().for_each(drop);
        c.set_seat(seat(Some("ben")));
        assert!(!on(&c, ana) && on(&c, ben) && on(&c, late));
        let told = rx.try_iter().filter(|e| matches!(e, DisplayEvent::WindowCreated { window_id } if *window_id == ben as u32)).count();
        assert_eq!(told, 1);
        c.set_seat(seat(Some("ben")));
        assert_eq!(rx.try_iter().count(), 0, "the same person again is no change");
        // Nobody: the login screen alone. No session layer: everybody.
        c.set_seat(seat(None));
        assert!(!on(&c, ana) && !on(&c, ben) && on(&c, l));
        c.set_seat(None);
        assert!(on(&c, ana) && on(&c, ben) && on(&c, late));
        // One that nobody can place is never on a person's screen.
        let stray = c.create_for(6, 75, (100, 100));
        assert!(on(&c, stray), "no session layer, no rule");
        for p in [Some("ana"), Some("ben"), None] {
            c.set_seat(seat(p));
            assert!(!on(&c, stray));
        }
    }

    /// A child bound while its app is kept off screen stays off it, is never
    /// said to be seen, and comes back with the app, as a pop-up placed
    /// before does; one dismissed meanwhile doesn't, and none is placed.
    fn shown_while_kept_out(keep: impl Fn(&mut Compositor), let_back: impl Fn(&mut Compositor)) {
        use super::super::PopupRefused;
        use fresco_protocol::{popup_side::BELOW, slot::kind::PLAIN};
        let mut c = Compositor::new();
        let l = c.create(9, (100, 100));
        c.windows.get_mut(&l).unwrap().owner_uid = 500;
        let app = c.create_for(3, 71, (800, 600));
        let [child, menu, gone]: [WindowId; 3] = [(); 3].map(|_| c.create_for(3, 71, (100, 100)));
        for id in [child, menu, gone] {
            c.hide(id);
        }
        let at = Some([10.0, 10.0, 100.0, 80.0]);
        let place = |c: &mut Compositor, id| c.attach_popup(3, id, app, [10.0, 10.0, 80.0, 20.0], BELOW, 0, (150, 200), false);
        c.set_focus_no_raise(Some(app));
        place(&mut c, menu).unwrap();
        place(&mut c, gone).unwrap();
        keep(&mut c);
        let (tx, rx) = std::sync::mpsc::channel();
        c.event_sink = Some(tx);
        let seen = || -> Vec<u32> {
            rx.try_iter()
                .filter_map(|e| match e {
                    DisplayEvent::WindowVisibilityChanged { window_id, visible: true } => Some(window_id),
                    _ => None,
                })
                .collect()
        };
        let on = |c: &Compositor, id| c.z_order.contains(&id) && !c.windows[&id].hidden;
        c.bind_slot(child, app, PLAIN, at, 0).unwrap();
        c.hide(gone);
        assert_eq!(place(&mut c, gone), Err(PopupRefused::NotActive));
        assert_eq!(seen(), [0u32; 0]);
        for id in [app, child, menu, gone] {
            assert!(!on(&c, id), "window {id}");
        }
        let_back(&mut c);
        let mut back = seen();
        back.sort_unstable();
        assert_eq!(back, [app as u32, child as u32, menu as u32]);
        assert!(on(&c, app) && on(&c, child) && on(&c, menu) && !on(&c, gone));
        let z = |id| c.z_order.iter().position(|&w| w == id);
        assert!(z(child) > z(app), "a slot is above its parent again");
    }

    #[test]
    fn what_is_shown_under_the_lock_waits_for_its_end() {
        shown_while_kept_out(|c| c.set_lock(Some(vec![500])), |c| c.set_lock(None));
    }

    #[test]
    fn what_an_away_persons_app_shows_waits_for_that_person() {
        let seat = |p: &str| Some(Seat { person: Some(p.into()), of });
        shown_while_kept_out(|c| c.set_seat(seat("ben")), |c| c.set_seat(seat("ana")));
    }

    /// Windows a (uid 1001, the user's app), b (1001), l (500, the lock
    /// screen); a has focus.
    fn setup() -> (Compositor, WindowId, WindowId, WindowId) {
        let mut c = Compositor::new();
        let a = c.create(1, (100, 100));
        let b = c.create(1, (100, 100));
        let l = c.create(2, (100, 100));
        c.windows.get_mut(&a).unwrap().owner_uid = 1001;
        c.windows.get_mut(&b).unwrap().owner_uid = 1001;
        c.windows.get_mut(&l).unwrap().owner_uid = 500;
        c.raise(a);
        (c, a, b, l)
    }

    #[test]
    fn locking_hides_the_session_and_unlocking_restores_its_order() {
        let (mut c, a, b, l) = setup();
        let before = c.z_order.clone();
        c.set_lock(Some(vec![500]));
        assert_eq!(c.z_order, vec![0, l]);
        assert!(c.windows[&a].hidden && c.windows[&b].hidden);
        assert_eq!(c.keyboard_window(), l as u32, "keys go to the lock screen");
        assert_eq!(c.hit_test(10.0, 10.0), Some(l));
        c.set_lock(None);
        assert_eq!(c.z_order.iter().filter(|&&id| id != l).copied().collect::<Vec<_>>(), before.into_iter().filter(|&id| id != l).collect::<Vec<_>>());
        assert!(!c.windows[&a].hidden && !c.windows[&b].hidden);
    }

    #[test]
    fn nothing_brings_a_session_window_back_while_locked() {
        let (mut c, a, b, l) = setup();
        c.set_lock(Some(vec![500]));
        assert!(c.raise(a).is_none());
        c.set_focus_no_raise(Some(b));
        assert_ne!(c.focus, Some(b));
        c.place_slots();
        assert!(!c.z_order.contains(&a) && !c.z_order.contains(&b));
        // A window created while locked, unknown owner then the user's: never shown.
        let n = c.create(1, (50, 50));
        assert!(!c.z_order.contains(&n));
        c.windows.get_mut(&n).unwrap().owner_uid = 1001;
        c.place_slots();
        assert!(!c.z_order.contains(&n));
        // A lock-screen window whose uid is learned after create is shown.
        let m = c.create(2, (50, 50));
        assert!(!c.z_order.contains(&m), "owner unknown yet");
        c.windows.get_mut(&m).unwrap().owner_uid = 500;
        c.set_lock(Some(vec![500]));
        assert!(c.z_order.contains(&m) && c.z_order.contains(&l));
        // One whose uid is known as it is created is shown at once, and never
        // told that it is hidden: that could reach its renderer after the
        // word that it is shown, and it would stay blank.
        let k = c.create_for(2, 500, (50, 50));
        assert!(c.z_order.contains(&k) && c.windows[&k].effectively_visible());
        let j = c.create_for(1, 1001, (50, 50));
        assert!(!c.z_order.contains(&j));
        // No allowed window: keys go nowhere.
        let mut d = Compositor::new();
        let x = d.create(1, (10, 10));
        d.windows.get_mut(&x).unwrap().owner_uid = 1001;
        d.set_lock(Some(vec![500]));
        assert_eq!(d.keyboard_window(), 0);
        c.set_lock(None);
        assert!(c.z_order.contains(&n) && c.z_order.contains(&a));
    }

    #[test]
    fn a_window_closed_while_locked_is_forgotten() {
        let (mut c, a, _b, _l) = setup();
        c.set_lock(Some(vec![500]));
        c.destroy(a, 1);
        c.set_lock(None);
        assert!(!c.windows.contains_key(&a) && !c.z_order.contains(&a));
    }

    fn vis_events(rx: &std::sync::mpsc::Receiver<DisplayEvent>) -> Vec<(u32, bool)> {
        rx.try_iter()
            .filter_map(|e| match e {
                DisplayEvent::WindowVisibilityChanged { window_id, visible } => Some((window_id, visible)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn visibility_events_track_occlusion_and_lock_transitions() {
        let (mut c, a, b, l) = setup();
        let (tx, rx) = std::sync::mpsc::channel();
        c.set_event_sink(tx);

        // Occlusion: idempotent calls emit nothing.
        assert!(c.set_rendering(a, true));
        assert!(vis_events(&rx).is_empty());
        assert!(c.set_rendering(a, false));
        assert_eq!(vis_events(&rx), vec![(a as u32, false)]);
        assert!(c.set_rendering(a, false));
        assert!(vis_events(&rx).is_empty());

        // Locking emits visible=false for visible b, NOT for already-occluded a or allowed l.
        c.set_lock(Some(vec![500]));
        assert_eq!(vis_events(&rx), vec![(b as u32, false)]);
        assert!(vis_events(&rx).is_empty(), "locked window l must not hide");

        // Unlocking emits visible=true ONLY for b (since a is still occluded via rendering=false).
        c.set_lock(None);
        assert_eq!(vis_events(&rx), vec![(b as u32, true)]);

        // Un-occluding a now exposes it and emits visible=true.
        assert!(c.set_rendering(a, true));
        assert_eq!(vis_events(&rx), vec![(a as u32, true)]);
    }
}
