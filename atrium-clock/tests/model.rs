//! Clock's model (clock.md §5): alarms across daylight saving, wall-clock
//! jumps, absences; timers and the stopwatch.

use std::time::{Duration, Instant};

use atrium_clock::model::*;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}
const LONDON: Tz = chrono_tz::Europe::London;
const NY: Tz = chrono_tz::America::New_York;
const KOLKATA: Tz = chrono_tz::Asia::Kolkata;

#[test]
fn skipped_hour_rings_as_the_new_time_starts_and_repeated_hour_once() {
    // London 2026-03-29: 01:00 GMT jumps to 02:00 BST; 01:30 doesn't exist.
    let t = local_instant(LONDON, NaiveDate::from_ymd_opt(2026, 3, 29).unwrap(), 1, 30).unwrap();
    assert_eq!(t, utc("2026-03-29T01:00:00Z"));
    // New York 2026-11-01: 01:30 happens twice; the first one.
    let t = local_instant(NY, NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(), 1, 30).unwrap();
    assert_eq!(t, utc("2026-11-01T05:30:00Z"));
    let mut b = Book::default();
    let id = b.add_alarm(1, 30, Days::EVERY, "x", utc("2026-10-01T00:00:00Z"), NY).unwrap();
    b.seen_until = Some(utc("2026-11-01T05:00:00Z").timestamp());
    assert_eq!(b.check(utc("2026-11-01T05:31:00Z"), NY), vec![Fired::Ring { id, due: utc("2026-11-01T05:30:00Z") }]);
    // The second 01:30 (06:30 UTC) doesn't ring again.
    assert!(b.check(utc("2026-11-01T06:31:00Z"), NY).is_empty());
    assert_eq!(b.next(utc("2026-11-01T06:31:00Z"), NY).unwrap().1, utc("2026-11-02T06:30:00Z"));
}

#[test]
fn half_hour_zone_and_the_date_line() {
    let mut b = Book::default();
    b.add_alarm(6, 30, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON).unwrap();
    assert_eq!(b.next(utc("2026-12-22T00:00:00Z"), KOLKATA).unwrap().1, utc("2026-12-22T01:00:00Z"));
    // The same alarm after moving to Kiritimati (UTC+14): its own 06:30.
    let kiri: Tz = "Pacific/Kiritimati".parse().unwrap();
    assert_eq!(b.next(utc("2026-12-22T00:00:00Z"), kiri).unwrap().1, utc("2026-12-22T16:30:00Z"));
    assert_eq!(offset_words(utc("2026-12-22T00:00:00Z"), LONDON, KOLKATA), "+5:30 h");
    assert_eq!(offset_words(utc("2026-12-22T00:00:00Z"), KOLKATA, NY), "−10:30 h");
}

#[test]
fn weekdays_once_and_snooze() {
    let mut b = Book::default();
    // 2026-12-25 is a Friday.
    let wk = b.add_alarm(7, 0, Days::WEEKDAYS, "work", utc("2026-12-01T00:00:00Z"), LONDON).unwrap();
    assert_eq!(b.next(utc("2026-12-25T08:00:00Z"), LONDON), Some((wk, utc("2026-12-28T07:00:00Z"))), "Monday next");
    let once = b.add_alarm(7, 30, Days(0), "once", utc("2026-12-28T07:00:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-12-28T07:20:00Z").timestamp());
    let f = b.check(utc("2026-12-28T07:31:00Z"), LONDON);
    assert_eq!(f, vec![Fired::Ring { id: once, due: utc("2026-12-28T07:30:00Z") }]);
    assert!(!b.alarm_mut(once).unwrap().on, "a once alarm turns off after ringing");
    // Snooze the weekday one: rings again 10 min later, then not again that day.
    b.seen_until = Some(utc("2026-12-29T06:59:00Z").timestamp());
    assert_eq!(b.check(utc("2026-12-29T07:00:05Z"), LONDON).len(), 1);
    b.snooze(wk, utc("2026-12-29T07:00:05Z")).unwrap();
    assert!(b.check(utc("2026-12-29T07:05:00Z"), LONDON).is_empty());
    assert_eq!(b.check(utc("2026-12-29T07:10:06Z"), LONDON), vec![Fired::Ring { id: wk, due: utc("2026-12-29T07:10:05Z") }]);
    assert!(b.check(utc("2026-12-29T23:00:00Z"), LONDON).is_empty());
}

