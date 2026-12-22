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

use atrium_archive::extract::{Target, extract, Job, Source, KEEP_FREE};
use atrium_archive::model::Listing;
use atrium_archive::pack::{pack, Input, PackFormat};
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
    Extract { dest: File, pick: Option<Vec<u32>>, into: Target },
    Pack { name: String, inputs: Vec<Input>, format: PackFormat, out: File },
    OpenEntry { index: u32, name: String, activation: [u8; 16] },
}

/// The most one file opened from an archive may be: it is held in memory
/// (a sealed memory file) on its way to the app.
const MAX_OPEN: u64 = 256 << 20;

/// Entry `index`'s bytes into a sealed memory file, checked against the
/// list's size and CRC as an extracted file is.
fn entry_file(s: &mut Session, e: &atrium_archive::Entry, index: u32, cancel: &AtomicBool) -> Result<std::os::fd::OwnedFd, String> {
    use std::io::Write;
    if e.size.is_some_and(|n| n > MAX_OPEN) {
        return Err(format!("it is over {} MiB; extract it instead", MAX_OPEN >> 20));
    }
    let mut why = None;
    let fd = limen::fdpass::sealed_file_with("archive-entry", |f| {
        let mut crc = crc32fast::Hasher::new();
        let mut n = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                why = Some("Cancelled".to_string());
                return Err(std::io::Error::other("cancelled"));
            }
            let (data, end) = s.read(index, n).map_err(|w| { why = Some(w); std::io::Error::other("read") })?;
            n += data.len() as u64;
            if n > MAX_OPEN || e.size.is_some_and(|s| n > s) {
                why = Some("it is longer than the archive says".into());
                return Err(std::io::Error::other("long"));
            }
            crc.update(&data);
            f.write_all(&data)?;
            if end {
                break;
            }
        }
        if e.size.is_some_and(|s| n != s) {
            why = Some("it was cut short".into());
            return Err(std::io::Error::other("short"));
        }
        if e.crc32.is_some_and(|c| c != crc.finalize()) {
            why = Some("its checksum is wrong".into());
            return Err(std::io::Error::other("crc"));
        }
        Ok(())
    });
    fd.map_err(|x| why.unwrap_or_else(|| x.to_string()))
}

