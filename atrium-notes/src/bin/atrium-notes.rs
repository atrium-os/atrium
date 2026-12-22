//! atrium-notes: Notes (docs/spec/notes.md).
//!
//! Notes live in the app's own data, `$HOME/notes` in its jail (the
//! persona's overlay), as one Markdown file each. The window never waits
//! on the disk: saves go to a worker thread, in order, and closing the
//! window waits for the last one.
//!
//!   atrium-notes            # the app
//!   atrium-notes --dark

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atrium_notes::store::Store;
use atrium_notes::ui::{Effect, Msg, NotesView, Run};
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 640;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-notes: {msg}");
    std::process::exit(1)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The notes' folder: `$HOME/notes`, `$HOME` being the app's own data.
fn folder() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h).join("notes"),
        _ => die("no HOME: Notes has nowhere to keep notes"),
    }
}

/// Runs saves in the order asked, and answers each.
fn worker(store: Arc<Mutex<Store>>, rx: mpsc::Receiver<Effect>, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    for e in rx {
        let Effect::Save { id, text, version } = e;
        let got = store.lock().unwrap_or_else(|e| e.into_inner()).write(&id, &text, now_secs());
        if tx.send(Msg::Saved { id, version, got }).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");
    let plain = std::env::var("ATRIUM_APP_DATA").is_ok_and(|v| v == "plain");
    let store = Store::open(&folder(), now_secs()).unwrap_or_else(|e| die(format_args!("notes: {e}")));
    let store = Arc::new(Mutex::new(store));

    let mut window = Window::open(&WindowDesc::new("Notes", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let view = NotesView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run = Run::new(view.clone(), store.clone(), plain);

    let (save_tx, save_rx) = mpsc::channel::<Effect>();
    let (done_tx, done_rx) = mpsc::channel::<Msg>();
    let saver = {
        let (store, wake) = (store.clone(), dirty.clone());
        std::thread::spawn(move || worker(store, save_rx, done_tx, wake))
    };

    loop {
        let keys = view.clone();
        let mut effects = Vec::new();
        let closed = match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => true,
            Ok(_) => false,
            Err(e) => {
                eprintln!("atrium-notes: frescod: {e}");
                true
            }
        };
        let size = (window.width, window.height);
        if view.size.get() != size {
            view.size.set(size);
        }
        for a in view.take_actions() {
            effects.extend(run.action(a));
        }
        effects.extend(run.tick(Instant::now()));
        while let Ok(m) = done_rx.try_recv() {
            run.msg(m);
        }
        if closed {
            // The last words are saved before Notes goes.
            effects.extend(run.flush());
        }
        for e in effects {
            if save_tx.send(e).is_err() {
                die("the saving thread stopped");
            }
        }
        if closed {
            drop(save_tx);
            let _ = saver.join();
            return;
        }
    }
}
