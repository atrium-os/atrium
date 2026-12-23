//! Taking a picture (screenshot.md §3.2): the overlay the person answers,
//! frescod's capture, and the hand-off to portcullisd. The rules for who
//! may ask and when are in [`crate::capture`]; this is the doing.
//!
//! Pictures are asked for on a window-management connection of their own,
//! so forum-wm's layout connection never waits behind one. Every picture
//! is for one persona: other personas' windows are grey in it.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fresco_client::{Connection, Event};
use fresco_protocol::{RectParams, WindowHints, WmCaptureWhat, WmRole, WmSurfaceInfo, WM_CAPTURE_MAX_KEEP};
use portcullis_peer::AppRegistry;

use crate::capture::{self, Button, Caller, Guard, Layout, Rect};

/// Who the picture is for.
#[derive(Debug, Clone)]
pub enum For {
    /// The app instance that asked.
    App(Caller),
    /// The person's Screenshot app in a persona (`None`: Personal): the
    /// keys, and the `screenshot` command.
    Screenshot { persona: Option<String> },
}

impl For {
    fn persona(&self) -> Option<&str> {
        match self {
            For::App(c) => c.persona.as_deref(),
            For::Screenshot { persona } => persona.as_deref(),
        }
    }
}

/// What the picture is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// A window and the uid that owns it (frescod refuses another owner).
    Window(u32, u32),
    Screen,
}

/// How an ask ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Taken { width: u32, height: u32 },
    Cancelled,
    /// The asking app went away, or another overlay is up.
    Withdrawn,
    Failed(String),
}

/// Whose a window is, as the launch registry says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// An app instance, in a persona (`None`: Personal).
    App(Option<String>),
    /// A part of the session (the bar, the dock, the shelf, forum-wm).
    Session,
    /// Not in the registry (system services, or no uid).
    Unknown,
}

/// One overlay at a time, whoever asks.
static UP: Mutex<()> = Mutex::new(());

/// How long the overlay waits between looks at its input.
const TICK: Duration = Duration::from_millis(16);
/// The longest wait for frescod to have taken the overlay down.
const SETTLE: Duration = Duration::from_millis(120);
/// Then frames for it to draw the screen without it.
const FRAMES: Duration = Duration::from_millis(34);

