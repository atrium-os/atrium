//! atrium-clock: Clock (docs/spec/clock.md).
//!
//! One process for as long as Clock runs: the window comes and goes, the
//! alarms and timers stay (§3). When the person allowed Clock in the
//! background it starts at sign-in with no window and puts its item in the
//! bar; Open Clock from the bar shows the window. Due alarms and timers are
//! posted to Praeco.
//!
//!   atrium-clock              # the window (and the bar item)
//!   atrium-clock --hidden     # no window until asked (a background start)

use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use atrium_clock::bar::{self, Pick};
use atrium_clock::file::Folder;
use atrium_clock::ui::{device_zone, ClockView, Effect, Run};
use chrono::Utc;
use forum_ctl::{decode, encode, read_frame, status_socket_path, write_frame, FromStatus, StatusContent, ToStatus};
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const W: u32 = 760;
const H: u32 = 560;
/// A frame while the window shows (the stopwatch's tenths need about this).
const FRAME: Duration = Duration::from_millis(50);
/// How often a Clock with no window looks for the command's edits.
const FILE_LOOK: Duration = Duration::from_secs(2);

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-clock: {msg}");
    std::process::exit(1)
}

/// The bar item: frames from forum-wm come in on a thread; the menu goes
/// out from the main loop.
struct Bar {
    out: UnixStream,
    picks: Vec<Pick>,
    last: Option<Vec<u8>>,
}

fn bar(tx: mpsc::Sender<FromStatus>, wake: Arc<AtomicBool>) -> Option<Bar> {
    let s = UnixStream::connect(status_socket_path()).map_err(|e| eprintln!("atrium-clock: no bar item: {e}")).ok()?;
    let mut inbound = s.try_clone().ok()?;
    std::thread::spawn(move || loop {
        let Ok(f) = read_frame(&mut inbound) else { return };
        let Ok(m) = decode::<FromStatus>(&f) else { return };
        if tx.send(m).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    });
    Some(Bar { out: s, picks: Vec::new(), last: None })
}

impl Bar {
    /// Sends the menu if it changed.
    fn show(&mut self, run: &Run) -> io::Result<()> {
        let (tip, entries, picks) = bar::menu(&run.book, &run.timers, Utc::now(), run.tz, Instant::now());
        self.picks = picks;
        let m = ToStatus::Set { glyph: pergola::widgets::phosphor::CLOCK, svg: None, tint: Some([0xd9, 0x7a, 0x2b]), tooltip: tip, content: StatusContent::Menu(entries) };
        let b = encode(&m).map_err(io::Error::other)?;
        if self.last.as_ref() != Some(&b) {
            write_frame(&mut self.out, &b)?;
            self.last = Some(b);
        }
        Ok(())
    }
}

/// Timer ids on Praeco's alarm socket, apart from alarm ids.
const TIMER_IDS: u32 = 0x8000_0000;

/// Where Praeco takes alarms: the jail's mount, present only with `alarms`.
fn alarm_socket() -> PathBuf {
    std::env::var_os("PRAECO_ALARM_SOCKET").filter(|p| !p.is_empty()).map(PathBuf::from).unwrap_or_else(|| praeco::alarm_desk::SOCKET.into())
}

/// An ordinary notice, for what Praeco's alarm card can't show.
fn notice(urgency: u8, title: &str, body: &str) {
    if let Err(e) = praeco::client::post(&praeco::client::socket(), urgency, title, body.trim()) {
        eprintln!("atrium-clock: praecod: {e}");
    }
}

/// Posts what is due (clock.md §5). An alarm or timer goes to Praeco's
/// alarm card, which owns Stop and Snooze; Clock only hears how it ended
/// and says so when it was missed. Without the `alarms` capability it is
/// an urgent notice; a refusal is a missed alarm, said, never silent.
fn post(effects: Vec<Effect>, tz: chrono_tz::Tz) {
    let at = move |due: chrono::DateTime<Utc>, f: &str| due.with_timezone(&tz).format(f).to_string();
    for e in effects {
        let (id, label, due, snooze_min, title) = match e {
            Effect::RingAlarm { id, label, due, snooze } => (id, label, due, snooze, "Alarm"),
            Effect::RingTimer { id, name } => (id | TIMER_IDS, name, Utc::now(), 1, "Timer done"),
            Effect::TimerRefused { name, why } => {
                notice(praeco::proto::urgency::NORMAL, &format!("Timer {name} didn't start"), &why);
                continue;
            }
            Effect::Missed { label, due, .. } => {
                notice(praeco::proto::urgency::LOW, "Missed alarm", &format!("{} {label}", at(due, "%a %H:%M")));
                continue;
            }
        };
        let Ok(due_ms) = u64::try_from(due.timestamp_millis()) else { continue };
        let ask = praeco::alarms::AlarmPost { id, due_ms, label: label.clone(), snooze_secs: u32::from(snooze_min.max(1)) * 60 };
        let unheard_label = label.clone();
        let missed = move || notice(praeco::proto::urgency::LOW, &format!("Missed: {}", title.to_lowercase()), &format!("{} {label}", at(due, "%a %H:%M")));
        match praeco::client::post_alarm(&alarm_socket(), &ask) {
            Ok(mut ringing) => {
                // How it ends: Stop says nothing; Snooze is Praeco's to
                // bring back; Missed (or Praeco gone) is said.
                std::thread::spawn(move || loop {
                    match ringing.answer(Duration::from_secs(60)) {
                        Ok(None) => continue,
                        Ok(Some(a)) => match a.answer {
                            praeco::alarms::Answer::Snooze { .. } => continue,
                            // The card shows but no sound plays: say it as
                            // loudly as an app can, and wait on.
                            praeco::alarms::Answer::Unheard => {
                                notice(praeco::proto::urgency::HIGH, title, &format!("{} {unheard_label} (the alarm's sound couldn't play)", at(due, "%H:%M")));
                                continue;
                            }
                            praeco::alarms::Answer::Stop => return,
                            praeco::alarms::Answer::Missed => return missed(),
                        },
                        Err(_) => return missed(),
                    }
                });
            }
            Err(praeco::client::AlarmRefused::NoSocket) => notice(praeco::proto::urgency::HIGH, title, &format!("{} {}", at(due, "%H:%M"), ask.label)),
            // Many timers at once can meet Praeco's rate: a timer that
            // ended is still news, so it is said as an urgent notice.
            Err(praeco::client::AlarmRefused::Status(praeco::proto::status::RATE_LIMITED)) if id & TIMER_IDS != 0 => {
                notice(praeco::proto::urgency::HIGH, title, &ask.label);
            }
            Err(praeco::client::AlarmRefused::Status(st)) => {
                eprintln!("atrium-clock: Praeco refused alarm {id} (status {st})");
                missed();
            }
        }
    }
}

