//! FEN1 (`peregrinus-wire`) <-> `fresco-client` Path A bridge.
//!
//! Translates FEN1 guest graphics/clipboard/window/popup records into Fresco
//! Path A texture-slot + scene-node + present operations (`upload_blob`,
//! `slot_set_texture`, `slot_update_region`, `scene_node_texture`,
//! `window_present_with_damage`, `window_set_title`, `popup_create`,
//! `popup_place`), and translates Fresco async events back into FEN1 `ACK`
//! (`0x81`) and `INPUT` (`0x82`) messages.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::time::Instant;

use fresco_client::{Connection as FrescoConn, DamageRect, Event};
use fresco_protocol::{
    popup_align, popup_side, PopupPlacedEvent, RectParams, SlotKind, SlotSetShmPayload,
    TextureDesc, TextureFormat, TextureParams, WindowHints,
};
use peregrinus_input::{point_in_device_px, ActivationLedger, DEFAULT_SCALE_MILLI};
use peregrinus_wire::{
    Ack, FrameBegin, GuestMessage, HostMessage, InputEvent, SceneOp, ShmSurfaceDesc,
    MAX_RECORD_BYTES, MAX_SURFACE_DIM,
};
use sha2::{Digest, Sha256};

use crate::error::BridgeError;
use crate::pixel::{
    convert_to_rgba8, extract_subrect_rgba8, plan_horizontal_bands, HorizontalBand, TextureBudget,
    MAX_BAND_BYTES,
};
use crate::shm::{ShmSlotRing, MAX_RING_BUFFERS, MIN_RING_BUFFERS};
use crate::tabula::TabulaClient;

const MAX_EVENTS_PER_POLL: usize = 256;
const MAX_BLOBS_CACHED: usize = 4096;
const MAX_BLOB_TOTAL_BYTES: usize = 256 * 1024 * 1024;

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
    bands: Vec<BandBinding>,
}

#[derive(Debug, Clone, Copy)]
struct BandBinding {
    band: HorizontalBand,
    fresco_slot_id: u32,
    fresco_node_id: u32,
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
    /// Guest slot_id -> bound Path A tile slots.
    slots: HashMap<u32, TiledSlotState>,
    /// Guest node_id -> Fresco node_id for explicit rect/surface nodes.
    nodes: HashMap<u32, u32>,
    /// Guest slot_id -> RGBA8 shadow copy (bounded within TextureBudget) for
    /// partial damage updates when tiled.
    rgba_cache: HashMap<u32, (u32, u32, Vec<u8>)>,
    active_frame: Option<FrameBegin>,
    pending_damage: Option<DamageRect>,
    /// Last node_id bound via `NODE_SET_SURFACE` per slot (when using explicit single-slot op).
    surface_nodes: HashMap<u32, u32>,
    /// Guest slot_id -> double/triple-buffered sealed SHM ring (`OP_SLOT_SET_SHM`).
    shm_rings: HashMap<u32, ShmSlotRing>,
}

#[derive(Debug)]
struct BlobCache {
    entries: HashMap<[u8; 32], Vec<u8>>,
    order: VecDeque<[u8; 32]>,
    total_bytes: usize,
}

impl Default for BlobCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }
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

/// Stateful FEN1 <-> Fresco Path A bridge.
pub struct FrescoBridge {
    fresco: FrescoConn,
    config: FrescoBridgeConfig,
    use_shm_slots: bool,
    shm_buffers: usize,
    tabula: Option<TabulaClient>,
    ledger: ActivationLedger,
    budget: TextureBudget,
    blobs: BlobCache,
    windows: HashMap<u32, GuestWindow>,
    fresco_to_guest: HashMap<u32, u32>,
    focused_guest_window: Option<u32>,
    active_frame_window: Option<u32>,
    close_requested: Vec<u32>,
    last_popup_placed: Option<PopupPlacedEvent>,
    next_fresco_slot: u32,
    next_fresco_node: u32,
}

