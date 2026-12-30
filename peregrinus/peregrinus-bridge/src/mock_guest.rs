//! Mock foreign guest speaking real `FEN1` over a Unix `socketpair` and
//! supporting headless `mode = "cli"` execution for Track A validation.

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fresco_client::Connection as FrescoConn;
use peregrinus_input::hid_to_win;
use peregrinus_manifest::PeregrinusManifest;
use peregrinus_wire::{
    appearance_scheme, focus_cause, popup_align, popup_side, Ack, Appearance, FillPaint, FontOpen,
    FontReply, FrameBegin, GlyphInstance, GuestMessage, GuestSgSeg, HostMessage, InputEvent,
    OpRecord, PixelFormat, PopupEvent, PopupOpen, PopupPlace, SceneOp, ShmSurfaceDesc, TextMeasure,
    TextMeasureReply, WindowHeader, FEATURE_APPEARANCE, FEATURE_POPUPS, FEATURE_SCENE_V2,
    FEATURE_SHM_SURFACE,
};
use sha2::{Digest, Sha256};

use crate::cli::CliGuestBackend;
use crate::error::BridgeError;
use crate::fresco::{ClipboardOutcome, FrescoBridge, FrescoBridgeConfig, SliceGuestMemory};
use crate::tabula::TabulaClient;

/// Per-wait wall-clock ceiling for mock guest wire exchanges.
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-wait message count cap so a misbehaving peer cannot spin a wait loop.
const MAX_WAIT_MESSAGES: usize = 64;
/// Upper bound on optional headless showcase hold delay (`PEREGRINUS_MOCK_HOLD_MS`).
const MAX_SHOWCASE_HOLD_MS: u64 = 2_000;
/// Upper bound on peer-reported `TextMeasureReply.width_px` so absurdly large
/// finite values are rejected at reply receipt before frame encoding (leaves
/// headroom for textbox inset `36.0` within `peregrinus-wire`'s `32_768.0` cap).
const MAX_TEXT_MEASURE_WIDTH_PX: f32 = 32_000.0;

/// Feature flags advertised by the Scene v2 UI mock guest.
pub const SCENEGRAPH_UI_FEATURES: u32 = FEATURE_SCENE_V2 | FEATURE_APPEARANCE | FEATURE_POPUPS;

/// Primary top-level guest window ID used by the Scenegraph UI mock guest.
pub const SCENEGRAPH_UI_MAIN_WINDOW: u32 = 1;
/// Anchored popup menu guest window ID used by Scene 5.
pub const SCENEGRAPH_UI_POPUP_WINDOW: u32 = 100;

/// Canonical Atrium Light and Dark semantic sRGB RGBA8 tokens mirroring
/// `pergola/src/theme/tokens.rs` and `docs/design/atrium-visual-language.md` §4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtriumSrgbTokens {
    pub bg_window: [u8; 4],
    pub bg_canvas: [u8; 4],
    pub bg_surface: [u8; 4],
    pub bg_elevated: [u8; 4],
    pub border_default: [u8; 4],
    pub border_strong: [u8; 4],
    pub border_control: [u8; 4],
    pub text_primary: [u8; 4],
    pub text_secondary: [u8; 4],
    pub text_on_accent: [u8; 4],
    pub accent_fg: [u8; 4],
    pub accent_fill: [u8; 4],
    pub accent_bg: [u8; 4],
    pub focus_ring: [u8; 4],
    pub selection_bg: [u8; 4],
    pub selection_idle: [u8; 4],
    pub danger_fill: [u8; 4],
}

impl AtriumSrgbTokens {
    /// Canonical Atrium Light sRGB RGBA8 token values (`Semantic::LIGHT`).
    pub const LIGHT: Self = Self {
        bg_window: [10, 128, 140, 255],      // #0A808C deep_teal
        bg_canvas: [250, 251, 252, 255],     // #FAFBFC neutral_50
        bg_surface: [242, 244, 246, 255],    // #F2F4F6 neutral_100
        bg_elevated: [255, 255, 255, 255],   // #FFFFFF neutral_0
        border_default: [228, 232, 236, 255], // #E4E8EC neutral_200
        border_strong: [207, 213, 218, 255], // #CFD5DA neutral_300
        border_control: [124, 133, 142, 255], // #7C858E neutral_500
        text_primary: [24, 28, 32, 255],     // #181C20 neutral_900
        text_secondary: [90, 99, 108, 255],  // #5A636C neutral_600
        text_on_accent: [250, 251, 252, 255], // #FAFBFC neutral_50
        accent_fg: [123, 79, 30, 255],       // #7B4F1E accent_600
        accent_fill: [158, 102, 40, 255],    // #9E6628 accent_500
        accent_bg: [244, 222, 192, 255],     // #F4DEC0 accent_100
        focus_ring: [189, 127, 58, 255],     // #BD7F3A accent_400
        selection_bg: [244, 222, 192, 255],  // #F4DEC0 accent_100
        selection_idle: [228, 232, 236, 255], // #E4E8EC neutral_200
        danger_fill: [178, 58, 58, 255],     // #B23A3A danger_500
    };

    /// Canonical Atrium Dark sRGB RGBA8 token values (`Semantic::DARK`).
    pub const DARK: Self = Self {
        bg_window: [14, 17, 20, 255],        // #0E1114 neutral_950
        bg_canvas: [18, 22, 26, 255],        // #12161A neutral_925
        bg_surface: [24, 28, 32, 255],       // #181C20 neutral_900
        bg_elevated: [34, 40, 46, 255],      // #22282E neutral_850
        border_default: [42, 49, 55, 255],   // #2A3137 neutral_800
        border_strong: [63, 72, 79, 255],    // #3F484F neutral_700
        border_control: [124, 133, 142, 255], // #7C858E neutral_500
        text_primary: [250, 251, 252, 255],  // #FAFBFC neutral_50
        text_secondary: [168, 176, 184, 255], // #A8B0B8 neutral_400
        text_on_accent: [250, 251, 252, 255], // #FAFBFC neutral_50
        accent_fg: [214, 158, 92, 255],      // #D69E5C accent_300
        accent_fill: [158, 102, 40, 255],    // #9E6628 accent_500
        accent_bg: [74, 50, 18, 255],        // #4A3212 accent_700
        focus_ring: [214, 158, 92, 255],     // #D69E5C accent_300
        selection_bg: [74, 50, 18, 255],     // #4A3212 accent_700
        selection_idle: [42, 49, 55, 255],   // #2A3137 neutral_800
        danger_fill: [178, 58, 58, 255],     // #B23A3A danger_500
    };

    /// Resolve tokens for a wire `appearance_scheme` value (unknown schemes
    /// fall back to Light).
    pub const fn for_scheme(scheme: u32) -> Self {
        if scheme == appearance_scheme::DARK {
            Self::DARK
        } else {
            Self::LIGHT
        }
    }
}

