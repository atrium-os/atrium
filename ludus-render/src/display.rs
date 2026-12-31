//! A worker's finished frames, shown: the worker's own window on the
//! compositor, created waiting to be embedded in its owner's window. The
//! worker never learns where that window is or whose it is; whoever started
//! the worker binds the embed token this returns to the owner's window, and
//! the compositor places it.
//!
//! The frame crosses as one sRGB texture in memory both sides have
//! (ludus.md §9.32): a frame is written into one of two objects, and the
//! compositor copies it out and gives the object back, while the next frame
//! is drawn. A compositor that takes no such memory gets the texture down
//! the socket, set once and then updated in place.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use fresco_3d::Input;
use fresco_client::{Connection, Event};
use fresco_protocol::{SlotKind, SlotSetShmPayload, TextureDesc, TextureFormat, TextureParams, WindowHints};

use crate::input::Queue;
use crate::shared::{Ring, Sent};
use crate::worker::Show;
use crate::Frame;

const SLOT: u32 = 1;
const IMAGE: u32 = 1;
const WAIT: Duration = Duration::from_secs(10);
/// The compositor's events are few; a turn that sees this many is cut short
/// and the rest are taken on the next.
const EVENTS_A_TURN: usize = 128;
const MAX_SIDE: u32 = 8192;

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Linear scene colour to display-referred, opaque sRGB bytes. The frame's
/// alpha is not shown: a scene window is opaque.
pub fn encode(pixels: &[[f32; 4]], out: &mut Vec<u8>) -> io::Result<()> {
    let byte = |v: f32| {
        let c = v.clamp(0.0, 1.0);
        let e = if c <= 0.003_130_8 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
        // In 0..=255 after the clamp above.
        (e * 255.0).round() as u8
    };
    out.clear();
    out.reserve(pixels.len() * 4);
    for &[r, g, b, _] in pixels {
        if !(r.is_finite() && g.is_finite() && b.is_finite()) {
            return Err(invalid("a frame has a sample that is not a number"));
        }
        out.extend_from_slice(&[byte(r), byte(g), byte(b), 255]);
    }
    Ok(())
}

/// How frames reach the compositor.
enum Way {
    /// No frame was shown yet.
    Untried,
    /// Through shared memory, which it took the first frame from.
    Shared(Ring),
    /// Down the socket.
    Socket,
}

pub struct Display {
    conn: Connection,
    window: u32,
    /// The frame's size in pixels: what the worker renders.
    frame: (u32, u32),
    /// The window's size in the compositor's buffer pixels: where the frame
    /// is stretched to.
    extent: (u32, u32),
    /// The window's size in points, which pointer places are in.
    points: (f32, f32),
    input: Queue,
    /// The window is not on the screen: another covers it, or the seat is
    /// locked. What is typed then is not the owner's to hear.
    hidden: bool,
    /// Whether to look again without waiting on the socket. Set when the
    /// display opens, when a turn was cut short at `EVENTS_A_TURN`, and
    /// when a turn ended with a question to the compositor, whose answer
    /// may have been read with events behind it. Cleared by a turn that
    /// found nothing left.
    more: bool,
    /// Why the window went, found while no frame was being shown. The next
    /// frame fails with it; an owner with none to show may still leave in
    /// its own time.
    gone: Option<io::Error>,
    installed: bool,
    way: Way,
    /// The longest wait for a shared object to come back.
    patience: Duration,
    /// Where `present` encodes a frame.
    bytes: Vec<u8>,
    /// Cached display refresh rate in Hz reported by `frescod` `DisplayInfoResponse`.
    refresh_hz: Option<u32>,
    /// For a measurement: microseconds of each frame's copy, of its
    /// messages to the compositor, and of the wait for the compositor (to
    /// give a shared object back, or to have taken the frame). The first
    /// `PARTS_KEPT` frames after the first.
    parts: [Vec<u64>; 3],
}

/// Whether a window may have this size, in buffer pixels and in points.
fn possible(extent: (u32, u32), points: (f32, f32)) -> bool {
    [extent.0, extent.1].iter().all(|side| (1..=MAX_SIDE).contains(side))
        && [points.0, points.1].iter().all(|&side| side > 0.0 && side <= MAX_SIDE as f32)
}

/// How many frames' hand-over times a display keeps.
const PARTS_KEPT: usize = 1 << 16;

