//! The lock screen, frescod's side (docs/spec/lock-screen.md §3).
//!
//! ostiarius owns the lock: it writes the seat's lock file, naming the
//! user, beside the active-session file in its socket dir, which frescod's
//! jail has read-only through /atrium/sockets. While that file names the
//! active user, only the lock screen's windows (vestibulum's uid, from the
//! launch registry) and Sigillum's sheets are composed or get input; the
//! WM's background is not drawn and the WM hears no input. frescod reads
//! the files itself: no client can tell it the screen is unlocked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often `current()` caches lock state, and fallback poll interval on
/// platforms without `kqueue`.
const POLL: Duration = Duration::from_millis(100);
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
const MISSING_DIR_RETRY: Duration = Duration::from_secs(1);

/// The lock screen's app: a session component ostiarius launches, owned by
/// `_login`. An ordinary app of that name is not it.
const LOCK_APP: (&str, &str) = ("_login", "org.atrium.vestibulum");

static LOCKED: AtomicBool = AtomicBool::new(false);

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
    let registry = std::env::var("FRESCOD_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
    read_with(seat, &registry, sheet_uids)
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
