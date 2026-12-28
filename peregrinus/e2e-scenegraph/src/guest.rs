//! Opaque-box FEN1 v2 wire guest driver, `FrescoBridge` harness utilities,
//! scene invariant assertions, and dual-track `PeregrinusManifest` helpers.

use std::collections::HashSet;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fresco_client::Connection as FrescoConn;
use fresco_protocol::FillPaint as FrescoFillPaint;
use peregrinus_bridge::{
    BridgeError, ForumMenuClient, FrescoBridge, FrescoBridgeConfig, SliceGuestMemory,
};
use peregrinus_manifest::{ManifestError, PeregrinusManifest};
use peregrinus_wire::{
    FrameBegin, GlyphInstance as WireGlyphInstance, GuestMessage, HostMessage, PixelFormat,
    SceneOp, WindowHeader, WireError, COLOR_ATLAS_SLOT_XOR, FEATURE_APPEARANCE, FEATURE_APP_MENU,
    FEATURE_GLYPH_RUN, FEATURE_POPUPS, FEATURE_SCENE_V2, FEATURE_TEXTURE_PERSP, GLYPH_COLOR_FLAG,
};
use sha2::{Digest, Sha256};

use crate::mock_frescod::{DecodedFrescoOp, MockFrescod, MockFrescodConfig, RecordedFrescoOp};
use crate::tokens::{approx_rgba, is_forbidden_win_blue_f32, token};

/// All four FEN1 v2 feature bits combined (`0x78`).
pub const ALL_V2_FEATURES: u32 =
    FEATURE_SCENE_V2 | FEATURE_APPEARANCE | FEATURE_APP_MENU | FEATURE_POPUPS;

/// Part 3 FEN1 feature bits (`FEATURE_TEXTURE_PERSP | FEATURE_GLYPH_RUN`, `0x180`).
pub const PART3_FEATURES: u32 = FEATURE_TEXTURE_PERSP | FEATURE_GLYPH_RUN;

/// All FEN1 v2 + Part 3 feature bits combined (`0x1F8`).
pub const ALL_V2_PART3_FEATURES: u32 = ALL_V2_FEATURES | PART3_FEATURES;

/// Construct a [`FrescoBridgeConfig`] using struct update syntax so any future
/// defaulted fields added by Wave 1 never break compilation.
pub fn bridge_config(title: &str) -> FrescoBridgeConfig {
    FrescoBridgeConfig {
        title: title.to_string(),
        ..FrescoBridgeConfig::default()
    }
}

/// Spawn a [`MockFrescod`] and construct a [`FrescoBridge`] wired to it.
pub fn spawn_bridge(
    title: &str,
    frescod_cfg: MockFrescodConfig,
) -> io::Result<(MockFrescod, FrescoBridge)> {
    let (mock, conn) = MockFrescod::spawn(frescod_cfg)?;
    let bridge = FrescoBridge::new(conn, bridge_config(title));
    Ok((mock, bridge))
}

/// Spawn a [`MockFrescod`] and a [`FrescoBridge`] with an attached [`ForumMenuClient`].
pub fn spawn_bridge_with_forum_menu(
    title: &str,
    frescod_cfg: MockFrescodConfig,
    forum_menu: ForumMenuClient,
) -> io::Result<(MockFrescod, FrescoBridge)> {
    let (mock, conn) = MockFrescod::spawn(frescod_cfg)?;
    let bridge = FrescoBridge::new(conn, bridge_config(title)).with_forum_menu(forum_menu);
    Ok((mock, bridge))
}

/// Decode all [`HostMessage`] frames present in a byte slice.
pub fn decode_host_messages(bytes: &[u8]) -> Result<Vec<HostMessage>, WireError> {
    let mut cur = Cursor::new(bytes);
    let mut out = Vec::new();
    while let Some(msg) = HostMessage::read_from(&mut cur)? {
        out.push(msg);
    }
    Ok(out)
}

/// Send one complete FEN1 frame (`BEGIN` -> optional blobs -> `OP`s -> `END`)
/// directly through [`FrescoBridge::handle_guest_message`].
#[allow(clippy::too_many_arguments)]
pub fn send_frame_step(
    bridge: &mut FrescoBridge,
    window: u32,
    epoch: u64,
    version: u64,
    width: u32,
    height: u32,
    features: u32,
    blobs: &[Vec<u8>],
    ops: &[SceneOp],
    out: &mut Vec<u8>,
) -> Result<(), BridgeError> {
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let now = Instant::now();
    bridge.handle_guest_message(
        GuestMessage::Begin(FrameBegin {
            window,
            epoch,
            base: version.saturating_sub(1),
            version,
            width,
            height,
            features,
        }),
        &mem,
        Some(out),
        now,
    )?;
    for blob in blobs {
        bridge.handle_guest_message(GuestMessage::Blob(blob.clone()), &mem, Some(out), now)?;
    }
    for op in ops {
        let rec = op.to_op_record()?;
        bridge.handle_guest_message(GuestMessage::Op(rec), &mem, Some(out), now)?;
    }
    bridge.handle_guest_message(GuestMessage::End { version }, &mem, Some(out), now)?;
    Ok(())
}

