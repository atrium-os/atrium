//! sigillum-ui: Sigillum's trusted sheets (docs/spec/sigillum.md §7.2).
//!
//! Runs as `_sigillum-ui` (65030). It connects to `sigillumd`'s UI socket
//! (which serves only this uid), opens one dialog window per sheet on
//! frescod, and answers with presses, PINs and passcodes. Every choice but
//! Cancel is first spent with frescod as an `IDENTITY` press in the sheet's
//! own window; one frescod refuses never reaches `sigillumd`.
//!
//! Environment (defaults in brackets):
//!   SIGILLUM_UI_SOCKET    [/atrium/sockets/sigillum-ui/ui.sock]
//!   FRESCO_SOCKET         [fresco-client's default]
//!   FRESCO_ACTIVATION     [/var/run/atrium/fresco-activation.sock]

#![deny(clippy::undocumented_unsafe_blocks)]

use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use fresco_client::{Connection, Event};
use fresco_protocol::{WindowHints, WmRole};
use pergola::theme::Semantic;
use sigillum_proto::ui::{self, FromUi, ToUi};
use sigillum_proto::{read_msg, write_msg};
use sigillum_ui::gate::{self, Frescod};
use sigillum_ui::sheet::{Do, State};
use sigillum_ui::{keymap, view};

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

