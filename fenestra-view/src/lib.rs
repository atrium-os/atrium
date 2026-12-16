//! The viewer's side of a session (fenestra.md §3.3, §14): each window's
//! scene stream into a [`Reader`] over a frontend of its own, acks back as
//! datagrams, and what it holds kept across connections so a reconnect
//! resumes (§12).
//!
//! The frontend each remote window is applied to is the same validator a
//! local app meets (H9), in this process. Off Atrium this process is
//! confined by the OS (§14.3, not in R2 yet); on Atrium the same code
//! runs in the renderer jail.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fenestra_wire::frame::Msg;
use fenestra_wire::scene::chrome::Chrome;
use fenestra_wire::scene::{self, Ack, Control, WindowHeader, WINDOW_HEADER_LEN};
use fenestra_wire::{HostConn, WireError};
use fresco_render_core::pack::SceneState;
use fresco_render_core::record;
use fresco_render_core::stream::{self, Reader};
use fresco_scene_server::command::envelope_frontend::EnvelopeFrontend;

/// Where the viewer's input comes from (a window's events, or a script).
#[cfg(feature = "window")]
pub mod window;
pub mod colours;
pub use colours::clean_name;
#[cfg(feature = "window")]
mod strip;

pub type Inputs = Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<scene::Input>>>;

/// Most remote windows one viewer holds.
pub const MAX_WINDOWS: usize = scene::MAX_RESUME;
const CHUNK: usize = 64 * 1024;
/// Upper dimension bound for viewer pixel allocations (16K square = 268M px).
pub(crate) const MAX_SURFACE_SIDE: u32 = 16_384;

/// Clamps output dimensions and scale to wire limits.
pub(crate) fn clamp_output_params(width: u32, height: u32, scale_milli: u32) -> (u32, u32, u32) {
    let side = |v: u32| v.clamp(*scene::OUTPUT_SIDE.start(), *scene::OUTPUT_SIDE.end());
    let scale = scale_milli.clamp(*scene::OUTPUT_SCALE.start(), *scene::OUTPUT_SCALE.end());
    (side(width), side(height), scale)
}

/// Overflow-safe `(pixel_count, byte_count)` bounded by [`MAX_SURFACE_SIDE`].
pub(crate) fn checked_surface_dims(w: u32, h: u32) -> Option<(usize, usize)> {
    if w > MAX_SURFACE_SIDE || h > MAX_SURFACE_SIDE {
        return None;
    }
    let px = (w as usize).checked_mul(h as usize)?;
    let bytes = px.checked_mul(4)?;
    Some((px, bytes))
}

pub struct View {
    pub fe: EnvelopeFrontend,
    pub scene: SceneState,
    pub reader: Reader,
    pub bytes: u64,
    /// The last raster, and the version it is of.
    drawn: Option<((u64, u64), (u32, u32, Vec<u32>, String))>,
}

impl View {
    fn new() -> View {
        let (fe, id) = record::viewer_window(1, 1);
        View { fe, scene: SceneState::default(), reader: Reader::new(id, record::VIEW_CLIENT), bytes: 0, drawn: None }
    }

    /// [`View::raster`], drawn again only when the version moved.
    pub fn raster_cached(&mut self) -> Option<(u32, u32, Vec<u32>, String)> {
        let held = self.reader.held()?;
        if let Some((v, r)) = &self.drawn {
            if *v == held {
                return Some(r.clone());
            }
        }
        let r = self.raster()?;
        self.drawn = Some((held, r.clone()));
        Some(r)
    }

    /// The window as drawn here: `(width, height, pixels, sha256)`.
    pub fn raster(&self) -> Option<(u32, u32, Vec<u32>, String)> {
        let size = self.reader.size();
        if size.0 == 0 || size.1 == 0 {
            return None;
        }
        record::raster(&self.fe, &self.scene, self.reader.window() as u32, size)
    }
}