impl FrescoBridge {
    /// Create a new Path A bridge around a connected `fresco_client::Connection`.
    pub fn new(fresco: FrescoConn, config: FrescoBridgeConfig) -> Self {
        Self {
            fresco,
            config,
            use_shm_slots: false,
            shm_buffers: MIN_RING_BUFFERS,
            tabula: None,
            ledger: ActivationLedger::new(),
            budget: TextureBudget::new(),
            blobs: BlobCache::default(),
            windows: HashMap::new(),
            fresco_to_guest: HashMap::new(),
            focused_guest_window: None,
            active_frame_window: None,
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
        let w = width.clamp(1, MAX_SURFACE_DIM);
        let h = height.clamp(1, MAX_SURFACE_DIM);
        let hints = WindowHints {
            server_decorations: Some(!self.config.client_decorations),
            ..Default::default()
        };
        let fresco_id = self
            .fresco
            .window_create(w, h, self.config.title.clone(), hints)?;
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
                slots: HashMap::new(),
                nodes: HashMap::new(),
                rgba_cache: HashMap::new(),
                active_frame: None,
                pending_damage: None,
                surface_nodes: HashMap::new(),
                shm_rings: HashMap::new(),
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
        let parent_fresco = self
            .windows
            .get(&parent_guest_window)
            .map(|w| w.fresco_id)
            .ok_or(BridgeError::Invalid("unknown parent guest window for popup"))?;
        if side > popup_side::LEFT || align > popup_align::END {
            return Err(BridgeError::Invalid("invalid popup side or align"));
        }
        let w = width.clamp(1, MAX_SURFACE_DIM);
        let h = height.clamp(1, MAX_SURFACE_DIM);
        let fresco_id = self
            .fresco
            .popup_create(parent_fresco, anchor, side, align, w, h, grab)?;
        let scale = self.fresco.window_scale(fresco_id);
        let scale_milli = if scale.is_finite() && scale > 0.0 {
            (scale * 1000.0).round() as u32
        } else {
            DEFAULT_SCALE_MILLI
        };
        self.windows.insert(
            guest_popup,
            GuestWindow {
                fresco_id,
                logical_w: w,
                logical_h: h,
                scale_milli,
                buffer_w: w,
                buffer_h: h,
                is_popup: true,
                slots: HashMap::new(),
                nodes: HashMap::new(),
                rgba_cache: HashMap::new(),
                active_frame: None,
                pending_damage: None,
                surface_nodes: HashMap::new(),
                shm_rings: HashMap::new(),
            },
        );
        self.fresco_to_guest.insert(fresco_id, guest_popup);
        Ok(fresco_id)
    }

    /// Reposition or show an existing popup (`OP_POPUP_PLACE`).
    pub fn place_popup(
        &mut self,
        guest_popup: u32,
        anchor: [f32; 4],
        side: u8,
        align: u8,
        width: u32,
        height: u32,
    ) -> Result<(), BridgeError> {
        let w = self
            .windows
            .get(&guest_popup)
            .ok_or(BridgeError::Invalid("unknown guest popup"))?;
        if !w.is_popup {
            return Err(BridgeError::Invalid("window is not a popup"));
        }
        let fresco_id = w.fresco_id;
        self.fresco.popup_place(
            fresco_id,
            anchor,
            side,
            align,
            width.clamp(1, MAX_SURFACE_DIM),
            height.clamp(1, MAX_SURFACE_DIM),
        )?;
        Ok(())
    }

    pub fn last_popup_placed(&self) -> Option<PopupPlacedEvent> {
        self.last_popup_placed
    }

    fn alloc_fresco_slot(&mut self) -> Result<u32, BridgeError> {
        let id = self.next_fresco_slot;
        self.next_fresco_slot = self
            .next_fresco_slot
            .checked_add(1)
            .ok_or(BridgeError::Overflow("fresco slot id"))?;
        Ok(id)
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
        let need_new_ring = match self
            .windows
            .get(&guest_window)
            .and_then(|w| w.shm_rings.get(&guest_slot))
        {
            Some(r) if r.width == width && r.height == height => None,
            Some(old) => Some((old.fresco_slot_id, old.fresco_node_id)),
            None => Some((self.alloc_fresco_slot()?, self.alloc_fresco_node()?)),
        };
        if let Some((fslot, fnode)) = need_new_ring {
            let buf_count = self
                .shm_buffers
                .clamp(MIN_RING_BUFFERS, MAX_RING_BUFFERS);
            let ring = ShmSlotRing::allocate(
                &mut self.budget,
                fresco_id,
                guest_slot,
                fslot,
                fnode,
                width,
                height,
                buf_count,
            )?;
            if let Some(w) = self.windows.get_mut(&guest_window) {
                w.shm_rings.insert(guest_slot, ring);
            }
        }

        let (fslot, fnode, frame_bytes, buffer_index, seq, raw_fd) = {
            let w = self
                .windows
                .get_mut(&guest_window)
                .ok_or(BridgeError::Invalid("missing guest window"))?;
            let ring = w
                .shm_rings
                .get_mut(&guest_slot)
                .ok_or(BridgeError::Invalid("missing SHM ring"))?;
            let (bi, sq, fd) = ring.write_next(&rgba)?;
            (ring.fresco_slot_id, ring.fresco_node_id, ring.frame_bytes, bi, sq, fd)
        };

        let win_u16 = u16::try_from(fresco_id)
            .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
        self.fresco.set_default_window(win_u16);
        self.fresco.scene_frame_begin()?;
        let res = (|| -> Result<(), BridgeError> {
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
                    damage: damage.map(|d| [d.x, d.y, d.w, d.h]),
                },
                raw_fd,
            )?;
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
            Ok(())
        })();
        let end_res = if res.is_ok() {
            self.fresco.scene_frame_end()
        } else {
            Ok(())
        };
        if res.is_err() || end_res.is_err() {
            if let Some(ring) = self
                .windows
                .get_mut(&guest_window)
                .and_then(|w| w.shm_rings.get_mut(&guest_slot))
            {
                ring.cancel_in_flight(buffer_index, seq);
            }
        }
        res?;
        end_res?;

