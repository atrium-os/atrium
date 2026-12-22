//! End-to-end host integration tests for forum-shelf + praeco live reminder
//! delivery: authoritative seat handling (fail-closed), quiet hours,
//! lock-screen redaction, and persona isolation.

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{SystemTime, UNIX_EPOCH};

use forum_shelf::{
    DeliveryOutcome, LocalClock, QuietPolicy, QuietWindow, SeatState, Shelf, CALENDAR_APP_ID,
};
use praeco::proto::{status, ReminderPost};
use praeco::reminders::{Mailbox, REDACTED_REMINDER_TITLE};
use praeco::server::{serve_with_reminders, Shared};

const WORK_CAL: u32 = 6001;
const WORK_SHELF: u32 = 6002;
const PERS_CAL: u32 = 6003;
const PERS_SHELF: u32 = 6004;

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

struct Harness {
    dir: PathBuf,
    seat: PathBuf,
    lock: PathBuf,
    quiet: PathBuf,
    mailbox: Arc<Mailbox>,
    work_cal: PathBuf,
    work_shelf: PathBuf,
    pers_cal: PathBuf,
    pers_shelf: PathBuf,
}

impl Harness {
    fn new(tag: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = PathBuf::from(format!("/tmp/fs-{tag}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("registry");
        let seat = dir.join("active-session");
        let lock = praeco::seat::locked_path(&seat);
        let quiet = dir.join("quiet.conf");
        fs::write(
            &reg,
            format!(
                "{WORK_CAL} alice org.atrium.calendar persona=work\n\
                 {WORK_SHELF} alice org.atrium.forum-shelf persona=work\n\
                 {PERS_CAL} alice org.atrium.calendar\n\
                 {PERS_SHELF} alice org.atrium.forum-shelf\n"
            ),
        )
        .unwrap();

        let shared = Shared::new(Box::new(|_| None), vec![WORK_SHELF, PERS_SHELF]);
        let mailbox = Arc::new(Mailbox::with_policy(
            reg.to_str().unwrap().to_owned(),
            seat.clone(),
            Some(quiet.clone()),
        ));
        mailbox.set_clock(LocalClock::new(0, 10, 0));

        let spawn = |name: &str, uid: u32| -> PathBuf {
            let sock = dir.join(name);
            let listener = UnixListener::bind(&sock).unwrap();
            let s = shared.clone();
            let m = mailbox.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let s = s.clone();
                    let m = m.clone();
                    std::thread::spawn(move || {
                        if let Ok(conn) = aqueduct::Connection::wrap(stream) {
                            let _ = serve_with_reminders(conn, uid, s, Some(&m));
                        }
                    });
                }
            });
            sock
        };

        let work_cal = spawn("wc.sock", WORK_CAL);
        let work_shelf = spawn("ws.sock", WORK_SHELF);
        let pers_cal = spawn("pc.sock", PERS_CAL);
        let pers_shelf = spawn("ps.sock", PERS_SHELF);

        Self {
            dir,
            seat,
            lock,
            quiet,
            mailbox,
            work_cal,
            work_shelf,
            pers_cal,
            pers_shelf,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn shelf_and_praeco_fail_closed_on_missing_and_inactive_seat_and_isolate_personas() {
    let h = Harness::new("seat");
    let mut work_shelf = Shelf::for_persona("alice", Some("work".into()));
    let mut pers_shelf = Shelf::for_persona("alice", None);

    // Missing seat file fails closed at both Praeco and Shelf.
    work_shelf.refresh_seat(&h.seat);
    assert_eq!(work_shelf.seat_state, SeatState::Unavailable);
    assert!(praeco::reminders::watch(&h.work_shelf, || {}).is_err());
    let post = ReminderPost {
        due_ms: now_ms(),
        title: "Quarterly Review".into(),
        location: "Boardroom 2".into(),
        body: "Confidential slides".into(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &post).unwrap(),
        status::NOT_ALLOWED
    );

    // Other user on seat fails closed.
    fs::write(&h.seat, "bob\n").unwrap();
    work_shelf.refresh_seat(&h.seat);
    assert_eq!(work_shelf.seat_state, SeatState::OtherUser);
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &post).unwrap(),
        status::NOT_ALLOWED
    );

    // Active unlocked seat: Work shelf renders full reminder; Personal rejects it.
    fs::write(&h.seat, "alice\n").unwrap();
    work_shelf.refresh_seat(&h.seat);
    pers_shelf.refresh_seat(&h.seat);
    assert_eq!(work_shelf.seat_state, SeatState::ActiveUnlocked);