/// What the viewer holds, by the host's window id; it outlives
/// connections.
pub struct Views {
    pub windows: Mutex<BTreeMap<u32, Arc<Mutex<View>>>>,
    pub bytes: AtomicU64,
    pub frames: AtomicU64,
    /// Window streams that broke the protocol (each drops its connection).
    pub errors: AtomicU64,
    /// The host's screen and where its windows are, bottom to top.
    pub layout: Mutex<Option<((u32, u32), Vec<scene::Placed>)>>,
    /// The host runs a WM, so this viewer shows its whole desktop; else
    /// each window is shown on its own (per-app, §3.4). From the layout.
    pub desktop_mode: AtomicBool,
    /// Moves on with each layout the host sends.
    pub layout_gen: AtomicU64,
    /// Whole-desktop sessions: the host's trusted chrome and background,
    /// and the chrome as last drawn here.
    pub chrome: Mutex<Option<Chrome>>,
    /// What the host's remote output should be: this viewer's window or
    /// screen, device pixels and scale (§4.1). Sent on connect and when it
    /// changes.
    output: Mutex<Option<(u32, u32, u32)>>,
    output_moved: tokio::sync::Notify,
    chrome_drawn: Mutex<ChromeDrawn>,
    /// Scene-stream feature mask advertised by this viewer.
    supported_features: AtomicU32,
    /// Feature mask negotiated with the host on the active/latest connection.
    negotiated_features: AtomicU32,
}

impl Default for Views {
    fn default() -> Self {
        Self::with_features(stream::HOST_FEATURES)
    }
}

impl Views {
    /// Construct a `Views` advertising only `features` (e.g. `0` for a
    /// non-mesh / 2D-only peer).
    pub fn with_features(features: u32) -> Self {
        Self {
            windows: Mutex::new(BTreeMap::new()),
            bytes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            layout: Mutex::new(None),
            desktop_mode: AtomicBool::new(false),
            layout_gen: AtomicU64::new(0),
            chrome: Mutex::new(None),
            output: Mutex::new(None),
            output_moved: tokio::sync::Notify::new(),
            chrome_drawn: Mutex::new(ChromeDrawn::default()),
            supported_features: AtomicU32::new(features),
            negotiated_features: AtomicU32::new(0),
        }
    }

    pub fn supported_features(&self) -> u32 {
        self.supported_features.load(Ordering::Relaxed)
    }

    pub fn negotiated_features(&self) -> u32 {
        self.negotiated_features.load(Ordering::Relaxed)
    }
    /// Ask for the host's remote output to be `width` x `height` device
    /// pixels at `scale_milli`, each brought into what the wire takes.
    pub fn set_output(&self, width: u32, height: u32, scale_milli: u32) {
        let new = Some(clamp_output_params(width, height, scale_milli));
        let mut o = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if *o != new {
            *o = new;
            self.output_moved.notify_one();
        }
    }

    fn output(&self) -> Option<Control> {
        let o = *self.output.lock().unwrap_or_else(|e| e.into_inner());
        o.map(|(width, height, scale_milli)| Control::Output { width, height, scale_milli })
    }

    /// Whether the host's last layout asked for the whole desktop; None
    /// before any layout.
    pub fn mode(&self) -> Option<bool> {
        let l = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        l.as_ref().map(|_| self.desktop_mode.load(Ordering::Relaxed))
    }

    /// Input as the host takes it. In a per-app session a pointer given in
    /// the host screen's pixels (a script) goes to the topmost window the
    /// layout has there, in that window's pixels; nowhere, it is dropped.
    /// A focus or resize for window 0 (a script's) is for the topmost
    /// top-level window the layout has.
    pub fn route(&self, i: scene::Input) -> Option<scene::Input> {
        let top = || self.layout.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|l| l.1.iter().rev().find(|p| p.6 == scene::placed_kind::TOP).map(|p| p.0));
        let i = match i {
            scene::Input::Focus { window: 0 } => scene::Input::Focus { window: top()? },
            scene::Input::Resize { window: 0, width, height } => scene::Input::Resize { window: top()?, width, height },
            i => i,
        };
        // A size the wire takes: a window resized smaller asks for the
        // least (the host's minimum may be larger anyway).
        let side = |v: u32| v.clamp(*scene::OUTPUT_SIDE.start(), *scene::OUTPUT_SIDE.end());
        let i = match i {
            scene::Input::Resize { window, width, height } => scene::Input::Resize { window, width: side(width), height: side(height) },
            i => i,
        };
        let scene::Input::Motion { x, y } = i else { return Some(i) };
        if self.mode() != Some(false) {
            return Some(i);
        }
        let l = self.layout.lock().unwrap_or_else(|e| e.into_inner());
        let (_, placed) = l.as_ref()?;
        // A slot is drawn inside its parent's window, so a point on it is
        // a point in the parent (the host finds the slot there).
        let hit = placed.iter().rev().find(|&&(_, wx, wy, w, h, _, _)| {
            let (lx, ly) = (x - wx as f32, y - wy as f32);
            lx >= 0.0 && ly >= 0.0 && lx < w as f32 && ly < h as f32
        })?;
        let to = if hit.6 == scene::placed_kind::SLOT { placed.iter().find(|p| p.0 == hit.5)? } else { hit };
        Some(scene::Input::MotionIn { window: to.0, x: x - to.1 as f32, y: y - to.2 as f32 })
    }

    fn resume(&self) -> Vec<(u32, u64, u64)> {
        let w = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        w.iter()
            .filter_map(|(id, v)| v.lock().ok()?.reader.held().map(|(e, ver)| (*id, e, ver)))
            .collect()
    }
}

