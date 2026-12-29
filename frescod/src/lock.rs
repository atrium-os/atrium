//! The lock screen, frescod's side (docs/spec/lock-screen.md §3).
//!
//! ostiarius owns the lock: it writes the seat's lock file, naming the
//! user, beside the active-session file in its socket dir, which frescod's
//! jail has read-only through /atrium/sockets. While that file names the
//! active user, only the lock screen's windows (vestibulum's uid, from the
//! launch registry) and Sigillum's sheets are composed or get input; the
//! WM's background is not drawn and the WM hears no input. frescod reads
//! the files itself: no client can tell it the screen is unlocked.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fresco_scene_server::window::{Seat, Whose};

/// How often `current()` caches lock state, and fallback poll interval on
/// platforms without `kqueue`.
const POLL: Duration = Duration::from_millis(100);
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const MISSING_DIR_RETRY: Duration = Duration::from_secs(1);

/// The lock screen's app: a session component ostiarius launches, owned by
/// `_login`. An ordinary app of that name is not it.
const LOCK_APP: (&str, &str) = ("_login", "org.atrium.vestibulum");

static LOCKED: AtomicBool = AtomicBool::new(false);

/// Who is at the machine, from the seat file at `seat`. A file that can't
/// be read, or isn't there, seats nobody. `None` where there is no session
/// layer: no file, and ostiarius never opened a login screen here.
pub fn seat_of(seat: &str) -> Option<Seat> {
    seat_with(seat, &registry_path(), &mut REG.lock().unwrap())
}

fn seat_with(seat: &str, registry: &str, reg: &mut Registry) -> Option<Seat> {
    let person = match std::fs::symlink_metadata(seat) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !reg.session_layer(registry) {
                return None;
            }
            None
        }
        _ => portcullis_peer::seat::active_at(seat),
    };
    Some(Seat { person, of: whose })
}

static REG: Mutex<Registry> = Mutex::new(Registry::new());