fn portcullis_socket() -> std::path::PathBuf {
    std::env::var_os("ARCHIVE_PORTCULLIS_SOCKET").map(Into::into).unwrap_or_else(|| "/atrium/sockets/portcullis/portcullis.sock".into())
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
                let n = page.len();
                entries.extend(page);
                if entries.len() > MAX_ENTRIES {
                    return Err("the decoder sent more than it may".into());
                }
                // Each page starts where the last ended: no gap and no
                // overlap, or an index would name the wrong entry (A2-L2).
                let end = u32::try_from(entries.len()).map_err(|_| "the decoder sent more than it may")?;
                match next {
                    Some(nx) if n > 0 && nx == end => from = nx,
                    Some(_) => return Err("the decoder's pages don't follow on".into()),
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
            Work::OpenEntry { index, name, activation } => {
                cancel.store(false, Ordering::Relaxed);
                let got = match (session.as_mut(), open.as_ref()) {
                    (Some(s), Some((_, _, l))) => match usize::try_from(index).ok().and_then(|i| l.entries.get(i)) {
                        Some(e) => entry_file(s, e, index, &cancel).and_then(|fd| {
                            use std::os::fd::AsRawFd;
                            // The file's own name: never a path in the archive.
                            // and with nothing that would reorder or break it.
                            let own: String = name.rsplit('/').next().unwrap_or(&name).chars()
                                .map(|c| if c.is_control() || atrium_archive::extract::is_bidi_control(c) || matches!(c, '\u{2028}' | '\u{2029}') { '_' } else { c })
                                .collect();
                            portcullis_ipc::open_attachment(&portcullis_socket(), &own, activation, fd.as_raw_fd(), None)
                        }),
                        None => Err("it isn't in the archive".into()),
                    },
                    _ => Err("no archive is open".into()),
                };
                if !say(Msg::OpenedIn { name, got }) {
                    return;
                }
            }
            Work::Pack { name, inputs, format, out } => {
                cancel.store(false, Ordering::Relaxed);
                let got = pack(inputs, format, out, &cancel, &mut |bytes, files| {
                    let _ = tx.send(Msg::Packing { bytes, files });
                    wake.store(true, Ordering::Release);
                });
                if !say(Msg::Packed { name, got }) {
                    return;
                }
            }
            Work::Extract { dest, pick, into } => {
                cancel.store(false, Ordering::Relaxed);
                let (Some(s), Some((name, len, l))) = (session.as_mut(), open.as_ref()) else {
                    say(Msg::Extracted { got: Err("no archive is open".into()) });
                    continue;
                };
                let Some(format) = l.format else {
                    say(Msg::Extracted { got: Err("the archive's kind isn't known".into()) });
                    continue;
                };
                let job = Job { archive_name: name, archive_len: *len, format, entries: &l.entries, pick: pick.as_deref(), at_most: None, keep_free: KEEP_FREE, into };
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
    /// The new folder (or, for a lone compressed file, the new file).
    Destination(Option<Vec<u32>>, Target),
    /// Files to pack, as they come.
    ToPack(PackFormat, Vec<(String, File)>),
    /// The new archive for these files.
    PackInto(PackFormat, Vec<(String, File)>),
    Spent,
}

/// The new archive's name: the one file's, or "Archive".
fn archive_name(files: &[(String, File)], format: PackFormat) -> String {
    let stem = match files {
        [(n, _)] => n.rsplit_once('.').filter(|(s, _)| !s.is_empty()).map_or(n.as_str(), |(s, _)| s),
        _ => "Archive",
    };
    let ext = match format {
        PackFormat::Zip => ".zip",
        PackFormat::TarGz => ".tar.gz",
    };
    let mut stem = stem.to_string();
    atrium_archive_decode::cut(&mut stem, limen::picker::MAX_NAME - ext.len());
    format!("{stem}{ext}")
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
    let worker = {
        let (c, w) = (cancel.clone(), dirty.clone());
        std::thread::spawn(move || worker(work_rx, msg_tx, c, w))
    };
    {
        let w = work_tx.clone();
        std::thread::spawn(move || opener(w));
    }

    let mut picking: Option<(EmbedId, Picking)> = None;
    loop {
        let keys = view.clone();
        let closed = match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev, pergola::window::activation_of(ev)))) {
            Ok(StepResult::Closed) => true,
            Ok(_) => false,
            Err(e) => {
                eprintln!("atrium-archive: frescod: {e}");
                true
            }
        };
        if closed {
            // Let a running job stop and remove its part file (A2-L3).
            cancel.store(true, Ordering::Relaxed);
            drop(work_tx);
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while !worker.is_finished() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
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
        let mut then = None;
        if let Some(em) = &embeds {
            then = picked(em, &mut picking, &view, &mut run, &work_tx);
        }
        // The files are in: the picker again, for the archive to make.
        let mut then = then.map(|(format, files)| {
            let name = archive_name(&files, format);
            (Filter { title: "Save the new archive".into(), ..Filter::save(&name, "Archive") }, Picking::PackInto(format, files))
        });
        for e in effects.into_iter().map(Some).chain([None]) {
            let (filter, what) = match e {
                None => match then.take() {
                    Some(t) if picking.is_none() => t,
                    _ => continue,
                },
                Some(e) => match e {
                Effect::Cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    continue;
                }
                Effect::OpenEntry { index, name, press } => {
                    // The press that asked, read while it was dispatched;
                    // portcullisd spends it.
                    let _ = work_tx.send(Work::OpenEntry { index, name, activation: press });
                    continue;
                }
                _ if picking.is_some() => continue,
                Effect::PickToPack { format } => (Filter { title: "Choose files for a new archive".into(), multiple: true, ..Filter::file() }, Picking::ToPack(format, Vec::new())),
                Effect::PickArchive => (Filter { title: "Open an archive".into(), extensions: EXTENSIONS.iter().map(|s| s.to_string()).collect(), ..Filter::file() }, Picking::Archive),
                Effect::PickDestination { pick, name, lone, from } => {
                    let origin = format!("Archive: from {from}");
                    let mut origin = origin.chars().filter(|c| !c.is_control()).collect::<String>();
                    atrium_archive_decode::cut(&mut origin, limen::picker::MAX_ORIGIN);
                    if lone {
                        (Filter { title: "Extract to".into(), ..Filter::save(&name, &origin) }, Picking::Destination(pick, Target::File))
                    } else {
                        (Filter { title: "Extract into a new folder".into(), ..Filter::new_folder(&name, &origin) }, Picking::Destination(pick, Target::Folder))
                    }
                }
                },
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
fn picked(em: &Rc<RefCell<Embeds>>, picking: &mut Option<(EmbedId, Picking)>, view: &ArchiveView, run: &mut Run, work: &mpsc::Sender<Work>) -> Option<(PackFormat, Vec<(String, File)>)> {
    let mut then = None;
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
            (Some(ToParent::File { name, write: false, .. }), Some(file), Picking::ToPack(format, mut files)) => {
                if files.len() < limen::picker::MAX_FILES {
                    files.push((name, File::from(file)));
                }
                *what = Picking::ToPack(format, files);
            }
            (Some(ToParent::Done { .. }), fd, Picking::ToPack(format, files)) if !files.is_empty() => {
                drop(fd);
                then = Some((format, files));
                end = true;
            }
            (Some(ToParent::File { name, write: true, .. }), Some(out), Picking::PackInto(format, files)) => {
                run.packing();
                let inputs = files.into_iter().map(|(name, file)| Input::File { name, file }).collect();
                let _ = work.send(Work::Pack { name, inputs, format, out: File::from(out) });
            }
            (Some(ToParent::NewFolder { .. }), Some(dir), Picking::Destination(pick, Target::Folder)) => {
                run.extracting();
                let _ = work.send(Work::Extract { dest: File::from(dir), pick, into: Target::Folder });
            }
            (Some(ToParent::File { write: true, .. }), Some(file), Picking::Destination(pick, Target::File)) => {
                run.extracting();
                let _ = work.send(Work::Extract { dest: File::from(file), pick, into: Target::File });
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
    then
}