/// Fallible builder for a single `FEN1` v2 scenegraph frame (`Begin..End`).
#[derive(Debug, Clone)]
pub struct ScenegraphUiFrame {
    begin: FrameBegin,
    blobs: Vec<Vec<u8>>,
    ops: Vec<SceneOp>,
}

impl ScenegraphUiFrame {
    /// Start a new `FEN1` v2 frame for `window` at `(epoch, base, version)`.
    pub fn new(
        window: u32,
        epoch: u64,
        base: u64,
        version: u64,
        width: u32,
        height: u32,
        features: u32,
    ) -> Self {
        Self {
            begin: FrameBegin {
                window,
                epoch,
                base,
                version,
                width,
                height,
                features,
            },
            blobs: Vec::new(),
            ops: Vec::new(),
        }
    }

    /// Define a `GROUP` node (`0x0015 NODE_SET_GROUP`).
    #[allow(clippy::too_many_arguments)]
    pub fn group(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        transform: [f32; 6],
        clip: Option<[f32; 4]>,
        opacity: f32,
        flags: u32,
    ) {
        self.ops.push(SceneOp::NodeSetGroup {
            node_id,
            parent,
            order,
            transform,
            clip,
            opacity,
            flags,
        });
    }

    /// Place an existing node under `parent` at sibling `order` (`0x0016 NODE_PLACE`).
    pub fn place(&mut self, node_id: u32, parent: Option<u32>, order: u32) {
        self.ops.push(SceneOp::NodePlace {
            node_id,
            parent,
            order,
        });
    }

    /// Emit a rounded rectangle (`0x0014 NODE_SET_RECT_ROUNDED`) and place it
    /// under `parent` at `order`.
    #[allow(clippy::too_many_arguments)]
    pub fn rect_rounded(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        rgba: [u8; 4],
    ) {
        self.ops.push(SceneOp::NodeSetRectRounded {
            node_id,
            z: i32::try_from(order).unwrap_or(i32::MAX),
            x,
            y,
            w,
            h,
            radius,
            rgba,
        });
        self.place(node_id, parent, order);
    }

    /// Emit a 1px bordered rounded rectangle as an outer border rect and a
    /// 1px-inset inner fill rect (matching `atrium-visual-language.md` §14.2).
    #[allow(clippy::too_many_arguments)]
    pub fn bordered_rect_rounded(
        &mut self,
        border_node_id: u32,
        fill_node_id: u32,
        parent: Option<u32>,
        border_order: u32,
        fill_order: u32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        border_rgba: [u8; 4],
        fill_rgba: [u8; 4],
    ) {
        self.rect_rounded(
            border_node_id,
            parent,
            border_order,
            x,
            y,
            w,
            h,
            radius,
            border_rgba,
        );
        self.rect_rounded(
            fill_node_id,
            parent,
            fill_order,
            x + 1.0,
            y + 1.0,
            (w - 2.0).max(1.0),
            (h - 2.0).max(1.0),
            (radius - 1.0).max(0.0),
            fill_rgba,
        );
    }

    /// Emit the §14.1 keyboard focus ring strictly beneath a control body:
    /// outer `+3px` `accent_bg` halo (`radius + 3.0`) at `halo_order` and
    /// inner `+1px` `focus_ring` (`radius + 1.0`) at `ring_order`.
    #[allow(clippy::too_many_arguments)]
    pub fn focus_ring(
        &mut self,
        halo_node_id: u32,
        ring_node_id: u32,
        parent: Option<u32>,
        halo_order: u32,
        ring_order: u32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        tokens: &AtriumSrgbTokens,
    ) {
        self.rect_rounded(
            halo_node_id,
            parent,
            halo_order,
            x - 3.0,
            y - 3.0,
            w + 6.0,
            h + 6.0,
            radius + 3.0,
            tokens.accent_bg,
        );
        self.rect_rounded(
            ring_node_id,
            parent,
            ring_order,
            x - 1.0,
            y - 1.0,
            w + 2.0,
            h + 2.0,
            radius + 1.0,
            tokens.focus_ring,
        );
    }

    /// Emit a text run (`0x001A NODE_SET_TEXT_RUN`) and place it under `parent`.
    #[allow(clippy::too_many_arguments)]
    pub fn text_run(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        font_id: u32,
        size_px: f32,
        weight: u16,
        x: f32,
        y: f32,
        rgba: [u8; 4],
        text: impl Into<String>,
    ) {
        self.ops.push(SceneOp::NodeSetTextRun {
            node_id,
            font_id,
            size_px,
            weight,
            x,
            y,
            rgba,
            text: text.into(),
        });
        self.place(node_id, parent, order);
    }

    /// Emit a UV-sliced transformed texture node (`0x0019 NODE_SET_TEXTURE_XF`)
    /// and place it under `parent` at `order`.
    #[allow(clippy::too_many_arguments)]
    pub fn texture_xf(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        slot_id: u32,
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    ) {
        self.ops.push(SceneOp::NodeSetTextureXf {
            node_id,
            slot_id,
            transform,
            w,
            h,
            uv_rect,
            opacity,
            clip,
        });
        self.place(node_id, parent, order);
    }

    /// Emit a vector path fill node (`0x0017 NODE_SET_FILL`) and place it under `parent`.
    #[allow(clippy::too_many_arguments)]
    pub fn fill(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        rule: u8,
        transform: [f32; 6],
        opacity: f32,
        clip: Option<[f32; 4]>,
        paint: FillPaint,
        verbs: Vec<u8>,
        points: Vec<[f32; 2]>,
    ) {
        self.ops.push(SceneOp::NodeSetFill {
            node_id,
            rule,
            transform,
            opacity,
            clip,
            paint,
            verbs,
            points,
        });
        self.place(node_id, parent, order);
    }

    /// Emit a shaped glyph run (`0x001B NODE_SET_GLYPH_RUN`) and place it under `parent`.
    #[allow(clippy::too_many_arguments)]
    pub fn glyph_run(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        x: f32,
        y: f32,
        atlas_slot_id: u32,
        atlas_width: u32,
        atlas_height: u32,
        rgba: [u8; 4],
        glyphs: Vec<GlyphInstance>,
    ) {
        self.ops.push(SceneOp::NodeSetGlyphRun {
            node_id,
            x,
            y,
            atlas_slot_id,
            atlas_width,
            atlas_height,
            rgba,
            glyphs,
        });
        self.place(node_id, parent, order);
    }

