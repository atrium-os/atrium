//! atrium-screenshot: Screenshot (docs/spec/screenshot.md §4).
//!
//! Started by portcullisd when Forum hands over a picture the person took
//! (Print Screen, the `screenshot` command). Each comes on the document
//! channel as a sealed memory file typed
//! `image/x-atrium-bgra; width=W; height=H`; this process checks it, shows
//! it, and saves it through the system picker or copies it through Tabula,
//! both as PNG. It never reads the screen itself.
//!
//!   atrium-screenshot          # the app: pictures from the document channel
//!   atrium-screenshot --dark

use std::cell::RefCell;
use std::fs::File;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atrium_screenshot::ui::{Copier, Effect, Msg, Run, ShotView, PICK_SLOT};
use atrium_screenshot::{name_at, route, take_in, write_over, Answer, Picking, Taken};
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{EmbedId, ParentEvent};
use pergola::embed::Embeds;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 680;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-screenshot: {msg}");
    std::process::exit(1)
}

/// The local time now, as the name a picture is saved under.
fn name_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    // SAFETY: localtime_r writes only into `tm`, which lives on our stack.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals for the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return "Screenshot.png".into();
    }
    name_at(tm.tm_year + 1900, (tm.tm_mon + 1) as u32, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
}

/// The document channel: each picture is read, checked and made into a
/// PNG and a preview here, so the window never waits on it. The channel
/// holds none: the next is read only once the window has taken this one
/// (the memory bound, `PEAK_BYTES`).
fn opener(tx: mpsc::SyncSender<Msg>, wake: Arc<AtomicBool>) {
    let mut channel = match atrium_open::Channel::connect() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("atrium-screenshot: the document channel: {e}");
            return;
        }
    };
    while let Ok(next) = channel.recv(None) {
        let Some(o) = next else { continue };
        let m = match take_in(&o.mime, &o.file) {
            Ok((w, h, rgba)) => match Taken::make(name_now(), w, h, rgba) {
                Ok(t) => Msg::Taken(t),
                Err(r) => Msg::Refused(r),
            },
            Err(r) => Msg::Refused(r),
        };
        drop(o.file);
        if tx.send(m).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");

    let mut window = Window::open(&WindowDesc::new("Screenshot", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-screenshot: limend: {e:?}; Save needs the system picker");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let copier: Copier = Arc::new(|png: &[u8]| {
        pergola::clipboard::copy_formats(&[("image/png", png)], false).map_err(|e| match e {
            pergola::clipboard::Error::NoGesture => "it wasn't asked for with a press".to_string(),
            pergola::clipboard::Error::Refused { .. } => "the clipboard refused it".to_string(),
            pergola::clipboard::Error::Unavailable(_) => "the clipboard isn't running".to_string(),
        })
    });
    let view = ShotView::new((window.width, window.height), dirty.clone(), copier);
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run = Run::new(view.clone());

    let (tx, rx) = mpsc::sync_channel(0);
    {
        let wake = dirty.clone();
        std::thread::spawn(move || opener(tx, wake));
    }

    let mut picking: Option<(EmbedId, Picking)> = None;
    loop {
        let keys = view.clone();
        match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        if view.size.get() != (window.width, window.height) {
            view.size.set((window.width, window.height));
        }
        while let Ok(m) = rx.try_recv() {
            run.msg(m);
        }
        let mut effects = Vec::new();
        for a in view.take_actions() {
            effects.extend(run.action(a));
        }
        for e in effects {
            let Effect::Save { id, name } = e;
            if picking.is_some() {
                continue;
            }
            let Some(png) = run.png_of(id) else { continue };
            let asked = match (&embeds, window.embed_token()) {
                (Some(em), Some(token)) => em.borrow_mut().request("picker", token, PICK_SLOT)
                    .and_then(|eid| em.borrow_mut().send(eid, ToChild::Open(Filter::save(&name, "Screenshot")).encode()).map(|_| eid))
                    .map_err(|e| format!("the picker didn't open: {e:?}")),
                _ => Err("the system picker isn't running".into()),
            };
            match asked {
                Ok(eid) => {
                    picking = Some((eid, Picking::Save { id, png }));
                    view.picking.set(true);
                }
                Err(why) => run.saved(id, Err(why)),
            }
        }

        // The picker's answers. Every descriptor is taken off the queue as
        // its message comes, so a stray one is never paired with a later
        // answer; one that isn't for the open Save is closed.
        if let Some(em) = &embeds {
            loop {
                let Ok(Some(ev)) = em.borrow_mut().poll(Duration::from_millis(0)) else { break };
                if let ParentEvent::MessageFd { embed, bytes } = &ev {
                    let fd = em.borrow_mut().take_fd();
                    match route(&mut picking, *embed, ToParent::decode(bytes), fd) {
                        Answer::Save { id, png, name, file } => {
                            let f = File::from(file);
                            run.saved(id, write_over(&f, &png).map(|_| name).map_err(|e| e.to_string()));
                        }
                        Answer::ReadOnly { id } => run.saved(id, Err("the place chosen can't be written".into())),
                        Answer::Drop { why, .. } => eprintln!("atrium-screenshot: a picker descriptor closed: {why}"),
                    }
                    continue;
                }
                let Some((pid, _)) = &picking else { continue };
                let pid = *pid;
                let end = match ev {
                    ParentEvent::Message { embed, bytes } if embed == pid => match ToParent::decode(&bytes) {
                        Some(ToParent::Done { .. } | ToParent::Cancelled) => true,
                        Some(ToParent::Failed { .. }) => {
                            if let Some((_, Picking::Save { id, .. })) = &picking {
                                run.saved(*id, Err("the picker couldn't do it".into()));
                            }
                            true
                        }
                        _ => false,
                    },
                    ParentEvent::ChildLost { embed } if embed == pid => true,
                    _ => false,
                };
                if end {
                    let _ = em.borrow_mut().detach_embed(pid);
                    picking = None;
                    view.picking.set(false);
                }
            }
        }
        run.settle(window.scale());
    }
}