/// Build a solid RGBA8 pixel buffer + matching `SlotSetBlob` op for `slot_id`.
pub fn make_solid_slot_blob(
    slot_id: u32,
    tex_w: u32,
    tex_h: u32,
    rgba: [u8; 4],
) -> (Vec<u8>, SceneOp) {
    let pixels = (tex_w as usize) * (tex_h as usize);
    let mut blob = Vec::with_capacity(pixels * 4);
    for _ in 0..pixels {
        blob.extend_from_slice(&rgba);
    }
    let sha256: [u8; 32] = Sha256::digest(&blob).into();
    let op = SceneOp::SlotSetBlob {
        slot_id,
        sha256,
        width: tex_w,
        height: tex_h,
        format: PixelFormat::Rgba8,
    };
    (blob, op)
}

/// Build an R8 (1 B/px) glyph atlas blob with uniform `coverage` and matching `SlotSetBlob`.
pub fn make_r8_atlas_blob(
    slot_id: u32,
    atlas_w: u32,
    atlas_h: u32,
    coverage: u8,
) -> (Vec<u8>, SceneOp) {
    let len = (atlas_w as usize) * (atlas_h as usize);
    make_r8_atlas_blob_bytes(slot_id, atlas_w, atlas_h, vec![coverage; len])
}

/// Build an R8 (1 B/px) glyph atlas `SlotSetBlob` from explicit pixel bytes.
pub fn make_r8_atlas_blob_bytes(
    slot_id: u32,
    atlas_w: u32,
    atlas_h: u32,
    pixels: Vec<u8>,
) -> (Vec<u8>, SceneOp) {
    let sha256: [u8; 32] = Sha256::digest(&pixels).into();
    let op = SceneOp::SlotSetBlob {
        slot_id,
        sha256,
        width: atlas_w,
        height: atlas_h,
        format: PixelFormat::R8,
    };
    (pixels, op)
}

/// Build the paired RGBA8 colour-emoji twin slot (`r8_slot_id ^ COLOR_ATLAS_SLOT_XOR`,
/// dimensions `(r8_w / 2, r8_h / 2)`) for an R8 glyph atlas.
/// Returns `(color_guest_slot_id, blob_bytes, SlotSetBlob)`.
pub fn make_paired_color_atlas_blob(
    r8_slot_id: u32,
    r8_w: u32,
    r8_h: u32,
    rgba: [u8; 4],
) -> (u32, Vec<u8>, SceneOp) {
    let color_slot_id = r8_slot_id ^ COLOR_ATLAS_SLOT_XOR;
    let (blob, op) = make_solid_slot_blob(color_slot_id, r8_w / 2, r8_h / 2, rgba);
    (color_slot_id, blob, op)
}

/// Build an incremental `SlotUpdateRegion` op for an R8 (1 B/px) atlas slot.
pub fn make_r8_slot_update_region(
    slot_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
) -> SceneOp {
    SceneOp::SlotUpdateRegion {
        slot_id,
        x,
        y,
        width,
        height,
        format: PixelFormat::R8,
        pixels,
    }
}

/// Build an incremental `SlotUpdateRegion` op for an RGBA8 (4 B/px) atlas slot.
pub fn make_rgba8_slot_update_region(
    slot_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
) -> SceneOp {
    SceneOp::SlotUpdateRegion {
        slot_id,
        x,
        y,
        width,
        height,
        format: PixelFormat::Rgba8,
        pixels,
    }
}

/// Build a monochrome [`WireGlyphInstance`] (`GLYPH_COLOR_FLAG` clear).
#[allow(clippy::too_many_arguments)]
pub fn make_mono_glyph(
    dx: f32,
    dy: f32,
    atlas_u: u32,
    atlas_v: u32,
    atlas_w: u32,
    atlas_h: u32,
    bearing_x: f32,
    bearing_y: f32,
) -> WireGlyphInstance {
    WireGlyphInstance {
        dx,
        dy,
        atlas_u,
        atlas_v,
        atlas_w,
        atlas_h,
        bearing_x,
        bearing_y,
    }
}

