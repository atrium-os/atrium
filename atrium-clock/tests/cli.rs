//! The `clock` command (clock.md §7) on the same file as the window.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_clock::cli::{run, zone};
use atrium_clock::file::Folder;
use atrium_clock::ui::{ClockView, Effect, Run};
use chrono::{DateTime, Utc};

const KOLKATA: chrono_tz::Tz = chrono_tz::Asia::Kolkata;

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn clock(f: &Folder, now: DateTime<Utc>, args: &str) -> (i32, String, String) {
    let args: Vec<String> = args.split(' ').map(str::to_string).collect();
    let mut out = Vec::new();
    let d = run(&args, f, now, KOLKATA, &mut out);
    (d.status, String::from_utf8(out).unwrap(), d.said)
}

#[test]
fn alarms_made_listed_and_changed() {
    let dir = tempfile::tempdir().unwrap();
    let f = Folder::open(dir.path()).unwrap();
    // Tuesday 22 Dec, 05:30 in Kolkata.
    let now = utc("2026-12-22T00:00:00Z");
    let (st, out, _) = clock(&f, now, "alarm add 06:30 --days mon-fri --label Gym");
    assert_eq!(st, 0);
    assert!(out.starts_with("Alarm 1 at 06:30, Weekdays; next Tue 22 Dec 06:30"), "{out}");
    let (_, out, _) = clock(&f, now, "alarms");
    assert!(out.contains("06:30") && out.contains("on") && out.contains("Gym") && out.contains("next Tue 22 Dec 06:30"), "{out}");
    assert_eq!(clock(&f, now, "alarm off 1").0, 0);
    assert!(clock(&f, now, "alarms").1.contains(" off "));
    assert_eq!(clock(&f, now, "alarm delete 1").0, 0);
    assert_eq!(clock(&f, now, "alarms").1.trim(), "No alarms");
    let (st, _, said) = clock(&f, now, "alarm delete 1");
    assert_eq!((st, said.as_str()), (1, "There's no such item"));
    assert_eq!(clock(&f, now, "alarm add 25:00").0, 1);
    assert_eq!(clock(&f, now, "alarm add 06:30 --days someday").0, 1);
    assert_eq!(clock(&f, now, "alarm add 06:30 --colour red").0, 2);
    assert_eq!(clock(&f, now, "ring now").0, 2);
}

#[test]
fn a_timer_asked_for_starts_in_the_running_clock_and_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let f = Folder::open(dir.path()).unwrap();
    let now = utc("2026-12-22T00:00:00Z");
    let (st, out, _) = clock(&f, now, "timer 25m Tea");
    assert_eq!(st, 0, "{out}");
    assert!(clock(&f, now, "timers").1.contains("Tea  25:00 (waiting for Clock)"));
    // The running Clock takes it, from when it was asked.
    let dirty = Arc::new(AtomicBool::new(true));
    let mut r = Run::new(ClockView::new((760.0, 560.0), dirty), Folder::open(dir.path()).unwrap(), KOLKATA, true, false);
    let mono = Instant::now();
    let later = now + chrono::Duration::seconds(60);
    assert!(r.tick(later, mono).is_empty());
    assert_eq!(r.timers.list.len(), 1);
    assert_eq!(r.timers.list[0].name, "Tea");
    assert!(r.book.asked.is_empty(), "taken once");
    let out = clock(&f, later, "timers").1;
    assert!(out.contains("Tea  24:00 left"), "{out}");
    let fx = r.tick(later + chrono::Duration::minutes(24), mono + Duration::from_secs(24 * 60));
    assert!(matches!(&fx[..], [Effect::RingTimer { name, .. }] if name == "Tea"), "{fx:?}");
    assert!(clock(&f, later, "timers").1.contains("Tea  done"));
    assert_eq!(clock(&f, now, "timer forever").0, 1);
    assert_eq!(clock(&f, now, "timer 200h").0, 1);
}

#[test]
fn world_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let f = Folder::open(dir.path()).unwrap();
    let now = utc("2026-12-22T12:00:00Z");
    assert_eq!(clock(&f, now, "world").1.trim(), "No cities");
    let (st, out, _) = clock(&f, now, "world tokyo");
    assert_eq!(st, 0);
    assert_eq!(out.trim(), "Tokyo: Tue 21:00");
    assert!(clock(&f, now, "world").1.contains("+3:30 h"));
    assert_eq!(clock(&f, now, "world tokyo").0, 0, "adding twice keeps one");
    assert_eq!(clock(&f, now, "world").1.lines().count(), 1);
    assert!(clock(&f, now, "time Europe/London").1.starts_with("London  Tue 22 Dec 12:00"));
    assert_eq!(zone("america").err().map(|e| e.contains("more than one")), Some(true));
    assert_eq!(clock(&f, now, "time nowhere").0, 1);
}

#[test]
fn a_timer_the_running_clock_has_no_room_for_is_posted_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let f = Folder::open(dir.path()).unwrap();
    let now = utc("2026-12-22T00:00:00Z");
    let dirty = Arc::new(AtomicBool::new(true));
    let mut r = Run::new(ClockView::new((760.0, 560.0), dirty), Folder::open(dir.path()).unwrap(), KOLKATA, true, false);
    let mono = Instant::now();
    for i in 0..atrium_clock::model::MAX_TIMERS {
        r.timers.start(&format!("t{i}"), Duration::from_secs(3600), mono).unwrap();
    }
    assert_eq!(clock(&f, now, "timer 5m Eggs").0, 0);
    r.reload();
    let fx = r.tick(now + chrono::Duration::seconds(60), mono);
    assert!(
        matches!(&fx[..], [Effect::TimerRefused { name, .. }] if name == "Eggs"),
        "the refusal reaches the person even with no window: {fx:?}"
    );
}
