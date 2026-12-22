//! atrium-archive: Archive (docs/spec/archive.md).
//!
//! Archives arrive as read-only descriptors: from Files on the document
//! channel, or from the picker. This process never parses one: a worker
//! thread holds a session with the system's archive decoder
//! (`org.atrium.archive-decode`, a jail with no capability), lists the
//! archive through it, and extracts into the folder the person picks
//! (mounted in this jail by the picker) with `extract`.
//!
//!   atrium-archive            # the app
//!   atrium-archive --dark
//!
//! Off Atrium the decoder is a plain child:
//! `ATRIUM_WORKERS=local ATRIUM_DECODER_ARCHIVE=path/to/atrium-archive-decode`.

use std::cell::RefCell;
use std::fs::File;
use std::os::fd::AsFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use atrium_archive::extract::{extract, Job, Source, KEEP_FREE};
use atrium_archive::model::Listing;
use atrium_archive::ui::{ArchiveView, Effect, Msg, Run, PICK_SLOT};
use atrium_archive::{Answer, Ask};
use atrium_archive_decode::{MAX_ANSWER, MAX_ENTRIES};
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{EmbedId, ParentEvent};
use pergola::embed::Embeds;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 900;
const H: u32 = 600;
/// A decoder that says nothing this long is ended (archive.md §5).
const SILENCE: Duration = Duration::from_secs(30);
/// What Open's picker shows.
const EXTENSIONS: &[&str] = &["zip", "tar", "gz", "tgz", "xz", "txz", "zst", "tzst", "bz2", "tbz2"];

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-archive: {msg}");
    std::process::exit(1)
}

/// What the worker does, in order.
enum Work {
    Open { name: String, file: File },
    Extract { dest: File, pick: Option<Vec<u32>> },
}

/// The decoder session, as `extract` reads it.
struct Session(atrium_worker::Session);

impl Session {
    fn start() -> Result<Session, String> {
        let mut s = atrium_worker::system("archive", SILENCE).map_err(|e| format!("the archive decoder didn't start: {e}"))?;
        s.set_max_answer(MAX_ANSWER);
        Ok(Session(s))
    }

    fn ask(&mut self, a: &Ask, file: Option<File>) -> Result<Answer, String> {
        self.0.call(a, file).map_err(|e| match e {
            atrium_worker::Error::Worker(why) => why,
            other => format!("the archive decoder stopped ({other})"),
        })
    }
}

impl Source for Session {
    fn read(&mut self, index: u32, at: u64) -> Result<(Vec<u8>, bool), String> {
        match self.ask(&Ask::Read { index, at }, None)? {
            Answer::Bytes { data, end } => Ok((data, end)),
            _ => Err("the decoder answered something else".into()),
        }
    }
}

/// The list, page by page, held to the decoder's own bounds.
fn list(s: &mut Session, file: File) -> Result<Listing, String> {
    let format = match s.ask(&Ask::Open, Some(file))? {
        Answer::Opened { format } => format,
        _ => return Err("the decoder answered something else".into()),
    };
    let mut entries = Vec::new();
    let mut from = 0u32;
    loop {
        match s.ask(&Ask::List { from }, None)? {
            Answer::Page { entries: page, next, stopped } => {
                entries.extend(page);
                if entries.len() > MAX_ENTRIES {
                    return Err("the decoder sent more than it may".into());
                }
                match next {
                    Some(n) if n > from => from = n,
                    Some(_) => return Err("the decoder's pages went backwards".into()),
                    None => return Ok(Listing::new(format, entries, stopped)),
                }
            }
            _ => return Err("the decoder answered something else".into()),
        }
    }
}

fn worker(rx: mpsc::Receiver<Work>, tx: mpsc::Sender<Msg>, cancel: Arc<AtomicBool>, wake: Arc<AtomicBool>) {
    let mut session: Option<Session> = None;
    let mut open: Option<(String, u64, Listing)> = None;
    let say = |m: Msg| {
        let ok = tx.send(m).is_ok();
        wake.store(true, Ordering::Release);
        ok
    };
    for w in rx {
        match w {
            Work::Open { name, file } => {
                say(Msg::Opening { name: name.clone() });
                // One archive a session: a new archive is a new jail.
                session = None;
                open = None;
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                let got = Session::start().and_then(|mut s| {
                    let l = list(&mut s, file)?;
                    session = Some(s);
                    Ok(l)
                });
                if let Ok(l) = &got {
                    open = Some((name.clone(), len, l.clone()));
                }
                if !say(Msg::Listed { name, got }) {
                    return;
                }
            }
            Work::Extract { dest, pick } => {
                cancel.store(false, Ordering::Relaxed);
                let (Some(s), Some((name, len, l))) = (session.as_mut(), open.as_ref()) else {
                    say(Msg::Extracted { got: Err("no archive is open".into()) });
                    continue;
                };
                let format = l.format.unwrap_or(atrium_archive::Format::Zip);
                let job = Job { archive_name: name, archive_len: *len, format, entries: &l.entries, pick: pick.as_deref(), at_most: None, keep_free: KEEP_FREE };
                let got = extract(dest.as_fd(), &job, s, &cancel, &mut |bytes, items| {
                    let _ = tx.send(Msg::Progress { bytes, items });
                    wake.store(true, Ordering::Release);
                });
                if !say(Msg::Extracted { got }) {
                    return;
                }
            }
        }
    }
}