    let (tx, rx) = mpsc::channel();
    let ws = h.work_shelf.clone();
    let waiter = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = tx.send(());
        })
    });
    rx.recv().unwrap();
    let fresh = ReminderPost {
        due_ms: now_ms(),
        ..post
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &fresh).unwrap(),
        status::OK
    );
    let received = waiter.join().unwrap().unwrap().expect("live work reminder");
    assert_eq!(
        pers_shelf.posted_reminder(received.clone(), 0.0),
        DeliveryOutcome::DeniedSeatOrIdentity
    );
    assert_eq!(
        work_shelf.posted_reminder(received, 0.0),
        DeliveryOutcome::ShownUnlocked { audible: true }
    );
    let shown = work_shelf.display_toasts();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].app, CALENDAR_APP_ID);
    assert_eq!(shown[0].title, "Quarterly Review");
    assert_eq!(shown[0].body_lines, vec!["Boardroom 2", "Confidential slides"]);
    assert!(!shown[0].redacted && shown[0].audible);

    // Switching seat to another user immediately hides all visible displays.
    fs::write(&h.seat, "bob\n").unwrap();
    work_shelf.refresh_seat(&h.seat);
    assert!(work_shelf.display_toasts().is_empty());
}

#[test]
fn shelf_and_praeco_redact_on_locked_seat_and_corrupt_lock_file() {
    let h = Harness::new("lock");
    fs::write(&h.seat, "alice\n").unwrap();

    let mut work_shelf = Shelf::for_persona("alice", Some("work".into()));
    work_shelf.refresh_seat(&h.seat);

    // First reminder arrives while unlocked.
    let (tx, rx) = mpsc::channel();
    let ws = h.work_shelf.clone();
    let waiter = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = tx.send(());
        })
    });
    rx.recv().unwrap();
    let post1 = ReminderPost {
        due_ms: now_ms(),
        title: "Board Strategy".into(),
        location: "Suite 404".into(),
        body: "Secret numbers".into(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &post1).unwrap(),
        status::OK
    );
    let unlocked = waiter.join().unwrap().unwrap().expect("unlocked reminder");
    assert_eq!(
        work_shelf.posted_reminder(unlocked, 0.0),
        DeliveryOutcome::ShownUnlocked { audible: true }
    );
    assert_eq!(work_shelf.display_toasts()[0].title, "Board Strategy");

    // Lock the seat: existing visible toast is immediately redacted.
    fs::write(&h.lock, "alice\n").unwrap();
    work_shelf.refresh_seat(&h.seat);
    let redacted_one = work_shelf.display_toasts();
    assert_eq!(redacted_one.len(), 1);
    assert!(redacted_one[0].redacted && !redacted_one[0].audible);
    assert_eq!(redacted_one[0].app, CALENDAR_APP_ID);
    assert_eq!(redacted_one[0].title, "1 reminder");
    assert!(redacted_one[0].body_lines.is_empty());

    // A second reminder arriving while locked is redacted in Praeco before wire send.
    let (tx, rx) = mpsc::channel();
    let ws = h.work_shelf.clone();
    let locked_waiter = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = tx.send(());
        })
    });
    rx.recv().unwrap();
    let post2 = ReminderPost {
        due_ms: now_ms(),
        title: "Private Doctor Visit".into(),
        location: "Clinic 9".into(),
        body: "Lab results".into(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &post2).unwrap(),
        status::OK
    );
    let locked_n = locked_waiter
        .join()
        .unwrap()
        .unwrap()
        .expect("redacted wire notice");
    assert_eq!(locked_n.title, REDACTED_REMINDER_TITLE);
    assert!(locked_n.body.is_empty());
    assert!(locked_n.actions.is_empty());
    assert_eq!(
        work_shelf.posted_reminder(locked_n, 100.0),
        DeliveryOutcome::ShownRedactedLocked
    );
    let redacted_two = work_shelf.display_toasts();
    assert_eq!(redacted_two.len(), 1);
    assert_eq!(redacted_two[0].title, "2 reminders");
    assert!(redacted_two[0].body_lines.is_empty());

    // Corrupt lock file fails closed to redacted.
    fs::write(&h.lock, [0xff, 0x00]).unwrap();
    work_shelf.refresh_seat(&h.seat);
    assert_eq!(work_shelf.seat_state, SeatState::ActiveLocked);
    assert!(work_shelf.display_toasts()[0].redacted);
}

