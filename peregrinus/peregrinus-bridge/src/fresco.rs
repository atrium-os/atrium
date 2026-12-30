//! FEN1 (`peregrinus-wire`) <-> `fresco-client` Path A bridge.
//!
//! Translates FEN1 guest graphics/clipboard/window/popup records into Fresco
//! Path A texture-slot + scene-node + present operations (`upload_blob`,
//! `slot_set_texture`, `slot_update_region`, `scene_node_texture`,
//! `window_present_with_damage`, `window_set_title`, `popup_create`,
//! `popup_place`), and translates Fresco async events back into FEN1 `ACK`
//! (`0x81`) and `INPUT` (`0x82`) messages.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use fresco_client::{Connection as FrescoConn, DamageRect, Event};
use fresco_protocol::{
    popup_align, popup_side, AppearancePayload, FillParams, FillTransformParams, GlyphInstance,
    GlyphRunParams, GroupParams, PopupPlacedEvent, RectParams, SlotKind, SlotSetShmPayload,
    TextureDesc, TextureFormat, TextureParams, TexturePerspParams, TextureXfParams, WindowHints,
};
use peregrinus_input::{point_in_device_px, ActivationLedger, DEFAULT_SCALE_MILLI};
use peregrinus_wire::{
    appearance_scheme, focus_cause, popup_dismiss, popup_side as wire_popup_side, Ack,
    AppMenuMessage, AppMenuPicked, Appearance, FrameBegin, GuestMessage, HostMessage, InputEvent,
    PixelFormat, PopupEvent, SceneOp, ShmSurfaceDesc, WireError, FEATURE_APPEARANCE,
    FEATURE_APP_MENU, FEATURE_GLYPH_RUN, FEATURE_POPUPS, FEATURE_SCENE_V2, FEATURE_TEXTURE_PERSP,
    MAX_RECORD_BYTES, MAX_SURFACE_DIM, MAX_TEXT_SIZE_MILLI, MIN_TEXT_SIZE_MILLI,
};
use sha2::{Digest, Sha256};

use crate::error::BridgeError;
use crate::forum_menu::ForumMenuClient;
use crate::pixel::{
    convert_to_rgba8, extract_subrect_r8, extract_subrect_rgba8, plan_horizontal_bands,
    HorizontalBand, TextureBudget, MAX_BAND_BYTES,
};
use crate::scene_v2::{
    srgb_to_linear_rgba, translate_fill_paint, NodeKind, WindowSceneV2State, MAX_V2_POPUPS_PER_CONN,
};
use crate::shm::{ShmSlotRing, MAX_RING_BUFFERS, MIN_RING_BUFFERS};
use crate::tabula::TabulaClient;
use crate::text::{self, TextState};

const MAX_EVENTS_PER_POLL: usize = 256;
const MAX_BLOBS_CACHED: usize = 4096;
const MAX_BLOB_TOTAL_BYTES: usize = 256 * 1024 * 1024;
const MAX_DISMISSED_POPUPS: usize = 64;
/// How often a lost connection to the bar's menu socket is tried again.
const FORUM_MENU_RETRY: Duration = Duration::from_secs(1);
/// Bit 27 XOR mask pairing an R8 glyph atlas slot with its RGBA8 colour-emoji twin.
/// `alloc_fresco_slot()` stays strictly `< COLOR_ATLAS_SLOT_BIT` so normal and twin
/// Fresco slot IDs occupy disjoint ranges.
const COLOR_ATLAS_SLOT_BIT: u32 = fresco_protocol::color_atlas_slot(0);

#[inline]
fn texture_format_bpp(format: TextureFormat) -> u64 {
    match format {
        TextureFormat::Rgba8UnormSrgb => 4,
        TextureFormat::R8Unorm => 1,
    }
}

/// Safe reader for guest physical/linear memory referenced by `SHM_SURFACE`.
pub trait GuestMemoryReader {
    fn read_guest(&self, gpa: u64, dst: &mut [u8]) -> Result<(), BridgeError>;
}

/// Simple bounded byte-buffer implementation of [`GuestMemoryReader`] for tests and
/// Track A mock guests.
#[derive(Debug, Default, Clone)]
pub struct SliceGuestMemory {
    pub bytes: Vec<u8>,
}

impl GuestMemoryReader for SliceGuestMemory {
    fn read_guest(&self, gpa: u64, dst: &mut [u8]) -> Result<(), BridgeError> {
        let start = usize::try_from(gpa).map_err(|_| BridgeError::Overflow("guest gpa"))?;
        let end = start
            .checked_add(dst.len())
            .ok_or(BridgeError::Overflow("guest gpa + len"))?;
        let src = self
            .bytes
            .get(start..end)
            .ok_or(BridgeError::Invalid("SHM_SURFACE segment out of guest memory bounds"))?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

/// Configuration for [`FrescoBridge`].
#[derive(Debug, Clone)]
pub struct FrescoBridgeConfig {
    pub title: String,
    pub client_decorations: bool,
    pub hidpi_aware: bool,
    pub translate_hid_to_evdev: bool,
}

impl Default for FrescoBridgeConfig {
    fn default() -> Self {
        Self {
            title: "Peregrinus".to_owned(),
            client_decorations: false,
            hidpi_aware: true,
            translate_hid_to_evdev: false,
        }
    }
}

#[derive(Debug, Clone)]
struct TiledSlotState {
    width: u32,
    height: u32,
    format: TextureFormat,
    bands: Vec<BandBinding>,
    /// Currently installed `ATRIUM_CORE_TEXTURE` placement rect `(x, y, width, height)`,
    /// or `None` when no texture node is currently installed for this slot.
    installed_rect: Option<(i32, i32, u32, u32)>,
}

#[derive(Debug, Clone)]
struct SlotPixelCache {
    width: u32,
    height: u32,
    format: TextureFormat,
    pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct BandBinding {
    band: HorizontalBand,
    fresco_slot_id: u32,
    fresco_node_id: u32,
    /// Whether `fresco_node_id` currently has an auto-installed `ATRIUM_CORE_TEXTURE` node.
    auto_node_installed: bool,
}

#[derive(Debug)]
struct GuestWindow {
    fresco_id: u32,
    logical_w: u32,
    logical_h: u32,
    scale_milli: u32,
    buffer_w: u32,
    buffer_h: u32,
    is_popup: bool,
    /// Parent guest window ID when `is_popup == true` (supports cascading submenus).
    parent_guest_window: Option<u32>,
    /// Guest slot_id -> bound Path A tile slots.
    slots: HashMap<u32, TiledSlotState>,
    /// Retained FEN1 v1/v2 scenegraph node & group state for this window.
    scene_v2: WindowSceneV2State,
    /// Guest slot_id -> format-tagged pixel shadow copy (bounded within TextureBudget)
    /// for incremental `SlotUpdateRegion` patches.
    slot_cache: HashMap<u32, SlotPixelCache>,
    active_frame: Option<FrameBegin>,
    pending_damage: Option<DamageRect>,
    /// Set when any scene node was mutated during the active frame so `End`
    /// presents the full window rather than scissoring to a surface damage rect.
    scene_ops_dirty: bool,
    /// Last node_id bound via `NODE_SET_SURFACE` per slot (when using explicit single-slot op).
    surface_nodes: HashMap<u32, u32>,
    /// Guest slot_id -> double/triple-buffered sealed SHM ring (`OP_SLOT_SET_SHM`).
    shm_rings: HashMap<u32, ShmSlotRing>,
    /// Guest slot_id -> currently installed `ATRIUM_CORE_TEXTURE` placement rect
    /// `(x, y, width, height)` for SHM slots in `shm_rings`.
    shm_installed_rects: HashMap<u32, (i32, i32, u32, u32)>,
}

fn union_damage(a: DamageRect, b: DamageRect) -> DamageRect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.x.saturating_add(a.w).max(b.x.saturating_add(b.w));
    let y1 = a.y.saturating_add(a.h).max(b.y.saturating_add(b.h));
    DamageRect {
        x: x0,
        y: y0,
        w: x1.saturating_sub(x0),
        h: y1.saturating_sub(y0),
    }
}

impl GuestWindow {
    /// Accumulate a window-space damage rect for the active frame unless scene
    /// ops have already forced a full `OP_WINDOW_PRESENT`.
    fn record_damage(&mut self, dmg: DamageRect) {
        if self.scene_ops_dirty {
            return;
        }
        self.pending_damage = Some(match self.pending_damage {
            Some(prev) => union_damage(prev, dmg),
            None => dmg,
        });
    }
}

#[derive(Debug, Default)]
struct BlobCache {
    entries: HashMap<[u8; 32], Vec<u8>>,
    order: VecDeque<[u8; 32]>,
    total_bytes: usize,
}

impl BlobCache {
    fn insert(&mut self, bytes: Vec<u8>) -> Result<[u8; 32], BridgeError> {
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(BridgeError::Invalid("blob exceeds MAX_RECORD_BYTES"));
        }
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        if self.entries.contains_key(&digest) {
            return Ok(digest);
        }
        while (self.total_bytes.saturating_add(bytes.len()) > MAX_BLOB_TOTAL_BYTES
            || self.entries.len() >= MAX_BLOBS_CACHED)
            && !self.order.is_empty()
        {
            if let Some(old_k) = self.order.pop_front() {
                if let Some(old_v) = self.entries.remove(&old_k) {
                    self.total_bytes = self.total_bytes.saturating_sub(old_v.len());
                }
            }
        }
        if self.total_bytes.saturating_add(bytes.len()) > MAX_BLOB_TOTAL_BYTES {
            return Err(BridgeError::Invalid("blob exceeds MAX_BLOB_TOTAL_BYTES"));
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.order.push_back(digest);
        self.entries.insert(digest, bytes);
        Ok(digest)
    }

    fn get(&self, hash: &[u8; 32]) -> Option<&[u8]> {
        self.entries.get(hash).map(Vec::as_slice)
    }
}

/// Outcome of a clipboard operation from the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOutcome {
    Forwarded,
    DeniedNoGesture,
    DeniedNoTabula,
}

/// Stateful FEN1 <-> Fresco Path A & Scenegraph v2 bridge.
pub struct FrescoBridge {
    fresco: FrescoConn,
    config: FrescoBridgeConfig,
    use_shm_slots: bool,
    shm_buffers: usize,
    force_light_only: bool,
    tabula: Option<TabulaClient>,
    forum_menu: Option<ForumMenuClient>,
    /// The menu socket whose connection was lost, and when to try it next.
    forum_menu_retry: Option<(std::path::PathBuf, Instant)>,
    /// The menus the guest published last, for the next connection.
    app_menu: Option<AppMenuMessage>,
    text: TextState,
    ledger: ActivationLedger,
    budget: TextureBudget,
    blobs: BlobCache,
    windows: HashMap<u32, GuestWindow>,
    fresco_to_guest: HashMap<u32, u32>,
    focused_guest_window: Option<u32>,
    active_frame_window: Option<u32>,
    /// Recently dismissed popup IDs (bounded FIFO, cap `MAX_DISMISSED_POPUPS`) used to
    /// drain in-flight `BEGIN..OP..END` frames and `POPUP_PLACE` records without creating
    /// zombie top-level windows.
    dismissed_popups: VecDeque<u32>,
    /// Active discarded-frame state `(window, epoch, version)` when an in-flight `BEGIN`
    /// targeted a recently dismissed popup ID.
    discarded_frame: Option<(u32, u64, u64)>,
    active_app_menu_window: Option<u32>,
    last_appearance: Option<AppearancePayload>,
    /// Mirror of private `fresco_client::Connection::default_window` for popup restoration.
    current_default_window: u16,
    /// Saved `default_window` while a popup `Begin..End` frame is active.
    saved_frame_default_window: Option<u16>,
    /// Fresco `window_id` that currently has an open `OP_SCENE_FRAME_BEGIN` bracket, if any.
    fresco_in_frame: Option<u32>,
    close_requested: Vec<u32>,
    last_popup_placed: Option<PopupPlacedEvent>,
    next_fresco_slot: u32,
    next_fresco_node: u32,
}

impl Drop for FrescoBridge {
    fn drop(&mut self) {
        self.abort_fresco_frame_best_effort();
        for fid in self.text.drain_for_close() {
            let _ = self.fresco.font_close(fid);
        }
    }
}

/// Overwrite sub-rectangle `[x, y, width, height]` of a `surf_w x surf_h` surface
/// (`bpp` bytes per pixel) with tightly-packed `src` pixels using bounds-checked row copies.
#[allow(clippy::too_many_arguments)]
fn blit_subrect_bpp(
    dst: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    bpp: usize,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    src: &[u8],
) -> Result<(), BridgeError> {
    let right = x.checked_add(width).ok_or(BridgeError::Overflow("x+w"))?;
    let bottom = y.checked_add(height).ok_or(BridgeError::Overflow("y+h"))?;
    if right > surf_w || bottom > surf_h {
        return Err(BridgeError::Invalid(
            "SlotUpdateRegion exceeds surface bounds",
        ));
    }
    let full_stride = usize::try_from(surf_w)
        .ok()
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("surf_w * bpp"))?;
    let patch_stride = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("width * bpp"))?;
    let x_bytes = usize::try_from(x)
        .ok()
        .and_then(|xi| xi.checked_mul(bpp))
        .ok_or(BridgeError::Overflow("x * bpp"))?;
    let y_usize = usize::try_from(y).map_err(|_| BridgeError::Overflow("y"))?;
    let height_usize = usize::try_from(height).map_err(|_| BridgeError::Overflow("height"))?;
    let expected_src_len = height_usize
        .checked_mul(patch_stride)
        .ok_or(BridgeError::Overflow("patch bytes"))?;
    if src.len() != expected_src_len {
        return Err(BridgeError::Invalid(
            "SlotUpdateRegion patch length mismatch",
        ));
    }
    for row in 0..height_usize {
        let dst_y = y_usize
            .checked_add(row)
            .ok_or(BridgeError::Overflow("y + row"))?;
        let dst_off = dst_y
            .checked_mul(full_stride)
            .and_then(|o| o.checked_add(x_bytes))
            .ok_or(BridgeError::Overflow("dst_off"))?;
        let dst_end = dst_off
            .checked_add(patch_stride)
            .ok_or(BridgeError::Overflow("dst_end"))?;
        let src_off = row
            .checked_mul(patch_stride)
            .ok_or(BridgeError::Overflow("src_off"))?;
        let src_end = src_off
            .checked_add(patch_stride)
            .ok_or(BridgeError::Overflow("src_end"))?;
        let dst_slice = dst
            .get_mut(dst_off..dst_end)
            .ok_or(BridgeError::Invalid("SlotUpdateRegion dst out of bounds"))?;
        let src_slice = src
            .get(src_off..src_end)
            .ok_or(BridgeError::Invalid("SlotUpdateRegion src out of bounds"))?;
        dst_slice.copy_from_slice(src_slice);
    }
    Ok(())
}

/// Overwrite sub-rectangle `[x, y, width, height]` of a `surf_w x surf_h` RGBA8
/// surface with tightly-packed `src` pixels using bounds-checked row copies.
#[allow(clippy::too_many_arguments)]
fn blit_subrect_rgba8(
    dst: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    src: &[u8],
) -> Result<(), BridgeError> {
    blit_subrect_bpp(dst, surf_w, surf_h, 4, x, y, width, height, src)
}

/// Overwrite sub-rectangle `[x, y, width, height]` of a `surf_w x surf_h` R8 (1 B/px)
/// surface with tightly-packed `src` pixels using bounds-checked row copies.
#[allow(clippy::too_many_arguments)]
fn blit_subrect_r8(
    dst: &mut [u8],
    surf_w: u32,
    surf_h: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    src: &[u8],
) -> Result<(), BridgeError> {
    blit_subrect_bpp(dst, surf_w, surf_h, 1, x, y, width, height, src)
}

