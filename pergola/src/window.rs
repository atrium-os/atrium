//! `Window` — Pergola owns the window lifecycle and the event loop.
//!
//! Before this existed every app hand-rolled the same 40 lines:
//! connect → window_create → initial tick/commit/present → wait_event
//! → translate → handle_event → tick → commit/present. Five copies had
//! five sets of bugs (hardcoded sizes, missed initial paint, dropped
//! close events). The loop lives here now; apps provide a `View`, an
//! `App`, and optionally a raw-event hook for app-level chords
//! (Esc-to-quit, debug dumps) that runs *before* translation.
//!
//! Sizing comes from `display_info()` for full-screen/anchored
//! surfaces — never assume a screen size (the dock/WM/scanout
//! disagreement that motivated OP_DISPLAY_INFO).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::Duration;

use fresco_client::Connection;
use fresco_protocol::WindowHints;

use crate::app::App;
use crate::input::translate;
use crate::surface::{commit, FrescoSurface, Surface};
use crate::text::{install_measurer, WireMeasurer};
use crate::view::View;

/// How big the window wants to be.
#[derive(Debug, Clone, Copy)]
pub enum SizeSpec {
    Fixed(u32, u32),
    /// The full scanout mode, asked from the server.
    FullScreen,
}

pub struct WindowDesc {
    pub title: String,
    pub size: SizeSpec,
    pub hints: WindowHints,
    /// Open as the pop-up a grant's token names (a status item's panel,
    /// hanging from its icon in the bar; forum-status-items.md §4)
    /// rather than as a window of its own. It closes for good when
    /// frescod dismisses it: [`Window::run`] returns, [`Window::step`]
    /// says [`StepResult::Closed`].
    pub hosted: Option<[u8; 16]>,
}

impl WindowDesc {
    pub fn new(title: impl Into<String>, size: SizeSpec) -> Self {
        Self { title: title.into(), size, hints: WindowHints::default(), hosted: None }
    }

    /// The panel a grant's `token` lets the app hang from the bar,
    /// `width` x `height` (frescod may cut it to the grant's).
    pub fn hosted(token: [u8; 16], width: u32, height: u32) -> Self {
        Self { hosted: Some(token), ..Self::new("", SizeSpec::Fixed(width, height)) }
    }
}

/// Loop control handed to the raw-event hook.
pub struct Flow {
    exit: bool,
    /// When set, the event handled by the hook is not translated into
    /// a Pergola event (the hook consumed it).
    consumed: bool,
}

impl Flow {
    pub fn exit(&mut self) { self.exit = true; }
    pub fn consume(&mut self) { self.consumed = true; }
}

pub struct Window {
    surface: FrescoSurface,
    /// The app clock's zero.
    epoch: std::time::Instant,
    pub width: f32,
    pub height: f32,
    /// Where slot placements go (Limen, or a test's stand-in).
    binder: Option<Box<dyn crate::slot::SlotBinder>>,
    /// frescod's embed token for this window (limen.md §1), once it came.
    embed_token: Option<[u8; 16]>,
    /// The system appearance not yet applied to the app (visual language
    /// §15): set at open and on each change, applied at the next paint.
    appearance: Option<crate::theme::Semantic>,
    /// Whether the app takes the system appearance (default on).
    follow_appearance: bool,
    /// The app's main window (the surface draws into pop-ups too).
    main: u32,
    /// Menus' pop-up windows ([`crate::popup`]).
    popups: crate::popup::Popups,
    /// The main window is a granted pop-up ([`WindowDesc::hosted`]).
    hosted: bool,
    /// The layout's natural minimum is to be measured at the next paint
    /// (at open, and when the text size or the width changes) and told
    /// to the WM (resolution-independence.md §6.3).
    min_due: bool,
    /// The minimum size last told, points.
    min_sent: (u32, u32),
    /// The app's own minimum (`WindowHints.min_size` at open): the natural
    /// one never goes below it.
    min_floor: (u32, u32),
    /// Where the last [`Window::paint`] spent its time.
    pub last_paint: PaintTiming,
    /// The IDE's inspector, when it started this dev build ([`crate::inspect`]).
    #[cfg(debug_assertions)]
    inspect: Option<crate::inspect::Link>,
    /// The release of a press the inspector took.
    #[cfg(debug_assertions)]
    swallow_release: bool,
    /// Optional cross-thread self-pipe so worker threads can wake `step`/`run`.
    wake_pipe: Option<Arc<WakePipe>>,
    /// Whether the main window is currently visible on screen (not occluded
    /// by the WM or hidden behind the lock screen).
    visible: bool,
}

