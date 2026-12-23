//! atrium-contacts: Contacts (docs/spec/contacts.md).
//!
//! The cards are the persona's Album's (`albumd`, its own jail); this
//! window reaches it only on `/atrium/sockets/contacts/contacts.sock`, on
//! a worker thread, one request at a time, so the window never waits.
//! Import sends the picked file to the system's vCard decoder; Export
//! writes vCard 4.0 to the file the picker made.
//!
//!   atrium-contacts            # the app
//!   atrium-contacts --dark

use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use album::wire::{Reply, Request};
use atrium_contacts::pick::{route, Answer, Picking};
use atrium_contacts::ui::{ContactsView, Effect, Msg, Run, Why, PICK_SLOT};
use atrium_contacts::SOCKET;
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{EmbedId, ParentEvent};
use pergola::embed::Embeds;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 640;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-contacts: {msg}");
    std::process::exit(1)
}

enum Job {
    Album { req: Request, why: Why },
    Import { file: File, keep_both: bool },
    Export { file: File, name: String, only: Option<album::card::Id> },
}

fn call(req: &Request) -> Result<Reply, String> {
    album::wire::call(Path::new(SOCKET), req)
}

fn import(file: File, keep_both: bool) -> Msg {
    let decoded = atrium_contacts::decode_with(
        || {
            let mut s = atrium_worker::system("contacts", Duration::from_secs(60)).map_err(|e| format!("the vCard decoder didn't start: {e}"))?;
            s.set_max_answer(atrium_contacts_decode::MAX_ANSWER);
            Ok(move |ask: &atrium_contacts_decode::Ask, f: Option<File>| -> Result<atrium_contacts_decode::Answer, String> {
                s.call(ask, f).map_err(|e| format!("the vCard decoder: {e}"))
            })
        },
        file,
    );
    let d = match decoded {
        Ok(d) => d,
        Err(e) => return Msg::ImportFailed(e),
    };
    let (mut added, mut alike, mut refused, mut first) = (0, 0, 0, String::new());
    for batch in atrium_contacts::batches(d.cards) {
        let n = batch.len();
        match call(&Request::PutMany { cards: batch, keep_both }) {
            Ok(Reply::Each(each)) if each.len() == n => {
                for r in each {
                    match r {
                        Ok(_) => added += 1,
                        Err(album::store::Error::Alike) => alike += 1,
                        Err(e) => {
                            refused += 1;
                            if first.is_empty() {
                                first = e.to_string();
                            }
                        }
                    }
                }
            }
            Ok(Reply::Failed(e)) => return Msg::ImportFailed(format!("{added} added, then: {e}")),
            Ok(_) => return Msg::ImportFailed(format!("{added} added, then Album answered something else")),
            Err(e) => return Msg::ImportFailed(format!("{added} added, then: {e}")),
        }
    }
    Msg::Imported { added, alike, refused, first_refusal: first, notes: d.notes }
}

fn export(file: &mut File, only: Option<album::card::Id>) -> Result<u64, String> {
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("the place chosen isn't a file".into());
    }
    let mut ids = Vec::new();
    match only {
        Some(id) => ids.push(id),
        None => {
            let mut after = None;
            loop {
                match call(&Request::List { after, n: 500 })? {
                    Reply::Page { rows, next } => {
                        ids.extend(rows.iter().map(|r| r.id));
                        match next {
                            Some(n) => after = Some(n),
                            None => break,
                        }
                    }
                    _ => return Err("Album answered something else".into()),
                }
            }
        }
    }
    let mut n = 0;
    // A page of cards at a time (deleted meanwhile: left out).
    for chunk in ids.chunks(album::wire::MAX_GET_MANY) {
        let cards = album::wire::fetch(chunk, &mut |r: &Request| call(r))?;
        for c in &cards {
            let mut v = String::new();
            atrium_contacts_decode::write::card(c, &mut v);
            file.write_all(v.as_bytes()).map_err(|e| e.to_string())?;
            n += 1;
        }
    }
    file.sync_all().map_err(|e| e.to_string())?;
    Ok(n)
}