    /// Emit a planar 3x3 projective textured quad (`0x001C NODE_SET_TEXTURE_PERSP`)
    /// and place it under `parent` at `order`.
    #[allow(clippy::too_many_arguments)]
    pub fn texture_persp(
        &mut self,
        node_id: u32,
        parent: Option<u32>,
        order: u32,
        slot_id: u32,
        homography: [f32; 9],
        uv_rect: [f32; 4],
        opacity: f32,
        clip: Option<[f32; 4]>,
    ) {
        self.ops.push(SceneOp::NodeSetTexturePersp {
            node_id,
            slot_id,
            homography,
            uv_rect,
            opacity,
            clip,
        });
        self.place(node_id, parent, order);
    }

    /// Emit an incremental slot region patch (`0x0003 SLOT_UPDATE_REGION`).
    #[allow(clippy::too_many_arguments)]
    pub fn update_slot_region(
        &mut self,
        slot_id: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        pixels: Vec<u8>,
    ) {
        self.ops.push(SceneOp::SlotUpdateRegion {
            slot_id,
            x,
            y,
            width,
            height,
            format,
            pixels,
        });
    }

    /// Clear a previously installed node (`0x0013 NODE_CLEAR`).
    pub fn clear_node(&mut self, node_id: u32) {
        self.ops.push(SceneOp::NodeClear { node_id });
    }

    /// Queue a raw pixel `Blob` and bind it to `slot_id` via `SLOT_SET_BLOB`.
    /// Under `FEATURE_SCENE_V2`, the bridge binds the slot without installing an
    /// automatic full-window `ATRIUM_CORE_TEXTURE` node.
    pub fn push_blob_and_slot(
        &mut self,
        slot_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        pixels: Vec<u8>,
    ) {
        let sha256: [u8; 32] = Sha256::digest(&pixels).into();
        self.blobs.push(pixels);
        self.ops.push(SceneOp::SlotSetBlob {
            slot_id,
            width,
            height,
            format,
            sha256,
        });
    }

    /// Serialize the complete `Begin` -> `Blob*` -> `Op*` -> `End` sequence and flush.
    ///
    /// Pre-encodes all records into a buffer before writing to `w` so an invalid
    /// header, blob, or scene op fails atomically with zero partial frame bytes written.
    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), BridgeError> {
        let mut msgs = Vec::with_capacity(2 + self.blobs.len() + self.ops.len());
        msgs.push(GuestMessage::Begin(self.begin));
        for blob in &self.blobs {
            msgs.push(GuestMessage::Blob(blob.clone()));
        }
        for op in &self.ops {
            msgs.push(scene_op_msg(op)?);
        }
        msgs.push(GuestMessage::End {
            version: self.begin.version,
        });

        let mut encoded = Vec::new();
        for msg in &msgs {
            msg.write_to(&mut encoded)?;
        }
        w.write_all(&encoded)?;
        w.flush()?;
        Ok(())
    }
}

/// Encode a validated `SceneOp` into a `GuestMessage::Op` without unchecked slicing.
fn scene_op_msg(op: &SceneOp) -> Result<GuestMessage, BridgeError> {
    let encoded = op.encode()?;
    let rec = OpRecord::decode(&encoded)?;
    Ok(GuestMessage::Op(rec))
}

/// Rich outcome summary returned by [`run_scenegraph_ui_mock_guest`] and
/// [`run_scenegraph_ui_single_pass_showcase`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScenegraphUiReport {
    pub initial_appearance: Appearance,
    pub live_appearances: Vec<Appearance>,
    pub font_id: u32,
    pub measured_text: TextMeasureReply,
    pub focus_causes: Vec<(bool, u8)>,
    pub popup_placed: Option<PopupEvent>,
    pub popup_dismissed: Option<PopupEvent>,
    pub acks_received: usize,
    pub frames_presented: Vec<(u32, u64)>,
}

/// Scenarios exercised by [`run_mock_guest_on_stream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockGuestScenario {
    /// Window create, RGBA fill + damage update, verify ACK.
    RgbaAndDamage { width: u32, height: u32 },
    /// Large >16 MiB frame via `SHM_SURFACE` (`2560x2048x4 = 20 MiB`) tiled into <=16 MiB bands.
    LargeTiledFrame { width: u32, height: u32 },
    /// Wait for `InputEvent::Key`, translate via `peregrinus-input`, and return translated VK/char.
    HidKeyEcho,
    /// Send `CLIPBOARD` over FEN1 (used to test Tabula gesture gating).
    ClipboardCopy { text: String },
    /// Full 6-scene reactive Atrium `FEN1` v2 scenegraph UI choreography.
    ScenegraphUi { width: u32, height: u32 },
}

/// Result summary from running a mock guest scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockGuestReport {
    pub acks_received: usize,
    pub echoed_keys: Vec<(u16, u16, u16)>, // (hid_usage, vk, utf16)
}

/// Read the next `HostMessage` from `stream` enforcing a strict wall-clock
/// deadline so peer stalls cannot hang indefinitely.
fn read_host_msg_before(
    stream: &mut UnixStream,
    deadline: Instant,
    label: &str,
) -> Result<HostMessage, BridgeError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| BridgeError::Execution(format!("timed out waiting for {label}")))?;
    stream.set_read_timeout(Some(remaining))?;
    match HostMessage::read_from(stream)? {
        Some(msg) => Ok(msg),
        None => Err(BridgeError::Execution(format!(
            "EOF from bridge while waiting for {label}"
        ))),
    }
}

/// Bounded wait helper: reads at most `MAX_WAIT_MESSAGES` messages before
/// `WAIT_TIMEOUT` until `matcher` returns `Some(T)`.
fn wait_for_host_msg<T>(
    stream: &mut UnixStream,
    label: &str,
    mut matcher: impl FnMut(HostMessage) -> Result<Option<T>, BridgeError>,
) -> Result<T, BridgeError> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    for _ in 0..MAX_WAIT_MESSAGES {
        let msg = read_host_msg_before(stream, deadline, label)?;
        if let Some(found) = matcher(msg)? {
            return Ok(found);
        }
    }
    Err(BridgeError::Execution(format!(
        "exceeded {MAX_WAIT_MESSAGES} messages waiting for {label}"
    )))
}

fn wait_for_ack(
    stream: &mut UnixStream,
    expected_window: u32,
    expected_epoch: u64,
    expected_version: u64,
) -> Result<(), BridgeError> {
    wait_for_host_msg(
        stream,
        &format!("Ack(win={expected_window}, v={expected_version})"),
        |msg| match msg {
            HostMessage::Ack(Ack::Holds {
                window,
                epoch,
                version,
            }) => {
                if window == expected_window
                    && epoch == expected_epoch
                    && version == expected_version
                {
                    Ok(Some(()))
                } else {
                    Err(BridgeError::Execution(format!(
                        "unexpected Ack(win={window}, epoch={epoch}, v={version}), expected (win={expected_window}, epoch={expected_epoch}, v={expected_version})"
                    )))
                }
            }
            HostMessage::Ack(other) => Err(BridgeError::Execution(format!(
                "non-Holds Ack while expecting Holds(win={expected_window}, v={expected_version}): {other:?}"
            ))),
            _ => Ok(None),
        },
    )
}

