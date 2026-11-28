//! Publish a physical worker's completed pixels into its own embed-only
//! Fresco window. The trusted binder controls placement and ownership.
use fresco_client::{Connection, Event};
use fresco_protocol::{TextureFormat, TextureParams, WindowHints};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const W: u32 = fresco_3d::WIDTH as u32;
const H: u32 = fresco_3d::HEIGHT as u32;
const SLOT: u32 = 1;
const IMAGE: u32 = 1;
const WAIT: Duration = Duration::from_secs(10);

fn invalid(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}

/// Linear scene radiance to display-referred, straight opaque sRGB. The
/// window renderer samples Rgba8UnormSrgb in linear space.
pub(super) fn encode(pixels: &[[f32; 4]]) -> io::Result<Vec<u8>> {
    if pixels.len() != fresco_3d::WIDTH * fresco_3d::HEIGHT {
        return Err(invalid("incorrect physical frame extent"));
    }
    let byte = |v: f32| {
        let c = v.clamp(0., 1.);
        let e = if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1. / 2.4) - 0.055
        };
        (e * 255.).round() as u8
    };
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for &[r, g, b, a] in pixels {
        if a != 1. || ![r, g, b].iter().all(|x| x.is_finite()) {
            return Err(invalid("invalid physical sample"));
        }
        out.extend_from_slice(&[byte(r), byte(g), byte(b), 255]);
    }
    Ok(out)
}