/// Export, and on any failure empty the file the picker made, so a cut
/// short .vcf that looks whole isn't left behind (review C2-L1).
fn export_whole(file: &mut File, only: Option<album::card::Id>) -> Result<u64, String> {
    let got = export(file, only);
    if got.is_err() {
        let _ = file.set_len(0);
        let _ = file.sync_all();
    }
    got
}

/// Runs the jobs in the order asked, and answers each.
fn worker(rx: mpsc::Receiver<Job>, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    for j in rx {
        let m = match j {
            Job::Album { req, why } => Msg::Album { why, got: call(&req) },
            Job::Import { file, keep_both } => import(file, keep_both),
            Job::Export { mut file, name, only } => Msg::Exported { name, got: export_whole(&mut file, only) },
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
    let mut window = Window::open(&WindowDesc::new("Contacts", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-contacts: limend: {e:?}; Import and Export need the system picker");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let view = ContactsView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let (mut run, first) = Run::new(view.clone());

    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel::<Msg>();
    let wake = dirty.clone();
    let busy = std::thread::spawn(move || worker(job_rx, done_tx, wake));

    let mut picking: Option<(EmbedId, Picking)> = None;
    let mut effects = first;
    loop {
        let keys = view.clone();
        let closed = match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => true,
            Ok(_) => false,
            Err(e) => {
                eprintln!("atrium-contacts: frescod: {e}");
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
        effects.extend(run.tick());
        while let Ok(m) = done_rx.try_recv() {
            effects.extend(run.msg(m));
        }
        if let Some(em) = &embeds {
            picked(em, &mut picking, &view, &mut run, &job_tx);
        }
        for e in std::mem::take(&mut effects) {
            let job = match e {
                Effect::Album { req, why } => Job::Album { req, why },
                Effect::PickImport { .. } | Effect::PickExport { .. } if picking.is_some() => continue,
                Effect::PickImport { keep_both } => {
                    let f = Filter { title: "Import contacts from a vCard file".into(), extensions: vec!["vcf".into(), "vcard".into()], ..Filter::file() };
                    ask_picker(&embeds, &window, f, Picking::Import { keep_both }, &mut picking, &view, &mut run);
                    continue;
                }
                Effect::PickExport { name, only } => {
                    ask_picker(&embeds, &window, Filter::save(&name, "Contacts"), Picking::Export { only }, &mut picking, &view, &mut run);
                    continue;
                }
            };
            if job_tx.send(job).is_err() {
                die("the worker stopped");
            }
        }
        if closed {
            drop(job_tx);
            let _ = busy.join();
            return;
        }
    }
}

fn ask_picker(embeds: &Option<Rc<RefCell<Embeds>>>, window: &Window, filter: Filter, what: Picking, picking: &mut Option<(EmbedId, Picking)>, view: &ContactsView, run: &mut Run) {
    let asked = match (embeds, window.embed_token()) {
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
            *picking = Some((id, what));
            view.picking.set(true);
        }
        Err(why) => {
            run.msg(Msg::Picker(why));
        }
    }
}

/// The picker's answers: a file to import or export goes to the worker.
fn picked(em: &Rc<RefCell<Embeds>>, picking: &mut Option<(EmbedId, Picking)>, view: &ContactsView, run: &mut Run, jobs: &mpsc::Sender<Job>) {
    loop {
        let ev = em.borrow_mut().poll(Duration::from_millis(0));
        let Ok(Some(ev)) = ev else { break };
        if let ParentEvent::MessageFd { embed, bytes } = &ev {
            let fd = em.borrow_mut().take_fd();
            let job = match route(picking, *embed, ToParent::decode(bytes), fd) {
                Answer::Import { keep_both, file } => Some(Job::Import { file: File::from(file), keep_both }),
                Answer::Export { only, name, file } => Some(Job::Export { file: File::from(file), name, only }),
                Answer::ExportReadOnly => {
                    run.msg(Msg::Exported { name: String::new(), got: Err("the place chosen can't be written".into()) });
                    None
                }
                Answer::Drop { why, .. } => {
                    eprintln!("atrium-contacts: a picker descriptor closed: {why}");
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
