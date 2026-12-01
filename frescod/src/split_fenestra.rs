//! The broker's end of Fenestra (fenestra.md §3.2).
//!
//! `fenestrad` connects to `FRESCOD_FENESTRA_SOCK` with its authorized
//! peer UID (one link at a time) and speaks
//! [`fenestra_link`] records. While it has a session on, every renderer is
//! given two stream slots (`Msg::Remote`) and streams all its windows; the
//! broker relays a want to the renderer that has the window, and the
//! renderer's answer back, copying the bytes out of slots it created and
//! checking only their length and ticket: it never parses them. Each frame
//! it sends the layout (where the windows are) when it moved.
//!
//! frescod gets no network: the link is a local socket, and the network is
//! fenestrad's session jails' (§3.2, §11.5).

use std::collections::HashMap;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use fenestra_link::{placed_kind, Input, Placed, Rec};
use fresco_scene_server::window::{Compositor, DisplayEvent};
use fresco_split::chan::Shm;
use fresco_split::Msg;

use super::{Broker, Renderer};
#[path = "split_fenestra/tickets.rs"]
mod tickets;
use tickets::{Route, Tickets};

/// Each renderer's two stream slots.
pub(super) const STREAM_SLOT_BYTES: usize = 4 << 20;
/// Records queued for fenestrad; a fenestrad that lets this fill is cut
/// off rather than waited on (no renderer or frame waits on it).
const LINK_QUEUE: usize = 4096;
/// Input events a second from the link, and the burst it may save up.
const INPUT_PER_S: f64 = 2000.0;
const INPUT_BURST: f64 = 400.0;

#[derive(Default)]
pub(super) struct Link {
    tx: Option<SyncSender<Rec>>,
    sock: Option<UnixStream>,
    on: bool,
    session: Arc<()>,
    // Outstanding external tickets for this session and their original windows.
    pending: HashMap<u32, u32>,
    layout: Option<Rec>,
    chrome: Option<Rec>,
    /// The chrome could not be carried (logged once until it can again).
    chrome_refused: bool,
    /// The viewer's output (width, height, scale), and whether the frame
    /// loop has yet to act on a change of it.
    output: Option<(u32, u32, u32)>,
    output_moved: bool,
    /// Per-app resizes from the viewer since the last frame, latest a
    /// window; only placed windows get here, so it is bounded by the
    /// layout.
    resizes: HashMap<u32, (u32, u32)>,
}

/// A renderer's side of the remote session.
#[derive(Default)]
pub(super) struct RStream {
    slots: Option<[Shm; 2]>,
    session: Option<Arc<()>>,
    tickets: Tickets,
}

impl Link {
    fn end(&mut self, route: Route, now: Option<(u64, u64)>) {
        if self.pending.get(&route.ticket) == Some(&route.global) {
            self.pending.remove(&route.ticket);
            self.queue(Rec::End { window: route.global, ticket: route.ticket, now });
        }
    }

    /// A stalled link keeps its socket reservation through reader cleanup.
    fn queue(&mut self, rec: Rec) {
        let Some(tx) = self.tx.as_ref() else { return };
        match tx.try_send(rec) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                log::warn!("frescod: fenestrad stopped reading; cutting the link");
                self.tx = None;
                if let Some(s) = self.sock.as_ref() {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
            }
        }
    }

}