#[test]
fn shelf_and_praeco_enforce_per_persona_quiet_hours_and_preserve_silent_review() {
    let h = Harness::new("quiet");
    fs::write(&h.seat, "alice\n").unwrap();
    fs::write(&h.quiet, "persona=work 19:00-07:00\n").unwrap();
    let late = LocalClock::new(0, 21, 0);
    h.mailbox.set_clock(late);

    let mut work_shelf = Shelf::for_persona("alice", Some("work".into()));
    let mut pers_shelf = Shelf::for_persona("alice", None);
    work_shelf.refresh_seat(&h.seat);
    work_shelf.refresh_quiet(Some(&h.quiet), late);
    pers_shelf.refresh_seat(&h.seat);
    pers_shelf.refresh_quiet(Some(&h.quiet), late);

    // Work reminder suppressed during Work quiet hours.
    let quiet_post = ReminderPost {
        due_ms: now_ms(),
        title: "After-Hours Escalation".into(),
        location: "Pager".into(),
        body: String::new(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.work_cal, &quiet_post).unwrap(),
        status::QUIET
    );

    // Personal reminder still delivers normally during Work quiet hours.
    let (tx, rx) = mpsc::channel();
    let ps = h.pers_shelf.clone();
    let pers_waiter = std::thread::spawn(move || {
        praeco::reminders::watch(&ps, || {
            let _ = tx.send(());
        })
    });
    rx.recv().unwrap();
    let pers_post = ReminderPost {
        due_ms: now_ms(),
        title: "Evening Walk".into(),
        location: "Park".into(),
        body: String::new(),
    };
    assert_eq!(
        praeco::reminders::post_detail(&h.pers_cal, &pers_post).unwrap(),
        status::OK
    );
    let pers_n = pers_waiter
        .join()
        .unwrap()
        .unwrap()
        .expect("personal live reminder");
    assert_eq!(
        pers_shelf.posted_reminder(pers_n, 200.0),
        DeliveryOutcome::ShownUnlocked { audible: true }
    );
    let pers_shown = pers_shelf.display_toasts();
    assert_eq!(pers_shown.len(), 1);
    assert_eq!(pers_shown[0].title, "Evening Walk");
    assert_eq!(pers_shown[0].body_lines, vec!["Park"]);

    // Direct shelf quiet-hours suppression preserves silent review per persona.
    let mut policy = QuietPolicy::default();
    policy.set_persona(
        None,
        QuietWindow {
            dnd: true,
            ..QuietWindow::default()
        },
    );
    pers_shelf.set_quiet_policy(policy);
    let suppressed = praeco::proto::Notification {
        id: 99,
        app: CALENDAR_APP_ID.into(),
        user: "alice".into(),
        urgency: praeco::proto::urgency::NORMAL,
        title: "Quiet Personal Reminder".into(),
        body: "Keep silent".into(),
        at_ms: now_ms(),
        actions: vec![],
        uid: PERS_CAL,
        persona: None,
    };
    assert_eq!(
        pers_shelf.posted_reminder(suppressed, 300.0),
        DeliveryOutcome::SuppressedQuiet
    );
    assert_eq!(pers_shelf.silent_review_for_persona(None).len(), 1);
    assert_eq!(
        pers_shelf.silent_review_for_persona(None)[0].title,
        "Quiet Personal Reminder"
    );
    assert!(pers_shelf.silent_review_for_persona(Some("work")).is_empty());
}