pub(super) struct Viewport {
    conn: Connection,
    id: u32,
    extent: (u32, u32),
    installed: bool,
    ledger: File,
}
impl Viewport {
    pub(super) fn open(
        stream: UnixStream,
        generation: u64,
        mut ledger: File,
    ) -> io::Result<(Self, [u8; 16])> {
        stream.set_read_timeout(Some(WAIT))?;
        stream.set_write_timeout(Some(WAIT))?;
        let mut conn = Connection::wrap(stream)?;
        let id = conn.window_create(
            W,
            H,
            format!("Fresco 3D viewport {generation}"),
            WindowHints {
                embed_pending: true,
                server_decorations: Some(false),
                ..Default::default()
            },
        )?;
        if id == 0 || u16::try_from(id).is_err() {
            return Err(invalid("invalid child window id"));
        }
        let scale = conn.window_scale(id);
        let mut extent = (
            (W as f32 * scale).round() as u32,
            (H as f32 * scale).round() as u32,
        );
        let end = Instant::now() + WAIT;
        let token = loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match conn.wait_event(Some(remaining))? {
                Some(Event::EmbedToken { window_id, token }) if window_id == id => break token,
                Some(Event::Resized {
                    window_id,
                    buffer_width,
                    buffer_height,
                    ..
                }) if window_id == id => extent = (buffer_width, buffer_height),
                Some(Event::CloseRequested { window_id }) if window_id == id => {
                    return Err(io::ErrorKind::ConnectionAborted.into())
                }
                _ => (),
            }
        };
        if !(1..=8192).contains(&extent.0) || !(1..=8192).contains(&extent.1) {
            return Err(invalid("invalid initial child extent"));
        }
        conn.set_read_timeout(Some(WAIT))?;
        writeln!(ledger,"version\twindow\tbuffer_width\tbuffer_height\tlinear_bytes\ttexture_bytes\tfresco_bytes\taccepted_us")?;
        Ok((
            Self {
                conn,
                id,
                extent,
                installed: false,
                ledger,
            },
            token,
        ))
    }

    fn texture_node(&mut self) -> io::Result<()> {
        self.conn.scene_node_texture(
            IMAGE,
            TextureParams {
                x: 0.,
                y: 0.,
                w: self.extent.0 as f32,
                h: self.extent.1 as f32,
                slot_id: SLOT,
            },
        )
    }
    fn end_frame(&mut self) -> io::Result<()> {
        self.conn.scene_frame_end()?;
        self.conn.window_present(self.id)?;
        // Ordered same-connection round trip confirms the receiver consumed
        // the preceding frame. Actual desktop visibility is sampled separately.
        self.conn.display_info()?;
        Ok(())
    }

    /// True when another turn may be needed for events already buffered by
    /// the client, which do not make the compositor descriptor readable.
    fn events(&mut self) -> io::Result<bool> {
        let before = self.extent;
        let mut more = true;
        for _ in 0..128 {
            match self.conn.poll_event()? {
                None => {
                    more = false;
                    break;
                }
                Some(Event::Resized {
                    window_id,
                    buffer_width,
                    buffer_height,
                    ..
                }) if window_id == self.id => {
                    if !(1..=8192).contains(&buffer_width) || !(1..=8192).contains(&buffer_height) {
                        return Err(invalid("invalid viewport extent"));
                    }
                    self.extent = (buffer_width, buffer_height);
                }
                Some(
                    Event::WindowDestroyed { window_id } | Event::CloseRequested { window_id },
                ) if window_id == self.id => return Err(io::ErrorKind::ConnectionAborted.into()),
                Some(Event::BudgetRefused { window_id, .. }) if window_id == self.id => {
                    return Err(invalid("Fresco refused viewport resources"))
                }
                _ => (),
            }
        }
        if self.installed && self.extent != before {
            self.conn.scene_frame_begin()?;
            self.texture_node()?;
            self.end_frame()?;
            // The ordered display_info reply can queue further events.
            more = true;
        }
        Ok(more)
    }

    /// Stay responsive to compositor resize and teardown while the owner is
    /// idle. No surface polling takes place when neither socket has activity.
    pub(super) fn wait_for_app(&mut self, app: RawFd) -> io::Result<()> {
        loop {
            let timeout = if self.events()? { 0 } else { 30_000 };
            let mut fds = [
                libc::pollfd {
                    fd: app,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.conn.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two live borrowed descriptors in a two-element array.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            } else if fds[0].revents != 0 {
                return Ok(());
            }
        }
    }

    pub(super) fn present(&mut self, version: u64, rgba: Vec<u8>) -> io::Result<()> {
        self.events()?;
        let start = Instant::now();
        let before = self.conn.encoded_bytes();
        let bytes = rgba.len();
        if self.installed {
            self.conn.scene_frame_begin()?;
            self.conn.slot_update_region(SLOT, 0, 0, W, H, rgba)?;
        } else {
            // CAS upload waits for its own ACK; finish it before corking the
            // scene, then bind and draw the first texture in a single frame.
            let hash = self.conn.upload_blob(&rgba)?;
            self.conn.scene_frame_begin()?;
            self.conn
                .slot_set_texture(SLOT, hash, W, H, TextureFormat::Rgba8UnormSrgb)?;
            self.texture_node()?;
        }
        self.end_frame()?;
        self.installed = true;
        let sent = self.conn.encoded_bytes() - before;
        let elapsed = start.elapsed().as_micros();
        self.events()?;
        writeln!(
            self.ledger,
            "{version}\t{}\t{}\t{}\t{}\t{bytes}\t{sent}\t{elapsed}",
            self.id,
            self.extent.0,
            self.extent.1,
            bytes * 4
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_app_observes_close_queued_after_event_batch() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, encode as wire, DisplayInfoResponse, WindowCloseRequestedEvent,
        };
        let (client, server) = UnixStream::pair().unwrap();
        let mut sender = aqueduct::Connection::wrap(server).unwrap();
        sender.cork();
        // display_info consumes all these events into the client queue before
        // returning its response. The compositor socket is then open and idle.
        for id in std::iter::repeat_n(22, 129).chain(std::iter::once(19)) {
            sender
                .send_message(
                    CLASS_DISPLAY,
                    EV_WINDOW_CLOSE_REQUESTED,
                    flag::ASYNC_EVENT,
                    &wire(&WindowCloseRequestedEvent { window_id: id }).unwrap(),
                )
                .unwrap();
        }
        sender
            .send_message(
                CLASS_DISPLAY,
                OP_DISPLAY_INFO,
                flag::IS_RESPONSE,
                &wire(&DisplayInfoResponse {
                    width: 800,
                    height: 600,
                    reserved_top: 24,
                    refresh_mhz: 60000,
                    scale_milli: 1000,
                })
                .unwrap(),
            )
            .unwrap();
        sender.uncork().unwrap();
        let mut conn = Connection::wrap(client).unwrap();
        conn.display_info().unwrap();
        let mut viewport = Viewport {
            conn,
            id: 19,
            extent: (W, H),
            installed: false,
            ledger: File::options().write(true).open("/dev/null").unwrap(),
        };
        let (app, idle) = UnixStream::pair().unwrap();
        let (done, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done.send(viewport.wait_for_app(app.as_raw_fd())).unwrap();
        });
        let close = result.recv_timeout(Duration::from_secs(2));
        drop(idle);
        worker.join().unwrap();
        assert_eq!(
            close.unwrap().unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn viewport_uploads_to_its_child_and_reuses_texture_on_resize() {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, scene_ops, DisplayInfoResponse, EmbedTokenEvent,
            SceneNodeSetPayload, SlotKind, SlotSetPayload, SlotUpdateRegionPayload,
            WindowCreatePayload, WindowCreateReply, WindowPresentPayload, WindowResizedEvent,
        };
        use std::sync::mpsc;
        let (client, server) = UnixStream::pair().unwrap();
        let (done, hold) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            let create = c.recv_message().unwrap();
            assert_eq!(create.op, OP_WINDOW_CREATE);
            let req: WindowCreatePayload = decode(&create.payload).unwrap();
            assert!(req.hints.embed_pending);
            assert_eq!((req.width, req.height), (W, H));
            let id = 19;
            c.send_message(
                CLASS_DISPLAY,
                OP_WINDOW_CREATE,
                flag::IS_RESPONSE,
                &wire(&WindowCreateReply {
                    window_id: id,
                    scale_milli: 1000,
                })
                .unwrap(),
            )
            .unwrap();
            c.send_message(
                CLASS_DISPLAY,
                EV_WINDOW_EMBED_TOKEN,
                flag::ASYNC_EVENT,
                &wire(&EmbedTokenEvent {
                    window_id: id,
                    token: [7; 16],
                })
                .unwrap(),
            )
            .unwrap();
            let mut rectangles = Vec::new();
            let mut accepted = 0;
            let mut new_slots = 0;
            let mut regions = 0;
            loop {
                let m = c.recv_message().unwrap();
                match m.op {
                    OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END => assert_eq!(u32::from(m.flags), id),
                    OP_SLOT_SET => {
                        assert_eq!(u32::from(m.flags), id);
                        new_slots += 1;
                        let slot: SlotSetPayload = decode(&m.payload).unwrap();
                        let SlotKind::Texture(desc) = slot.kind;
                        assert!(matches!(desc.format, TextureFormat::Rgba8UnormSrgb));
                        assert_eq!((desc.width, desc.height), (W, H));
                        assert_eq!(c.cache_get(&slot.hash).unwrap(), vec![11; 19200]);
                    }
                    OP_SLOT_UPDATE_REGION => {
                        assert_eq!(u32::from(m.flags), id);
                        regions += 1;
                        let r: SlotUpdateRegionPayload = decode(&m.payload).unwrap();
                        assert_eq!(
                            (r.slot_id, r.dst_x, r.dst_y, r.width, r.height),
                            (SLOT, 0, 0, W, H)
                        );
                        assert_eq!(r.bytes, vec![21; 19200]);
                    }
                    OP_SCENE_NODE_SET => {
                        assert_eq!(u32::from(m.flags), id);
                        let n: SceneNodeSetPayload = decode(&m.payload).unwrap();
                        assert_eq!(n.op_id, scene_ops::ATRIUM_CORE_TEXTURE);
                        let p: TextureParams = decode(&n.params).unwrap();
                        assert_eq!(p.slot_id, SLOT);
                        rectangles.push([p.x, p.y, p.w, p.h]);
                    }
                    OP_WINDOW_PRESENT => assert_eq!(
                        decode::<WindowPresentPayload>(&m.payload)
                            .unwrap()
                            .window_id,
                        id
                    ),
                    OP_DISPLAY_INFO => {
                        accepted += 1;
                        if accepted == 1 {
                            // Server pushes the new buffer size before the ordered reply.
                            c.send_message(
                                CLASS_DISPLAY,
                                EV_WINDOW_RESIZED,
                                flag::ASYNC_EVENT,
                                &wire(&WindowResizedEvent {
                                    window_id: id,
                                    width: 66.,
                                    height: 40.,
                                    scale_milli: 1000,
                                    buffer_width: 66,
                                    buffer_height: 40,
                                })
                                .unwrap(),
                            )
                            .unwrap();
                        }
                        c.send_message(
                            CLASS_DISPLAY,
                            OP_DISPLAY_INFO,
                            flag::IS_RESPONSE,
                            &wire(&DisplayInfoResponse {
                                width: 800,
                                height: 600,
                                reserved_top: 24,
                                refresh_mhz: 60000,
                                scale_milli: 1000,
                            })
                            .unwrap(),
                        )
                        .unwrap();
                        if accepted == 3 {
                            break;
                        }
                    }
                    other => panic!("unexpected viewport op {other:#x}"),
                }
            }
            assert_eq!((new_slots, regions), (1, 1));
            assert_eq!(rectangles, [[0., 0., 80., 60.], [0., 0., 66., 40.]]);
            hold.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let ledger = File::options().write(true).open("/dev/null").unwrap();
        let (mut viewport, token) = Viewport::open(client, 2, ledger).unwrap();
        assert_eq!(token, [7; 16]);
        viewport.present(1, vec![11; 19200]).unwrap();
        viewport.present(2, vec![21; 19200]).unwrap();
        done.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn opaque_display_texture_has_srgb_rgb_order() {
        let mut frame = vec![[0.5, 0.0031308, 2., 1.]; (W * H) as usize];
        let out = encode(&frame).unwrap();
        assert_eq!(out.len(), 19200);
        assert!(out.chunks_exact(4).all(|p| p == [188, 10, 255, 255]));
        frame[0][1] = f32::NAN;
        assert!(encode(&frame).is_err());
    }
}