impl FrescoBridge {
    /// Create a new Path A bridge around a connected `fresco_client::Connection`.
    pub fn new(fresco: FrescoConn, config: FrescoBridgeConfig) -> Self {
        Self {
            fresco,
            config,
            use_shm_slots: false,
            shm_buffers: MIN_RING_BUFFERS,
            force_light_only: false,
            tabula: None,
            forum_menu: None,
            forum_menu_retry: None,
            app_menu: None,
            text: TextState::new(),
            ledger: ActivationLedger::new(),
            budget: TextureBudget::new(),
            blobs: BlobCache::default(),
            windows: HashMap::new(),
            fresco_to_guest: HashMap::new(),
            focused_guest_window: None,
            active_frame_window: None,
            dismissed_popups: VecDeque::new(),
            discarded_frame: None,
            active_app_menu_window: None,
            last_appearance: None,
            current_default_window: 0,
            saved_frame_default_window: None,
            fresco_in_frame: None,
            close_requested: Vec::new(),
            last_popup_placed: None,
            next_fresco_slot: 1,
            next_fresco_node: 1,
        }
    }

    /// Attach a connected Tabula client for activation-gated clipboard forwarding.
    pub fn set_tabula(&mut self, tabula: TabulaClient) {
        self.tabula = Some(tabula);
    }

    /// Attach a connected Forum status-socket client for top-level app menu lifting.
    pub fn set_forum_menu(&mut self, forum_menu: ForumMenuClient) {
        self.forum_menu = Some(forum_menu);
    }

    /// Builder-style variant of [`Self::set_forum_menu`].
    pub fn with_forum_menu(mut self, forum_menu: ForumMenuClient) -> Self {
        self.forum_menu = Some(forum_menu);
        self
    }

    /// Whether an active Forum status-socket menu client is attached.
    pub fn has_forum_menu(&self) -> bool {
        self.forum_menu
            .as_ref()
            .is_some_and(ForumMenuClient::is_available)
    }

    /// The connection is gone, and with it the bar's copy of the menus. It is
    /// tried again each second, unless `forum-wm` denied it.
    fn lose_forum_menu(&mut self) {
        self.active_app_menu_window = None;
        let path = self.forum_menu.take().and_then(ForumMenuClient::retry_path);
        self.forum_menu_retry = path.map(|p| (p, Instant::now() + FORUM_MENU_RETRY));
    }

    /// Try the lost connection again when it is due, and publish the guest's
    /// menus on it: the guest sends them only when they change. `true` once
    /// it is back.
    fn retry_forum_menu(&mut self) -> bool {
        let Some((path, due)) = &mut self.forum_menu_retry else { return false };
        if Instant::now() < *due {
            return false;
        }
        *due = Instant::now() + FORUM_MENU_RETRY;
        let Some(mut client) = ForumMenuClient::try_connect_path(path) else { return false };
        if let Some(menu) = &self.app_menu {
            if client.set_app_menu(menu).is_err() {
                return false;
            }
            self.active_app_menu_window = Some(menu.window);
        }
        self.forum_menu = Some(client);
        self.forum_menu_retry = None;
        true
    }

    /// Force emitted `TAG_APPEARANCE.scheme` to `appearance_scheme::LIGHT` (`0`)
    /// regardless of `frescod`'s system appearance (`peregrinus.toml`: `appearance = "light-only"`).
    pub fn set_force_light_only(&mut self, force_light_only: bool) {
        self.force_light_only = force_light_only;
    }

    /// Builder-style variant of [`Self::set_force_light_only`].
    pub fn with_force_light_only(mut self, force_light_only: bool) -> Self {
        self.force_light_only = force_light_only;
        self
    }

    /// Whether `appearance = "light-only"` clamping is enabled.
    pub fn force_light_only(&self) -> bool {
        self.force_light_only
    }

    /// Total open font handles held on this connection (including duplicate opens).
    pub fn open_font_count(&self) -> usize {
        self.text.open_count()
    }

    /// Number of currently live popups on this connection.
    pub fn popup_count(&self) -> usize {
        self.windows.values().filter(|w| w.is_popup).count()
    }

    /// Retained `(node_count, group_count)` for `guest_window`, if open.
    pub fn window_scene_counts(&self, guest_window: u32) -> Option<(usize, usize)> {
        self.windows
            .get(&guest_window)
            .map(|w| (w.scene_v2.node_count(), w.scene_v2.group_count()))
    }

    /// True while a FEN1 `BEGIN..END` frame (normal or discarded-popup) is in progress.
    ///
    /// Stream loops must only poll asynchronous Fresco events at frame boundaries
    /// (`!bridge.has_active_frame()`) so an async `Event::PopupDismissed` never tears
    /// an active `BEGIN..OP..END` frame in half.
    pub fn has_active_frame(&self) -> bool {
        self.active_frame_window.is_some() || self.discarded_frame.is_some()
    }

    fn record_dismissed_popup(&mut self, popup_id: u32) {
        self.dismissed_popups.retain(|&id| id != popup_id);
        while self.dismissed_popups.len() >= MAX_DISMISSED_POPUPS {
            self.dismissed_popups.pop_front();
        }
        self.dismissed_popups.push_back(popup_id);
    }

    fn clear_dismissed_popup(&mut self, popup_id: u32) {
        self.dismissed_popups.retain(|&id| id != popup_id);
    }

    fn is_dismissed_popup(&self, popup_id: u32) -> bool {
        self.dismissed_popups.contains(&popup_id)
    }

    /// FEN1 v2 `host_features` bitmask advertised in `TAG_APPEARANCE` (`0x84`).
    ///
    /// Includes `FEATURE_APP_MENU` only when a live [`ForumMenuClient`] is attached.
    pub fn advertised_host_features(&self) -> u32 {
        let mut features = FEATURE_SCENE_V2
            | FEATURE_APPEARANCE
            | FEATURE_POPUPS
            | FEATURE_TEXTURE_PERSP
            | FEATURE_GLYPH_RUN;
        if self.has_forum_menu() {
            features |= FEATURE_APP_MENU;
        }
        features
    }

    /// Convert a Fresco [`AppearancePayload`] into a FEN1 v2 [`Appearance`] message,
    /// applying `force_light_only`, safe range clamping, and `advertised_host_features`.
    pub fn appearance_message(&self, payload: AppearancePayload) -> Appearance {
        let scheme = if self.force_light_only {
            appearance_scheme::LIGHT
        } else if payload.scheme <= appearance_scheme::LAST {
            payload.scheme
        } else {
            appearance_scheme::LIGHT
        };
        let text_size_milli = if payload.text_size_milli == 0
            || (MIN_TEXT_SIZE_MILLI..=MAX_TEXT_SIZE_MILLI).contains(&payload.text_size_milli)
        {
            payload.text_size_milli
        } else {
            1000
        };
        Appearance {
            scheme,
            high_contrast: payload.high_contrast,
            accent: payload.accent,
            text_size_milli,
            host_features: self.advertised_host_features(),
        }
    }

    /// Cache `payload` and write `HostMessage::Appearance` (`0x84`) to `guest_writer`.
    pub fn send_appearance<W: Write>(
        &mut self,
        payload: AppearancePayload,
        guest_writer: &mut W,
    ) -> Result<Appearance, BridgeError> {
        self.last_appearance = Some(payload);
        let msg = self.appearance_message(payload);
        HostMessage::Appearance(msg).write_to(guest_writer)?;
        flush_guest(guest_writer)?;
        Ok(msg)
    }

    /// Query `frescod` via `OP_APPEARANCE` and push the initial `TAG_APPEARANCE` (`0x84`)
    /// record (carrying `host_features`) to `guest_writer`.
    pub fn push_initial_appearance<W: Write>(
        &mut self,
        guest_writer: &mut W,
    ) -> Result<Appearance, BridgeError> {
        self.finish_fresco_frame()?;
        let payload = self.fresco.appearance()?;
        self.send_appearance(payload, guest_writer)
    }

    fn set_fresco_default_window(&mut self, win_u16: u16) {
        self.fresco.set_default_window(win_u16);
        self.current_default_window = win_u16;
    }

    /// Ensure an `OP_SCENE_FRAME_BEGIN` bracket is open for `fresco_id` without
    /// nesting duplicate begin/end pairs.
    fn ensure_fresco_frame(&mut self, fresco_id: u32) -> Result<bool, BridgeError> {
        let win_u16 = u16::try_from(fresco_id)
            .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
        if self.fresco_in_frame == Some(fresco_id) {
            self.set_fresco_default_window(win_u16);
            return Ok(false);
        }
        if self.fresco_in_frame.is_some() {
            self.finish_fresco_frame()?;
        }
        self.set_fresco_default_window(win_u16);
        self.fresco.scene_frame_begin()?;
        self.fresco_in_frame = Some(fresco_id);
        Ok(true)
    }

    /// Close any open `OP_SCENE_FRAME_BEGIN` bracket and uncork the Aqueduct stream.
    fn finish_fresco_frame(&mut self) -> Result<(), BridgeError> {
        let Some(fresco_id) = self.fresco_in_frame.take() else {
            return Ok(());
        };
        let win_u16 = u16::try_from(fresco_id)
            .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
        self.set_fresco_default_window(win_u16);
        self.fresco.scene_frame_end()?;
        Ok(())
    }

    /// Best-effort uncork/close of any open Fresco frame on error cleanup paths.
    fn abort_fresco_frame_best_effort(&mut self) {
        if let Some(fresco_id) = self.fresco_in_frame.take() {
            if let Ok(win_u16) = u16::try_from(fresco_id) {
                self.set_fresco_default_window(win_u16);
            }
            let _ = self.fresco.scene_frame_end();
        }
    }

    /// Tear down active FEN1 frame bookkeeping, uncorking Fresco and restoring
    /// `default_window` if the frame targeted a popup.
    fn abort_active_frame(&mut self) {
        self.abort_fresco_frame_best_effort();
        if let Some(prev) = self.saved_frame_default_window.take() {
            self.set_fresco_default_window(prev);
        }
        self.discarded_frame = None;
        if let Some(guest_win) = self.active_frame_window.take() {
            if let Some(w) = self.windows.get_mut(&guest_win) {
                w.active_frame = None;
                w.pending_damage = None;
                w.scene_ops_dirty = false;
            }
        }
    }

    fn active_frame_has_feature(&self, guest_window: u32, flag: u32) -> bool {
        self.windows
            .get(&guest_window)
            .and_then(|w| w.active_frame)
            .is_some_and(|fb| (fb.features & flag) != 0)
    }

    fn active_frame_is_scene_v2(&self, guest_window: u32) -> bool {
        self.active_frame_has_feature(guest_window, FEATURE_SCENE_V2)
    }

    fn active_frame_has_glyph_run(&self, guest_window: u32) -> bool {
        self.active_frame_has_feature(guest_window, FEATURE_GLYPH_RUN)
    }

    fn active_frame_has_texture_persp(&self, guest_window: u32) -> bool {
        self.active_frame_has_feature(guest_window, FEATURE_TEXTURE_PERSP)
    }

    pub fn texture_used_bytes(&self) -> u64 {
        self.budget.used_bytes()
    }

    pub fn focused_window(&self) -> Option<u32> {
        self.focused_guest_window
    }

    pub fn ledger(&self) -> &ActivationLedger {
        &self.ledger
    }

    pub fn ledger_mut(&mut self) -> &mut ActivationLedger {
        &mut self.ledger
    }