#[test]
fn wall_clock_jumps_and_absences() {
    let mut b = Book::default();
    let id = b.add_alarm(6, 30, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-12-22T06:00:00Z").timestamp());
    assert_eq!(b.check(utc("2026-12-22T06:30:10Z"), LONDON).len(), 1);
    // The clock is set back an hour: no second ring at 06:30 that date.
    assert!(b.check(utc("2026-12-22T05:45:00Z"), LONDON).is_empty());
    assert!(b.check(utc("2026-12-22T06:31:00Z"), LONDON).is_empty());
    // Forward 2 h during a wait (or asleep): missed, silently, once.
    b.seen_until = Some(utc("2026-12-23T06:00:00Z").timestamp());
    assert_eq!(b.check(utc("2026-12-23T08:00:00Z"), LONDON), vec![Fired::Missed { id, due: utc("2026-12-23T06:30:00Z") }]);
    assert!(b.check(utc("2026-12-23T08:01:00Z"), LONDON).is_empty());
    // Away three days: one missed, not three.
    let f = b.check(utc("2026-12-26T09:00:00Z"), LONDON);
    assert_eq!(f.len(), 1);
    // Due 4 minutes ago after a restart: still rings.
    b.seen_until = Some(utc("2026-12-27T06:00:00Z").timestamp());
    assert!(matches!(b.check(utc("2026-12-27T06:34:00Z"), LONDON)[..], [Fired::Ring { .. }]));
}

#[test]
fn bounds_and_parsing() {
    let mut b = Book::default();
    assert_eq!(b.add_alarm(24, 0, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON), Err(Refused::BadTime));
    for _ in 0..MAX_ALARMS {
        b.add_alarm(1, 0, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON).unwrap();
    }
    assert_eq!(b.add_alarm(1, 0, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON), Err(Refused::TooMany("alarms", MAX_ALARMS)));
    assert_eq!(clean("wake\u{202e}up\x1b[31m"), "wakeup[31m");
    assert_eq!(clean(&"y".repeat(100)).len(), MAX_LABEL);
    assert_eq!(parse_time("6:30"), Some((6, 30)));
    assert_eq!(parse_time("0630"), Some((6, 30)));
    assert_eq!(parse_time("24:00"), None);
    assert_eq!(Days::parse("mon-fri"), Some(Days::WEEKDAYS));
    assert_eq!(Days::parse("sat,sun").unwrap().words(), "Weekends");
    assert_eq!(Days::parse("fri-mon"), None);
    assert_eq!(parse_length("25m"), Some(Duration::from_secs(1500)));
    assert_eq!(parse_length("1h30m"), Some(Duration::from_secs(5400)));
    assert_eq!(parse_length("1:30:00"), Some(Duration::from_secs(5400)));
    assert_eq!(parse_length("5"), Some(Duration::from_secs(300)));
    assert_eq!(parse_length("99999999999999999999h"), None);
    assert_eq!(parse_length("5x"), None);
    let mut c = Book::default();
    assert!(c.add_city("Asia/Kolkata").is_ok());
    assert_eq!(c.add_city("Mars/Olympus"), Err(Refused::NoSuch));
    assert_eq!(find_zones("new york", 5), vec![NY]);
    assert_eq!(city_name(NY), "New York");
    // A damaged file is brought within bounds.
    let mut bad = Book::default();
    bad.alarms.push(Alarm { id: 3, hour: 99, minute: 0, days: Days(0xff), label: String::new(), on: true, snooze: 7, rang_on: None, snoozed_until: None, once_at: None, armed_at: None });
    bad.alarms.push(Alarm { id: 3, hour: 5, minute: 0, days: Days(0xff), label: "\u{200f}x".into(), on: true, snooze: 7, rang_on: None, snoozed_until: None, once_at: None, armed_at: None });
    bad.alarms.push(bad.alarms[1].clone());
    bad.cities = vec!["Nowhere/At_All".into(), "Europe/London".into()];
    bad.recent = vec![0, u64::MAX, 60];
    let ok = bad.bounded();
    assert_eq!(ok.alarms.len(), 1);
    assert_eq!((ok.alarms[0].days, ok.alarms[0].snooze, ok.alarms[0].label.as_str()), (Days(0x7f), 10, "x"));
    assert_eq!(ok.cities, vec!["Europe/London"]);
    assert_eq!(ok.recent, vec![60]);
    assert!(ok.next_id > 3);
}

#[test]
fn timers_and_stopwatch_on_monotonic_time() {
    let t0 = Instant::now();
    let mut ts = Timers::default();
    let a = ts.start("tea", Duration::from_secs(180), t0).unwrap();
    let b = ts.start("", Duration::from_secs(60), t0).unwrap();
    assert_eq!(ts.start("", MAX_TIMER + Duration::from_secs(1), t0), Err(Refused::TooLong));
    assert_eq!(ts.check(t0 + Duration::from_secs(59)), Vec::<u32>::new());
    assert_eq!(ts.check(t0 + Duration::from_secs(60)), vec![b]);
    assert!(ts.check(t0 + Duration::from_secs(61)).is_empty(), "said once");
    ts.get_mut(a).unwrap().pause(t0 + Duration::from_secs(100));
    assert_eq!(ts.check(t0 + Duration::from_secs(500)), Vec::<u32>::new(), "paused doesn't end");
    ts.get_mut(a).unwrap().resume(t0 + Duration::from_secs(500));
    assert_eq!(ts.next_end(), Some(t0 + Duration::from_secs(580)));
    for _ in 0..MAX_TIMERS - 2 {
        ts.start("", Duration::from_secs(9), t0).unwrap();
    }
    assert!(ts.start("", Duration::from_secs(9), t0).is_ok(), "the done timer makes room");
    assert_eq!(ts.start("", Duration::from_secs(9), t0), Err(Refused::TooMany("timers", MAX_TIMERS)));

    let mut sw = Stopwatch::default();
    sw.start(t0);
    sw.lap(t0 + Duration::from_secs(10));
    sw.lap(t0 + Duration::from_secs(13));
    sw.stop(t0 + Duration::from_secs(20));
    assert_eq!(sw.elapsed(t0 + Duration::from_secs(99)), Duration::from_secs(20));
    assert_eq!(sw.laps, vec![Duration::from_secs(10), Duration::from_secs(3)]);
    assert_eq!(sw.marks(), Some((1, 0)));
    assert_eq!(hms(Duration::from_millis(65_400), true), "1:05.4");
    assert_eq!(hms(Duration::from_secs(3723), false), "1:02:03");
    let _ = Utc.timestamp_opt(0, 0);
}

#[test]
fn a_once_alarm_keeps_its_day_and_its_snooze() {
    let mut b = Book::default();
    // Made on Monday for "06:30": that is Tuesday's 06:30, and only that.
    let id = b.add_alarm(6, 30, Days(0), "", utc("2026-12-21T12:00:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-12-21T12:00:00Z").timestamp());
    // Clock away until Thursday 06:31: missed, not rung, and off.
    assert_eq!(b.check(utc("2026-12-24T06:31:00Z"), LONDON), vec![Fired::Missed { id, due: utc("2026-12-22T06:30:00Z") }]);
    assert!(!b.alarm_mut(id).unwrap().on);
    assert!(b.check(utc("2026-12-25T06:31:00Z"), LONDON).is_empty());
    // Turned on again: the next 06:30 from then. It rings, is snoozed, and
    // rings again after the snooze although it turned off.
    b.set_on(id, true, utc("2026-12-25T07:00:00Z"), LONDON).unwrap();
    assert_eq!(b.check(utc("2026-12-26T06:30:30Z"), LONDON), vec![Fired::Ring { id, due: utc("2026-12-26T06:30:00Z") }]);
    b.snooze(id, utc("2026-12-26T06:30:30Z")).unwrap();
    assert_eq!(b.next(utc("2026-12-26T06:31:00Z"), LONDON), Some((id, utc("2026-12-26T06:40:30Z"))));
    assert_eq!(b.check(utc("2026-12-26T06:40:31Z"), LONDON), vec![Fired::Ring { id, due: utc("2026-12-26T06:40:30Z") }]);
    assert!(b.check(utc("2026-12-27T06:31:00Z"), LONDON).is_empty());
}

#[test]
fn two_dues_in_one_window_ring_the_latest() {
    // Spring forward: from Saturday 05:00 to Sunday 06:31 holds Saturday's
    // and Sunday's 06:30 (a day's window, an hour shorter).
    let mut b = Book::default();
    let id = b.add_alarm(6, 30, Days::EVERY, "", utc("2026-03-01T00:00:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-03-28T05:00:00Z").timestamp());
    assert_eq!(
        b.check(utc("2026-03-29T05:31:00Z"), LONDON),
        vec![Fired::Missed { id, due: utc("2026-03-28T06:30:00Z") }, Fired::Ring { id, due: utc("2026-03-29T05:30:00Z") }]
    );
}

#[test]
fn changing_an_alarm_never_reopens_time_that_passed() {
    let mut b = Book::default();
    let id = b.add_alarm(6, 30, Days::EVERY, "", utc("2026-12-01T00:00:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-12-22T06:00:00Z").timestamp());
    assert_eq!(b.check(utc("2026-12-22T06:30:05Z"), LONDON).len(), 1);
    let old = b.seen_until;
    // Its label changed at 06:32; a restart then looks from an older point.
    b.alarm_mut(id).unwrap().label = "renamed".into();
    b.arm(id, utc("2026-12-22T06:32:00Z"), LONDON).unwrap();
    b.seen_until = Some(utc("2026-12-22T06:00:00Z").timestamp());
    assert!(b.check(utc("2026-12-22T06:33:00Z"), LONDON).is_empty(), "no second ring");
    b.seen_until = old;
    assert!(b.check(utc("2026-12-22T07:40:00Z"), LONDON).is_empty(), "no false missed");
    assert_eq!(b.next(utc("2026-12-22T07:40:00Z"), LONDON).unwrap().1, utc("2026-12-23T06:30:00Z"));
}