        if let Some(w) = self.windows.get_mut(&guest_window) {
            w.pending_damage = Some(damage.unwrap_or(DamageRect {
                x: 0,
                y: 0,
                w: width,
                h: height,
            }));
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
        rgba: Vec<u8>,
        damage: Option<DamageRect>,
    ) -> Result<(), BridgeError> {
        if self.use_shm_slots {
            return self.upload_rgba_shm_surface(
                guest_window,
                guest_slot,
                width,
                height,
                rgba,
                damage,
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
        self.budget
            .reserve(fresco_id, guest_slot, expected_len as u64)?;

        let planned = plan_horizontal_bands(width, height, MAX_BAND_BYTES)?;

        let existing = self
            .windows
            .get(&guest_window)
            .and_then(|w| w.slots.get(&guest_slot))
            .cloned();

        let can_damage_update = matches!(
            (&existing, damage),
            (Some(ex), Some(d))
                if ex.width == width
                    && ex.height == height
                    && ex.bands.len() == planned.len()
                    && d.w > 0
                    && d.h > 0
                    && d.x.checked_add(d.w).is_some_and(|r| r <= width)
                    && d.y.checked_add(d.h).is_some_and(|b| b <= height)
        );

        let win_u16 = u16::try_from(fresco_id)
            .map_err(|_| BridgeError::Overflow("fresco window_id u16"))?;
        self.fresco.set_default_window(win_u16);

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
                        &rgba,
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
                w.rgba_cache.insert(guest_slot, (width, height, rgba));
                w.pending_damage = Some(dmg);
            }
            return Ok(());
        }

        // Full bind (initial upload or dimension change). Reuse existing slot/node IDs where available.
        let mut new_bindings = Vec::with_capacity(planned.len());
        let old_bands = existing.map(|e| e.bands).unwrap_or_default();

        self.fresco.scene_frame_begin()?;
        for (idx, band) in planned.iter().enumerate() {
            let (slot_id, node_id) = match old_bands.get(idx) {
                Some(prev) => (prev.fresco_slot_id, prev.fresco_node_id),
                None => (self.alloc_fresco_slot()?, self.alloc_fresco_node()?),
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
            new_bindings.push(BandBinding {
                band: *band,
                fresco_slot_id: slot_id,
                fresco_node_id: node_id,
            });
        }
        // Clear any leftover bands if the surface shrunk.
        if old_bands.len() > new_bindings.len() {
            for stale in &old_bands[new_bindings.len()..] {
                self.fresco.scene_node_clear(stale.fresco_node_id)?;
                self.fresco.slot_clear(stale.fresco_slot_id)?;
            }
        }
        self.fresco.scene_frame_end()?;

        if let Some(w) = self.windows.get_mut(&guest_window) {
            w.slots.insert(
                guest_slot,
                TiledSlotState {
                    width,
                    height,
                    bands: new_bindings,
                },
            );
            w.rgba_cache.insert(guest_slot, (width, height, rgba));
            w.pending_damage = Some(damage.unwrap_or(DamageRect {
                x: 0,
                y: 0,
                w: width,
                h: height,
            }));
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
                if self.active_frame_window.is_some() {
                    return Err(BridgeError::Invalid("nested BEGIN while frame already active"));
                }
                self.ensure_window(fb.window, fb.width, fb.height)?;
                if let Some(w) = self.windows.get_mut(&fb.window) {
                    w.active_frame = Some(fb);
                    w.pending_damage = None;
                }
                self.active_frame_window = Some(fb.window);
                Ok(None)
            }
            GuestMessage::Blob(bytes) => {
                self.blobs.insert(bytes)?;
                Ok(None)
            }
            GuestMessage::Op(op_rec) => {
                let active_win = self
                    .active_frame_window
                    .ok_or(BridgeError::Invalid("unframed OP outside BEGIN..END"))?;
                let scene_op = op_rec.decode_scene_op()?;
                self.handle_scene_op(active_win, scene_op)?;
                Ok(None)
            }
            GuestMessage::ShmSurface(desc) => {
                let active_win = self
                    .active_frame_window
                    .ok_or(BridgeError::Invalid("unframed SHM_SURFACE outside BEGIN..END"))?;
                self.handle_shm_surface(active_win, &desc, mem)?;
                Ok(None)
            }
            GuestMessage::End { version } => {
                let guest_win = self
                    .active_frame_window
                    .take()
                    .ok_or(BridgeError::Invalid("END without active BEGIN"))?;
                let target = self
                    .windows
                    .get_mut(&guest_win)
                    .and_then(|w| {
                        let fb = w.active_frame.take()?;
                        let dmg = w.pending_damage.take();
                        Some((w.fresco_id, fb, dmg))
                    })
                    .ok_or(BridgeError::Invalid("END missing active window frame state"))?;
                let (fresco_id, fb, damage) = target;
                if fb.version != version {
                    return Err(BridgeError::Invalid("END version mismatch"));
                }
                if let Some(dmg) = damage {
                    self.fresco.window_present_with_damage(fresco_id, dmg)?;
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
                    writer.flush()?;
                }
                Ok(None)
            }
            GuestMessage::WindowClose { window } => {
                if self.active_frame_window == Some(window) {
                    self.active_frame_window = None;
                }
                if let Some(w) = self.windows.remove(&window) {
                    self.fresco_to_guest.remove(&w.fresco_id);
                    self.budget.release_window(w.fresco_id);
                    self.ledger.clear_window(window);
                    if self.focused_guest_window == Some(window) {
                        self.focused_guest_window = None;
                    }
                    self.fresco.window_destroy(w.fresco_id)?;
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
        }
    }

    fn handle_scene_op(&mut self, guest_window: u32, op: SceneOp) -> Result<(), BridgeError> {
        match op {
            SceneOp::SlotSetBlob {
                slot_id,
                width,
                height,
                format,
                sha256,
            } => {
                let raw = self
                    .blobs
                    .get(&sha256)
                    .ok_or(BridgeError::Invalid("SlotSetBlob references unknown blob hash"))?
                    .to_vec();
                let stride = width
                    .checked_mul(4)
                    .ok_or(BridgeError::Overflow("stride"))?;
                let rgba = convert_to_rgba8(&raw, width, height, stride, format)?;
                self.upload_rgba_surface(guest_window, slot_id, width, height, rgba, None)?;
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
                // Merge into cached RGBA buffer when tiled across bands, or pass through
                // directly if the slot is already a single band.
                let cached = self
                    .windows
                    .get_mut(&guest_window)
                    .and_then(|w| w.rgba_cache.remove(&slot_id));
                if let Some((surf_w, surf_h, mut surf_rgba)) = cached {
                    let right = x.checked_add(width).ok_or(BridgeError::Overflow("x+w"))?;
                    let bottom = y.checked_add(height).ok_or(BridgeError::Overflow("y+h"))?;
                    if right > surf_w || bottom > surf_h {
                        self.windows
                            .get_mut(&guest_window)
                            .map(|w| w.rgba_cache.insert(slot_id, (surf_w, surf_h, surf_rgba)));
                        return Err(BridgeError::Invalid("SlotUpdateRegion exceeds surface bounds"));
                    }
                    let full_stride = usize::try_from(surf_w)
                        .ok()
                        .and_then(|w| w.checked_mul(4))
                        .ok_or(BridgeError::Overflow("surf_w * 4"))?;
                    let patch_stride = usize::try_from(width)
                        .ok()
                        .and_then(|w| w.checked_mul(4))
                        .ok_or(BridgeError::Overflow("width * 4"))?;
                    let x_bytes = usize::try_from(x)
                        .ok()
                        .and_then(|xi| xi.checked_mul(4))
                        .ok_or(BridgeError::Overflow("x * 4"))?;
                    let y_usize = usize::try_from(y).map_err(|_| BridgeError::Overflow("y"))?;
                    let height_usize =
                        usize::try_from(height).map_err(|_| BridgeError::Overflow("height"))?;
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
                        let dst_slice = surf_rgba
                            .get_mut(dst_off..dst_end)
                            .ok_or(BridgeError::Invalid("SlotUpdateRegion dst out of bounds"))?;
                        let src_slice = rgba_patch
                            .get(src_off..src_end)
                            .ok_or(BridgeError::Invalid("SlotUpdateRegion src out of bounds"))?;
                        dst_slice.copy_from_slice(src_slice);
                    }
                    self.upload_rgba_surface(
                        guest_window,
                        slot_id,
                        surf_w,
                        surf_h,
                        surf_rgba,
                        Some(dmg),
                    )?;
                } else {
                    return Err(BridgeError::Invalid(
                        "SlotUpdateRegion on unbound slot",
                    ));
                }
            }
            SceneOp::SlotClear { slot_id } => {
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    let fresco_id = w.fresco_id;
                    let win_u16 = u16::try_from(fresco_id)
                        .map_err(|_| BridgeError::Overflow("fresco_id u16"))?;
                    self.fresco.set_default_window(win_u16);
                    if let Some(tiled) = w.slots.remove(&slot_id) {
                        for b in tiled.bands {
                            self.fresco.scene_node_clear(b.fresco_node_id)?;
                            self.fresco.slot_clear(b.fresco_slot_id)?;
                        }
                    }
                    if let Some(ring) = w.shm_rings.remove(&slot_id) {
                        self.fresco.scene_node_clear(ring.fresco_node_id)?;
                        self.fresco.slot_clear(ring.fresco_slot_id)?;
                    }
                    w.rgba_cache.remove(&slot_id);
                    self.budget.release(fresco_id, slot_id);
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
                let win_u16 = u16::try_from(fresco_id)
                    .map_err(|_| BridgeError::Overflow("fresco_id u16"))?;
                self.fresco.set_default_window(win_u16);
                let fnode = match self
                    .windows
                    .get(&guest_window)
                    .and_then(|w| w.nodes.get(&node_id))
                    .copied()
                {
                    Some(n) => n,
                    None => {
                        let n = self.alloc_fresco_node()?;
                        if let Some(w) = self.windows.get_mut(&guest_window) {
                            w.nodes.insert(node_id, n);
                        }
                        n
                    }
                };
                self.fresco.scene_node_rect(
                    fnode,
                    RectParams {
                        x: x as f32,
                        y: y as f32,
                        w: width as f32,
                        h: height as f32,
                        r: f32::from(rgba[0]) / 255.0,
                        g: f32::from(rgba[1]) / 255.0,
                        b: f32::from(rgba[2]) / 255.0,
                        a: f32::from(rgba[3]) / 255.0,
                        radius: 0.0,
                    },
                )?;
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
                // Tiled slots already install their band TextureParams nodes; if the slot is a single band
                // we update its placement node when coordinates/dimensions differ.
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    w.surface_nodes.insert(slot_id, node_id);
                    let fresco_id = w.fresco_id;
                    if let Some(tiled) = w.slots.get(&slot_id) {
                        if tiled.bands.len() == 1 {
                            let b = tiled.bands[0];
                            let win_u16 = u16::try_from(fresco_id)
                                .map_err(|_| BridgeError::Overflow("fresco_id u16"))?;
                            self.fresco.set_default_window(win_u16);
                            self.fresco.scene_node_texture(
                                b.fresco_node_id,
                                TextureParams {
                                    x: x as f32,
                                    y: y as f32,
                                    w: width as f32,
                                    h: height as f32,
                                    slot_id: b.fresco_slot_id,
                                },
                            )?;
                        }
                    }
                }
            }
            SceneOp::NodeClear { node_id } => {
                if let Some(w) = self.windows.get_mut(&guest_window) {
                    if let Some(fnode) = w.nodes.remove(&node_id) {
                        let win_u16 = u16::try_from(w.fresco_id)
                            .map_err(|_| BridgeError::Overflow("fresco_id u16"))?;
                        self.fresco.set_default_window(win_u16);
                        self.fresco.scene_node_clear(fnode)?;
                    }
                }
            }
            SceneOp::NodeSetMesh { .. } => {
                // Retained meshes deferred beyond Path A 2D surface scope.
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
        let rgba = convert_to_rgba8(&raw, desc.width, desc.height, desc.stride, desc.format)?;
        let dmg = DamageRect {
            x: desc.dmg_x,
            y: desc.dmg_y,
            w: desc.dmg_w,
            h: desc.dmg_h,
        };
        self.upload_rgba_surface(
            guest_window,
            desc.slot_id,
            desc.width,
            desc.height,
            rgba,
            Some(dmg),
        )
    }

    /// Drain pending Fresco events (bounded) and forward translated FEN1 `INPUT`
    /// (`0x82`) events to `guest_writer`.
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
            guest_writer.flush()?;
        }
        Ok(count)
    }

