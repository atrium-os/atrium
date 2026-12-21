//! atrium-edit: Text Editor (docs/spec/text-editor.md).
//!
//! Files come as descriptors: from the document channel when the person
//! opens one in Files (written back in place when the manifest's `edit`
//! mode and the place allow it), or from the system picker (Open, Save
//! As). The app never names a path.
//!
//!   atrium-edit                   # the app
//!   atrium-edit [--dark] FILE…    # in a workspace: these files too
//!   atrium-edit --info FILE…      # no window: lines, words, characters, line ends
//!
//! Exit status 1 if a file given to --info isn't text.

use std::cell::RefCell;
use std::fs::File;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use atrium_edit::ui::{Action, Effect, EditView, Run, PICK_SLOT};
use atrium_edit::{counts, read_text, write_over, LoadError, Loaded};
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{EmbedId, ParentEvent};
use pergola::embed::Embeds;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 680;
/// What the picker shows for Open.
const EXTENSIONS: &[&str] = &["txt", "md", "markdown", "text", "log", "ini", "cfg", "conf", "toml", "yaml", "yml", "json", "csv"];

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-edit: {msg}");
    std::process::exit(1)
}

/// A file from the document channel, read on its thread.
struct Incoming {
    name: String,
    mime: String,
    write: bool,
    file: File,
    got: Result<Loaded, LoadError>,
}

fn mime_of(name: &str) -> &'static str {
    if atrium_edit::is_markdown("", name) { "text/markdown" } else { "text/plain" }
}

fn info(paths: &[String]) {
    let mut failed = false;
    for p in paths {
        let r = File::open(p).map_err(|e| LoadError::Read(e.to_string())).and_then(|f| read_text(&f));
        match r {
            Ok(l) => {
                let (lines, words, chars) = counts(&l.text);
                println!("{p}: {lines} lines, {words} words, {chars} characters, UTF-8{}, {}", if l.bom { " with BOM" } else { "" }, l.ending.name());
            }
            Err(e) => {
                failed = true;
                eprintln!("{p}: not opened: {e}");
            }
        }
    }
    std::process::exit(if failed { 1 } else { 0 });
}

/// The document channel: files opened in Files.
fn opener(tx: mpsc::Sender<Incoming>, wake: Arc<AtomicBool>) {
    let mut ch = match atrium_open::Channel::connect() {
        Ok(Some(ch)) => ch,
        Ok(None) => return,
        Err(e) => {
            eprintln!("atrium-edit: document channel: {e}");
            return;
        }
    };
    loop {
        match ch.recv(None) {
            Ok(Some(o)) => {
                let got = read_text(&o.file);
                if tx.send(Incoming { name: o.name, mime: o.mime, write: o.write, file: o.file, got }).is_err() {
                    return;
                }
                wake.store(true, Ordering::Release);
            }
            Ok(None) => continue,
            Err(e) => {
                eprintln!("atrium-edit: document channel: {e}");
                return;
            }
        }
    }
}

