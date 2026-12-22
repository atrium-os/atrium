//! Clock's window headless (clock.md §4): the alarm editor, timers, the
//! stopwatch's keys, the world clock, ringing, and the command's edits.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_clock::file::Folder;
use atrium_clock::model::Days;
use atrium_clock::ui::{Action, ClockView, Effect, Run};
use chrono::{DateTime, Utc};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::node::Node;
use pergola::App;

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}
const KOLKATA: chrono_tz::Tz = chrono_tz::Asia::Kolkata;

struct Rig {
    dir: tempfile::TempDir,
    view: ClockView,
    app: App<ClockView>,
    run: Run,
    now: DateTime<Utc>,
    mono: Instant,
}

impl Rig {
    fn new(resident: bool) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let dirty = Arc::new(AtomicBool::new(true));
        let view = ClockView::new((760.0, 560.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let run = Run::new(view.clone(), Folder::open(dir.path()).unwrap(), KOLKATA, resident, false);
        let mut r = Rig { dir, view, app, run, now: utc("2026-12-22T00:00:00Z"), mono: Instant::now() };
        r.frame();
        r
    }
    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.run.action(a, self.now, self.mono);
        }
        self.run.settle(self.now, self.mono);
        self.app.tick();
    }
    fn act(&mut self, a: Action) {
        self.run.action(a, self.now, self.mono);
        self.frame();
    }
    fn at(&mut self, now: &str, secs: u64) -> Vec<Effect> {
        self.now = utc(now);
        let e = self.run.tick(self.now, self.mono + Duration::from_secs(secs));
        self.frame();
        e
    }
    fn says(&self, words: &str) -> bool {
        self.app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains(words)))
            || self.view.shown.read(|s| s.status.contains(words))
    }
    fn rows(&self) -> Vec<(String, String)> {
        self.view.shown.read(|s| s.rows.iter().map(|r| (r.big.clone(), r.small.clone())).collect())
    }
    fn key(&mut self, chars: &str) {
        let ev = Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: chars.into() };
        assert!(self.view.key(&ev), "{chars:?} taken");
        self.frame();
    }
}

#[test]
fn an_alarm_made_in_the_editor_rings_once() {
    let mut r = Rig::new(true);
    assert!(r.says("No alarm on"));
    r.act(Action::New);
    assert!(r.view.shown.read(|s| s.editing == Some(0)));
    r.view.time.update(|t| t.set_text("6:30"));
    r.view.days.update(|t| t.set_text("mon-fri"));
    r.view.label.update(|t| t.set_text("gym\u{202e}"));
    r.act(Action::SaveAlarm);
    assert_eq!(r.rows(), vec![("06:30".to_string(), "Weekdays · gym · in 1 h".to_string())]);
    assert!(r.says("Next alarm Tue 06:30, in 1 h"));
    // Written to the file before anything rings.
    let on_disk = std::fs::read_to_string(r.dir.path().join("clock.toml")).unwrap();
    assert!(on_disk.contains("hour = 6"));
    assert!(r.at("2026-12-22T00:29:59Z", 1).is_empty());
    let e = r.at("2026-12-22T01:00:05Z", 2);
    assert!(matches!(&e[..], [Effect::RingAlarm { label, .. }] if label == "gym"), "{e:?}");
    assert!(r.at("2026-12-22T01:00:30Z", 3).is_empty(), "once");
    assert!(r.says("Next alarm Wed 06:30"));
}

#[test]
fn bad_input_is_said_and_editing_changes_and_deletes() {
    let mut r = Rig::new(true);
    r.act(Action::New);
    r.view.time.update(|t| t.set_text("25:00"));
    r.act(Action::SaveAlarm);
    assert!(r.says("That isn't a time of day"));
    r.view.time.update(|t| t.set_text("07:15"));
    r.view.days.update(|t| t.set_text("someday"));
    r.act(Action::SaveAlarm);
    assert!(r.says("Days are like mon-fri"));
    r.view.days.update(|t| t.set_text("once"));
    r.act(Action::SaveAlarm);
    assert_eq!(r.rows()[0].1, "Once · in 1 h 45 min");
    let id = r.run.book.alarms[0].id;
    r.act(Action::Toggle(id));
    assert_eq!(r.rows()[0].1, "Once");
    assert!(r.says("No alarm on"));
    r.act(Action::EditAlarm(id));
    assert_eq!(r.view.time.read(|t| t.text().to_string()), "07:15");
    r.view.time.update(|t| t.set_text("08:00"));
    r.act(Action::SaveAlarm);
    assert_eq!(r.rows()[0], ("08:00".to_string(), "Once · in 2 h 30 min".to_string()), "saved and on again");
    r.act(Action::EditAlarm(id));
    r.act(Action::DeleteAlarm);
    assert!(r.rows().is_empty());
}

