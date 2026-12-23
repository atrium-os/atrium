//! System Monitor's window, headless: recorded Usage answers and machine
//! samples in, rows and words out, and what Quit and Force Quit send.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_monitor::ui::{Action, Effect, MonitorView, Msg, Run};
use atrium_monitor::{Column, Reading};
use atrium_sysstats::Sample;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::node::Node;
use pergola::App;
use portcullis_ipc::AppUsage;

struct Rig {
    view: MonitorView,
    app: App<MonitorView>,
    run: Run,
    effects: Vec<Effect>,
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = MonitorView::new((880.0, 620.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let run = Run::new(view.clone(), 4);
        Rig { view, app, run, effects: Vec::new() }
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.effects.extend(self.run.action(a));
        }
        self.app.tick();
    }

    fn act(&mut self, a: Action) {
        self.effects.extend(self.run.action(a));
        self.frame();
    }

    fn key(&mut self, key: Key, shift: bool, token: u8) {
        let ev = Event::Key { kind: KeyEventKind::Down, key, modifiers: Modifiers { shift, ..Modifiers::default() }, chars: String::new() };
        assert!(self.view.key(&ev, [token; 16]), "{key:?} taken");
        self.frame();
    }

    fn texts(&self) -> Vec<String> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { content, .. } => Some(content.clone()),
            _ => None,
        }).collect()
    }

    fn says(&self, words: &str) -> bool {
        self.texts().iter().any(|t| t.contains(words))
    }

    fn rows(&self) -> Vec<String> {
        self.run.table.rows.iter().map(|r| r.name.clone()).collect()
    }
}

fn app(instance: &str, name: &str, cpu_ns: Option<u64>, memory: Option<u64>) -> AppUsage {
    AppUsage {
        instance: instance.into(),
        app_id: format!("org.example.{}", name.to_lowercase()),
        name: name.into(),
        persona: (name == "Mail").then(|| "work".into()),
        running_secs: Some(3725),
        cpu_ns,
        memory_bytes: memory,
        swap_bytes: None,
        read_bytes: None,
        write_bytes: None,
        net_rx: None,
        net_tx: None,
        windowed: true,
    }
}

/// Two readings a second apart on 4 cores: Mail used half a core (12.5 %),
/// Files a quarter, Clock nothing it says.
fn two_readings(r: &mut Rig) {
    r.run.msg(Msg::Apps(Reading { at_ns: 0, apps: vec![app("a1", "Mail", Some(0), Some(300 << 20)), app("b2", "Files", Some(0), Some(40 << 20)), app("c3", "Clock", None, None)], truncated: false }));
    r.run.msg(Msg::Apps(Reading { at_ns: 1_000_000_000, apps: vec![app("a1", "Mail", Some(500_000_000), Some(300 << 20)), app("b2", "Files", Some(250_000_000), Some(40 << 20)), app("c3", "Clock", None, None)], truncated: false }));
    r.frame();
}

#[test]
fn the_apps_tab_shows_each_app_with_unknowns_as_a_dash() {
    let mut r = Rig::new();
    r.frame();
    assert!(r.says("Reading…"), "{:?}", r.texts());
    two_readings(&mut r);
    assert_eq!(r.rows(), ["Mail", "Files", "Clock"], "CPU, largest first, unknown last");
    assert!(r.says("12.5%") && r.says("6.2%"), "{:?}", r.texts());
    assert!(r.says("300.0 MB"), "{:?}", r.texts());
    assert!(r.says("work") && r.says("Personal"), "personas named");
    assert!(r.says("1 h 2 min"), "{:?}", r.texts());
    assert!(r.texts().iter().filter(|t| *t == "—").count() >= 2, "Clock's CPU and memory are unknown: {:?}", r.texts());
    assert!(r.says("3 apps"));
    r.act(Action::SortBy(Column::Name));
    assert_eq!(r.rows(), ["Clock", "Files", "Mail"]);
    assert!(r.says("App ↑"), "the heading says how it is sorted: {:?}", r.texts());
}