/// The file's identity and age: when it changes, the command changed it.
fn stamp(p: &std::path::Path) -> Option<(u64, i64, i64, u64)> {
    std::fs::symlink_metadata(p).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.size()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut hidden = args.iter().any(|a| a == "--hidden");
    let dark = args.iter().any(|a| a == "--dark");
    let plain = std::env::var("ATRIUM_APP_DATA").is_ok_and(|v| v == "plain");
    // Set by portcullisd for an app that asks to run in the background:
    // whether this person allowed it (clock.md §3).
    let resident = std::env::var("ATRIUM_RESIDENT").is_ok_and(|v| v == "allowed");
    if hidden && !resident {
        hidden = false;
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| die("no HOME"));
    let folder = Folder::open(&home).unwrap_or_else(|e| die(format_args!("{}: {e}", home.display())));
    let file = folder.path();

    let dirty = Arc::new(AtomicBool::new(true));
    let view = ClockView::new((W as f32, H as f32), dirty.clone());
    let mut run = Run::new(view.clone(), folder, device_zone(), resident, plain);
    let mut seen = stamp(&file);

    let (bar_tx, bar_rx) = mpsc::channel();
    let mut bar = bar(bar_tx, dirty.clone());

    let mut window: Option<(Window, App<ClockView>)> = None;
    let mut want_window = !hidden;
    let mut zone_checked = Instant::now();
    loop {
        if want_window && window.is_none() {
            let mut w = Window::open(&WindowDesc::new("Clock", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
            let mut app = App::new_with_flag(view.clone(), dirty.clone());
            if dark {
                w.follow_appearance(false);
                app.set_theme(pergola::theme::Semantic::DARK);
            }
            view.size.set((w.width, w.height));
            window = Some((w, app));
        }

        let (now, mono) = (Utc::now(), Instant::now());
        let wait = run.wake_in(now, mono);
        match window.as_mut() {
            Some((w, app)) => {
                let keys = view.clone();
                match w.step_with(app, Some(wait.min(FRAME)), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
                    Ok(StepResult::Closed) => {
                        window = None;
                        want_window = false;
                        // Without the background, closing is quitting.
                        if !resident || bar.is_none() {
                            return;
                        }
                    }
                    Ok(_) => {
                        if view.size.get() != (w.width, w.height) {
                            view.size.set((w.width, w.height));
                        }
                    }
                    Err(e) => die(format_args!("frescod: {e}")),
                }
            }
            None => {
                // No window: wait for the bar or the next due, and look
                // at the file every 2 s (the `clock` command's edits).
                if let Ok(m) = bar_rx.recv_timeout(wait.clamp(Duration::from_millis(10), FILE_LOOK)) {
                    handle(m, &mut bar, &mut run, &mut want_window);
                }
            }
        }
        while let Ok(m) = bar_rx.try_recv() {
            handle(m, &mut bar, &mut run, &mut want_window);
        }
        if !want_window && window.is_none() && bar.is_none() {
            return;
        }

        let (now, mono) = (Utc::now(), Instant::now());
        for a in view.take_actions() {
            run.action(a, now, mono);
        }
        // Taken before the read, and kept only when the read worked: an edit
        // made after this is seen next pass, one that failed is tried again.
        let now_stamp = stamp(&file);
        if now_stamp != seen && run.reload() {
            seen = now_stamp;
        }
        // The device's zone can change (Settings): look once a minute.
        if zone_checked.elapsed() >= Duration::from_secs(60) {
            run.tz = device_zone();
            zone_checked = Instant::now();
        }
        // Clock's own writes (in tick) change the stamp too: the next pass
        // reads them back once, which is cheap and never loses the command's.
        let due = run.tick(now, mono);
        if !due.is_empty() {
            post(due, run.tz);
        }
        if let Some(b) = bar.as_mut() {
            if b.show(&run).is_err() {
                bar = None;
            }
        }
    }
}

fn handle(m: FromStatus, bar: &mut Option<Bar>, run: &mut Run, want_window: &mut bool) {
    match m {
        FromStatus::Picked { index } => {
            let pick = bar.as_ref().and_then(|b| b.picks.get(index as usize).copied()).unwrap_or(Pick::Nothing);
            match pick {
                Pick::Open => *want_window = true,
                Pick::Toggle(id) => run.action(atrium_clock::ui::Action::Toggle(id), Utc::now(), Instant::now()),
                Pick::Quit => std::process::exit(0),
                Pick::Nothing => {}
            }
        }
        FromStatus::Denied { message } => {
            eprintln!("atrium-clock: no bar item: {message}");
            *bar = None;
        }
        _ => {}
    }
}