impl Broker {
    /// Listen for fenestrad on `path`.
    /// Viewers' input goes to `sink` as frescod's own devices' does.
    pub fn serve_fenestra(self: &Arc<Self>, path: &std::path::Path, uids: Vec<u32>, sink: Sender<DisplayEvent>) -> io::Result<()> {
        if std::fs::symlink_metadata(path).is_ok_and(|m| {
            use std::os::unix::fs::FileTypeExt;
            m.file_type().is_socket()
        }) {
            std::fs::remove_file(path)?;
        }
        let l = UnixListener::bind(path)?;
        {
            use std::os::unix::fs::PermissionsExt;
            // Anyone may connect; only the listed uids are kept.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        }
        eprintln!("frescod: fenestra link on {} (uids {uids:?})", path.display());
        let me = self.clone();
        std::thread::Builder::new().name("frescod-fenestra-accept".into()).spawn(move || {
            for s in l.incoming() {
                let s = match s {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("frescod: fenestra accept: {e}");
                        return;
                    }
                };
                let uid = crate::socket_server::peer_xucred(&s).map(|(_, u)| u);
                if !uid.is_some_and(|u| uids.contains(&u)) {
                    log::warn!("frescod: fenestra link from uid {uid:?} refused");
                    continue;
                }
                if me.fen.lock().unwrap().sock.is_some() {
                    log::warn!("frescod: a second fenestra link refused");
                    continue;
                }
                let (me, sink) = (me.clone(), sink.clone());
                let _ = std::thread::Builder::new().name("frescod-fenestra".into()).spawn(move || {
                    let why = me.fenestra(s, &sink);
                    log::info!("frescod: fenestra link ended: {why}");
                });
            }
        })?;
        Ok(())
    }