#[test]
fn shelf_and_praeco_snooze_enforce_unlocked_seat_bounds_quiet_wake_and_persona_isolation() {
    use forum_shelf::{DEFAULT_SNOOZE_SECS, SnoozeOutcome};

    let h = Harness::new("snooze");
    fs::write(&h.seat, "alice\n").unwrap();

    let mut work_shelf = Shelf::for_persona("alice", Some("work".into()));
    let mut pers_shelf = Shelf::for_persona("alice", None);
    work_shelf.refresh_seat(&h.seat);
    pers_shelf.refresh_seat(&h.seat);

    // Deliver a fresh Work reminder through Praeco.
    let (tx, rx) = mpsc::channel();
    let ws = h.work_shelf.clone();
    let waiter = std::thread::spawn(move || {
        praeco::reminders::watch(&ws, || {
            let _ = tx.send(());
        })
    });
    rx.recv().unwrap();
    let post = ReminderPost {
        due_ms: now_ms(),
        title: "Design Sync".into(),
        location: "Studio C".into(),
        body: String::new(),
    };
    let (st, delivered_id) =
        praeco::reminders::post_detail_with_id(&h.work_cal, &post).unwrap();
    assert_eq!(st, status::OK);
    let received = waiter.join().unwrap().unwrap().expect("live work reminder");
    assert_eq!(received.id, delivered_id);
    assert_eq!(
        work_shelf.posted_reminder(received, 1000.0),
        DeliveryOutcome::ShownUnlocked { audible: true }
    );
    assert!(work_shelf.display_toasts()[0].can_snooze);

    // Invalid durations refused.
    assert_eq!(
        work_shelf.snooze_reminder(delivered_id, 59, 1100.0),
        SnoozeOutcome::InvalidDuration
    );
    assert_eq!(
        work_shelf.snooze_reminder(delivered_id, 86_401, 1100.0),
        SnoozeOutcome::InvalidDuration
    );

    // Locked seat: `can_snooze` is false and snooze is refused at both Shelf and Praeco.
    fs::write(&h.lock, "alice\n").unwrap();
    work_shelf.refresh_seat(&h.seat);
    assert!(!work_shelf.display_toasts()[0].can_snooze);
    assert_eq!(
        work_shelf.snooze_reminder(delivered_id, DEFAULT_SNOOZE_SECS, 1200.0),
        SnoozeOutcome::RefusedLockedOrInactive
    );
    assert_eq!(
        praeco::reminders::snooze(&h.work_shelf, delivered_id, DEFAULT_SNOOZE_SECS).unwrap(),
        status::NOT_ALLOWED
    );

    // Unlock: Personal shelf cannot snooze Work's reminder.
    fs::remove_file(&h.lock).unwrap();
    work_shelf.refresh_seat(&h.seat);
    assert_eq!(
        pers_shelf.snooze_reminder(delivered_id, DEFAULT_SNOOZE_SECS, 1300.0),
        SnoozeOutcome::NotFound
    );
    assert_eq!(
        praeco::reminders::snooze(&h.pers_shelf, delivered_id, DEFAULT_SNOOZE_SECS).unwrap(),
        status::NOT_ALLOWED
    );

    // Unlocked Work shelf snoozes cleanly; Calendar watcher receives snooze;
    // second snooze of same ID is refused (no replay).
    let (stx, srx) = mpsc::channel();
    let wc = h.work_cal.clone();
    let cal_waiter = std::thread::spawn(move || {
        praeco::reminders::watch_snooze(&wc, || {
            let _ = stx.send(());
        })
    });
    srx.recv().unwrap();
    let outcome = work_shelf.snooze_reminder(delivered_id, DEFAULT_SNOOZE_SECS, 1400.0);
    let expected_wake = 1400.0 + f64::from(DEFAULT_SNOOZE_SECS) * 1000.0;
    assert_eq!(
        outcome,
        SnoozeOutcome::Snoozed {
            wake_at_ms: expected_wake,
            quiet: false
        }
    );
    assert!(work_shelf.display_toasts().is_empty());
    assert_eq!(
        praeco::reminders::snooze(&h.work_shelf, delivered_id, DEFAULT_SNOOZE_SECS).unwrap(),
        status::OK
    );
    let ev = cal_waiter.join().unwrap().unwrap().expect("snooze event");
    assert_eq!((ev.id, ev.duration_secs), (delivered_id, DEFAULT_SNOOZE_SECS));
    assert_eq!(
        work_shelf.snooze_reminder(delivered_id, DEFAULT_SNOOZE_SECS, 1500.0),
        SnoozeOutcome::NotFound
    );

    // If quiet hours become active before wake, tick_snoozed suppresses silently
    // into Work's silent review instead of showing an intrusive toast.
    let mut qp = QuietPolicy::default();
    qp.set_persona(
        Some("work".into()),
        QuietWindow {
            dnd: true,
            ..QuietWindow::default()
        },
    );
    work_shelf.set_quiet_policy(qp);
    work_shelf.set_clock(LocalClock::new(0, 21, 0));
    let outcomes = work_shelf.tick_snoozed(expected_wake);
    assert_eq!(outcomes, vec![DeliveryOutcome::SuppressedQuiet]);
    assert!(work_shelf.display_toasts().is_empty());
    assert_eq!(work_shelf.silent_review_for_persona(Some("work")).len(), 1);
    assert!(work_shelf.silent_review_for_persona(None).is_empty());
}

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
#[test]
fn mail_reply_action_button_hit_region() {
    use forum_shelf::ShelfView;
    use pergola::geom::Point;
    use pergola::reactive::Mutable;
    use pergola::{App, Event};
    use praeco::proto::{urgency, Action, Notification};

    let mut s = Shelf::new("alice");
    s.set_seat_state(SeatState::ActiveUnlocked);
    s.posted(
        Notification {
            id: 42,
            app: "org.atrium.mail".into(),
            user: "alice".into(),
            urgency: urgency::NORMAL,
            title: "Project Lunch".into(),
            body: "From Priya\nAre we still on for lunch today?".into(),
            at_ms: 1_000,
            actions: vec![
                Action {
                    id: "archive.42".into(),
                    label: "Archive".into(),
                },
                Action {
                    id: "read.42".into(),
                    label: "Mark read".into(),
                },
                Action {
                    id: "reply.42".into(),
                    label: "Reply".into(),
                },
            ],
            uid: 65010,
            persona: None,
        },
        0.0,
    );
    let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let acted = Mutable::with_dirty(None, dirty.clone());
    let view = ShelfView {
        w: Mutable::new(fresco_protocol::NOTIFICATION_BAND_W as f32),
        shelf: Mutable::new(s),
        dismissed: Mutable::with_dirty(None, dirty.clone()),
        acted: acted.clone(),
        snoozed: Mutable::with_dirty(None, dirty.clone()),
        alarm_pressed: Mutable::with_dirty(None, dirty.clone()),
    };
    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for y in (60..=220).step_by(2) {
        for x in (10..=(fresco_protocol::NOTIFICATION_BAND_W as i32 - 10)).step_by(2) {
            let pt = Point::new(x as f32, y as f32);
            app.handle_event(Event::PointerDown { at: pt });
            app.handle_event(Event::PointerUp { at: pt });
            if let Some(p) = acted.get_cloned() {
                acted.set(None);
                if p.action == "reply.42" {
                    xs.push(x);
                    ys.push(y);
                }
            }
        }
    }
    assert!(!xs.is_empty(), "Mail Reply button not hit in ShelfView");
    let mid_x = (xs.iter().copied().min().unwrap() + xs.iter().copied().max().unwrap()) / 2;
    let mid_y = (ys.iter().copied().min().unwrap() + ys.iter().copied().max().unwrap()) / 2;
    eprintln!(
        "SHELF_MAIL_REPLY_RECT x={}..={} y={}..={} mid=({mid_x},{mid_y})",
        xs.iter().copied().min().unwrap(),
        xs.iter().copied().max().unwrap(),
        ys.iter().copied().min().unwrap(),
        ys.iter().copied().max().unwrap(),
    );
}

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
#[test]
fn alarm_card_stop_and_snooze_are_pressable() {
    use forum_shelf::{AlarmCard, AlarmPress, ShelfView};
    use pergola::geom::Point;
    use pergola::reactive::Mutable;
    use pergola::{App, Event};
    let mut s = Shelf::new("mina");
    s.set_seat_state(SeatState::ActiveUnlocked);
    s.set_alarms(vec![AlarmCard { token: 9, owner: "mina".into(), app: "org.atrium.clock".into(), label: "Gym".into(), due_ms: 0, sounding: true, can_snooze: true, persona: None }]);
    let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pressed: Mutable<Option<AlarmPress>> = Mutable::with_dirty(None, dirty.clone());
    let view = ShelfView {
        w: Mutable::new(fresco_protocol::NOTIFICATION_BAND_W as f32),
        shelf: Mutable::new(s),
        dismissed: Mutable::with_dirty(None, dirty.clone()),
        acted: Mutable::with_dirty(None, dirty.clone()),
        snoozed: Mutable::with_dirty(None, dirty.clone()),
        alarm_pressed: pressed.clone(),
    };
    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    let (mut stop, mut snooze) = (false, false);
    for y in (8..=220).step_by(3) {
        for x in (10..=(fresco_protocol::NOTIFICATION_BAND_W as i32 - 10)).step_by(3) {
            let pt = Point::new(x as f32, y as f32);
            app.handle_event(Event::PointerDown { at: pt });
            app.handle_event(Event::PointerUp { at: pt });
            if let Some(p) = pressed.get_cloned() {
                pressed.set(None);
                assert_eq!(p.token, 9);
                if p.snooze { snooze = true } else { stop = true }
            }
        }
    }
    assert!(stop && snooze, "the card has Stop and Snooze (stop {stop}, snooze {snooze})");
}
