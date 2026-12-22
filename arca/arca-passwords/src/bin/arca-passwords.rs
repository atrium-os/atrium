//! Passwords' binary: the window, kept out of every picture of the screen,
//! and one thread that makes the window's arcad requests in turn (a Show
//! may wait on Sigillum's sheet for minutes; the window keeps drawing).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use arca_passwords::arca::{Arca, Fail};
use arca_passwords::site_words;
use arca_passwords::ui::{Effect, Msg, PasswordsView, Run};
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(100);
const W: u32 = 900;
const H: u32 = 600;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("arca-passwords: {msg}");
    std::process::exit(1)
}

/// Run the window's requests one after another on one connection, made
/// again if arcad went away.
fn worker(rx: mpsc::Receiver<Effect>, tx: mpsc::Sender<Msg>, wake: Arc<AtomicBool>) {
    let mut arca: Option<Arca<std::os::unix::net::UnixStream>> = None;
    for e in rx {
        let conn = match arca.as_mut() {
            Some(a) => a,
            None => match Arca::connect() {
                Ok(a) => arca.insert(a),
                Err(err) => {
                    let why = Fail::Io(err).words();
                    let m = match e {
                        Effect::Refresh => Msg::Listed(Err(why)),
                        Effect::Reveal(id) => Msg::Revealed { id, got: Err(why) },
                        _ => Msg::Done(Err(why)),
                    };
                    if tx.send(m).is_err() {
                        return;
                    }
                    wake.store(true, Ordering::Release);
                    continue;
                }
            },
        };
        let mut broken = false;
        let mut note = |f: &Fail| {
            broken |= matches!(f, Fail::Io(_) | Fail::Bad(_));
            f.words()
        };
        let msgs = match e {
            Effect::Refresh => vec![
                Msg::Listed(conn.list().map_err(|f| note(&f))),
                Msg::DeletedListed(conn.deleted().map_err(|f| note(&f))),
                Msg::Passkeys(conn.passkeys().map_err(|f| note(&f))),
            ],
            Effect::Reveal(id) => vec![Msg::Revealed { id, got: conn.reveal(&id).map_err(|f| note(&f)) }],
            Effect::Delete(id) => vec![Msg::Done(conn.delete(&id).map(|()| "Moved to Recently Deleted".to_string()).map_err(|f| note(&f)))],
            Effect::Restore(id) => vec![Msg::Done(conn.restore(&id).map(|()| "Put back".to_string()).map_err(|f| note(&f)))],
            Effect::DeletePasskey(id) => vec![Msg::Done(conn.delete_passkey(&id).map(|()| "Passkey deleted".to_string()).map_err(|f| note(&f)))],
            Effect::Set { id, site, account, strong } => {
                let said = match (id.is_some(), strong) {
                    (false, _) => format!("Saved a strong password for {}", site_words(&site)),
                    (true, true) => "New password saved; the old one is in Recently Deleted".to_string(),
                    (true, false) => "Saved".to_string(),
                };
                vec![Msg::Done(conn.set(id.as_ref(), &site, &account, strong).map(|_| said).map_err(|f| note(&f)))]
            }
        };
        if broken {
            arca = None;
        }
        for m in msgs {
            if tx.send(m).is_err() {
                return;
            }
        }
        wake.store(true, Ordering::Release);
    }
}

fn main() {
    let dark = std::env::args().skip(1).any(|a| a == "--dark");
    let mut window = Window::open(&WindowDesc::new("Passwords", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    // No screenshot, recording or remote view shows this window.
    let wid = window.id();
    if let Err(e) = window.connection().window_capture_exclude(wid) {
        die(format_args!("frescod would not keep the window out of screen pictures: {e}"));
    }
    let dirty = Arc::new(AtomicBool::new(true));
    let copier: arca_passwords::ui::Copier = Arc::new(|b: &[u8]| {
        pergola::clipboard::copy_formats(&[("text/plain", b)], true).map_err(|e| match e {
            pergola::clipboard::Error::NoGesture => "it wasn't asked for with a press".to_string(),
            pergola::clipboard::Error::Refused { .. } => "the clipboard refused it".to_string(),
            pergola::clipboard::Error::Unavailable(_) => "the clipboard isn't running".to_string(),
        })
    });
    let view = PasswordsView::new((window.width as f32, window.height as f32), dirty.clone(), copier);
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let mut run = Run::new(view.clone());

    let (etx, erx) = mpsc::channel::<Effect>();
    let (mtx, mrx) = mpsc::channel::<Msg>();
    {
        let wake = dirty.clone();
        let tx = mtx.clone();
        std::thread::spawn(move || worker(erx, tx, wake));
    }
    // Links that open this window on a sign-in (`[[links]]`, through
    // Monstrator and portcullisd; passwords.md §12.3).
    match atrium_open::Channel::connect() {
        Ok(Some(mut ch)) => {
            let (tx, wake) = (mtx.clone(), dirty.clone());
            std::thread::spawn(move || loop {
                match ch.recv_any(None) {
                    Ok(Some(atrium_open::Message::Link(url))) => match arca_passwords::item_link(&url) {
                        Some(id) => {
                            if tx.send(Msg::Opened(id)).is_err() {
                                return;
                            }
                            wake.store(true, Ordering::Release);
                        }
                        None => eprintln!("arca-passwords: a link refused: not a sign-in link"),
                    },
                    Ok(Some(_)) => eprintln!("arca-passwords: refused: Passwords opens no files"),
                    Ok(None) | Err(_) => return,
                }
            });
        }
        Ok(None) => {}
        Err(e) => eprintln!("arca-passwords: no link channel: {e}"),
    }
    drop(mtx);
    let _ = etx.send(Effect::Refresh);
    let mut was_visible = true;

    loop {
        let keys = view.clone();
        let step = window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev)));
        match step {
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        let visible = window.is_visible();
        if !visible {
            run.hidden();
        } else if !was_visible {
            // Back on screen: read again, the store may have changed.
            let _ = etx.send(Effect::Refresh);
        }
        was_visible = visible;
        let size = (window.width as f32, window.height as f32);
        if view.size.get() != size {
            view.size.set(size);
        }
        while let Ok(m) = mrx.try_recv() {
            for e in run.msg(m) {
                let _ = etx.send(e);
            }
        }
        for a in view.take_actions() {
            for e in run.action(a) {
                let _ = etx.send(e);
            }
        }
        run.tick(Instant::now());
    }
}