fn wait_for_appearance(stream: &mut UnixStream, label: &str) -> Result<Appearance, BridgeError> {
    wait_for_host_msg(stream, label, |msg| match msg {
        HostMessage::Appearance(ap) => Ok(Some(ap)),
        _ => Ok(None),
    })
}

fn wait_for_font_reply(stream: &mut UnixStream, expected_req_id: u32) -> Result<FontReply, BridgeError> {
    wait_for_host_msg(stream, "FontReply", |msg| match msg {
        HostMessage::FontReply(reply) => {
            if reply.req_id != expected_req_id {
                return Err(BridgeError::Execution(format!(
                    "FontReply req_id mismatch: got {}, expected {expected_req_id}",
                    reply.req_id
                )));
            }
            if reply.font_id == 0 {
                return Err(BridgeError::Execution(
                    "FontOpen returned font_id == 0 (not found)".into(),
                ));
            }
            Ok(Some(reply))
        }
        _ => Ok(None),
    })
}

fn wait_for_text_measure_reply(
    stream: &mut UnixStream,
    expected_req_id: u32,
) -> Result<TextMeasureReply, BridgeError> {
    wait_for_host_msg(stream, "TextMeasureReply", |msg| match msg {
        HostMessage::TextMeasureReply(reply) => {
            if reply.req_id != expected_req_id {
                return Err(BridgeError::Execution(format!(
                    "TextMeasureReply req_id mismatch: got {}, expected {expected_req_id}",
                    reply.req_id
                )));
            }
            if !reply.width_px.is_finite()
                || reply.width_px <= 0.0
                || reply.width_px > MAX_TEXT_MEASURE_WIDTH_PX
            {
                return Err(BridgeError::Execution(format!(
                    "TextMeasureReply returned invalid width_px={}",
                    reply.width_px
                )));
            }
            Ok(Some(reply))
        }
        _ => Ok(None),
    })
}

fn wait_for_focus_event(
    stream: &mut UnixStream,
    expected_window: u32,
    expected_cause: u8,
) -> Result<(bool, u8), BridgeError> {
    wait_for_host_msg(
        stream,
        &format!("Focus(win={expected_window}, cause={expected_cause})"),
        |msg| match msg {
            HostMessage::Input(InputEvent::Focus {
                window,
                focused,
                cause,
            }) => {
                if window == expected_window && focused && cause == expected_cause {
                    Ok(Some((focused, cause)))
                } else {
                    Err(BridgeError::Execution(format!(
                        "unexpected Focus(win={window}, focused={focused}, cause={cause}), expected (win={expected_window}, focused=true, cause={expected_cause})"
                    )))
                }
            }
            _ => Ok(None),
        },
    )
}

fn wait_for_popup_placed(
    stream: &mut UnixStream,
    expected_popup: u32,
) -> Result<PopupEvent, BridgeError> {
    wait_for_host_msg(stream, "PopupEvent::Placed", |msg| match msg {
        HostMessage::PopupEvent(ev @ PopupEvent::Placed { popup_id, .. }) => {
            if popup_id == expected_popup {
                Ok(Some(ev))
            } else {
                Err(BridgeError::Execution(format!(
                    "PopupEvent::Placed popup_id mismatch: got {popup_id}, expected {expected_popup}"
                )))
            }
        }
        _ => Ok(None),
    })
}

fn wait_for_popup_dismissed(
    stream: &mut UnixStream,
    expected_popup: u32,
) -> Result<PopupEvent, BridgeError> {
    wait_for_host_msg(stream, "PopupEvent::Dismissed", |msg| match msg {
        HostMessage::PopupEvent(ev @ PopupEvent::Dismissed { popup_id, .. }) => {
            if popup_id == expected_popup {
                Ok(Some(ev))
            } else {
                Err(BridgeError::Execution(format!(
                    "PopupEvent::Dismissed popup_id mismatch: got {popup_id}, expected {expected_popup}"
                )))
            }
        }
        _ => Ok(None),
    })
}

