//! Taking a picture (screenshot.md §3.2): the overlay the person answers,
//! frescod's capture, and the hand-off to portcullisd. The rules for who
//! may ask and when are in [`crate::capture`]; this is the doing.
//!
//! Pictures are asked for on a window-management connection of their own,
//! so forum-wm's layout connection never waits behind one.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use fresco_client::{Connection, Event};
use fresco_protocol::{RectParams, WindowHints, WmCaptureWhat, WmRole, WmSurfaceInfo, WM_CAPTURE_MAX_GREY};

use crate::capture::{self, Button, Caller, Guard, Layout, Rect};

/// Who the picture is for.
#[derive(Debug, Clone)]
pub enum For {
    /// The app instance that asked.
    App(Caller),
    /// The person's Screenshot app (the keys, and the `screenshot` command).
    Screenshot,
}

/// What the picture is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Window(u32),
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

/// One overlay at a time, whoever asks.
static UP: Mutex<()> = Mutex::new(());

/// How long the overlay waits between looks at its input.
const TICK: Duration = Duration::from_millis(16);
/// Frames for frescod to draw the screen without the overlay before the
/// picture is taken.
const SETTLE: Duration = Duration::from_millis(120);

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

/// Windows to grey in an app's picture: toasts and the bar, which show
/// other apps' content. The person's own pictures keep them.
pub fn grey_for(surfaces: &[WmSurfaceInfo], to: &For) -> Vec<u32> {
    match to {
        For::Screenshot => Vec::new(),
        For::App(_) => surfaces
            .iter()
            .filter(|s| matches!(s.role, WmRole::Notification | WmRole::Chrome))
            .map(|s| s.surface_id)
            .take(WM_CAPTURE_MAX_GREY)
            .collect(),
    }
}

/// Take `choice` now, with `grey` greyed.
pub fn take(wm: &mut Connection, choice: Choice, grey: Vec<u32>) -> Result<(u32, u32, OwnedFd), String> {
    let what = match choice {
        Choice::Window(id) => WmCaptureWhat::Surface(id),
        Choice::Screen => WmCaptureWhat::Screen,
    };
    wm.wm_capture(what, grey).map_err(|e| format!("frescod: {e}"))?
}