    /// Translate one Fresco [`Event`] into host state updates + FEN1 `InputEvent`s.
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
                        w.buffer_w = buffer_width.clamp(1, MAX_SURFACE_DIM);
                        w.buffer_h = buffer_height.clamp(1, MAX_SURFACE_DIM);
                    }
                    let msg = HostMessage::Input(InputEvent::Resize {
                        window: guest_win,
                        width: buffer_width,
                        height: buffer_height,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::FocusChanged {
                window_id, gained, ..
            } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    if gained {
                        self.focused_guest_window = Some(guest_win);
                    } else if self.focused_guest_window == Some(guest_win) {
                        self.focused_guest_window = None;
                    }
                    let msg = HostMessage::Input(InputEvent::Focus {
                        window: guest_win,
                        focused: gained,
                    });
                    msg.write_to(guest_writer)?;
                }
            }
            Event::CloseRequested { window_id } => {
                if let Some(&guest_win) = self.fresco_to_guest.get(&window_id) {
                    self.close_requested.push(guest_win);
                }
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
            guest_writer.flush()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Drive a synchronous FEN1 message loop from `guest_reader` / `guest_writer`
    /// until EOF or all windows close.
    pub fn serve_fen1_stream<R: Read, W: Write>(
        &mut self,
        guest_reader: &mut R,
        guest_writer: &mut W,
        mem: &dyn GuestMemoryReader,
    ) -> Result<u64, BridgeError> {
        let _hdr = peregrinus_wire::WindowHeader::read_from(guest_reader)?;
        let mut records = 0u64;
        while let Some(msg) = GuestMessage::read_from(guest_reader)? {
            records += 1;
            let is_close = matches!(msg, GuestMessage::WindowClose { .. });
            self.handle_guest_message(msg, mem, Some(guest_writer), Instant::now())?;
            let _ = self.poll_fresco_events(guest_writer, Instant::now());
            if is_close && self.windows.is_empty() {
                break;
            }
        }
        Ok(records)
    }
}