impl Display {
    /// Open the worker's window on `stream`, a connection the compositor
    /// gave for one embedded window. Returns the display and the embed
    /// token the compositor issued for it.
    pub fn open(stream: UnixStream, width: u32, height: u32, generation: u64) -> io::Result<(Self, [u8; 16])> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return Err(invalid("frame extent"));
        }
        stream.set_read_timeout(Some(WAIT))?;
        stream.set_write_timeout(Some(WAIT))?;
        let mut conn = Connection::wrap(stream)?;
        let window = conn.window_create(
            width,
            height,
            format!("Ludus scene {generation}"),
            WindowHints { embed_pending: true, server_decorations: Some(false), ..Default::default() },
        )?;
        if window == 0 {
            return Err(invalid("the compositor gave no window"));
        }
        let mut extent = (width, height);
        // Sizes are at most MAX_SIDE, exact in an f32.
        let mut points = (width as f32, height as f32);
        let end = Instant::now() + WAIT;
        let token = loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match conn.wait_event(Some(left))? {
                Some(Event::EmbedToken { window_id, token }) if window_id == window => break token,
                Some(Event::Resized { window_id, width, height, buffer_width, buffer_height, .. }) if window_id == window => {
                    extent = (buffer_width, buffer_height);
                    points = (width, height);
                }
                Some(Event::CloseRequested { window_id }) if window_id == window => {
                    return Err(io::ErrorKind::ConnectionAborted.into())
                }
                _ => (),
            }
        };
        if !possible(extent, points) {
            return Err(invalid("the compositor gave an impossible window extent"));
        }
        conn.set_read_timeout(Some(WAIT))?;
        Ok((Self { conn, window, frame: (width, height), extent, points, input: Queue::default(), hidden: false, more: true, gone: None, installed: false, way: Way::Untried, patience: WAIT, bytes: Vec::new(), refresh_hz: None, parts: Default::default() }, token))
    }

    /// Open a decorated top-level window on `stream` (a `frescod` Unix socket)
    /// for direct SHM presentation of rendered frames.
    pub fn open_toplevel(stream: UnixStream, width: u32, height: u32, title: &str) -> io::Result<Self> {
        if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
            return Err(invalid("frame extent"));
        }
        stream.set_read_timeout(Some(WAIT))?;
        stream.set_write_timeout(Some(WAIT))?;
        let mut conn = Connection::wrap(stream)?;
        let safe_title: String = title
            .chars()
            .filter(|c| !c.is_control())
            .take(256)
            .collect();
        let title = if safe_title.is_empty() {
            "Atrium 3D".to_string()
        } else {
            safe_title
        };
        let window = conn.window_create(
            width,
            height,
            title,
            WindowHints {
                embed_pending: false,
                server_decorations: Some(true),
                ..Default::default()
            },
        )?;
        if window == 0 {
            return Err(invalid("the compositor gave no window"));
        }
        let scale = conn.window_scale(window);
        if !scale.is_finite() || scale <= 0.0 {
            return Err(invalid("the compositor gave an impossible window scale"));
        }
        let scale_side = |side: u32| -> io::Result<u32> {
            let scaled = (f64::from(side) * f64::from(scale)).round();
            if !scaled.is_finite() || scaled < 1.0 || scaled > f64::from(MAX_SIDE) {
                return Err(invalid("the compositor gave an impossible window extent"));
            }
            Ok(scaled as u32)
        };
        let extent = (scale_side(width)?, scale_side(height)?);
        // Sizes are at most MAX_SIDE, exact in an f32.
        let points = (width as f32, height as f32);
        if !possible(extent, points) {
            return Err(invalid("the compositor gave an impossible window extent"));
        }
        conn.set_read_timeout(Some(WAIT))?;
        Ok(Self {
            conn,
            window,
            frame: (width, height),
            extent,
            points,
            input: Queue::default(),
            hidden: false,
            more: true,
            gone: None,
            installed: false,
            way: Way::Untried,
            patience: WAIT,
            bytes: Vec::new(),
            refresh_hz: None,
            parts: Default::default(),
        })
    }

    /// Connect to a `frescod` socket at `path` and open a top-level SHM window.
    pub fn connect_toplevel(
        path: &std::path::Path,
        width: u32,
        height: u32,
        title: &str,
    ) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        Self::open_toplevel(stream, width, height, title)
    }

    /// Connect to the default Atrium `frescod` socket (`$FRESCO_SOCKET`, then
    /// `/atrium/sockets/fresco/fresco.sock`, then `/tmp/frescod.sock`) and open
    /// a top-level SHM window.
    pub fn open_default_toplevel(width: u32, height: u32, title: &str) -> io::Result<Self> {
        let path = fresco_client::default_socket_path();
        Self::connect_toplevel(&path, width, height, title)
    }

    /// Compositor window ID assigned to this display.
    pub fn window_id(&self) -> u32 {
        self.window
    }

    /// Cached display refresh rate in Hz, if previously queried from `frescod`.
    pub fn refresh_hz(&self) -> Option<u32> {
        self.refresh_hz
    }

    /// Query `frescod` for the output's refresh rate in Hz (rounded from
    /// `refresh_mhz` and clamped to `24..=480` Hz), caching the result.
    pub fn query_refresh_hz(&mut self) -> Option<u32> {
        if let Ok(info) = self.conn.display_info() {
            self.record_refresh_mhz(info.refresh_mhz);
        }
        self.refresh_hz
    }

    fn record_refresh_mhz(&mut self, refresh_mhz: u32) {
        if refresh_mhz > 0 {
            let hz = refresh_mhz.saturating_add(500) / 1000;
            if hz > 0 {
                self.refresh_hz = Some(hz.clamp(24, 480));
            }
        }
    }

    fn texture_node(&mut self) -> io::Result<()> {
        // Sizes are at most MAX_SIDE, exact in an f32.
        let (w, h) = (self.extent.0 as f32, self.extent.1 as f32);
        self.conn.scene_node_texture(IMAGE, TextureParams { x: 0.0, y: 0.0, w, h, slot_id: SLOT })
    }

    /// Whether shared memory carries this display's frames.
    pub fn shares(&self) -> bool {
        matches!(self.way, Way::Shared(_))
    }

    fn end_frame(&mut self) -> io::Result<()> {
        self.conn.scene_frame_end()?;
        self.conn.window_present(self.window)
    }

    fn end_frame_and_wait(&mut self) -> io::Result<()> {
        self.end_frame()?;
        // An ordered round trip on the same connection: the compositor has
        // taken the frame before this returns.
        let info = self.conn.display_info()?;
        self.record_refresh_mhz(info.refresh_mhz);
        Ok(())
    }

    /// One thing the compositor said: a new size is noted, an object it
    /// gives back is free again, a closed or refused window ends the
    /// display, and so does giving back what it does not have.
    fn heard(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Resized { window_id, width, height, buffer_width, buffer_height, .. } if window_id == self.window => {
                if !possible((buffer_width, buffer_height), (width, height)) {
                    return Err(invalid("the compositor gave an impossible window extent"));
                }
                self.extent = (buffer_width, buffer_height);
                self.points = (width, height);
            }
            Event::VisibilityChanged { window_id, visible } if window_id == self.window => {
                self.hidden = !visible;
                if self.hidden {
                    self.input.note(Input::Lost);
                }
            }
            Event::PointerMotion { .. } | Event::PointerButton { .. } | Event::PointerScroll { .. } | Event::Key { .. }
                if self.hidden => {}
            // The tokens that come with a press or a key are the window's
            // own, and are not told to the owner.
            Event::PointerMotion { window_id, x, y } if window_id == self.window => {
                let (x, y) = self.place(x, y);
                self.input.note(Input::Pointer { x, y });
            }
            Event::PointerButton { window_id, x, y, button, pressed, modifiers, .. } if window_id == self.window => {
                let (x, y) = self.place(x, y);
                self.input.note(Input::Button { x, y, button, pressed, modifiers });
            }
            Event::PointerScroll { window_id, dx, dy, phase } if window_id == self.window => {
                self.input.note(Input::Scroll { dx, dy, phase });
            }
            Event::Key { window_id, hid_usage, pressed, modifiers, repeat, .. } if window_id == self.window => {
                self.input.note(Input::Key { usage: hid_usage, pressed, repeat, modifiers });
            }
            Event::FocusChanged { window_id, gained, .. } if window_id == self.window => {
                self.input.note(Input::Focus { gained });
            }
            Event::WindowDestroyed { window_id } | Event::CloseRequested { window_id } if window_id == self.window => {
                return Err(io::ErrorKind::ConnectionAborted.into())
            }
            Event::BudgetRefused { window_id, .. } if window_id == self.window => {
                return Err(invalid("the compositor refused the scene window's resources"))
            }
            Event::SlotReleased { window_id, slot_id, buffer_index, seq } => {
                let sent = Sent { index: buffer_index, seq };
                let had = match &mut self.way {
                    Way::Shared(ring) => window_id == self.window && slot_id == SLOT && ring.released(sent),
                    _ => false,
                };
                if !had {
                    return Err(invalid("the compositor gave back a frame it does not have"));
                }
            }
            _ => (),
        }
        Ok(())
    }

    /// A place in the window, in points, as one in the frame, in pixels.
    fn place(&self, x: f32, y: f32) -> (f32, f32) {
        // Sizes are at most MAX_SIDE, exact in an f32.
        (x * self.frame.0 as f32 / self.points.0, y * self.frame.1 as f32 / self.points.1)
    }

    /// Take what the compositor has said, and follow a new size.
    fn events(&mut self) -> io::Result<()> {
        if let Some(why) = self.gone.take() {
            return Err(why);
        }
        let before = self.extent;
        self.more = true;
        for _ in 0..EVENTS_A_TURN {
            match self.conn.poll_event()? {
                None => {
                    self.more = false;
                    break;
                }
                Some(event) => self.heard(event)?,
            }
        }
        if self.installed && self.extent != before {
            self.conn.scene_frame_begin()?;
            self.texture_node()?;
            self.end_frame_and_wait()?;
            self.more = true;
        }
        Ok(())
    }

    /// Show one frame of linear colour, `width * height` pixels by rows.
    pub fn present(&mut self, pixels: &[[f32; 4]]) -> io::Result<()> {
        let mut bytes = std::mem::take(&mut self.bytes);
        let shown = encode(pixels, &mut bytes).and_then(|()| self.present_shown(&bytes));
        self.bytes = bytes;
        shown
    }

    /// Show one frame already encoded as `encode` does it (a device's
    /// `read_shown`): four bytes a pixel, by rows.
    pub fn present_shown(&mut self, shown: &[u8]) -> io::Result<()> {
        let (w, h) = self.frame;
        if u64::try_from(shown.len()).ok() != Some(u64::from(w) * u64::from(h) * 4) {
            return Err(invalid("a frame is not the display's extent"));
        }
        self.events()?;
        if matches!(self.way, Way::Untried) && self.first_shared(shown)? {
            return Ok(());
        }
        let took = match self.way {
            Way::Shared(_) => Some(self.share(shown)?),
            _ => self.send(shown)?,
        };
        if let Some(took) = took.filter(|_| self.parts[0].len() < PARTS_KEPT) {
            for (kept, took) in self.parts.iter_mut().zip(took) {
                kept.push(u64::try_from(took.as_micros()).unwrap_or(u64::MAX));
            }
        }
        self.installed = true;
        self.events()
    }

    /// Show the first frame through shared memory. Whether the compositor
    /// takes such memory is known when it answers: it gives the object back
    /// before it answers what was sent after the frame. False where it does
    /// not, or where none can be made here.
    fn first_shared(&mut self, shown: &[u8]) -> io::Result<bool> {
        let why = match Ring::new(shown.len()) {
            Err(e) => format!("none can be made: {e}"),
            Ok(ring) => {
                self.way = Way::Shared(ring);
                self.share(shown)?;
                let info = self.conn.display_info()?;
                self.record_refresh_mhz(info.refresh_mhz);
                self.events()?;
                match &self.way {
                    Way::Shared(ring) if !ring.holds_any() => {
                        eprintln!("ludus-worker: frames go through shared memory");
                        return Ok(true);
                    }
                    _ => "the compositor did not take it".to_string(),
                }
            }
        };
        eprintln!("ludus-worker: no shared memory for frames ({why}); they go down the socket");
        self.way = Way::Socket;
        self.installed = false;
        Ok(false)
    }

    /// Write the frame into a shared object, once the compositor has given
    /// one back, and send its number. The times of the copy, the messages
    /// and the wait.
    fn share(&mut self, shown: &[u8]) -> io::Result<[Duration; 3]> {
        let (width, height) = self.frame;
        let began = Instant::now();
        while matches!(&self.way, Way::Shared(ring) if !ring.free()) {
            let left = self.patience.saturating_sub(began.elapsed());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let event = self.conn.wait_event(Some(left));
            // `wait_event` leaves the connection with no timeout.
            self.conn.set_read_timeout(Some(WAIT))?;
            if let Some(event) = event? {
                self.heard(event)?;
            }
        }
        let waited = began.elapsed();
        let began = Instant::now();
        let Way::Shared(ring) = &mut self.way else { return Err(invalid("no shared memory")) };
        let Some((sent, fd)) = ring.write(shown)? else { return Err(invalid("no free shared memory")) };
        let copied = began.elapsed();
        let began = Instant::now();
        self.conn.scene_frame_begin()?;
        self.conn.slot_set_shm(
            &SlotSetShmPayload {
                slot_id: SLOT,
                buffer_index: sent.index,
                seq: sent.seq,
                kind: SlotKind::Texture(TextureDesc { width, height, format: TextureFormat::Rgba8UnormSrgb }),
                byte_len: u64::from(width) * u64::from(height) * 4,
                damage: None,
            },
            fd,
        )?;
        if !self.installed {
            self.texture_node()?;
            self.installed = true;
        }
        self.end_frame()?;
        Ok([copied, began.elapsed(), waited])
    }

    /// Send the frame down the socket. The times of the copy, the messages
    /// and the wait, but for the frame that sets the texture.
    fn send(&mut self, shown: &[u8]) -> io::Result<Option<[Duration; 3]>> {
        let (w, h) = self.frame;
        if !self.installed {
            // The upload waits for its own answer; finish it before the
            // frame that binds and draws the texture.
            let hash = self.conn.upload_blob(shown)?;
            self.conn.scene_frame_begin()?;
            self.conn.slot_set_texture(SLOT, hash, w, h, TextureFormat::Rgba8UnormSrgb)?;
            self.texture_node()?;
            self.end_frame_and_wait()?;
            return Ok(None);
        }
        let began = Instant::now();
        let message = shown.to_vec();
        let copied = began.elapsed();
        let began = Instant::now();
        self.conn.scene_frame_begin()?;
        self.conn.slot_update_region(SLOT, 0, 0, w, h, message)?;
        let written = began.elapsed();
        let began = Instant::now();
        self.end_frame_and_wait()?;
        Ok(Some([copied, written, began.elapsed()]))
    }

    /// The count of frames after the first, and the 10th percentile,
    /// median and 90th percentile, in microseconds, of their copies, their
    /// messages to the compositor and the waits for it.
    pub fn hand_over(&self) -> (usize, [[u64; 3]; 3]) {
        let median = |t: &Vec<u64>| {
            let mut t = t.clone();
            t.sort_unstable();
            // 10th percentile, median, 90th percentile.
            [1, 5, 9].map(|tenths| t.get(t.len() * tenths / 10).copied().unwrap_or(0))
        };
        (self.parts[0].len(), [median(&self.parts[0]), median(&self.parts[1]), median(&self.parts[2])])
    }
}

