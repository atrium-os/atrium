//! A worker's finished frames, shown: the worker's own window on the
//! compositor, created waiting to be embedded in its owner's window. The
//! worker never learns where that window is or whose it is; whoever started
//! the worker binds the embed token this returns to the owner's window, and
//! the compositor places it.
//!
//! The frame crosses as one sRGB texture, set once and then updated in
//! place. That is a copy of every pixel a frame; a frame the compositor
//! reads from the device instead is M4's.

use std::io;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use fresco_client::{Connection, Event};
use fresco_protocol::{TextureFormat, TextureParams, WindowHints};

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

pub struct Display {
    conn: Connection,
    window: u32,
    /// The frame's size in pixels: what the worker renders.
    frame: (u32, u32),
    /// The window's size in the compositor's buffer pixels: where the frame
    /// is stretched to.
    extent: (u32, u32),
    installed: bool,
    bytes: Vec<u8>,
    /// How long the copy into `bytes` for the frame being shown took.
    copied: std::time::Duration,
    /// For a measurement: microseconds of each frame's copies, of its
    /// write to the compositor, and of the wait for the compositor to
    /// have taken it. The latest `PARTS_KEPT` frames.
    parts: [Vec<u64>; 3],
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
        let end = Instant::now() + WAIT;
        let token = loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match conn.wait_event(Some(left))? {
                Some(Event::EmbedToken { window_id, token }) if window_id == window => break token,
                Some(Event::Resized { window_id, buffer_width, buffer_height, .. }) if window_id == window => {
                    extent = (buffer_width, buffer_height)
                }
                Some(Event::CloseRequested { window_id }) if window_id == window => {
                    return Err(io::ErrorKind::ConnectionAborted.into())
                }
                _ => (),
            }
        };
        if !(1..=MAX_SIDE).contains(&extent.0) || !(1..=MAX_SIDE).contains(&extent.1) {
            return Err(invalid("the compositor gave an impossible window extent"));
        }
        conn.set_read_timeout(Some(WAIT))?;
        Ok((Self { conn, window, frame: (width, height), extent, installed: false, bytes: Vec::new(), copied: std::time::Duration::ZERO, parts: Default::default() }, token))
    }

    fn texture_node(&mut self) -> io::Result<()> {
        // Sizes are at most MAX_SIDE, exact in an f32.
        let (w, h) = (self.extent.0 as f32, self.extent.1 as f32);
        self.conn.scene_node_texture(IMAGE, TextureParams { x: 0.0, y: 0.0, w, h, slot_id: SLOT })
    }

    fn end_frame(&mut self) -> io::Result<()> {
        self.conn.scene_frame_end()?;
        self.conn.window_present(self.window)?;
        // An ordered round trip on the same connection: the compositor has
        // taken the frame before this returns.
        self.conn.display_info()?;
        Ok(())
    }

    /// Take what the compositor has said: a new size is followed, a closed
    /// or refused window ends the display.
    fn events(&mut self) -> io::Result<()> {
        let before = self.extent;
        for _ in 0..EVENTS_A_TURN {
            match self.conn.poll_event()? {
                None => break,
                Some(Event::Resized { window_id, buffer_width, buffer_height, .. }) if window_id == self.window => {
                    if !(1..=MAX_SIDE).contains(&buffer_width) || !(1..=MAX_SIDE).contains(&buffer_height) {
                        return Err(invalid("the compositor gave an impossible window extent"));
                    }
                    self.extent = (buffer_width, buffer_height);
                }
                Some(Event::WindowDestroyed { window_id } | Event::CloseRequested { window_id })
                    if window_id == self.window =>
                {
                    return Err(io::ErrorKind::ConnectionAborted.into())
                }
                Some(Event::BudgetRefused { window_id, .. }) if window_id == self.window => {
                    return Err(invalid("the compositor refused the scene window's resources"))
                }
                _ => (),
            }
        }
        if self.installed && self.extent != before {
            self.conn.scene_frame_begin()?;
            self.texture_node()?;
            self.end_frame()?;
        }
        Ok(())
    }

    /// Show one frame of linear colour, `width * height` pixels by rows.
    pub fn present(&mut self, pixels: &[[f32; 4]]) -> io::Result<()> {
        let mut bytes = std::mem::take(&mut self.bytes);
        let encoded = encode(pixels, &mut bytes);
        self.bytes = bytes;
        encoded?;
        self.show()
    }

    /// Show one frame already encoded as `encode` does it (a device's
    /// `read_shown`): four bytes a pixel, by rows.
    pub fn present_shown(&mut self, shown: &[u8]) -> io::Result<()> {
        let began = std::time::Instant::now();
        self.bytes.clear();
        self.bytes.extend_from_slice(shown);
        self.copied = began.elapsed();
        self.show()
    }

    /// The count of frames handed over in place and the median
    /// microseconds of their copies, their write to the compositor and
    /// the wait for it to have taken the frame.
    pub fn hand_over(&self) -> (usize, [[u64; 3]; 3]) {
        let median = |t: &Vec<u64>| {
            let mut t = t.clone();
            t.sort_unstable();
            // 10th percentile, median, 90th percentile.
            [1, 5, 9].map(|tenths| t.get(t.len() * tenths / 10).copied().unwrap_or(0))
        };
        (self.parts[0].len(), [median(&self.parts[0]), median(&self.parts[1]), median(&self.parts[2])])
    }

    /// Hand `self.bytes` to the compositor as the frame.
    fn show(&mut self) -> io::Result<()> {
        let (w, h) = self.frame;
        if u64::try_from(self.bytes.len()).ok() != Some(u64::from(w) * u64::from(h) * 4) {
            return Err(invalid("a frame is not the display's extent"));
        }
        self.events()?;
        let bytes = std::mem::take(&mut self.bytes);
        let update = self.installed;
        let began = std::time::Instant::now();
        let mut copy = std::mem::take(&mut self.copied);
        let mut written = std::time::Duration::ZERO;
        if update {
            let message = bytes.clone();
            copy += began.elapsed();
            let began = std::time::Instant::now();
            self.conn.scene_frame_begin()?;
            self.conn.slot_update_region(SLOT, 0, 0, w, h, message)?;
            written = began.elapsed();
        } else {
            // The upload waits for its own answer; finish it before the
            // frame that binds and draws the texture.
            let hash = self.conn.upload_blob(&bytes)?;
            self.conn.scene_frame_begin()?;
            self.conn.slot_set_texture(SLOT, hash, w, h, TextureFormat::Rgba8UnormSrgb)?;
            self.texture_node()?;
        }
        self.bytes = bytes;
        let began = std::time::Instant::now();
        self.end_frame()?;
        let waited = began.elapsed();
        // The first frame installs the texture another way and is not one
        // of these.
        if update && self.parts[0].len() < PARTS_KEPT {
            for (kept, took) in self.parts.iter_mut().zip([copy, written, waited]) {
                kept.push(u64::try_from(took.as_micros()).unwrap_or(u64::MAX));
            }
        }
        self.installed = true;
        self.events()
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
    /// not the texture.
    #[test]
    fn frames_go_to_an_embedded_window_as_one_texture_updated_in_place() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, scene_ops, DisplayInfoResponse, EmbedTokenEvent,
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
            loop {
                let m = c.recv_message().unwrap();
                match m.op {
                    OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_WINDOW_PRESENT => (),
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
                        if accepted == 3 {
                            break;
                        }
                    }
                    other => panic!("unexpected op {other:#x}"),
                }
            }
            assert_eq!((sets, regions), (1, 1));
            assert_eq!(rectangles, [[0.0, 0.0, 96.0, 54.0], [0.0, 0.0, 192.0, 108.0]]);
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let (mut display, token) = Display::open(client, W, H, 4).unwrap();
        assert_eq!(token, [9; 16]);
        let pixels = (W * H) as usize;
        display.present(&vec![[1.0, 0.0, 0.0, 1.0]; pixels]).unwrap();
        display.present(&vec![[0.0, 1.0, 0.0, 1.0]; pixels]).unwrap();
        assert!(display.present(&vec![[0.0; 4]; pixels - 1]).is_err(), "a frame of another size is refused");
        done.send(()).unwrap();
        compositor.join().unwrap();
    }
}