/// Take one connection's streams until it ends. Errors from the host's
/// side of the protocol end the connection (the host is not trusted).
pub async fn run(hc: HostConn, views: Arc<Views>, input: Inputs) -> Result<(), WireError> {
    let (mut control, mut control_in) = hc.control.split();
    let supported = views.supported_features();
    views.negotiated_features.store(0, Ordering::Relaxed);
    control.send(&Msg::App(Control::Capabilities { features: supported }.encode())).await?;
    control.send(&Msg::App(Control::Resume(views.resume()).encode())).await?;
    if let Some(o) = views.output() {
        control.send(&Msg::App(o.encode())).await?;
    }
    let (caps_tx, caps_rx) = tokio::sync::watch::channel::<Option<u32>>(if supported == 0 { Some(0) } else { None });
    // The person's input, to the host on the control stream. What came
    // while no connection was up is dropped, never replayed (§8.6): it was
    // meant for a screen the person could not see.
    let views_o = views.clone();
    let sending = async move {
        let mut rx = input.lock().await;
        while rx.try_recv().is_ok() {}
        loop {
            tokio::select! {
                i = rx.recv() => match i {
                    Some(i) => {
                        if let Some(i) = views_o.route(i) {
                            control.send(&Msg::App(Control::Input(i).encode())).await?;
                        }
                    }
                    None => break,
                },
                _ = views_o.output_moved.notified() => {
                    if let Some(o) = views_o.output() {
                        control.send(&Msg::App(o.encode())).await?;
                    }
                }
            }
        }
        std::future::pending::<Result<(), WireError>>().await
    };
    let conn = hc.conn.clone();
    let closing = {
        let views = views.clone();
        let conn_c = conn.clone();
        async move {
            let mut caps_seen = false;
            loop {
                match control_in.recv().await {
                    Ok(Msg::App(b)) => match Control::decode(&b)? {
                        Control::Capabilities { features } => {
                            if caps_seen {
                                return Err(WireError::Protocol("duplicate capabilities"));
                            }
                            caps_seen = true;
                            let negotiated = features & supported;
                            views.negotiated_features.store(negotiated, Ordering::Relaxed);
                            let _ = caps_tx.send(Some(negotiated));
                        }
                        Control::Closed(w) => {
                            if !caps_seen {
                                caps_seen = true;
                                views.negotiated_features.store(0, Ordering::Relaxed);
                                let _ = caps_tx.send(Some(0));
                            }
                            views.windows.lock().unwrap_or_else(|e| e.into_inner()).remove(&w);
                        }
                        Control::Layout { screen, desktop, windows } => {
                            if !caps_seen {
                                caps_seen = true;
                                views.negotiated_features.store(0, Ordering::Relaxed);
                                let _ = caps_tx.send(Some(0));
                            }
                            let mut l = views.layout.lock().unwrap_or_else(|e| e.into_inner());
                            views.desktop_mode.store(desktop, Ordering::Relaxed);
                            *l = Some((screen, windows));
                            views.layout_gen.fetch_add(1, Ordering::Relaxed);
                        }
                        Control::Chrome(c) => {
                            if !caps_seen {
                                caps_seen = true;
                                views.negotiated_features.store(0, Ordering::Relaxed);
                                let _ = caps_tx.send(Some(0));
                            }
                            *views.chrome.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
                        }
                        Control::Resume(_) | Control::Input(_) | Control::Output { .. } => return Err(WireError::Protocol("a viewer's message from the host")),
                    },
                    Ok(_) => return Err(WireError::Protocol("unexpected control message")),
                    // The host ending the session is an end, not an error.
                    Err(_) if matches!(conn_c.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(_)) | Some(quinn::ConnectionError::LocallyClosed)) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }
    };
    let streams = async {
        loop {
            let recv = match conn.accept_uni().await {
                Ok(r) => r,
                Err(quinn::ConnectionError::ApplicationClosed(_)) | Err(quinn::ConnectionError::LocallyClosed) => return Ok::<(), WireError>(()),
                Err(e) => return Err(WireError::Quic(e.to_string())),
            };
            let (views, conn, caps_rx) = (views.clone(), conn.clone(), caps_rx.clone());
            let views_e = views.clone();
            tokio::spawn(async move {
                if let Err(e) = window_stream(recv, views, conn.clone(), caps_rx).await {
                    eprintln!("fenestra-view: window stream: {e}");
                    views_e.errors.fetch_add(1, Ordering::Relaxed);
                    if conn.close_reason().is_none() {
                        conn.close(3u32.into(), b"stream");
                    }
                }
            });
        }
    };
    tokio::select! {
        r = closing => r,
        r = streams => r,
        r = sending => r,
    }
}

async fn window_stream(
    mut recv: quinn::RecvStream,
    views: Arc<Views>,
    conn: quinn::Connection,
    mut caps_rx: tokio::sync::watch::Receiver<Option<u32>>,
) -> Result<(), WireError> {
    let mut head = [0u8; WINDOW_HEADER_LEN];
    tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut head))
        .await
        .map_err(|_| WireError::Timeout)?
        .map_err(|e| WireError::Quic(e.to_string()))?;
    let h = WindowHeader::decode(&head)?;
    let initial_caps = *caps_rx.borrow();
    let negotiated = if let Some(c) = initial_caps {
        c
    } else {
        let _ = tokio::time::timeout(Duration::from_millis(500), caps_rx.wait_for(|v| v.is_some())).await;
        (*caps_rx.borrow()).unwrap_or(0)
    };
    let view = {
        let mut w = views.windows.lock().unwrap_or_else(|e| e.into_inner());
        if !w.contains_key(&h.window) && w.len() >= MAX_WINDOWS {
            return Err(WireError::Protocol("too many windows"));
        }
        w.entry(h.window).or_insert_with(|| Arc::new(Mutex::new(View::new()))).clone()
    };
    {
        let mut v = view.lock().unwrap_or_else(|e| e.into_inner());
        v.reader.new_stream();
        v.reader.set_supported_features(negotiated);
    }
    loop {
        let chunk = match recv.read_chunk(CHUNK, true).await {
            Ok(Some(c)) => c,
            Ok(None) => return Ok(()),
            // The connection ending ends the stream, however it ended: the
            // connection's own tasks in `run` report why. Closing it from
            // here would turn a lost connection into a local close, which
            // `run` takes for the session's end. Anything else is an error.
            Err(quinn::ReadError::ConnectionLost(_)) => return Ok(()),
            Err(e) => return Err(WireError::Quic(format!("{e:?}"))),
        };
        let ack = {
            let mut v = view.lock().unwrap_or_else(|e| e.into_inner());
            let v = &mut *v;
            v.bytes += chunk.bytes.len() as u64;
            v.reader.feed(&mut v.fe, &mut v.scene, &chunk.bytes).map_err(|e: stream::StreamError| {
                log::warn!("fenestra-view: window {}: {e}", h.window);
                WireError::Protocol("the host broke the scene stream")
            })?
        };
        views.bytes.fetch_add(chunk.bytes.len() as u64, Ordering::Relaxed);
        let a = match ack {
            stream::Ack::None => continue,
            stream::Ack::Holds(epoch, version) => {
                views.frames.fetch_add(1, Ordering::Relaxed);
                Ack::Holds { window: h.window, epoch, version }
            }
            stream::Ack::Whole => Ack::Whole { window: h.window },
        };
        // A lost ack is covered by the next one.
        let _ = conn.send_datagram(bytes::Bytes::copy_from_slice(&a.encode()));
    }
}

