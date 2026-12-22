#![allow(dead_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
//! fresco-renderer: one client connection's window renderer (F4b,
//! docs/spec/fresco-f4-split.md; threat model §2.5.2).
//!
//! frescod in split mode (`FRESCOD_SPLIT=1`) accepts a client and hands
//! the connection to a fresh fresco-renderer, so the process that parses
//! the client's scene graph, textures and fonts holds nothing but that
//! client's own state: no GPU, no display, no input devices, no other
//! client. It speaks to the broker only in fixed records (`fresco_split`):
//!
//! - stdin is the broker channel. Its first record, `CLIENT`, brings the
//!   client's socket and the display mode; the renderer serves the client
//!   with the same reader/writer and scene server frescod runs in-process.
//!   (Under `portcullis exec` a jail gets only its three stdio fds, so
//!   everything else arrives over the channel.)
//! - The renderer declares the client's windows; the broker answers with
//!   two frame slots per window and the size it decided; the renderer packs
//!   each window's scene into a free slot and says `FRAME_READY`.
//!
//! - In pixel mode (`CLIENT.pixels`, frescod's compute renderer) it also
//!   rasters each window with the Tier-2 kernels and sends the pixels, so
//!   a hostile scene is rastered here, in this client's jail, never in
//!   frescod. The kernels come precompiled with the bundle
//!   (`/usr/local/share/fresco-kernels`, made by `--seed-kernels`), or are
//!   compiled into `/tmp` on start.
//!
//! It reads no environment beyond `RUST_LOG` and `FRESCO_COMPUTE_CACHE`,
//! writes only stderr, and exits when either the client or the broker goes.
//! `fresco-renderer --seed-kernels <dir>` compiles the kernels into `dir`
//! and exits (bundle build time).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fresco_protocol::WmRole;
use fresco_scene_server::cas::store::CasStore;
use fresco_scene_server::command::envelope_frontend::{EnvelopeFrontend, Outbound};
use fresco_scene_server::scene::graph::SceneGraph;
use fresco_scene_server::scene::slots::SlotTable;
use fresco_scene_server::window::{Compositor, DisplayEvent};
use fresco_split::chan::{Chan, Recv, Shm};
use fresco_split::{slot, Input, Msg, Role, MAX_WINDOWS, MAX_WINDOW_DIM};

#[path = "../chrome.rs"]
mod chrome;
#[path = "../laminar.rs"]
mod laminar;
use fresco_render_core::pack;
use fresco_render_core::sprites;
#[path = "../redraw.rs"]
mod redraw;
#[path = "../remote_stream.rs"]
mod remote_stream;
#[path = "../credential.rs"]
#[allow(dead_code)]
mod credential;
#[path = "../activation.rs"]
#[allow(dead_code)]
mod activation;
#[path = "../lock.rs"]
#[allow(dead_code)]
mod lock;
#[path = "../socket_server.rs"]
mod socket_server;
#[path = "../fenrec.rs"]
mod fenrec;
/// Renderers hold no capabilities (fresco-capabilities.md §2): the front
/// end decides them. The shared socket code's calls are no-ops here.
mod caps {
    pub fn admit(_id: u8, _uid: Option<u32>, _embed: bool) {}
    pub fn forget(_id: u8) {}
}

/// The client's id inside this renderer: it is the only one.
const CLIENT: u8 = 1;
const BROKER_FD: i32 = 0;

/// One of the client's windows, as the broker knows it.
struct Win {
    slots: Option<[Shm; 2]>,
    /// Slots the broker has not given back yet.
    busy: [bool; 2],
    /// The size the broker decided; nothing is drawn before it says.
    size: Option<(u32, u32)>,
    /// Signature of the last frame sent, so an unchanged window is not
    /// sent again.
    sig: Option<u64>,
    seq: u32,
    /// Last requested scene receipt attempted by the renderer.
    receipt: u64,
    title: String,
    /// The minimum size last told, points.
    min_size: (u32, u32),
    /// Pixel mode: the window as last drawn, its tiles' signatures, the
    /// drawing each slot holds (seq, 0 none), and recent frames' damage.
    px: Vec<u32>,
    tiles: Option<Vec<u64>>,
    slot_seq: [u32; 2],
    history: std::collections::VecDeque<(u32, Option<slot::Rect>)>,
    /// The scroll viewports of the drawing in `px`, each with its key
    /// (content hash and the uploads of the slots it samples).
    scrolls: Vec<(pack::Scroll, u64)>,
    /// A pop-up: the `PopupPlace` last sent, and the time it was shown
    /// (`Popup::shown`) that it was sent for.
    popup: Option<(Msg, u32)>,
    /// Packed mode: its client was told its frame does not fit a slot
    /// (`budget::RASTER_TIME`); told again only after a frame fits.
    too_big: bool,
    /// The monitor frescod was told to put it full screen on.
    full_screen: Option<u64>,
    /// The key of the scene last drawn ([`pack::SceneState::window_key`]).
    key: Option<u64>,
    /// Pixel mode, while the window has sprites: their drawing.
    sprites: Option<sprites::Sprites>,
    /// Whether the window is currently visible on screen (not occluded or locked out).
    visible: bool,
}

impl Default for Win {
    fn default() -> Self {
        Self {
            slots: None,
            busy: [false; 2],
            size: None,
            sig: None,
            seq: 0,
            receipt: 0,
            title: String::new(),
            min_size: (0, 0),
            px: Vec::new(),
            tiles: None,
            slot_seq: [0; 2],
            history: std::collections::VecDeque::new(),
            scrolls: Vec::new(),
            popup: None,
            too_big: false,
            full_screen: None,
            key: None,
            sprites: None,
            visible: true,
        }
    }
}

impl Win {
    /// Forget what was drawn: the next frame is drawn and sent whole.
    fn forget(&mut self) {
        self.sig = None;
        self.key = None;
        self.sprites = None;
        self.tiles = None;
        self.scrolls.clear();
        self.slot_seq = [0; 2];
        self.history.clear();
    }

    /// What slot `i` lacks of drawing `seq` (the newest in `history`):
    /// the damage since the drawing it holds; `None` for all of it.
    fn stale(&self, i: usize) -> Option<slot::Rect> {
        let had = self.slot_seq[i];
        if had == 0 {
            return None;
        }
        let mut r: Option<slot::Rect> = None;
        let mut reached = false;
        for &(seq, d) in self.history.iter().rev() {
            if seq == had {
                reached = true;
                break;
            }
            let d = d?;
            r = Some(r.map_or(d, |r| union(r, d)));
        }
        if !reached {
            return None;
        }
        Some(r.unwrap_or([0, 0, 1, 1]))
    }
}