/// Append the Atrium button pair (strictly `<= 1` `accent_fill` CTA) and
/// optional keyboard-only focus ring into `frame`.
fn build_buttons_into(
    frame: &mut ScenegraphUiFrame,
    width: u32,
    height: u32,
    font_id: u32,
    tokens: &AtriumSrgbTokens,
    keyboard_focus_ring: bool,
) {
    // Root window group & canvas backdrop.
    frame.group(10, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    frame.rect_rounded(
        11,
        Some(10),
        0,
        0.0,
        0.0,
        width as f32,
        height as f32,
        0.0,
        tokens.bg_canvas,
    );

    // Button bar container group.
    frame.group(20, Some(10), 1, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);

    // Primary CTA button (radius::SM = 6.0, h = 32.0, single accent_fill CTA).
    frame.group(21, Some(20), 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    if keyboard_focus_ring {
        frame.focus_ring(
            22,
            23,
            Some(21),
            0,
            1,
            24.0,
            24.0,
            120.0,
            32.0,
            6.0,
            tokens,
        );
    }
    frame.rect_rounded(
        24,
        Some(21),
        2,
        24.0,
        24.0,
        120.0,
        32.0,
        6.0,
        tokens.accent_fill,
    );
    frame.text_run(
        25,
        Some(21),
        3,
        font_id,
        15.0,
        500,
        56.0,
        32.0,
        tokens.text_on_accent,
        "Apply",
    );

    // Secondary button (radius::SM = 6.0, border_strong + bg_elevated + text_primary).
    frame.group(26, Some(20), 1, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    frame.bordered_rect_rounded(
        27,
        28,
        Some(26),
        0,
        1,
        156.0,
        24.0,
        120.0,
        32.0,
        6.0,
        tokens.border_strong,
        tokens.bg_elevated,
    );
    frame.text_run(
        29,
        Some(26),
        2,
        font_id,
        15.0,
        500,
        188.0,
        32.0,
        tokens.text_primary,
        "Cancel",
    );
}

/// Append the Atrium textbox (`radius::XS = 4.0`, `border_strong`, `bg_canvas`,
/// `selection_bg`, `NODE_SET_TEXT_RUN`, and `1.5px` `accent_fg` caret positioned
/// via `measured_width_px`) into `frame`.
fn build_textbox_into(
    frame: &mut ScenegraphUiFrame,
    font_id: u32,
    measured_width_px: f32,
    tokens: &AtriumSrgbTokens,
) {
    frame.group(30, Some(10), 2, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    frame.bordered_rect_rounded(
        31,
        32,
        Some(30),
        0,
        1,
        24.0,
        80.0,
        280.0,
        32.0,
        4.0,
        tokens.border_strong,
        tokens.bg_canvas,
    );
    frame.rect_rounded(
        33,
        Some(30),
        2,
        84.0,
        85.0,
        64.0,
        22.0,
        2.0,
        tokens.selection_bg,
    );
    frame.text_run(
        34,
        Some(30),
        3,
        font_id,
        15.0,
        400,
        36.0,
        88.0,
        tokens.text_primary,
        "Hello Atrium",
    );
    // 1.5px accent_fg caret placed right at the measured text end.
    frame.rect_rounded(
        35,
        Some(30),
        4,
        36.0 + measured_width_px,
        87.0,
        1.5,
        18.0,
        0.75,
        tokens.accent_fg,
    );
}

/// Deterministic `64x64` RGBA8 texture used to exercise owner-drawn `TEXTURE_XF`
/// UV slicing under `FEATURE_SCENE_V2`.
fn build_owner_drawn_surface_64x64() -> Vec<u8> {
    let mut pixels = vec![0u8; 64 * 64 * 4];
    for y in 0..64usize {
        for x in 0..64usize {
            let idx = (y * 64 + x) * 4;
            let checker = ((x / 8) + (y / 8)) % 2 == 0;
            if let Some(px) = pixels.get_mut(idx..idx + 4) {
                if checker {
                    // Warm bronze tile (accent_400 #BD7F3A)
                    px[0] = 189;
                    px[1] = 127;
                    px[2] = 58;
                    px[3] = 255;
                } else {
                    // Deep teal tile (#0A808C)
                    px[0] = 10;
                    px[1] = 128;
                    px[2] = 140;
                    px[3] = 255;
                }
            }
        }
    }
    pixels
}

/// Append the hybrid Z-ordered group (`order(vector_below) < order(texture_xf) < order(vector_above)`)
/// using a `64x64` RGBA8 blob sliced at UV `[0.25, 0.25, 0.75, 0.75]` with clip.
fn build_hybrid_layer_into(
    frame: &mut ScenegraphUiFrame,
    tokens: &AtriumSrgbTokens,
    above_rgba: [u8; 4],
) {
    let pixels = build_owner_drawn_surface_64x64();
    frame.push_blob_and_slot(1, 64, 64, PixelFormat::Rgba8, pixels);

    frame.group(40, Some(10), 3, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    // order 0: native vector control BELOW owner-drawn HWND
    frame.rect_rounded(
        41,
        Some(40),
        0,
        24.0,
        140.0,
        160.0,
        80.0,
        6.0,
        tokens.bg_elevated,
    );
    // order 1: owner-drawn child HWND UV slice via NODE_SET_TEXTURE_XF
    frame.texture_xf(
        42,
        Some(40),
        1,
        1,
        [1.0, 0.0, 0.0, 1.0, 40.0, 156.0],
        32.0,
        32.0,
        [0.25, 0.25, 0.75, 0.75],
        1.0,
        Some([40.0, 156.0, 72.0, 188.0]),
    );
    // order 2: native vector control ABOVE owner-drawn HWND
    frame.rect_rounded(
        43,
        Some(40),
        2,
        56.0,
        172.0,
        112.0,
        32.0,
        6.0,
        above_rgba,
    );
}

/// Execute the full 6-scene reactive Atrium `FEN1` v2 choreography after the
/// initial `WindowHeader` has already been written.
fn run_scenegraph_ui_after_header(
    stream: &mut UnixStream,
    width: u32,
    height: u32,
) -> Result<ScenegraphUiReport, BridgeError> {
    let win = SCENEGRAPH_UI_MAIN_WINDOW;
    let popup_win = SCENEGRAPH_UI_POPUP_WINDOW;
    let epoch = 1u64;

    // 1. Initial TAG_APPEARANCE (0x84) + FONT_OPEN("system-sans") + TEXT_MEASURE("Hello Atrium")
    let initial_appearance = wait_for_appearance(stream, "initial TAG_APPEARANCE")?;
    if (initial_appearance.host_features & SCENEGRAPH_UI_FEATURES) != SCENEGRAPH_UI_FEATURES {
        return Err(BridgeError::Execution(format!(
            "bridge host_features 0x{:x} missing required Scenegraph UI bits 0x{:x}",
            initial_appearance.host_features, SCENEGRAPH_UI_FEATURES
        )));
    }
    let mut tokens = AtriumSrgbTokens::for_scheme(initial_appearance.scheme);

    GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: "system-sans".to_owned(),
    })
    .write_to(stream)?;
    stream.flush()?;
    let font_reply = wait_for_font_reply(stream, 1)?;
    let font_id = font_reply.font_id;

    GuestMessage::TextMeasure(TextMeasure {
        req_id: 2,
        font_id,
        size_px: 15.0,
        weight: 400,
        text: "Hello Atrium".to_owned(),
    })
    .write_to(stream)?;
    stream.flush()?;
    let measured_text = wait_for_text_measure_reply(stream, 2)?;

    let mut report = ScenegraphUiReport {
        initial_appearance,
        live_appearances: Vec::new(),
        font_id,
        measured_text,
        focus_causes: Vec::new(),
        popup_placed: None,
        popup_dismissed: None,
        acks_received: 0,
        frames_presented: Vec::new(),
    };

    // 2. Scene 1 (Frame v=1, Light): Rounded buttons (<= 1 primary accent_fill CTA), no focus ring.
    let mut f1 = ScenegraphUiFrame::new(win, epoch, 0, 1, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut f1, width, height, font_id, &tokens, false);
    f1.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 1)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 1));

    // 3. Scene 2a (Frame v=2, Light): Await Focus { focused: true, cause: POINTER } -> NO focus ring.
    let ptr_focus = wait_for_focus_event(stream, win, focus_cause::POINTER)?;
    report.focus_causes.push(ptr_focus);

    let mut f2 = ScenegraphUiFrame::new(win, epoch, 1, 2, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut f2, width, height, font_id, &tokens, false);
    f2.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 2)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 2));

    // 4. Scene 2b (Frame v=3, Light): Await Focus { focused: true, cause: KEYBOARD } -> emit focus ring beneath body.
    let kbd_focus = wait_for_focus_event(stream, win, focus_cause::KEYBOARD)?;
    report.focus_causes.push(kbd_focus);

    let mut f3 = ScenegraphUiFrame::new(win, epoch, 2, 3, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut f3, width, height, font_id, &tokens, true);
    f3.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 3)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 3));

    // 5. Scene 3 (Frame v=4, Light): Textbox + selection_bg + TEXT_RUN + 1.5px accent_fg caret.
    let mut f4 = ScenegraphUiFrame::new(win, epoch, 3, 4, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut f4, width, height, font_id, &tokens, true);
    build_textbox_into(&mut f4, font_id, report.measured_text.width_px, &tokens);
    f4.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 4)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 4));

    // 6. Scene 4 (Frame v=5, Dark): Await live TAG_APPEARANCE(DARK) -> re-emit full scene in Dark tokens.
    let dark_ap = wait_for_appearance(stream, "live TAG_APPEARANCE(DARK)")?;
    if dark_ap.scheme != appearance_scheme::DARK {
        return Err(BridgeError::Execution(format!(
            "expected live Dark appearance (scheme=1), got scheme={}",
            dark_ap.scheme
        )));
    }
    report.live_appearances.push(dark_ap);
    tokens = AtriumSrgbTokens::for_scheme(dark_ap.scheme);

    let mut f5 = ScenegraphUiFrame::new(win, epoch, 4, 5, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut f5, width, height, font_id, &tokens, true);
    build_textbox_into(&mut f5, font_id, report.measured_text.width_px, &tokens);
    f5.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 5)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 5));

    // 7. Scene 5 (Popup Frame v=1, Dark): POPUP_OPEN + POPUP_PLACE -> Placed -> Atrium menu -> Dismissed + POPUP_CLOSE.
    GuestMessage::PopupOpen(PopupOpen {
        popup_id: popup_win,
        parent_window: win,
        anchor: [24.0, 24.0, 120.0, 32.0],
        side: popup_side::BELOW,
        align: popup_align::START,
        width: 180,
        height: 96,
        grab: true,
    })
    .write_to(stream)?;
    GuestMessage::PopupPlace(PopupPlace {
        popup_id: popup_win,
        anchor: [24.0, 24.0, 120.0, 32.0],
        side: popup_side::BELOW,
        align: popup_align::START,
        width: 180,
        height: 96,
    })
    .write_to(stream)?;
    stream.flush()?;

    let placed = wait_for_popup_placed(stream, popup_win)?;
    report.popup_placed = Some(placed);

    let mut fp = ScenegraphUiFrame::new(popup_win, epoch, 0, 1, 180, 96, SCENEGRAPH_UI_FEATURES);
    fp.group(10, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
    fp.bordered_rect_rounded(
        11,
        12,
        Some(10),
        0,
        1,
        0.0,
        0.0,
        180.0,
        96.0,
        8.0,
        tokens.border_default,
        tokens.bg_elevated,
    );
    fp.rect_rounded(
        13,
        Some(10),
        2,
        6.0,
        8.0,
        168.0,
        28.0,
        4.0,
        tokens.selection_bg,
    );
    fp.text_run(
        14,
        Some(10),
        3,
        font_id,
        13.0,
        400,
        16.0,
        15.0,
        tokens.text_primary,
        "Open Archive",
    );
    fp.text_run(
        15,
        Some(10),
        4,
        font_id,
        13.0,
        400,
        16.0,
        45.0,
        tokens.text_primary,
        "Extract Here",
    );
    fp.write_to(stream)?;
    wait_for_ack(stream, popup_win, epoch, 1)?;
    report.acks_received += 1;
    report.frames_presented.push((popup_win, 1));

    let dismissed = wait_for_popup_dismissed(stream, popup_win)?;
    report.popup_dismissed = Some(dismissed);
    // Idempotent close after server-driven dismissal.
    GuestMessage::PopupClose {
        popup_id: popup_win,
    }
    .write_to(stream)?;
    stream.flush()?;

    // 8. Scene 6 (Frame v=6, Dark on parent window 1): hybrid vector + NODE_SET_TEXTURE_XF
    // UV-slice fallback interleaved in strict Z order, proving parent default_window preserved.
    let mut f6 = ScenegraphUiFrame::new(win, epoch, 5, 6, width, height, SCENEGRAPH_UI_FEATURES);
    // Clear prior primary CTA button before placing hybrid overlay CTA so <= 1 accent_fill CTA invariant holds.
    f6.clear_node(22);
    f6.clear_node(23);
    f6.clear_node(24);
    f6.clear_node(25);
    build_hybrid_layer_into(&mut f6, &tokens, tokens.accent_fill);
    f6.write_to(stream)?;
    wait_for_ack(stream, win, epoch, 6)?;
    report.acks_received += 1;
    report.frames_presented.push((win, 6));

    // Clean shutdown: close font and main window.
    GuestMessage::FontClose { font_id }.write_to(stream)?;
    GuestMessage::WindowClose { window: win }.write_to(stream)?;
    stream.flush()?;

    Ok(report)
}