/// Write each window as a PNG (`window-ID.png`) and the report lines
/// `window ID WxH SHA256` to `dir/viewer.txt`.
pub fn snapshot(views: &Views, dir: &std::path::Path) -> std::io::Result<String> {
    std::fs::create_dir_all(dir)?;
    let mut report = String::new();
    let windows: Vec<(u32, Arc<Mutex<View>>)> = views.windows.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (*k, v.clone())).collect();
    for (id, v) in windows {
        let v = v.lock().unwrap_or_else(|e| e.into_inner());
        let Some((w, h, px, sha)) = v.raster() else { continue };
        report += &format!("window {id} {w}x{h} {sha}\n");
        write_png(&dir.join(format!("window-{id}.png")), w, h, &px)?;
    }
    if let Some((_, placed)) = views.layout.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        for (id, x, y, w, h, parent, kind) in placed {
            report += &format!("placed {id} {x} {y} {w} {h} {parent} {kind}\n");
        }
    }
    if let Some(d) = views.mode() {
        report += if d { "mode desktop\n" } else { "mode apps\n" };
    }
    if let Some((desk, sha)) = desktop(views) {
        report += &format!("desktop {}x{} {sha}\n", desk.0, desk.1);
        write_png(&dir.join("desktop.png"), desk.0, desk.1, &desk.2)?;
    }
    report += &format!(
        "features {:#x}\nbytes {}\nframes {}\nerrors {}\n",
        views.negotiated_features(),
        views.bytes.load(Ordering::Relaxed),
        views.frames.load(Ordering::Relaxed),
        views.errors.load(Ordering::Relaxed)
    );
    std::fs::write(dir.join("viewer.txt"), &report)?;
    Ok(report)
}