/// What the picker is up for.
enum Picking {
    Open,
    SaveAs { id: u64, bytes: Vec<u8> },
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--info") {
        if args.len() < 2 {
            die("--info FILE…");
        }
        info(&args[1..]);
    }
    let dark = args.iter().any(|a| a == "--dark");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    let mut window = Window::open(&WindowDesc::new("Text Editor", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-edit: limend: {e:?}; Open and Save As need the system picker");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let view = EditView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run: Run<File> = Run::new(view.clone());

    // Files named on the command line (a workspace run): written in place
    // when they open for writing.
    for p in files {
        let name = std::path::Path::new(p).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
        let f = std::fs::OpenOptions::new().read(true).write(true).open(p).or_else(|_| File::open(p));
        match f {
            Ok(f) => {
                let got = read_text(&f);
                let writable = f.metadata().is_ok_and(|m| !m.permissions().readonly());
                run.opened(&name, mime_of(&name), writable.then_some(f), got);
            }
            Err(e) => eprintln!("atrium-edit: {p}: {e}"),
        }
    }

    let (tx, rx) = mpsc::channel();
    {
        let wake = dirty.clone();
        std::thread::spawn(move || opener(tx, wake));
    }

    let mut picking: Option<(EmbedId, Picking)> = None;
    loop {
        let keys = view.clone();
        let mut effects = Vec::new();
        match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => effects.extend(run.action(Action::CloseWindow)),
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        if view.size.get() != (window.width, window.height) {
            view.size.set((window.width, window.height));
        }
        while let Ok(i) = rx.try_recv() {
            run.opened(&i.name, &i.mime, i.write.then_some(i.file), i.got);
        }
        effects.extend(run.settle());

        for e in effects {
            match e {
                Effect::Quit => return,
                Effect::Save { id } => {
                    let Some(d) = run.docs.by_id(id) else { continue };
                    let bytes = d.bytes();
                    let r = match &d.file {
                        Some(f) => write_over(f, &bytes).map_err(|e| e.to_string()),
                        None => Err("it has no file yet".into()),
                    };
                    run.saved(id, None, None, &bytes, r);
                }
                Effect::PickOpen | Effect::SaveAs { .. } if picking.is_some() => {}
                Effect::PickOpen | Effect::SaveAs { .. } => {
                    let (filter, what) = match &e {
                        Effect::SaveAs { id, name } => {
                            let bytes = run.docs.by_id(*id).map(|d| d.bytes()).unwrap_or_default();
                            (Filter::save(name, "Text Editor"), Picking::SaveAs { id: *id, bytes })
                        }
                        _ => (
                            Filter { title: "Open a text file".into(), write: true, extensions: EXTENSIONS.iter().map(|s| s.to_string()).collect(), ..Filter::file() },
                            Picking::Open,
                        ),
                    };
                    let asked = match (&embeds, window.embed_token()) {
                        (Some(em), Some(token)) => em.borrow_mut().request("picker", token, PICK_SLOT)
                            .and_then(|id| em.borrow_mut().send(id, ToChild::Open(filter).encode()).map(|_| id))
                            .map_err(|e| format!("the picker didn't open: {e:?}")),
                        _ => Err("the system picker isn't running".into()),
                    };
                    match asked {
                        Ok(id) => {
                            picking = Some((id, what));
                            view.picking.set(true);
                        }
                        Err(why) => {
                            let mut sh = view.shown.get_cloned();
                            sh.note = why;
                            view.shown.set(sh);
                        }
                    }
                }
            }
        }

        // The picker's answers.
        if let Some(em) = &embeds {
            loop {
                let ev = em.borrow_mut().poll(Duration::from_millis(0));
                let Ok(Some(ev)) = ev else { break };
                let Some((pid, _)) = &picking else { continue };
                let pid = *pid;
                match ev {
                    ParentEvent::MessageFd { embed, bytes } if embed == pid => {
                        let fd = em.borrow_mut().take_fd();
                        match (ToParent::decode(&bytes), fd, &picking) {
                            (Some(ToParent::File { name, write, .. }), Some(fd), Some((_, Picking::Open))) => {
                                let f = File::from(fd);
                                let got = read_text(&f);
                                run.opened(&name, mime_of(&name), write.then_some(f), got);
                            }
                            (Some(ToParent::File { name, write: true, .. }), Some(fd), Some((_, Picking::SaveAs { id, bytes }))) => {
                                let f = File::from(fd);
                                let r = write_over(&f, bytes).map_err(|e| e.to_string());
                                let (id, bytes) = (*id, bytes.clone());
                                run.saved(id, Some(name), Some(f), &bytes, r);
                            }
                            (Some(ToParent::File { write: false, .. }), _, Some((_, Picking::SaveAs { id, bytes }))) => {
                                let (id, bytes) = (*id, bytes.clone());
                                run.saved(id, None, None, &bytes, Err("the place chosen can't be written".into()));
                            }
                            _ => eprintln!("atrium-edit: an odd message with a descriptor from the picker"),
                        }
                    }
                    ParentEvent::Message { embed, bytes } if embed == pid => {
                        let end = match ToParent::decode(&bytes) {
                            Some(ToParent::Done { .. } | ToParent::Cancelled) => true,
                            Some(ToParent::Failed { why }) => {
                                let mut sh = view.shown.get_cloned();
                                sh.note = format!("The picker couldn't do it: {}", atrium_edit::clean_name(&why));
                                view.shown.set(sh);
                                true
                            }
                            _ => false,
                        };
                        if end {
                            let _ = em.borrow_mut().detach_embed(embed);
                            picking = None;
                            view.picking.set(false);
                        }
                    }
                    ParentEvent::ChildLost { embed } if embed == pid => {
                        picking = None;
                        view.picking.set(false);
                    }
                    _ => {}
                }
            }
        }
    }
}