/// Run the full 6-scene reactive Atrium `FEN1` v2 scenegraph UI mock guest over
/// `stream` (sending `WindowHeader`, reacting to `TAG_APPEARANCE`, `Focus`,
/// `PopupEvent`, and verifying every `Ack` with strictly bounded waits).
pub fn run_scenegraph_ui_mock_guest(
    stream: &mut UnixStream,
    width: u32,
    height: u32,
) -> Result<ScenegraphUiReport, BridgeError> {
    stream.set_read_timeout(Some(WAIT_TIMEOUT))?;
    stream.set_write_timeout(Some(WAIT_TIMEOUT))?;
    WindowHeader {
        window: SCENEGRAPH_UI_MAIN_WINDOW,
        epoch: 1,
    }
    .write_to(stream)?;
    stream.flush()?;
    run_scenegraph_ui_after_header(stream, width, height)
}

/// Single-pass Atrium Scenegraph UI showcase compatible with synchronous
/// [`FrescoBridge::serve_fen1_stream_v2`] and real headless `frescod`:
/// performs handshake, awaits initial `TAG_APPEARANCE`, opens `"system-sans"`,
/// measures `"Hello Atrium"`, renders one complete frame containing rounded
/// buttons (with keyboard focus ring), textbox + `1.5px` `accent_fg` caret, and
/// a hybrid `NODE_SET_TEXTURE_XF` UV slice, awaits `Ack`, and cleanly closes
/// font + window without blocking on async focus/appearance injection.
pub fn run_scenegraph_ui_single_pass_showcase(
    stream: &mut UnixStream,
    width: u32,
    height: u32,
) -> Result<ScenegraphUiReport, BridgeError> {
    stream.set_read_timeout(Some(WAIT_TIMEOUT))?;
    stream.set_write_timeout(Some(WAIT_TIMEOUT))?;

    let win = SCENEGRAPH_UI_MAIN_WINDOW;
    let epoch = 1u64;
    WindowHeader { window: win, epoch }.write_to(stream)?;
    stream.flush()?;

    let initial_appearance = wait_for_appearance(stream, "initial TAG_APPEARANCE")?;
    if (initial_appearance.host_features & SCENEGRAPH_UI_FEATURES) != SCENEGRAPH_UI_FEATURES {
        return Err(BridgeError::Execution(format!(
            "bridge host_features 0x{:x} missing required Scenegraph UI bits 0x{:x}",
            initial_appearance.host_features, SCENEGRAPH_UI_FEATURES
        )));
    }
    let tokens = AtriumSrgbTokens::for_scheme(initial_appearance.scheme);

    GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: "system-sans".to_owned(),
    })
    .write_to(stream)?;
    stream.flush()?;
    let font_reply = wait_for_font_reply(stream, 1)?;
    let font_id = font_reply.font_id;

    GuestMessage::TextMeasure(TextMeasure {
        req_id: 2,
        font_id,
        size_px: 15.0,
        weight: 400,
        text: "Hello Atrium".to_owned(),
    })
    .write_to(stream)?;
    stream.flush()?;
    let measured_text = wait_for_text_measure_reply(stream, 2)?;

    let mut frame = ScenegraphUiFrame::new(win, epoch, 0, 1, width, height, SCENEGRAPH_UI_FEATURES);
    build_buttons_into(&mut frame, width, height, font_id, &tokens, true);
    build_textbox_into(&mut frame, font_id, measured_text.width_px, &tokens);
    // Use bg_surface for the top hybrid overlay so the showcase frame preserves <= 1 accent_fill CTA.
    build_hybrid_layer_into(&mut frame, &tokens, tokens.bg_surface);
    frame.write_to(stream)?;

    wait_for_ack(stream, win, epoch, 1)?;

    // Optional bounded hold for headless `frescod` PNG capture before window close.
    if let Ok(raw_ms) = std::env::var("PEREGRINUS_MOCK_HOLD_MS") {
        if let Ok(ms) = raw_ms.trim().parse::<u64>() {
            let clamped = ms.min(MAX_SHOWCASE_HOLD_MS);
            if clamped > 0 {
                thread::sleep(Duration::from_millis(clamped));
            }
        }
    }

    GuestMessage::FontClose { font_id }.write_to(stream)?;
    GuestMessage::WindowClose { window: win }.write_to(stream)?;
    stream.flush()?;

    Ok(ScenegraphUiReport {
        initial_appearance,
        live_appearances: Vec::new(),
        font_id,
        measured_text,
        focus_causes: Vec::new(),
        popup_placed: None,
        popup_dismissed: None,
        acks_received: 1,
        frames_presented: vec![(win, 1)],
    })
}