    fn fenestra(self: &Arc<Self>, s: UnixStream, sink: &Sender<DisplayEvent>) -> String {
        let (tx, rx) = mpsc::sync_channel::<Rec>(LINK_QUEUE);
        let (Ok(mut w), Ok(mut r)) = (s.try_clone(), s.try_clone()) else { return "cannot clone the socket".into() };
        {
            let mut f = self.fen.lock().unwrap();
            if f.sock.is_some() { return "a second fenestra link refused".into(); }
            f.tx = Some(tx);
            f.sock = Some(s);
            f.layout = None;
            f.resizes.clear();
        }
        let writer = std::thread::Builder::new().name("frescod-fenestra-out".into()).spawn(move || {
            for rec in rx.iter() {
                if fenestra_link::write(&mut w, &rec).is_err() {
                    let _ = w.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        });
        let why = match writer {
            Ok(_) => self.read_link(&mut r, sink),
            Err(e) => e.to_string(),
        };
        self.end_link();
        why
    }

    fn read_link(&self, r: &mut UnixStream, sink: &Sender<DisplayEvent>) -> String {
        let mut inputs = super::Bucket::new(INPUT_PER_S, INPUT_BURST);
        let mut pointer = Pointer::default();
        loop {
            let rec = match fenestra_link::read(r) {
                Ok(Some(rec)) if !rec.from_broker() => rec,
                Ok(Some(rec)) => return format!("refused {rec:?} (a broker's record)"),
                Ok(None) => return "closed".into(),
                Err(e) => return e.to_string(),
            };
            match rec {
                Rec::Session { on } => self.set_remote(on),
                // fenestra-link checked it: an IP address, a printable name.
                Rec::Viewer { viewers, addr, key } => crate::viewed::set_viewer(viewers, &addr, &key),
                Rec::Peer { .. } => return "refused a Peer (a session's record)".into(),
                Rec::Want { window, ticket, base, features } => {
                    if let Err(e) = self.want(window, ticket, base, features) { return e; }
                }
                Rec::Output { width, height, scale_milli } => {
                    let mut f = self.fen.lock().unwrap();
                    if f.on && f.output != Some((width, height, scale_milli)) {
                        f.output = Some((width, height, scale_milli));
                        f.output_moved = true;
                        drop(f);
                        self.redraw.wake();
                    }
                }
                Rec::Input(i) => {
                    // A flood only slows this link (its socket fills).
                    inputs.take();
                    if !self.remote_on() {
                        continue;
                    }
                    // A pointer in, focus on or size for a window is taken only in a per-app
                    // session (no WM: in a desktop the person sees the WM's
                    // stacking), and only for a window this link was last
                    // told of: the session's own check is a jail's that
                    // parses peer bytes, so it is not the one relied on.
                    let i = match i {
                        Input::MotionIn { window, .. } | Input::Focus { window } | Input::Resize { window, .. } if !self.placed_in_apps(window) => continue,
                        Input::Focus { window } => {
                            if let Ok(id) = u16::try_from(window) {
                                if self.comp.lock().unwrap().remote_focus(id, crate::activation::sheet_uids()) {
                                    self.redraw.wake();
                                }
                            }
                            continue;
                        }
                        Input::Resize { window, width, height } => {
                            // Latest wins; the frame applies at most one
                            // a window (`apply_remote_resizes`).
                            self.fen.lock().unwrap().resizes.insert(window, (width, height));
                            self.redraw.wake();
                            continue;
                        }
                        i => i,
                    };
                    let placed = |w: u32| self.placed_in_apps(w);
                    remote_input(&self.comp, sink, i, &mut pointer, &placed);
                }
                _ => unreachable!("from_broker() covers the rest"),
            }
        }
    }

    /// Once a frame: the viewer's latest size for each window it resized,
    /// each side at most the screen's, for a window still placed.
    pub(super) fn apply_remote_resizes(&self) {
        let r = std::mem::take(&mut self.fen.lock().unwrap().resizes);
        if r.is_empty() {
            return;
        }
        let screen = self.screen();
        for (window, (w, h)) in r {
            let Ok(id) = u16::try_from(window) else { continue };
            if self.placed_in_apps(window) {
                self.comp.lock().unwrap().remote_resize(id, w, h, (screen.0.max(1), screen.1.max(1)));
            }
        }
    }

    /// Whether `window` was in the last layout sent on this link, and
    /// that layout was a per-app one with no WM running now.
    fn placed_in_apps(&self, window: u32) -> bool {
        if self.comp.lock().unwrap().wm_running {
            return false;
        }
        let f = self.fen.lock().unwrap();
        matches!(&f.layout, Some(Rec::Layout { desktop: false, windows, .. }) if windows.iter().any(|p| p.window == window))
    }

    fn end_link(&self) {
        self.set_remote(false);
        {
            let mut f = self.fen.lock().unwrap();
            if let Some(s) = f.sock.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            f.tx = None;
        }
    }

    pub(super) fn to_fenestra(&self, rec: Rec) {
        self.fen.lock().unwrap().queue(rec);
    }

    fn set_remote(&self, on: bool) {
        {
            let mut f = self.fen.lock().unwrap();
            if f.on == on {
                return;
            }
            for (ticket, window) in std::mem::take(&mut f.pending) {
                f.queue(Rec::End { window, ticket, now: None });
            }
            f.session = Arc::new(());
            f.on = on;
            f.layout = None;
            f.resizes.clear();
            f.chrome = None;
            if !on && f.output.take().is_some() {
                f.output_moved = true;
            }
        }
        log::info!("frescod: remote session {}", if on { "on" } else { "off" });
        let rs: Vec<Arc<Renderer>> = self.renderers.lock().unwrap().values().cloned().collect();
        for r in rs {
            self.sync_stream(&r);
        }
        self.redraw.wake();
    }

    /// Start or stop `r`'s streams. Called for a new renderer too.
    pub(super) fn sync_stream(&self, r: &Renderer) {
        let mut st = r.stream.lock().unwrap();
        let (session, on) = {
            let f = self.fen.lock().unwrap();
            if st.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &f.session)) || (!f.on && st.session.is_none()) {
                return;
            }
            (f.session.clone(), f.on)
        };
        // Session changes already terminated the previous link's pending wants.
        drop(st.tickets.reset_slots());
        st.session = Some(session);
        st.slots = None;
        if !on {
            let _ = r.tell(&Msg::Remote { on: false, bytes: 0 }, &[]);
            return;
        }
        let [Ok(a), Ok(b)] = [Shm::create(STREAM_SLOT_BYTES), Shm::create(STREAM_SLOT_BYTES)] else {
            log::warn!("frescod: client {}: no stream slots", r.client_id);
            // Cancels old renderer output even if allocation failed during a reconnect.
            let _ = r.tell(&Msg::Remote { on: false, bytes: 0 }, &[]);
            return;
        };
        if r.tell(&Msg::Remote { on: true, bytes: STREAM_SLOT_BYTES as u32 }, &[a.fd(), b.fd()]).is_ok() {
            st.slots = Some([a, b]);
        }
    }

    pub(super) fn remote_on(&self) -> bool {
        self.fen.lock().unwrap().on
    }