fn union(a: slot::Rect, b: slot::Rect) -> slot::Rect {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// Raster `frame` into `w.px`: only the tiles whose signatures changed.
/// `Ok(Some(damage))`: the drawing changed, inside `damage` against the
/// previous one (`None`: anywhere); `Ok(None)`: not a pixel changed.
fn raster(
    t2: &fresco_compute::tier2::Tier2,
    w: &mut Win,
    frame: &fresco_compute::Frame,
    width: u32,
    height: u32,
    scrolls: Vec<(pack::Scroll, u64)>,
    _commit: u64,
) -> Result<Option<Option<slot::Rect>>, String> {
    use fresco_compute::damage;
    let n = width as usize * height as usize;
    if w.px.len() != n {
        w.px = vec![0; n];
        w.tiles = None;
    }
    let sig = damage::tile_signatures(frame);
    let h = &frame.header;
    if w.tiles.is_none() {
        t2.render(frame, &mut w.px).map_err(|e| e.to_string())?;
        #[cfg(feature = "i0-raster-check")]
        eprintln!("commit={_commit} i0_raster width={width} height={height} tiles={} full=true", h.tiles_x * h.tiles_y);
        w.tiles = Some(sig);
        w.scrolls = scrolls;
        return Ok(Some(None));
    }
    let sh = pack::shifts(&w.scrolls, &scrolls);
    w.scrolls = scrolls;
    let held = w.tiles.as_mut().unwrap();
    let out = if sh.is_empty() { damage::Shifted::default() } else { damage::shift(&mut w.px, width, height, &sig, held, &sh) };
    let dirty = damage::dirty(&sig, Some(held));
    let tiles = damage::rects(&dirty, h.tiles_x, h.tiles_y, fresco_compute::tier2::Tier2::MAX_TILE_RECTS);
    let moved = out.changed;
    if tiles.is_empty() && moved.is_none() {
        return Ok(None);
    }
    if let Err(e) = t2.render_rects(frame, &mut w.px, &tiles, &out.pixels) {
        // What `px` holds is now neither frame: draw the next one whole.
        w.tiles = None;
        return Err(e.to_string());
    }
    #[cfg(feature = "i0-raster-check")]
    {
        let mut reference = vec![0; n];
        t2.render(frame, &mut reference).map_err(|e| e.to_string())?;
        let mismatches = reference.iter().zip(&w.px).filter(|(a,b)| a!=b).count();
        let touched = damage::tiles_after_plan(width, height, &sig, held, &out.pixels, usize::MAX);
        let count: u64 = touched.iter().map(|r| u64::from(r[2] - r[0]) * u64::from(r[3] - r[1])).sum();
        eprintln!("commit={_commit} i0_raster width={width} height={height} tiles={count} tile_rects={touched:?} full=false pixel_mismatches={mismatches}");
        if mismatches != 0 { return Err("incremental raster differs from full frame".into()); }
    }
    w.tiles = Some(sig);
    let t = fresco_compute::TILE;
    let r = tiles.iter().map(|r| [r[0] * t, r[1] * t, (r[2] * t).min(width), (r[3] * t).min(height)]).chain(moved).reduce(union);
    Ok(Some(r.filter(|r| r[0] < r[2] && r[1] < r[3])))
}

/// A video layer's slots from the broker (fresco-video.md §10, decision
/// 6): frames are converted here, in this jail, into a free one.
struct VRing {
    size: (u32, u32),
    slots: Option<[Shm; 2]>,
    busy: [bool; 2],
    /// The newest frame converted while no slot was free (or before the
    /// slots came): sent when one is, so a single frame (a paused player
    /// after a move) is not lost.
    pending: Option<(Vec<u32>, u32, u64)>,
}

impl VRing {
    fn new(size: (u32, u32)) -> VRing {
        VRing { size, slots: None, busy: [false; 2], pending: None }
    }

    /// A free slot as words, with its index.
    fn free(&mut self) -> Option<(usize, &mut [u32])> {
        let n = self.size.0 as usize * self.size.1 as usize;
        let i = (0..2).find(|&i| !self.busy[i])?;
        let bytes = self.slots.as_mut()?[i].as_mut_slice();
        if bytes.len() < n * 4 || bytes.as_ptr() as usize % 4 != 0 {
            return None;
        }
        // SAFETY: the slot is our own mapping, page aligned, at least n
        // words long, and nothing else here touches it until VIDEO_DONE.
        Some((i, unsafe { std::slice::from_raw_parts_mut(bytes.as_mut_ptr() as *mut u32, n) }))
    }

    /// Send the pending frame if a slot is free.
    fn flush(&mut self, broker: &Chan, window: u32, layer: u32) {
        let Some((px, seq, present_ns)) = self.pending.take() else { return };
        let Some((i, words)) = self.free() else {
            self.pending = Some((px, seq, present_ns));
            return;
        };
        words.copy_from_slice(&px);
        self.busy[i] = true;
        send(broker, &Msg::VideoFrame { window, layer, slot: i as u32, seq, present_ns });
    }
}

type VRings = Arc<Mutex<HashMap<(u32, u32), VRing>>>;

/// Where the frontend's video frames go: into the broker's slots.
struct VideoToBroker {
    broker: Arc<Chan>,
    rings: VRings,
}

impl fresco_scene_server::video::VideoSink for VideoToBroker {
    fn place(&self, window: u32, layer: u32, rect: Option<[i32; 4]>, protected: bool) {
        if let Some(r) = rect {
            let size = (r[2] as u32, r[3] as u32);
            let mut rings = self.rings.lock().unwrap();
            let ring = rings.entry((window, layer)).or_insert_with(|| VRing::new((0, 0)));
            if ring.size != size {
                *ring = VRing::new(size);
                send(&self.broker, &Msg::VideoRing { window, layer, width: size.0, height: size.1 });
            }
        }
        send(&self.broker, &Msg::VideoPlace { window, layer, rect, protected });
    }

    fn frame(&self, window: u32, layer: u32, w: u32, h: u32, seq: u32, present_ns: u64, fill: &mut dyn FnMut(&mut [u32])) {
        let mut rings = self.rings.lock().unwrap();
        let Some(ring) = rings.get_mut(&(window, layer)).filter(|r| r.size == (w, h)) else { return };
        if let Some((i, words)) = ring.free() {
            fill(words);
            ring.busy[i] = true;
            ring.pending = None;
            send(&self.broker, &Msg::VideoFrame { window, layer, slot: i as u32, seq, present_ns });
        } else {
            // Kept until a slot is free; an older pending one is dropped.
            let mut px = vec![0u32; w as usize * h as usize];
            fill(&mut px);
            ring.pending = Some((px, seq, present_ns));
        }
    }

    fn rate(&self, window: u32, layer: u32, hz_milli: u32) {
        send(&self.broker, &Msg::VideoRate { window, layer, hz_milli });
    }

    fn destroy(&self, window: u32, layer: u32) {
        self.rings.lock().unwrap().remove(&(window, layer));
        send(&self.broker, &Msg::VideoDestroy { window, layer });
    }
}

#[derive(Default)]
struct State {
    wins: HashMap<u32, Win>,
    /// Formats of the drag the next DRAG Enter brings.
    drag_offers: Vec<String>,
    /// The span the next SPAN_DONE completes: its window, tiles and
    /// hidden strips.
    span: Option<(u32, Vec<fresco_protocol::SpanTile>, Vec<[u32; 4]>)>,
    /// Scene streams for a remote session (fenestra.md §3.2).
    remote: remote_stream::Remote,
}

/// Where the bundle carries the precompiled kernels.
const BUNDLED_KERNELS: &str = "/usr/local/share/fresco-kernels";

/// The Tier-2 kernels, for pixel mode.
fn kernels() -> Result<fresco_compute::tier2::Tier2, String> {
    let dir = match std::env::var_os("FRESCO_COMPUTE_CACHE") {
        Some(d) => std::path::PathBuf::from(d),
        None if std::path::Path::new(BUNDLED_KERNELS).is_dir() => BUNDLED_KERNELS.into(),
        None => {
            let d = std::path::PathBuf::from("/tmp/fresco-kernels");
            #[cfg(feature = "cranelift")]
            fresco_compute::tier2::Tier2::seed_cache(&d).map_err(|e| format!("compile the kernels: {e}"))?;
            d
        }
    };
    let compiler = atrium_spv_loader::LoaderConfig::production().compile_binary;
    fresco_compute::tier2::Tier2::new(dir.clone(), compiler).map_err(|e| format!("kernels in {}: {e}", dir.display()))
}

fn main() {
    let _ = env_logger::try_init();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--seed-kernels") {
        #[cfg(feature = "cranelift")]
        {
            let Some(d) = args.get(2) else { eprintln!("usage: fresco-renderer --seed-kernels <dir>"); std::process::exit(2) };
            if let Err(e) = fresco_compute::tier2::Tier2::seed_cache(std::path::Path::new(d)) {
                eprintln!("fresco-renderer: {e}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        #[cfg(not(feature = "cranelift"))]
        {
            eprintln!("fresco-renderer: built without the cranelift feature");
            std::process::exit(1);
        }
    }
    // SAFETY: stdin is the broker channel; nothing else here owns it.
    let broker = Arc::new(Chan::from_fd(unsafe { OwnedFd::from_raw_fd(BROKER_FD) }));
    let (client, (sw, sh, refresh), pixels, new_scale) = match broker.recv() {
        Ok(Recv::Msg(Msg::Client { width, height, refresh_mhz, pixels, scale_milli }, fds)) if fds.len() == 1 => {
            (UnixStream::from(fds.into_iter().next().unwrap()), (width, height, refresh_mhz), pixels, scale_milli)
        }
        _ => {
            log::warn!("fresco-renderer: the first record was not CLIENT with one fd");
            std::process::exit(1);
        }
    };

    // Pixel mode: no kernels, no service (frescod then has no window to
    // show for this client, rather than one rastered outside the jail).
    let t2 = if pixels {
        match kernels() {
            Ok(k) => Some(k),
            Err(e) => {
                log::error!("fresco-renderer: pixel mode: {e}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    let cas = Arc::new(Mutex::new(CasStore::new()));
    let scene = Arc::new(Mutex::new(SceneGraph::new()));
    let slots = Arc::new(Mutex::new(SlotTable::new()));
    let comp = Arc::new(Mutex::new(Compositor::new_with_window0(scene, slots)));
    // Pop-ups are frescod's to check, place and dismiss (fresco-popups.md §3).
    comp.lock().unwrap().popups_upstream = true;
    // The scale its windows open at until frescod says otherwise.
    comp.lock().unwrap().new_scale_milli = new_scale;
    let (ev_tx, ev_rx) = mpsc::channel();
    comp.lock().unwrap().set_event_sink(ev_tx.clone());
    let frontend = Arc::new(Mutex::new(EnvelopeFrontend::new(cas, comp.clone())));
    frontend.lock().unwrap().set_display_mode(sw, sh, refresh);
    // Roles are frescod's to grant: pass a notification ask on.
    frontend.lock().unwrap().set_notification_uids(None);
    frontend.lock().unwrap().set_chrome_may(None);
    let redraw = redraw::RedrawSignal::new();
    let state = Arc::new(Mutex::new(State::default()));
    // Video layers: only in pixel mode, where frescod composes pixels.
    let rings: VRings = Arc::default();
    if pixels {
        let _ = fresco_scene_server::video::SINK.set(Box::new(VideoToBroker { broker: broker.clone(), rings: rings.clone() }));
    }

    // The client: its reader, its writer, and its events.
    let (tx, rx) = mpsc::channel::<Outbound>();
    let subs: socket_server::EventSubs = Arc::new(Mutex::new(vec![socket_server::Sub {
        client_id: CLIENT,
        wm: false,
        tx: socket_server::SubTx::Wire(tx.clone()),
    }]));
    socket_server::spawn_event_fanout(ev_rx, subs, redraw.clone(), comp.clone());
    // A drag out of the client's window goes to frescod, which checks it.
    {
        let (broker, comp) = (broker.clone(), comp.clone());
        let _ = socket_server::DRAG_BEGIN.set(Box::new(move |_, b| {
            let known = u16::try_from(b.window_id).is_ok_and(|id| id != 0 && comp.lock().unwrap().windows.contains_key(&id));
            if !known || !fresco_protocol::drag::formats_ok(&b.formats) {
                return false;
            }
            for f in &b.formats {
                send(&broker, &Msg::DragFormat { window: b.window_id, format: f.clone() });
            }
            send(&broker, &Msg::DragBegin { window: b.window_id, drag_id: b.drag_id, activation: b.activation });
            true
        }));
    }
    // Giving the keys back from an embedded window goes to frescod, which
    // holds the focus.
    {
        let (broker, comp) = (broker.clone(), comp.clone());
        let _ = socket_server::FOCUS_PARENT.set(Box::new(move |_, window| {
            let known = u16::try_from(window).is_ok_and(|id| id != 0 && comp.lock().unwrap().windows.contains_key(&id));
            if known {
                send(&broker, &Msg::FocusParent { window });
            }
        }));
    }
    // And handing them to what a window embeds (F6): frescod too.
    {
        let (broker, comp) = (broker.clone(), comp.clone());
        let _ = socket_server::FOCUS_EMBED.set(Box::new(move |_, window, at| {
            let known = u16::try_from(window).is_ok_and(|id| id != 0 && comp.lock().unwrap().windows.contains_key(&id));
            if known {
                send(&broker, &Msg::FocusEmbed { window, at });
            }
        }));
    }
    // A guarded rect (the Navigator's prompt row) is watched by frescod.
    {
        let (broker, comp) = (broker.clone(), comp.clone());
        let _ = socket_server::GUARD.set(Box::new(move |_, g| {
            let known = u16::try_from(g.window_id).is_ok_and(|id| id != 0 && comp.lock().unwrap().windows.contains_key(&id));
            if known {
                send(&broker, &Msg::Guard { window: g.window_id, rect: g.rect });
            }
        }));
    }
    // A gamepad claim goes to frescod, which holds the pads and decides.
    {
        let (broker, comp) = (broker.clone(), comp.clone());
        let _ = socket_server::PAD_CLAIM.set(Box::new(move |_, c| {
            let known = u16::try_from(c.window_id).is_ok_and(|id| id != 0 && comp.lock().unwrap().windows.contains_key(&id));
            if known {
                send(&broker, &Msg::PadClaim { window: c.window_id, device: c.device_id, claim: c.claim });
            }
        }));
    }
    // A pop-up grant goes to frescod before its token is answered.
    {
        let (broker, state, comp) = (broker.clone(), state.clone(), comp.clone());
        let _ = socket_server::POPUP_GRANTED.set(Box::new(move || send_grants(&broker, &state, &comp)));
    }
    let wstream = client.try_clone().expect("clone the client socket");
    std::thread::spawn(move || socket_server::writer_loop(wstream, rx, CLIENT, None));
    {
        let (fe, redraw) = (frontend.clone(), redraw.clone());
        std::thread::spawn(move || {
            if let Err(e) = socket_server::reader_loop(client, fe, CLIENT, tx, None, false, redraw) {
                log::info!("fresco-renderer: client: {e}");
            }
            std::process::exit(0);
        });
    }

    // The broker's records.
    {
        let (state, comp, redraw, broker, fe) = (state.clone(), comp.clone(), redraw.clone(), broker.clone(), frontend.clone());
        std::thread::spawn(move || {
            from_broker(&broker, &state, &rings, &comp, &fe, ev_tx, &redraw);
            std::process::exit(0);
        });
    }

    // Draw on damage.
    let mut scene_state = pack::SceneState::default();
    let mut tex_gen = 0u64;
    let mut last = 0;
    let mut animating = false;
    let mut ticked = 0u64;
    let mut warming = false;
    let mut prev_visible = true;
    loop {
        // While a declarative animation runs (pergola.md §4.2) and at least one
        // window is visible, a frame goes every display refresh; when all
        // windows are occluded or behind the lock screen, pause ticks cleanly.
        let period = 1_000_000_000_000 / refresh.max(24_000) as u64;
        let any_visible = state.lock().unwrap().wins.values().any(|w| w.visible);
        let beat = if animating && any_visible {
            Duration::from_nanos((ticked + period).saturating_sub(monotonic_ns()).max(1_000_000))
        } else if warming && any_visible {
            sprites::WARM_POLL
        } else {
            Duration::from_secs(3600)
        };
        last = redraw.wait_past(last, beat);
        let now = monotonic_ns();
        let any_visible = state.lock().unwrap().wins.values().any(|w| w.visible);
        if any_visible {
            let became_visible = !prev_visible;
            if !animating || became_visible || now >= ticked + period * 9 / 10 || frontend.lock().unwrap().animations_waiting() {
                animating = frontend.lock().unwrap().tick_animations(now);
                ticked = now;
            }
        }
        prev_visible = any_visible;
        let (uploads, clears) = frontend.lock().unwrap().take_pending_uploads();
        if !uploads.is_empty() || !clears.is_empty() {
            scene_state.apply(uploads, clears);
            tex_gen += 1;
        }
        declare(&broker, &state, &comp, (sw, sh));
        warming = draw(&broker, &state, &frontend, &scene_state, tex_gen, t2.as_ref(), animating);
        stream(&broker, &state, &frontend, &scene_state);
    }
}

fn monotonic_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: one timespec of ours for the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    (t.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(t.tv_nsec as u64)
}

fn role(r: WmRole) -> Role {
    match r {
        WmRole::Background => Role::Background,
        WmRole::Panel => Role::Panel,
        WmRole::Dialog => Role::Dialog,
        WmRole::Chrome => Role::Chrome,
        WmRole::Notification => Role::Notification,
        WmRole::Document | WmRole::Hud | WmRole::Pip => Role::Document,
    }
}

/// Tell the broker about windows the client created, retitled or
/// destroyed since the last pass.
fn declare(broker: &Chan, state: &Mutex<State>, comp: &Mutex<Compositor>, screen: (u32, u32)) {
    let mut live: Vec<(u32, Msg, Option<(Msg, u32)>, ((u32, u32), Option<u64>))> = {
        let c = comp.lock().unwrap();
        c.windows
            .values()
            .filter(|w| w.id != 0)
            .map(|w| {
                let dim = |v: f32, s: u32| if v >= 1.0 { (v as u32).min(MAX_WINDOW_DIM) } else { s };
                let pos = (w.pos != (0.0, 0.0)).then(|| (w.pos.0 as i32, w.pos.1 as i32));
                let m = Msg::WindowCreate {
                    window: w.id as u32,
                    width: dim(w.size.0, screen.0),
                    height: dim(w.size.1, screen.1),
                    role: if w.popup.is_some() { Role::Popup } else { role(w.role) },
                    pos,
                    title: w.title.clone(),
                    embed_pending: w.embed_pending,
                };
                // An open pop-up's spec, sent again when it changes or
                // when the client shows it again after a dismissal.
                let place = w.popup.filter(|_| !w.hidden).map(|p| (match p.hosted {
                    // Opened with the bar's grant (forum-status-items.md §4).
                    Some(token) => Msg::PopupClaim { window: w.id as u32, token, width: p.want.0, height: p.want.1 },
                    None => Msg::PopupPlace {
                        window: w.id as u32,
                        parent: p.parent as u32,
                        anchor: p.anchor,
                        side: p.side,
                        align: p.align,
                        width: p.want.0,
                        height: p.want.1,
                        grab: p.grab,
                    },
                }, p.shown));
                let min = (w.min_size.0.min(fresco_split::MAX_MIN_SIZE_PT), w.min_size.1.min(fresco_split::MAX_MIN_SIZE_PT));
                (w.id as u32, m, place, (min, w.full_screen_on))
            })
            .collect()
    };
    // Parents before the pop-ups that hang from them.
    live.sort_by_key(|l| l.0);
    let mut s = state.lock().unwrap();
    let gone: Vec<u32> = s.wins.keys().copied().filter(|id| !live.iter().any(|(l, ..)| l == id)).collect();
    for id in gone {
        s.wins.remove(&id);
        send(broker, &Msg::WindowDestroy { window: id });
    }
    for (id, m, place, (min, full)) in live {
        let Msg::WindowCreate { title, .. } = &m else { unreachable!() };
        let room = s.wins.len() < MAX_WINDOWS as usize;
        match s.wins.get_mut(&id) {
            Some(w) => {
                if *title != w.title {
                    w.title = title.clone();
                    send(broker, &Msg::WindowTitle { window: id, title: title.clone() });
                }
            }
            None if room => {
                s.wins.insert(id, Win { title: title.clone(), ..Default::default() });
                send(broker, &m);
            }
            None => {
                log::warn!("fresco-renderer: window {id}: past {MAX_WINDOWS} windows; not shown");
                continue;
            }
        }
        let w = s.wins.get_mut(&id).expect("declared");
        if w.min_size != min {
            w.min_size = min;
            send(broker, &Msg::WindowMinSize { window: id, width: min.0, height: min.1 });
        }
        if let (Some(monitor), true) = (full, w.full_screen != full) {
            w.full_screen = full;
            send(broker, &Msg::WindowFullScreen { window: id, monitor });
        }
        // Not again after frescod dismissed it (the client's window stays
        // hidden here) until the client shows it again (`shown` moves).
        if place.is_some() && place != w.popup {
            send(broker, &place.as_ref().expect("some").0);
            w.popup = place;
        }
    }
    drop(s);
    send_grants(broker, state, comp);
}

/// The client's pop-up grants (forum-status-items.md §4), to frescod, for
/// windows it knows. Sent as soon as each is made (`POPUP_GRANTED`).
fn send_grants(broker: &Chan, state: &Mutex<State>, comp: &Mutex<Compositor>) {
    let grants = comp.lock().unwrap().take_popup_grants();
    let s = state.lock().unwrap();
    for g in grants {
        if s.wins.contains_key(&(g.parent as u32)) {
            send(broker, &Msg::PopupGrant {
                window: g.parent as u32,
                token: g.token,
                anchor: g.anchor,
                side: g.side,
                align: g.align,
                width: g.max.0,
                height: g.max.1,
            });
        }
    }
}

/// Pack every window whose scene changed into a free slot.
/// Returns whether a window's hidden sprite content is still being
/// rastered a part at a time (sprites::Sprites::warming): draw again soon.
fn draw(broker: &Chan, state: &Mutex<State>, fe: &Mutex<EnvelopeFrontend>, scene: &pack::SceneState, tex_gen: u64, t2: Option<&fresco_compute::tier2::Tier2>, animating: bool) -> bool {
    let mut s = state.lock().unwrap();
    let mut warming = false;
    for (&id, w) in s.wins.iter_mut() {
        if !w.visible {
            continue;
        }
        let (true, Some((width, height))) = (w.slots.is_some(), w.size) else { continue };
        // Pixel mode draws animated groups as sprites (sprites.rs).
        let (commit, receipt);
        let wf = {
            let fe = fe.lock().unwrap();
            // A client between FRAME_BEGIN and FRAME_END has sent only part
            // of its frame (a run installed, not yet placed; a run before
            // its atlas): drawn now, the window would show that half. Its
            // FRAME_END wakes the loop again.
            if fe.window_state(id).is_some_and(|s| s.in_frame) {
                continue;
            }
            (commit, receipt) = fe.window_state(id).map_or((0, 0), |s| {
                (s.committed_frames, if s.track_presentation { s.committed_frames } else { 0 })
            });
            let size = (width as f32, height as f32);
            if t2.is_some() {
                let keep = w.sprites.as_ref().map(|s| s.keep()).unwrap_or_default();
                pack::window_frame_promoted(&fe, id, (0.0, 0.0), size, &keep)
            } else {
                pack::window_frame(&fe, id, (0.0, 0.0), size)
            }
        };
        let Some(wf) = wf else { continue };
        // A guarded redraw can be pixel-identical to its predecessor (for
        // example after a resize). Publish its new commit with actual bytes.
        if receipt != 0 && receipt != w.receipt {
            if w.busy.iter().all(|busy| *busy) { continue; }
            w.forget();
            w.receipt = receipt;
        }
        // An unchanged scene draws the same pixels: not packed again.
        let key = scene.window_key(&wf);
        if w.key == Some(key) && !w.sprites.as_ref().is_some_and(|s| s.warming()) {
            continue;
        }
        if let (Some(t2), false) = (t2, wf.sprites.is_empty()) {
            let Some(i) = (0..2).find(|&i| !w.busy[i]) else { continue }; // FRAME_DONE wakes us
            let n = width as usize * height as usize;
            if w.px.len() != n {
                w.px = vec![0; n];
            }
            let mut cost = sprites::Cost::default();
            let plain = w.tiles.is_some();
            let sp = w.sprites.get_or_insert_with(Default::default);
            let t = std::time::Instant::now();
            let r = sp.draw(t2, scene, &wf, &mut w.px, width, height, plain, &mut cost);
            if std::env::var_os("FRESCOD_RENDER_TIMES").is_some() {
                eprintln!(
                    "fresco-renderer: window {id}: sprites drawn in {:.1} ms ({} base tiles, {} content tiles, {} new, {} taken, {} cleared)",
                    t.elapsed().as_secs_f64() * 1e3, cost.base_tiles, cost.content_tiles, cost.sprites_rastered, cost.grabbed, cost.cleared
                );
            }
            warming |= sp.warming();
            // `px` no longer holds a plain drawing.
            w.tiles = None;
            w.scrolls.clear();
            match r {
                Ok(Some(d)) => {
                    w.key = Some(key);
                    w.sig = None;
                    send_pixels(broker, id, w, i, width, height, Some(d), animating, receipt);
                }
                Ok(None) => w.key = Some(key),
                Err(e) => {
                    log::warn!("fresco-renderer: window {id}: {e}; not drawn");
                    w.forget();
                    w.key = Some(key);
                }
            }
            continue;
        }
        if w.sprites.as_mut().is_some_and(|sp| sp.pause()) {
            w.sprites = None;
        }
        let (frame, drops) = scene.pack_report(&wf, width, height);
        let comp = fe.lock().unwrap().compositor_arc().clone();
        comp.lock().unwrap().set_fill_drops(id as u16, drops);
        let sig = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            fresco_compute::bytes_of(&[frame.header]).hash(&mut h);
            fresco_compute::bytes_of(&frame.ops).hash(&mut h);
            fresco_compute::bytes_of(&frame.tex).hash(&mut h);
            tex_gen.hash(&mut h);
            h.finish()
        };
        if w.sig == Some(sig) {
            w.key = Some(key);
            continue;
        }
        let Some(i) = (0..2).find(|&i| !w.busy[i]) else { continue }; // FRAME_DONE wakes us
        let written = match t2 {
            // Pixel mode: raster here (only what changed), send the pixels.
            Some(t2) => {
                let scrolls = pack::keyed_scrolls(&scene, &wf.scrolls);
                let damage = match raster(t2, w, &frame, width, height, scrolls, commit) {
                    Ok(Some(d)) => d,
                    Ok(None) => {
                        // Not a pixel changed.
                        w.sig = Some(sig);
                        w.key = Some(key);
                        continue;
                    }
                    Err(e) => {
                        log::warn!("fresco-renderer: window {id}: {e}; not drawn");
                        w.forget();
                        w.sig = Some(sig);
                        w.key = Some(key);
                        continue;
                    }
                };
                w.sig = Some(sig);
                w.key = Some(key);
                send_pixels(broker, id, w, i, width, height, damage, animating, receipt);
                continue;
            }
            None => {
                w.seq = w.seq.wrapping_add(1);
                log::debug!("fresco-renderer: window {id}: drawing {width}x{height} into slot {i}");
                let r = slot::write(w.slots.as_mut().unwrap()[i].as_mut_slice(), &frame, w.seq).map_err(str::to_string);
                // A frame too large for its slot never reaches frescod's cost
                // check, so it is refused here, the same way (F4j): the window
                // keeps its last frame and its client is told RASTER_TIME, with
                // the frame's estimated cost, once until a frame fits again.
                if r.is_err() && !w.too_big {
                    w.too_big = true;
                    let all = [[0, 0, frame.header.tiles_x, frame.header.tiles_y]];
                    let cost = fresco_compute::cost::estimate(&frame, &all);
                    comp.lock().unwrap().emit(fresco_scene_server::window::DisplayEvent::BudgetRefused {
                        window_id: id,
                        resource: fresco_protocol::budget::RASTER_TIME,
                        id: 0,
                        used: cost,
                        limit: fresco_compute::cost::FAR_OVER.min(cost),
                    });
                } else if r.is_ok() {
                    w.too_big = false;
                }
                r
            }
        };
        if let Err(e) = written {
            log::warn!("fresco-renderer: window {id}: {e}; not drawn");
            w.forget();
            w.sig = Some(sig);
            w.key = Some(key);
            continue;
        }
        w.busy[i] = true;
        w.sig = Some(sig);
        w.key = Some(key);
        send(broker, &Msg::FrameReady { window: id, slot: i as u32, seq: w.seq, animating, commit: receipt });
    }
    warming
}

/// Bring the remote session's scene streams up to date and answer the
/// broker's wants (remote_stream.rs).
fn stream(broker: &Chan, state: &Mutex<State>, fe: &Mutex<EnvelopeFrontend>, scene: &pack::SceneState) {
    let mut s = state.lock().unwrap();
    if !s.remote.on() {
        return;
    }
    let fe = fe.lock().unwrap();
    let windows: Vec<(u32, (u32, u32))> = s
        .wins
        .iter()
        .filter_map(|(&id, w)| Some((id, w.size?)))
        .filter(|(id, _)| !fe.window_state(*id).is_some_and(|st| st.in_frame))
        .collect();
    s.remote.step(&fe, scene, &windows, &mut |m| send(broker, m));
}

/// Pixel mode: send `w.px`, which differs from the last drawing inside
/// `damage` (`None`: anywhere), through free slot `i`.
#[allow(clippy::too_many_arguments)]
fn send_pixels(broker: &Chan, id: u32, w: &mut Win, i: usize, width: u32, height: u32, damage: Option<slot::Rect>, animating: bool, commit: u64) {
    w.seq = w.seq.wrapping_add(1).max(1);
    w.history.push_back((w.seq, damage));
    while w.history.len() > 4 {
        w.history.pop_front();
    }
    let copy = w.stale(i);
    log::debug!("fresco-renderer: window {id}: drawing {width}x{height} into slot {i}, damage {damage:?}, copy {copy:?}");
    if let Err(e) = slot::write_pixels_damage(w.slots.as_mut().unwrap()[i].as_mut_slice(), width, height, &w.px, w.seq, copy, damage) {
        log::warn!("fresco-renderer: window {id}: {e}; not drawn");
        w.forget();
        return;
    }
    w.slot_seq[i] = w.seq;
    w.busy[i] = true;
    send(broker, &Msg::FrameReady { window: id, slot: i as u32, seq: w.seq, animating, commit });
}

fn send(broker: &Chan, m: &Msg) {
    if let Err(e) = broker.send(m, &[]) {
        log::info!("fresco-renderer: broker: {e}");
        std::process::exit(0);
    }
}

/// Serve the broker's records until it goes.
fn from_broker(
    broker: &Chan,
    state: &Mutex<State>,
    rings: &VRings,
    comp: &Mutex<Compositor>,
    fe: &Mutex<EnvelopeFrontend>,
    events: mpsc::Sender<DisplayEvent>,
    redraw: &redraw::Redraw,
) {
    // The monitors as frescod last listed them (`Msg::Output`), for the
    // client's OP_DISPLAY_OUTPUTS.
    let mut outs: Vec<fresco_protocol::WmOutput> = Vec::new();
    loop {
        let (m, fds) = match broker.recv() {
            Ok(Recv::Msg(m, fds)) if !m.from_renderer() => (m, fds),
            Ok(Recv::Eof) => return,
            Ok(Recv::Msg(m, _)) => return log::warn!("fresco-renderer: broker sent a renderer's record {m:?}"),
            Ok(Recv::Refused(e)) => return log::warn!("fresco-renderer: broker record refused: {e:?}"),
            Err(e) => return log::warn!("fresco-renderer: broker: {e}"),
        };
        let local = m.window();
        match m {
            Msg::Slots { bytes, .. } => {
                let mut it = fds.into_iter();
                let (Some(a), Some(b), None) = (it.next(), it.next(), it.next()) else {
                    return log::warn!("fresco-renderer: SLOTS without two fds");
                };
                let pair = Shm::open(a, bytes as usize).and_then(|a| Ok([a, Shm::open(b, bytes as usize)?]));
                match pair {
                    Ok(p) => {
                        if let Some(w) = state.lock().unwrap().wins.get_mut(&local) {
                            w.slots = Some(p);
                            w.busy = [false; 2];
                            w.forget();
                        }
                    }
                    Err(e) => return log::warn!("fresco-renderer: slots: {e}"),
                }
            }
            Msg::FrameDone { slot, .. } => {
                if let Some(w) = state.lock().unwrap().wins.get_mut(&local) {
                    w.busy[slot as usize] = false;
                }
            }
            Msg::Geometry { width, height, .. } => {
                if let Some(w) = state.lock().unwrap().wins.get_mut(&local) {
                    w.size = Some((width, height));
                    w.forget();
                }
                // Tells the client, which lays out again.
                comp.lock().unwrap().resize_window(local as u16, width, height);
            }
            Msg::PopupPlaced { x, y, width, height, side, .. } => {
                let _ = events.send(DisplayEvent::PopupPlaced { window_id: local, x, y, width, height, side });
            }
            Msg::PopupDismissed { reason, .. } => {
                comp.lock().unwrap().popup_dismissed_upstream(local as u16);
                let _ = events.send(DisplayEvent::PopupDismissed { window_id: local, reason });
            }
            Msg::PopupHosted { token, open, .. } => {
                let _ = events.send(DisplayEvent::PopupHosted { window_id: local, token, open });
            }
            Msg::Focus { gained, cause, .. } => {
                let _ = events.send(DisplayEvent::WindowFocusChanged { window_id: local, gained, cause });
            }
            Msg::Visibility { visible, .. } => {
                let mut wake = false;
                if let Some(w) = state.lock().unwrap().wins.get_mut(&local) {
                    let was = w.visible;
                    w.visible = visible;
                    if visible && !was {
                        w.forget();
                        wake = true;
                    }
                }
                let _ = events.send(DisplayEvent::WindowVisibilityChanged { window_id: local, visible });
                if wake {
                    redraw.wake();
                }
            }
            Msg::RasterRefused { cost_mops, limit_mops, .. } => {
                let _ = events.send(DisplayEvent::BudgetRefused {
                    window_id: local,
                    resource: fresco_protocol::budget::RASTER_TIME,
                    id: 0,
                    used: cost_mops as u64 * 1_000_000,
                    limit: limit_mops as u64 * 1_000_000,
                });
            }
            Msg::CloseRequested { .. } => {
                comp.lock().unwrap().request_close(local as u16);
            }
            Msg::Scale { scale_milli, width, height, .. } => {
                if let Some(w) = state.lock().unwrap().wins.get_mut(&local) {
                    w.size = Some((width, height));
                    w.forget();
                }
                // Both at once, in one event to the client: the new scale
                // with the window's size at it (fresco-split `Msg::Scale`).
                let mut c = comp.lock().unwrap();
                c.rescale_window(local as u16, scale_milli as f32 / 1000.0, width, height);
                // The app's next window most likely opens beside this one.
                c.new_scale_milli = scale_milli;
            }
            Msg::Input { input, .. } => {
                let window_id = local;
                let _ = events.send(match input {
                    Input::Key { usage, pressed, modifiers, activation, repeat } => {
                        DisplayEvent::InputKey { window_id, hid_usage: usage, pressed, modifiers, activation, repeat }
                    }
                    Input::Motion { x, y } => DisplayEvent::InputPointerMotion { window_id, x, y },
                    Input::Button { x, y, button, pressed, modifiers, activation } => {
                        DisplayEvent::InputPointerButton { window_id, x, y, button, pressed, modifiers, activation }
                    }
                    Input::Scroll { dx, dy, phase } => DisplayEvent::InputPointerScroll { window_id, dx, dy, phase },
                    Input::Magnify { x, y, scale, phase } => DisplayEvent::InputPointerMagnify { window_id, x, y, scale, phase },
                });
            }
            Msg::PadConnect { device, vendor, product, buttons, axes, name, .. } => {
                let _ = events.send(DisplayEvent::GamepadConnect { window_id: local, device_id: device, vendor, product, buttons, axes, name });
            }
            Msg::Pad { kind, device, usage, value, .. } => {
                use fresco_protocol::control as c;
                let kind = match kind {
                    fresco_split::PAD_DISCONNECT => c::EV_GAMEPAD_DISCONNECT,
                    fresco_split::PAD_BUTTON => c::EV_GAMEPAD_BUTTON,
                    fresco_split::PAD_CLAIMED => c::EV_GAMEPAD_CLAIM,
                    _ => c::EV_GAMEPAD_AXIS,
                };
                let _ = events.send(DisplayEvent::Gamepad { window_id: local, kind, device_id: device, usage, value });
            }
            Msg::DragOffer { format, .. } => {
                let mut s = state.lock().unwrap();
                if s.drag_offers.len() < fresco_protocol::drag::MAX_FORMATS {
                    s.drag_offers.push(format);
                }
            }
            Msg::Drag { phase, drag_id, x, y, .. } => {
                use fresco_scene_server::window::DragPhase as P;
                let formats = std::mem::take(&mut state.lock().unwrap().drag_offers);
                let phase = match phase {
                    fresco_split::DragPhase::Enter => P::Enter,
                    fresco_split::DragPhase::Over => P::Over,
                    fresco_split::DragPhase::Leave => P::Leave,
                };
                let formats = if phase == P::Enter { formats } else { Vec::new() };
                let _ = events.send(DisplayEvent::Drag { phase, window_id: local, drag_id, x, y, formats });
            }
            Msg::Drop { x, y, activation, .. } => {
                let _ = events.send(DisplayEvent::Drop { window_id: local, x, y, activation });
            }
            Msg::DragEnd { drag_id, dropped, .. } => {
                let _ = events.send(DisplayEvent::DragEnd { window_id: local, drag_id, dropped });
            }
            Msg::EmbedToken { token, .. } => {
                let _ = events.send(DisplayEvent::EmbedToken { window_id: local, token });
            }
            Msg::VideoSlots { layer, bytes, .. } => {
                let mut it = fds.into_iter();
                let (Some(a), Some(b), None) = (it.next(), it.next(), it.next()) else {
                    return log::warn!("fresco-renderer: VIDEO_SLOTS without two fds");
                };
                let mut r = rings.lock().unwrap();
                // Slots for a size since replaced are dropped.
                if let Some(ring) = r.get_mut(&(local, layer)).filter(|g| g.size.0 as usize * g.size.1 as usize * 4 == bytes as usize) {
                    match Shm::open(a, bytes as usize).and_then(|a| Ok([a, Shm::open(b, bytes as usize)?])) {
                        Ok(p) => {
                            ring.slots = Some(p);
                            ring.busy = [false; 2];
                            ring.flush(broker, local, layer);
                        }
                        Err(e) => return log::warn!("fresco-renderer: video slots: {e}"),
                    }
                }
            }
            Msg::VideoDone { layer, slot, .. } => {
                if let Some(ring) = rings.lock().unwrap().get_mut(&(local, layer)) {
                    ring.busy[slot as usize] = false;
                    ring.flush(broker, local, layer);
                }
            }
            Msg::VideoPresented { layer, seq, vblank_ns, dropped, .. } => {
                let _ = events.send(DisplayEvent::VideoPresented { window_id: local, layer, seq, vblank_ns, dropped });
            }
            Msg::Output { index, count, identity, rect, scale_milli, refresh_mhz, internal } => {
                if index == 0 {
                    outs.clear();
                }
                if index as usize != outs.len() {
                    outs.clear();
                    continue; // out of order: wait for the next full list
                }
                outs.push(fresco_protocol::WmOutput {
                    output: index, identity,
                    rect: fresco_protocol::WmRect { x: rect[0], y: rect[1], w: rect[2], h: rect[3] },
                    refresh_mhz, present: true, scale_milli, auto_scale_milli: scale_milli, ui_size_milli: 1000,
                    ui_size_set: false, internal, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
                });
                if index + 1 == count {
                    fe.lock().unwrap().set_outputs(std::mem::take(&mut outs));
                }
            }
            Msg::Appearance { scheme, high_contrast, accent, text_size_milli } => {
                fe.lock().unwrap().set_appearance(fresco_protocol::AppearancePayload { scheme, high_contrast, accent, text_size_milli });
            }
            Msg::SpanTile { .. } | Msg::SpanHidden { .. } => {
                let mut s = state.lock().unwrap();
                let (w, tiles, hidden) = s.span.get_or_insert_with(|| (local, Vec::new(), Vec::new()));
                if *w != local || tiles.len() + hidden.len() >= 3 * fresco_protocol::SPAN_MAX_MONITORS {
                    s.span = None;
                    return log::warn!("fresco-renderer: span records out of order");
                }
                match m {
                    Msg::SpanTile { rect, present, .. } => tiles.push(fresco_protocol::SpanTile { rect, present }),
                    Msg::SpanHidden { rect, .. } => hidden.push(rect),
                    _ => {}
                }
            }
            Msg::SpanDone { .. } => {
                let (window, tiles, hidden) = state.lock().unwrap().span.take().unwrap_or((local, Vec::new(), Vec::new()));
                if window != local {
                    return log::warn!("fresco-renderer: SPAN_DONE for another window");
                }
                let _ = events.send(DisplayEvent::WindowSpan { window_id: local, tiles, hidden });
            }
            Msg::Remote { on, bytes } => {
                let slots = if on {
                    let mut it = fds.into_iter();
                    let (Some(a), Some(b), None) = (it.next(), it.next(), it.next()) else {
                        return log::warn!("fresco-renderer: REMOTE without two fds");
                    };
                    if bytes == 0 || bytes > remote_stream::MAX_SLOT_BYTES {
                        return log::warn!("fresco-renderer: REMOTE slots of {bytes} bytes");
                    }
                    match Shm::open(a, bytes as usize).and_then(|a| Ok([a, Shm::open(b, bytes as usize)?])) {
                        Ok(p) => Some(p),
                        Err(e) => return log::warn!("fresco-renderer: stream slots: {e}"),
                    }
                } else {
                    None
                };
                state.lock().unwrap().remote.set(slots);
            }
            Msg::StreamWant { ticket, base, features, .. } => {
                if let Err(e) = state.lock().unwrap().remote.want(local, ticket, base, features) {
                    return log::warn!("fresco-renderer: {e}");
                }
            }
            Msg::StreamDone { slot } => {
                if let Err(e) = state.lock().unwrap().remote.done(slot) {
                    return log::warn!("fresco-renderer: {e}");
                }
            }
            Msg::OutputReleased { output_id, generation, .. } => {
                log::debug!("fresco-renderer: compositor released output {output_id} (gen {generation})");
            }
            _ => unreachable!("from_renderer() covers the rest"),
        }
        redraw.wake();
    }
}
