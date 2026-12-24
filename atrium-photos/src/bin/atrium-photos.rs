//! atrium-photos: Photos, the persona's Pictures folder as a library
//! (docs/spec/photos.md).
//!
//! portcullisd mounts the persona's Pictures read-only at
//! `/atrium/home/Pictures` when the person allowed `pictures`. This process
//! walks it (no link followed), and hands each picture's descriptor to the
//! system's image decoder (`org.atrium.image-decode`, a jail with no
//! capability) for a thumbnail, the date taken and the orientation. It
//! never reads a picture's bytes itself. Thumbnails and the index live in Photos' own data
//! (`$HOME/.local/share/atrium-photos`), in the persona's key group.
//!
//!   atrium-photos [--dark] [--pictures DIR]
//!
//! Off Atrium the decoder is a plain child:
//! `ATRIUM_WORKERS=local ATRIUM_DECODER_IMAGE=path/to/atrium-image-decode`.

use std::cell::RefCell;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use atrium_assets::WorkerError;
use atrium_image::{Pixels, DECODE_SIDE};
use atrium_photos::thumb::{upright, THUMB_BOX};
use atrium_photos::ui::{thumb_answer, Job, Msg, Out, PhotosView, Run, REMOVE_SLOT};
use atrium_photos::library::{walk, Facts};
use pergola::embed::{EmbedId, Embeds};
use pergola::slot::SlotKey;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 1120;
const H: u32 = 760;
const PICTURES: &str = "/atrium/home/Pictures";
/// The slot of the "Show in Files" ask: never drawn.
const SHOW_SLOT: SlotKey = 0x5048_4f54;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-photos: {msg}");
    std::process::exit(1)
}

/// Pictures one decoder session decodes before a fresh one: a picture
/// that took the decoder over without crashing it speaks for at most this
/// many after it (P3-L1).
const SESSION_PICTURES: u32 = 64;

/// The decoder thread: one session with the system's decoder, started
/// again when it breaks and after [`SESSION_PICTURES`].
fn decoder(jobs: mpsc::Receiver<Job>, out: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    let mut session = Session::default();
    while let Ok(job) = jobs.recv() {
        let m = match job {
            Job::Thumb { path, file } => {
                let got = match session.decode(file, THUMB_BOX, THUMB_BOX) {
                    Ok(Ok((p, natural, f))) => Ok(thumb_answer(p.width, p.height, p.rgba, natural.unwrap_or((p.width, p.height)), f.taken, f.original, f.orientation.unwrap_or(0))),
                    Ok(Err((why, retry))) => Ok((Facts { refused: Some(why), retry, ..Facts::default() }, None)),
                    Err(no) => Err(no),
                };
                Msg::Thumbed { path, got }
            }
            Job::Full { path, file, max_width, max_height } => {
                let got = match session.decode(file, max_width.clamp(1, DECODE_SIDE), max_height.clamp(1, DECODE_SIDE)) {
                    Ok(Ok((p, natural, f))) => {
                        let o = f.orientation.unwrap_or(0);
                        let (w, h, rgba) = upright(p.width, p.height, p.rgba, o);
                        let natural = natural.unwrap_or((p.width, p.height));
                        let natural = if (5..=8).contains(&o) { (natural.1, natural.0) } else { natural };
                        Pixels::new(w, h, rgba).map(|px| (px, natural)).ok_or_else(|| "the decoder's answer doesn't add up".to_string())
                    }
                    Ok(Err((why, _))) | Err(why) => Err(why),
                };
                Msg::Full { path, got }
            }
        };
        if out.send(m).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    }
}

type Decoded = (atrium_assets::Picture, Option<(u32, u32)>, atrium_assets::Facts);

#[derive(Default)]
struct Session {
    decoder: Option<atrium_assets::Decoder>,
    pictures: u32,
}

impl Session {
    /// `Ok(Err((why, retry)))`: the picture is refused, `retry` when only
    /// because a session broke on it; `Err`: there is no decoder. A
    /// refusal is believed only from a fresh session: the session that
    /// refused is ended and the picture asked once more.
    fn decode(&mut self, file: File, w: u32, h: u32) -> Result<Result<Decoded, (String, bool)>, String> {
        let again = file.try_clone().ok();
        match self.once(file, w, h)? {
            Err((why, false)) if self.pictures > 1 => {
                self.decoder = None;
                eprintln!("atrium-photos: a refusal asked again in a fresh decoder session");
                match again {
                    Some(f) => self.once(f, w, h),
                    None => Ok(Err((why, true))),
                }
            }
            r => Ok(r),
        }
    }

    fn once(&mut self, mut file: File, w: u32, h: u32) -> Result<Result<Decoded, (String, bool)>, String> {
        if self.pictures >= SESSION_PICTURES {
            self.decoder = None;
        }
        if self.decoder.is_none() {
            self.decoder = Some(atrium_assets::Decoder::new().map_err(|e| format!("{e:?}"))?);
            self.pictures = 0;
        }
        self.pictures += 1;
        // The decoder reads from the start; a dup shares the offset.
        let _ = file.seek(SeekFrom::Start(0));
        let Some(d) = self.decoder.as_mut() else { return Err("no decoder".into()) };
        match d.decode_facts(file, w, h) {
            Ok(a) => Ok(Ok(a)),
            Err(atrium_assets::Error::Decoder(WorkerError::Worker(why))) => Ok(Err((why, false))),
            Err(e) => {
                // The session broke on this picture (crashed, timed out, a
                // bad answer): a fresh one next time; asked again next start.
                self.decoder = None;
                Ok(Err((match e {
                    atrium_assets::Error::Decoder(w) => w.to_string(),
                    other => format!("{other:?}"),
                }, true)))
            }
        }
    }
}