    fn want(&self, global: u32, ticket: u32, base: Option<(u64, u64)>, features: u32) -> Result<(), String> {
        let route = Route { global, ticket };
        let session = {
            let mut f = self.fen.lock().unwrap();
            if f.pending.contains_key(&ticket) { return Err(format!("duplicate Fenestra ticket {ticket}")); }
            if f.pending.len() >= tickets::MAX_TICKETS {
                f.queue(Rec::End { window: global, ticket, now: None });
                return Ok(());
            }
            f.pending.insert(ticket, global);
            f.session.clone()
        };
        let rs: Vec<Arc<Renderer>> = self.renderers.lock().unwrap().values().cloned().collect();
        for r in rs {
            // Lock order: windows, renderer stream, link. Registration and
            // nonblocking send complete before this mapping can be destroyed.
            let wins = r.wins.lock().unwrap();
            let Some((&local, _)) = wins.iter().find(|(_, w)| u32::from(w.global) == global) else { continue };
            let mut st = r.stream.lock().unwrap();
            let mut f = self.fen.lock().unwrap();
            if !Arc::ptr_eq(&f.session, &session) { return Ok(()); }
            if f.on && !r.gone.load(std::sync::atomic::Ordering::Relaxed) && st.slots.is_some()
                && st.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &session)) {
                match st.tickets.start(local, route) {
                    Ok(Some(id)) => {
                        if r.tell(&Msg::StreamWant { window: local, ticket: id, base, features }, &[]).is_ok() { return Ok(()); }
                        st.tickets.finish(id, local)?;
                    }
                    Ok(None) => {}
                    Err(why) => {
                        log::warn!("frescod: client {} retiring renderer: {why}", r.client_id);
                        r.chan.shutdown();
                    }
                }
            }
            f.end(route, None);
            return Ok(());
        }
        let mut f = self.fen.lock().unwrap();
        if Arc::ptr_eq(&f.session, &session) { f.end(route, None); }
        Ok(())
    }

    pub(super) fn cancel_wants(&self, r: &Renderer, window: Option<u32>) {
        let mut st = r.stream.lock().unwrap();
        let mut f = self.fen.lock().unwrap();
        let current = st.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &f.session));
        let mut end = |route| if current { f.end(route, None); };
        if let Some(global) = window {
            st.tickets.cancel_window(global).for_each(&mut end);
        } else {
            st.tickets.reset_slots().for_each(&mut end);
            st.slots = None;
        }
    }

    pub(super) fn stream_record(&self, r: &Renderer, m: Msg) -> Result<(), String> {
        let local = m.window();
        if let Msg::StreamChanged { .. } = m {
            if let Some(w) = r.wins.lock().unwrap().get(&local) {
                self.to_fenestra(Rec::Changed { window: u32::from(w.global) });
            }
            return Ok(());
        }
        let mut st = r.stream.lock().unwrap();
        match m {
            Msg::StreamData { ticket, slot, len, .. } => {
                if slot >= 2 || len == 0 || len as usize > STREAM_SLOT_BYTES || len as usize > fenestra_link::MAX_DATA {
                    return Err(format!("invalid stream slot {slot} or length {len}"));
                }
                if st.tickets.old_slots(ticket) { return Ok(()); }
                let route = st.tickets.route(ticket, local)?;
                let slots = st.slots.as_ref().ok_or("stream data with no slots")?;
                let data = slots[slot as usize].as_slice().get(..len as usize).ok_or("stream chunk too long")?;
                if let Some(route) = route {
                    let bytes = data.to_vec(); // copy before returning this slot's credit
                    let mut f = self.fen.lock().unwrap();
                    if st.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &f.session)) {
                        f.queue(Rec::Data { window: route.global, ticket: route.ticket, bytes });
                    }
                }
                // Return credit only against the slots this chunk used. A
                // canceled window can still have a chunk in these slots.
                r.tell(&Msg::StreamDone { slot }, &[])?;
            }
            Msg::StreamEnd { ticket, now, .. } => {
                if st.tickets.old_slots(ticket) { return Ok(()); }
                if let Some(route) = st.tickets.finish(ticket, local)? {
                    let mut f = self.fen.lock().unwrap();
                    if st.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &f.session)) { f.end(route, now); }
                }
            }
            _ => unreachable!("only stream records come here"),
        }
        Ok(())
    }

    /// Disconnect pressed at the seat (viewed.rs): fenestrad ends every
    /// session, and frescod stops this one itself at once (no stream, no
    /// input), whatever fenestrad does.
    pub(crate) fn disconnect(&self) {
        self.to_fenestra(Rec::Disconnect);
        self.set_remote(false);
    }

    /// Whether a remote session is on (the seat shows the viewed screen).
    pub(crate) fn viewed(&self) -> bool {
        self.remote_on()
    }

    /// The viewer's output, if it changed since the last call: `Some(None)`
    /// when the session that set it ended (fenestra.md §4.1).
    pub(crate) fn take_output(&self) -> Option<Option<(u32, u32, u32)>> {
        let mut f = self.fen.lock().unwrap();
        std::mem::replace(&mut f.output_moved, false).then_some(f.output)
    }

    /// Once a frame, while a session is on: frescod's own chrome layer
    /// (`c`, at the screen's origin) and the background, if they changed.
    /// A viewer draws them over and under the windows (fenestra.md §11.5).
    pub(crate) fn send_chrome(&self, c: &crate::pack::WindowFrame) {
        if !self.remote_on() {
            return;
        }
        let made = if c.paths.is_empty() && c.batches.is_empty() && c.glyph_batches.is_empty() && c.fills.is_empty() && c.frame.is_none() && c.pixels.is_none() && c.pos == (0.0, 0.0) {
            let lut = fresco_compute::lut();
            let bg = fresco_compute::CLEAR_COLOR;
            let enc = |v: f32| fresco_compute::reference::encode(&lut, v) as u8;
            fenestra_link::chrome::Chrome::from_rects(
                [enc(bg[0]), enc(bg[1]), enc(bg[2])],
                c.size,
                c.rects.iter().map(|n| ([n.position[0], n.position[1], n.size[0], n.size[1]], n.color, n.radius)),
            )
            .map_err(|e| e.to_string())
        } else {
            Err("a chrome layer with more than rects".to_string())
        };
        let mut f = self.fen.lock().unwrap();
        let rec = match made {
            Ok(ch) => {
                f.chrome_refused = false;
                Rec::Chrome(ch)
            }
            Err(e) => {
                if !std::mem::replace(&mut f.chrome_refused, true) {
                    log::warn!("frescod: the chrome is not sent to viewers: {e}");
                }
                return;
            }
        };
        if f.chrome.as_ref() == Some(&rec) {
            return;
        }
        f.chrome = Some(rec.clone());
        drop(f);
        self.to_fenestra(rec);
    }

    /// Once a frame, while a session is on: where the renderers' windows
    /// are, bottom to top, if that moved.
    pub(super) fn send_layout(&self) {
        if !self.remote_on() {
            return;
        }
        let owned: HashMap<u32, ()> = self
            .renderers
            .lock()
            .unwrap()
            .values()
            .flat_map(|r| r.wins.lock().unwrap().values().map(|w| (w.global as u32, ())).collect::<Vec<_>>())
            .collect();
        let screen = self.screen();
        let (desktop, windows): (bool, Vec<Placed>) = {
            let c = self.comp.lock().unwrap();
            let desktop = c.wm_running;
            // A slot or pop-up names the top-level window it belongs to
            // (through pop-ups of pop-ups and slots of slots), and is left
            // out unless that window is placed below it.
            let root = |mut id: u16| {
                for _ in 0..16 {
                    let w = c.windows.get(&id)?;
                    match (w.slot.map(|s| s.parent), w.popup.as_ref().map(|p| p.parent)) {
                        (Some(p), _) | (None, Some(p)) => id = p,
                        (None, None) => return Some(id),
                    }
                }
                None
            };
            let mut tops: Vec<u32> = Vec::new();
            let mut windows = Vec::new();
            for id in &c.z_order {
                if windows.len() == fenestra_link::MAX_LAYOUT {
                    break;
                }
                let Some(w) = c.windows.get(id) else { continue };
                if !owned.contains_key(&(*id as u32)) || !w.rendering {
                    continue;
                }
                let kind = if w.slot.is_some() { placed_kind::SLOT } else if w.popup.is_some() { placed_kind::POPUP } else { placed_kind::TOP };
                let parent = match kind {
                    placed_kind::TOP => 0,
                    _ => match root(*id).map(u32::from) {
                        Some(r) if tops.contains(&r) => r,
                        _ => continue,
                    },
                };
                if kind == placed_kind::TOP {
                    tops.push(*id as u32);
                }
                windows.push(Placed {
                    window: *id as u32,
                    x: w.pos.0.round() as i32,
                    y: w.pos.1.round() as i32,
                    width: self.dim(w.size.0, screen.0),
                    height: self.dim(w.size.1, screen.1),
                    parent,
                    kind,
                });
            }
            (desktop, windows)
        };
        let rec = Rec::Layout { screen: (screen.0.max(1), screen.1.max(1)), desktop, windows };
        let mut f = self.fen.lock().unwrap();
        if f.layout.as_ref() == Some(&rec) {
            return;
        }
        f.layout = Some(rec.clone());
        drop(f);
        self.to_fenestra(rec);
    }
}