/// Run a mock guest client speaking real `FEN1` over `stream` (one end of a `UnixStream::pair()`).
pub fn run_mock_guest_on_stream(
    mut stream: UnixStream,
    scenario: MockGuestScenario,
    backing_mem: Option<&mut Vec<u8>>,
) -> Result<MockGuestReport, BridgeError> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let win = 1u32;
    let epoch = 1u64;
    WindowHeader { window: win, epoch }.write_to(&mut stream)?;
    stream.flush()?;

    let mut report = MockGuestReport {
        acks_received: 0,
        echoed_keys: Vec::new(),
    };

    match scenario {
        MockGuestScenario::RgbaAndDamage { width, height } => {
            let total = usize::try_from(width)
                .ok()
                .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                .and_then(|p| p.checked_mul(4))
                .ok_or(BridgeError::Overflow("rgba size"))?;
            let mut pixels = vec![0u8; total];
            for px in pixels.as_chunks_mut::<4>().0 {
                px[0] = 0x10;
                px[1] = 0x80;
                px[2] = 0xE0;
                px[3] = 0xFF;
            }
            let sha256: [u8; 32] = Sha256::digest(&pixels).into();

            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width,
                height,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::Blob(pixels).write_to(&mut stream)?;
            scene_op_msg(&SceneOp::SlotSetBlob {
                slot_id: 1,
                width,
                height,
                format: PixelFormat::Rgba8,
                sha256,
            })?
            .write_to(&mut stream)?;
            scene_op_msg(&SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
                slot_id: 1,
            })?
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 1,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack(v=1), got {other:?}"
                    )))
                }
            }

            // Damage sub-rectangle update.
            let dw = width.clamp(1, 8);
            let dh = height.clamp(1, 8);
            let dmg_len = usize::try_from(dw)
                .ok()
                .and_then(|w| usize::try_from(dh).ok().and_then(|h| w.checked_mul(h)))
                .and_then(|p| p.checked_mul(4))
                .ok_or(BridgeError::Overflow("damage size"))?;
            let dmg_pixels = vec![0xAAu8; dmg_len];
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 1,
                version: 2,
                width,
                height,
                features: 0,
            })
            .write_to(&mut stream)?;
            scene_op_msg(&SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: dw,
                height: dh,
                format: PixelFormat::Rgba8,
                pixels: dmg_pixels,
            })?
            .write_to(&mut stream)?;
            GuestMessage::End { version: 2 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 2,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack(v=2), got {other:?}"
                    )))
                }
            }

            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::LargeTiledFrame { width, height } => {
            let stride = width
                .checked_mul(4)
                .ok_or(BridgeError::Overflow("large frame stride"))?;
            let total = usize::try_from(height)
                .ok()
                .and_then(|h| usize::try_from(stride).ok().and_then(|s| h.checked_mul(s)))
                .ok_or(BridgeError::Overflow("large frame bytes"))?;
            let mem_buf = backing_mem
                .ok_or(BridgeError::Invalid("LargeTiledFrame requires backing_mem"))?;
            mem_buf.resize(total, 0);
            for (i, px) in mem_buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                // BGRA pattern to also exercise BGRA->RGBA swizzle across band boundary.
                px[0] = (i & 0xFF) as u8; // B
                px[1] = 0x40; // G
                px[2] = 0xC0; // R
                px[3] = 0xFF; // A
            }

            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width,
                height,
                features: FEATURE_SHM_SURFACE,
            })
            .write_to(&mut stream)?;
            GuestMessage::ShmSurface(ShmSurfaceDesc {
                slot_id: 1,
                width,
                height,
                stride,
                format: PixelFormat::Bgra8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![GuestSgSeg {
                    gpa: 0,
                    len: u32::try_from(total).map_err(|_| BridgeError::Overflow("total u32"))?,
                }],
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;

            match HostMessage::read_from(&mut stream)? {
                Some(HostMessage::Ack(Ack::Holds {
                    window: 1,
                    epoch: 1,
                    version: 1,
                })) => report.acks_received += 1,
                other => {
                    return Err(BridgeError::Execution(format!(
                        "expected Ack for large tiled frame, got {other:?}"
                    )))
                }
            }
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::HidKeyEcho => {
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width: 320,
                height: 240,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;
            let _ = HostMessage::read_from(&mut stream)?;

            // Wait for at least one InputEvent::Key from the bridge (bounded).
            let deadline = Instant::now() + WAIT_TIMEOUT;
            for _ in 0..MAX_WAIT_MESSAGES {
                let msg = read_host_msg_before(&mut stream, deadline, "InputEvent::Key")?;
                if let HostMessage::Input(InputEvent::Key {
                    usage,
                    pressed: true,
                    modifiers,
                    ..
                }) = msg
                {
                    if let Some(win_key) = hid_to_win(usage, modifiers, false) {
                        report
                            .echoed_keys
                            .push((usage, win_key.vk, win_key.utf16.unwrap_or(0)));
                    }
                    break;
                }
            }
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::ClipboardCopy { text } => {
            GuestMessage::Begin(FrameBegin {
                window: win,
                epoch,
                base: 0,
                version: 1,
                width: 320,
                height: 240,
                features: 0,
            })
            .write_to(&mut stream)?;
            GuestMessage::End { version: 1 }.write_to(&mut stream)?;
            stream.flush()?;
            let _ = HostMessage::read_from(&mut stream)?;

            GuestMessage::Clipboard { window: win, text }.write_to(&mut stream)?;
            stream.flush()?;
            GuestMessage::WindowClose { window: win }.write_to(&mut stream)?;
            stream.flush()?;
        }
        MockGuestScenario::ScenegraphUi { width, height } => {
            let ui_report = run_scenegraph_ui_after_header(&mut stream, width, height)?;
            report.acks_received = ui_report.acks_received;
        }
    }

    Ok(report)
}

/// Run the full mock guest GUI smoke session against an open `fresco_client::Connection`
/// (creating a window, uploading RGBA + damage, or running the `FEN1` v2 Atrium
/// scenegraph UI showcase when `PEREGRINUS_MOCK_SCENARIO=scenegraph_ui`).
pub fn run_mock_gui_bundle(
    fresco: FrescoConn,
    manifest: &PeregrinusManifest,
    tabula: Option<TabulaClient>,
) -> Result<i32, BridgeError> {
    let (mut guest_sock, mut host_sock) = UnixStream::pair()?;
    host_sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    host_sock.set_write_timeout(Some(Duration::from_secs(5)))?;

    let w = manifest.display.logical_width.min(640);
    let h = manifest.display.logical_height.min(480);

    let mut bridge = FrescoBridge::new(
        fresco,
        FrescoBridgeConfig {
            title: manifest.entrypoint.clone(),
            client_decorations: manifest.display.client_decorations,
            hidpi_aware: manifest.display.hidpi_aware,
            translate_hid_to_evdev: false,
        },
    );
    if let Some(tab) = tabula {
        bridge.set_tabula(tab);
    }

    let mem = SliceGuestMemory::default();
    let mut host_writer = host_sock.try_clone()?;

    if std::env::var("PEREGRINUS_MOCK_SCENARIO").as_deref() == Ok("scenegraph_ui") {
        let (tx, rx) = mpsc::channel();
        let guest_thread = thread::spawn(move || {
            let res = run_scenegraph_ui_single_pass_showcase(&mut guest_sock, w, h);
            let _ = tx.send(res);
        });

        bridge.serve_fen1_stream_v2(&mut host_sock, &mut host_writer, &mem)?;

        let report = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| BridgeError::Execution("scenegraph_ui mock guest timed out".into()))??;
        let _ = guest_thread.join();

        if report.acks_received < 1 {
            return Err(BridgeError::Execution(format!(
                "expected >= 1 FEN1 v2 ACK, got {}",
                report.acks_received
            )));
        }
        return Ok(0);
    }

    let (tx, rx) = mpsc::channel();
    let guest_thread = thread::spawn(move || {
        let res = run_mock_guest_on_stream(
            guest_sock,
            MockGuestScenario::RgbaAndDamage {
                width: w,
                height: h,
            },
            None,
        );
        let _ = tx.send(res);
    });

    bridge.serve_fen1_stream(&mut host_sock, &mut host_writer, &mem)?;

    let report = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| BridgeError::Execution("mock guest thread timed out".into()))??;
    let _ = guest_thread.join();

    if report.acks_received < 2 {
        return Err(BridgeError::Execution(format!(
            "expected >= 2 FEN1 ACKs, got {}",
            report.acks_received
        )));
    }
    Ok(0)
}

