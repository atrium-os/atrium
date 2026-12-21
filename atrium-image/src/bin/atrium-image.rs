//! atrium-image: Image, Atrium's picture viewer (docs/spec/image-viewer.md).
//!
//! Started by portcullisd when the person opens a picture in Files, or from
//! Applications. Each picture arrives on the document channel as one
//! read-only descriptor (opening-files.md §6.2); this process never reads
//! its bytes. A decoder thread hands the descriptor to the system's image
//! decoder (`org.atrium.image-decode`, a jail with no capability) and gets
//! back checked RGBA, decoded at the size the screen needs.
//!
//!   atrium-image                  # the app: pictures from the document channel
//!   atrium-image [--dark] FILE…   # in a workspace: these pictures too
//!   atrium-image --info FILE…     # no window: each picture's own size and type
//!
//! Off Atrium the decoder is a plain child:
//! `ATRIUM_WORKERS=local ATRIUM_DECODER_IMAGE=path/to/atrium-image-decode`.

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use std::io::{Seek, SeekFrom};

use atrium_assets::WorkerError;
use atrium_image::ui::{ImageView, Job, Msg, Near, Run};
use atrium_image::{sniff, Answer, Pixels, DECODE_SIDE};
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 1024;
const H: u32 = 720;
/// The most bytes read to tell a command-line file's type.
const HEAD: u64 = 64;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-image: {msg}");
    std::process::exit(1)
}

/// The decoder thread: one session with the system's decoder, started
/// again if it breaks. A job for a picture no longer near the shown one is
/// passed over, so the one the person stopped on doesn't wait behind them.
fn decoder(jobs: mpsc::Receiver<Job>, near: Near, out: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    let mut session: Option<atrium_assets::Decoder> = None;
    while let Ok(mut job) = jobs.recv() {
        let wanted = near.lock().map(|n| n.contains(&job.id)).unwrap_or(true);
        let m = if wanted {
            // The decoder reads from the start; a dup shares the offset, so
            // put it there too for one that doesn't.
            let _ = job.file.seek(SeekFrom::Start(0));
            Msg::Decoded { id: job.id, got: decode_one(&mut session, job.file, job.max_width, job.max_height) }
        } else {
            Msg::Skipped { id: job.id }
        };
        if out.send(m).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    }
}

fn decode_one(session: &mut Option<atrium_assets::Decoder>, file: File, w: u32, h: u32) -> Result<Answer, String> {
    if session.is_none() {
        *session = Some(atrium_assets::Decoder::new().map_err(|e| format!("no decoder: {e:?}"))?);
    }
    let d = session.as_mut().ok_or("no decoder")?;
    match d.decode_sized(file, w.clamp(1, DECODE_SIDE), h.clamp(1, DECODE_SIDE)) {
        Ok((p, natural)) => {
            // A decoder older than DecodeSized gives no natural size: the
            // decoded size stands in, so Actual Size is the fitted picture.
            let natural = natural.unwrap_or((p.width, p.height));
            let pixels = Pixels::new(p.width, p.height, p.rgba).ok_or("the decoder's answer doesn't add up")?;
            Ok(Answer { pixels, natural })
        }
        Err(atrium_assets::Error::Decoder(WorkerError::Worker(why))) => Err(why),
        Err(e) => {
            // The session itself broke (crashed, timed out, a bad answer):
            // start a fresh one next time. A refusal above keeps it.
            *session = None;
            Err(match e {
                atrium_assets::Error::Decoder(w) => w.to_string(),
                other => format!("{other:?}"),
            })
        }
    }
}

/// A picture named on the command line: its name and type.
fn open_path(path: &str) -> Result<(String, String, File), String> {
    let mut f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let mut head = Vec::new();
    (&mut f).take(HEAD).read_to_end(&mut head).map_err(|e| format!("{path}: {e}"))?;
    let name = std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.into());
    let mime = sniff(&name, &head).to_string();
    // The decoder reads from the start; a fresh descriptor is simplest.
    let f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    Ok((name, mime, f))
}

fn info(paths: &[String]) {
    let mut session = None;
    let mut failed = false;
    for p in paths {
        // A small box: only the picture's own size is wanted.
        match open_path(p).and_then(|(name, mime, f)| decode_one(&mut session, f, 64, 64).map(|a| (name, mime, a))) {
            Ok((name, mime, a)) => {
                println!("{name}: {} × {}, {}", a.natural.0, a.natural.1, atrium_image::kind_words(&mime));
            }
            Err(e) => {
                failed = true;
                eprintln!("{p}: {e}");
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}

/// The document channel: files the person opens in Files.
fn opener(tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    let mut channel = match atrium_open::Channel::connect() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("atrium-image: the document channel: {e}");
            return;
        }
    };
    while let Ok(next) = channel.recv(None) {
        if let Some(o) = next {
            if tx.send(Msg::Opened { name: o.name, mime: o.mime, file: o.file }).is_err() {
                return;
            }
            wake.store(true, Ordering::Release);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--info") {
        if args.len() < 2 {
            die("--info FILE…");
        }
        return info(&args[1..]);
    }
    let dark = args.iter().any(|a| a == "--dark");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    let mut window = Window::open(&WindowDesc::new("Image", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let view = ImageView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }

    let (tx, rx) = mpsc::channel();
    let (jobs_tx, jobs_rx) = mpsc::channel();
    let near: Near = Arc::default();
    {
        let (tx, wake, near) = (tx.clone(), dirty.clone(), near.clone());
        std::thread::spawn(move || decoder(jobs_rx, near, tx, wake));
    }
    for p in files {
        match open_path(p) {
            Ok((name, mime, file)) => {
                let _ = tx.send(Msg::Opened { name, mime, file });
            }
            Err(e) => eprintln!("atrium-image: {e}"),
        }
    }
    {
        let (tx, wake) = (tx.clone(), dirty.clone());
        std::thread::spawn(move || opener(tx, wake));
    }
    drop(tx);

    let mut run = Run::new(view.clone(), jobs_tx, near, window.scale());
    loop {
        let keys = run.view.clone();
        match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => return,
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
        run.settle();
    }
}
