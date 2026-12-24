//! atrium-music: Music, the persona's Music folder as a library
//! (docs/spec/music.md).
//!
//! portcullisd mounts the persona's Music read-only at `/atrium/home/Music`
//! when the person allowed `music`. This process walks it (no link
//! followed) and never reads a song's bytes itself: each song's
//! descriptor goes to a fresh `atrium-music-worker` (Capsicum, one job),
//! for its tags or to play it into a ring this process copies to a Lyra
//! stream of role Music. The index lives in Music's own data
//! (`$HOME/.local/share/atrium-music`), in the persona's key group.
//!
//!   atrium-music [--dark] [--music DIR]
//!
//! The worker is `atrium-music-worker` beside this binary, or
//! `ATRIUM_MUSIC_WORKER`; the sound socket `ATRIUM_AUDIO_SOCKET`.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use atrium_library::{open_found, Found};
use atrium_music::library::walk;
use atrium_music::play::{Deck, Happened, Lyra, AUDIO_SOCKET};
use atrium_music::ui::{Msg, MusicView, Out, Run};
use atrium_music::worker::{self, Failed, Playing};
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 960;
const H: u32 = 640;
const MUSIC: &str = "/atrium/home/Music";

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-music: {msg}");
    std::process::exit(1)
}

fn data_dir() -> Option<PathBuf> {
    let d = PathBuf::from(std::env::var_os("HOME")?).join(".local/share/atrium-music");
    std::fs::create_dir_all(&d).ok()?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
    Some(d)
}

fn worker_exe() -> PathBuf {
    if let Some(p) = std::env::var_os("ATRIUM_MUSIC_WORKER") {
        return PathBuf::from(p);
    }
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("atrium-music-worker"))).unwrap_or_else(|| PathBuf::from("atrium-music-worker"))
}

/// Tags jobs, one at a time, on their own thread.
fn tagger(root: OwnedFd, exe: PathBuf, jobs: mpsc::Receiver<Found>, out: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    while let Ok(f) = jobs.recv() {
        let got = match open_found(&root, &f) {
            Ok(file) => worker::tags(&exe, &file).map(|(t, _cover)| t).map_err(|e| e.to_string()),
            Err(e) => Err(format!("not opened: {e}")),
        };
        // The words only: names stay out of the system's log.
        if let Err(why) = &got {
            eprintln!("atrium-music: a song refused: {why}");
        }
        if out.send(Msg::Tagged { path: f.path, got }).is_err() {
            return;
        }
        wake.store(true, Ordering::Release);
    }
}

fn walker(root: OwnedFd, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let w = walk(&root);
        let _ = tx.send(Msg::Walked(w));
        wake.store(true, Ordering::Release);
    });
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");
    let music = args.iter().position(|a| a == "--music").and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| MUSIC.into());
    let socket = std::env::var("ATRIUM_AUDIO_SOCKET").unwrap_or_else(|_| AUDIO_SOCKET.into());
    let exe = worker_exe();

    let mut window = Window::open(&WindowDesc::new("Music", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let view = MusicView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let root = rustix::fs::open(music.as_str(), rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC, rustix::fs::Mode::empty())
        .map_err(|e| eprintln!("atrium-music: no Music folder at {music}: {e}"))
        .ok();
    let (tx, rx) = mpsc::channel();
    let (jobs_tx, jobs_rx) = mpsc::channel::<Found>();
    if let Some(r) = root.as_ref().and_then(|r| r.try_clone().ok()) {
        let (tx, wake, exe) = (tx.clone(), dirty.clone(), exe.clone());
        std::thread::spawn(move || tagger(r, exe, jobs_rx, tx, wake));
    }
    let mut run = Run::new(view.clone(), root.is_some(), data_dir());
    if let Some(r) = root.as_ref().and_then(|r| r.try_clone().ok()) {
        walker(r, tx.clone(), dirty.clone());
    }
    let mut deck: Deck<Lyra, Playing> = Deck::new(Vec::new(), 0);
    let mut paused = true;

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
        if run.view.size.get() != (window.width, window.height) {
            run.view.size.set((window.width, window.height));
        }
        while let Ok(m) = rx.try_recv() {
            run.msg(m);
        }
        for a in run.view.take_actions() {
            run.action(a);
        }
        let mut changed = false;
        for o in std::mem::take(&mut run.outbox) {
            match o {
                Out::Tags(f) => {
                    let _ = jobs_tx.send(f);
                }
                Out::Walk => {
                    if let Some(r) = root.as_ref().and_then(|r| r.try_clone().ok()) {
                        walker(r, tx.clone(), dirty.clone());
                    }
                }
                Out::Play { queue, at } => {
                    deck.replace(queue.into_iter().map(PathBuf::from).collect(), at);
                    paused = false;
                    changed = true;
                }
                Out::PlayPause => {
                    paused = !paused;
                    if paused {
                        if let Some(o) = deck.out_mut() {
                            let _ = o.pause();
                        }
                    }
                    changed = true;
                }
                Out::Next => {
                    deck.jump(deck.at() + 1);
                    changed = true;
                }
                Out::Previous => {
                    deck.jump(deck.at().saturating_sub(1));
                    changed = true;
                }
            }
        }
        if !paused {
            let index = &run.index;
            let mut open = |p: &PathBuf| -> Result<Playing, Failed> {
                let song = p.to_str().and_then(|p| index.songs.get(p)).ok_or(Failed::Broke("not in the library"))?;
                let root = root.as_ref().ok_or(Failed::Broke("no Music folder"))?;
                let file = open_found(root, &song.found()).map_err(|_| Failed::Broke("the file changed"))?;
                Playing::start(&exe, &file, 0)
            };
            let mut out = |rate, channels| Lyra::open(&socket, rate, channels);
            let mut refused = None;
            for h in deck.pump(&mut open, &mut out) {
                match h {
                    Happened::Started(_) => changed = true,
                    Happened::Refused(_, why) => {
                        eprintln!("atrium-music: a song didn't play: {why}");
                        refused = Some(format!("A song didn't play: {why}"));
                        changed = true;
                    }
                    Happened::End => {
                        if !paused {
                            paused = true;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let now = deck.song(deck.at()).and_then(|p| p.to_str()).map(String::from);
                run.now_playing(now, !paused, refused);
            }
        } else if changed {
            let now = deck.song(deck.at()).and_then(|p| p.to_str()).map(String::from);
            run.now_playing(now, false, None);
        }
    }
}