#[test]
fn timers_and_the_stopwatch_keys() {
    let mut r = Rig::new(true);
    r.act(Action::Tab(1));
    r.view.length.update(|t| t.set_text("3m"));
    r.act(Action::StartTimer);
    assert_eq!(r.rows()[0].0, "3:00");
    assert_eq!(r.view.shown.read(|s| s.recent.clone()), vec![180]);
    r.view.length.update(|t| t.set_text("soon"));
    r.act(Action::StartTimer);
    assert!(r.says("A length is like 25m"));
    let e = r.at("2026-12-22T00:03:00Z", 180);
    assert!(matches!(&e[..], [Effect::RingTimer { .. }]), "{e:?}");
    assert!(r.rows()[0].1.ends_with("done"));
    // The stopwatch: Space starts and stops, L laps.
    r.act(Action::Tab(2));
    r.key(" ");
    assert!(r.view.shown.read(|s| s.running));
    r.mono += Duration::from_secs(5);
    r.key("l");
    r.mono += Duration::from_secs(2);
    r.key("L");
    r.key(" ");
    assert_eq!(r.view.shown.read(|s| s.watch.clone()), "0:07.0");
    assert_eq!(r.rows(), vec![("0:02.0".to_string(), "Lap 2 · fastest".to_string()), ("0:05.0".to_string(), "Lap 1 · slowest".to_string())]);
    // A held key doesn't start and stop over and over.
    let held = Event::Key { kind: KeyEventKind::Repeat, key: Key::Char, modifiers: Modifiers::default(), chars: " ".into() };
    assert!(!r.view.key(&held));
}

#[test]
fn the_world_clock() {
    let mut r = Rig::new(true);
    r.act(Action::Tab(3));
    r.view.search.update(|t| t.set_text("new york"));
    r.frame();
    let found = r.view.shown.read(|s| s.found.clone());
    assert_eq!(found[0].0, "America/New_York");
    r.act(Action::AddCity(found[0].0.clone()));
    assert_eq!(r.rows(), vec![("19:00".to_string(), "New York · Mon · −10:30 h".to_string())]);
    r.act(Action::RemoveCity("America/New_York".into()));
    assert!(r.rows().is_empty());
}

#[test]
fn the_command_edits_and_the_window_follows() {
    let mut r = Rig::new(false);
    assert!(r.says("Alarms ring only while this window is open"));
    // The command, as another process, under the same lock.
    let other = Folder::open(r.dir.path()).unwrap();
    other.edit(|b| b.add_alarm(9, 0, Days::EVERY, "from the console", utc("2026-12-22T00:00:00Z"), KOLKATA).map_err(|e| std::io::Error::other(e.words()))).unwrap();
    r.run.reload();
    r.frame();
    assert_eq!(r.rows()[0].1, "Every day · from the console · in 3 h 30 min");
    // Missed while away: said once, quietly.
    other.edit(|b| {
        b.seen_until = Some(utc("2026-12-22T00:00:00Z").timestamp());
        Ok::<(), std::io::Error>(())
    }).unwrap();
    r.run.reload();
    let e = r.at("2026-12-22T05:00:00Z", 1);
    assert!(matches!(&e[..], [Effect::Missed { .. }]), "{e:?}");
}

#[test]
fn an_alarm_rings_even_when_the_file_cannot_be_written() {
    let mut r = Rig::new(true);
    r.act(Action::New);
    r.view.time.update(|t| t.set_text("6:30"));
    r.act(Action::SaveAlarm);
    r.at("2026-12-22T00:30:00Z", 1);
    // The file goes bad under Clock: edits refuse.
    std::fs::write(r.dir.path().join("clock.toml"), "not = [ toml").unwrap();
    let e = r.at("2026-12-22T01:00:02Z", 2);
    assert!(matches!(&e[..], [Effect::RingAlarm { .. }]), "{e:?}");
    assert!(r.says("Clock couldn't save its alarms"));
    assert!(r.at("2026-12-22T01:00:30Z", 3).is_empty(), "once");
}