/// The walk, on its own thread: it may take a while on a large folder.
fn walker(root: OwnedFd, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let w = walk(&root);
        // Counts only, never names: this goes to the system's log.
        eprintln!("atrium-photos: walked Pictures: {} pictures, {} left out, {} folders refused", w.found.len(), w.left_out, w.refused.len());
        let _ = tx.send(Msg::Walked(w));
        wake.store(true, Ordering::Release);
    });
}

fn data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let d = PathBuf::from(home).join(".local/share/atrium-photos");
    std::fs::create_dir_all(&d).ok()?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
    Some(d)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");
    let pictures = args.iter().position(|a| a == "--pictures").and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| PICTURES.into());

    let mut window = Window::open(&WindowDesc::new("Photos", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let embeds: Option<Rc<RefCell<Embeds>>> = match Embeds::connect() {
        Ok(e) => {
            window.set_slot_binder(Embeds::binder(&e));
            Some(e)
        }
        Err(e) => {
            eprintln!("atrium-photos: limend: {e:?}; Show in Files needs Files");
            None
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let view = PhotosView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }

    let root = rustix::fs::open(pictures.as_str(), rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC, rustix::fs::Mode::empty())
        .map_err(|e| eprintln!("atrium-photos: no Pictures folder at {pictures}: {e}"))
        .ok();
    let (tx, rx) = mpsc::channel();
    let (jobs_tx, jobs_rx) = mpsc::channel();
    {
        let (tx, wake) = (tx.clone(), dirty.clone());
        std::thread::spawn(move || decoder(jobs_rx, tx, wake));
    }
    let mut run = Run::new(view.clone(), jobs_tx, window.scale(), root, data_dir());
    if let Some(r) = run.root().and_then(|r| r.try_clone().ok()) {
        walker(r, tx.clone(), dirty.clone());
    }
    let mut showing: Option<EmbedId> = None;
    let mut removing: Option<(EmbedId, String)> = None;

    loop {
        let keys = run.view.clone();
        match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => {
                run.save();
                return;
            }
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        run.density = window.scale();
        if run.view.size.get() != (window.width, window.height) {
            run.view.size.set((window.width, window.height));
        }
        while let Ok(m) = rx.try_recv() {
            run.msg(m);
        }
        for a in run.view.take_actions() {
            run.action(a);
        }
        for o in std::mem::take(&mut run.outbox) {
            match o {
                Out::Remove { path } => {
                    let mut at: Vec<String> = path.split('/').map(String::from).collect();
                    let name = at.pop().unwrap_or_default();
                    let r = match (&embeds, window.embed_token()) {
                        (Some(e), Some(w)) => pergola::files::remove(e, w, REMOVE_SLOT, limen::picker::Folder::Pictures, &at, &name).map_err(|e| format!("{e:?}")),
                        _ => Err("Files can't be asked: Limen isn't running".into()),
                    };
                    match r {
                        Ok(embed) => removing = Some((embed, path)),
                        Err(why) => run.removed(&path, Err(why)),
                    }
                }
                Out::Walk => {
                    if let Some(r) = run.root().and_then(|r| r.try_clone().ok()) {
                        walker(r, tx.clone(), dirty.clone());
                    }
                }
                Out::ShowInFiles { at, name, press } => {
                    let r = match (&embeds, window.embed_token()) {
                        (Some(e), Some(w)) => pergola::files::show_at(e, w, SHOW_SLOT, limen::picker::Folder::Pictures, &at, &name, press).map_err(|e| format!("{e:?}")),
                        _ => Err("Limen isn't running".into()),
                    };
                    match r {
                        Ok(embed) => {
                            if let (Some(old), Some(e)) = (showing.replace(embed), &embeds) {
                                let _ = e.borrow_mut().detach_embed(old);
                            }
                        }
                        Err(why) => {
                            eprintln!("atrium-photos: not shown in Files: {why}");
                            run.say(format!("Not shown in Files: {why}"));
                        }
                    }
                }
            }
        }
        if let Some(e) = embeds.as_ref().filter(|_| showing.is_some() || removing.is_some()) {
            loop {
                // The borrow ends before `shown` borrows again.
                let ev = e.borrow_mut().poll(Duration::from_millis(0));
                let Ok(Some(ev)) = ev else { break };
                if let Some((embed, path)) = removing.clone() {
                    if let Some(answer) = pergola::files::removed(e, embed, &ev) {
                        removing = None;
                        match &answer {
                            Ok(true) => eprintln!("atrium-photos: Files deleted a picture on the person's press"),
                            Ok(false) => eprintln!("atrium-photos: the person kept the picture"),
                            Err(why) => eprintln!("atrium-photos: not deleted: {why}"),
                        }
                        run.removed(&path, answer);
                        continue;
                    }
                }
                let Some(embed) = showing else { continue };
                if let Some(answer) = pergola::files::shown(e, embed, &ev) {
                    showing = None;
                    match answer {
                        Ok(()) => eprintln!("atrium-photos: Files is showing the picture"),
                        Err(why) => {
                            eprintln!("atrium-photos: not shown in Files: {why}");
                            run.say(format!("Not shown in Files: {why}"));
                        }
                    }
                    break;
                }
            }
        }
        run.settle();
    }
}