#[test]
fn quit_sends_the_press_and_force_quit_asks_first() {
    let mut r = Rig::new();
    two_readings(&mut r);
    r.act(Action::Quit([1; 16]));
    assert!(r.effects.is_empty(), "nothing chosen, nothing quit");

    r.key(Key::Down, false, 0);
    r.key(Key::Down, false, 0);
    assert_eq!(r.run.table.chosen().map(|c| c.name.as_str()), Some("Files"));
    // Delete is a shortcut, whose press approves nothing: it asks, and the
    // band's Enter (its own press) quits.
    r.key(Key::Delete, false, 7);
    assert!(r.effects.is_empty(), "Delete alone quits nothing");
    assert!(r.says("Quit Files (Personal)?"), "{:?}", r.texts());
    // An Enter still held from before repeats with no press: the band stays.
    let repeat = Event::Key { kind: KeyEventKind::Repeat, key: Key::Enter, modifiers: Modifiers::default(), chars: String::new() };
    r.view.key(&repeat, [0; 16]);
    r.frame();
    assert!(r.effects.is_empty(), "a repeat quits nothing");
    assert!(r.says("Quit Files (Personal)?"), "the band stays: {:?}", r.texts());
    r.key(Key::Enter, false, 8);
    assert_eq!(r.effects, vec![Effect::Quit { instance: "b2".into(), name: "Files".into(), force: false, activation: [8; 16] }], "the Enter's own press");
    r.effects.clear();
    r.act(Action::Quit([6; 16]));
    assert_eq!(r.effects, vec![Effect::Quit { instance: "b2".into(), name: "Files".into(), force: false, activation: [6; 16] }], "Quit's click at once");
    r.effects.clear();

    r.act(Action::Confirm([2; 16]));
    assert!(r.effects.is_empty(), "Force Quit never without its band");
    r.key(Key::Delete, true, 0);
    assert!(r.says("Force Quit Files (Personal)? Unsaved changes are lost."), "{:?}", r.texts());
    r.key(Key::Escape, false, 0);
    assert!(!r.says("Force Quit Files?"));
    assert!(r.effects.is_empty());

    r.act(Action::AskForce);
    r.act(Action::Confirm([9; 16]));
    assert_eq!(r.effects, vec![Effect::Quit { instance: "b2".into(), name: "Files".into(), force: true, activation: [9; 16] }], "the band's own press");
    r.effects.clear();
    r.run.msg(Msg::Quitted { name: "Files".into(), force: true, got: Ok(()) });
    r.frame();
    assert!(r.says("Force quit Files."), "{:?}", r.texts());
    r.run.msg(Msg::Quitted { name: "Mail".into(), force: false, got: Err("at most 4 quits a minute".into()) });
    r.frame();
    assert!(r.says("Mail wasn't quit: at most 4 quits a minute"), "{:?}", r.texts());
}

#[test]
fn the_band_goes_with_its_instance() {
    let mut r = Rig::new();
    two_readings(&mut r);
    r.act(Action::Select("a1".into()));
    r.act(Action::AskForce);
    assert!(r.says("Force Quit Mail (work)?"), "{:?}", r.texts());
    // Mail ended (or started again, under a new id) before the press.
    r.run.msg(Msg::Apps(Reading { at_ns: 2_000_000_000, apps: vec![app("zz", "Mail", Some(0), None)], truncated: true }));
    r.frame();
    assert!(!r.says("Force Quit Mail"));
    r.act(Action::Confirm([3; 16]));
    assert!(r.effects.is_empty(), "the new Mail was never asked about");
    assert!(r.says("more not listed"), "{:?}", r.texts());
}

#[test]
fn refused_and_the_system_tab() {
    let mut r = Rig::new();
    r.run.msg(Msg::AppsRefused("cap.usage.denied".into()));
    r.frame();
    assert!(r.says("System Monitor can't see your apps: cap.usage.denied"), "{:?}", r.texts());

    let a = Sample { cp_times: vec![0; 10], physmem: Some(8 << 30), free_bytes: Some(6 << 30), boot_secs: Some(90_000), load: Some([0.5, 0.25, 0.0]), ..Sample::default() };
    let b = Sample { cp_times: vec![30, 0, 0, 0, 10, 0, 0, 0, 0, 40], temperatures: vec![Some(51.0), None], ..a.clone() };
    r.run.msg(Msg::Machine(a));
    r.run.msg(Msg::Machine(b));
    r.act(Action::Tab(1));
    assert!(r.says("37.5%") && r.says("75.0%  51 °C"), "{:?}", r.texts());
    assert!(r.says("2.00 GB of 8.00 GB"), "{:?}", r.texts());
    assert!(r.says("1 d 1 h"), "{:?}", r.texts());
    assert!(r.says("0.50  0.25  0.00"), "{:?}", r.texts());
    assert!(r.says("CPU 37.5% · Memory 2.00 GB of 8.00 GB"), "the status bar: {:?}", r.texts());
    r.act(Action::AskForce);
    assert!(!r.says("Force Quit"), "nothing to force quit on the System tab");
}

#[test]
fn force_quit_ends_the_instance_the_band_named_even_if_the_selection_moved() {
    let mut r = Rig::new();
    two_readings(&mut r);
    r.act(Action::Select("a1".into()));
    r.act(Action::AskForce);
    // The selection moves without going through an action that closes the
    // band (a refresh re-sorts the rows under it).
    r.run.table.selected = Some("b2".into());
    r.act(Action::Confirm([4; 16]));
    assert_eq!(r.effects, vec![Effect::Quit { instance: "a1".into(), name: "Mail".into(), force: true, activation: [4; 16] }]);
}