fn harden() -> std::io::Result<()> {
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscalls on this process with valid arguments.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_os = "freebsd")]
    {
        let mut arg: libc::c_int = libc::PROC_TRACE_CTL_DISABLE;
        // SAFETY: `arg` is a valid writable `c_int` for `PROC_TRACE_CTL` on the current process (`P_PID`, 0).
        if unsafe { libc::procctl(libc::P_PID, 0, libc::PROC_TRACE_CTL, &mut arg as *mut _ as *mut libc::c_void) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

struct Open {
    win: Connection,
    window_id: u32,
    window_token: Option<[u8; 16]>,
    font: view::Font,
    theme: Semantic,
    state: State,
    /// The window's size in points.
    size: (f32, f32),
    scale: view::Scale,
    dirty: bool,
}

struct Ctx {
    out: UnixStream,
    gate: Frescod,
    me: u32,
}

impl Ctx {
    fn send(&mut self, m: &FromUi) -> bool {
        write_msg(&mut self.out, m, ui::MAX_MESSAGE).is_ok()
    }

    /// Carry out a sheet's `Do`s; false if sigillumd is gone.
    fn run(&mut self, o: &mut Open, dos: Vec<Do>) -> bool {
        let mut queue: std::collections::VecDeque<Do> = dos.into();
        while let Some(d) = queue.pop_front() {
            match d {
                Do::Redraw => o.dirty = true,
                Do::Send(m) => {
                    if !self.send(&m) {
                        return false;
                    }
                }
                Do::Spend { choice, token } => {
                    let ok = o.window_token.is_some_and(|window| self.gate.identity(token, self.me, window));
                    queue.extend(o.state.spent(choice, ok));
                }
            }
        }
        true
    }
}

fn open(fresco: &str, msg: ToUi) -> std::io::Result<Open> {
    let ToUi::Show { key, sheet, devices } = msg else { unreachable!() };
    let mut win = Connection::connect(fresco)?;
    // Sized from the system text size (resolution-independence.md §6) and
    // themed from the system appearance (atrium-visual-language.md §15).
    let appearance = win.appearance().ok();
    let text = appearance.map(|a| a.text_scale()).unwrap_or(1.0);
    let theme = appearance.map(|a| pergola::window::theme_for(&a)).unwrap_or(Semantic::LIGHT);
    let state = State::new(key, sheet, devices);
    let (w, h) = view::size(&state, text);
    let hints = WindowHints { role: Some(WmRole::Dialog), server_decorations: Some(false), min_size: Some(pt(w, h)), ..Default::default() };
    let window_id = win.window_create(w.ceil() as u32, h.ceil() as u32, "Sigillum", hints)?;
    win.set_default_window(window_id as u16);
    let font = view::Font::open(&mut win);
    let scale = view::Scale { k: win.window_scale(window_id), text };
    Ok(Open { win, window_id, window_token: None, font, theme, state, size: (w, h), scale, dirty: true })
}

fn pt(w: f32, h: f32) -> (u32, u32) {
    (w.ceil() as u32, h.ceil() as u32)
}

fn main() -> ExitCode {
    if let Err(e) = harden() {
        eprintln!("sigillum-ui: harden: {e}");
        return ExitCode::FAILURE;
    }
    let fresco = std::env::var("FRESCO_SOCKET")
        .unwrap_or_else(|_| fresco_client::default_socket_path().to_string_lossy().into_owned());
    let sock = env("SIGILLUM_UI_SOCKET", ui::SOCKET);
    // Waits on the socket's directory until sigillumd binds (fast-boot.md §7).
    let stream = loop {
        match atrium_listen::connect(&sock, Some(Duration::from_secs(60))) {
            Ok(s) => break s,
            Err(e) => eprintln!("sigillum-ui: {sock}: {e}; still waiting"),
        }
    };
    let (tx, rx) = mpsc::channel::<ToUi>();
    let mut input = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("sigillum-ui: {e}");
            return ExitCode::FAILURE;
        }
    };
    std::thread::spawn(move || {
        while let Ok(Some(m)) = read_msg::<ToUi>(&mut input, ui::MAX_MESSAGE) {
            if tx.send(m).is_err() {
                return;
            }
        }
    });
    let mut cx = Ctx {
        out: stream,
        gate: Frescod::new(env("FRESCO_ACTIVATION", gate::DEFAULT_SOCKET)),
        // SAFETY: getuid cannot fail.
        me: unsafe { libc::getuid() },
    };
    eprintln!("sigillum-ui: serving sheets for sigillumd");
    let mut sheet: Option<Open> = None;

    loop {
        let wait = if sheet.is_some() { 10 } else { 500 };
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(m @ ToUi::Show { .. }) => {
                if let Some(old) = sheet.take() {
                    let mut old = old;
                    let _ = old.win.window_destroy(old.window_id);
                }
                let key = if let ToUi::Show { key, .. } = &m { *key } else { 0 };
                match open(&fresco, m) {
                    Ok(o) => sheet = Some(o),
                    Err(e) => {
                        // No sheet, no ceremony: tell sigillumd at once.
                        eprintln!("sigillum-ui: window: {e}");
                        cx.send(&FromUi::Press { key, choice: sigillum_proto::ui::Choice::Cancel, activation_ok: true });
                    }
                }
            }
            Ok(ToUi::Close { key }) => {
                if sheet.as_ref().is_some_and(|o| o.state.key == key) {
                    let mut o = sheet.take().unwrap();
                    let _ = o.win.window_destroy(o.window_id);
                }
            }
            Ok(m) => {
                if let Some(o) = sheet.as_mut() {
                    let key = match &m {
                        ToUi::AskPin { key, .. } | ToUi::Touch { key, .. } | ToUi::AskPasscode { key, .. } => *key,
                        _ => 0,
                    };
                    if o.state.key == key {
                        let dos = o.state.from_broker(&m);
                        if !cx.run(o, dos) {
                            return ExitCode::FAILURE;
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("sigillum-ui: sigillumd went away");
                return ExitCode::FAILURE;
            }
        }

        let Some(o) = sheet.as_mut() else { continue };
        let mut gone = false;
        loop {
            let ev = match o.win.poll_event() {
                // Laid out in points (resolution-independence.md §3).
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    gone = true;
                    break;
                }
            };
            let dos = match ev {
                Event::EmbedToken { window_id, token } if window_id == o.window_id => {
                    o.window_token = Some(token);
                    Vec::new()
                }
                Event::Resized { width, height, scale, .. } => {
                    o.size = (width, height);
                    if scale > 0.0 {
                        o.scale.k = scale;
                    }
                    vec![Do::Redraw]
                }
                Event::Appearance(a) => {
                    let theme = pergola::window::theme_for(&a);
                    let mut changed = false;
                    if theme != o.theme {
                        o.theme = theme;
                        changed = true;
                    }
                    if a.text_scale() != o.scale.text {
                        o.scale.text = a.text_scale();
                        let (w, h) = view::size(&o.state, o.scale.text);
                        let hints = WindowHints { role: Some(WmRole::Dialog), server_decorations: Some(false), min_size: Some(pt(w, h)), ..Default::default() };
                        let _ = o.win.window_set_hints(o.window_id, hints);
                        changed = true;
                    }
                    if changed { vec![Do::Redraw] } else { Vec::new() }
                }
                Event::Key { hid_usage, pressed: true, repeat, modifiers, activation, .. } => {
                    let k = keymap::decode(hid_usage, modifiers);
                    // A held Enter must not press twice.
                    if repeat && k == keymap::Key::Enter {
                        Vec::new()
                    } else {
                        o.state.key(k, activation)
                    }
                }
                Event::PointerButton { x, y, pressed: true, activation, .. } => match view::hit(&o.state, o.size.0, o.size.1, o.scale.text, x, y) {
                    Some(i) => o.state.click(i, activation),
                    None => Vec::new(),
                },
                Event::CloseRequested { .. } => o.state.key(keymap::Key::Escape, [0; 16]),
                _ => Vec::new(),
            };
            if !cx.run(o, dos) {
                return ExitCode::FAILURE;
            }
        }
        if gone {
            // frescod went away: the sheet can't be seen, so cancel.
            let key = o.state.key;
            sheet = None;
            cx.send(&FromUi::Press { key, choice: sigillum_proto::ui::Choice::Cancel, activation_ok: true });
            continue;
        }
        if o.dirty {
            o.dirty = false;
            if let Err(e) = view::draw(&mut o.win, o.font, o.theme, &o.state, o.size.0, o.size.1, o.scale) {
                eprintln!("sigillum-ui: draw: {e}");
            }
        }
    }
}