/// Build a colour-emoji [`WireGlyphInstance`] with `GLYPH_COLOR_FLAG` (`0x8000_0000`) set on `atlas_u`.
#[allow(clippy::too_many_arguments)]
pub fn make_color_emoji_glyph(
    dx: f32,
    dy: f32,
    atlas_u: u32,
    atlas_v: u32,
    atlas_w: u32,
    atlas_h: u32,
    bearing_x: f32,
    bearing_y: f32,
) -> WireGlyphInstance {
    WireGlyphInstance {
        dx,
        dy,
        atlas_u: atlas_u | GLYPH_COLOR_FLAG,
        atlas_v,
        atlas_w,
        atlas_h,
        bearing_x,
        bearing_y,
    }
}

/// Build a `SceneOp::NodeSetGlyphRun` (`0x001B`).
#[allow(clippy::too_many_arguments)]
pub fn make_glyph_run_op(
    node_id: u32,
    x: f32,
    y: f32,
    atlas_slot_id: u32,
    atlas_width: u32,
    atlas_height: u32,
    rgba: [u8; 4],
    glyphs: Vec<WireGlyphInstance>,
) -> SceneOp {
    SceneOp::NodeSetGlyphRun {
        node_id,
        x,
        y,
        atlas_slot_id,
        atlas_width,
        atlas_height,
        rgba,
        glyphs,
    }
}

/// Build an axis-aligned 3x3 homography mapping `[0, 1]^2` to `[x, x + w] x [y, y + h]`.
pub const fn persp_rect_homography(x: f32, y: f32, w: f32, h: f32) -> [f32; 9] {
    [w, 0.0, x, 0.0, h, y, 0.0, 0.0, 1.0]
}

/// Build a CSS `perspective(d) rotateY(deg)` 3x3 forward homography for a quad of size
/// `(qw, qh)` centred at `(cx, cy)`.
pub fn persp_rotate_y(cx: f32, cy: f32, qw: f32, qh: f32, d: f32, deg: f32) -> [f32; 9] {
    let (s, c) = deg.to_radians().sin_cos();
    let h6 = (qw * s) / d;
    let h8 = 1.0 - 0.5 * h6;
    [
        qw * c + cx * h6,
        0.0,
        -0.5 * qw * c + cx * h8,
        cy * h6,
        qh,
        -0.5 * qh + cy * h8,
        h6,
        0.0,
        h8,
    ]
}

/// Build a `SceneOp::NodeSetTexturePersp` (`0x001C`).
pub fn make_texture_persp_op(
    node_id: u32,
    slot_id: u32,
    homography: [f32; 9],
    uv_rect: [f32; 4],
    opacity: f32,
    clip: Option<[f32; 4]>,
) -> SceneOp {
    SceneOp::NodeSetTexturePersp {
        node_id,
        slot_id,
        homography,
        uv_rect,
        opacity,
        clip,
    }
}

/// Hard upper lifetime bound for a [`StreamBridgeSession`] background thread so
/// a leaked session can never spin indefinitely.
const SESSION_MAX_LIFETIME: Duration = Duration::from_secs(60);

/// Full duplex `UnixStream::pair()` FEN1 v2 session driving [`FrescoBridge`]
/// on a background thread: reads `WindowHeader`, pushes initial `TAG_APPEARANCE`
/// (`0x84`) per `peregrinus.md` §12.6, and pumps async Fresco / Forum status
/// events on a bounded 10 ms idle-polling loop alongside guest messages.
pub struct StreamBridgeSession {
    pub guest: UnixStream,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<Result<u64, BridgeError>>>,
}

impl StreamBridgeSession {
    /// Start the FEN1 v2 bridge loop on a background thread and send the
    /// FEN1 [`WindowHeader`] from the guest side.
    pub fn start(
        mut bridge: FrescoBridge,
        window: u32,
        epoch: u64,
    ) -> io::Result<Self> {
        let (mut guest, host) = UnixStream::pair()?;
        guest.set_read_timeout(Some(Duration::from_millis(50)))?;
        guest.set_write_timeout(Some(Duration::from_secs(5)))?;
        host.set_read_timeout(Some(Duration::from_secs(5)))?;
        host.set_write_timeout(Some(Duration::from_secs(5)))?;

        let mut host_r = host.try_clone()?;
        let mut host_w = host;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);