impl Show for Display {
    fn frame(&mut self, _: u64, frame: &Frame) -> io::Result<()> {
        if frame.shown.is_empty() {
            self.present(&frame.colour)
        } else {
            self.present_shown(&frame.shown)
        }
    }
    fn input(&mut self) -> Option<&mut Queue> {
        Some(&mut self.input)
    }
    fn speaks(&self) -> Option<(RawFd, bool)> {
        self.gone.is_none().then(|| (self.conn.as_raw_fd(), self.more))
    }
    fn lost(&self) -> bool {
        self.gone.is_some()
    }
    fn listen(&mut self) {
        if let Err(why) = self.events() {
            self.gone = Some(why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_is_encoded_as_opaque_srgb_and_a_bad_sample_is_refused() {
        let mut frame = vec![[0.5, 0.003_130_8, 2.0, 0.25]; 6];
        let mut out = Vec::new();
        encode(&frame, &mut out).unwrap();
        assert_eq!(out.len(), 24);
        assert!(out.chunks_exact(4).all(|p| p == [188, 10, 255, 255]));
        frame[3][1] = f32::NAN;
        assert!(encode(&frame, &mut out).is_err());
    }

    /// A stand-in compositor: checks that the worker's window waits to be
    /// embedded, that the first frame sets a texture of the frame's size and
    /// the second updates it in place, and that a resize moves the node and
    /// not the texture. It takes no shared memory, so all of this goes down
    /// the socket.
    #[test]
    fn frames_go_to_an_embedded_window_as_one_texture_updated_in_place() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, scene_ops, DisplayInfoResponse, EmbedTokenEvent, ErrorReply,
            SceneNodeSetPayload, SlotKind, SlotSetPayload, SlotUpdateRegionPayload, WindowCreatePayload,
            WindowCreateReply, WindowResizedEvent,
        };
        const W: u32 = 96;
        const H: u32 = 54;
        let texels = (W * H * 4) as usize;
        let (client, server) = UnixStream::pair().unwrap();
        let (done, hold) = std::sync::mpsc::channel();
        let compositor = std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            let create = c.recv_message().unwrap();
            assert_eq!(create.op, OP_WINDOW_CREATE);
            let req: WindowCreatePayload = decode(&create.payload).unwrap();
            assert!(req.hints.embed_pending);
            assert_eq!((req.width, req.height), (W, H));
            let id = 23;
            let reply = wire(&WindowCreateReply { window_id: id, scale_milli: 1000 }).unwrap();
            c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
            let token = wire(&EmbedTokenEvent { window_id: id, token: [9; 16] }).unwrap();
            c.send_message(CLASS_DISPLAY, EV_WINDOW_EMBED_TOKEN, flag::ASYNC_EVENT, &token).unwrap();
            let (mut rectangles, mut sets, mut regions, mut accepted) = (Vec::new(), 0, 0, 0);
            let mut refused = 0;
            loop {
                let m = c.recv_message().unwrap();
                match m.op {
                    OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_WINDOW_PRESENT => (),
                    OP_SLOT_SET_SHM => {
                        refused += 1;
                        drop(c.take_fds(1).unwrap());
                        let no = wire(&ErrorReply { code: 0, message: "no".into() }).unwrap();
                        c.send_message(CLASS_DISPLAY, OP_SLOT_SET_SHM, flag::IS_RESPONSE | flag::IS_ERROR, &no).unwrap();
                    }
                    OP_SLOT_SET => {
                        sets += 1;
                        let slot: SlotSetPayload = decode(&m.payload).unwrap();
                        let SlotKind::Texture(desc) = slot.kind;
                        assert!(matches!(desc.format, TextureFormat::Rgba8UnormSrgb));
                        assert_eq!((desc.width, desc.height), (W, H));
                        let blob = c.cache_get(&slot.hash).unwrap();
                        assert_eq!(blob.len(), texels);
                        assert!(blob.chunks_exact(4).all(|p| p == [255, 0, 0, 255]));
                    }
                    OP_SLOT_UPDATE_REGION => {
                        regions += 1;
                        let r: SlotUpdateRegionPayload = decode(&m.payload).unwrap();
                        assert_eq!((r.slot_id, r.dst_x, r.dst_y, r.width, r.height), (SLOT, 0, 0, W, H));
                        assert!(r.bytes.len() == texels && r.bytes.chunks_exact(4).all(|p| p == [0, 255, 0, 255]));
                    }
                    OP_SCENE_NODE_SET => {
                        let n: SceneNodeSetPayload = decode(&m.payload).unwrap();
                        assert_eq!(n.op_id, scene_ops::ATRIUM_CORE_TEXTURE);
                        let p: TextureParams = decode(&n.params).unwrap();
                        assert_eq!(p.slot_id, SLOT);
                        rectangles.push([p.x, p.y, p.w, p.h]);
                    }
                    OP_DISPLAY_INFO => {
                        accepted += 1;
                        if accepted == 1 {
                            // The window is made larger before the reply.
                            let resized = wire(&WindowResizedEvent {
                                window_id: id,
                                width: 192.0,
                                height: 108.0,
                                scale_milli: 1000,
                                buffer_width: 192,
                                buffer_height: 108,
                            })
                            .unwrap();
                            c.send_message(CLASS_DISPLAY, EV_WINDOW_RESIZED, flag::ASYNC_EVENT, &resized).unwrap();
                        }
                        let info = wire(&DisplayInfoResponse {
                            width: 800,
                            height: 600,
                            reserved_top: 24,
                            refresh_mhz: 60000,
                            scale_milli: 1000,
                        })
                        .unwrap();
                        c.send_message(CLASS_DISPLAY, OP_DISPLAY_INFO, flag::IS_RESPONSE, &info).unwrap();
                        if accepted == 4 {
                            break;
                        }
                    }
                    other => panic!("unexpected op {other:#x}"),
                }
            }
            assert_eq!((sets, regions), (1, 1));
            // Tried with shared memory, moved, and set again.
            assert_eq!(refused, 1);
            assert_eq!(rectangles, [[0.0, 0.0, 96.0, 54.0], [0.0, 0.0, 192.0, 108.0], [0.0, 0.0, 192.0, 108.0]]);
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (mut display, token) = Display::open(client, W, H, 4).unwrap();
        assert_eq!(token, [9; 16]);
        let pixels = (W * H) as usize;
        display.present(&vec![[1.0, 0.0, 0.0, 1.0]; pixels]).unwrap();
        display.present(&vec![[0.0, 1.0, 0.0, 1.0]; pixels]).unwrap();
        assert!(!display.shares());
        assert!(display.present(&vec![[0.0; 4]; pixels - 1]).is_err(), "a frame of another size is refused");
        done.send(()).unwrap();
        compositor.join().unwrap();
    }

    /// How a stand-in compositor gives a shared frame back.
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    #[derive(Clone, Copy, PartialEq)]
    enum Gives {
        /// Each one when the next has come, having read it only then.
        Late,
        /// The first, and no other.
        Never,
        Twice,
        AnotherNumber,
        AnotherSlot,
    }

    /// The colours a stand-in that `gives` so read from shared memory, and
    /// how showing `frames` of them ended.
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn shared(gives: Gives, frames: u8) -> (Vec<u8>, usize, io::Result<Duration>) {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, DisplayInfoResponse, EmbedTokenEvent, SlotReleasedEvent, WindowCreateReply,
        };
        use std::os::unix::fs::FileExt;
        const W: u32 = 96;
        const H: u32 = 54;
        let texels = (W * H * 4) as usize;
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            assert_eq!(c.recv_message().unwrap().op, OP_WINDOW_CREATE);
            let id = 23;
            let reply = wire(&WindowCreateReply { window_id: id, scale_milli: 1000 }).unwrap();
            c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
            let token = wire(&EmbedTokenEvent { window_id: id, token: [9; 16] }).unwrap();
            c.send_message(CLASS_DISPLAY, EV_WINDOW_EMBED_TOKEN, flag::ASYNC_EVENT, &token).unwrap();
            let read = |file: &std::fs::File| {
                let mut bytes = vec![0; texels];
                file.read_exact_at(&mut bytes, 0).unwrap();
                assert!(bytes.iter().all(|b| *b == bytes[0]), "a frame written over while it was out");
                bytes[0]
            };
            let (mut seen, mut nodes) = (Vec::new(), 0);
            let mut held: Option<(std::fs::File, SlotSetShmPayload)> = None;
            // Ends when the display closes the connection.
            while let Ok(m) = c.recv_message() {
                let mut back = Vec::new();
                match m.op {
                    OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_WINDOW_PRESENT => (),
                    OP_SCENE_NODE_SET => nodes += 1,
                    OP_SLOT_SET_SHM => {
                        let p: SlotSetShmPayload = decode(&m.payload).unwrap();
                        assert_eq!((p.slot_id, p.byte_len), (SLOT, texels as u64));
                        let file = std::fs::File::from(c.take_fds(1).unwrap().remove(0));
                        if seen.is_empty() {
                            seen.push(read(&file));
                            back.push(p);
                        } else if let Some((old, sent)) = held.replace((file, p)) {
                            seen.push(read(&old));
                            back.push(sent);
                        }
                    }
                    OP_DISPLAY_INFO => {
                        let info = DisplayInfoResponse { width: 800, height: 600, reserved_top: 24, refresh_mhz: 60000, scale_milli: 1000 };
                        c.send_message(CLASS_DISPLAY, OP_DISPLAY_INFO, flag::IS_RESPONSE, &wire(&info).unwrap()).unwrap();
                    }
                    other => panic!("unexpected op {other:#x}"),
                }
                for p in back {
                    let first = seen.len() == 1;
                    let mut e = SlotReleasedEvent { window_id: id, slot_id: p.slot_id, buffer_index: p.buffer_index, seq: p.seq };
                    let times = match gives {
                        Gives::Never if !first => 0,
                        Gives::Twice if !first => 2,
                        _ => 1,
                    };
                    match gives {
                        Gives::AnotherNumber if !first => e.seq += 1,
                        Gives::AnotherSlot if !first => e.slot_id += 1,
                        _ => (),
                    }
                    for _ in 0..times {
                        // The display may be gone by the second.
                        let _ = c.send_message(CLASS_DISPLAY, EV_SLOT_RELEASED, flag::ASYNC_EVENT, &wire(&e).unwrap());
                    }
                }
            }
            seen.extend(held.map(|(file, _)| read(&file)));
            (seen, nodes)
        });
        let (mut display, _) = Display::open(client, W, H, 4).unwrap();
        display.patience = Duration::from_millis(300);
        let began = Instant::now();
        let ended = (1..=frames).try_for_each(|v| {
            let shown = display.present_shown(&vec![v; texels]);
            assert!(display.shares());
            shown
        });
        let took = began.elapsed();
        if ended.is_ok() {
            assert_eq!(display.hand_over().0, usize::from(frames) - 1);
        }
        drop(display);
        let (seen, nodes) = compositor.join().unwrap();
        (seen, nodes, ended.map(|()| took))
    }

    #[test]
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn frames_go_through_shared_memory_and_none_is_written_over_before_it_is_given_back() {
        let (seen, nodes, ended) = shared(Gives::Late, 40);
        ended.unwrap();
        assert_eq!(seen, (1..=40).collect::<Vec<u8>>());
        assert_eq!(nodes, 1, "the texture is placed once");
    }

    #[test]
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn a_compositor_that_gives_no_frame_back_or_the_wrong_one_ends_the_display() {
        let (seen, _, ended) = shared(Gives::Never, 9);
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(seen, [1, 2, 3], "two frames at most are out");
        for gives in [Gives::Twice, Gives::AnotherNumber, Gives::AnotherSlot] {
            let (_, _, ended) = shared(gives, 9);
            assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn toplevel_window_presents_frames_over_shared_memory_and_sanitizes_title() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, DisplayInfoResponse, SlotReleasedEvent,
            WindowCreatePayload, WindowCreateReply,
        };
        use std::os::unix::fs::FileExt;
        const W: u32 = 32;
        const H: u32 = 24;
        let texels = (W * H * 4) as usize;
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            let create = c.recv_message().unwrap();
            assert_eq!(create.op, OP_WINDOW_CREATE);
            let req: WindowCreatePayload = decode(&create.payload).unwrap();
            assert!(!req.hints.embed_pending);
            assert_eq!(req.hints.server_decorations, Some(true));
            assert_eq!(req.title, "BevyAtrium");
            let id = 42;
            let reply = wire(&WindowCreateReply { window_id: id, scale_milli: 1000 }).unwrap();
            c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();

            let mut seen = Vec::new();
            let mut held: Option<(std::fs::File, SlotSetShmPayload)> = None;
            let read_first = |file: &std::fs::File| -> u8 {
                let mut bytes = vec![0; texels];
                file.read_exact_at(&mut bytes, 0).unwrap();
                bytes[0]
            };
            while let Ok(m) = c.recv_message() {
                match m.op {
                    OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_SCENE_NODE_SET | OP_WINDOW_PRESENT => (),
                    OP_SLOT_SET_SHM => {
                        let p: SlotSetShmPayload = decode(&m.payload).unwrap();
                        assert_eq!((p.slot_id, p.byte_len), (SLOT, texels as u64));
                        let file = std::fs::File::from(c.take_fds(1).unwrap().remove(0));
                        let release = if seen.is_empty() {
                            seen.push(read_first(&file));
                            Some(p)
                        } else if let Some((old, prev)) = held.replace((file, p)) {
                            seen.push(read_first(&old));
                            Some(prev)
                        } else {
                            None
                        };
                        if let Some(rel_p) = release {
                            let rel = SlotReleasedEvent {
                                window_id: id,
                                slot_id: rel_p.slot_id,
                                buffer_index: rel_p.buffer_index,
                                seq: rel_p.seq,
                            };
                            let _ = c.send_message(
                                CLASS_DISPLAY,
                                EV_SLOT_RELEASED,
                                flag::ASYNC_EVENT,
                                &wire(&rel).unwrap(),
                            );
                        }
                    }
                    OP_DISPLAY_INFO => {
                        let info = DisplayInfoResponse {
                            width: 800,
                            height: 600,
                            reserved_top: 24,
                            refresh_mhz: 60000,
                            scale_milli: 1000,
                        };
                        c.send_message(CLASS_DISPLAY, OP_DISPLAY_INFO, flag::IS_RESPONSE, &wire(&info).unwrap()).unwrap();
                    }
                    other => panic!("unexpected op {other:#x}"),
                }
            }
            if let Some((file, _)) = held {
                seen.push(read_first(&file));
            }
            seen
        });
        let mut display = Display::open_toplevel(client, W, H, "Bevy\x00\nAtrium").unwrap();
        assert_eq!(display.window_id(), 42);
        assert_eq!(display.extent, (W, H));
        for v in [7u8, 19, 42, 99] {
            display.present_shown(&vec![v; texels]).unwrap();
            assert!(display.shares());
        }
        drop(display);
        let seen = compositor.join().unwrap();
        assert_eq!(seen, vec![7, 19, 42, 99]);
    }

    #[test]
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    fn toplevel_window_applies_hidpi_scale_fails_closed_on_bad_reply_and_reports_close() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, DisplayInfoResponse, SlotReleasedEvent,
            WindowCloseRequestedEvent, WindowCreateReply,
        };
        const W: u32 = 32;
        const H: u32 = 24;
        let texels = (W * H * 4) as usize;

        // 1. Out-of-bounds extents are rejected before contacting the compositor.
        for (bw, bh) in [(0, H), (W, 0), (MAX_SIDE + 1, H), (W, MAX_SIDE + 1)] {
            let (client, _server) = UnixStream::pair().unwrap();
            let err = Display::open_toplevel(client, bw, bh, "Bad")
                .err()
                .expect("out-of-bounds extent must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        // 2. window_id == 0 from compositor is refused fail-closed.
        {
            let (client, server) = UnixStream::pair().unwrap();
            let t = std::thread::spawn(move || {
                let mut c = aqueduct::Connection::wrap(server).unwrap();
                let _ = c.recv_message().unwrap();
                let reply = wire(&WindowCreateReply { window_id: 0, scale_milli: 1000 }).unwrap();
                c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
            });
            let err = Display::open_toplevel(client, W, H, "Zero")
                .err()
                .expect("window_id == 0 must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            t.join().unwrap();
        }

        // 3. HiDPI scale pushing device extent past MAX_SIDE is refused fail-closed.
        {
            let (client, server) = UnixStream::pair().unwrap();
            let t = std::thread::spawn(move || {
                let mut c = aqueduct::Connection::wrap(server).unwrap();
                let _ = c.recv_message().unwrap();
                let reply = wire(&WindowCreateReply { window_id: 9, scale_milli: 2000 }).unwrap();
                c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
            });
            let err = Display::open_toplevel(client, MAX_SIDE, H, "Huge")
                .err()
                .expect("excessive HiDPI extent must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            t.join().unwrap();
        }

        // 4. HiDPI 2x (scale_milli=2000) sets device extent to (2*W, 2*H) and CloseRequested returns ConnectionAborted.
        {
            let (client, server) = UnixStream::pair().unwrap();
            let t = std::thread::spawn(move || {
                server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut c = aqueduct::Connection::wrap(server).unwrap();
                let _ = c.recv_message().unwrap();
                let id = 77;
                let reply = wire(&WindowCreateReply { window_id: id, scale_milli: 2000 }).unwrap();
                c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
                let mut presents = 0u32;
                while let Ok(m) = c.recv_message() {
                    match m.op {
                        OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_SCENE_NODE_SET => (),
                        OP_SLOT_SET_SHM => {
                            let p: SlotSetShmPayload = decode(&m.payload).unwrap();
                            let _ = c.take_fds(1).unwrap();
                            let rel = SlotReleasedEvent {
                                window_id: id,
                                slot_id: p.slot_id,
                                buffer_index: p.buffer_index,
                                seq: p.seq,
                            };
                            let _ = c.send_message(CLASS_DISPLAY, EV_SLOT_RELEASED, flag::ASYNC_EVENT, &wire(&rel).unwrap());
                        }
                        OP_DISPLAY_INFO => {
                            let info = DisplayInfoResponse {
                                width: 1600,
                                height: 1200,
                                reserved_top: 24,
                                refresh_mhz: 60000,
                                scale_milli: 2000,
                            };
                            let _ = c.send_message(CLASS_DISPLAY, OP_DISPLAY_INFO, flag::IS_RESPONSE, &wire(&info).unwrap());
                        }
                        OP_WINDOW_PRESENT => {
                            presents += 1;
                            if presents == 2 {
                                let close = WindowCloseRequestedEvent { window_id: id };
                                let _ = c.send_message(CLASS_DISPLAY, EV_WINDOW_CLOSE_REQUESTED, flag::ASYNC_EVENT, &wire(&close).unwrap());
                            }
                        }
                        _ => (),
                    }
                }
            });
            let mut display = Display::open_toplevel(client, W, H, "HiDPI").unwrap();
            assert_eq!(display.window_id(), 77);
            assert_eq!(display.extent, (W * 2, H * 2));
            assert_eq!(display.points, (W as f32, H as f32));
            // First present negotiates SHM and succeeds cleanly.
            display.present_shown(&vec![5u8; texels]).unwrap();
            assert!(display.shares());
            // Second present triggers CloseRequested, which must surface as ConnectionAborted.
            let mut closed = false;
            for _ in 0..8 {
                match display.present_shown(&vec![6u8; texels]) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                        closed = true;
                        break;
                    }
                    Ok(()) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("unexpected error waiting for close: {e}"),
                }
            }
            assert!(closed, "CloseRequested must produce ConnectionAborted");
            drop(display);
            t.join().unwrap();
        }
    }

    #[test]
    fn query_refresh_hz_reads_compositor_millihertz() {
        use aqueduct::flag;
        use fresco_protocol::control::{OP_DISPLAY_INFO, OP_WINDOW_CREATE};
        use fresco_protocol::{encode as wire, DisplayInfoResponse, WindowCreateReply, CLASS_DISPLAY};

        let (client, server) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            let _ = c.recv_message().unwrap();
            let reply = wire(&WindowCreateReply { window_id: 91, scale_milli: 1000 }).unwrap();
            c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
            while let Ok(m) = c.recv_message() {
                if m.op == OP_DISPLAY_INFO {
                    let info = DisplayInfoResponse {
                        width: 2560,
                        height: 1440,
                        reserved_top: 24,
                        refresh_mhz: 119_980,
                        scale_milli: 1000,
                    };
                    let _ = c.send_message(
                        CLASS_DISPLAY,
                        OP_DISPLAY_INFO,
                        flag::IS_RESPONSE,
                        &wire(&info).unwrap(),
                    );
                }
            }
        });
        let mut display = Display::open_toplevel(client, 16, 16, "Refresh").unwrap();
        assert_eq!(display.refresh_hz(), None);
        assert_eq!(display.query_refresh_hz(), Some(120));
        assert_eq!(display.refresh_hz(), Some(120));
        drop(display);
        t.join().unwrap();
    }
}