/// Run the headless `mode = "cli"` mock guest: writes stdout line, optionally writes
/// a file under `overlay_dir` (or `bundle_root/tmp` if writable), and returns exit code
/// (configured via `args` `--exit=N` or `0`).
#[derive(Debug, Default)]
pub struct MockCliGuestBackend;

impl CliGuestBackend for MockCliGuestBackend {
    fn execute_cli(
        &mut self,
        manifest: &PeregrinusManifest,
        bundle_root: &Path,
        args: &[String],
        stdout: &mut dyn Write,
        _stderr: &mut dyn Write,
    ) -> Result<i32, BridgeError> {
        let mut exit_code = 0i32;
        let mut write_rel: Option<String> = None;
        let mut message = format!("peregrinus-mock-guest cli: entrypoint={}", manifest.entrypoint);

        for arg in args {
            if let Some(code_str) = arg.strip_prefix("--exit=") {
                exit_code = code_str
                    .parse::<i32>()
                    .map_err(|_| BridgeError::Invalid("invalid --exit code"))?;
            } else if let Some(rel) = arg.strip_prefix("--write=") {
                peregrinus_manifest::validate_rel_path("cli --write", rel)
                    .map_err(|_| BridgeError::Invalid("invalid relative path in --write"))?;
                write_rel = Some(rel.to_owned());
            } else if let Some(msg) = arg.strip_prefix("--print=") {
                message = msg.to_owned();
            }
        }

        writeln!(stdout, "{message}")?;
        stdout.flush()?;

        if let Some(rel) = write_rel {
            let target = bundle_root.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(target, format!("{message}\n").as_bytes())?;
        }
        Ok(exit_code)
    }
}

/// Helper for tests: verify Tabula clipboard forwarding fails closed without a focused
/// gesture and succeeds once a focused gesture is recorded.
pub fn exercise_tabula_gate(
    bridge: &mut FrescoBridge,
    guest_window: u32,
    text: &str,
    now: Instant,
) -> Result<(ClipboardOutcome, ClipboardOutcome), BridgeError> {
    let mem = SliceGuestMemory::default();
    let denied = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: guest_window,
                text: text.to_owned(),
            },
            &mem,
            None,
            now,
        )?
        .unwrap_or(ClipboardOutcome::DeniedNoGesture);

    let granted = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: guest_window,
                text: text.to_owned(),
            },
            &mem,
            None,
            now,
        )?
        .unwrap_or(ClipboardOutcome::DeniedNoGesture);

    Ok((denied, granted))
}