        let handle = thread::Builder::new()
            .name("e2e-fen1-bridge".to_string())
            .spawn(move || -> Result<u64, BridgeError> {
                let mem = SliceGuestMemory { bytes: Vec::new() };

                // 1. Read the initial FEN1 WindowHeader (5 s read timeout).
                host_r
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;
                let _hdr = WindowHeader::read_from(&mut host_r)?;

                // 2. Push initial TAG_APPEARANCE (`0x84`) carrying `host_features`
                //    immediately on connect (`peregrinus.md` §12.6).
                bridge.push_initial_appearance(&mut host_w)?;
                host_w
                    .flush()
                    .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;

                // 3. Bounded 10 ms idle-polling loop: pump async Fresco/Forum events
                //    every tick and probe 1 byte from the guest without losing framing.
                let session_deadline = Instant::now() + SESSION_MAX_LIFETIME;
                let mut records = 0u64;
                let mut open_windows: HashSet<u32> = HashSet::new();

                while !shutdown_bg.load(Ordering::Relaxed) && Instant::now() < session_deadline {
                    bridge.poll_fresco_events(&mut host_w, Instant::now())?;
                    host_w
                        .flush()
                        .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;

                    host_r
                        .set_read_timeout(Some(Duration::from_millis(10)))
                        .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;
                    let mut first_byte = [0u8; 1];
                    match host_r.read(&mut first_byte) {
                        Ok(0) => break,
                        Ok(_) => {
                            host_r
                                .set_read_timeout(Some(Duration::from_secs(5)))
                                .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;
                            let mut chained = Cursor::new(first_byte).chain(&mut host_r);
                            let Some(msg) = GuestMessage::read_from(&mut chained)? else {
                                break;
                            };
                            records += 1;
                            let is_close = matches!(msg, GuestMessage::WindowClose { .. });
                            match &msg {
                                GuestMessage::Begin(b) => {
                                    open_windows.insert(b.window);
                                }
                                GuestMessage::PopupOpen(po) => {
                                    open_windows.insert(po.popup_id);
                                }
                                _ => {}
                            }
                            bridge.handle_guest_message(
                                msg,
                                &mem,
                                Some(&mut host_w),
                                Instant::now(),
                            )?;
                            bridge.poll_fresco_events(&mut host_w, Instant::now())?;
                            host_w
                                .flush()
                                .map_err(|e| BridgeError::Wire(WireError::Io(e)))?;
                            if is_close {
                                open_windows.retain(|&w| bridge.fresco_window_id(w).is_some());
                                if open_windows.is_empty() {
                                    break;
                                }
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(BridgeError::Wire(WireError::Io(e))),
                    }
                }
                Ok(records)
            })?;

        WindowHeader { window, epoch }
            .write_to(&mut guest)
            .map_err(|e| io::Error::other(e.to_string()))?;

        Ok(Self {
            guest,
            shutdown,
            handle: Some(handle),
        })
    }

    /// Write a [`GuestMessage`] to the bridge socket.
    pub fn send(&mut self, msg: &GuestMessage) -> Result<(), WireError> {
        msg.write_to(&mut self.guest)
    }

    /// Write a complete FEN1 frame (`Begin`, blobs, `Op`s, `End`) to the bridge socket.
    pub fn send_frame(
        &mut self,
        begin: FrameBegin,
        blobs: &[Vec<u8>],
        ops: &[SceneOp],
    ) -> Result<(), WireError> {
        let version = begin.version;
        self.send(&GuestMessage::Begin(begin))?;
        for blob in blobs {
            self.send(&GuestMessage::Blob(blob.clone()))?;
        }
        for op in ops {
            self.send(&GuestMessage::Op(op.to_op_record()?))?;
        }
        self.send(&GuestMessage::End { version })
    }

    /// Bounded read of [`HostMessage`] frames until `predicate` returns true or `timeout` expires.
    pub fn read_until<F>(&mut self, timeout: Duration, mut predicate: F) -> Vec<HostMessage>
    where
        F: FnMut(&[HostMessage]) -> bool,
    {
        let mut msgs = Vec::new();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate(&msgs) {
                break;
            }
            match HostMessage::read_from(&mut self.guest) {
                Ok(Some(m)) => {
                    msgs.push(m);
                    if predicate(&msgs) {
                        break;
                    }
                }
                Ok(None) => break,
                Err(WireError::Io(ref e))
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.kind() == io::ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        msgs
    }

    /// Close the guest write half and join the bridge thread cleanly.
    ///
    /// Invariant: half-close only the guest->host write direction (`Shutdown::Write`) so
    /// `host_r` sees clean EOF while any in-flight host->guest `Ack` / `Appearance` flush
    /// completes without `BrokenPipe` (`EPIPE`) before `h.join()` returns and `self.guest` drops.
    pub fn finish(mut self) -> Result<u64, BridgeError> {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.guest.shutdown(std::net::Shutdown::Write);
        if let Some(h) = self.handle.take() {
            match h.join() {
                Ok(res) => res,
                Err(_) => Err(BridgeError::Invalid("bridge thread panicked")),
            }
        } else {
            Ok(0)
        }
    }
}

impl Drop for StreamBridgeSession {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.guest.shutdown(std::net::Shutdown::Write);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Count how many distinct `ATRIUM_CORE_RECT` nodes in `ops` carry Atrium's
/// `accent_fill` (`#9E6628` linearized) fill color.
pub fn count_accent_fill_ctas(ops: &[RecordedFrescoOp]) -> usize {
    let accent = token("accent_fill").light_linear();
    ops.iter()
        .filter(|op| match &op.decoded {
            DecodedFrescoOp::SceneNodeRect { params, .. } => {
                approx_rgba([params.r, params.g, params.b, params.a], accent, 2e-3)
            }
            _ => false,
        })
        .count()
}

/// Assert that zero recorded Fresco ops contain forbidden Windows `#0078D7` tech-blue.
pub fn assert_zero_forbidden_win_blue(ops: &[RecordedFrescoOp]) {
    for op in ops {
        match &op.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params } => {
                let c = [params.r, params.g, params.b, params.a];
                assert!(
                    !is_forbidden_win_blue_f32(c),
                    "node {node_id} emitted forbidden Windows #0078D7 tech-blue: {c:?}"
                );
            }
            DecodedFrescoOp::SceneNodeFill { node_id, params } => match &params.paint {
                FrescoFillPaint::Solid { r, g, b, a } => {
                    let c = [*r, *g, *b, *a];
                    assert!(
                        !is_forbidden_win_blue_f32(c),
                        "fill node {node_id} emitted forbidden Windows #0078D7 tech-blue: {c:?}"
                    );
                }
                FrescoFillPaint::Linear { stops, .. } | FrescoFillPaint::Radial { stops, .. } => {
                    for s in stops {
                        let c = [s.r, s.g, s.b, s.a];
                        assert!(
                            !is_forbidden_win_blue_f32(c),
                            "gradient node {node_id} emitted forbidden Windows #0078D7: {c:?}"
                        );
                    }
                }
            },
            DecodedFrescoOp::TextRunInstall(tr) => {
                let c = [tr.r, tr.g, tr.b, tr.a];
                assert!(
                    !is_forbidden_win_blue_f32(c),
                    "text run {} emitted forbidden Windows #0078D7 tech-blue: {c:?}",
                    tr.node_id
                );
            }
            DecodedFrescoOp::SceneNodeGlyphRun { node_id, params } => {
                let c = [params.r, params.g, params.b, params.a];
                assert!(
                    !is_forbidden_win_blue_f32(c),
                    "glyph run node {node_id} emitted forbidden Windows #0078D7 tech-blue: {c:?}"
                );
            }
            _ => {}
        }
    }
}

/// Minimal valid `peregrinus.toml` string with optional extra top-level lines.
pub fn base_manifest_toml(extra_top_level: &str) -> String {
    format!(
        "schema = 1\n\
         target = \"windows-x86_64\"\n\
         mode = \"gui\"\n\
         entrypoint = \"app/7zFM.exe\"\n\
         {extra_top_level}\n"
    )
}

/// Dual-track opaque-box parser for `peregrinus.toml` `appearance` policy.
///
/// Uses `PeregrinusManifest::parse` + `serde_json::to_value` so this crate
/// compiles cleanly on M0 (before Wave 1 M2 adds `AppearancePolicy`) and
/// asserts the exact serialized `"follow-system"` / `"light-only"` value.
pub fn parse_manifest_appearance(toml_str: &str) -> Result<Option<String>, ManifestError> {
    let manifest = PeregrinusManifest::parse(toml_str)?;
    let val = serde_json::to_value(&manifest)
        .expect("PeregrinusManifest Serialize should always succeed");
    Ok(val
        .get("appearance")
        .and_then(|v| v.as_str())
        .map(ToString::to_string))
}

/// Create a fresh [`FrescoConn`] paired with a [`MockFrescod`] using default config.
pub fn spawn_default_frescod() -> io::Result<(MockFrescod, FrescoConn)> {
    MockFrescod::spawn(MockFrescodConfig::default())
}