#[derive(Debug)]
struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: `fd` is an open pipe fd returned by `pipe(2)`.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
                let sflags = libc::fcntl(fd, libc::F_GETFL);
                if sflags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, sflags | libc::O_NONBLOCK);
                }
            }
        }
        // SAFETY: `fds[0]` and `fds[1]` are distinct open pipe descriptors owned by `WakePipe`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is a valid open pipe descriptor owned exclusively by `WakePipe`.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok(Self { read_fd, write_fd })
    }

    fn read_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    fn notify(&self) {
        let b = [1u8; 1];
        // SAFETY: `self.write_fd` is a valid non-blocking pipe write fd and `b` points to 1 byte.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), b.as_ptr().cast(), 1) };
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.read_fd` is a valid non-blocking pipe read fd and `buf` holds 64 bytes.
            let n = unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

/// Thread-safe handle to wake a blocked [`Window::step`] or [`Window::run`]
/// loop from a background worker thread without polling.
#[derive(Clone, Debug)]
pub struct Waker(Arc<WakePipe>);

impl Waker {
    /// Wake the window's event loop immediately.
    pub fn wake(&self) {
        self.0.notify();
    }
}

/// The parts of one [`Window::paint`], in milliseconds: rendering and diffing the
/// tree, sending the frame (writes block while frescod is behind), and how many
/// deltas went out.
#[derive(Debug, Clone, Copy, Default)]
pub struct PaintTiming {
    pub build_ms: f64,
    pub send_ms: f64,
    pub deltas: usize,
    /// Of the send: this thread's CPU time, the time in pop-up sync, and the
    /// involuntary context switches (preemptions) it suffered. Wall time far over
    /// CPU time with preemptions means the thread was waiting for a CPU, not for
    /// frescod.
    pub send_cpu_ms: f64,
    pub popups_ms: f64,
    pub send_preempted: i64,
}

/// This thread's CPU time (ms) and involuntary context switches.
fn thread_cpu() -> (f64, i64) {
    // SAFETY: plain out-parameters.
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
        // Per-thread usage where the system has it (FreeBSD, Linux); macOS
        // (host builds only) counts the process's.
        #[cfg(any(target_os = "freebsd", target_os = "linux"))]
        let who = libc::RUSAGE_THREAD;
        #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
        let who = libc::RUSAGE_SELF;
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(who, &mut ru);
        (ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6, ru.ru_nivcsw as i64)
    }
}

/// Opens pop-ups for [`crate::popup::Popups`] on the window's connection.
struct PopupHost<'a> {
    conn: &'a mut Connection,
    main: u32,
    /// The main window's size (points): an anchor must lie inside it.
    bounds: (f32, f32),
    destroyed: Vec<u32>,
}

impl PopupHost<'_> {
    /// The anchor and size on the wire: points, as the layout has them
    /// (frescod turns them into device pixels at the parent's scale), the
    /// anchor inside the parent (a gap around a control at the edge is
    /// trimmed).
    fn wire(&self, spec: &crate::popup::Spec, rect: crate::geom::Rect) -> ([f32; 4], u32, u32) {
        let a = spec.anchor;
        let (bw, bh) = self.bounds;
        let x0 = a.x().clamp(0.0, bw);
        let y0 = a.y().clamp(0.0, bh);
        let x1 = (a.x() + a.w()).clamp(x0, bw);
        let y1 = (a.y() + a.h()).clamp(y0, bh);
        let size = |v: f32| (v.ceil() as u32).max(1);
        ([x0, y0, x1 - x0, y1 - y0], size(rect.w()), size(rect.h()))
    }
}

impl crate::popup::Host for PopupHost<'_> {
    fn create(&mut self, spec: &crate::popup::Spec, rect: crate::geom::Rect) -> io::Result<u32> {
        let (anchor, w, h) = self.wire(spec, rect);
        self.conn.popup_create(self.main, anchor, spec.side.wire(), spec.align.wire(), w, h, spec.grab)
    }
    fn place(&mut self, window: u32, spec: &crate::popup::Spec, rect: crate::geom::Rect) -> io::Result<()> {
        let (anchor, w, h) = self.wire(spec, rect);
        self.conn.popup_place(window, anchor, spec.side.wire(), spec.align.wire(), w, h)
    }
    fn destroy(&mut self, window: u32) {
        if let Err(e) = self.conn.window_destroy(window) {
            log::warn!("popup: destroy {window}: {e}");
        }
        self.destroyed.push(window);
    }
}

/// The theme for a system appearance.
pub fn theme_for(a: &fresco_protocol::AppearancePayload) -> crate::theme::Semantic {
    if a.scheme == fresco_protocol::APPEARANCE_DARK { crate::theme::Semantic::DARK } else { crate::theme::Semantic::LIGHT }
}

/// frescod's socket: `$FRESCO_SOCKET`, else the in-jail path the
/// `graphics` capability mounts, else the dev fallback. jail(8) carries no
/// environment in, so a jailed app finds frescod only by the mounted path
/// (this used to stop at the dev fallback, and a jailed app on
/// `Window::open` could not connect).
fn socket_path() -> String {
    fresco_client::default_socket_path().to_string_lossy().into_owned()
}

impl Window {
    /// Connect, size, create the window, and install the global text
    /// measurer (its own connection — measurement replies must not
    /// interleave with this window's event stream). Measurer failure
    /// is non-fatal: layout falls back to estimates.
    pub fn open(desc: &WindowDesc) -> io::Result<Self> {
        let socket = socket_path();
        let conn = Connection::connect(&socket)?;
        match WireMeasurer::connect(&socket) {
            Ok(m) => install_measurer(Box::new(m)),
            Err(e) => log::warn!("window: no text measurer ({e}); using estimates"),
        }
        Self::open_on(conn, desc)
    }

    /// Open the window on a connection the app was handed (a Limen
    /// child's embed-only connection, limen.md §2: it can't dial the
    /// socket). No text measurer is installed here: an app that lays
    /// out Pergola text installs one itself, or gets estimates.
    pub fn open_on(mut conn: Connection, desc: &WindowDesc) -> io::Result<Self> {

        // Points (resolution-independence.md §3): frescod sizes the
        // window's buffer at the scale it opens at.
        let (w, h) = match desc.size {
            SizeSpec::Fixed(w, h) => (w, h),
            SizeSpec::FullScreen => {
                let info = conn.display_info()?;
                if info.width == 0 || info.height == 0 {
                    log::warn!("window: display reports no mode; assuming 1280x720");
                    (1280, 720)
                } else {
                    let pt = |v: u32| fresco_protocol::device_to_pt(v as f32, info.scale_milli).floor() as u32;
                    (pt(info.width), pt(info.height))
                }
            }
        };

        let win = match desc.hosted {
            Some(token) => {
                // Drawn into from now on, as `window_create` does.
                let id = conn.popup_claim(token, w, h)?;
                conn.set_default_window(id as u16);
                id
            }
            None => conn.window_create(w, h, &desc.title, desc.hints.clone())?,
        };
        let appearance = match conn.appearance() {
            Ok(a) => {
                crate::text::set_text_scale(a.text_size_milli);
                Some(theme_for(&a))
            }
            Err(e) => {
                log::warn!("window: no system appearance ({e}); staying light");
                None
            }
        };

        Ok(Self {
            surface: FrescoSurface::new(conn, win),
            epoch: std::time::Instant::now(),
            width: w as f32,
            height: h as f32,
            binder: None,
            last_paint: PaintTiming::default(),
            embed_token: None,
            appearance,
            follow_appearance: true,
            main: win,
            popups: Default::default(),
            hosted: desc.hosted.is_some(),
            min_due: desc.hosted.is_none(),
            min_sent: desc.hints.min_size.unwrap_or((0, 0)),
            min_floor: desc.hints.min_size.unwrap_or((0, 0)),
            #[cfg(debug_assertions)]
            inspect: if desc.hosted.is_none() { crate::inspect::Link::from_env() } else { None },
            #[cfg(debug_assertions)]
            swallow_release: false,
            wake_pipe: None,
            visible: true,
        })
    }

    /// Whether the main window is currently visible (not occluded or locked out).
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Obtain a cross-thread [`Waker`] that interrupts `step`/`run` waits.
    pub fn waker(&mut self) -> io::Result<Waker> {
        if let Some(p) = &self.wake_pipe {
            return Ok(Waker(Arc::clone(p)));
        }
        let p = Arc::new(WakePipe::new()?);
        self.wake_pipe = Some(Arc::clone(&p));
        Ok(Waker(p))
    }

    /// Keep the app's own theme instead of the system appearance (a
    /// preview, a test). On by default.
    pub fn follow_appearance(&mut self, on: bool) {
        self.follow_appearance = on;
    }

    /// Escape hatch for callers that need connection-level ops the
    /// loop doesn't cover yet.
    pub fn connection(&mut self) -> &mut Connection {
        self.surface.connection()
    }

    /// Paint one frame now (initial paint, or after out-of-loop state
    /// changes).
    pub fn paint<V: View>(&mut self, app: &mut App<V>) -> io::Result<()> {
        #[cfg(debug_assertions)]
        self.serve_inspector(app);
        app.set_time(self.now_ms());
        if let Some(t) = self.appearance.take().filter(|_| self.follow_appearance) {
            app.set_theme(t);
        }
        app.set_popups(true);
        app.set_viewport(crate::geom::Size::new(self.width, self.height));
        let min_due = std::mem::take(&mut self.min_due);
        if min_due {
            crate::layout::request_natural_min();
            app.invalidate();
        }
        let t0 = std::time::Instant::now();
        app.frame();
        let deltas = app.tick();
        let t1 = std::time::Instant::now();
        #[cfg(debug_assertions)]
        if !deltas.is_empty() {
            if let Some(l) = self.inspect.as_mut().filter(|l| l.following) {
                // Once until it asks again: it fetches when it wants to.
                l.following = false;
                l.send(&crate::inspect::Tell::Changed);
            }
        }
        if min_due {
            self.send_min_size(app);
        }
        self.last_paint = PaintTiming { build_ms: (t1 - t0).as_secs_f64() * 1e3, deltas: deltas.len(), ..Default::default() };
        if !deltas.is_empty() {
            let (cpu0, sw0) = thread_cpu();
            // Pop-ups open (or move, or close) before what they show is sent.
            let mut host = PopupHost {
                conn: self.surface.connection(),
                main: self.main,
                bounds: (self.width, self.height),
                destroyed: Vec::new(),
            };
            let refused = self.popups.sync(app.tree(), &mut host);
            for w in std::mem::take(&mut host.destroyed) {
                self.surface.forget(w);
            }
            // Not allowed now (the window is not the active one): closed,
            // so the next press opens it rather than closing an unseen one.
            for root in refused {
                app.popup_dismissed(root);
            }
            self.last_paint.popups_ms = t1.elapsed().as_secs_f64() * 1e3;
            self.surface.set_window_size(self.width, self.height);
            for (win, batch) in self.popups.route(deltas, app.tree(), self.main) {
                if batch.is_empty() {
                    continue;
                }
                self.surface.select(win);
                commit(&mut self.surface, &batch)?;
                self.surface.present()?;
            }
            self.surface.select(self.main);
            self.last_paint.send_ms = t1.elapsed().as_secs_f64() * 1e3;
            let (cpu1, sw1) = thread_cpu();
            self.last_paint.send_cpu_ms = cpu1 - cpu0;
            self.last_paint.send_preempted = sw1 - sw0;
        }
        // Animations queued with no change to draw go in a frame of their own.
        if self.surface.animations_waiting(self.main) {
            self.surface.select(self.main);
            commit(&mut self.surface, &[])?;
            self.surface.present()?;
        }
        // After the present, so a slot never sits over a frame that does
        // not yet show the space for it.
        let changes = app.take_slot_changes();
        if let Some(b) = self.binder.as_mut() {
            let (win, s) = (self.main, self.surface.scale);
            for (key, rect) in changes {
                let r = rect.map(|r| [r.x() * s, r.y() * s, r.w() * s, r.h() * s]);
                b.place(win, key, r);
            }
        }
        Ok(())
    }

    /// Tell the WM the layout's natural minimum, if it changed.
    fn send_min_size<V: View>(&mut self, app: &App<V>) {
        // Always taken, so the request ends with this layout.
        let natural = crate::layout::take_natural_min(app.tree().min_root());
        let Some(m) = app.tree().min_size().or(natural) else { return };
        let side = |v: f32, floor: u32| (v.ceil().max(0.0) as u32).max(floor).min(fresco_protocol::MAX_MIN_SIZE_PT);
        let min = (side(m.w, self.min_floor.0), side(m.h, self.min_floor.1));
        if min != self.min_sent {
            self.min_sent = min;
            let hints = WindowHints { min_size: Some(min), ..Default::default() };
            if let Err(e) = self.surface.connection().window_set_hints(self.main, hints) {
                log::warn!("window: minimum size not sent: {e}");
            }
        }
    }

    /// frescod's embed token for this window: what limend names it by,
    /// for [`crate::embed::Embeds::request`] (as a parent) or
    /// `limen::client::Child::ready` (as a child). `None` until frescod
    /// has sent it, shortly after the window opens.
    pub fn embed_token(&self) -> Option<[u8; 16]> { self.embed_token }

    /// Animate Stacks of this window (`crate::anim`): sent with the next
    /// frame, so they start with what it shows. `handle` comes back in
    /// `fresco_client::Event::AnimationFinished`.
    pub fn animate(&mut self, handle: u32, tracks: Vec<crate::anim::Track>) {
        self.surface.queue_animation(self.main, handle, tracks);
    }

    /// The window's id on the connection (for ops the loop does not
    /// cover, such as `popup_grant`).
    pub fn id(&self) -> u32 { self.main }

    /// Device pixels per point: the window's scale, from the monitor it
    /// is on.
    pub fn scale(&self) -> f32 { self.surface.scale }

    /// Install the binder that embeds other processes' surfaces in this
    /// window's slots ([`crate::slot`]).
    pub fn set_slot_binder(&mut self, b: Box<dyn crate::slot::SlotBinder>) {
        self.binder = Some(b);
    }

    /// Give the keys to the child shown in this window's slot at `rect`
    /// (window logical px, as `App::slot_rect`): Tab reached the slot
    /// (frescod `OP_WINDOW_FOCUS_EMBED_AT`; only while this window has the
    /// keys).
    pub fn focus_embed_at(&mut self, rect: crate::geom::Rect) -> std::io::Result<()> {
        let s = self.surface.scale;
        let (id, x, y) = (self.main, (rect.x() + rect.w() / 2.0) * s, (rect.y() + rect.h() / 2.0) * s);
        self.surface.connection().window_focus_embed_at(id, x, y)
    }

    /// Release the slot binder when its embed connection is lost.
    pub fn clear_slot_binder(&mut self) {
        self.binder = None;
    }

    /// Window lifecycle the toolkit handles itself: a resize re-lays
    /// out; a scale change rescales every node on the wire (layout stays
    /// in points, the surface multiplies at emission). frescod sends
    /// sizes and pointer positions in points already.
    fn window_event<V: View>(&mut self, ev: &fresco_client::Event, app: &mut App<V>) {
        let main = self.main;
        match *ev {
            // frescod took a menu down (a press outside, which it kept, or
            // focus elsewhere): close it as Escape would.
            fresco_client::Event::PopupDismissed { window_id, reason } => {
                if let Some(root) = self.popups.dismissed(window_id) {
                    log::debug!("popup {window_id} dismissed ({reason})");
                    app.popup_dismissed(root);
                }
            }
            fresco_client::Event::EmbedToken { window_id, token } if window_id == main => {
                self.embed_token = Some(token);
            }
            fresco_client::Event::Appearance(ref a) => {
                self.appearance = Some(theme_for(a));
                // The system text size: everything sized from text is laid
                // out again (resolution-independence.md §6).
                if crate::text::set_text_scale(a.text_size_milli) {
                    app.invalidate();
                    self.min_due = !self.hosted;
                }
            }
            fresco_client::Event::FocusChanged { window_id, gained: true, cause } if window_id == main => {
                // The focus ring shows only for keyboard focus (§14.1), and
                // arriving by Alt-Tab is keyboard focus.
                match cause {
                    fresco_protocol::focus_cause::KEYBOARD => app.set_focus_visible(true),
                    fresco_protocol::focus_cause::POINTER => app.set_focus_visible(false),
                    _ => {}
                }
            }
            fresco_client::Event::VisibilityChanged { window_id, visible } if window_id == main => {
                let was = self.visible;
                self.visible = visible;
                if visible && !was {
                    app.invalidate();
                }
            }
            // One of ours, shrunk to fit the screen: its list scrolls.
            fresco_client::Event::PopupPlaced { window_id, height, .. } if self.popups.is_popup(window_id) => {
                if let Some((root, asked)) = self.popups.root_of(window_id) {
                    app.popup_placed(root, (height + 0.5 < asked.h()).then_some(height));
                }
            }
            // A granted pop-up may land smaller than asked.
            fresco_client::Event::PopupPlaced { window_id, width, height, .. }
                if window_id == main && (width, height) != (self.width, self.height) =>
            {
                self.width = width;
                self.height = height;
                app.invalidate();
            }
            fresco_client::Event::Resized { window_id, width, height, scale, .. } if window_id == main => {
                let mut size = (self.width, self.height);
                let wider = resized(&mut self.surface.scale, &mut size, (width, height, scale), app);
                (self.width, self.height) = size;
                if wider.is_some() {
                    self.min_due = !self.hosted && wider == Some(true);
                }
            }
            _ => {}
        }
    }

    /// A pop-up's pointer input, moved into the tree's (main window)
    /// coordinates, where its nodes are laid out.
    fn to_tree(&self, mut ev: fresco_client::Event) -> fresco_client::Event {
        use fresco_client::Event as E;
        match &mut ev {
            E::PointerMotion { window_id, x, y }
            | E::PointerButton { window_id, x, y, .. }
            | E::PointerMagnify { window_id, x, y, .. }
            | E::Drop { window_id, x, y, .. } => {
                if let Some((tx, ty)) = self.popups.to_tree(*window_id, *x, *y) {
                    (*x, *y) = (tx, ty);
                }
            }
            _ => {}
        }
        ev
    }

    /// Whether `ev` ends the window: frescod asks it to close or, for a
    /// granted pop-up, took it down (it is never shown again).
    fn closes(&self, ev: &fresco_client::Event) -> bool {
        match *ev {
            fresco_client::Event::CloseRequested { window_id } => window_id == self.main,
            fresco_client::Event::PopupDismissed { window_id, .. } => self.hosted && window_id == self.main,
            _ => false,
        }
    }

    /// Milliseconds on the app clock.
    fn now_ms(&self) -> f64 { self.epoch.elapsed().as_secs_f64() * 1e3 }

    /// How long to wait for an event: until the next frame while the app
    /// animates (client-driven animation, pergola.md §4.1), else `cap`.
    /// Frames are paced at 120 Hz; the server presents at its own vsync.
    fn wait_for<V: View>(&self, app: &App<V>, cap: Option<Duration>) -> Option<Duration> {
        // A socket timeout can't be zero: "now" is the shortest wait.
        const NOW: Duration = Duration::from_micros(100);
        // The inspector's socket is read between events.
        #[cfg(debug_assertions)]
        let cap = match (&self.inspect, cap) {
            (Some(_), c) => Some(c.map_or(INSPECT_POLL, |c| c.min(INSPECT_POLL))),
            (None, c) => c,
        };
        self.wait_raw(app, cap).map(|d| d.max(NOW))
    }

    fn wait_raw<V: View>(&self, app: &App<V>, cap: Option<Duration>) -> Option<Duration> {
        wait_duration(self.visible, app.wants_frame(), app.wake_at(), self.now_ms(), app.time(), cap)
    }

    /// One loop iteration: wait up to `timeout` for an event, default-
    /// dispatch it into the app, repaint if dirty. Returns the raw
    /// event (`None` on timeout) so callers with periodic work — a
    /// clock, a poll — can run their own loop around it. Returns
    /// `Ok(None)` *and* sets `exited` via the return when the server
    /// asked the window to close — see `StepResult`.
    pub fn step<V: View>(
        &mut self,
        app: &mut App<V>,
        timeout: Option<Duration>,
    ) -> io::Result<StepResult> {
        self.step_with(app, timeout, |_| false)
    }

    /// `step`, with `first` seeing each event before the app does, as
    /// `run`'s hook does: when it returns true the event was the caller's
    /// and the app's default dispatch never sees it (an arrow that moved
    /// the caller's cursor must not also scroll the list under it). The
    /// event is still returned, and the window repainted.
    fn next_event<V: View>(&mut self, app: &App<V>, timeout: Option<Duration>) -> io::Result<Option<fresco_client::Event>> {
        let wait = self.wait_for(app, timeout);
        let Some(wake_fd) = self.wake_pipe.as_ref().map(|p| p.read_fd()) else {
            return self.surface.connection().wait_event(wait);
        };
        if let Some(ev) = self.surface.connection().poll_event()? {
            return Ok(Some(ev));
        }
        let mut pollfds = [
            libc::pollfd {
                fd: self.surface.connection().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout_ms: libc::c_int = match wait {
            None => -1,
            Some(d) => d.as_millis().clamp(1, i32::MAX as u128) as libc::c_int,
        };
        // SAFETY: `pollfds` holds 2 valid open descriptors for the duration of `poll`.
        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, timeout_ms) };
        if rc > 0 && pollfds[1].revents != 0 {
            if let Some(p) = &self.wake_pipe {
                p.drain();
            }
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(err);
        }
        if rc > 0 && pollfds[0].revents != 0 {
            return self.surface.connection().wait_event(Some(Duration::from_millis(200)));
        }
        Ok(None)
    }

    pub fn step_with<V: View>(
        &mut self,
        app: &mut App<V>,
        timeout: Option<Duration>,
        mut first: impl FnMut(&fresco_client::Event) -> bool,
    ) -> io::Result<StepResult> {
        let ev = self.next_event(app, timeout)?;
        app.set_time(self.now_ms());
        let result = match ev {
            Some(ev) => {
                let ev = self.to_tree(ev);
                if self.closes(&ev) {
                    return Ok(StepResult::Closed);
                }
                if !self.inspector_takes(&ev, app) && !first(&ev) {
                    self.window_event(&ev, app);
                    if let Some(pev) = translate(&ev) {
                        app.handle_event_activated(pev, activation_of(&ev));
                    }
                }
                StepResult::Event(ev)
            }
            None => StepResult::Timeout,
        };
        self.paint(app)?;
        Ok(result)
    }

    /// Run the event loop until the hook calls `flow.exit()` or the
    /// server asks the window to close. The hook sees every raw
    /// `fresco_client::Event` before translation (and may mutate the
    /// app — theme toggles, state changes); `flow.consume()` stops the
    /// event from reaching the `App`'s default dispatch.
    pub fn run<V: View>(
        mut self,
        app: &mut App<V>,
        mut hook: impl FnMut(&fresco_client::Event, &mut App<V>, &mut Flow),
    ) -> io::Result<()> {
        self.paint(app)?;

        loop {
            let ev = match self.next_event(app, None)? {
                Some(ev) => ev,
                None => {
                    // A frame tick with no input.
                    self.paint(app)?;
                    continue;
                }
            };
            app.set_time(self.now_ms());
            let ev = self.to_tree(ev);

            if self.inspector_takes(&ev, app) {
                self.paint(app)?;
                continue;
            }
            let mut flow = Flow { exit: false, consumed: false };
            hook(&ev, app, &mut flow);
            if flow.exit {
                return Ok(());
            }

            if !flow.consumed {
                if self.closes(&ev) {
                    return Ok(());
                }
                self.window_event(&ev, app);
                if let Some(pev) = translate(&ev) {
                    app.handle_event_activated(pev, activation_of(&ev));
                }
            }

            self.paint(app)?;
        }
    }
}

/// How often the inspector's socket is read while nothing else happens.
#[cfg(debug_assertions)]
const INSPECT_POLL: Duration = Duration::from_millis(200);

/// What the inspector asked to outline, as the app draws it.
#[cfg(debug_assertions)]
fn marks_of(l: &crate::inspect::Link) -> crate::inspect::Marks {
    crate::inspect::Marks { highlight: l.highlight.map(crate::node::NodeId), bounds: l.bounds }
}

impl Window {
    /// Answer what the inspector asked (dev builds).
    #[cfg(debug_assertions)]
    fn serve_inspector<V: View>(&mut self, app: &mut App<V>) {
        use crate::inspect::{Ask, Tell};
        let Some(l) = self.inspect.as_mut() else { return };
        let asks = match l.poll() {
            Ok(a) => a,
            Err(e) => {
                log::warn!("window: inspector: {e}; it is gone");
                self.inspect = None;
                app.set_marks(Default::default());
                return;
            }
        };
        for a in asks {
            match a {
                Ask::Tree => {
                    l.following = true;
                    l.send(&Tell::Tree(crate::inspect::snapshot(app.tree(), app.mark_ids())));
                }
                Ask::Pick(on) => l.picking = on,
                Ask::Highlight(id) => {
                    l.highlight = id;
                    app.set_marks(marks_of(l));
                }
                Ask::Bounds(on) => {
                    l.bounds = on;
                    app.set_marks(marks_of(l));
                }
                // For a game, which this app never said it is.
                Ask::Value { .. } | Ask::Follow(_) | Ask::Level(_) => {}
            }
        }
    }

    /// Whether `ev` is the inspector's: the press it waits for to pick a
    /// node, and that press's release. The app never sees them.
    fn inspector_takes<V: View>(&mut self, ev: &fresco_client::Event, app: &mut App<V>) -> bool {
        #[cfg(debug_assertions)]
        if let fresco_client::Event::PointerButton { window_id, x, y, pressed, .. } = *ev {
            if window_id != self.main {
                return false;
            }
            if !pressed && std::mem::take(&mut self.swallow_release) {
                return true;
            }
            if let Some(l) = self.inspect.as_mut().filter(|l| l.picking && pressed) {
                l.picking = false;
                self.swallow_release = true;
                let at = crate::geom::Point::new(x, y);
                if let Some(id) = crate::inspect::pick(app.tree(), at, app.mark_ids()) {
                    l.highlight = Some(id.0);
                    app.set_marks(marks_of(l));
                    l.send(&crate::inspect::Tell::Picked(id.0));
                }
                return true;
            }
        }
        #[cfg(not(debug_assertions))]
        let _ = (ev, app);
        false
    }
}

/// What `Window::step` observed.
#[derive(Debug)]
pub enum StepResult {
    /// An event arrived and was dispatched.
    Event(fresco_client::Event),
    /// The wait timed out — do periodic work and step again.
    Timeout,
    /// The server asked the window to close.
    Closed,
}

/// The activation token frescod minted for a press (tabula.md §2.1).
/// Only presses and drops carry one; an all-zero token means none (synthetic input).
/// Public for a handler that sees the raw event before dispatch.
pub fn activation_of(ev: &fresco_client::Event) -> Option<crate::clipboard::Token> {
    use fresco_client::Event;
    let tok = match ev {
        Event::Key { pressed: true, activation, .. } => *activation,
        Event::PointerButton { pressed: true, activation, .. } => *activation,
        Event::Drop { activation, .. } => *activation,
        _ => return None,
    };
    (tok != [0u8; 16]).then_some(tok)
}


/// The main window is now `width` x `height` points at `scale` (an
/// `EV_WINDOW_RESIZED`): note it in `k` and `size`. `None` if its size is
/// the same, else whether its width changed.
///
/// A new scale or a new size starts the surface's edges over (they are
/// placed from the window's own box, resolution-independence.md §5), so
/// every node is sent again, not only those whose points changed: one
/// left as it was keeps where the old edges put it. forum-bar, told 32 pt
/// for a moment during a live UI-size change, drew its hairline at 37 pt
/// where nothing pulled it to the 32 pt window's foot; told its real
/// 38 pt next, the hairline had not moved in points, was not sent again,
/// and stayed a pixel low, half of it past the window.
fn resized<V: View>(k: &mut f32, size: &mut (f32, f32), (width, height, scale): (f32, f32, f32), app: &mut App<V>) -> Option<bool> {
    if scale.is_finite() && scale > 0.0 && scale != *k {
        *k = scale;
        app.resend_all();
    }
    if (width, height) == *size {
        return None;
    }
    let wider = width != size.0;
    *size = (width, height);
    app.set_viewport(crate::geom::Size::new(width, height));
    app.resend_all();
    app.invalidate();
    Some(wider)
}

#[cfg(test)]
mod tests {
    use crate::{App, Color, Ctx, Node, Rect, View};

    /// A hairline whose points stay put while its window grows.
    struct Line;
    impl View for Line {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            ctx.add(Node::Rect { rect: Rect::new(0.0, 37.0, 100.0, 1.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
        }
    }

    #[test]
    fn a_resize_sends_every_node_again() {
        let mut app = App::new(Line);
        let (mut k, mut size) = (1.5, (1280.0, 32.0));
        assert!(!app.tick().is_empty());
        assert!(app.tick().is_empty(), "nothing changed");
        // The same scale, a new size: the line did not move in points, but
        // the surface placed it from the old window's edges.
        assert_eq!(super::resized(&mut k, &mut size, (1280.0, 38.0, 1.5), &mut app), Some(false));
        assert_eq!(size, (1280.0, 38.0));
        assert!(!app.tick().is_empty(), "the line is placed again for the new window");
        assert_eq!(super::resized(&mut k, &mut size, (1280.0, 38.0, 1.5), &mut app), None, "the same again is no news");
        assert!(app.tick().is_empty());
        assert_eq!(super::resized(&mut k, &mut size, (1300.0, 38.0, 2.0), &mut app), Some(true));
        assert_eq!(k, 2.0);
        assert!(!app.tick().is_empty());
    }

    #[test]
    fn wake_pipe_signals_poll_and_drain_clears_it() {
        let p = super::WakePipe::new().unwrap();
        let mut pfd = libc::pollfd {
            fd: p.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is 1 initialized `pollfd` over open `read_fd`.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
        p.notify();
        // SAFETY: `pfd` is 1 initialized `pollfd` over open `read_fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 1000) };
        assert!(rc > 0 && (pfd.revents & libc::POLLIN) != 0);
        p.drain();
        pfd.revents = 0;
        // SAFETY: `pfd` is 1 initialized `pollfd` over open `read_fd`.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
    }

    #[test]
    fn wait_duration_pauses_animations_and_timers_when_hidden() {
        use std::time::Duration;
        // Visible + animating -> 120 Hz frame pace (<= 8333 us).
        let vis_anim = super::wait_duration(true, true, None, 100.0, 100.0, None).unwrap();
        assert!(vis_anim <= Duration::from_micros(8_333));

        // Hidden + animating + no caller cap -> None (no 120 Hz ticks).
        assert_eq!(super::wait_duration(false, true, None, 100.0, 100.0, None), None);

        // Hidden + animating + caller cap -> respects caller cap.
        let five_s = Duration::from_secs(5);
        assert_eq!(super::wait_duration(false, true, None, 100.0, 100.0, Some(five_s)), Some(five_s));

        // Hidden + UI timer -> paused (None) while invisible.
        assert_eq!(super::wait_duration(false, false, Some(150.0), 100.0, 100.0, None), None);

        // Visible + UI timer -> fires at ~50 ms.
        let d = super::wait_duration(true, false, Some(150.0), 100.0, 100.0, None).unwrap();
        assert!(d >= Duration::from_millis(49) && d <= Duration::from_millis(51));
    }
}

/// Compute wait duration for `Window::wait_raw`. When `!visible`, both 120 Hz
/// client-driven animation ticks and UI timers are paused, leaving only `cap`.
fn wait_duration(
    visible: bool,
    wants_frame: bool,
    wake_at: Option<f64>,
    now_ms: f64,
    app_time_ms: f64,
    cap: Option<Duration>,
) -> Option<Duration> {
    if !visible {
        return cap;
    }
    if !wants_frame {
        // A timer (a tooltip's delay) bounds the wait.
        let Some(at) = wake_at else { return cap };
        let d = Duration::from_secs_f64((at - now_ms).max(0.0) / 1e3);
        return Some(cap.map_or(d, |c| c.min(d)));
    }
    const FRAME: Duration = Duration::from_micros(8_333);
    let since = Duration::from_secs_f64((now_ms - app_time_ms).max(0.0) / 1e3);
    let next = FRAME.saturating_sub(since);
    Some(cap.map_or(next, |c| c.min(next)))
}