/// The launch registry, read now.
pub fn registry() -> AppRegistry {
    let path = std::env::var("FORUM_CAPTURE_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
    AppRegistry::load(&path).unwrap_or_default()
}

/// Whose `uid` is, by `r`.
pub fn owner_in(r: &AppRegistry, uid: u32) -> Owner {
    if uid == 0 {
        Owner::Unknown
    } else if r.is_session(uid) {
        Owner::Session
    } else {
        match r.persona(uid) {
            Some(p) => Owner::App(p.map(String::from)),
            None => Owner::Unknown,
        }
    }
}

/// The window-management connection pictures are taken on.
pub fn connect() -> io::Result<Connection> {
    let c = Connection::connect(&fresco_client::default_wm_socket_path())?;
    c.set_read_timeout(Some(Duration::from_secs(3)))?;
    Ok(c)
}

/// The app's window: its topmost document. `surfaces` are bottom to top
/// as frescod lists them.
pub fn window_of(surfaces: &[WmSurfaceInfo], uid: u32) -> Option<&WmSurfaceInfo> {
    surfaces.iter().rev().find(|s| s.owner_uid == uid && uid != 0 && s.role == WmRole::Document)
}

/// The windows that may show in a picture for `to`; frescod greys every
/// other client window, one that maps after this look included. Kept: the
/// session's background, and windows of `to`'s persona. For the person's
/// own pictures also the session's windows (the bar, the dock) and toasts.
/// Windows the registry can't place in a persona are grey, so a window
/// whose persona is unknown never lands in another persona's picture.
/// More than frescod takes is refused, not cut short.
pub fn keep_for(surfaces: &[WmSurfaceInfo], to: &For, owner_of: &dyn Fn(u32) -> Owner) -> Result<Vec<u32>, String> {
    let persona = to.persona();
    let own = matches!(to, For::Screenshot { .. });
    let keep: Vec<u32> = surfaces
        .iter()
        .filter(|s| {
            match owner_of(s.owner_uid) {
                    Owner::App(p) => p.as_deref() == persona && !matches!(s.role, WmRole::Notification | WmRole::Chrome),
                    // The desktop's background is the session's; an app
                    // may declare the role too, and is judged as an app.
                    Owner::Session => own || s.role == WmRole::Background,
                    Owner::Unknown => own && s.role == WmRole::Notification,
                }
        })
        .map(|s| s.surface_id)
        .collect();
    if keep.len() > WM_CAPTURE_MAX_KEEP {
        return Err(format!("{} windows on screen, more than {WM_CAPTURE_MAX_KEEP}", keep.len()));
    }
    Ok(keep)
}

/// Take `choice` now, showing only the windows `keep` names.
pub fn take(wm: &mut Connection, choice: Choice, keep: Vec<u32>) -> Result<(u32, u32, OwnedFd), String> {
    let what = match choice {
        Choice::Window(id, owner) => WmCaptureWhat::Surface(id, owner),
        Choice::Screen => WmCaptureWhat::Screen,
    };
    wm.wm_capture(what, keep).map_err(|e| format!("frescod: {e}"))?
}

/// Hand the picture to portcullisd for `instance` of `app` in `persona`
/// (no instance: the person's Screenshot); the app's name, or why not.
pub fn deliver(instance: Option<u32>, app: &str, persona: Option<&str>, width: u32, height: u32, fd: &OwnedFd) -> Result<String, String> {
    use portcullis_ipc::{read_response, round_trip, send_fds, Request, Response, PROTO_VERSION, SOCKET_PATH};
    let path = std::env::var("PORTCULLIS_SOCKET").unwrap_or_else(|_| SOCKET_PATH.into());
    let mut s = UnixStream::connect(&path).map_err(|e| format!("the app launcher isn't reachable ({e})"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { .. }) => {}
        Ok(r) => return Err(format!("the app launcher answered {r:?}")),
        Err(e) => return Err(format!("the app launcher: {e}")),
    }
    let req = Request::DeliverPicture { instance, app: app.into(), persona: persona.map(String::from), width, height };
    match round_trip(&mut s, &req).map_err(|e| e.to_string())? {
        Response::ReadyForFds => {}
        Response::Error { message } => return Err(message),
        r => return Err(format!("an odd answer: {r:?}")),
    }
    send_fds(&s, &[fd.as_raw_fd()]).map_err(|e| e.to_string())?;
    match read_response(&mut s).map_err(|e| e.to_string())? {
        Response::Opened { app, .. } => Ok(app),
        Response::Error { message } => Err(message),
        r => Err(format!("an odd answer: {r:?}")),
    }
}

/// Which Print Screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Print {
    /// The screen at once.
    Screen,
    /// The focused window at once.
    Window,
    /// The overlay.
    Choose,
}

