//! Clock's bar item (clock.md §3): the next alarm as the tooltip, and a
//! menu with Open Clock, the next three alarms to switch on or off, the
//! running timers, and Quit. The menu's entries go by index, so the menu
//! and what each index means are made together.

use std::time::Instant;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use forum_ctl::StatusEntry;

use crate::model::{hms, Book, TimerState, Timers};
use crate::ui::{day_time, in_words};

/// What a menu entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Open,
    Toggle(u32),
    Quit,
    Nothing,
}

/// The tooltip, the menu, and what each entry does.
pub fn menu(book: &Book, timers: &Timers, now: DateTime<Utc>, tz: Tz, mono: Instant) -> (String, Vec<StatusEntry>, Vec<Pick>) {
    let tip = match book.next(now, tz) {
        Some((_, t)) => format!("Next alarm {}, in {}", day_time(t, tz), in_words(t - now)),
        None => "Clock: no alarm on".into(),
    };
    let mut entries = vec![StatusEntry::Action { label: "Open Clock".into(), enabled: true }];
    let mut picks = vec![Pick::Open];
    let sep = |e: &mut Vec<StatusEntry>, p: &mut Vec<Pick>| {
        e.push(StatusEntry::Separator);
        p.push(Pick::Nothing);
    };
    // The three alarms that come next, then any that are off, up to three.
    let mut alarms: Vec<_> = book.alarms.iter().map(|a| (a.next_after(now, tz), a)).collect();
    alarms.sort_by_key(|(t, a)| (t.is_none(), *t, a.hour, a.minute));
    if !alarms.is_empty() {
        sep(&mut entries, &mut picks);
    }
    for (_, a) in alarms.iter().take(3) {
        let label = if a.label.is_empty() { String::new() } else { format!(" {}", a.label) };
        entries.push(StatusEntry::Check { label: format!("{:02}:{:02} {}{label}", a.hour, a.minute, a.days.words()), on: a.on, enabled: true });
        picks.push(Pick::Toggle(a.id));
    }
    let running: Vec<_> = timers.list.iter().filter(|t| !matches!(t.state, TimerState::Done)).collect();
    if !running.is_empty() {
        sep(&mut entries, &mut picks);
    }
    for t in running.iter().take(4) {
        let what = if t.name.is_empty() { "Timer".to_string() } else { t.name.clone() };
        let paused = if matches!(t.state, TimerState::Paused { .. }) { ", paused" } else { "" };
        entries.push(StatusEntry::Action { label: format!("{what}: {} left{paused}", hms(t.left(mono), false)), enabled: false });
        picks.push(Pick::Nothing);
    }
    sep(&mut entries, &mut picks);
    entries.push(StatusEntry::Action { label: "Quit Clock".into(), enabled: true });
    picks.push(Pick::Quit);
    (tip, entries, picks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Days;
    use std::time::Duration;

    #[test]
    fn entries_and_picks_line_up() {
        let now = DateTime::parse_from_rfc3339("2026-12-22T05:00:00Z").unwrap().with_timezone(&Utc);
        let tz = chrono_tz::Asia::Kolkata;
        let mut b = Book::default();
        let late = b.add_alarm(22, 0, Days::EVERY, "", now, tz).unwrap();
        let soon = b.add_alarm(11, 0, Days::EVERY, "stand up", now, tz).unwrap();
        let off = b.add_alarm(9, 0, Days::EVERY, "", now, tz).unwrap();
        b.set_on(off, false, now, tz).unwrap();
        b.add_alarm(12, 0, Days::EVERY, "", now, tz).unwrap();
        let mono = Instant::now();
        let mut ts = Timers::default();
        ts.start("tea", Duration::from_secs(240), mono).unwrap();
        let (tip, e, p) = menu(&b, &ts, now, tz, mono);
        assert_eq!(tip, "Next alarm Tue 11:00, in 30 min");
        assert_eq!(e.len(), p.len());
        assert_eq!(p[0], Pick::Open);
        assert_eq!(&p[2..5], &[Pick::Toggle(soon), Pick::Toggle(4), Pick::Toggle(late)], "the next three, soonest first; the one off waits");
        assert!(matches!(&e[2], StatusEntry::Check { label, on: true, .. } if label == "11:00 Every day stand up"));
        assert!(matches!(&e[6], StatusEntry::Action { label, enabled: false } if label == "tea: 4:00 left"));
        assert_eq!(*p.last().unwrap(), Pick::Quit);
    }
}