fn registry_path() -> String {
    std::env::var("FRESCOD_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into())
}

/// Whom `uid` runs for ([`Registry::whose`]).
fn whose(uid: u32) -> Whose {
    REG.lock().unwrap().whose(&registry_path(), uid)
}

/// Where people's own accounts begin; those below are the system's.
const PEOPLE_UID_BASE: u32 = 1000;

/// How long a uid's person is taken from memory. A uid not known yet makes
/// the file be looked at again each time: its first window must not be on
/// somebody else's screen until a timer runs out.
const REGISTRY_FRESH: Duration = Duration::from_secs(1);

type Stamp = (u64, u64, i64, i64);

struct Registry {
    read: Option<Instant>,
    stamp: Option<Stamp>,
    of: BTreeMap<u32, Whose>,
    /// Whether it lists a login screen of ostiarius's, so there are
    /// sessions here. `None` until it was read once.
    login: Option<bool>,
    /// People's own accounts, by uid, once asked for.
    accounts: BTreeMap<u32, Whose>,
    /// The uids nobody could place, each logged once.
    strays: BTreeSet<u32>,
}

impl Registry {
    const fn new() -> Registry {
        Registry { read: None, stamp: None, of: BTreeMap::new(), login: None, accounts: BTreeMap::new(), strays: BTreeSet::new() }
    }

    fn stale(&self) -> bool {
        self.read.is_none_or(|at| at.elapsed() > REGISTRY_FRESH)
    }

    /// Whether ostiarius runs sessions on this machine. A registry that was
    /// never readable says yes: a wrong no shows everybody's windows.
    fn session_layer(&mut self, path: &str) -> bool {
        if self.stale() {
            self.refresh(path);
        }
        self.login.unwrap_or(true)
    }

    /// Whom `uid` runs for: what the launch registry says, where the login
    /// and lock screen is the machine's own; else a system account, or a
    /// person's own account. Any other is unknown, and so is one listed for
    /// two people.
    fn whose(&mut self, path: &str, uid: u32) -> Whose {
        if !(PEOPLE_UID_BASE..=portcullis_peer::APP_UID_TOP).contains(&uid) {
            return Whose::System;
        }
        if !self.of.contains_key(&uid) || self.stale() {
            self.refresh(path);
        }
        if let Some(w) = self.of.get(&uid) {
            return w.clone();
        }
        let w = if uid < portcullis_peer::APP_UID_BASE {
            self.accounts.entry(uid).or_insert_with(|| portcullis_peer::username(uid).map_or(Whose::Unknown, Whose::Person)).clone()
        } else {
            Whose::Unknown
        };
        if w == Whose::Unknown && self.strays.insert(uid) {
            log::error!("frescod: uid {uid} is in {path} for nobody, or for two people: its windows stay off the screen");
        }
        w
    }

    fn refresh(&mut self, path: &str) {
        use std::os::unix::fs::MetadataExt;
        self.read = Some(Instant::now());
        let stamp = std::fs::metadata(path).ok().map(|m| (m.ino(), m.len(), m.mtime(), m.mtime_nsec()));
        if stamp.is_some() && stamp == self.stamp {
            return;
        }
        match portcullis_peer::AppRegistry::load(path) {
            Ok(r) => {
                let login = |uid, user: &str| user == LOCK_APP.0 && r.is_session(uid);
                self.of = r.people().map(|(uid, user)| (uid, if login(uid, user) { Whose::System } else { Whose::Person(user.into()) })).collect();
                self.login = Some(r.uid_for_session(LOCK_APP.0, LOCK_APP.1).is_some());
                self.strays.retain(|uid| !self.of.contains_key(uid));
                self.stamp = stamp;
            }
            // What was known stays: forgetting it would show everybody's windows.
            Err(e) => log::error!("frescod: {path}: {e}; windows go by what it said before"),
        }
    }
}

/// Whether the screen was locked when last read (input routing).
pub fn locked() -> bool {
    LOCKED.load(Ordering::Relaxed)
}

pub fn seat_path() -> String {
    std::env::var("FRESCOD_SEAT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| portcullis_peer::seat::ACTIVE_SESSION.to_string())
}

/// Follow the lock files on a thread: on a change, apply it to the
/// compositor and the input routing at once and redraw, so a lock takes
/// effect immediately even on a screen that is not otherwise redrawn.
/// `notifiers` says whose notifications the seat file puts on screen
/// (`notify::shown`); a hand-over of the seat is applied the same way.
pub fn watch(comp: std::sync::Arc<Mutex<fresco_scene_server::window::Compositor>>, redraw: crate::redraw::Redraw, notifiers: fn(&str) -> Vec<u32>) {
    let _ = std::thread::Builder::new().name("frescod-lock".into()).spawn(move || {
        let mut last: Option<Vec<u32>> = None;
        let mut shown: Option<Vec<u32>> = None;
        let mut seated: Option<Option<Option<String>>> = None;
        #[cfg(any(target_os = "freebsd", target_os = "macos"))]
        let mut watcher: Option<portcullis_peer::seat::SeatWatch> = None;
        loop {
            let seat = seat_path();
            #[cfg(any(target_os = "freebsd", target_os = "macos"))]
            match watcher.as_mut() {
                Some(w) => w.refresh(),
                None => watcher = portcullis_peer::seat::SeatWatch::new(&seat).ok(),
            }
            let v = read(&seat, crate::activation::sheet_uids());
            // Every frame asks again; this one makes a hand-over redraw.
            let s = seat_of(&seat);
            let p = s.as_ref().map(|s| s.person.clone());
            if seated.as_ref() != Some(&p) {
                comp.lock().unwrap().set_seat(s);
                seated = Some(p);
                redraw.wake();
            }
            let n = notifiers(&seat);
            if shown.as_ref() != Some(&n) {
                comp.lock().unwrap().set_notifiers(n.clone());
                shown = Some(n);
                redraw.wake();
            }
            if v != last {
                // Routing first: from here no input reaches a session window or the WM.
                LOCKED.store(v.is_some(), Ordering::Relaxed);
                comp.lock().unwrap().set_lock(v.clone());
                eprintln!("frescod: screen {}", if v.is_some() { "locked" } else { "unlocked" });
                last = v;
                redraw.wake();
            }
            #[cfg(any(target_os = "freebsd", target_os = "macos"))]
            {
                if let Some(ref mut w) = watcher {
                    if w.wait(None).is_err() {
                        watcher = None;
                    }
                } else {
                    std::thread::sleep(MISSING_DIR_RETRY);
                }
            }
            #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
            std::thread::sleep(POLL);
        }
    });
}

/// The uids shown while locked, or `None` when the session is not locked.
/// Read at most every [`POLL`].
pub fn current() -> Option<Vec<u32>> {
    static LAST: Mutex<Option<(Instant, Option<Vec<u32>>)>> = Mutex::new(None);
    let mut g = LAST.lock().unwrap();
    if let Some((at, v)) = g.as_ref() {
        if at.elapsed() < POLL {
            return v.clone();
        }
    }
    let v = read(&seat_path(), crate::activation::sheet_uids());
    LOCKED.store(v.is_some(), Ordering::Relaxed);
    *g = Some((Instant::now(), v.clone()));
    v
}

/// [`current`] against the seat file at `seat`, unpolled (tests).
pub fn read(seat: &str, sheet_uids: &[u32]) -> Option<Vec<u32>> {
    read_with(seat, &registry_path(), sheet_uids)
}

fn read_with(seat: &str, registry: &str, sheet_uids: &[u32]) -> Option<Vec<u32>> {
    if !portcullis_peer::seat::is_locked_at(seat) {
        return None;
    }
    let reg = portcullis_peer::AppRegistry::load(registry).unwrap_or_default();
    let mut uids: Vec<u32> = sheet_uids.to_vec();
    match reg.uid_for_session(LOCK_APP.0, LOCK_APP.1) {
        Some(uid) => uids.push(uid),
        // The screen stays blank then, so say why.
        None => log::error!("frescod: locked, but {registry} names no uid for the lock screen"),
    }
    Some(uids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_screen_is_the_session_component_not_an_app_of_its_name() {
        let d = std::env::temp_dir().join(format!("frescod-lock-reg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (seat, reg) = (d.join("active-session"), d.join("app-registry"));
        let (seat, reg) = (seat.to_str().unwrap(), reg.to_str().unwrap());
        portcullis_peer::seat::set_active_at(seat, "alice").unwrap();
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(seat), Some("alice")).unwrap();
        portcullis_peer::register(reg, 50007, LOCK_APP.0, LOCK_APP.1).unwrap();
        assert_eq!(read_with(seat, reg, &[65030]), Some(vec![65030]), "an app of its name is not shown");
        portcullis_peer::register_session(reg, 50000, LOCK_APP.0, LOCK_APP.1).unwrap();
        assert_eq!(read_with(seat, reg, &[65030]), Some(vec![65030, 50000]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_seat_file_says_whose_windows_are_shown() {
        let d = std::env::temp_dir().join(format!("frescod-seat-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (seat, reg) = (d.join("active-session"), d.join("app-registry"));
        let (seat, reg) = (seat.to_str().unwrap(), reg.to_str().unwrap());
        let who = |r: &mut Registry| seat_with(seat, reg, r).map(|s| s.person);
        let mut r = Registry::new();
        assert_eq!(who(&mut r), None, "no session layer");
        portcullis_peer::seat::set_active_at(seat, "").unwrap();
        assert_eq!(who(&mut r), Some(None), "the login screen");
        portcullis_peer::seat::set_active_at(seat, "ana").unwrap();
        assert_eq!(who(&mut r), Some(Some("ana".into())));

        let ana = || Whose::Person("ana".into());
        let ben = || Whose::Person("ben".into());
        portcullis_peer::register_session(reg, 50000, LOCK_APP.0, LOCK_APP.1).unwrap();
        portcullis_peer::register(reg, 50001, "ana", "org.x.mail").unwrap();
        assert_eq!(r.whose(reg, 50001), ana());
        assert_eq!(r.whose(reg, 50000), Whose::System, "the login screen is nobody's");
        assert_eq!((r.whose(reg, 0), r.whose(reg, 65030)), (Whose::System, Whose::System));
        assert_eq!(r.whose(reg, 50002), Whose::Unknown);
        assert_eq!(r.whose(reg, 49_999), Whose::Unknown, "an account without a name");
        // An app registered just now is known at its first window.
        portcullis_peer::register(reg, 50002, "ben", "org.x.mail").unwrap();
        assert_eq!(r.whose(reg, 50002), ben());
        // Ostiarius has opened a login screen here, so a seat file that is gone is not "no rule".
        std::fs::remove_file(seat).unwrap();
        r.read = None;
        assert_eq!(who(&mut r), Some(None));
        // Listed for two people, it is neither's.
        portcullis_peer::register(reg, 50003, "ana", "org.x.mail").unwrap();
        portcullis_peer::register(reg, 50003, "ben", "org.x.mail").unwrap();
        assert_eq!(r.whose(reg, 50003), Whose::Unknown);
        // One that can't be read any more doesn't make everybody nobody.
        std::fs::remove_file(reg).unwrap();
        std::fs::create_dir(reg).unwrap();
        r.read = None;
        assert_eq!(r.whose(reg, 50002), ben());
        // One that never could be read shows nobody's windows but the system's.
        let mut r = Registry::new();
        assert_eq!((r.whose(reg, 50001), r.whose(reg, 65030)), (Whose::Unknown, Whose::System));
        assert_eq!(who(&mut r), Some(None));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_seat_lock_file_names_who_is_shown() {
        let d = std::env::temp_dir().join(format!("frescod-lock-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let seat = d.join("active-session");
        let seat_s = seat.to_str().unwrap();
        assert_eq!(read(seat_s, &[65030]), None, "no session");
        portcullis_peer::seat::set_active_at(seat_s, "alice").unwrap();
        assert_eq!(read(seat_s, &[65030]), None, "in use");
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(seat_s), Some("alice")).unwrap();
        let u = read(seat_s, &[65030]).expect("locked");
        assert!(u.contains(&65030));
        // A stale lock (another user's) does not lock this session.
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(seat_s), Some("bob")).unwrap();
        assert_eq!(read(seat_s, &[65030]), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