/// Print Screen: the person's own picture, for Screenshot in the persona
/// of the focused window (Personal when that is no app's).
pub fn print(kind: Print, focused: Option<u32>) -> Ended {
    let mut wm = match connect() {
        Ok(c) => c,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let surfaces = match wm.wm_enumerate() {
        Ok(s) => s,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let r = registry();
    let window = focused.and_then(|f| surfaces.iter().find(|s| s.surface_id == f));
    let persona = match window.map(|w| owner_in(&r, w.owner_uid)) {
        Some(Owner::App(p)) => p,
        _ => None,
    };
    let to = For::Screenshot { persona };
    match kind {
        Print::Choose => {
            drop(wm);
            let deadline = Instant::now() + Duration::from_secs(forum_ctl::CAPTURE_ASK_SECS);
            ask(to, forum_ctl::CaptureMode::Area, deadline, &|| true, &|| true, None)
        }
        _ => {
            let Ok(_up) = UP.try_lock() else { return Ended::Withdrawn };
            let choice = match (kind, window) {
                (Print::Window, Some(w)) if w.owner_uid != 0 => Choice::Window(w.surface_id, w.owner_uid),
                _ => Choice::Screen,
            };
            finish(&mut wm, choice, &to, None, &|| true, None)
        }
    }
}

/// Take the picture, kept to a fresh look at what is on screen, and hand
/// it over if `still()`.
fn finish(wm: &mut Connection, choice: Choice, to: &For, instance: Option<u32>, still: &dyn Fn() -> bool, back: Option<Back>) -> Ended {
    let surfaces = match wm.wm_enumerate() {
        Ok(s) => s,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let r = registry();
    let keep = match keep_for(&surfaces, to, &|uid| owner_in(&r, uid)) {
        Ok(k) => k,
        Err(e) => return Ended::Failed(e),
    };
    let (width, height, fd) = match take(wm, choice, keep) {
        Ok(t) => t,
        Err(e) => return Ended::Failed(e),
    };
    // R-L2: the picture goes nowhere unless the app that asked is still
    // the one waiting.
    if !still() {
        return Ended::Withdrawn;
    }
    let app = match (hand(to, back.is_some()), back) {
        (Hand::Back, Some(back)) => {
            return match back(width, height, &fd) {
                Ok(()) => {
                    eprintln!("forum-wm: capture: a {width} x {height} picture went back to a workspace");
                    Ended::Taken { width, height }
                }
                Err(e) => Ended::Failed(e),
            };
        }
        (Hand::Portcullis(app), _) => app,
        (Hand::Back | Hand::Nowhere, _) => return Ended::Failed("a workspace's picture has nowhere to go".into()),
    };
    match deliver(instance, app, to.persona(), width, height, &fd) {
        Ok(app) => {
            eprintln!("forum-wm: capture: a {width} x {height} picture went to {app}{}", to.persona().map(|p| format!(" ({p})")).unwrap_or_default());
            Ended::Taken { width, height }
        }
        Err(e) => Ended::Failed(e),
    }
}

/// Where a picture for `to` goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hand<'a> {
    /// Back on the asking connection (a workspace, which has no document
    /// channel).
    Back,
    /// To this app, through portcullisd.
    Portcullis(&'a str),
    /// Nowhere: a workspace's picture with no connection to go back on
    /// never goes to portcullisd or anyone else.
    Nowhere,
}

pub fn hand(to: &For, has_back: bool) -> Hand<'_> {
    match to {
        For::App(c) if c.workspace().is_some() => if has_back { Hand::Back } else { Hand::Nowhere },
        For::App(c) => Hand::Portcullis(c.app_id.as_str()),
        For::Screenshot { .. } => Hand::Portcullis(SCREENSHOT),
    }
}

/// The person's Screenshot app.
pub const SCREENSHOT: &str = "org.atrium.screenshot";

/// Whether the app's end of `s` is still open.
pub fn still_open(s: &UnixStream) -> bool {
    let mut b = [0u8; 1];
    // SAFETY: a one-byte buffer of ours; MSG_PEEK | MSG_DONTWAIT neither
    // consumes nor blocks.
    let n = unsafe { libc::recv(s.as_raw_fd(), b.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n > 0 || (n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock)
}

/// Show the overlay for `to` and take what the person chooses, until
/// `deadline`. `open()` says whether the asker is still waiting (looked at
/// while the overlay is up); before the picture goes anywhere, `open()`
/// again and `same()`, whether a fresh read of the launch registry still
/// names the same app instance for the asker's uid (R-L2).
/// A workspace's picture is handed to `back` (the asking connection)
/// rather than to portcullisd.
pub fn ask(to: For, mode: forum_ctl::CaptureMode, deadline: Instant, open: &dyn Fn() -> bool, same: &dyn Fn() -> bool, back: Option<Back>) -> Ended {
    let Ok(_up) = UP.try_lock() else { return Ended::Withdrawn };
    let mut wm = match connect() {
        Ok(c) => c,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let surfaces = match wm.wm_enumerate() {
        Ok(s) => s,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let info = match wm.display_info() {
        Ok(d) => d,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    let scale = info.scale_milli.max(1) as f32 / 1000.0;
    let screen_px = [0, 0, info.width as i32, info.height as i32];
    let window = match &to {
        For::App(c) => window_of(&surfaces, c.uid).map(|s| (s.surface_id, s.owner_uid, [s.rect.x, s.rect.y, s.rect.w, s.rect.h])),
        For::Screenshot { .. } => None,
    };
    let mut choice = match (mode, window) {
        (forum_ctl::CaptureMode::Screen, _) | (_, None) => Choice::Screen,
        (_, Some((id, owner, _))) => Choice::Window(id, owner),
    };
    let caller = match &to {
        For::App(c) => Some(c.clone()),
        For::Screenshot { .. } => None,
    };
    let mut overlay = match Overlay::show(info.width, info.height, scale) {
        Ok(o) => o,
        Err(e) => return Ended::Failed(format!("the overlay: {e}")),
    };
    let region = |c: Choice| match (c, window) {
        (Choice::Window(..), Some((_, _, r))) => r,
        _ => screen_px,
    };
    // A workspace's ask starts with nothing chosen: Take does nothing
    // until the person presses Screen.
    let mut chosen = capture::starts_chosen(caller.as_ref());
    let mut layout = overlay.draw(region(choice), window.is_some(), caller.as_ref(), choice, chosen);
    let mut guard = Guard::new(Instant::now());
    let pick = loop {
        if Instant::now() >= deadline {
            break None;
        }
        if !open() {
            overlay.close();
            return Ended::Withdrawn;
        }
        let ev = match overlay.conn.poll_event() {
            Ok(Some(ev)) => ev,
            Ok(None) => {
                std::thread::sleep(TICK);
                continue;
            }
            Err(_) => break None,
        };
        match ev {
            Event::PointerMotion { window_id, x, y } if window_id == overlay.wid => {
                let (px, py) = ((x * scale) as i32, (y * scale) as i32);
                guard.motion(Instant::now(), layout.hit(px, py) == Some(Button::Take));
            }
            Event::PointerButton { window_id, x, y, button: 1, pressed: true, activation, .. } if window_id == overlay.wid => {
                let (px, py) = ((x * scale) as i32, (y * scale) as i32);
                let real = capture::real(&activation);
                match layout.hit(px, py) {
                    Some(Button::Take) if chosen && guard.press(Instant::now(), true, real) => break Some(choice),
                    Some(Button::Cancel) if real => break None,
                    Some(Button::Window) if real => {
                        if let Some((id, owner, _)) = window {
                            choice = Choice::Window(id, owner);
                            chosen = true;
                            layout = overlay.draw(region(choice), true, caller.as_ref(), choice, chosen);
                            guard = Guard::new(Instant::now());
                        }
                    }
                    Some(Button::Screen) if real => {
                        choice = Choice::Screen;
                        chosen = true;
                        layout = overlay.draw(region(choice), window.is_some(), caller.as_ref(), choice, chosen);
                        guard = Guard::new(Instant::now());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    };
    let wid = overlay.wid;
    overlay.close();
    let Some(choice) = pick else { return Ended::Cancelled };
    // Until frescod has taken the overlay down (it is capture-excluded, so
    // a picture taken too soon is grey, never another app's), then frames
    // for the screen under it to be drawn.
    let gone = Instant::now() + SETTLE;
    while Instant::now() < gone && wm.wm_enumerate().is_ok_and(|all| all.iter().any(|s| s.surface_id == wid)) {
        std::thread::sleep(Duration::from_millis(8));
    }
    std::thread::sleep(FRAMES);
    let instance = match &to {
        For::App(c) => Some(c.uid),
        For::Screenshot { .. } => None,
    };
    finish(&mut wm, choice, &to, instance, &|| open() && same(), back)
}

/// Hands a workspace its picture: width, height, the sealed memfd.
pub type Back<'a> = &'a dyn Fn(u32, u32, &OwnedFd) -> Result<(), String>;

/// The overlay: a `hud` window over the whole screen on a client
/// connection of its own.
struct Overlay {
    conn: Connection,
    wid: u32,
    font: Option<u32>,
    /// Device pixels per point.
    scale: f32,
    width: i32,
    height: i32,
    /// Take's rect as last logged (the log says where it is, for checks).
    logged: Option<Rect>,
}

impl Overlay {
    fn show(width: u32, height: u32, scale: f32) -> io::Result<Overlay> {
        let mut conn = Connection::connect(&fresco_client::default_socket_path())?;
        conn.set_read_timeout(Some(Duration::from_millis(500)))?;
        let (w, h) = (((width as f32) / scale) as u32, ((height as f32) / scale) as u32);
        let hints = WindowHints {
            role: Some(WmRole::Hud),
            server_decorations: Some(false),
            min_size: Some((w, h)),
            max_size: Some((w, h)),
            ..Default::default()
        };
        let wid = conn.window_create(w, h, "Take a screenshot", hints)?;
        // Never in a picture itself, and taken down before one is taken.
        let _ = conn.window_capture_exclude(wid);
        capture::set_overlay(wid);
        let font = conn.font_open("system-sans").ok().and_then(|f| (f.font_id != 0).then_some(f.font_id));
        Ok(Overlay { conn, wid, font, scale, width: width as i32, height: height as i32, logged: None })
    }

    /// Draw the screen dimmed but for `region` (screen pixels), its outline,
    /// and the panel; the layout, in screen pixels, for hits.
    /// Until `chosen`, no choice is marked and Take is dim.
    fn draw(&mut self, region: Rect, window: bool, caller: Option<&Caller>, choice: Choice, chosen: bool) -> Layout {
        let layout = capture::layout((self.width, self.height), region, window);
        let k = 1.0 / self.scale;
        let rect = |r: Rect, c: [f32; 4], radius: f32| RectParams {
            x: r[0] as f32 * k,
            y: r[1] as f32 * k,
            w: r[2].max(0) as f32 * k,
            h: r[3].max(0) as f32 * k,
            r: c[0],
            g: c[1],
            b: c[2],
            a: c[3],
            radius,
        };
        let [x, y, w, h] = region;
        let (sw, sh) = (self.width, self.height);
        let dim = [0.0, 0.0, 0.0, 0.45];
        let line = [0.27, 0.52, 0.96, 1.0];
        let mut rects = vec![
            (rect([0, 0, sw, y], dim, 0.0)),
            (rect([0, y + h, sw, sh - y - h], dim, 0.0)),
            (rect([0, y, x, h], dim, 0.0)),
            (rect([x + w, y, sw - x - w, h], dim, 0.0)),
            (rect([x, y, w, 2], line, 0.0)),
            (rect([x, y + h - 2, w, 2], line, 0.0)),
            (rect([x, y, 2, h], line, 0.0)),
            (rect([x + w - 2, y, 2, h], line, 0.0)),
            (rect(layout.panel, [0.08, 0.09, 0.12, 0.94], 12.0)),
        ];
        let marked = |b: Button| chosen && matches!((b, choice), (Button::Window, Choice::Window(..)) | (Button::Screen, Choice::Screen));
        for (b, r) in &layout.buttons {
            let c = match b {
                Button::Take if chosen => line,
                Button::Take => [0.20, 0.21, 0.25, 1.0],
                _ if marked(*b) => [0.34, 0.36, 0.42, 1.0],
                _ => [0.20, 0.21, 0.25, 1.0],
            };
            rects.push(rect(*r, c, 8.0));
        }
        let mut ok = self.conn.scene_frame_begin().is_ok();
        for (i, r) in rects.into_iter().enumerate() {
            ok = ok && self.conn.scene_node_rect(1 + i as u32, r).is_ok();
        }
        if let Some(font) = self.font {
            let white = [0.95, 0.96, 0.98, 1.0];
            let words = capture::label(caller, (w, h));
            let l = layout.label;
            ok = ok && self.conn.text_run_install(100, font, 13.0, l[0] as f32 * k, (l[1] + l[3] * 5 / 8) as f32 * k, white, words, 500).is_ok();
            for (i, (b, r)) in layout.buttons.iter().enumerate() {
                let t = match b {
                    Button::Window => "Window",
                    Button::Screen => "Screen",
                    Button::Cancel => "Cancel",
                    Button::Take => "Take",
                };
                let tx = (r[0] + r[2] / 2) as f32 * k - t.len() as f32 * 3.4;
                ok = ok && self.conn.text_run_install(101 + i as u32, font, 13.0, tx, (r[1] + r[3] * 5 / 8) as f32 * k, white, t, 600).is_ok();
            }
        }
        ok = ok && self.conn.scene_frame_end().is_ok() && self.conn.window_present(self.wid).is_ok();
        if !ok {
            eprintln!("forum-wm: capture: the overlay didn't draw");
        }
        let take = layout.buttons.iter().find(|(b, _)| *b == Button::Take).map(|(_, r)| *r);
        if take != self.logged {
            if let Some([x, y, w, h]) = take {
                eprintln!("forum-wm: capture: the overlay shows, Take at {x} {y} {w} {h}{}", if chosen { "" } else { " (nothing chosen)" });
            }
            self.logged = take;
        }
        layout
    }

    fn close(&mut self) {
        capture::set_overlay(0);
        let _ = self.conn.window_destroy(self.wid);
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if capture::is_overlay(self.wid) {
            self.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fresco_protocol::WmRect;

    fn s(id: u32, uid: u32, role: WmRole) -> WmSurfaceInfo {
        WmSurfaceInfo { surface_id: id, owner_app: String::new(), owner_uid: uid, role, rect: WmRect { x: 0, y: 0, w: 10, h: 10 }, min_size: (0, 0), full_screen_on: 0 }
    }

    fn owner(uid: u32) -> Owner {
        match uid {
            50010 | 50011 => Owner::App(None),
            50020 => Owner::App(Some("work".into())),
            60000 => Owner::Session,
            _ => Owner::Unknown,
        }
    }

    #[test]
    fn a_workspace_s_picture_goes_back_or_nowhere() {
        let ws = For::App(Caller { uid: 1, app_id: "workspace/scratch".into(), persona: None });
        assert_eq!(hand(&ws, true), Hand::Back);
        assert_eq!(hand(&ws, false), Hand::Nowhere, "never to portcullisd under its registry id");
        let mail = For::App(Caller { uid: 2, app_id: "org.example.mail".into(), persona: None });
        assert_eq!(hand(&mail, true), Hand::Portcullis("org.example.mail"), "an app's goes through portcullisd even with a connection");
        assert_eq!(hand(&For::Screenshot { persona: None }, false), Hand::Portcullis(SCREENSHOT));
    }

    #[test]
    fn a_picture_shows_only_its_persona_and_an_app_s_no_shell() {
        // 1 background; 2, 4 and 7 Personal Mail; 3 a Work app; 5 the bar;
        // 6 a toast; 8 a shelf menu (the session's, as a document); 9 a
        // system sheet nobody registered; 10 a Work app's own "background".
        let all = [
            s(1, 60000, WmRole::Background), s(2, 50010, WmRole::Document), s(3, 50020, WmRole::Document),
            s(4, 50010, WmRole::Document), s(5, 60000, WmRole::Chrome), s(6, 0, WmRole::Notification),
            s(7, 50010, WmRole::Dialog), s(8, 60000, WmRole::Document), s(9, 65020, WmRole::Dialog),
            s(10, 50020, WmRole::Background),
        ];
        assert_eq!(window_of(&all, 50010).map(|s| s.surface_id), Some(4), "its topmost document");
        assert_eq!(window_of(&all, 0), None, "an unknown owner is no one's");
        let mail = For::App(Caller { uid: 50010, app_id: "org.example.mail".into(), persona: None });
        assert_eq!(keep_for(&all, &mail, &owner), Ok(vec![1, 2, 4, 7]), "an app: its persona's apps, not the shell, toasts or the unknown");
        let personal = For::Screenshot { persona: None };
        assert_eq!(keep_for(&all, &personal, &owner), Ok(vec![1, 2, 4, 5, 6, 7, 8]), "the person's own keep the shell and toasts, not the unknown sheet");
        let work = For::Screenshot { persona: Some("work".into()) };
        assert_eq!(keep_for(&all, &work, &owner), Ok(vec![1, 3, 5, 6, 8, 10]), "a Work picture greys Personal windows");
        let many: Vec<WmSurfaceInfo> = (0..=WM_CAPTURE_MAX_KEEP as u32).map(|i| s(100 + i, 50010, WmRole::Document)).collect();
        assert!(keep_for(&many, &mail, &owner).is_err(), "too many is refused, not cut short");
    }

    #[test]
    fn owners_come_from_the_registry() {
        let r = AppRegistry::parse("50001 alice org.atrium.forum-bar session\n50002 alice org.example.mail persona=work\n50003 alice org.example.paint\n");
        assert_eq!(owner_in(&r, 50001), Owner::Session);
        assert_eq!(owner_in(&r, 50002), Owner::App(Some("work".into())));
        assert_eq!(owner_in(&r, 50003), Owner::App(None));
        assert_eq!(owner_in(&r, 59999), Owner::Unknown);
        assert_eq!(owner_in(&r, 0), Owner::Unknown);
    }
}
