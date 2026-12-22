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

/// Posts what is due. Until Praeco's alarm post (clock.md §5, K3) an alarm
/// is an urgent notice.
fn post(effects: Vec<Effect>, tz: chrono_tz::Tz) {
    let sock = praeco::client::socket();
    for e in effects {
        let (urgency, title, body) = match e {
            Effect::RingAlarm { label, due, .. } => (praeco::proto::urgency::HIGH, "Alarm".to_string(), format!("{} {label}", due.with_timezone(&tz).format("%H:%M"))),
            Effect::RingTimer { name, .. } => (praeco::proto::urgency::HIGH, "Timer done".to_string(), name),
            Effect::Missed { label, due, .. } => (praeco::proto::urgency::LOW, "Missed alarm".to_string(), format!("{} {label}", due.with_timezone(&tz).format("%a %H:%M"))),
        };
        if let Err(e) = praeco::client::post(&sock, urgency, &title, body.trim()) {
            eprintln!("atrium-clock: praecod: {e}");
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
                // No window: wait for the bar or the next due, at most 60 s.
                if let Ok(m) = bar_rx.recv_timeout(wait.max(Duration::from_millis(10))) {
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
        if stamp(&file) != seen {
            run.reload();
        }
        // The device's zone can change (Settings): look once a minute.
        if zone_checked.elapsed() >= Duration::from_secs(60) {
            run.tz = device_zone();
            zone_checked = Instant::now();
        }
        let due = run.tick(now, mono);
        seen = stamp(&file);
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
