//! atrium-notes: Notes (docs/spec/notes.md).
//!
//! Notes live in the app's own data, `$HOME/notes` in its jail (the
//! persona's overlay), as one Markdown file each. The window never waits
//! on the disk: saves, and reading or writing a file from the picker
//! (Import, Export), go to a worker thread, in order, and closing the
//! window waits for the last one.
//!
//!   atrium-notes            # the app
//!   atrium-notes --dark

use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atrium_notes::pick::{route, Answer, Picking};
use atrium_notes::store::{check_text, Store, MAX_NOTE};
use atrium_notes::ui::{Effect, Msg, NotesView, Run, PICK_SLOT};
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{EmbedId, ParentEvent};
use pergola::embed::Embeds;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 640;
/// What Import's picker shows.
const EXTENSIONS: &[&str] = &["md", "markdown", "txt", "text"];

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

/// What the worker does.
enum Job {
    Save { id: [u8; 16], text: String, version: u64 },
    Import { name: String, file: File },
    Export { name: String, file: File, text: String },
}

/// A picked file's text: a regular file only (nothing that can hold the
/// worker), at most 1 MiB, UTF-8.
fn read_picked(f: &File) -> Result<String, String> {
    let md = f.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err("it isn't a file".into());
    }
    if md.len() > MAX_NOTE as u64 {
        return Err("it is over 1 MiB".into());
    }
    let mut b = Vec::new();
    f.take(MAX_NOTE as u64 + 1).read_to_end(&mut b).map_err(|e| e.to_string())?;
    check_text(&b).map(str::to_string).map_err(str::to_string)
}

fn write_picked(f: &File, text: &str) -> Result<(), String> {
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("the place chosen isn't a file".into());
    }
    f.write_all_at(text.as_bytes(), 0).and_then(|()| f.set_len(text.len() as u64)).and_then(|()| f.sync_all()).map_err(|e| e.to_string())
}

/// Runs the jobs in the order asked, and answers each.
fn worker(store: Arc<Mutex<Store>>, rx: mpsc::Receiver<Job>, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    for j in rx {
        let m = match j {
            Job::Save { id, text, version } => {
                let got = store.lock().unwrap_or_else(|e| e.into_inner()).write(&id, &text, now_secs());
                Msg::Saved { id, version, got }
            }
            Job::Import { name, file } => Msg::Imported { name, got: read_picked(&file) },
            Job::Export { name, file, text } => Msg::Exported { name, got: write_picked(&file, &text) },
        };
        if tx.send(m).is_err() {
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
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-notes: limend: {e:?}; Export and Import need the system picker");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let view = NotesView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run = Run::new(view.clone(), store.clone(), plain);

    let (save_tx, save_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel::<Msg>();
    let saver = {
        let (store, wake) = (store.clone(), dirty.clone());
        std::thread::spawn(move || worker(store, save_rx, done_tx, wake))
    };

    let mut picking: Option<(EmbedId, Picking)> = None;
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
            effects.extend(run.msg(m));
        }
        if let Some(em) = &embeds {
            picked(em, &mut picking, &view, &mut run, &save_tx);
        }
        if closed {
            // The last words are saved before Notes goes.
            effects.extend(run.flush());
        }
        for e in effects {
            let job = match e {
                Effect::Save { id, text, version } => Job::Save { id, text, version },
                Effect::PickImport | Effect::PickExport { .. } if picking.is_some() => continue,
                Effect::PickImport | Effect::PickExport { .. } => {
                    let (filter, what) = match e {
                        Effect::PickExport { id, name, text } => (Filter::save(&name, "Notes"), Picking::Export { id, text }),
                        _ => (Filter { title: "Import a text file as a note".into(), extensions: EXTENSIONS.iter().map(|s| s.to_string()).collect(), ..Filter::file() }, Picking::Import),
                    };
                    let asked = match (&embeds, window.embed_token()) {
                        (Some(em), Some(token)) => {
                            // One borrow at a time: the request's borrow ends before the send's.
                            let id = em.borrow_mut().request("picker", token, PICK_SLOT);
                            id.and_then(|id| em.borrow_mut().send(id, ToChild::Open(filter).encode()).map(|_| id))
                                .map_err(|e| format!("The picker didn't open: {e:?}"))
                        }
                        _ => Err("The system picker isn't running".into()),
                    };
                    match asked {
                        Ok(id) => {
                            picking = Some((id, what));
                            view.picking.set(true);
                        }
                        Err(why) => {
                            run.msg(Msg::Picker(why));
                        }
                    }
                    continue;
                }
            };
            if save_tx.send(job).is_err() {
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

/// The picker's answers: a file to import or export goes to the worker.
fn picked(em: &Rc<RefCell<Embeds>>, picking: &mut Option<(EmbedId, Picking)>, view: &NotesView, run: &mut Run, jobs: &mpsc::Sender<Job>) {
    loop {
        let ev = em.borrow_mut().poll(Duration::from_millis(0));
        let Ok(Some(ev)) = ev else { break };
        // Every descriptor is taken off the queue as its message comes, so
        // a stray one is never paired with a later answer (pick.rs).
        if let ParentEvent::MessageFd { embed, bytes } = &ev {
            let fd = em.borrow_mut().take_fd();
            let job = match route(picking, *embed, ToParent::decode(bytes), fd) {
                Answer::Import { name, file } => Some(Job::Import { name, file: File::from(file) }),
                Answer::Export { text, name, file, .. } => Some(Job::Export { name, file: File::from(file), text }),
                Answer::ExportReadOnly => {
                    run.msg(Msg::Exported { name: String::new(), got: Err("the place chosen can't be written".into()) });
                    None
                }
                Answer::Drop { why, .. } => {
                    eprintln!("atrium-notes: a picker descriptor closed: {why}");
                    None
                }
            };
            if let Some(j) = job {
                let _ = jobs.send(j);
            }
            continue;
        }
        let Some((pid, _)) = picking.as_ref() else { continue };
        let pid = *pid;
        match ev {
            ParentEvent::Message { embed, bytes } if embed == pid => {
                let end = match ToParent::decode(&bytes) {
                    Some(ToParent::Done { .. } | ToParent::Cancelled) => true,
                    Some(ToParent::Failed { why }) => {
                        run.msg(Msg::Picker(format!("The picker couldn't do it: {why}")));
                        true
                    }
                    _ => false,
                };
                if end {
                    let _ = em.borrow_mut().detach_embed(embed);
                    *picking = None;
                    view.picking.set(false);
                }
            }
            ParentEvent::ChildLost { embed } if embed == pid => {
                *picking = None;
                view.picking.set(false);
            }
            _ => {}
        }
    }
}