    pub fn take_close_requests(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.close_requested)
    }

    pub fn fresco_window_id(&self, guest_window: u32) -> Option<u32> {
        self.windows.get(&guest_window).map(|w| w.fresco_id)
    }

    /// Ensure a top-level Fresco window exists for `guest_window`.
    pub fn ensure_window(
        &mut self,
        guest_window: u32,
        width: u32,
        height: u32,
    ) -> Result<u32, BridgeError> {
        if let Some(w) = self.windows.get(&guest_window) {
            return Ok(w.fresco_id);
        }
        self.finish_fresco_frame()?;
        let w = width.clamp(1, MAX_SURFACE_DIM);
        let h = height.clamp(1, MAX_SURFACE_DIM);
        let hints = WindowHints {
            server_decorations: Some(!self.config.client_decorations),
            ..Default::default()
        };
        let fresco_id = self
            .fresco
            .window_create(w, h, self.config.title.clone(), hints)?;
        self.current_default_window = u16::try_from(fresco_id).unwrap_or(0);
        let scale = self.fresco.window_scale(fresco_id);
        let scale_milli = if scale.is_finite() && scale > 0.0 {
            (scale * 1000.0).round() as u32
        } else {
            DEFAULT_SCALE_MILLI
        };
        let (buf_w, buf_h) = peregrinus_input::size_in_device_px(w, h, scale_milli);
        self.windows.insert(
            guest_window,
            GuestWindow {
                fresco_id,
                logical_w: w,
                logical_h: h,
                scale_milli,
                buffer_w: buf_w,
                buffer_h: buf_h,
                is_popup: false,
                parent_guest_window: None,
                slots: HashMap::new(),
                scene_v2: WindowSceneV2State::new(),
                slot_cache: HashMap::new(),
                active_frame: None,
                pending_damage: None,
                scene_ops_dirty: false,
                surface_nodes: HashMap::new(),
                shm_rings: HashMap::new(),
                shm_installed_rects: HashMap::new(),
            },
        );
        self.fresco_to_guest.insert(fresco_id, guest_window);
        Ok(fresco_id)
    }

    /// Update a window's title via `OP_WINDOW_SET_TITLE`.
    pub fn set_window_title(&mut self, guest_window: u32, title: &str) -> Result<(), BridgeError> {
        let fresco_id = self
            .windows
            .get(&guest_window)
            .map(|w| w.fresco_id)
            .ok_or(BridgeError::Invalid("unknown guest window for set_title"))?;
        self.fresco.window_set_title(fresco_id, title)?;
        Ok(())
    }

    /// Create an anchored Fresco pop-up window (`OP_POPUP_CREATE`) for `guest_popup`.
    ///
    /// Coordinates (`anchor`, `width`, `height`) are in parent logical points.
    #[allow(clippy::too_many_arguments)]
    pub fn create_popup(
        &mut self,
        guest_popup: u32,
        parent_guest_window: u32,
        anchor: [f32; 4],
        side: u8,
        align: u8,
        width: u32,
        height: u32,
        grab: bool,
    ) -> Result<u32, BridgeError> {
        if self.popup_count() >= MAX_V2_POPUPS_PER_CONN {
            return Err(BridgeError::Invalid(
                "popup count exceeds MAX_V2_POPUPS_PER_CONN",
            ));
        }
        if self.windows.contains_key(&guest_popup) {
            return Err(BridgeError::Invalid(
                "popup_id collides with existing window or popup",
            ));
        }
        let (parent_fresco, parent_scale) = self
            .windows
            .get(&parent_guest_window)
            .map(|w| (w.fresco_id, w.scale_milli))
            .ok_or(BridgeError::Invalid("unknown parent guest window for popup"))?;
        if side > popup_side::LEFT || align > popup_align::END {
            return Err(BridgeError::Invalid("invalid popup side or align"));
        }
        let w = width.clamp(1, MAX_SURFACE_DIM);
        let h = height.clamp(1, MAX_SURFACE_DIM);
        self.finish_fresco_frame()?;
        let fresco_id = self
            .fresco
            .popup_create(parent_fresco, anchor, side, align, w, h, grab)?;
        let scale = self.fresco.window_scale(fresco_id);
        let scale_milli = if scale.is_finite() && scale > 0.0 {
            (scale * 1000.0).round() as u32
        } else if parent_scale > 0 {
            parent_scale
        } else {
            DEFAULT_SCALE_MILLI
        };
        let (buf_w, buf_h) = peregrinus_input::size_in_device_px(w, h, scale_milli);
        self.clear_dismissed_popup(guest_popup);
        self.windows.insert(
            guest_popup,
            GuestWindow {
                fresco_id,
                logical_w: w,
                logical_h: h,
                scale_milli,
                buffer_w: buf_w,
                buffer_h: buf_h,
                is_popup: true,
                parent_guest_window: Some(parent_guest_window),
                slots: HashMap::new(),
                scene_v2: WindowSceneV2State::new(),
                slot_cache: HashMap::new(),
                active_frame: None,
                pending_damage: None,
                scene_ops_dirty: false,
                surface_nodes: HashMap::new(),
                shm_rings: HashMap::new(),
                shm_installed_rects: HashMap::new(),
            },
        );
        self.fresco_to_guest.insert(fresco_id, guest_popup);
        Ok(fresco_id)
    }

    /// Reposition or show an existing popup (`OP_POPUP_PLACE`).
    ///
    /// Coordinates (`anchor`, `width`, `height`) are in parent logical points.
    pub fn place_popup(
        &mut self,
        guest_popup: u32,
        anchor: [f32; 4],
        side: u8,
        align: u8,
        width: u32,
        height: u32,
    ) -> Result<(), BridgeError> {
        if side > popup_side::LEFT || align > popup_align::END {
            return Err(BridgeError::Invalid("invalid popup side or align"));
        }
        let w = self
            .windows
            .get(&guest_popup)
            .ok_or(BridgeError::Invalid("unknown guest popup"))?;
        if !w.is_popup {
            return Err(BridgeError::Invalid("window is not a popup"));
        }
        let fresco_id = w.fresco_id;
        let clamped_w = width.clamp(1, MAX_SURFACE_DIM);
        let clamped_h = height.clamp(1, MAX_SURFACE_DIM);
        self.finish_fresco_frame()?;
        self.fresco
            .popup_place(fresco_id, anchor, side, align, clamped_w, clamped_h)?;
        if let Some(w) = self.windows.get_mut(&guest_popup) {
            let (buf_w, buf_h) =
                peregrinus_input::size_in_device_px(clamped_w, clamped_h, w.scale_milli);
            w.logical_w = clamped_w;
            w.logical_h = clamped_h;
            w.buffer_w = buf_w;
            w.buffer_h = buf_h;
        }
        Ok(())
    }

    /// Destroy `root_guest_id` and any descendant popups (children before parent),
    /// releasing Fresco resources, texture budget, activation tokens, and scene state.
    ///
    /// Returns the guest window/popup IDs that were removed from `self.windows`.
    fn destroy_window_and_descendants(
        &mut self,
        root_guest_id: u32,
    ) -> Result<Vec<u32>, BridgeError> {
        if !self.windows.contains_key(&root_guest_id) {
            return Ok(Vec::new());
        }
        let max_nodes = self.windows.len();
        let mut to_close = Vec::with_capacity(max_nodes.min(MAX_V2_POPUPS_PER_CONN + 1));
        to_close.push(root_guest_id);
        let mut idx = 0usize;
        while idx < to_close.len() && to_close.len() < max_nodes {
            let parent_id = to_close[idx];
            idx += 1;
            for (&cid, cw) in &self.windows {
                if cw.is_popup
                    && cw.parent_guest_window == Some(parent_id)
                    && !to_close.contains(&cid)
                {
                    to_close.push(cid);
                    if to_close.len() >= max_nodes {
                        break;
                    }
                }
            }
        }
        // Destroy leaf popups before their parent.
        to_close.reverse();

        // Abort any open scene frame belonging to any window in the closing
        // subtree before destroying descendants so `OP_SCENE_FRAME_END`
        // precedes every `OP_WINDOW_DESTROY` and uncorks the Aqueduct stream.
        if self
            .active_frame_window
            .is_some_and(|active| to_close.contains(&active))
            || self.fresco_in_frame.is_some_and(|fid| {
                to_close
                    .iter()
                    .any(|id| self.windows.get(id).is_some_and(|w| w.fresco_id == fid))
            })
        {
            self.abort_active_frame();
        }

        let mut destroyed = Vec::with_capacity(to_close.len());
        for id in to_close {
            if self.app_menu.as_ref().is_some_and(|m| m.window == id) {
                self.app_menu = None;
            }
            if self.active_app_menu_window == Some(id) {
                self.active_app_menu_window = None;
                if let Some(ref mut client) = self.forum_menu {
                    if client.clear_app_menu().is_err() {
                        self.lose_forum_menu();
                    }
                }
            }
            if let Some(w) = self.windows.remove(&id) {
                if self.fresco_in_frame == Some(w.fresco_id) {
                    self.abort_fresco_frame_best_effort();
                }
                self.fresco_to_guest.remove(&w.fresco_id);
                self.budget.release_window(w.fresco_id);
                self.ledger.clear_window(id);
                if self.focused_guest_window == Some(id) {
                    self.focused_guest_window = None;
                }
                if u16::try_from(w.fresco_id).ok() == Some(self.current_default_window) {
                    self.set_fresco_default_window(0);
                }
                destroyed.push(id);
                self.fresco.window_destroy(w.fresco_id)?;
            }
        }
        Ok(destroyed)
    }

    pub fn last_popup_placed(&self) -> Option<PopupPlacedEvent> {
        self.last_popup_placed
    }

    fn alloc_fresco_slot(&mut self) -> Result<u32, BridgeError> {
        let id = self.next_fresco_slot;
        if id >= COLOR_ATLAS_SLOT_BIT {
            return Err(BridgeError::Overflow(
                "fresco slot id exceeds twin-pairing range",
            ));
        }
        self.next_fresco_slot = id
            .checked_add(1)
            .ok_or(BridgeError::Overflow("fresco slot id"))?;
        Ok(id)
    }

    /// Look up the single-band Fresco slot ID of `guest_slot ^ COLOR_ATLAS_SLOT_BIT`
    /// in the same `guest_window`, if already bound.
    fn lookup_twin_single_band_fslot(&self, guest_window: u32, guest_slot: u32) -> Option<u32> {
        let twin_guest = fresco_protocol::color_atlas_slot(guest_slot);
        let w = self.windows.get(&guest_window)?;
        if let Some(tiled) = w.slots.get(&twin_guest) {
            if tiled.bands.len() == 1 {
                return Some(tiled.bands[0].fresco_slot_id);
            }
        }
        if let Some(ring) = w.shm_rings.get(&twin_guest) {
            return Some(ring.fresco_slot_id);
        }
        None
    }

    /// True if `guest_slot ^ COLOR_ATLAS_SLOT_BIT` is currently bound in `guest_window`
    /// as a single-band `R8Unorm` glyph atlas. Used to keep the paired RGBA8 color-emoji
    /// atlas on `TiledSlotState` + `slot_cache` so incremental `SlotUpdateRegion` works
    /// even when `use_shm_slots = true`.
    fn twin_is_r8_atlas(&self, guest_window: u32, guest_slot: u32) -> bool {
        let twin_guest = fresco_protocol::color_atlas_slot(guest_slot);
        self.windows
            .get(&guest_window)
            .and_then(|w| w.slots.get(&twin_guest))
            .is_some_and(|t| t.format == TextureFormat::R8Unorm && t.bands.len() == 1)
    }

    /// Choose the Fresco slot ID for a single-band binding of `guest_slot`, preserving
    /// the XOR involution `color_atlas_slot(r8_fslot) == rgba_fslot` whenever its twin
    /// `guest_slot ^ COLOR_ATLAS_SLOT_BIT` is already bound in `guest_window`.
    fn resolve_single_band_fslot(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        existing_single_fslot: Option<u32>,
    ) -> Result<u32, BridgeError> {
        if let Some(twin_fslot) = self.lookup_twin_single_band_fslot(guest_window, guest_slot) {
            return Ok(fresco_protocol::color_atlas_slot(twin_fslot));
        }
        if let Some(existing) = existing_single_fslot {
            return Ok(existing);
        }
        self.alloc_fresco_slot()
    }

    fn alloc_fresco_node(&mut self) -> Result<u32, BridgeError> {
        let id = self.next_fresco_node;
        self.next_fresco_node = self
            .next_fresco_node
            .checked_add(1)
            .ok_or(BridgeError::Overflow("fresco node id"))?;
        Ok(id)
    }

    /// Enable or disable zero-copy sealed `memfd` slots (`OP_SLOT_SET_SHM` /
    /// `EV_SLOT_RELEASED`) with `buffers` ring depth (clamped to `2..=3`).
    pub fn set_shm_slots(&mut self, enabled: bool, buffers: usize) {
        self.use_shm_slots = enabled;
        self.shm_buffers = buffers.clamp(MIN_RING_BUFFERS, MAX_RING_BUFFERS);
    }

    pub fn shm_ring_in_flight(&self, guest_window: u32, guest_slot: u32) -> Option<usize> {
        self.windows
            .get(&guest_window)
            .and_then(|w| w.shm_rings.get(&guest_slot))
            .map(|r| r.in_flight_count())
    }

    pub fn shm_ring_bytes(&self, guest_window: u32, guest_slot: u32) -> Option<u64> {
        self.windows
            .get(&guest_window)
            .and_then(|w| w.shm_rings.get(&guest_slot))
            .map(|r| r.total_bytes())
    }

    /// Upload and bind an RGBA8 surface via zero-copy double/triple-buffered
    /// sealed `memfd` (`OP_SLOT_SET_SHM` + `EV_SLOT_RELEASED`), enforcing
    /// `MAX_TEXTURE_BYTES = 96 MiB` accounting across all ring buffers.
    pub fn upload_rgba_shm_surface(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        damage: Option<DamageRect>,
    ) -> Result<(), BridgeError> {
        self.upload_rgba_shm_surface_inner(
            guest_window,
            guest_slot,
            width,
            height,
            &rgba,
            damage,
            true,
        )
    }

    fn slot_budget_bytes(&self, guest_window: u32, guest_slot: u32) -> u64 {
        self.windows
            .get(&guest_window)
            .map(|w| {
                if let Some(r) = w.shm_rings.get(&guest_slot) {
                    r.total_bytes()
                } else if let Some(t) = w.slots.get(&guest_slot) {
                    u64::from(t.width)
                        .saturating_mul(u64::from(t.height))
                        .saturating_mul(texture_format_bpp(t.format))
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }

    fn restore_slot_budget(&mut self, fresco_id: u32, guest_slot: u32, prev_bytes: u64) {
        if prev_bytes == 0 {
            self.budget.release(fresco_id, guest_slot);
        } else {
            let _ = self.budget.reserve(fresco_id, guest_slot, prev_bytes);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_rgba_shm_surface_inner(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        width: u32,
        height: u32,
        rgba: &[u8],
        damage: Option<DamageRect>,
        install_default_node: bool,
    ) -> Result<(), BridgeError> {
        let expected_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|p| p.checked_mul(4))
            .ok_or(BridgeError::Overflow("w * h * 4"))?;
        if rgba.len() != expected_len {
            return Err(BridgeError::Invalid("RGBA buffer length mismatch"));
        }
        if let Some(d) = damage {
            if d.w == 0
                || d.h == 0
                || d.x.checked_add(d.w).is_none_or(|r| r > width)
                || d.y.checked_add(d.h).is_none_or(|b| b > height)
            {
                return Err(BridgeError::Invalid("damage rect exceeds SHM surface"));
            }
        }

        let fresco_id = self.ensure_window(guest_window, width, height)?;
        let stale_tiled_bands: Vec<BandBinding> = self
            .windows
            .get(&guest_window)
            .and_then(|w| w.slots.get(&guest_slot))
            .map(|t| t.bands.clone())
            .unwrap_or_default();
        let prev_budget_bytes = self.slot_budget_bytes(guest_window, guest_slot);
        let slot_existed = self.windows.get(&guest_window).is_some_and(|w| {
            w.shm_rings.contains_key(&guest_slot) || w.slots.contains_key(&guest_slot)
        });
        let need_new_ring = match self
            .windows
            .get(&guest_window)
            .and_then(|w| w.shm_rings.get(&guest_slot))
        {
            Some(r) if r.width == width && r.height == height => None,
            Some(old) => Some((old.fresco_slot_id, old.fresco_node_id)),
            None => {
                let fslot = self.resolve_single_band_fslot(guest_window, guest_slot, None)?;
                let fnode = self.alloc_fresco_node()?;
                Some((fslot, fnode))
            }
        };
        // Reserve budget & allocate new ring before retiring stale tiled bands so
        // budget failures leave the prior tiled backing completely intact.
        if let Some((fslot, fnode)) = need_new_ring {
            let buf_count = self
                .shm_buffers
                .clamp(MIN_RING_BUFFERS, MAX_RING_BUFFERS);
            let ring = match ShmSlotRing::allocate(
                &mut self.budget,
                fresco_id,
                guest_slot,
                fslot,
                fnode,
                width,
                height,
                buf_count,
            ) {
                Ok(ring) => ring,
                Err(e) => {
                    self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
                    return Err(e);
                }
            };
            if let Some(w) = self.windows.get_mut(&guest_window) {
                w.shm_rings.insert(guest_slot, ring);
            }
        }

        let (fslot, fnode, frame_bytes, buffer_index, seq, raw_fd, prev_installed_rect) = {
            let w = self
                .windows
                .get_mut(&guest_window)
                .ok_or(BridgeError::Invalid("missing guest window"))?;
            let prev_rect = w.shm_installed_rects.get(&guest_slot).copied();
            let ring = w
                .shm_rings
                .get_mut(&guest_slot)
                .ok_or(BridgeError::Invalid("missing SHM ring"))?;
            let (bi, sq, fd) = ring.write_next(rgba)?;
            (
                ring.fresco_slot_id,
                ring.fresco_node_id,
                ring.frame_bytes,
                bi,
                sq,
                fd,
                prev_rect,
            )
        };
        let had_auto_node = prev_installed_rect.is_some();

        let owns_frame = self.active_frame_window.is_none();
        if let Err(e) = self.ensure_fresco_frame(fresco_id) {
            if !stale_tiled_bands.is_empty() {
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    w.shm_rings.remove(&guest_slot);
                }
                self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
            } else if let Some(ring) = self
                .windows
                .get_mut(&guest_window)
                .and_then(|w| w.shm_rings.get_mut(&guest_slot))
            {
                ring.cancel_in_flight(buffer_index, seq);
            }
            return Err(e);
        }
        let res = (|| -> Result<(), BridgeError> {
            for stale in &stale_tiled_bands {
                if stale.auto_node_installed {
                    self.fresco.scene_node_clear(stale.fresco_node_id)?;
                }
                if stale.fresco_slot_id != fslot {
                    self.fresco.slot_clear(stale.fresco_slot_id)?;
                }
            }
            self.fresco.slot_set_shm(
                &SlotSetShmPayload {
                    slot_id: fslot,
                    buffer_index,
                    seq,
                    kind: SlotKind::Texture(TextureDesc {
                        width,
                        height,
                        format: TextureFormat::Rgba8UnormSrgb,
                    }),
                    byte_len: frame_bytes,
                    damage: if need_new_ring.is_some() {
                        None
                    } else {
                        damage.map(|d| [d.x, d.y, d.w, d.h])
                    },
                },
                raw_fd,
            )?;
            if install_default_node {
                self.fresco.scene_node_texture(
                    fnode,
                    TextureParams {
                        x: 0.0,
                        y: 0.0,
                        w: width as f32,
                        h: height as f32,
                        slot_id: fslot,
                    },
                )?;
            } else if had_auto_node {
                self.fresco.scene_node_clear(fnode)?;
            }
            Ok(())
        })();
        let end_res = if owns_frame {
            self.finish_fresco_frame()
        } else {
            if res.is_err() {
                self.abort_fresco_frame_best_effort();
            }
            Ok(())
        };
        if res.is_err() || end_res.is_err() {
            if !stale_tiled_bands.is_empty() {
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    w.shm_rings.remove(&guest_slot);
                }
                self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
            } else if let Some(ring) = self
                .windows
                .get_mut(&guest_window)
                .and_then(|w| w.shm_rings.get_mut(&guest_slot))
            {
                ring.cancel_in_flight(buffer_index, seq);
            }
        }
        res?;
        end_res?;

        let new_installed_rect = if install_default_node {
            Some((0, 0, width, height))
        } else {
            None
        };
        let placement_mutated = !stale_tiled_bands.is_empty()
            || match (prev_installed_rect, new_installed_rect) {
                (Some(prev), Some(new)) => prev != new,
                (Some(_), None) | (None, None) => true,
                (None, Some(_)) => slot_existed,
            };
        if let Some(w) = self.windows.get_mut(&guest_window) {
            w.slots.remove(&guest_slot);
            w.slot_cache.remove(&guest_slot);
            if !stale_tiled_bands.is_empty() {
                w.surface_nodes.remove(&guest_slot);
            }
            if let Some(rect) = new_installed_rect {
                w.shm_installed_rects.insert(guest_slot, rect);
            } else {
                w.shm_installed_rects.remove(&guest_slot);
            }
            if placement_mutated {
                w.scene_ops_dirty = true;
                w.pending_damage = None;
            } else {
                // Any newly allocated or resized SHM ring uploaded full pixel contents
                // (`SlotSetShmPayload.damage = None`), so present damage must cover the
                // full surface `(0, 0, width, height)` even when
                // `prev_installed_rect == new_installed_rect` (for example after a live
                // resize stretch/shrink via `NodeSetSurface`).
                let eff_damage = if need_new_ring.is_some() {
                    DamageRect {
                        x: 0,
                        y: 0,
                        w: width,
                        h: height,
                    }
                } else {
                    damage.unwrap_or(DamageRect {
                        x: 0,
                        y: 0,
                        w: width,
                        h: height,
                    })
                };
                w.record_damage(eff_damage);
            }
        }
        Ok(())
    }

    /// Upload and bind an RGBA8 surface to `guest_slot` inside `guest_window`.
    ///
    /// Routes through zero-copy `OP_SLOT_SET_SHM` when `config.use_shm_slots` is
    /// enabled; otherwise tiles `> MAX_BAND_BYTES` into Path A `upload_blob` bands.
    pub fn upload_rgba_surface(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        width: u32,
        height: u32,
        mut rgba: Vec<u8>,
        damage: Option<DamageRect>,
    ) -> Result<(), BridgeError> {
        self.upload_rgba_surface_inner(
            guest_window,
            guest_slot,
            width,
            height,
            &mut rgba,
            damage,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_rgba_surface_inner(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        width: u32,
        height: u32,
        rgba: &mut Vec<u8>,
        damage: Option<DamageRect>,
        install_default_node: bool,
    ) -> Result<(), BridgeError> {
        if self.use_shm_slots && !self.twin_is_r8_atlas(guest_window, guest_slot) {
            return self.upload_rgba_shm_surface_inner(
                guest_window,
                guest_slot,
                width,
                height,
                rgba.as_slice(),
                damage,
                install_default_node,
            );
        }
        let expected_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|p| p.checked_mul(4))
            .ok_or(BridgeError::Overflow("w * h * 4"))?;
        if rgba.len() != expected_len {
            return Err(BridgeError::Invalid("RGBA buffer length mismatch"));
        }

        let fresco_id = self.ensure_window(guest_window, width, height)?;
        let planned = plan_horizontal_bands(width, height, MAX_BAND_BYTES)?;
        let prev_budget_bytes = self.slot_budget_bytes(guest_window, guest_slot);
        self.budget
            .reserve(fresco_id, guest_slot, expected_len as u64)?;

        let existing = self
            .windows
            .get(&guest_window)
            .and_then(|w| w.slots.get(&guest_slot))
            .cloned();
        let stale_shm = self.windows.get(&guest_window).and_then(|w| {
            w.shm_rings.get(&guest_slot).map(|r| {
                (
                    r.fresco_slot_id,
                    r.fresco_node_id,
                    w.shm_installed_rects.contains_key(&guest_slot),
                )
            })
        });

        let expected_installed_rect = if install_default_node {
            Some((0, 0, width, height))
        } else {
            None
        };
        let can_damage_update = stale_shm.is_none()
            && matches!(
                (&existing, damage),
                (Some(ex), Some(d))
                    if ex.width == width
                        && ex.height == height
                        && ex.format == TextureFormat::Rgba8UnormSrgb
                        && ex.bands.len() == planned.len()
                        && ex.bands.iter().all(|b| b.auto_node_installed == install_default_node)
                        && ex.installed_rect == expected_installed_rect
                        && d.w > 0
                        && d.h > 0
                        && d.x.checked_add(d.w).is_some_and(|r| r <= width)
                        && d.y.checked_add(d.h).is_some_and(|b| b <= height)
            );

        let win_u16 = u16::try_from(fresco_id)
            .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
        self.set_fresco_default_window(win_u16);

        if can_damage_update {
            let ex = existing.as_ref().ok_or(BridgeError::Invalid("missing slot"))?;
            let dmg = damage.ok_or(BridgeError::Invalid("missing damage"))?;
            let dmg_y_end = dmg.y + dmg.h;
            for b in &ex.bands {
                let band_y0 = b.band.y;
                let band_y1 = b.band.y + b.band.height;
                let iy0 = dmg.y.max(band_y0);
                let iy1 = dmg_y_end.min(band_y1);
                if iy0 >= iy1 {
                    continue;
                }
                let local_y = iy0 - band_y0;
                let local_h = iy1 - iy0;
                // Sub-slice vertically if a single damaged region across a band exceeds MAX_BAND_BYTES.
                let row_bytes = usize::try_from(dmg.w)
                    .ok()
                    .and_then(|w| w.checked_mul(4))
                    .ok_or(BridgeError::Overflow("dmg.w * 4"))?;
                let max_rows = (MAX_BAND_BYTES / row_bytes.max(1)).max(1) as u32;
                let mut cur_y = 0u32;
                while cur_y < local_h {
                    let chunk_h = (local_h - cur_y).min(max_rows);
                    let sub = extract_subrect_rgba8(
                        rgba,
                        width,
                        height,
                        dmg.x,
                        iy0 + cur_y,
                        dmg.w,
                        chunk_h,
                    )?;
                    self.fresco.slot_update_region(
                        b.fresco_slot_id,
                        dmg.x,
                        local_y + cur_y,
                        dmg.w,
                        chunk_h,
                        sub,
                    )?;
                    cur_y += chunk_h;
                }
            }
            if let Some(w) = self.windows.get_mut(&guest_window) {
                w.slot_cache.insert(
                    guest_slot,
                    SlotPixelCache {
                        width,
                        height,
                        format: TextureFormat::Rgba8UnormSrgb,
                        pixels: std::mem::take(rgba),
                    },
                );
                if install_default_node {
                    w.record_damage(dmg);
                } else {
                    w.scene_ops_dirty = true;
                    w.pending_damage = None;
                }
            }
            return Ok(());
        }

        // Full bind (initial upload or dimension change). Reuse existing slot/node IDs where
        // available, while honouring color-emoji twin-slot pairing for single-band uploads.
        let mut new_bindings = Vec::with_capacity(planned.len());
        let slot_existed = existing.is_some() || stale_shm.is_some();
        let prev_installed_rect = existing.as_ref().and_then(|e| e.installed_rect);
        let old_bands = existing.map(|e| e.bands).unwrap_or_default();

        let single_band_target_slot = if planned.len() == 1 {
            let existing_single = (old_bands.len() == 1).then(|| old_bands[0].fresco_slot_id);
            match self.resolve_single_band_fslot(guest_window, guest_slot, existing_single) {
                Ok(id) => Some(id),
                Err(e) => {
                    self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
                    return Err(e);
                }
            }
        } else {
            None
        };

        let owns_frame = self.active_frame_window.is_none();
        if let Err(e) = self.ensure_fresco_frame(fresco_id) {
            self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
            return Err(e);
        }
        let res = (|| -> Result<(), BridgeError> {
            if let Some((old_slot, old_node, old_auto)) = stale_shm {
                if old_auto {
                    self.fresco.scene_node_clear(old_node)?;
                }
                if single_band_target_slot != Some(old_slot) {
                    self.fresco.slot_clear(old_slot)?;
                }
            }
            if let Some(target_slot) = single_band_target_slot {
                let band = planned[0];
                let (node_id, prev_auto, stale_start_idx) = match old_bands.first() {
                    Some(prev) if prev.fresco_slot_id == target_slot => {
                        (prev.fresco_node_id, prev.auto_node_installed, 1usize)
                    }
                    _ => (self.alloc_fresco_node()?, false, 0usize),
                };
                for stale in &old_bands[stale_start_idx..] {
                    if stale.auto_node_installed {
                        self.fresco.scene_node_clear(stale.fresco_node_id)?;
                    }
                    if stale.fresco_slot_id != target_slot {
                        self.fresco.slot_clear(stale.fresco_slot_id)?;
                    }
                }
                let slice = rgba
                    .get(band.byte_offset..band.byte_offset + band.byte_len)
                    .ok_or(BridgeError::Invalid("band slice out of bounds"))?;
                let hash = self.fresco.upload_blob(slice)?;
                self.fresco.slot_set_texture(
                    target_slot,
                    hash,
                    width,
                    band.height,
                    TextureFormat::Rgba8UnormSrgb,
                )?;
                if install_default_node {
                    self.fresco.scene_node_texture(
                        node_id,
                        TextureParams {
                            x: 0.0,
                            y: band.y as f32,
                            w: width as f32,
                            h: band.height as f32,
                            slot_id: target_slot,
                        },
                    )?;
                } else if prev_auto {
                    self.fresco.scene_node_clear(node_id)?;
                }
                new_bindings.push(BandBinding {
                    band,
                    fresco_slot_id: target_slot,
                    fresco_node_id: node_id,
                    auto_node_installed: install_default_node,
                });
            } else {
                for (idx, band) in planned.iter().enumerate() {
                    let (slot_id, node_id, prev_auto) = match old_bands.get(idx) {
                        Some(prev) => (
                            prev.fresco_slot_id,
                            prev.fresco_node_id,
                            prev.auto_node_installed,
                        ),
                        None => (self.alloc_fresco_slot()?, self.alloc_fresco_node()?, false),
                    };
                    let slice = rgba
                        .get(band.byte_offset..band.byte_offset + band.byte_len)
                        .ok_or(BridgeError::Invalid("band slice out of bounds"))?;
                    let hash = self.fresco.upload_blob(slice)?;
                    self.fresco.slot_set_texture(
                        slot_id,
                        hash,
                        width,
                        band.height,
                        TextureFormat::Rgba8UnormSrgb,
                    )?;
                    if install_default_node {
                        self.fresco.scene_node_texture(
                            node_id,
                            TextureParams {
                                x: 0.0,
                                y: band.y as f32,
                                w: width as f32,
                                h: band.height as f32,
                                slot_id,
                            },
                        )?;
                    } else if prev_auto {
                        self.fresco.scene_node_clear(node_id)?;
                    }
                    new_bindings.push(BandBinding {
                        band: *band,
                        fresco_slot_id: slot_id,
                        fresco_node_id: node_id,
                        auto_node_installed: install_default_node,
                    });
                }
                // Clear any leftover bands if the surface shrunk.
                if old_bands.len() > new_bindings.len() {
                    for stale in &old_bands[new_bindings.len()..] {
                        if stale.auto_node_installed {
                            self.fresco.scene_node_clear(stale.fresco_node_id)?;
                        }
                        self.fresco.slot_clear(stale.fresco_slot_id)?;
                    }
                }
            }
            Ok(())
        })();
        let end_res = if owns_frame {
            self.finish_fresco_frame()
        } else {
            if res.is_err() {
                self.abort_fresco_frame_best_effort();
            }
            Ok(())
        };
        if res.is_err() || end_res.is_err() {
            self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
        }
        res?;
        end_res?;

        let placement_mutated = stale_shm.is_some()
            || match (prev_installed_rect, expected_installed_rect) {
                (Some(prev), Some(new)) => prev != new,
                (Some(_), None) | (None, None) => true,
                (None, Some(_)) => slot_existed,
            };
        if let Some(w) = self.windows.get_mut(&guest_window) {
            w.shm_rings.remove(&guest_slot);
            w.shm_installed_rects.remove(&guest_slot);
            if stale_shm.is_some() {
                w.surface_nodes.remove(&guest_slot);
            }
            w.slots.insert(
                guest_slot,
                TiledSlotState {
                    width,
                    height,
                    format: TextureFormat::Rgba8UnormSrgb,
                    bands: new_bindings,
                    installed_rect: expected_installed_rect,
                },
            );
            w.slot_cache.insert(
                guest_slot,
                SlotPixelCache {
                    width,
                    height,
                    format: TextureFormat::Rgba8UnormSrgb,
                    pixels: std::mem::take(rgba),
                },
            );
            if placement_mutated {
                w.scene_ops_dirty = true;
                w.pending_damage = None;
            } else {
                // Full bind only runs on initial install, full-surface upload, or
                // band-layout change, so never scissor to a sub-rect damage region.
                w.record_damage(DamageRect {
                    x: 0,
                    y: 0,
                    w: width,
                    h: height,
                });
            }
        }
        Ok(())
    }

    /// Upload and bind a single-band `R8Unorm` (1 B/px) glyph atlas to `guest_slot`
    /// inside `guest_window`. Always bypasses `ShmSlotRing`, never auto-installs an
    /// `ATRIUM_CORE_TEXTURE` node, and participates in `^ 0x0800_0000` twin pairing.
    fn upload_r8_surface_inner(
        &mut self,
        guest_window: u32,
        guest_slot: u32,
        width: u32,
        height: u32,
        r8: Vec<u8>,
    ) -> Result<(), BridgeError> {
        if width == 0 || width > MAX_SURFACE_DIM || height == 0 || height > MAX_SURFACE_DIM {
            return Err(BridgeError::Invalid("R8 surface dimensions out of bounds"));
        }
        let expected_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .ok_or(BridgeError::Overflow("R8 w * h"))?;
        if expected_len > MAX_BAND_BYTES {
            return Err(BridgeError::Invalid("R8 atlas exceeds MAX_BAND_BYTES"));
        }
        if r8.len() != expected_len {
            return Err(BridgeError::Invalid("R8 buffer length mismatch"));
        }

        let fresco_id = self.ensure_window(guest_window, width, height)?;
        let prev_budget_bytes = self.slot_budget_bytes(guest_window, guest_slot);
        self.budget
            .reserve(fresco_id, guest_slot, expected_len as u64)?;

        let old_bands = self
            .windows
            .get(&guest_window)
            .and_then(|w| w.slots.get(&guest_slot))
            .map(|t| t.bands.clone())
            .unwrap_or_default();
        let stale_shm = self.windows.get(&guest_window).and_then(|w| {
            w.shm_rings.get(&guest_slot).map(|r| {
                (
                    r.fresco_slot_id,
                    r.fresco_node_id,
                    w.shm_installed_rects.contains_key(&guest_slot),
                )
            })
        });

        let existing_single = (old_bands.len() == 1).then(|| old_bands[0].fresco_slot_id);
        let slot_id = match self.resolve_single_band_fslot(guest_window, guest_slot, existing_single)
        {
            Ok(id) => id,
            Err(e) => {
                self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
                return Err(e);
            }
        };
        let node_id = match old_bands.first() {
            Some(prev) if prev.fresco_slot_id == slot_id => prev.fresco_node_id,
            _ => match self.alloc_fresco_node() {
                Ok(id) => id,
                Err(e) => {
                    self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
                    return Err(e);
                }
            },
        };

        let owns_frame = self.active_frame_window.is_none();
        if let Err(e) = self.ensure_fresco_frame(fresco_id) {
            self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
            return Err(e);
        }
        let res = (|| -> Result<(), BridgeError> {
            if let Some((old_slot, old_node, old_auto)) = stale_shm {
                if old_auto {
                    self.fresco.scene_node_clear(old_node)?;
                }
                if old_slot != slot_id {
                    self.fresco.slot_clear(old_slot)?;
                }
            }
            for stale in &old_bands {
                if stale.auto_node_installed {
                    self.fresco.scene_node_clear(stale.fresco_node_id)?;
                }
                if stale.fresco_slot_id != slot_id {
                    self.fresco.slot_clear(stale.fresco_slot_id)?;
                }
            }
            let hash = self.fresco.upload_blob(&r8)?;
            self.fresco
                .slot_set_texture(slot_id, hash, width, height, TextureFormat::R8Unorm)?;
            Ok(())
        })();
        let end_res = if owns_frame {
            self.finish_fresco_frame()
        } else {
            if res.is_err() {
                self.abort_fresco_frame_best_effort();
            }
            Ok(())
        };
        if res.is_err() || end_res.is_err() {
            self.restore_slot_budget(fresco_id, guest_slot, prev_budget_bytes);
        }
        res?;
        end_res?;

        if let Some(w) = self.windows.get_mut(&guest_window) {
            w.shm_rings.remove(&guest_slot);
            w.shm_installed_rects.remove(&guest_slot);
            w.surface_nodes.remove(&guest_slot);
            w.slots.insert(
                guest_slot,
                TiledSlotState {
                    width,
                    height,
                    format: TextureFormat::R8Unorm,
                    bands: vec![BandBinding {
                        band: HorizontalBand {
                            band_index: 0,
                            y: 0,
                            height,
                            byte_offset: 0,
                            byte_len: expected_len,
                        },
                        fresco_slot_id: slot_id,
                        fresco_node_id: node_id,
                        auto_node_installed: false,
                    }],
                    installed_rect: None,
                },
            );
            w.slot_cache.insert(
                guest_slot,
                SlotPixelCache {
                    width,
                    height,
                    format: TextureFormat::R8Unorm,
                    pixels: r8,
                },
            );
            w.scene_ops_dirty = true;
            w.pending_damage = None;
        }
        Ok(())
    }

    /// Process a single decoded `GuestMessage` from the FEN1 stream.
    ///
    /// Writes `ACK` (`0x81`) on `END` when `guest_writer` is provided.
    pub fn handle_guest_message<W: Write>(
        &mut self,
        msg: GuestMessage,
        mem: &dyn GuestMemoryReader,
        guest_writer: Option<&mut W>,
        now: Instant,
    ) -> Result<Option<ClipboardOutcome>, BridgeError> {
        match msg {
            GuestMessage::Begin(fb) => {
                if self.active_frame_window.is_some() || self.discarded_frame.is_some() {
                    self.abort_active_frame();
                    return Err(BridgeError::Invalid(
                        "nested BEGIN while frame already active",
                    ));
                }
                if !self.windows.contains_key(&fb.window) && self.is_dismissed_popup(fb.window) {
                    self.discarded_frame = Some((fb.window, fb.epoch, fb.version));
                    return Ok(None);
                }
                let fresco_id = self.ensure_window(fb.window, fb.width, fb.height)?;
                let is_popup = self
                    .windows
                    .get(&fb.window)
                    .is_some_and(|w| w.is_popup);
                if is_popup {
                    let prev = self.current_default_window;
                    let win_u16 = u16::try_from(fresco_id)
                        .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
                    self.saved_frame_default_window = Some(prev);
                    self.set_fresco_default_window(win_u16);
                } else {
                    self.saved_frame_default_window = None;
                }
                if let Some(w) = self.windows.get_mut(&fb.window) {
                    w.active_frame = Some(fb);
                    w.pending_damage = None;
                    w.scene_ops_dirty = false;
                }
                self.active_frame_window = Some(fb.window);
                Ok(None)
            }
            GuestMessage::Blob(bytes) => {
                if self.discarded_frame.is_some() {
                    if let Err(e) = self.blobs.insert(bytes) {
                        self.discarded_frame = None;
                        return Err(e);
                    }
                    return Ok(None);
                }
                self.blobs.insert(bytes)?;
                Ok(None)
            }
            GuestMessage::Op(op_rec) => {
                if self.discarded_frame.is_some() {
                    if let Err(e) = op_rec.decode_scene_op() {
                        self.discarded_frame = None;
                        return Err(e.into());
                    }
                    return Ok(None);
                }
                let active_win = self
                    .active_frame_window
                    .ok_or(BridgeError::Invalid("unframed OP outside BEGIN..END"))?;
                let scene_op = match op_rec.decode_scene_op() {
                    Ok(op) => op,
                    Err(e) => {
                        self.abort_active_frame();
                        return Err(e.into());
                    }
                };
                if let Err(e) = self.handle_scene_op(active_win, scene_op) {
                    self.abort_active_frame();
                    return Err(e);
                }
                Ok(None)
            }
            GuestMessage::ShmSurface(desc) => {
                if self.discarded_frame.is_some() {
                    if let Err(e) = desc.validate() {
                        self.discarded_frame = None;
                        return Err(e.into());
                    }
                    return Ok(None);
                }
                let active_win = self
                    .active_frame_window
                    .ok_or(BridgeError::Invalid("unframed SHM_SURFACE outside BEGIN..END"))?;
                if let Err(e) = self.handle_shm_surface(active_win, &desc, mem) {
                    self.abort_active_frame();
                    return Err(e);
                }
                Ok(None)
            }
            GuestMessage::End { version } => {
                if let Some((guest_win, epoch, expected_ver)) = self.discarded_frame.take() {
                    if expected_ver != version {
                        return Err(BridgeError::Invalid("END version mismatch"));
                    }
                    if let Some(writer) = guest_writer {
                        let ack = HostMessage::Ack(Ack::Holds {
                            window: guest_win,
                            epoch,
                            version,
                        });
                        ack.write_to(writer)?;
                        flush_guest(writer)?;
                    }
                    return Ok(None);
                }
                let guest_win = self
                    .active_frame_window
                    .take()
                    .ok_or(BridgeError::Invalid("END without active BEGIN"))?;
                let saved_default = self.saved_frame_default_window.take();
                let Some((fresco_id, fb, damage, scene_ops_dirty)) =
                    self.windows.get_mut(&guest_win).and_then(|w| {
                        let fb = w.active_frame.take()?;
                        let dmg = w.pending_damage.take();
                        let dirty = std::mem::replace(&mut w.scene_ops_dirty, false);
                        Some((w.fresco_id, fb, dmg, dirty))
                    })
                else {
                    self.abort_fresco_frame_best_effort();
                    if let Some(prev) = saved_default {
                        self.set_fresco_default_window(prev);
                    }
                    return Err(BridgeError::Invalid("END missing active window frame state"));
                };
                if fb.version != version {
                    self.abort_fresco_frame_best_effort();
                    if let Some(prev) = saved_default {
                        self.set_fresco_default_window(prev);
                    }
                    return Err(BridgeError::Invalid("END version mismatch"));
                }
                let end_res = self.finish_fresco_frame();
                if let Some(prev) = saved_default {
                    self.set_fresco_default_window(prev);
                }
                end_res?;
                if !scene_ops_dirty {
                    if let Some(dmg) = damage {
                        self.fresco.window_present_with_damage(fresco_id, dmg)?;
                    } else {
                        self.fresco.window_present(fresco_id)?;
                    }
                } else {
                    self.fresco.window_present(fresco_id)?;
                }
                if let Some(writer) = guest_writer {
                    let ack = HostMessage::Ack(Ack::Holds {
                        window: guest_win,
                        epoch: fb.epoch,
                        version,
                    });
                    ack.write_to(writer)?;
                    flush_guest(writer)?;
                }
                Ok(None)
            }
            GuestMessage::WindowClose { window } => {
                if self.discarded_frame.is_some_and(|(w, _, _)| w == window) {
                    self.discarded_frame = None;
                }
                let destroyed = self.destroy_window_and_descendants(window)?;
                self.clear_dismissed_popup(window);
                for id in destroyed {
                    self.clear_dismissed_popup(id);
                }
                Ok(None)
            }
            GuestMessage::Clipboard { window, text } => {
                let Some(token) =
                    self.ledger
                        .take_for_clipboard(window, self.focused_guest_window, now)
                else {
                    return Ok(Some(ClipboardOutcome::DeniedNoGesture));
                };
                let Some(ref mut tabula) = self.tabula else {
                    return Ok(Some(ClipboardOutcome::DeniedNoTabula));
                };
                tabula.set_utf8(token, &text)?;
                Ok(Some(ClipboardOutcome::Forwarded))
            }
            GuestMessage::Cursor(_) | GuestMessage::PointerLock { .. } | GuestMessage::Rumble { .. } => {
                // Handled gracefully (cursor/pointer-lock/rumble stubs).
                Ok(None)
            }
            GuestMessage::FontOpen(req) => {
                req.validate()?;
                self.text.check_can_open()?;
                self.finish_fresco_frame()?;
                let reply = text::handle_font_open(&mut self.text, &mut self.fresco, &req)?;
                if let Some(writer) = guest_writer {
                    HostMessage::FontReply(reply).write_to(writer)?;
                    flush_guest(writer)?;
                }
                Ok(None)
            }
            GuestMessage::FontClose { font_id } => {
                text::handle_font_close(&mut self.text, &mut self.fresco, font_id)?;
                Ok(None)
            }
            GuestMessage::TextMeasure(req) => {
                req.validate()?;
                if !self.text.is_owned(req.font_id) {
                    return Err(BridgeError::Invalid(
                        "TextMeasure references unowned font_id",
                    ));
                }
                self.finish_fresco_frame()?;
                let reply = text::handle_text_measure(&self.text, &mut self.fresco, &req)?;
                if let Some(writer) = guest_writer {
                    HostMessage::TextMeasureReply(reply).write_to(writer)?;
                    flush_guest(writer)?;
                }
                Ok(None)
            }
            GuestMessage::PopupOpen(po) => {
                po.validate()?;
                if self.popup_count() >= MAX_V2_POPUPS_PER_CONN {
                    return Err(BridgeError::Invalid(
                        "popup count exceeds MAX_V2_POPUPS_PER_CONN",
                    ));
                }
                if self.windows.contains_key(&po.popup_id) {
                    return Err(BridgeError::Invalid(
                        "popup_id collides with existing window or popup",
                    ));
                }
                if !self.windows.contains_key(&po.parent_window)
                    && self.is_dismissed_popup(po.parent_window)
                {
                    self.record_dismissed_popup(po.popup_id);
                    if let Some(writer) = guest_writer {
                        HostMessage::PopupEvent(PopupEvent::Dismissed {
                            popup_id: po.popup_id,
                            reason: popup_dismiss::PARENT,
                        })
                        .write_to(writer)?;
                        flush_guest(writer)?;
                    }
                    return Ok(None);
                }
                let (parent_fresco, parent_scale) = self
                    .windows
                    .get(&po.parent_window)
                    .map(|w| (w.fresco_id, w.scale_milli))
                    .ok_or(BridgeError::Invalid("unknown parent_window for PopupOpen"))?;
                let eff_scale = if parent_scale > 0 {
                    parent_scale
                } else {
                    DEFAULT_SCALE_MILLI
                };
                // `POPUP_OPEN` anchor and dimensions travel in parent logical points (§12.5).
                let w_pt = po.width.clamp(1, MAX_SURFACE_DIM);
                let h_pt = po.height.clamp(1, MAX_SURFACE_DIM);
                let (buf_w, buf_h) = peregrinus_input::size_in_device_px(w_pt, h_pt, eff_scale);
                self.finish_fresco_frame()?;
                // `fresco.popup_create` leaves `fresco.default_window` unchanged.
                let fresco_id = self.fresco.popup_create(
                    parent_fresco,
                    po.anchor,
                    po.side,
                    po.align,
                    w_pt,
                    h_pt,
                    po.grab,
                )?;
                self.clear_dismissed_popup(po.popup_id);
                self.windows.insert(
                    po.popup_id,
                    GuestWindow {
                        fresco_id,
                        logical_w: w_pt,
                        logical_h: h_pt,
                        scale_milli: eff_scale,
                        buffer_w: buf_w,
                        buffer_h: buf_h,
                        is_popup: true,
                        parent_guest_window: Some(po.parent_window),
                        slots: HashMap::new(),
                        scene_v2: WindowSceneV2State::new(),
                        slot_cache: HashMap::new(),
                        active_frame: None,
                        pending_damage: None,
                        scene_ops_dirty: false,
                        surface_nodes: HashMap::new(),
                        shm_rings: HashMap::new(),
                        shm_installed_rects: HashMap::new(),
                    },
                );
                self.fresco_to_guest.insert(fresco_id, po.popup_id);
                Ok(None)
            }
            GuestMessage::PopupPlace(pp) => {
                pp.validate()?;
                if !self.windows.contains_key(&pp.popup_id)
                    && self.is_dismissed_popup(pp.popup_id)
                {
                    return Ok(None);
                }
                let (fresco_id, parent_guest, own_scale) = {
                    let w = self
                        .windows
                        .get(&pp.popup_id)
                        .ok_or(BridgeError::Invalid("unknown popup_id for PopupPlace"))?;
                    if !w.is_popup {
                        return Err(BridgeError::Invalid("PopupPlace target is not a popup"));
                    }
                    (w.fresco_id, w.parent_guest_window, w.scale_milli)
                };
                let parent_scale = parent_guest
                    .and_then(|p| self.windows.get(&p).map(|pw| pw.scale_milli))
                    .unwrap_or(own_scale);
                let eff_scale = if parent_scale > 0 {
                    parent_scale
                } else {
                    DEFAULT_SCALE_MILLI
                };
                // `POPUP_PLACE` anchor and dimensions travel in parent logical points (§12.5).
                let w_pt = pp.width.clamp(1, MAX_SURFACE_DIM);
                let h_pt = pp.height.clamp(1, MAX_SURFACE_DIM);
                let (buf_w, buf_h) = peregrinus_input::size_in_device_px(w_pt, h_pt, eff_scale);
                self.finish_fresco_frame()?;
                self.fresco
                    .popup_place(fresco_id, pp.anchor, pp.side, pp.align, w_pt, h_pt)?;
                if let Some(w) = self.windows.get_mut(&pp.popup_id) {
                    w.logical_w = w_pt;
                    w.logical_h = h_pt;
                    w.buffer_w = buf_w;
                    w.buffer_h = buf_h;
                    w.scale_milli = eff_scale;
                }
                Ok(None)
            }
            GuestMessage::PopupClose { popup_id } => {
                if self.discarded_frame.is_some_and(|(w, _, _)| w == popup_id) {
                    self.discarded_frame = None;
                }
                if let Some(w) = self.windows.get(&popup_id) {
                    if !w.is_popup {
                        return Err(BridgeError::Invalid("PopupClose target is not a popup"));
                    }
                    let destroyed = self.destroy_window_and_descendants(popup_id)?;
                    for id in destroyed {
                        self.clear_dismissed_popup(id);
                    }
                }
                self.clear_dismissed_popup(popup_id);
                Ok(None)
            }
            GuestMessage::AppMenu(msg) => {
                msg.validate()?;
                self.app_menu = (!msg.sections.is_empty()).then(|| msg.clone());
                let outcome = match self.forum_menu.as_mut() {
                    Some(client) if client.is_available() => {
                        let res = if msg.sections.is_empty() {
                            client.clear_app_menu()
                        } else {
                            client.set_app_menu(&msg)
                        };
                        Some(res)
                    }
                    Some(_) => Some(Err(std::io::Error::new(
                        std::io::ErrorKind::NotConnected,
                        "forum-status client unavailable",
                    ))),
                    None => None,
                };
                match outcome {
                    None => {
                        self.active_app_menu_window = None;
                    }
                    Some(Ok(())) => {
                        self.active_app_menu_window = if msg.sections.is_empty() {
                            None
                        } else {
                            Some(msg.window)
                        };
                    }
                    Some(Err(_)) => {
                        self.lose_forum_menu();
                        if let (Some(ap), Some(writer)) = (self.last_appearance, guest_writer) {
                            let updated = self.appearance_message(ap);
                            HostMessage::Appearance(updated).write_to(writer)?;
                            flush_guest(writer)?;
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    fn resolve_texture_xf_slot(
        &self,
        guest_window: u32,
        guest_slot: u32,
        uv_rect: [f32; 4],
    ) -> Result<(u32, [f32; 4]), BridgeError> {
        let w = self
            .windows
            .get(&guest_window)
            .ok_or(BridgeError::Invalid("missing guest window for TextureXf"))?;
        if let Some(ring) = w.shm_rings.get(&guest_slot) {
            return Ok((ring.fresco_slot_id, uv_rect));
        }
        let Some(tiled) = w.slots.get(&guest_slot) else {
            return Err(BridgeError::Invalid(
                "NodeSetTextureXf references unbound slot",
            ));
        };
        if tiled.format != TextureFormat::Rgba8UnormSrgb {
            return Err(BridgeError::Invalid(
                "textured quad node requires an RGBA8 slot",
            ));
        }
        if tiled.bands.len() == 1 {
            return Ok((tiled.bands[0].fresco_slot_id, uv_rect));
        }
        if tiled.bands.is_empty() || tiled.height == 0 {
            return Err(BridgeError::Invalid(
                "NodeSetTextureXf references empty tiled slot",
            ));
        }
        // Tolerate 1-ULP f32 division/multiplication rounding at integer band
        // row boundaries while still failing closed on genuine band straddles.
        const BAND_UV_EPS_PX: f64 = 1e-3;
        let h_f = f64::from(tiled.height);
        let py0 = f64::from(uv_rect[1]) * h_f;
        let py1 = f64::from(uv_rect[3]) * h_f;
        for b in &tiled.bands {
            if b.band.height == 0 {
                continue;
            }
            let by0 = f64::from(b.band.y);
            let by1 = f64::from(b.band.y.saturating_add(b.band.height));
            if by0 - BAND_UV_EPS_PX <= py0 && py1 <= by1 + BAND_UV_EPS_PX {
                let bh = f64::from(b.band.height);
                let v0 = ((py0 - by0) / bh).clamp(0.0, 1.0) as f32;
                let v1 = (((py1 - by0) / bh).clamp(0.0, 1.0) as f32).max(v0);
                return Ok((b.fresco_slot_id, [uv_rect[0], v0, uv_rect[2], v1]));
            }
        }
        Err(BridgeError::Invalid(
            "NodeSetTextureXf UV rect spans multiple tiled surface bands",
        ))
    }

    fn handle_scene_op(&mut self, guest_window: u32, op: SceneOp) -> Result<(), BridgeError> {
        op.validate()?;
        match op {
            SceneOp::SlotSetBlob {
                slot_id,
                width,
                height,
                format,
                sha256,
            } => {
                if format == PixelFormat::R8 {
                    if !self.active_frame_has_glyph_run(guest_window) {
                        return Err(BridgeError::Invalid(
                            "PixelFormat::R8 SlotSetBlob requires FEATURE_GLYPH_RUN",
                        ));
                    }
                    let expected_len = usize::try_from(width)
                        .ok()
                        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                        .ok_or(BridgeError::Overflow("R8 blob w * h"))?;
                    if expected_len > MAX_BAND_BYTES {
                        return Err(BridgeError::Invalid("R8 atlas exceeds MAX_BAND_BYTES"));
                    }
                    let raw_slice = self
                        .blobs
                        .get(&sha256)
                        .ok_or(BridgeError::Invalid("SlotSetBlob references unknown blob hash"))?;
                    if raw_slice.len() != expected_len {
                        return Err(BridgeError::Invalid("R8 blob length mismatch"));
                    }
                    let raw = raw_slice.to_vec();
                    self.upload_r8_surface_inner(guest_window, slot_id, width, height, raw)?;
                } else {
                    let raw = self
                        .blobs
                        .get(&sha256)
                        .ok_or(BridgeError::Invalid("SlotSetBlob references unknown blob hash"))?
                        .to_vec();
                    let stride = width
                        .checked_mul(4)
                        .ok_or(BridgeError::Overflow("stride"))?;
                    let mut rgba = convert_to_rgba8(&raw, width, height, stride, format)?;
                    let install_default = !self.active_frame_is_scene_v2(guest_window);
                    self.upload_rgba_surface_inner(
                        guest_window,
                        slot_id,
                        width,
                        height,
                        &mut rgba,
                        None,
                        install_default,
                    )?;
                }
            }
            SceneOp::SlotUpdateRegion {
                slot_id,
                x,
                y,
                width,
                height,
                format,
                pixels,
            } => {
                // Validate bounds, feature gate, and format match BEFORE removing or mutating `w.slot_cache`.
                let right = x.checked_add(width).ok_or(BridgeError::Overflow("x+w"))?;
                let bottom = y.checked_add(height).ok_or(BridgeError::Overflow("y+h"))?;
                let incoming_tex_fmt = if format == PixelFormat::R8 {
                    if !self.active_frame_has_glyph_run(guest_window) {
                        return Err(BridgeError::Invalid(
                            "PixelFormat::R8 SlotUpdateRegion requires FEATURE_GLYPH_RUN",
                        ));
                    }
                    TextureFormat::R8Unorm
                } else {
                    TextureFormat::Rgba8UnormSrgb
                };
                let (surf_w, surf_h, bound_fmt) = self
                    .windows
                    .get(&guest_window)
                    .and_then(|w| w.slot_cache.get(&slot_id))
                    .map(|c| (c.width, c.height, c.format))
                    .ok_or(BridgeError::Invalid("SlotUpdateRegion on unbound slot"))?;
                if incoming_tex_fmt != bound_fmt {
                    return Err(BridgeError::Invalid(
                        "SlotUpdateRegion pixel format mismatch with bound slot",
                    ));
                }
                if right > surf_w || bottom > surf_h {
                    return Err(BridgeError::Invalid(
                        "SlotUpdateRegion exceeds surface bounds",
                    ));
                }

                if bound_fmt == TextureFormat::R8Unorm {
                    let expected_len = usize::try_from(width)
                        .ok()
                        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                        .ok_or(BridgeError::Overflow("R8 region w * h"))?;
                    if expected_len > MAX_BAND_BYTES || pixels.len() != expected_len {
                        return Err(BridgeError::Invalid(
                            "R8 SlotUpdateRegion payload length invalid or exceeds MAX_BAND_BYTES",
                        ));
                    }
                    let (fresco_id, fresco_slot_id) = {
                        let w = self
                            .windows
                            .get(&guest_window)
                            .ok_or(BridgeError::Invalid("missing guest window"))?;
                        let tiled = w.slots.get(&slot_id).ok_or(BridgeError::Invalid(
                            "SlotUpdateRegion on unbound R8 slot",
                        ))?;
                        if tiled.format != TextureFormat::R8Unorm || tiled.bands.len() != 1 {
                            return Err(BridgeError::Invalid(
                                "SlotUpdateRegion R8 target is not a single-band R8 slot",
                            ));
                        }
                        (w.fresco_id, tiled.bands[0].fresco_slot_id)
                    };
                    let mut cache = self
                        .windows
                        .get_mut(&guest_window)
                        .and_then(|w| w.slot_cache.remove(&slot_id))
                        .ok_or(BridgeError::Invalid("SlotUpdateRegion on unbound slot"))?;
                    let prev_patch = match extract_subrect_r8(
                        &cache.pixels,
                        surf_w,
                        surf_h,
                        x,
                        y,
                        width,
                        height,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                w.slot_cache.insert(slot_id, cache);
                            }
                            return Err(e);
                        }
                    };
                    if let Err(e) = blit_subrect_r8(
                        &mut cache.pixels,
                        surf_w,
                        surf_h,
                        x,
                        y,
                        width,
                        height,
                        &pixels,
                    ) {
                        let _ = blit_subrect_r8(
                            &mut cache.pixels,
                            surf_w,
                            surf_h,
                            x,
                            y,
                            width,
                            height,
                            &prev_patch,
                        );
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.slot_cache.insert(slot_id, cache);
                        }
                        return Err(e);
                    }
                    let win_u16 = match u16::try_from(fresco_id) {
                        Ok(u) => u,
                        Err(_) => {
                            let _ = blit_subrect_r8(
                                &mut cache.pixels,
                                surf_w,
                                surf_h,
                                x,
                                y,
                                width,
                                height,
                                &prev_patch,
                            );
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                w.slot_cache.insert(slot_id, cache);
                            }
                            return Err(BridgeError::Overflow("fresco window_id u16"));
                        }
                    };
                    self.set_fresco_default_window(win_u16);
                    if let Err(e) = self.fresco.slot_update_region(
                        fresco_slot_id,
                        x,
                        y,
                        width,
                        height,
                        pixels,
                    ) {
                        let _ = blit_subrect_r8(
                            &mut cache.pixels,
                            surf_w,
                            surf_h,
                            x,
                            y,
                            width,
                            height,
                            &prev_patch,
                        );
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.slot_cache.insert(slot_id, cache);
                        }
                        return Err(e.into());
                    }
                    if let Some(w) = self.windows.get_mut(&guest_window) {
                        w.slot_cache.insert(slot_id, cache);
                        w.scene_ops_dirty = true;
                        w.pending_damage = None;
                    }
                } else {
                    let stride = width
                        .checked_mul(4)
                        .ok_or(BridgeError::Overflow("region stride"))?;
                    let rgba_patch = convert_to_rgba8(&pixels, width, height, stride, format)?;
                    let dmg = DamageRect {
                        x,
                        y,
                        w: width,
                        h: height,
                    };
                    // Merge into cached RGBA buffer with an O(damage_area) backup so any
                    // upload failure restores both `w.slot_cache` and its exact pre-patch pixels.
                    let mut cache = self
                        .windows
                        .get_mut(&guest_window)
                        .and_then(|w| w.slot_cache.remove(&slot_id))
                        .ok_or(BridgeError::Invalid("SlotUpdateRegion on unbound slot"))?;
                    let prev_patch = match extract_subrect_rgba8(
                        &cache.pixels,
                        surf_w,
                        surf_h,
                        x,
                        y,
                        width,
                        height,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                w.slot_cache.insert(slot_id, cache);
                            }
                            return Err(e);
                        }
                    };
                    if let Err(e) = blit_subrect_rgba8(
                        &mut cache.pixels,
                        surf_w,
                        surf_h,
                        x,
                        y,
                        width,
                        height,
                        &rgba_patch,
                    ) {
                        let _ = blit_subrect_rgba8(
                            &mut cache.pixels,
                            surf_w,
                            surf_h,
                            x,
                            y,
                            width,
                            height,
                            &prev_patch,
                        );
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.slot_cache.insert(slot_id, cache);
                        }
                        return Err(e);
                    }
                    let install_default = !self.active_frame_is_scene_v2(guest_window);
                    if let Err(e) = self.upload_rgba_surface_inner(
                        guest_window,
                        slot_id,
                        surf_w,
                        surf_h,
                        &mut cache.pixels,
                        Some(dmg),
                        install_default,
                    ) {
                        let _ = blit_subrect_rgba8(
                            &mut cache.pixels,
                            surf_w,
                            surf_h,
                            x,
                            y,
                            width,
                            height,
                            &prev_patch,
                        );
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.slot_cache.insert(slot_id, cache);
                        }
                        return Err(e);
                    }
                }
            }
            SceneOp::SlotClear { slot_id } => {
                if let Some((fresco_id, tiled, ring, had_shm_auto)) =
                    self.windows.get_mut(&guest_window).map(|w| {
                        let fid = w.fresco_id;
                        let tiled = w.slots.remove(&slot_id);
                        let ring = w.shm_rings.remove(&slot_id);
                        let had_shm_auto = w.shm_installed_rects.remove(&slot_id).is_some();
                        w.slot_cache.remove(&slot_id);
                        w.surface_nodes.remove(&slot_id);
                        (fid, tiled, ring, had_shm_auto)
                    })
                {
                    let clears_node = tiled
                        .as_ref()
                        .is_some_and(|t| t.bands.iter().any(|b| b.auto_node_installed))
                        || (ring.is_some() && had_shm_auto);
                    let cleared_any = tiled.is_some() || ring.is_some();
                    if cleared_any {
                        let win_u16 = u16::try_from(fresco_id)
                            .map_err(|_| BridgeError::Overflow("fresco_id u16"))?;
                        if clears_node {
                            self.ensure_fresco_frame(fresco_id)?;
                        } else {
                            self.set_fresco_default_window(win_u16);
                        }
                        let clear_res = (|| -> Result<(), BridgeError> {
                            if let Some(tiled) = tiled {
                                for b in tiled.bands {
                                    if b.auto_node_installed {
                                        self.fresco.scene_node_clear(b.fresco_node_id)?;
                                    }
                                    self.fresco.slot_clear(b.fresco_slot_id)?;
                                }
                            }
                            if let Some(ring) = ring {
                                if had_shm_auto {
                                    self.fresco.scene_node_clear(ring.fresco_node_id)?;
                                }
                                self.fresco.slot_clear(ring.fresco_slot_id)?;
                            }
                            Ok(())
                        })();
                        self.budget.release(fresco_id, slot_id);
                        if let Err(e) = clear_res {
                            self.abort_fresco_frame_best_effort();
                            return Err(e);
                        }
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.scene_ops_dirty = true;
                            w.pending_damage = None;
                        }
                    }
                }
            }
            SceneOp::NodeSetRect {
                node_id,
                z: _,
                x,
                y,
                width,
                height,
                rgba,
            } => {
                let fresco_id = self.ensure_window(guest_window, width.max(1), height.max(1))?;
                let existing = self
                    .windows
                    .get(&guest_window)
                    .ok_or(BridgeError::Invalid("missing guest window"))?
                    .scene_v2
                    .plan_leaf(node_id)?;
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                let [r, g, b, a] = srgb_to_linear_rgba(rgba);
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_rect(
                    fnode,
                    RectParams {
                        x: x as f32,
                        y: y as f32,
                        w: width as f32,
                        h: height as f32,
                        r,
                        g,
                        b,
                        a,
                        radius: 0.0,
                    },
                ) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    w.scene_v2.commit_leaf(node_id, fnode, NodeKind::Rect);
                    w.scene_ops_dirty = true;
                    w.pending_damage = None;
                }
            }
            SceneOp::NodeSetSurface {
                node_id,
                z: _,
                x,
                y,
                width,
                height,
                slot_id,
            } => {
                // Tiled slots install band TextureParams nodes; explicit NodeSetSurface updates
                // placement (and installs nodes even in hybrid FEATURE_SCENE_V2 frames), while
                // preserving OP_WINDOW_PRESENT_DAMAGE when a legacy v1 stream re-asserts the
                // exact placement rect already installed by SlotSetBlob / SlotUpdateRegion.
                if self
                    .windows
                    .get(&guest_window)
                    .and_then(|w| w.slots.get(&slot_id))
                    .is_some_and(|t| t.format != TextureFormat::Rgba8UnormSrgb)
                {
                    return Err(BridgeError::Invalid(
                        "NodeSetSurface requires an RGBA8 slot",
                    ));
                }
                let target = self.windows.get_mut(&guest_window).map(|w| {
                    w.surface_nodes.insert(slot_id, node_id);
                    let fid = w.fresco_id;
                    let tiled = w
                        .slots
                        .get(&slot_id)
                        .map(|t| (t.bands.clone(), t.installed_rect));
                    let shm = w.shm_rings.get(&slot_id).map(|r| {
                        (
                            r.fresco_node_id,
                            r.fresco_slot_id,
                            w.shm_installed_rects.get(&slot_id).copied(),
                        )
                    });
                    (fid, tiled, shm)
                });
                let desired = Some((x, y, width, height));
                if let Some((fresco_id, tiled, shm)) = target {
                    if let Some((bands, prev_installed_rect)) = tiled {
                        if bands.len() == 1 {
                            let changed = prev_installed_rect != desired;
                            if changed {
                                let b = bands[0];
                                self.ensure_fresco_frame(fresco_id)?;
                                if let Err(e) = self.fresco.scene_node_texture(
                                    b.fresco_node_id,
                                    TextureParams {
                                        x: x as f32,
                                        y: y as f32,
                                        w: width as f32,
                                        h: height as f32,
                                        slot_id: b.fresco_slot_id,
                                    },
                                ) {
                                    self.abort_fresco_frame_best_effort();
                                    return Err(e.into());
                                }
                                if let Some(w) = self.windows.get_mut(&guest_window) {
                                    if let Some(tiled) = w.slots.get_mut(&slot_id) {
                                        if let Some(first) = tiled.bands.first_mut() {
                                            first.auto_node_installed = true;
                                        }
                                        tiled.installed_rect = desired;
                                    }
                                    w.scene_ops_dirty = true;
                                    w.pending_damage = None;
                                }
                            }
                        } else if !bands.is_empty() {
                            let changed = prev_installed_rect != desired
                                || bands.iter().any(|b| !b.auto_node_installed);
                            if changed {
                                let mut band_ys = Vec::with_capacity(bands.len());
                                for b in &bands {
                                    let band_y_i32 = i32::try_from(b.band.y)
                                        .map_err(|_| BridgeError::Overflow("band y i32"))?;
                                    let placed_y = y.checked_add(band_y_i32).ok_or(
                                        BridgeError::Overflow("NodeSetSurface y + band.y"),
                                    )?;
                                    band_ys.push(placed_y);
                                }
                                self.ensure_fresco_frame(fresco_id)?;
                                for (b, placed_y) in bands.iter().zip(band_ys) {
                                    if let Err(e) = self.fresco.scene_node_texture(
                                        b.fresco_node_id,
                                        TextureParams {
                                            x: x as f32,
                                            y: placed_y as f32,
                                            w: width as f32,
                                            h: b.band.height as f32,
                                            slot_id: b.fresco_slot_id,
                                        },
                                    ) {
                                        self.abort_fresco_frame_best_effort();
                                        return Err(e.into());
                                    }
                                }
                                if let Some(w) = self.windows.get_mut(&guest_window) {
                                    if let Some(tiled) = w.slots.get_mut(&slot_id) {
                                        for b in &mut tiled.bands {
                                            b.auto_node_installed = true;
                                        }
                                        tiled.installed_rect = desired;
                                    }
                                    w.scene_ops_dirty = true;
                                    w.pending_damage = None;
                                }
                            }
                        }
                    } else if let Some((fnode, fslot, prev_installed_rect)) = shm {
                        let changed = prev_installed_rect != desired;
                        if changed {
                            self.ensure_fresco_frame(fresco_id)?;
                            if let Err(e) = self.fresco.scene_node_texture(
                                fnode,
                                TextureParams {
                                    x: x as f32,
                                    y: y as f32,
                                    w: width as f32,
                                    h: height as f32,
                                    slot_id: fslot,
                                },
                            ) {
                                self.abort_fresco_frame_best_effort();
                                return Err(e.into());
                            }
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                w.shm_installed_rects
                                    .insert(slot_id, (x, y, width, height));
                                w.scene_ops_dirty = true;
                                w.pending_damage = None;
                            }
                        }
                    }
                }
            }
            SceneOp::NodeClear { node_id } => {
                enum SurfaceClearTarget {
                    TiledBand {
                        slot_id: u32,
                        band_idx: usize,
                        fnode: u32,
                    },
                    Shm {
                        slot_id: u32,
                        fnode: u32,
                    },
                }

                let plan = self.windows.get(&guest_window).map(|w| {
                    let v2_fnode = w.scene_v2.lookup_fresco_id(node_id);
                    let mut surface_slots: Vec<u32> = w
                        .surface_nodes
                        .iter()
                        .filter_map(|(&slot_id, &mapped)| (mapped == node_id).then_some(slot_id))
                        .collect();
                    surface_slots.sort_unstable();

                    let mut surface_targets = Vec::new();
                    for &slot_id in &surface_slots {
                        if let Some(tiled) = w.slots.get(&slot_id) {
                            for (band_idx, b) in tiled.bands.iter().enumerate() {
                                if b.auto_node_installed {
                                    surface_targets.push(SurfaceClearTarget::TiledBand {
                                        slot_id,
                                        band_idx,
                                        fnode: b.fresco_node_id,
                                    });
                                }
                            }
                        }
                        if let Some(ring) = w.shm_rings.get(&slot_id) {
                            if w.shm_installed_rects.contains_key(&slot_id) {
                                surface_targets.push(SurfaceClearTarget::Shm {
                                    slot_id,
                                    fnode: ring.fresco_node_id,
                                });
                            }
                        }
                    }
                    (w.fresco_id, v2_fnode, surface_slots, surface_targets)
                });

                if let Some((fresco_id, v2_fnode, surface_slots, surface_targets)) = plan {
                    if v2_fnode.is_none() && surface_targets.is_empty() {
                        if !surface_slots.is_empty() {
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                for slot_id in surface_slots {
                                    w.surface_nodes.remove(&slot_id);
                                }
                            }
                        }
                    } else {
                        self.ensure_fresco_frame(fresco_id)?;
                        if let Some(fnode) = v2_fnode {
                            if let Err(e) = self.fresco.scene_node_clear(fnode) {
                                self.abort_fresco_frame_best_effort();
                                return Err(e.into());
                            }
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                w.scene_v2.commit_clear(node_id);
                                w.scene_ops_dirty = true;
                                w.pending_damage = None;
                            }
                        }
                        for target in surface_targets {
                            let fnode = match target {
                                SurfaceClearTarget::TiledBand { fnode, .. }
                                | SurfaceClearTarget::Shm { fnode, .. } => fnode,
                            };
                            if let Err(e) = self.fresco.scene_node_clear(fnode) {
                                self.abort_fresco_frame_best_effort();
                                return Err(e.into());
                            }
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                match target {
                                    SurfaceClearTarget::TiledBand {
                                        slot_id, band_idx, ..
                                    } => {
                                        if let Some(tiled) = w.slots.get_mut(&slot_id) {
                                            if let Some(b) = tiled.bands.get_mut(band_idx) {
                                                b.auto_node_installed = false;
                                            }
                                            tiled.installed_rect = None;
                                        }
                                    }
                                    SurfaceClearTarget::Shm { slot_id, .. } => {
                                        w.shm_installed_rects.remove(&slot_id);
                                    }
                                }
                                w.scene_ops_dirty = true;
                                w.pending_damage = None;
                            }
                        }
                        if !surface_slots.is_empty() {
                            if let Some(w) = self.windows.get_mut(&guest_window) {
                                for slot_id in surface_slots {
                                    w.surface_nodes.remove(&slot_id);
                                }
                            }
                        }
                    }
                }
            }
            SceneOp::NodeSetMesh { .. } => {
                // Retained meshes deferred beyond Path A 2D surface scope.
            }
            SceneOp::NodeSetRectRounded {
                node_id,
                z: _,
                x,
                y,
                w,
                h,
                radius,
                rgba,
            } => {
                let (fresco_id, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.plan_leaf(node_id)?)
                };
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                let [r, g, b, a] = srgb_to_linear_rgba(rgba);
                let params = RectParams {
                    x,
                    y,
                    w,
                    h,
                    r,
                    g,
                    b,
                    a,
                    radius,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_rect(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_leaf(node_id, fnode, NodeKind::Rect);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetGroup {
                node_id,
                parent,
                order,
                transform,
                clip,
                opacity,
                flags,
            } => {
                let (fresco_id, existing, fparent) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    let (ex, fp) = win.scene_v2.plan_group(node_id, parent)?;
                    (win.fresco_id, ex, fp)
                };
                let params = GroupParams {
                    parent: fparent,
                    order,
                    transform,
                    clip,
                    opacity,
                    flags,
                };
                params.validate().map_err(BridgeError::Invalid)?;
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_group(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_group(node_id, fnode, parent, order);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodePlace {
                node_id,
                parent,
                order,
            } => {
                let (fresco_id, fnode, fparent) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    let (fn_id, fp) = win.scene_v2.plan_place(node_id, parent)?;
                    (win.fresco_id, fn_id, fp)
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_place(fnode, fparent, order) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_place(node_id, parent, order);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetFill {
                node_id,
                rule,
                transform,
                opacity,
                clip,
                paint,
                verbs,
                points,
            } => {
                let (fresco_id, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.plan_leaf(node_id)?)
                };
                let params = FillParams {
                    rule,
                    transform,
                    paint: translate_fill_paint(&paint),
                    opacity,
                    clip,
                    verbs,
                    points,
                };
                params.validate().map_err(BridgeError::Invalid)?;
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_fill(fnode, &params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_leaf(node_id, fnode, NodeKind::Fill);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetFillTransform {
                node_id,
                transform,
                opacity,
                clip,
            } => {
                let (fresco_id, fnode) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.lookup_fill(node_id)?)
                };
                let params = FillTransformParams {
                    transform,
                    opacity,
                    clip,
                };
                params.validate().map_err(BridgeError::Invalid)?;
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_fill_transform(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetTextureXf {
                node_id,
                slot_id,
                transform,
                w,
                h,
                uv_rect,
                opacity,
                clip,
            } => {
                let (fresco_slot_id, eff_uv) =
                    self.resolve_texture_xf_slot(guest_window, slot_id, uv_rect)?;
                let params = TextureXfParams {
                    slot_id: fresco_slot_id,
                    transform,
                    w,
                    h,
                    uv_rect: eff_uv,
                    opacity,
                    clip,
                };
                params.validate().map_err(BridgeError::Invalid)?;
                let (fresco_id, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.plan_leaf(node_id)?)
                };
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_texture_xf(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_leaf(node_id, fnode, NodeKind::TextureXf);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetTextRun {
                node_id,
                font_id,
                size_px,
                weight,
                x,
                y,
                rgba,
                text,
            } => {
                // Validate font ownership before mutating scene state or opening a Fresco frame.
                if !self.text.is_owned(font_id) {
                    return Err(BridgeError::Invalid(
                        "NodeSetTextRun references unowned font_id",
                    ));
                }
                let (fresco_id, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.plan_leaf(node_id)?)
                };
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = text::handle_text_run_install(
                    &self.text,
                    &mut self.fresco,
                    fnode,
                    font_id,
                    size_px,
                    weight,
                    x,
                    y,
                    rgba,
                    &text,
                ) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e);
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_leaf(node_id, fnode, NodeKind::TextRun);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetGlyphRun {
                node_id,
                x,
                y,
                atlas_slot_id,
                atlas_width,
                atlas_height,
                rgba,
                glyphs,
            } => {
                if !self.active_frame_has_glyph_run(guest_window) {
                    return Err(BridgeError::Invalid(
                        "NodeSetGlyphRun requires FEATURE_GLYPH_RUN",
                    ));
                }
                let (fresco_id, fresco_atlas_slot, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    let Some(tiled) = win.slots.get(&atlas_slot_id) else {
                        return Err(BridgeError::Invalid(
                            "NodeSetGlyphRun references unbound atlas slot",
                        ));
                    };
                    if tiled.format != TextureFormat::R8Unorm {
                        return Err(BridgeError::Invalid(
                            "NodeSetGlyphRun requires an R8Unorm atlas slot",
                        ));
                    }
                    if tiled.bands.len() != 1 {
                        return Err(BridgeError::Invalid(
                            "NodeSetGlyphRun requires a single-band atlas slot",
                        ));
                    }
                    if tiled.width != atlas_width || tiled.height != atlas_height {
                        return Err(BridgeError::Invalid(
                            "NodeSetGlyphRun atlas dimensions mismatch bound slot",
                        ));
                    }
                    (
                        win.fresco_id,
                        tiled.bands[0].fresco_slot_id,
                        win.scene_v2.plan_leaf(node_id)?,
                    )
                };
                let [r, g, b, a] = srgb_to_linear_rgba(rgba);
                let fresco_glyphs: Vec<GlyphInstance> = glyphs
                    .into_iter()
                    .map(|gl| GlyphInstance {
                        dx: gl.dx,
                        dy: gl.dy,
                        atlas_u: gl.atlas_u,
                        atlas_v: gl.atlas_v,
                        atlas_w: gl.atlas_w,
                        atlas_h: gl.atlas_h,
                        bearing_x: gl.bearing_x,
                        bearing_y: gl.bearing_y,
                    })
                    .collect();
                let params = GlyphRunParams {
                    x,
                    y,
                    atlas_slot_id: fresco_atlas_slot,
                    atlas_width,
                    atlas_height,
                    r,
                    g,
                    b,
                    a,
                    glyphs: fresco_glyphs,
                };
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_glyph_run(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2.commit_leaf(node_id, fnode, NodeKind::GlyphRun);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
            SceneOp::NodeSetTexturePersp {
                node_id,
                slot_id,
                homography,
                uv_rect,
                opacity,
                clip,
            } => {
                if !self.active_frame_has_texture_persp(guest_window) {
                    return Err(BridgeError::Invalid(
                        "NodeSetTexturePersp requires FEATURE_TEXTURE_PERSP",
                    ));
                }
                let (fresco_slot_id, eff_uv) =
                    self.resolve_texture_xf_slot(guest_window, slot_id, uv_rect)?;
                let params = TexturePerspParams {
                    slot_id: fresco_slot_id,
                    homography,
                    uv_rect: eff_uv,
                    opacity,
                    clip,
                };
                params.validate().map_err(BridgeError::Invalid)?;
                let (fresco_id, existing) = {
                    let win = self
                        .windows
                        .get(&guest_window)
                        .ok_or(BridgeError::Invalid("missing guest window"))?;
                    (win.fresco_id, win.scene_v2.plan_leaf(node_id)?)
                };
                let fnode = match existing {
                    Some(n) => n,
                    None => self.alloc_fresco_node()?,
                };
                self.ensure_fresco_frame(fresco_id)?;
                if let Err(e) = self.fresco.scene_node_texture_persp(fnode, params) {
                    self.abort_fresco_frame_best_effort();
                    return Err(e.into());
                }
                if let Some(win) = self.windows.get_mut(&guest_window) {
                    win.scene_v2
                        .commit_leaf(node_id, fnode, NodeKind::TexturePersp);
                    win.scene_ops_dirty = true;
                    win.pending_damage = None;
                }
            }
        }
        Ok(())
    }

    fn handle_shm_surface(
        &mut self,
        guest_window: u32,
        desc: &ShmSurfaceDesc,
        mem: &dyn GuestMemoryReader,
    ) -> Result<(), BridgeError> {
        let required = desc.validate()?;
        let mut raw = vec![0u8; required];
        let mut offset = 0usize;
        for seg in &desc.segments {
            if offset >= required {
                break;
            }
            let take = usize::try_from(seg.len)
                .map_err(|_| BridgeError::Overflow("seg len"))?
                .min(required - offset);
            let slice = raw
                .get_mut(offset..offset + take)
                .ok_or(BridgeError::Invalid("SHM_SURFACE segment overflow"))?;
            mem.read_guest(seg.gpa, slice)?;
            offset += take;
        }
        let mut rgba = convert_to_rgba8(&raw, desc.width, desc.height, desc.stride, desc.format)?;
        let dmg = DamageRect {
            x: desc.dmg_x,
            y: desc.dmg_y,
            w: desc.dmg_w,
            h: desc.dmg_h,
        };
        let install_default = !self.active_frame_is_scene_v2(guest_window);
        self.upload_rgba_surface_inner(
            guest_window,
            desc.slot_id,
            desc.width,
            desc.height,
            &mut rgba,
            Some(dmg),
            install_default,
        )
    }

    /// Drain non-blocking Forum bar app-menu picks (bounded) and emit
    /// `HostMessage::AppMenuPicked` (`0x88`).
    ///
    /// On disconnect or denial from `forum-wm`, detaches the menu client and
    /// re-emits `HostMessage::Appearance` without `FEATURE_APP_MENU` if an
    /// appearance snapshot was previously cached. A lost connection that is
    /// back is told the same way, with the feature.
    pub fn poll_forum_menu_events<W: Write>(
        &mut self,
        guest_writer: &mut W,
    ) -> Result<usize, BridgeError> {
        let back = self.retry_forum_menu();
        let Some(ref mut client) = self.forum_menu else {
            return Ok(0);
        };
        if back || !client.is_available() {
            if !back {
                self.lose_forum_menu();
            }
            if let Some(ap) = self.last_appearance {
                let msg = self.appearance_message(ap);
                HostMessage::Appearance(msg).write_to(guest_writer)?;
                flush_guest(guest_writer)?;
            }
            return Ok(0);
        }
        let (picks, still_available) = match client.poll_picked() {
            Ok(picks) => (picks, client.is_available()),
            Err(_) => (Vec::new(), false),
        };
        let mut count = 0usize;
        if !picks.is_empty() {
            if let Some(window) = self.active_app_menu_window.or(self.focused_guest_window) {
                for (menu, index) in picks.into_iter().take(MAX_EVENTS_PER_POLL) {
                    HostMessage::AppMenuPicked(AppMenuPicked {
                        window,
                        menu,
                        index,
                    })
                    .write_to(guest_writer)?;
                    count += 1;
                }
            }
        }
        let mut degraded = false;
        if !still_available {
            self.lose_forum_menu();
            if let Some(ap) = self.last_appearance {
                let msg = self.appearance_message(ap);
                HostMessage::Appearance(msg).write_to(guest_writer)?;
                degraded = true;
            }
        }
        if count > 0 || degraded {
            flush_guest(guest_writer)?;
        }
        Ok(count)
    }

    /// Drain pending Fresco events (bounded) and forward translated FEN1 `INPUT`
    /// (`0x82`), `APPEARANCE` (`0x84`), `POPUP_EVENT` (`0x87`), and
    /// `APP_MENU_PICKED` (`0x88`) events to `guest_writer`.
    pub fn poll_fresco_events<W: Write>(
        &mut self,
        guest_writer: &mut W,
        now: Instant,
    ) -> Result<usize, BridgeError> {
        let mut count = 0usize;
        for _ in 0..MAX_EVENTS_PER_POLL {
            let Some(ev) = self.fresco.poll_event()? else {
                break;
            };
            self.dispatch_fresco_event(ev, guest_writer, now)?;
            count += 1;
        }
        if count > 0 {
            flush_guest(guest_writer)?;
        }
        let menu_count = self.poll_forum_menu_events(guest_writer)?;
        Ok(count.saturating_add(menu_count))
    }

    fn propagate_scale_to_descendant_popups(&mut self, root_guest_win: u32, scale_milli: u32) {
        let max_nodes = self.windows.len();
        let mut queue = Vec::with_capacity(max_nodes.min(MAX_V2_POPUPS_PER_CONN + 1));
        queue.push(root_guest_win);
        let mut idx = 0usize;
        while idx < queue.len() && queue.len() < max_nodes {
            let parent_id = queue[idx];
            idx += 1;
            for (&cid, cw) in &self.windows {
                if cw.is_popup
                    && cw.parent_guest_window == Some(parent_id)
                    && !queue.contains(&cid)
                {
                    queue.push(cid);
                    if queue.len() >= max_nodes {
                        break;
                    }
                }
            }
        }
        for id in queue.into_iter().skip(1) {
            if let Some(w) = self.windows.get_mut(&id) {
                w.scale_milli = scale_milli;
                let (buf_w, buf_h) =
                    peregrinus_input::size_in_device_px(w.logical_w, w.logical_h, scale_milli);
                w.buffer_w = buf_w;
                w.buffer_h = buf_h;
            }
        }
    }

    /// Translate one Fresco [`Event`] into host state updates + FEN1 host messages.
    pub fn dispatch_fresco_event<W: Write>(
        &mut self,
        ev: Event,
        guest_writer: &mut W,
        now: Instant,
    ) -> Result<(), BridgeError> {
        match ev {
            Event::Resized {
                window_id,
                width,
                height,
                scale,
                buffer_width,
                buffer_height,
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    let scale_milli = if scale.is_finite() && scale > 0.0 {
                        (scale * 1000.0).round() as u32
                    } else {
                        DEFAULT_SCALE_MILLI
                    };
                    let clamped_bw = buffer_width.clamp(1, MAX_SURFACE_DIM);
                    let clamped_bh = buffer_height.clamp(1, MAX_SURFACE_DIM);
                    if let Some(w) = self.windows.get_mut(&guest_win) {
                        w.logical_w = if width.is_finite() {
                            (width.round().clamp(1.0, MAX_SURFACE_DIM as f32)) as u32
                        } else {
                            w.logical_w
                        };
                        w.logical_h = if height.is_finite() {
                            (height.round().clamp(1.0, MAX_SURFACE_DIM as f32)) as u32
                        } else {
                            w.logical_h
                        };
                        w.scale_milli = scale_milli;
                        w.buffer_w = clamped_bw;
                        w.buffer_h = clamped_bh;
                    }
                    self.propagate_scale_to_descendant_popups(guest_win, scale_milli);
                    let msg = HostMessage::Input(InputEvent::Resize {
                        window: guest_win,
                        width: clamped_bw,
                        height: clamped_bh,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::FocusChanged {
                window_id,
                gained,
                cause,
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    if gained {
                        self.focused_guest_window = Some(guest_win);
                    } else if self.focused_guest_window == Some(guest_win) {
                        self.focused_guest_window = None;
                    }
                    let wire_cause = if cause <= focus_cause::LAST {
                        cause
                    } else {
                        focus_cause::UNKNOWN
                    };
                    let msg = HostMessage::Input(InputEvent::Focus {
                        window: guest_win,
                        focused: gained,
                        cause: wire_cause,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::CloseRequested { window_id } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    self.close_requested.push(guest_win);
                }
            }
            Event::Appearance(payload) => {
                self.last_appearance = Some(payload);
                let msg = self.appearance_message(payload);
                HostMessage::Appearance(msg).write_to(guest_writer)?;
            }
            Event::PopupPlaced {
                window_id,
                x,
                y,
                width,
                height,
                side,
            } => {
                self.last_popup_placed = Some(PopupPlacedEvent {
                    window_id,
                    x,
                    y,
                    width,
                    height,
                    side,
                });
                if let Some(&guest_popup) = self.fresco_to_guest.get(&window_id) {
                    if self.windows.get(&guest_popup).is_some_and(|w| w.is_popup)
                        && x.is_finite()
                        && y.is_finite()
                        && width.is_finite()
                        && height.is_finite()
                    {
                        let wire_side = if side <= wire_popup_side::LAST {
                            side
                        } else {
                            wire_popup_side::BELOW
                        };
                        // Forward `Event::PopupPlaced` in parent logical points (§12.5).
                        HostMessage::PopupEvent(PopupEvent::Placed {
                            popup_id: guest_popup,
                            x,
                            y,
                            width: width.max(0.0),
                            height: height.max(0.0),
                            side: wire_side,
                        })
                        .write_to(guest_writer)?;
                    }
                }
            }
            Event::PopupDismissed { window_id, reason } => {
                if let Some(&guest_popup) = self.fresco_to_guest.get(&window_id) {
                    if self.windows.get(&guest_popup).is_some_and(|w| w.is_popup) {
                        let wire_reason = if reason <= popup_dismiss::LAST {
                            reason
                        } else {
                            popup_dismiss::PRESS_OUTSIDE
                        };
                        let destroyed = self.destroy_window_and_descendants(guest_popup)?;
                        for dismissed_id in destroyed {
                            self.record_dismissed_popup(dismissed_id);
                        }
                        HostMessage::PopupEvent(PopupEvent::Dismissed {
                            popup_id: guest_popup,
                            reason: wire_reason,
                        })
                        .write_to(guest_writer)?;
                    }
                }
            }
            Event::Key {
                window_id,
                hid_usage,
                pressed,
                modifiers,
                activation,
                repeat,
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    if pressed && !repeat && activation != peregrinus_input::ACTIVATION_NONE {
                        self.ledger.record(guest_win, activation, now);
                    }
                    let usage = if self.config.translate_hid_to_evdev {
                        let Some(evdev) = peregrinus_input::hid_to_evdev(hid_usage) else {
                            return Ok(());
                        };
                        evdev
                    } else {
                        hid_usage
                    };
                    let msg = HostMessage::Input(InputEvent::Key {
                        window: guest_win,
                        usage,
                        pressed,
                        modifiers,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::PointerMotion { window_id, x, y } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    let scale = self
                        .windows
                        .get(&guest_win)
                        .map(|w| w.scale_milli)
                        .unwrap_or(DEFAULT_SCALE_MILLI);
                    let (px, py) = point_in_device_px(x, y, scale);
                    let msg = HostMessage::Input(InputEvent::Motion {
                        window: guest_win,
                        x: px,
                        y: py,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::PointerButton {
                window_id,
                x,
                y,
                button,
                pressed,
                modifiers: _,
                activation,
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    if pressed && activation != peregrinus_input::ACTIVATION_NONE {
                        self.ledger.record(guest_win, activation, now);
                    }
                    let scale = self
                        .windows
                        .get(&guest_win)
                        .map(|w| w.scale_milli)
                        .unwrap_or(DEFAULT_SCALE_MILLI);
                    let (px, py) = point_in_device_px(x, y, scale);
                    HostMessage::Input(InputEvent::Motion {
                        window: guest_win,
                        x: px,
                        y: py,
                    })
                    .write_to(guest_writer)?;
                    HostMessage::Input(InputEvent::Button {
                        window: guest_win,
                        button,
                        pressed,
                    })
                    .write_to(guest_writer)?;
                }
            }
            Event::PointerScroll {
                window_id, dx, dy, ..
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    let scale = self
                        .windows
                        .get(&guest_win)
                        .map(|w| w.scale_milli)
                        .unwrap_or(DEFAULT_SCALE_MILLI);
                    let (sdx, sdy) = point_in_device_px(dx, dy, scale);
                    HostMessage::Input(InputEvent::Scroll {
                        window: guest_win,
                        dx: sdx,
                        dy: sdy,
                    })
                    .write_to(guest_writer)?;
                }
            }
            Event::SlotReleased {
                window_id,
                slot_id,
                buffer_index,
                seq,
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    if let Some(w) = self.windows.get_mut(&guest_win) {
                        if let Some(ring) = w
                            .shm_rings
                            .values_mut()
                            .find(|r| r.fresco_slot_id == slot_id)
                        {
                            ring.on_released(buffer_index, seq);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Consume a focused gesture token to fetch clipboard UTF-8 from Tabula and send
    /// `HostMessage::HostClipboard` to `guest_writer`.
    pub fn paste_from_tabula<W: Write>(
        &mut self,
        guest_window: u32,
        guest_writer: &mut W,
        now: Instant,
    ) -> Result<bool, BridgeError> {
        let Some(token) =
            self.ledger
                .take_for_clipboard(guest_window, self.focused_guest_window, now)
        else {
            return Ok(false);
        };
        let Some(ref mut tabula) = self.tabula else {
            return Ok(false);
        };
        if let Some(text) = tabula.get_utf8(token)? {
            HostMessage::HostClipboard {
                window: guest_window,
                text,
            }
            .write_to(guest_writer)?;
            flush_guest(guest_writer)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Drive a synchronous FEN1 message loop from `guest_reader` / `guest_writer`
    /// until EOF or all windows close (legacy v1-compatible: does not query
    /// `OP_APPEARANCE` on connect).
    pub fn serve_fen1_stream<R: Read, W: Write>(
        &mut self,
        guest_reader: &mut R,
        guest_writer: &mut W,
        mem: &dyn GuestMemoryReader,
    ) -> Result<u64, BridgeError> {
        let _hdr = peregrinus_wire::WindowHeader::read_from(guest_reader)?;
        let mut records = 0u64;
        while let Some(msg) = read_next_guest_message_clean_eof(guest_reader)? {
            records += 1;
            let is_close = matches!(msg, GuestMessage::WindowClose { .. });
            match self.handle_guest_message(msg, mem, Some(guest_writer), Instant::now()) {
                Ok(_) => {}
                Err(e) if is_guest_disconnect(&e) => break,
                Err(e) => return Err(e),
            }
            if !self.has_active_frame() {
                match self.poll_fresco_events(guest_writer, Instant::now()) {
                    Ok(_) => {}
                    Err(e) if is_guest_disconnect(&e) => break,
                    Err(e) => return Err(e),
                }
            }
            if is_close && self.windows.is_empty() {
                break;
            }
        }
        Ok(records)
    }

    /// Drive a synchronous FEN1 v2 message loop from `guest_reader` / `guest_writer`:
    /// reads `WindowHeader`, pushes initial `TAG_APPEARANCE` (`0x84`) from `frescod`
    /// (carrying `host_features`), then serves guest messages and polls Fresco and
    /// Forum bar app-menu events until EOF or all windows close.
    pub fn serve_fen1_stream_v2<R: Read, W: Write>(
        &mut self,
        guest_reader: &mut R,
        guest_writer: &mut W,
        mem: &dyn GuestMemoryReader,
    ) -> Result<u64, BridgeError> {
        let _hdr = peregrinus_wire::WindowHeader::read_from(guest_reader)?;
        match self.push_initial_appearance(guest_writer) {
            Ok(_) => {}
            Err(e) if is_guest_disconnect(&e) => {}
            Err(e) => return Err(e),
        }
        let mut records = 0u64;
        while let Some(msg) = read_next_guest_message_clean_eof(guest_reader)? {
            records += 1;
            let is_close = matches!(msg, GuestMessage::WindowClose { .. });
            match self.handle_guest_message(msg, mem, Some(guest_writer), Instant::now()) {
                Ok(_) => {}
                Err(e) if is_guest_disconnect(&e) => break,
                Err(e) => return Err(e),
            }
            if !self.has_active_frame() {
                match self.poll_fresco_events(guest_writer, Instant::now()) {
                    Ok(_) => {}
                    Err(e) if is_guest_disconnect(&e) => break,
                    Err(e) => return Err(e),
                }
            }
            if is_close && self.windows.is_empty() {
                break;
            }
        }
        Ok(records)
    }
}

/// Flush the guest FEN1 stream, mapping I/O errors to `BridgeError::Wire(WireError::Io(_))`
/// so buffered writers preserve the `is_guest_disconnect` distinction from `frescod` transport
/// errors (`BridgeError::Io`).
fn flush_guest<W: Write>(w: &mut W) -> Result<(), BridgeError> {
    w.flush().map_err(|e| BridgeError::Wire(WireError::Io(e)))
}

/// True only when writing to the guest FEN1 stream encountered `BrokenPipe` or
/// `ConnectionReset`. `frescod` transport errors (`BridgeError::Io` / `BridgeError::Fresco`)
/// always return `false` and remain strictly fail-closed.
fn is_guest_disconnect(e: &BridgeError) -> bool {
    matches!(
        e,
        BridgeError::Wire(WireError::Io(io_err))
            if matches!(
                io_err.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            )
    )
}

/// Read the next framed FEN1 guest record, treating clean EOF (`Ok(0)`) and
/// record-boundary `ConnectionReset` (`got == 0`) as `Ok(None)`. Any partial
/// 1..=3 byte prefix or mid-body truncation/reset fails closed as `Err`.
fn read_next_guest_message_clean_eof<R: Read>(r: &mut R) -> Result<Option<GuestMessage>, BridgeError> {
    let mut len_buf = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        let Some(dst) = len_buf.get_mut(got..) else {
            break;
        };
        match r.read(dst) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err(BridgeError::Wire(WireError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated FEN1 record length",
                ))));
            }
            Ok(n) => got = got.saturating_add(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if got == 0 && e.kind() == io::ErrorKind::ConnectionReset => {
                return Ok(None);
            }
            Err(e) => return Err(BridgeError::Wire(WireError::Io(e))),
        }
    }

    let mut chained = io::Cursor::new(len_buf).chain(r);
    match GuestMessage::read_from(&mut chained)? {
        Some(msg) => Ok(Some(msg)),
        None => Err(BridgeError::Wire(WireError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF in FEN1 record",
        )))),
    }
}