/// BGRA8 words to an RGBA PNG.
fn write_png(path: &std::path::Path, w: u32, h: u32, px: &[u32]) -> std::io::Result<()> {
    let f = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(std::io::Error::other)?;
    let mut rgba = Vec::with_capacity(px.len() * 4);
    for p in px {
        let [b, g, r, a] = p.to_le_bytes();
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    wr.write_image_data(&rgba).map_err(std::io::Error::other)
}

/// The chrome as last drawn here, and the budget for drawing it again.
#[derive(Default)]
struct ChromeDrawn {
    last: Option<(Chrome, (u32, u32), (u32, u32, Vec<u32>))>,
    budget: f64,
    at: Option<std::time::Instant>,
}

/// Chrome redraws a second, and the burst saved up: a host that changes
/// its chrome every frame costs the viewer no more than this.
const CHROME_PER_S: f64 = 10.0;
const CHROME_BURST: f64 = 5.0;
/// The most the chrome's rects may cover, in screens: past it the chrome
/// is not drawn (the host's frescod draws thin strips and rings).
const CHROME_COVER: u64 = 8;

/// The host's chrome drawn for a `screen`-sized desktop: its pixels from
/// the top left, `width` x `height` (premultiplied BGRA). Drawn by the
/// same reference rasterizer as the windows, again only when the chrome or
/// the screen changed and the redraw budget allows (else the last one).
fn chrome_pixels(views: &Views, chrome: &Chrome, screen: (u32, u32)) -> (u32, u32, Vec<u32>) {
    let mut d = views.chrome_drawn.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let since = d.at.map_or(CHROME_BURST / CHROME_PER_S, |t| now.duration_since(t).as_secs_f64());
    d.budget = (d.budget + since * CHROME_PER_S).min(CHROME_BURST);
    d.at = Some(now);
    if let Some((c, s, px)) = d.last.as_ref() {
        if (c == chrome && *s == screen) || d.budget < 1.0 {
            return px.clone();
        }
    }
    d.budget -= 1.0;
    let (w, h) = (u32::from(chrome.size.0).min(screen.0), u32::from(chrome.size.1).min(screen.1));
    let cover: u64 = chrome.rects.iter().map(|r| u64::from(r.w).min(u64::from(w)) * u64::from(r.h).min(u64::from(h))).sum();
    if cover > CHROME_COVER * u64::from(screen.0) * u64::from(screen.1) {
        log::warn!("fenestra-view: the host's chrome covers {cover} px; not drawn");
        let none = (0, 0, Vec::new());
        d.last = Some((chrome.clone(), screen, none.clone()));
        return none;
    }
    let rects = chrome
        .rects
        .iter()
        .map(|r| fresco_compute::Rect {
            position: [f32::from(r.x), f32::from(r.y)],
            size: [f32::from(r.w), f32::from(r.h)],
            color: chrome.palette[usize::from(r.colour)],
            radius: f32::from(r.radius_half) / 2.0,
        })
        .collect();
    let px = if w == 0 || h == 0 {
        Vec::new()
    } else {
        let mut f = fresco_compute::Frame::pack(&fresco_compute::Scene { rects, ..Default::default() }, w, h, w);
        // The chrome is drawn over the windows: clear where it has no rect.
        f.header.clear = [0.0; 4];
        fresco_compute::reference::render(&f)
    };
    d.last = Some((chrome.clone(), screen, (w, h, px.clone())));
    (w, h, px)
}

/// Opaque BGRA of an sRGB colour.
fn opaque([r, g, b]: [u8; 3]) -> u32 {
    0xff00_0000 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
}

/// The whole desktop as the layout places the windows held: each window
/// over the ones below it (premultiplied BGRA, source over), on the
/// host's background (black before the host said), with the host's
/// chrome on top. None in a per-app session: it has no desktop.
pub fn desktop(views: &Views) -> Option<((u32, u32, Vec<u32>), String)> {
    if views.mode() == Some(false) {
        return None;
    }
    // A host that sends no layout (the simulator): its windows at the
    // origin, on a screen as large as the largest.
    let given = views.layout.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (screen, placed) = match given {
        Some(l) => l,
        None => {
            let ws = views.windows.lock().unwrap_or_else(|e| e.into_inner());
            let placed: Vec<scene::Placed> = ws
                .iter()
                .filter_map(|(id, v)| {
                    let (w, h) = v.lock().unwrap_or_else(|e| e.into_inner()).reader.size();
                    (w > 0 && h > 0).then_some((*id, 0, 0, w, h, 0, scene::placed_kind::TOP))
                })
                .collect();
            let screen = placed.iter().fold((0, 0), |(a, b), p| (a.max(p.3), b.max(p.4)));
            if placed.is_empty() {
                return None;
            }
            (screen, placed)
        }
    };
    let (sw, sh) = screen;
    let (px_count, byte_count) = checked_surface_dims(sw, sh)?;
    let chrome = views.chrome.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let background = chrome.as_ref().map_or(0xff00_0000, |c| opaque(c.background));
    let mut out = vec![background; px_count];
    let windows = views.windows.lock().unwrap_or_else(|e| e.into_inner());
    for (id, x, y, _, _, _, _) in placed {
        let Some(v) = windows.get(&id) else { continue };
        let Some((w, h, px, _)) = v.lock().unwrap_or_else(|e| e.into_inner()).raster_cached() else { continue };
        blit(&mut out, (sw, sh), &px, (w, h), (i64::from(x), i64::from(y)), over);
    }
    drop(windows);
    if let Some(c) = chrome {
        let (w, h, px) = chrome_pixels(views, &c, (sw, sh));
        blit(&mut out, (sw, sh), &px, (w, h), (0, 0), over);
    }
    let mut bytes = Vec::with_capacity(byte_count);
    for p in &out {
        bytes.extend_from_slice(&p.to_le_bytes());
    }
    let sha = fresco_scene_server::cas::store::CasStore::hash(&bytes);
    let hex: String = sha.iter().map(|b| format!("{b:02x}")).collect();
    Some(((sw, sh, out), hex))
}

/// Composites `src` (`w`x`h`) into `dst` (`dw`x`dh`) with its top left at
/// `at`, each pixel through `f(source, destination)`. Only the rows and
/// columns the two share are walked, so a window placed far off costs
/// nothing; a buffer shorter than its size draws nothing.
pub(crate) fn blit(dst: &mut [u32], (dw, dh): (u32, u32), src: &[u32], (w, h): (u32, u32), (ox, oy): (i64, i64), f: impl Fn(u32, u32) -> u32) {
    let Some((src_need, _)) = checked_surface_dims(w, h) else { return };
    let Some((dst_need, _)) = checked_surface_dims(dw, dh) else { return };
    if src.len() < src_need || dst.len() < dst_need {
        return;
    }
    let (x0, x1) = (ox.max(0), (ox + i64::from(w)).min(i64::from(dw)));
    let (y0, y1) = (oy.max(0), (oy + i64::from(h)).min(i64::from(dh)));
    for dy in y0..y1 {
        let (sr, dr) = (((dy - oy) * i64::from(w)) as usize, (dy * i64::from(dw)) as usize);
        for dx in x0..x1 {
            let d = &mut dst[dr + dx as usize];
            *d = f(src[sr + (dx - ox) as usize], *d);
        }
    }
}

pub(crate) fn over(s: u32, d: u32) -> u32 {
    let a = s >> 24;
    if a == 255 {
        return s;
    }
    if a == 0 {
        return d;
    }
    let mut o = 0u32;
    for sh in [0, 8, 16, 24] {
        let sc = (s >> sh) & 0xff;
        let dc = (d >> sh) & 0xff;
        let c = sc + (dc * (255 - a) + 127) / 255;
        o |= c.min(255) << sh;
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blit_draws_only_where_the_two_overlap() {
        let mut dst = vec![0u32; 4 * 3];
        let src: Vec<u32> = (1..=6).collect();
        // A 3x2 source at (-1, 2): its right two columns of the top row.
        blit(&mut dst, (4, 3), &src, (3, 2), (-1, 2), |s, _| s);
        assert_eq!(dst, [0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0]);
        // Far off either way, or a source shorter than its size: nothing.
        let before = dst.clone();
        blit(&mut dst, (4, 3), &src, (3, 2), (i64::from(i32::MAX), 0), |s, _| s);
        blit(&mut dst, (4, 3), &src, (8192, 8192), (-8000, -8000), |s, _| s);
        blit(&mut dst, (4, 3), &src, (3, 3), (0, 0), |s, _| s);
        assert_eq!(dst, before);
    }

    #[test]
    fn the_desktop_has_the_hosts_background_and_chrome_on_top() {
        let views = Views::default();
        *views.layout.lock().unwrap() = Some(((8, 6), Vec::new()));
        views.desktop_mode.store(true, Ordering::Relaxed);
        // Before the host says: black.
        assert_eq!(desktop(&views).unwrap().0 .2[20], 0xff00_0000);
        let white = [1.0, 1.0, 1.0, 1.0];
        let c = Chrome::from_rects([10, 128, 140], (8, 3), [([0.0, 0.0, 8.0, 2.0], white, 0.0)]).unwrap();
        *views.chrome.lock().unwrap() = Some(c);
        let (_, _, px) = desktop(&views).unwrap().0;
        assert_eq!(px[0], 0xffff_ffff, "the strip");
        assert_eq!(px[8 * 2], 0xff0a_808c, "under the strip, inside the layer: the background");
        // A window under the chrome's layer shows through where it has no rect.
        assert_eq!(chrome_pixels(&views, views.chrome.lock().unwrap().as_ref().unwrap(), (8, 6)).2[8 * 2], 0, "clear between the rects");
        assert_eq!(px[8 * 5 + 7], 0xff0a_808c, "the background");
        // A chrome that covers the screen many times over is not drawn.
        let heavy = Chrome::from_rects([0, 0, 0], (8, 6), (0..9).map(|_| ([0.0, 0.0, 8.0, 6.0], white, 0.0))).unwrap();
        *views.chrome.lock().unwrap() = Some(heavy);
        assert_eq!(desktop(&views).unwrap().0 .2[0], 0xff00_0000, "no chrome over the background");
        // A chrome larger than the screen is cut to it.
        let big = Chrome::from_rects([0, 0, 0], (100, 100), [([0.0, 0.0, 100.0, 100.0], white, 0.0)]).unwrap();
        *views.chrome.lock().unwrap() = Some(big);
        assert!(desktop(&views).unwrap().0 .2.iter().all(|&p| p == 0xffff_ffff));
    }

    #[test]
    fn a_per_app_session_has_no_desktop_and_points_into_windows() {
        let views = Views::default();
        *views.layout.lock().unwrap() = Some(((100, 100), vec![(2, 0, 10, 50, 50, 0, 0), (3, 20, 20, 50, 50, 0, 0), (4, 22, 22, 10, 10, 3, scene::placed_kind::SLOT)]));
        views.desktop_mode.store(true, Ordering::Relaxed);
        assert!(desktop(&views).is_some());
        let m = scene::Input::Motion { x: 30.0, y: 30.0 };
        assert_eq!(views.route(m), Some(m), "a desktop takes screen pixels");
        views.desktop_mode.store(false, Ordering::Relaxed);
        assert!(desktop(&views).is_none());
        assert_eq!(views.mode(), Some(false));
        assert_eq!(views.route(m), Some(scene::Input::MotionIn { window: 3, x: 10.0, y: 10.0 }), "the topmost window there");
        assert_eq!(views.route(scene::Input::Motion { x: 25.0, y: 25.0 }), Some(scene::Input::MotionIn { window: 3, x: 5.0, y: 5.0 }), "a slot's point is its parent's");
        assert_eq!(views.route(scene::Input::Motion { x: 5.0, y: 15.0 }), Some(scene::Input::MotionIn { window: 2, x: 5.0, y: 5.0 }));
        assert_eq!(views.route(scene::Input::Motion { x: 90.0, y: 5.0 }), None, "no window there");
        let k = scene::Input::Key { usage: 4, pressed: true, modifiers: 0 };
        assert_eq!(views.route(k), Some(k));
        assert_eq!(views.route(scene::Input::Resize { window: 0, width: 900, height: 600 }), Some(scene::Input::Resize { window: 3, width: 900, height: 600 }), "a script's: the topmost");
        assert_eq!(views.route(scene::Input::Focus { window: 2 }), Some(scene::Input::Focus { window: 2 }));
        assert_eq!(views.route(scene::Input::Resize { window: 2, width: 10, height: 9000 }), Some(scene::Input::Resize { window: 2, width: 64, height: 8192 }), "sizes the wire takes");
    }

    #[test]
    fn a_host_changing_its_chrome_every_frame_is_redrawn_at_most_the_budget() {
        let views = Views::default();
        *views.layout.lock().unwrap() = Some(((4, 4), Vec::new()));
        views.desktop_mode.store(true, Ordering::Relaxed);
        let mut redrawn = 0;
        let mut last = 0u32;
        for i in 0..50u32 {
            let grey = (i % 2) as f32 * 0.5 + 0.25;
            let c = Chrome::from_rects([0, 0, 0], (4, 4), [([0.0, 0.0, 4.0, 4.0], [grey, grey, grey, 1.0], 0.0)]).unwrap();
            *views.chrome.lock().unwrap() = Some(c);
            let p = desktop(&views).unwrap().0 .2[0];
            if p != last {
                redrawn += 1;
            }
            last = p;
        }
        assert!(redrawn as f64 <= CHROME_BURST + 1.0, "{redrawn} redraws");
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn surface_output_and_colour_name_bounds() {
        assert_eq!(clamp_output_params(0, 1_000_000, 0), (64, 8192, 500));
        assert_eq!(checked_surface_dims(MAX_SURFACE_SIDE, MAX_SURFACE_SIDE).map(|(p, _)| p), Some((16_384) * (16_384)));
        assert_eq!(checked_surface_dims(MAX_SURFACE_SIDE + 1, 1), None);
        assert_eq!(checked_surface_dims(u32::MAX, u32::MAX), None);

        assert!(colours::valid_colour_name_bytes(b"prod-host@1"));
        assert!(!colours::valid_colour_name_bytes(b""));
        assert!(!colours::valid_colour_name_bytes(b"bad\nhost"));
        assert!(!colours::valid_colour_name_bytes(b"bad\x00host"));
        assert!(!colours::valid_colour_name_bytes(&[b'a'; 257]));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_clamp_output_params_in_wire_ranges() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let s: u32 = kani::any();
        let (cw, ch, cs) = clamp_output_params(w, h, s);
        assert!(scene::OUTPUT_SIDE.contains(&cw));
        assert!(scene::OUTPUT_SIDE.contains(&ch));
        assert!(scene::OUTPUT_SCALE.contains(&cs));
    }

    #[kani::proof]
    fn prove_checked_surface_dims_bounded_and_overflow_safe() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        match checked_surface_dims(w, h) {
            Some((px, bytes)) => {
                assert!(w <= MAX_SURFACE_SIDE && h <= MAX_SURFACE_SIDE);
                assert_eq!(px, (w as usize) * (h as usize));
                assert_eq!(bytes, px * 4);
            }
            None => {
                assert!(w > MAX_SURFACE_SIDE || h > MAX_SURFACE_SIDE);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_colour_name_bytes_rejects_controls() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if colours::valid_colour_name_bytes(slice) {
            assert!(!slice.is_empty());
            let mut i = 0;
            while i < slice.len() {
                assert!(slice[i] >= 0x20 && slice[i] != 0x7f);
                i += 1;
            }
        }
    }
}