/// Hand the picture to portcullisd for `instance` (or the person's
/// Screenshot); the app's name, or why not.
pub fn deliver(instance: Option<u32>, width: u32, height: u32, fd: &OwnedFd) -> Result<String, String> {
    use portcullis_ipc::{read_response, round_trip, send_fds, Request, Response, PROTO_VERSION, SOCKET_PATH};
    let path = std::env::var("PORTCULLIS_SOCKET").unwrap_or_else(|_| SOCKET_PATH.into());
    let mut s = UnixStream::connect(&path).map_err(|e| format!("the app launcher isn't reachable ({e})"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { .. }) => {}
        Ok(r) => return Err(format!("the app launcher answered {r:?}")),
        Err(e) => return Err(format!("the app launcher: {e}")),
    }
    match round_trip(&mut s, &Request::DeliverPicture { instance, width, height }).map_err(|e| e.to_string())? {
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

/// Take a picture of `choice` for `to` at once and hand it over (Print
/// Screen: the person's own press is the consent).
pub fn at_once(choice: Choice) -> Ended {
    let Ok(_up) = UP.try_lock() else { return Ended::Withdrawn };
    let mut wm = match connect() {
        Ok(c) => c,
        Err(e) => return Ended::Failed(format!("frescod: {e}")),
    };
    finish(&mut wm, choice, Vec::new(), None, &|| true)
}

fn finish(wm: &mut Connection, choice: Choice, grey: Vec<u32>, instance: Option<u32>, still: &dyn Fn() -> bool) -> Ended {
    let (width, height, fd) = match take(wm, choice, grey) {
        Ok(t) => t,
        Err(e) => return Ended::Failed(e),
    };
    // R-L2: the picture goes nowhere unless the app that asked is still
    // the one waiting.
    if !still() {
        return Ended::Withdrawn;
    }
    match deliver(instance, width, height, &fd) {
        Ok(app) => {
            eprintln!("forum-wm: capture: a {width} x {height} picture went to {app}");
            Ended::Taken { width, height }
        }
        Err(e) => Ended::Failed(e),
    }
}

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
pub fn ask(to: For, mode: forum_ctl::CaptureMode, deadline: Instant, open: &dyn Fn() -> bool, same: &dyn Fn() -> bool) -> Ended {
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
        For::App(c) => window_of(&surfaces, c.uid).map(|s| (s.surface_id, [s.rect.x, s.rect.y, s.rect.w, s.rect.h])),
        For::Screenshot => None,
    };
    let mut choice = match (mode, window) {
        (forum_ctl::CaptureMode::Screen, _) | (_, None) => Choice::Screen,
        (_, Some((id, _))) => Choice::Window(id),
    };
    let caller = match &to {
        For::App(c) => Some(c.clone()),
        For::Screenshot => None,
    };
    let mut overlay = match Overlay::show(info.width, info.height, scale) {
        Ok(o) => o,
        Err(e) => return Ended::Failed(format!("the overlay: {e}")),
    };
    let region = |c: Choice| match (c, window) {
        (Choice::Window(_), Some((_, r))) => r,
        _ => screen_px,
    };
    let mut layout = overlay.draw(region(choice), window.is_some(), caller.as_ref(), choice);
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
                let at = (x * scale) as i32;
                let bt = (y * scale) as i32;
                guard.motion(layout.hit(at, bt) == Some(Button::Take));
            }
            Event::PointerButton { window_id, x, y, button: 1, pressed: true, activation, .. } if window_id == overlay.wid => {
                let (px, py) = ((x * scale) as i32, (y * scale) as i32);
                let over = layout.hit(px, py);
                match over {
                    Some(Button::Take) if guard.press(Instant::now(), true, capture::real(&activation)) => break Some(choice),
                    Some(Button::Cancel) if capture::real(&activation) => break None,
                    Some(Button::Window) if capture::real(&activation) => {
                        if let Some((id, _)) = window {
                            choice = Choice::Window(id);
                            layout = overlay.draw(region(choice), true, caller.as_ref(), choice);
                            guard = Guard::new(Instant::now());
                        }
                    }
                    Some(Button::Screen) if capture::real(&activation) => {
                        choice = Choice::Screen;
                        layout = overlay.draw(region(choice), window.is_some(), caller.as_ref(), choice);
                        guard = Guard::new(Instant::now());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    };
    overlay.close();
    let Some(choice) = pick else { return Ended::Cancelled };
    std::thread::sleep(SETTLE);
    let grey = grey_for(&surfaces, &to);
    let instance = match &to {
        For::App(c) => Some(c.uid),
        For::Screenshot => None,
    };
    finish(&mut wm, choice, grey, instance, &|| open() && same())
}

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
        Ok(Overlay { conn, wid, font, scale, width: width as i32, height: height as i32 })
    }

    /// Draw the screen dimmed but for `region` (screen pixels), its outline,
    /// and the panel; the layout, in screen pixels, for hits.
    fn draw(&mut self, region: Rect, window: bool, caller: Option<&Caller>, choice: Choice) -> Layout {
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
        let chosen = |b: Button| matches!((b, choice), (Button::Window, Choice::Window(_)) | (Button::Screen, Choice::Screen));
        for (b, r) in &layout.buttons {
            let c = match b {
                Button::Take => line,
                _ if chosen(*b) => [0.34, 0.36, 0.42, 1.0],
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

    #[test]
    fn an_app_s_picture_is_of_its_own_window_without_toasts_or_the_bar() {
        let all = [s(1, 0, WmRole::Background), s(2, 50010, WmRole::Document), s(3, 50020, WmRole::Document), s(4, 50010, WmRole::Document), s(5, 0, WmRole::Chrome), s(6, 0, WmRole::Notification), s(7, 50010, WmRole::Dialog)];
        assert_eq!(window_of(&all, 50010).map(|s| s.surface_id), Some(4), "its topmost document");
        assert_eq!(window_of(&all, 50030), None);
        assert_eq!(window_of(&all, 0), None, "an unknown owner is no one's");
        let c = Caller { uid: 50010, app_id: "org.example.mail".into(), persona: None };
        assert_eq!(grey_for(&all, &For::App(c)), [5, 6]);
        assert!(grey_for(&all, &For::Screenshot).is_empty(), "the person's own pictures keep them");
    }
}