/// The document channel: archives the person opens in Files.
fn opener(work: mpsc::Sender<Work>) {
    let mut channel = match atrium_open::Channel::connect() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("atrium-archive: the document channel: {e}");
            return;
        }
    };
    while let Ok(next) = channel.recv(None) {
        if let Some(o) = next {
            if work.send(Work::Open { name: o.name, file: o.file }).is_err() {
                return;
            }
        }
    }
}

/// What the picker is up for.
enum Picking {
    Archive,
    Destination(Option<Vec<u32>>),
    Spent,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");
    let mut window = Window::open(&WindowDesc::new("Archive", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-archive: limend: {e:?}; Open and Extract need the system picker");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let view = ArchiveView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run = Run::new(view.clone());
    let (work_tx, work_rx) = mpsc::channel::<Work>();
    let (msg_tx, msg_rx) = mpsc::channel::<Msg>();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let (c, w) = (cancel.clone(), dirty.clone());
        std::thread::spawn(move || worker(work_rx, msg_tx, c, w));
    }
    {
        let w = work_tx.clone();
        std::thread::spawn(move || opener(w));
    }

    let mut picking: Option<(EmbedId, Picking)> = None;
    loop {
        let keys = view.clone();
        let closed = match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => true,
            Ok(_) => false,
            Err(e) => {
                eprintln!("atrium-archive: frescod: {e}");
                true
            }
        };
        if closed {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
        let size = (window.width, window.height);
        if view.size.get() != size {
            view.size.set(size);
        }
        let mut effects = Vec::new();
        for a in view.take_actions() {
            effects.extend(run.action(a));
        }
        while let Ok(m) = msg_rx.try_recv() {
            run.msg(m);
        }
        if let Some(em) = &embeds {
            picked(em, &mut picking, &view, &mut run, &work_tx);
        }
        for e in effects {
            let (filter, what) = match e {
                Effect::Cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    continue;
                }
                _ if picking.is_some() => continue,
                Effect::PickArchive => (Filter { title: "Open an archive".into(), extensions: EXTENSIONS.iter().map(|s| s.to_string()).collect(), ..Filter::file() }, Picking::Archive),
                Effect::PickDestination { pick } => (Filter { title: "Extract into".into(), write: true, ..Filter::folder() }, Picking::Destination(pick)),
            };
            let asked = match (&embeds, window.embed_token()) {
                (Some(em), Some(token)) => em
                    .borrow_mut()
                    .request("picker", token, PICK_SLOT)
                    .and_then(|id| em.borrow_mut().send(id, ToChild::Open(filter).encode()).map(|_| id))
                    .map_err(|e| format!("The picker didn't open: {e:?}")),
                _ => Err("The system picker isn't running".into()),
            };
            match asked {
                Ok(id) => {
                    picking = Some((id, what));
                    view.picking.set(true);
                }
                Err(why) => run.msg(Msg::Picker(why)),
            }
        }
    }
}

/// The picker's answers: an archive to open, or the folder to extract
/// into. Every descriptor is taken off the queue as its message comes, so
/// a stray one is never paired with a later answer.
fn picked(em: &Rc<RefCell<Embeds>>, picking: &mut Option<(EmbedId, Picking)>, view: &ArchiveView, run: &mut Run, work: &mpsc::Sender<Work>) {
    loop {
        let ev = em.borrow_mut().poll(Duration::from_millis(0));
        let Ok(Some(ev)) = ev else { break };
        let pid = picking.as_ref().map(|(id, _)| *id);
        let (embed, bytes, fd) = match &ev {
            ParentEvent::MessageFd { embed, bytes } => (*embed, bytes.clone(), em.borrow_mut().take_fd()),
            ParentEvent::Message { embed, bytes } => (*embed, bytes.clone(), None),
            ParentEvent::ChildLost { embed } if Some(*embed) == pid => {
                *picking = None;
                view.picking.set(false);
                continue;
            }
            _ => continue,
        };
        if Some(embed) != pid {
            drop(fd);
            continue;
        }
        let Some((_, what)) = picking.as_mut() else { continue };
        let what_now = std::mem::replace(what, Picking::Spent);
        let mut end = false;
        match (ToParent::decode(&bytes), fd, what_now) {
            (Some(ToParent::File { name, .. }), Some(file), Picking::Archive) => {
                let _ = work.send(Work::Open { name, file: File::from(file) });
            }
            (Some(ToParent::Folder { at, read_only: false, .. }), fd, Picking::Destination(pick)) => {
                drop(fd);
                match File::open(&at) {
                    Ok(dest) => {
                        run.extracting();
                        let _ = work.send(Work::Extract { dest, pick });
                    }
                    Err(e) => run.msg(Msg::Picker(format!("The folder chosen can't be opened: {e}"))),
                }
            }
            (Some(ToParent::Folder { read_only: true, .. }), fd, Picking::Destination(_)) => {
                drop(fd);
                run.msg(Msg::Picker("The folder chosen can't be written".into()));
            }
            (Some(ToParent::Done { .. } | ToParent::Cancelled), fd, w) => {
                drop(fd);
                *what = w;
                end = true;
            }
            (Some(ToParent::Failed { why }), fd, _) => {
                drop(fd);
                run.msg(Msg::Picker(format!("The picker couldn't do it: {why}")));
                end = true;
            }
            (_, fd, w) => {
                drop(fd);
                if !matches!(w, Picking::Spent) {
                    *what = w;
                }
            }
        }
        if end {
            let _ = em.borrow_mut().detach_embed(embed);
            *picking = None;
            view.picking.set(false);
        }
    }
}