/// The viewer's pointer as the link last moved it.
#[derive(Default)]
struct Pointer {
    modifiers: u8,
    /// Per-app sessions: the window the pointer is in and where, which
    /// its buttons and scrolls go to (the host may stack another window
    /// over that point).
    pinned: Option<(u32, f32, f32)>,
}

/// Route one viewer input event as frescod's input injector routes its
/// own: the same cursor, hit-test and focus. Remote input mints no
/// activation token (fenestra.md §11: what a remote press may authorise is
/// decided separately).
fn remote_input(comp: &Arc<Mutex<Compositor>>, sink: &Sender<DisplayEvent>, i: Input, p: &mut Pointer, placed: &dyn Fn(u32) -> bool) {
    use crate::injector_reader::{cursor_here, cursor_to, focused_window};
    // Where a button or scroll lands: in the pinned window (asked again,
    // so one gone, held or no longer placed since takes nothing), else
    // the hit-test's.
    let at = |p: &Pointer| match p.pinned {
        Some((w, _, _)) if !placed(w) => (0.0, 0.0, 0),
        Some((w, x, y)) => {
            let (t, (lx, ly)) = comp.lock().unwrap().pointer_in(w as u16, x, y);
            (lx, ly, t as u32)
        }
        None => cursor_here(comp),
    };
    let ev = match i {
        Input::Motion { x, y } => {
            p.pinned = None;
            let (w, h, _) = crate::screen::get();
            let (lx, ly, target) = cursor_to(comp, x.min(w.max(1) as f32 - 1.0), y.min(h.max(1) as f32 - 1.0));
            DisplayEvent::InputPointerMotion { window_id: target, x: lx, y: ly }
        }
        Input::MotionIn { window, x, y } => {
            let Ok(id) = u16::try_from(window) else { return };
            let (t, (lx, ly)) = comp.lock().unwrap().pointer_in(id, x, y);
            p.pinned = (t != 0).then_some((window, x, y));
            DisplayEvent::InputPointerMotion { window_id: t as u32, x: lx, y: ly }
        }
        Input::Button { button, pressed } => {
            let (lx, ly, target) = at(p);
            if pressed && button == 1 {
                comp.lock().unwrap().press_focus(target as u16);
            }
            DisplayEvent::InputPointerButton { window_id: target, x: lx, y: ly, button, pressed, modifiers: p.modifiers, activation: [0; 16] }
        }
        Input::Key { usage, pressed, modifiers: m } => {
            p.modifiers = m;
            DisplayEvent::InputKey { window_id: focused_window(comp), hid_usage: usage, pressed, modifiers: m, activation: [0; 16], repeat: false }
        }
        Input::Scroll { dx, dy } => {
            let (_, _, target) = at(p);
            DisplayEvent::InputPointerScroll { window_id: target, dx, dy, phase: 0 }
        }
        // Taken by the link loop itself.
        Input::Focus { .. } | Input::Resize { .. } => return,
    };
    let _ = sink.send(ev);
}

#[cfg(test)]
#[path = "split_fenestra/broker_tests.rs"]
mod broker_tests;
