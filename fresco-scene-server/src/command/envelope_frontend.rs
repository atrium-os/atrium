//! Aqueduct-envelope command dispatcher for fresco-protocol's
//! CLASS_DISPLAY dictionary.
//!
//! Replaces the legacy 128-byte `Command`/`Completion` `CommandFrontend`
//! at the M2 hard cutover. Built alongside the legacy frontend during
//! M2.6a-d (this milestone); legacy code is deleted in a single
//! atomic cutover commit alongside the demo + socket-lib + frescod
//! rewrites (M2.7).
//!
//! Design (per `docs/spec/fresco-production-rollout.md` M2.6 conversation):
//!
//! - **Per-window scene state** (`WindowSceneState`) lives keyed by
//!   `WindowId`. Each window's `rect_nodes` and `texture_nodes` maps
//!   are direct projections of the wire-format `OP_SCENE_NODE_SET`
//!   stream — no intermediate SceneGraph traversal. This is how the
//!   per-node-delta model maps onto HeadlessRenderer's
//!   `set_rect_nodes(Vec<SceneNode>)` / `set_texture_batches(...)`
//!   API at zero translation cost.
//!
//! - **Compositor + CasStore are shared with the legacy frontend**
//!   during the transition — same `Arc<Mutex<...>>` references. Both
//!   dispatchers see the same window registry, ownership, focus, and
//!   CAS cache. After the M2.7 cutover, legacy frontend is gone and
//!   only EnvelopeFrontend touches them.
//!
//! - **Per-client window ownership** is enforced at every routable
//!   dispatch (matches legacy frontend's pattern at
//!   `command/frontend.rs:119`). Ops carry their target `window_id`
//!   in the envelope's `flags` field; the dispatcher rejects any op
//!   whose target window isn't owned by the dispatching client.
//!
//! - **Scene frame boundaries** (`OP_SCENE_FRAME_BEGIN/END`) bracket
//!   batches of node updates. Renderer reads `WindowSceneState` only
//!   between frames; `in_frame` flag tracks the boundary.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aqueduct::Message;
use fresco_protocol::{
    control, decode, encode, scene_ops,
    SceneNodeClearPayload,
    SlotSetPayload, SlotClearPayload, SlotUpdateRegionPayload, SlotKind, TextureDesc, TextureFormat,
    RectParams, TextureParams, TextureXfParams, TexturePerspParams, PathParams, GlyphRunParams, FillParams, FillTransformParams,
    WindowCreatePayload, WindowDestroyPayload,
    WindowSetTitlePayload, WindowSetHintsPayload,
    WindowRequestClosePayload, WindowPresentPayload, WindowFocusParentPayload,
    WindowPresentDamagePayload, DamageRect,
    FontOpenPayload, FontOpenResponse, FontClosePayload, TextRunInstallPayload,
    TextMeasurePayload, TextMeasureResponse,
    WmSurfaceInfo, WmEnumerateReply, WmRect,
    WmDeclareLayoutPayload, WmSetRenderingPayload,
};
use aqueduct::envelope::flag;
use fresco_vulkan::UploadRequest;
use crate::text::{TextEngine, SharedTextEngine, PendingAtlasUpload};

use crate::cas::store::CasStore;
use crate::window::Compositor;

/// Per-window retained-mode scene state, populated by the wire-op
/// stream and consumed by the renderer each frame.
///
/// `rect_nodes` and `texture_nodes` are keyed by the wire-format
/// `node_id` (a `u32` chosen by the client). Last-write-wins on
/// repeated SET to the same node_id; CLEAR removes.
///
/// `in_frame` tracks whether we're between FRAME_BEGIN and FRAME_END.
/// Future: surfacing this to the renderer lets it skip render until
/// the client commits a frame, avoiding partial-state flickers. POC
/// for now treats it as informational only.
#[derive(Default)]
pub struct WindowSceneState {
    pub rect_nodes:      HashMap<u32, RectParams>,
    pub texture_nodes:   HashMap<u32, TextureParams>,
    pub texture_xf_nodes: HashMap<u32, TextureXfParams>,
    pub texture_persp_nodes: HashMap<u32, TexturePerspParams>,
    pub path_nodes:      HashMap<u32, PathParams>,
    pub glyph_run_nodes: HashMap<u32, GlyphRunParams>,
    pub fill_nodes:      HashMap<u32, FillParams>,
    pub mesh_nodes:      HashMap<u32, fresco_protocol::mesh::MeshParams>,
    pub mesh_views:      HashMap<u32, fresco_protocol::mesh::MeshViewParams>,
    /// Glyph runs drawn turned (`ATRIUM_TEXT_GLYPH_TURN`), by node id; an
    /// entry counts only while that node is a glyph run, and setting the
    /// run again removes it (upright again).
    pub glyph_turns:     HashMap<u32, [f32; 4]>,
    /// Groups (fresco-scene-groups.md); see `command::groups`.
    pub group_nodes:     HashMap<u32, fresco_protocol::GroupParams>,
    /// Where placed leaves sit (a group's own place is in its params).
    pub placements:      HashMap<u32, fresco_protocol::PlaceParams>,
    pub slot_table:      HashMap<u32, [u8; 32]>,
    pub in_frame:        bool,
    /// Number of explicit frame ends received for this window.
    pub committed_frames: u64,
    /// The owner requested frame-bound activation receipts for this window.
    pub track_presentation: bool,

    /// `node_id → client_id` for every live node in this window,
    /// regardless of which op-kind map holds it. Used by
    /// `forget_client_writes` on disconnect to purge only the
    /// disconnecting client's contributions (relevant for the shared
    /// screen window — id 0 — where multiple clients can write).
    pub node_writers: HashMap<u32, u8>,
    /// `slot_id → client_id` for every live slot binding in this
    /// window. Same purpose as `node_writers`.
    pub slot_writers: HashMap<u32, u8>,
    /// The size and format each live slot is bound with.
    pub slot_kinds: HashMap<u32, TextureDesc>,

    /// PT: damage rectangle from the most recent
    /// `OP_WINDOW_PRESENT_DAMAGE`, in window-local pixels. `Some` means
    /// the next present should recomposite only this region (the
    /// compositor scissors to it); `None` means a whole-surface
    /// present. Consumed by the renderer/compositor each present.
    pub pending_damage: Option<DamageRect>,

    /// What each node and bound slot costs, by writer (`crate::budget`).
    pub node_ledger: crate::budget::Ledger,
    pub slot_ledger: crate::budget::Ledger,

    /// Declarative animations running on this window's groups
    /// (`command::anims`), the groups' values for the frame being packed,
    /// and the finished ones not yet told to their client.
    pub anims: Vec<super::anims::Anim>,
    pub anim_now: HashMap<u32, fresco_protocol::GroupParams>,
    pub anim_done: Vec<fresco_protocol::AnimationFinishedEvent>,
}

impl WindowSceneState {
    pub fn new() -> Self { Self::default() }

    /// Snapshot the rect-op nodes as `fresco_vulkan::SceneNode` ordered
    /// by ascending `node_id`. Clients that allocate node ids in
    /// insertion order (Pergola does) get z-order-stable rendering:
    /// the rect with the smallest id is drawn first (background),
    /// later ids paint on top. Without this ordering, `HashMap.values()`
    /// produces a hash-randomized order and same-color rects get
    /// visually clobbered when a later-drawn rect happens to cover them.
    ///
    /// Returns a fresh `Vec` each call — the renderer takes ownership.
    /// Cost: O(N_rects log N_rects) for the sort; still µs-range for
    /// typical scenes.
    pub fn extract_rect_nodes(&self) -> Vec<fresco_vulkan::SceneNode> {
        let mut entries: Vec<(&u32, &RectParams)> = self.rect_nodes.iter().collect();
        entries.sort_by_key(|(id, _)| **id);
        entries.into_iter().map(|(_, p)| fresco_vulkan::SceneNode {
            position: [p.x, p.y],
            size:     [p.w, p.h],
            color:    [p.r, p.g, p.b, p.a],
            radius:   p.radius,
            _pad:     [0.0; 3],
        }).collect()
    }

    /// Snapshot the path-op nodes (rotated quads), ordered by ascending
    /// `node_id` for z-order stability — see `extract_rect_nodes`.
    pub fn extract_path_nodes(&self) -> Vec<fresco_vulkan::PathNode> {
        let mut entries: Vec<(&u32, &PathParams)> = self.path_nodes.iter().collect();
        entries.sort_by_key(|(id, _)| **id);
        entries.into_iter().map(|(_, p)| fresco_vulkan::PathNode {
            model: [p.cx, p.cy, p.length, p.width],
            extra: [p.angle, 0.0, 0.0, 0.0],
            color: [p.r, p.g, p.b, p.a],
        }).collect()
    }

    /// Group glyph_run nodes by atlas slot into
    /// `fresco_vulkan::GlyphRunBatch`es. Each batch carries its
    /// scene nodes (one per text run sharing this atlas) and a
    /// concatenated glyphs vector with adjusted per-node
    /// `meta[1]` (glyph_offset) so the GPU kernel reads each run's
    /// glyphs from the right slice.
    ///
    /// The runs themselves are not pre-translated by window
    /// position here — the merge step in frescod's render loop
    /// adds the window offset, the same way it does for rect and
    /// path nodes.
    pub fn extract_glyph_run_batches(&self)
        -> Vec<fresco_vulkan::GlyphRunBatch>
    {
        /* Same id-ordering trick as extract_rect_nodes — preserves the
         * client's insertion order so text rendered later overlaps
         * text rendered earlier. Within a single batch (one atlas
         * slot), glyph runs are appended in id order. */
        let mut entries: Vec<(&u32, &GlyphRunParams)>
            = self.glyph_run_nodes.iter().collect();
        entries.sort_by_key(|(id, _)| **id);
        let mut by_slot:
            HashMap<u32, fresco_vulkan::GlyphRunBatch> = HashMap::new();
        for (_, run) in entries {
            let entry = by_slot.entry(run.atlas_slot_id)
                .or_insert_with(|| fresco_vulkan::GlyphRunBatch {
                    atlas_slot_id: run.atlas_slot_id,
                    nodes:  Vec::new(),
                    glyphs: Vec::new(),
                });
            let glyph_offset = entry.glyphs.len() as i32;
            entry.nodes.push(fresco_vulkan::GlyphRunNode {
                origin:    [run.x, run.y, 0.0, 0.0],
                atlas_dim: [run.atlas_width  as f32,
                            run.atlas_height as f32,
                            0.0, 0.0],
                color:     [run.r, run.g, run.b, run.a],
                meta:      [run.glyphs.len() as i32, glyph_offset, 0, 0],
            });
            for g in &run.glyphs {
                entry.glyphs.push(fresco_vulkan::GlyphInstance {
                    d_offset: [g.dx, g.dy],
                    atlas_uv: [g.atlas_u as f32, g.atlas_v as f32,
                               g.atlas_w as f32, g.atlas_h as f32],
                    bearing:  [g.bearing_x, g.bearing_y],
                    ..Default::default()
                });
            }
        }
        by_slot.into_values().collect()
    }

    /// Group texture ops by `slot_id` into `TextureBatch`es. The
    /// renderer issues one dispatch+draw cycle per batch since each
    /// batch uses a different bound texture.
    pub fn extract_texture_batches(&self) -> Vec<fresco_vulkan::TextureBatch> {
        let mut by_slot: HashMap<u32, Vec<fresco_vulkan::TextureNode>> =
            HashMap::new();
        for p in self.texture_nodes.values() {
            by_slot.entry(p.slot_id).or_default().push(fresco_vulkan::TextureNode {
                model: [p.x, p.y, p.w, p.h],
            });
        }
        by_slot.into_iter()
            .map(|(slot_id, nodes)| fresco_vulkan::TextureBatch { slot_id, nodes })
            .collect()
    }
}

// ── Dispatcher ───────────────────────────────────────────────────────

#[derive(Debug)]
pub enum DispatchError {
    /// Op's target window is not owned by the dispatching client.
    NotOwner,
    /// Op references a window that doesn't exist in the compositor.
    UnknownWindow,
    /// Payload failed to decode at the postcard layer.
    BadPayload,
    /// Op-id outside the CLASS_DISPLAY dictionary. Caller should
    /// either dispatch to a different class handler or bounce.
    UnknownOp(u16),
    /// The dispatching client lacks the capability the op requires
    /// (e.g. a cross-app window-management op from a client that does
    /// not hold the `window-management` capability). Default-deny.
    Forbidden,
}

/// One outbound message produced by dispatch — either a response to a
/// client-initiated op (e.g. WINDOW_CREATE returning the new window_id)
/// or an async server-driven event (resize, focus). Caller serializes
/// these onto the wire as aqueduct envelopes.
#[derive(Debug)]
pub struct Outbound {
    pub op:      u16,
    pub flags:   u16,
    pub payload: Vec<u8>,
    /// Fds to pass with it (a video layer's buffers).
    pub fds:     Vec<std::sync::Arc<std::os::fd::OwnedFd>>,
}

pub struct EnvelopeFrontend {
    /// CAS store shared with legacy frontend. Will become solely owned
    /// by EnvelopeFrontend after the M2.7 cutover deletes the legacy
    /// code path.
    cas: Arc<Mutex<CasStore>>,

    /// Window registry, ownership, focus, z-order. Shared with legacy
    /// frontend during transition.
    compositor: Arc<Mutex<Compositor>>,

    /// Per-window retained-mode scene state. Keyed by `WindowId`
    /// (`u16` natively in the compositor; `u32` on the wire to allow
    /// for future expansion). We canonicalise to `u32` here.
    pub per_window: HashMap<u32, WindowSceneState>,

    /// Slot id of the client whose op is currently being dispatched.
    /// Set by `dispatch()`; consulted by handlers for ownership checks.
    current_client: u8,

    /// Slot SETs accumulated since the last `take_pending_uploads()`.
    /// Each entry is `(slot_id, hash, kind)`; renderer drains by hash
    /// → CAS bytes → format-aware `UploadRequest`.
    pending_slot_sets: Vec<(u32, [u8; 32], SlotKind)>,
    /// Slot CLEARs accumulated since the last drain.
    pending_slot_clears: Vec<u32>,
    /// Atlas pages produced by server-side text shaping that need to
    /// be re-uploaded before the next render.
    pending_atlas_uploads: Vec<PendingAtlasUpload>,
    /// PT: in-app sub-rectangle texture updates from
    /// `OP_SLOT_UPDATE_REGION`. Each is `(slot_id, dst_x, dst_y,
    /// width, height, bytes)` — bytes are carried inline on the wire
    /// (no CAS round-trip), drained straight into an
    /// `UploadRequest::TextureRegion`.
    pending_region_uploads: Vec<(u32, u32, u32, u32, u32, Vec<u8>)>,
    /// Updates a later whole texture made pointless before they were drawn.
    updates_passed_over: u64,

    /// Server-side text engine: font registry + lazy atlases. Shared
    /// across all clients so DejaVuSansMono-16 atlas is built once and
    /// reused regardless of which client first asked.
    text: SharedTextEngine,

    /// Clients granted the `window-management` capability — the
    /// privileged shell (Forum), and only it. The connection-accept
    /// layer verifies the peer's manifest (getpeereid → registry →
    /// caps, the Choragus/`audio_monitor` pattern) and calls
    /// `grant_window_management` for a qualifying client. The cross-app
    /// `OP_WM_*` ops are default-deny: a client not in this set gets
    /// `Forbidden`, so an ordinary app can never enumerate or place
    /// another app's surfaces.
    wm_capable: std::collections::HashSet<u8>,

    /// client_id → owning uid (`getpeereid`), recorded by the connection-accept
    /// layer. Stamped onto each `Window` at create time so `WM_ENUMERATE` can
    /// report the stable kernel identity (the WM resolves it to an app-id for
    /// workspace assignment). Absent → 0 (unresolved, e.g. a test harness).
    client_uids: HashMap<u8, u32>,
    /// Clients whose windows stay embeds (S1).
    embed_only: std::collections::HashSet<u8>,
    /// Video layers, by id (fresco-video.md).
    video: HashMap<u32, crate::video::Layer>,
    next_video_layer: u32,

    /// The mode the display is actually scanning out, answered to
    /// `OP_DISPLAY_INFO`. frescod sets it from the connector at startup — the
    /// scene server has no display of its own to ask. Zero until set, which is
    /// what a headless/test frontend reports.
    display_mode: (u32, u32, u32),
    /// frescod's strip at the top of the screen, in points (0: none); in
    /// device pixels, at the scale of the monitor at the desktop's origin,
    /// it is `reserved_top` (resolution-independence.md §8).
    strip_pt: u32,
    reserved_top: u32,
    /// Who may open notification surfaces, by peer uid; `None`: anyone (a
    /// renderer's frontend, which only forwards). Default: no one.
    notification_may: Option<Box<dyn Fn(u32) -> bool + Send>>,
    /// Who may open shell chrome (the Forum bar, `WmRole::Chrome`), which
    /// stacks above apps and their pop-ups, by peer uid; `None`: anyone (a
    /// renderer's frontend, which only forwards). Default: no one.
    chrome_may: Option<Box<dyn Fn(u32) -> bool + Send>>,
    /// Who may open a `Hud` window (Forum's own overlays: the screenshot
    /// overlay, Game Mode's pills), by peer uid. Default: no one; anyone
    /// else's `Hud` is a Document.
    hud_may: Box<dyn Fn(u32) -> bool + Send>,

    /// What `OP_WM_DISPLAY_MODES` reports (frescod sets it from the
    /// connector), and a switch `OP_WM_SET_DISPLAY_MODE` asked for, which
    /// frescod's frame loop takes and carries out.
    display_modes: fresco_protocol::WmDisplayModesReply,
    mode_request: Option<(u32, u32, u32)>,
    /// What `OP_WM_OUTPUTS` reports (frescod sets it whenever the monitors
    /// change), and an arrangement `OP_WM_ARRANGE_OUTPUTS` asked for, which
    /// frescod's frame loop takes and applies.
    outputs: fresco_protocol::WmOutputsReply,
    arrange_request: Option<Vec<fresco_protocol::WmOutputPlacement>>,
    /// Monitor UI sizes `OP_WM_SET_OUTPUT_UI_SIZE` asked for, in order, which
    /// frescod's frame loop takes and applies.
    scale_requests: Vec<fresco_protocol::WmSetOutputUiSizePayload>,
    /// Mirrorings `OP_WM_MIRROR_OUTPUT` asked for, in order.
    mirror_requests: Vec<fresco_protocol::WmMirrorOutputPayload>,
    /// Spans `OP_WM_SPAN_GROUP` asked for, in order (fresco-span.md), and
    /// where the monitors a span up now moved apart were before it
    /// (frescod sets it with the outputs), so the next span is laid out
    /// from the desktop as arranged.
    span_requests: Vec<fresco_protocol::WmSpanGroupPayload>,
    span_moved: Vec<(u64, i32, i32)>,
    /// The system appearance (`OP_APPEARANCE`, `OP_WM_SET_APPEARANCE`).
    appearance: fresco_protocol::AppearancePayload,

    /// Each client's budget (`crate::budget`), and the (client, window,
    /// resource) refusals already reported, so a client that keeps sending
    /// past a limit is told once, until an op of that resource goes through.
    pub limits: crate::budget::Limits,
    refused: std::collections::HashSet<(u8, u32, u8)>,
}

impl EnvelopeFrontend {
    pub fn new(cas: Arc<Mutex<CasStore>>,
               compositor: Arc<Mutex<Compositor>>) -> Self {
        Self::new_with_text(cas, compositor,
            Arc::new(std::sync::RwLock::new(TextEngine::new())))
    }

    pub fn new_with_text(
        cas: Arc<Mutex<CasStore>>,
        compositor: Arc<Mutex<Compositor>>,
        text: SharedTextEngine,
    ) -> Self {
        Self {
            cas, compositor, text,
            per_window: HashMap::new(),
            current_client: 0,
            pending_slot_sets: Vec::new(),
            pending_slot_clears: Vec::new(),
            pending_atlas_uploads: Vec::new(),
            pending_region_uploads: Vec::new(),
            updates_passed_over: 0,
            wm_capable: std::collections::HashSet::new(),
            client_uids: HashMap::new(),
            embed_only: std::collections::HashSet::new(),
            video: HashMap::new(),
            next_video_layer: 1,
            display_mode: (0, 0, 0),
            strip_pt: 0,
            reserved_top: 0,
            notification_may: Some(Box::new(|_| false)),
            chrome_may: Some(Box::new(|_| false)),
            hud_may: Box::new(|_| false),
            display_modes: fresco_protocol::WmDisplayModesReply { modes: Vec::new(), current: u32::MAX },
            mode_request: None,
            outputs: fresco_protocol::WmOutputsReply { outputs: Vec::new() },
            arrange_request: None,
            scale_requests: Vec::new(),
            mirror_requests: Vec::new(),
            span_requests: Vec::new(),
            span_moved: Vec::new(),
            appearance: fresco_protocol::AppearancePayload::default(),
            limits: crate::budget::Limits::default(),
            refused: std::collections::HashSet::new(),
        }
    }

    /// What `client` holds across all windows.
    pub fn client_use(&self, client: u8) -> crate::budget::Use {
        let mut u = crate::budget::Use::default();
        for s in self.per_window.values() {
            let (n, b) = s.node_ledger.of(client);
            u.nodes += n;
            u.scene_bytes += b;
            u.texture_bytes += s.slot_ledger.of(client).1;
        }
        u
    }

    /// Tell `client` once that ops of `resource` on `window` are refused
    /// (`EV_BUDGET_REFUSED`); nothing if it was told and nothing of that
    /// resource went through since.
    fn refuse(&mut self, client: u8, window: u32, resource: u8, id: u32, used: u64, limit: u64) -> Vec<Outbound> {
        if !self.refused.insert((client, window, resource)) {
            return Vec::new();
        }
        // Always printed (frescod and its renderers run without RUST_LOG):
        // a refused node is something the person sees missing.
        eprintln!("fresco: client {client} window {window}: over budget {resource} ({used} of {limit}) at node {id}; refusing until it evicts");
        budget_event(window, resource, id, used, limit)
    }

    /// An op of `resource` went through: the next refusal is reported.
    fn accepted(&mut self, client: u8, window: u32, resource: u8) {
        if !self.refused.is_empty() {
            self.refused.remove(&(client, window, resource));
        }
    }

    /// Whether node `id` of `window`, costing `bytes`, fits `client`'s
    /// budget; `Err` holds the refusal to send.
    fn admit_node(&mut self, client: u8, window: u32, id: u32, bytes: u64) -> Result<(), Vec<Outbound>> {
        use fresco_protocol::budget;
        let u = self.client_use(client);
        let old = self.per_window.get(&window).and_then(|s| s.node_ledger.get(id)).filter(|(w, _)| *w == client);
        let nodes = u.nodes + old.is_none() as u64;
        let bytes_after = u.scene_bytes - old.map_or(0, |o| o.1) + bytes;
        if nodes > self.limits.nodes {
            return Err(self.refuse(client, window, budget::NODES, id, u.nodes, self.limits.nodes));
        }
        if bytes_after > self.limits.scene_bytes {
            return Err(self.refuse(client, window, budget::SCENE_BYTES, id, u.scene_bytes, self.limits.scene_bytes));
        }
        self.accepted(client, window, budget::NODES);
        self.accepted(client, window, budget::SCENE_BYTES);
        Ok(())
    }

    /// Room for a glyph atlas page for (`font_id`, `size_px`): pages no
    /// text run uses go first; `false` if the budget is still full.
    fn atlas_room(&mut self, font_id: u32, size_px: f32) -> bool {
        if !self.text.read().unwrap().page_needed(font_id, size_px, self.limits.atlas_pages as usize) {
            return true;
        }
        let live: std::collections::HashSet<u32> = self.per_window.values()
            .flat_map(|s| s.glyph_run_nodes.values().map(|r| r.atlas_slot_id))
            .collect();
        let evicted = self.text.write().unwrap().evict_unused(&live);
        if !evicted.is_empty() {
            let dead: std::collections::HashSet<u32> = evicted.iter().copied().collect();
            self.pending_atlas_uploads.retain(|a| {
                let slot_id = match a {
                    PendingAtlasUpload::Full { slot_id, .. }
                    | PendingAtlasUpload::Region { slot_id, .. } => *slot_id,
                };
                !dead.contains(&slot_id)
            });
            self.purge_and_queue_slot_clears(&evicted);
        }
        !self.text.read().unwrap().page_needed(font_id, size_px, self.limits.atlas_pages as usize)
    }

    /// Who may open notification surfaces, by peer uid (`None`: anyone, for
    /// a renderer, where frescod decides).
    pub fn set_notification_may(&mut self, may: Option<Box<dyn Fn(u32) -> bool + Send>>) {
        self.notification_may = may;
    }

    /// Who may open `Chrome` windows, by peer uid (`None`: anyone, for a
    /// renderer, where frescod decides).
    pub fn set_chrome_may(&mut self, may: Option<Box<dyn Fn(u32) -> bool + Send>>) {
        self.chrome_may = may;
    }

    /// Who may open `Hud` windows, by peer uid.
    pub fn set_hud_may(&mut self, may: Box<dyn Fn(u32) -> bool + Send>) {
        self.hud_may = may;
    }

    pub fn reserved_top(&self) -> u32 {
        self.reserved_top
    }

    /// frescod draws a strip `pt` points tall at the top of the screen:
    /// the top rows no window or app pop-up gets, at the current scale.
    pub fn set_strip_pt(&mut self, pt: u32) {
        self.strip_pt = pt;
        let scale = self.compositor.lock().unwrap().new_scale_milli;
        self.update_reserved_top(scale);
    }

    fn update_reserved_top(&mut self, scale_milli: u32) {
        let rows = if self.strip_pt == 0 { 0 } else { fresco_protocol::pt_to_device(self.strip_pt as f32, scale_milli) };
        self.reserved_top = rows;
        self.compositor.lock().unwrap().set_strip_rows(rows as f32);
    }

    pub fn set_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32) {
        self.display_mode = (width, height, refresh_mhz);
        self.update_popup_bounds();
    }

    /// Keep pop-ups on the monitors (fresco-popups.md): each shown
    /// output's rect, else the display mode's.
    fn update_popup_bounds(&mut self) {
        let mut b: Vec<[f32; 4]> = self.outputs.outputs.iter()
            .filter(|o| o.present && o.mirror_of == 0 && o.rect.w > 0 && o.rect.h > 0)
            .map(|o| [o.rect.x as f32, o.rect.y as f32, o.rect.w as f32, o.rect.h as f32])
            .collect();
        let (w, h, _) = self.display_mode;
        if b.is_empty() && w > 0 && h > 0 {
            b.push([0.0, 0.0, w as f32, h as f32]);
        }
        self.compositor.lock().unwrap().popup_bounds = b;
    }

    /// The scanout mode and the reserved top rows (`OP_DISPLAY_INFO`).
    pub fn display_info(&self) -> fresco_protocol::DisplayInfoResponse {
        let (width, height, refresh_mhz) = self.display_mode;
        let scale_milli = self.compositor.lock().unwrap().new_scale_milli;
        fresco_protocol::DisplayInfoResponse { width, height, refresh_mhz, reserved_top: self.reserved_top, scale_milli }
    }

    /// The monitor's modes and the lit one, for `OP_WM_DISPLAY_MODES`.
    pub fn set_display_modes(&mut self, modes: Vec<fresco_protocol::WmDisplayMode>, current: u32) {
        self.display_modes = fresco_protocol::WmDisplayModesReply { modes, current };
    }

    /// A mode switch the WM asked for and nobody has carried out yet.
    /// The monitors of the desktop, for `OP_WM_OUTPUTS`.
    pub fn set_outputs(&mut self, outputs: Vec<fresco_protocol::WmOutput>) {
        self.outputs = fresco_protocol::WmOutputsReply { outputs };
        self.update_window_scales();
        self.update_popup_bounds();
    }

    /// The monitors a span moved apart for its bezels, at the places they
    /// had before it (empty: none moved). Set with the outputs.
    pub fn set_span_moved(&mut self, moved: Vec<(u64, i32, i32)>) {
        self.span_moved = moved;
    }

    /// The system appearance now.
    pub fn appearance(&self) -> fresco_protocol::AppearancePayload {
        self.appearance
    }

    /// Set the system appearance and tell every client
    /// (`EV_APPEARANCE_CHANGED`) if it changed. A split-mode renderer calls
    /// it with what the broker sent.
    pub fn set_appearance(&mut self, a: fresco_protocol::AppearancePayload) {
        if a != self.appearance {
            self.appearance = a;
            self.compositor.lock().unwrap().emit(crate::window::DisplayEvent::AppearanceChanged(a));
        }
    }

    /// Spans the WM asked for since the last call.
    pub fn take_span_requests(&mut self) -> Vec<fresco_protocol::WmSpanGroupPayload> {
        std::mem::take(&mut self.span_requests)
    }

    /// The desktop's monitors as arranged (before any span moved them),
    /// mirrors left out: what a span is laid out over.
    pub fn span_places(&self) -> Vec<crate::span::Place> {
        self.outputs
            .outputs
            .iter()
            .filter(|o| o.mirror_of == 0)
            .map(|o| {
                let (x, y) = self.span_moved.iter().find(|m| m.0 == o.identity).map_or((o.rect.x, o.rect.y), |m| (m.1, m.2));
                crate::span::Place { identity: o.identity, x, y, w: o.rect.w.max(0) as u32, h: o.rect.h.max(0) as u32 }
            })
            .collect()
    }

    /// Mirrorings the WM asked for since the last call.
    pub fn take_mirror_requests(&mut self) -> Vec<fresco_protocol::WmMirrorOutputPayload> {
        std::mem::take(&mut self.mirror_requests)
    }

    /// Scales the WM asked for since the last call.
    pub fn take_ui_size_requests(&mut self) -> Vec<fresco_protocol::WmSetOutputUiSizePayload> {
        std::mem::take(&mut self.scale_requests)
    }

    /// Tell each window the scale of the monitor it is (mostly) on, when
    /// that differs from what it was last told (`EV_WINDOW_RESIZED`), and
    /// set the scale new windows open at: the monitor at the desktop's
    /// origin, where they land. A pop-up or a slot takes its parent's
    /// scale. A window on no present monitor keeps its scale.
    ///
    /// A top-level window's size is the WM's to set (it lays out in device
    /// pixels and re-lays out on the change), so its buffer stays and its
    /// size in points follows the new scale. A pop-up's asked-for size and
    /// anchor are scaled by the change, so it keeps its size in points
    /// against its parent. A slot's size is its parent's to say.
    fn update_window_scales(&mut self) {
        let arc = self.compositor.clone();
        let mut comp = arc.lock().unwrap();
        self.update_window_scales_in(&mut comp);
    }

    /// [`Self::update_window_scales`] under the compositor lock the caller
    /// holds: a layout that moves a window to a monitor of another scale
    /// sets its size and its scale in one step, so its client is never
    /// told the new size at the old scale (a size in points that was never
    /// meant, and a layout pass for it; resolution-independence.md §7).
    fn update_window_scales_in(&mut self, comp: &mut Compositor) {
        let present: Vec<&fresco_protocol::WmOutput> =
            self.outputs.outputs.iter().filter(|o| o.present && o.mirror_of == 0).collect();
        if present.is_empty() {
            return;
        }
        let origin = present
            .iter()
            .find(|o| o.rect.x <= 0 && o.rect.y <= 0 && o.rect.x + o.rect.w as i32 > 0 && o.rect.y + o.rect.h as i32 > 0)
            .unwrap_or(&present[0]);
        // The strip is in points too: its rows follow the origin's scale.
        let rows = if self.strip_pt == 0 { 0 } else { fresco_protocol::pt_to_device(self.strip_pt as f32, origin.scale_milli) };
        self.reserved_top = rows;
        comp.new_scale_milli = origin.scale_milli;
        comp.set_strip_rows(rows as f32);
        comp.output_scales = present
            .iter()
            .map(|o| {
                let r = &o.rect;
                ([r.x as f32, r.y as f32, (r.x + r.w) as f32, (r.y + r.h) as f32], o.scale_milli)
            })
            .collect();
        let on_monitor = |w: &crate::window::Window| -> Option<u32> {
            let (x, y, ww, wh) = (w.pos.0 as i64, w.pos.1 as i64, w.size.0 as i64, w.size.1 as i64);
            present
                .iter()
                .map(|o| {
                    let r = &o.rect;
                    let ox = (x + ww).min(i64::from(r.x) + i64::from(r.w)) - x.max(i64::from(r.x));
                    let oy = (y + wh).min(i64::from(r.y) + i64::from(r.h)) - y.max(i64::from(r.y));
                    (ox.max(0) * oy.max(0), o.scale_milli)
                })
                .max_by_key(|&(area, _)| area)
                .filter(|&(area, _)| area > 0)
                .map(|(_, s)| s)
        };
        // The window a pop-up or a slot takes its scale from.
        let parent_of = |w: &crate::window::Window| -> Option<crate::window::WindowId> {
            w.popup.map(|p| p.parent).filter(|&p| p != 0).or(w.slot.map(|s| s.parent))
        };
        let mut want: std::collections::HashMap<crate::window::WindowId, u32> = std::collections::HashMap::new();
        let ids: Vec<crate::window::WindowId> = comp.windows.keys().copied().filter(|&id| id != 0).collect();
        for &id in &ids {
            // Up the chain of parents to a top-level window (bounded: a
            // chain is at most a slot's pop-up's pop-ups deep).
            let mut top = id;
            for _ in 0..=fresco_protocol::POPUP_MAX_DEPTH + 2 {
                match comp.windows.get(&top).and_then(parent_of) {
                    Some(p) if comp.windows.contains_key(&p) => top = p,
                    _ => break,
                }
            }
            let w = &comp.windows[&id];
            let s = comp.windows.get(&top).and_then(on_monitor).unwrap_or_else(|| {
                if top == id { w.scale_milli } else { comp.windows[&top].scale_milli }
            });
            if s != w.scale_milli {
                want.insert(id, s);
            }
        }
        if want.is_empty() {
            return;
        }
        let mut placed_again = false;
        let mut changed: Vec<(crate::window::WindowId, u32)> = want.into_iter().collect();
        changed.sort();
        for (id, scale) in changed {
            let (old, popup) = {
                let w = &comp.windows[&id];
                (w.scale_milli, w.popup.is_some())
            };
            let k = scale as f32 / old.max(1) as f32;
            if popup {
                if let Some(p) = comp.windows.get_mut(&id).and_then(|w| w.popup.as_mut()) {
                    p.want = (((p.want.0 as f32 * k).round() as u32).max(1), ((p.want.1 as f32 * k).round() as u32).max(1));
                    p.anchor = p.anchor.map(|v| v * k);
                    placed_again = true;
                }
            }
            comp.set_window_dpi(id, scale as f32 / 1000.0);
        }
        if placed_again {
            comp.place_slots();
        }
    }

    /// An arrangement a WM asked for, if any (taken once).
    pub fn take_arrange_request(&mut self) -> Option<Vec<fresco_protocol::WmOutputPlacement>> {
        self.arrange_request.take()
    }

    pub fn take_mode_request(&mut self) -> Option<(u32, u32, u32)> {
        self.mode_request.take()
    }

    /// Whether `uid` runs for somebody who isn't at the machine.
    pub fn away(&self, uid: u32) -> bool {
        self.compositor.lock().unwrap().away(uid)
    }

    /// Grant a client the `window-management` capability. Called by the
    /// connection-accept layer after it verifies the peer's manifest
    /// holds `window-management` (getpeereid → registry → caps). Until
    /// that plumbing lands, frescod's launcher can grant the known
    /// shell client here. Default state is ungranted (deny).
    pub fn grant_window_management(&mut self, client_id: u8) {
        self.wm_capable.insert(client_id);
        self.compositor.lock().unwrap().wm_running = true;
    }

    /// Drop a client's grants (on disconnect). Cheap no-op if absent.
    pub fn revoke_client_caps(&mut self, client_id: u8) {
        self.wm_capable.remove(&client_id);
        self.compositor.lock().unwrap().wm_running = !self.wm_capable.is_empty();
        self.client_uids.remove(&client_id);
        self.embed_only.remove(&client_id);
    }

    /// Record the connecting client's uid (`getpeereid`), called by the accept
    /// layer. Surfaces this client creates are stamped with it so the WM learns
    /// the app's stable identity over `WM_ENUMERATE`.
    pub fn register_client_uid(&mut self, client_id: u8, uid: u32) {
        self.client_uids.insert(client_id, uid);
    }

    /// Mark a client embed-only (fresco-video.md §8, S1): every window it
    /// opens is `embed_pending`, an ordinary document, and only a slot
    /// bind shows it.
    pub fn mark_embed_only(&mut self, client_id: u8) {
        self.embed_only.insert(client_id);
    }

    pub fn is_embed_only(&self, client_id: u8) -> bool {
        self.embed_only.contains(&client_id)
    }

    /// Stash a blob into the scene-server CasStore. The aqueduct
    /// substrate auto-handles UPLOAD_BEGIN/DATA/FINISH into its
    /// per-connection cache; the connection thread is responsible
    /// for pulling those bytes out of `conn.cache_get(&hash)` and
    /// handing them here so the upload pump can resolve hashes
    /// referenced by SLOT_SET into renderer uploads.
    pub fn ingest_blob(&self, bytes: &[u8]) {
        self.cas.lock().unwrap().store(bytes);
    }

    /// Drain accumulated slot-bind / slot-clear ops into renderer-side
    /// upload + free requests. Looks each `slot_set` hash up in CAS;
    /// missing-blob entries are dropped with a warning. Caller passes
    /// the returned vectors to `HeadlessRenderer::process_uploads`
    /// before the next render.
    pub fn take_pending_uploads(&mut self) -> (Vec<UploadRequest>, Vec<u32>) {
        let sets = std::mem::take(&mut self.pending_slot_sets);
        let clears = std::mem::take(&mut self.pending_slot_clears);
        let atlas_uploads = std::mem::take(&mut self.pending_atlas_uploads);
        let mut cas = self.cas.lock().unwrap();
        /* The renderer keeps its own copy of every texture it was given, so
         * the CAS keeps only blobs a slot is bound to (the budget bounds
         * those) and blobs that came since the last drain (their SLOT_SET
         * may not be dispatched yet). Before, every blob ever sent stayed. */
        let bound: std::collections::HashSet<[u8; 32]> = self.per_window.values()
            .flat_map(|s| s.slot_table.values().copied())
            .chain(sets.iter().map(|(_, h, _)| *h))
            .collect();
        cas.keep_bound_and_recent(&bound);
        let mut uploads = Vec::with_capacity(sets.len() + atlas_uploads.len());
        for (slot_id, hash, kind) in sets {
            let Some(bytes) = cas.load(&hash) else {
                log::warn!("slot_set slot={slot_id}: CAS miss for hash; \
                            drop pending upload");
                continue;
            };
            match kind {
                SlotKind::Texture(desc) => {
                    let format = match desc.format {
                        TextureFormat::Rgba8UnormSrgb =>
                            ash::vk::Format::R8G8B8A8_SRGB,
                        TextureFormat::R8Unorm =>
                            ash::vk::Format::R8_UNORM,
                    };
                    uploads.push(UploadRequest::Texture {
                        slot_id,
                        bytes:  bytes.to_vec(),
                        width:  desc.width,
                        height: desc.height,
                        format,
                    });
                }
            }
        }
        /* Server-managed text atlases. Bytes already in hand from
         * the text engine — bypass CAS, go straight to UploadRequest.
         * First upload of each (font, size) page goes via Full
         * (allocates the GPU image); subsequent grow events ship
         * just the dirty rectangle via TextureRegion. */
        for a in atlas_uploads {
            match a {
                PendingAtlasUpload::Full {
                    slot_id, width, height, pixels, rgba,
                } => uploads.push(UploadRequest::Texture {
                    slot_id, bytes: pixels, width, height,
                    format: if rgba { ash::vk::Format::R8G8B8A8_SRGB } else { ash::vk::Format::R8_UNORM },
                }),
                PendingAtlasUpload::Region {
                    slot_id, dst_x, dst_y, width, height, pixels,
                } => uploads.push(UploadRequest::TextureRegion {
                    slot_id, bytes: pixels,
                    dst_x, dst_y, width, height,
                }),
            }
        }
        /* PT: app-driven in-place sub-rectangle updates
         * (OP_SLOT_UPDATE_REGION). Bytes already inline — straight to
         * the same device-side region write the text atlas uses. */
        for (slot_id, dst_x, dst_y, width, height, bytes)
            in std::mem::take(&mut self.pending_region_uploads)
        {
            uploads.push(UploadRequest::TextureRegion {
                slot_id, bytes, dst_x, dst_y, width, height,
            });
        }
        (uploads, clears)
    }

    /// Dispatch one inbound message. Returns any outbound messages
    /// generated (responses + async events).
    ///
    /// Errors are non-fatal — a single misbehaved op shouldn't kill
    /// the connection. The dispatcher returns `Err` and the caller
    /// (frescod's connection thread) decides whether to log + drop
    /// the message or escalate.
    pub fn dispatch(&mut self, msg: &Message, client_id: u8)
        -> Result<Vec<Outbound>, DispatchError>
    {
        self.current_client = client_id;

        /* Routable opcodes carry their target `window_id` in
         * `msg.flags` (lower bits). 0 = "screen" / default-window,
         * non-zero = explicit window. Window-management ops carry
         * their window_id in the payload, not flags. */
        match msg.op {
            // ── Slot / scene / frame ops (routable; window = msg.flags) ──
            control::OP_SLOT_SET           => self.handle_slot_set(msg),
            control::OP_SLOT_CLEAR         => self.handle_slot_clear(msg),
            control::OP_SLOT_UPDATE_REGION => self.handle_slot_update_region(msg),
            control::OP_SCENE_FRAME_BEGIN  => self.handle_scene_frame_begin(msg),
            control::OP_SCENE_TRACK_PRESENTATION => {
                let id = self.check_routable(msg)?;
                if id == 0 || !msg.payload.is_empty() { return Err(DispatchError::BadPayload); }
                self.ensure_window_state(id).track_presentation = true;
                Ok(Vec::new())
            }
            control::OP_SCENE_FRAME_END    => self.handle_scene_frame_end(msg),
            control::OP_SCENE_NODE_SET     => self.handle_scene_node_set(msg),
            control::OP_SCENE_NODE_CLEAR   => self.handle_scene_node_clear(msg),

            // Server-side text (M6.3 + M6.5)
            control::OP_FONT_OPEN          => self.handle_font_open(msg),
            control::OP_FONT_CLOSE         => self.handle_font_close(msg),
            control::OP_TEXT_RUN_INSTALL   => self.handle_text_run_install(msg),
            control::OP_TEXT_MEASURE       => self.handle_text_measure(msg),
            control::OP_DISPLAY_INFO       => self.handle_display_info(),
            control::OP_DISPLAY_OUTPUTS    => {
                let payload = encode(&self.display_outputs()).map_err(|_| DispatchError::BadPayload)?;
                Ok(vec![Outbound { op: control::OP_DISPLAY_OUTPUTS, flags: flag::IS_RESPONSE, payload, fds: Vec::new() }])
            }
            control::OP_ANIMATION_START    => self.handle_animation_start(msg),
            control::OP_ANIMATION_CANCEL   => self.handle_animation_cancel(msg),
            control::OP_APPEARANCE         => {
                let payload = encode(&self.appearance).map_err(|_| DispatchError::BadPayload)?;
                Ok(vec![Outbound { op: control::OP_APPEARANCE, flags: flag::IS_RESPONSE, payload, fds: Vec::new() }])
            }

            // ── Window management ops (window_id is in payload) ──
            control::OP_WINDOW_CREATE        => self.handle_window_create(msg),
            control::OP_WINDOW_DESTROY       => self.handle_window_destroy(msg),
            control::OP_WINDOW_SET_TITLE     => self.handle_window_set_title(msg),
            control::OP_WINDOW_SET_HINTS     => self.handle_window_set_hints(msg),
            control::OP_WINDOW_REQUEST_CLOSE => self.handle_window_request_close(msg),
            control::OP_WINDOW_FOCUS_PARENT  => self.handle_window_focus_parent(msg),
            control::OP_WINDOW_FOCUS_EMBED   => self.handle_window_focus_embed(msg),
            control::OP_WINDOW_FOCUS_EMBED_AT => self.handle_window_focus_embed_at(msg),
            control::OP_WINDOW_GUARD         => self.handle_window_guard(msg),
            control::OP_WINDOW_CAPTURE_EXCLUDE => self.handle_window_capture_exclude(msg),
            control::OP_WINDOW_PRESENT       => self.handle_window_present(msg),
            control::OP_WINDOW_PRESENT_DAMAGE => self.handle_window_present_damage(msg),
            control::OP_POPUP_CREATE         => self.handle_popup_create(msg),
            control::OP_POPUP_PLACE          => self.handle_popup_place(msg),
            control::OP_POPUP_GRANT          => self.handle_popup_grant(msg),
            control::OP_POPUP_CLAIM          => self.handle_popup_claim(msg),

            // ── Video layers (fresco-video.md) ──
            control::OP_VIDEO_LAYER_CREATE   => self.handle_video_layer_create(msg),
            control::OP_VIDEO_LAYER_PLACE    => self.handle_video_layer_place(msg),
            control::OP_VIDEO_FRAME          => self.handle_video_frame(msg),
            control::OP_VIDEO_LAYER_DESTROY  => self.handle_video_layer_destroy(msg),
            control::OP_VIDEO_LAYER_RATE     => self.handle_video_layer_rate(msg),
            control::OP_VIDEO_LAYER_COLOR    => self.handle_video_layer_color(msg),

            // ── Cross-app window management (gated by window-management) ──
            control::OP_WM_ENUMERATE         => self.handle_wm_enumerate(msg),
            control::OP_WM_DECLARE_LAYOUT    => self.handle_wm_declare_layout(msg),
            control::OP_WM_CREDENTIAL_SLOT   => self.handle_wm_credential_slot(msg),
            control::OP_WM_SET_RENDERING     => self.handle_wm_set_rendering(msg),
            control::OP_WM_DISPLAY_MODES     => self.handle_wm_display_modes(),
            control::OP_WM_SET_DISPLAY_MODE  => self.handle_wm_set_display_mode(msg),
            control::OP_WM_OUTPUTS           => self.handle_wm_outputs(),
            control::OP_WM_ARRANGE_OUTPUTS   => self.handle_wm_arrange_outputs(msg),
            control::OP_WM_SET_OUTPUT_UI_SIZE => self.handle_wm_set_output_ui_size(msg),
            control::OP_WM_MIRROR_OUTPUT     => self.handle_wm_mirror_output(msg),
            control::OP_WM_SPAN_GROUP        => self.handle_wm_span_group(msg),
            control::OP_WM_SET_APPEARANCE    => self.handle_wm_set_appearance(msg),

            op => Err(DispatchError::UnknownOp(op)),
        }
    }

    /// Returns the current per-window state (read-only) for the
    /// renderer to extract render input. `None` if `window_id` doesn't
    /// have any state yet (no SCENE_NODE_SET seen).
    pub fn window_state(&self, window_id: u32) -> Option<&WindowSceneState> {
        self.per_window.get(&window_id)
    }

    /// Mutable variant for code paths that need to touch state outside
    /// the dispatch() flow (cleanup on client disconnect, etc).
    pub fn window_state_mut(&mut self, window_id: u32) -> Option<&mut WindowSceneState> {
        self.per_window.get_mut(&window_id)
    }

    /// Drop all state for a window (called on WINDOW_DESTROY or on
    /// client disconnect).
    pub fn forget_window(&mut self, window_id: u32) {
        if let Some(removed) = self.per_window.remove(&window_id) {
            let dead: Vec<u32> = removed.slot_table.keys().copied()
                .filter(|id| !self.per_window.values().any(|s| s.slot_table.contains_key(id)))
                .collect();
            self.purge_and_queue_slot_clears(&dead);
        }
        self.refused.retain(|&(_, w, _)| w != window_id);
        let gone: Vec<u32> = self.video.iter().filter(|(_, l)| l.window == window_id).map(|(&id, _)| id).collect();
        for id in gone {
            self.video.remove(&id);
            if let Some(s) = crate::video::SINK.get() {
                s.destroy(window_id, id);
            }
        }
    }

    // ── Video layers (docs/spec/fresco-video.md) ─────────────────────

    /// `OP_VIDEO_LAYER_CREATE`: a ring of buffers for one of the client's
    /// own windows, within the per-window and per-client limits.
    fn handle_video_layer_create(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        use fresco_protocol::video::{self as v, VideoLayerCreate, VideoLayerCreated};
        let p: VideoLayerCreate = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let me = self.current_client;
        let owns = u16::try_from(p.window_id).ok()
            .and_then(|w| self.compositor.lock().unwrap().windows.get(&w).map(|w| w.owner == me as u32))
            .unwrap_or(false);
        let bytes = v::buffer_bytes(p.format, p.width, p.height);
        let mine = || self.video.values().filter(|l| l.client == me);
        let ok = owns
            && crate::video::SINK.get().is_some()
            && (v::MIN_BUFFERS..=v::MAX_BUFFERS).contains(&p.buffers)
            && mine().filter(|l| l.window == p.window_id).count() < v::MAX_LAYERS_PER_WINDOW
            && mine().count() < v::MAX_LAYERS_PER_CLIENT
            && bytes.is_some_and(|b| mine().map(|l| l.bytes * l.maps.len() as u64).sum::<u64>() + b * p.buffers as u64 <= v::MAX_BYTES_PER_CLIENT);
        let refused = || Ok(vec![Outbound {
            op: control::OP_VIDEO_LAYER_CREATE, flags: aqueduct::envelope::flag::IS_RESPONSE,
            payload: encode(&VideoLayerCreated::Refused).unwrap_or_default(), fds: Vec::new(),
        }]);
        let (true, Some(bytes)) = (ok, bytes) else { return refused() };
        let Ok((fds, maps)) = crate::video::buffers(p.buffers, bytes) else { return refused() };
        let layer = self.next_video_layer;
        self.next_video_layer = self.next_video_layer.wrapping_add(1).max(1);
        self.video.insert(layer, crate::video::Layer {
            client: me, window: p.window_id, format: p.format, width: p.width, height: p.height,
            bytes, maps, rect: None, shown: None,
            colour: crate::video::Colour::default(), protected: p.protected,
        });
        Ok(vec![Outbound {
            op: control::OP_VIDEO_LAYER_CREATE, flags: aqueduct::envelope::flag::IS_RESPONSE,
            payload: encode(&VideoLayerCreated::Ok { layer, buffers: p.buffers }).map_err(|_| DispatchError::BadPayload)?,
            fds: fds.into_iter().map(std::sync::Arc::new).collect(),
        }])
    }

    /// The client's own layer `id`.
    fn my_layer(&mut self, id: u32) -> Result<&mut crate::video::Layer, DispatchError> {
        let me = self.current_client;
        self.video.get_mut(&id).filter(|l| l.client == me).ok_or(DispatchError::UnknownWindow)
    }

    /// The part of layer `id`'s rect inside its window now, and tell the
    /// sink when that changed.
    fn video_show(&mut self, id: u32) -> Option<[i32; 4]> {
        let l = self.video.get(&id)?;
        let size = self.compositor.lock().unwrap().windows.get(&(l.window as u16)).map(|w| w.size);
        // A window with no size yet is the screen's (as frescod draws it).
        let (ww, wh) = match size {
            Some((w, h)) if w >= 1.0 && h >= 1.0 => (w as u32, h as u32),
            _ => (self.display_mode.0, self.display_mode.1),
        };
        let vis = l.rect.and_then(|r| crate::video::visible(r, ww, wh));
        let l = self.video.get_mut(&id)?;
        if vis != l.shown {
            l.shown = vis;
            if let Some(s) = crate::video::SINK.get() {
                s.place(l.window, id, vis, l.protected);
            }
        }
        vis
    }

    fn handle_video_layer_place(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::video::VideoLayerPlace = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let rect = match p.rect {
            None => None,
            Some(r) if r.iter().all(|v| v.is_finite() && v.abs() <= 1.0e6) && r[2] >= 1.0 && r[3] >= 1.0
                && r[2] <= fresco_protocol::video::MAX_W as f32 && r[3] <= fresco_protocol::video::MAX_H as f32 =>
                Some([r[0].round() as i32, r[1].round() as i32, r[2].round() as i32, r[3].round() as i32]),
            Some(_) => return Err(DispatchError::BadPayload),
        };
        self.my_layer(p.layer)?.rect = rect;
        self.video_show(p.layer);
        Ok(Vec::new())
    }

    /// `OP_VIDEO_FRAME`: convert the buffer now (here, in whatever process
    /// serves this client), scaled to the layer's rect and cut to the part
    /// inside its window, and hand the pixels on; the buffer goes back at
    /// once. A hidden layer converts nothing.
    fn handle_video_frame(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::video::VideoFrame = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let l = self.my_layer(p.layer)?;
        if p.buffer as usize >= l.maps.len() {
            return Err(DispatchError::BadPayload);
        }
        let window = l.window;
        let vis = self.video_show(p.layer);
        let l = &self.video[&p.layer];
        if let (Some(r), Some(v), Some(s)) = (l.rect, vis, crate::video::SINK.get()) {
            let src = crate::video::Shared::of(&l.maps[p.buffer as usize]);
            let (fmt, sw, sh) = (l.format, l.width, l.height);
            let crop = [(v[0] - r[0]) as u32, (v[1] - r[1]) as u32, v[2] as u32, v[3] as u32];
            let colour = &l.colour;
            s.frame(window, p.layer, crop[2], crop[3], p.seq, p.present_ns, &mut |out| {
                crate::video::convert(fmt, colour, src, sw, sh, r[2] as u32, r[3] as u32, crop, out)
            });
        }
        self.compositor.lock().unwrap().emit(crate::window::DisplayEvent::VideoReleased { window_id: window, layer: p.layer, buffer: p.buffer });
        Ok(Vec::new())
    }

    /// `OP_VIDEO_LAYER_COLOR`: the colour its next frames convert with
    /// (here, where they are converted). Unknown values are refused.
    fn handle_video_layer_color(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        use fresco_protocol::video::{matrix, primaries, range, transfer, VideoLayerColor};
        let p: VideoLayerColor = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let known = (matrix::BT601..=matrix::BT2020).contains(&p.matrix)
            && (range::LIMITED..=range::FULL).contains(&p.range)
            && (primaries::BT709..=primaries::BT2020).contains(&p.primaries)
            && (transfer::SRGB..=transfer::HLG).contains(&p.transfer);
        if !known {
            return Err(DispatchError::BadPayload);
        }
        self.my_layer(p.layer)?.colour = crate::video::Colour::new(p.matrix, p.range, p.primaries, p.transfer, p.hdr);
        Ok(Vec::new())
    }

    fn handle_video_layer_rate(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::video::VideoLayerRate = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let hz = p.content_hz_milli;
        if hz != 0 && !fresco_protocol::video::RATE_RANGE.contains(&hz) {
            return Err(DispatchError::BadPayload);
        }
        let window = self.my_layer(p.layer)?.window;
        if let Some(s) = crate::video::SINK.get() {
            s.rate(window, p.layer, hz);
        }
        Ok(Vec::new())
    }

    fn handle_video_layer_destroy(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::video::VideoLayerDestroy = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let window = self.my_layer(p.layer)?.window;
        self.video.remove(&p.layer);
        if let Some(s) = crate::video::SINK.get() {
            s.destroy(window, p.layer);
        }
        Ok(Vec::new())
    }

    /// Walk every per-window scene state and purge nodes + slot
    /// bindings written by `client_id`. Used for the shared screen
    /// window (id 0) where multiple clients can write — the per-
    /// window state survives the disconnecting client and would
    /// otherwise leak that client's last frame indefinitely.
    /// Slot purges are queued through `pending_slot_clears` so the
    /// renderer's next `process_uploads` cycle frees the GPU side.
    pub fn forget_client_writes(&mut self, client_id: u8) {
        let mut all_dead_slots: Vec<u32> = Vec::new();
        for s in self.per_window.values_mut() {
            let mut dead_nodes: Vec<u32> = Vec::new();
            for (&id, &writer) in &s.node_writers {
                if writer == client_id { dead_nodes.push(id); }
            }
            for id in dead_nodes {
                s.remove_node(id);
            }

            let mut dead_slots: Vec<u32> = Vec::new();
            for (&id, &writer) in &s.slot_writers {
                if writer == client_id { dead_slots.push(id); }
            }
            for id in dead_slots {
                s.slot_table.remove(&id);
                s.slot_writers.remove(&id);
                s.slot_kinds.remove(&id);
                s.slot_ledger.release(id);
                all_dead_slots.push(id);
            }
        }
        all_dead_slots.retain(|id| !self.per_window.values().any(|s| s.slot_table.contains_key(id)));
        self.purge_and_queue_slot_clears(&all_dead_slots);
    }

    /// Borrow the compositor `Arc` so callers can manipulate windows
    /// outside the dispatch flow (client-disconnect cleanup, frescod's
    /// per-frame render walking the window list, etc).
    pub fn compositor_arc(&self) -> &Arc<Mutex<Compositor>> {
        &self.compositor
    }

    // ── Routable-op ownership check ──────────────────────────────────

    /// Resolve `msg.flags` into a target window_id and verify the
    /// current client owns it. Returns `(window_id, owner)` on success.
    fn check_routable(&self, msg: &Message) -> Result<u32, DispatchError> {
        self.check_window(msg.flags as u32, self.current_client)
    }

    /// Whether `client` may draw in this window (0 = screen / default).
    fn check_window(&self, win_id: u32, client: u8) -> Result<u32, DispatchError> {
        if win_id == 0 {
            /* Window 0 is the implicit "screen" window — always
             * dispatchable without ownership check. */
            return Ok(0);
        }
        let comp = self.compositor.lock().unwrap();
        let win = u16::try_from(win_id).ok().and_then(|id| comp.windows.get(&id))
            .ok_or(DispatchError::UnknownWindow)?;
        if win.owner != client as u32 {
            return Err(DispatchError::NotOwner);
        }
        Ok(win_id)
    }

    /// The monitors an app may know of (`OP_DISPLAY_OUTPUTS`): those that
    /// show a part of the desktop of their own.
    pub fn display_outputs(&self) -> fresco_protocol::DisplayOutputsReply {
        let first = self.outputs.outputs.iter().find(|o| o.present && o.mirror_of == 0).map(|o| o.identity);
        fresco_protocol::DisplayOutputsReply {
            outputs: self.outputs.outputs.iter().filter(|o| o.present && o.mirror_of == 0).map(|o| fresco_protocol::DisplayOutput {
                identity: o.identity,
                rect: o.rect,
                scale_milli: o.scale_milli,
                refresh_mhz: o.refresh_mhz,
                internal: o.internal,
                primary: Some(o.identity) == first,
            }).collect(),
        }
    }

    /// `OP_ANIMATION_START` (pergola.md §4.2): checked and refused in
    /// `command::anims`, reported by `EV_ANIMATION_FINISHED`.
    fn handle_animation_start(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::AnimationStartPayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        self.my_window(p.window_id)?;
        let writer = self.current_client;
        self.ensure_window_state(p.window_id).start_animation(p.window_id, writer, p.handle, p.tracks);
        Ok(Vec::new())
    }

    fn handle_animation_cancel(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::AnimationCancelPayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        self.my_window(p.window_id)?;
        let writer = self.current_client;
        self.ensure_window_state(p.window_id).cancel_animation(p.window_id, writer, p.handle);
        Ok(Vec::new())
    }

    /// Window `id` is the calling client's.
    fn my_window(&self, id: u32) -> Result<(), DispatchError> {
        let comp = self.compositor.lock().unwrap();
        let win = u16::try_from(id).ok().and_then(|w| comp.windows.get(&w)).ok_or(DispatchError::UnknownWindow)?;
        if win.owner != self.current_client as u32 {
            return Err(DispatchError::NotOwner);
        }
        Ok(())
    }

    /// Run every window's animations to `now_ns` (monotonic) before a
    /// frame is packed, and tell the clients of the ones that ended.
    /// Returns whether any still runs (the next frame must be drawn).
    pub fn tick_animations(&mut self, now_ns: u64) -> bool {
        let mut live = false;
        let mut done = Vec::new();
        for (&id, s) in self.per_window.iter_mut() {
            live |= s.tick_animations(id, now_ns);
            done.append(&mut s.anim_done);
        }
        if !done.is_empty() {
            let comp = self.compositor.lock().unwrap();
            for e in done {
                comp.emit(crate::window::DisplayEvent::AnimationFinished(e));
            }
        }
        live
    }

    /// An animation was started that no frame has drawn yet: the next
    /// draw must tick (its groups are at their end states until then).
    pub fn animations_waiting(&self) -> bool {
        self.per_window.values().any(|s| s.anims.iter().any(|a| a.start_ns.is_none()))
    }

    /// Get-or-create per-window state map entry for `window_id`.
    fn ensure_window_state(&mut self, window_id: u32) -> &mut WindowSceneState {
        self.per_window.entry(window_id).or_default()
    }

    // ── Slot handlers ────────────────────────────────────────────────

    /// Drop any queued full or region uploads for `slot_ids` and queue each
    /// slot once for renderer-side removal. Consumers drain clears before
    /// uploads, so leaving a queued upload behind would re-upload a cleared
    /// slot and retain its CAS blob past eviction.
    fn purge_and_queue_slot_clears(&mut self, slot_ids: &[u32]) {
        if slot_ids.is_empty() {
            return;
        }
        if slot_ids.len() == 1 {
            let id = slot_ids[0];
            self.pending_slot_sets.retain(|(s, _, _)| *s != id);
            self.pending_region_uploads.retain(|r| r.0 != id);
            if !self.pending_slot_clears.contains(&id) {
                self.pending_slot_clears.push(id);
            }
            return;
        }
        let dead: std::collections::HashSet<u32> = slot_ids.iter().copied().collect();
        self.pending_slot_sets.retain(|(s, _, _)| !dead.contains(s));
        self.pending_region_uploads.retain(|r| !dead.contains(&r.0));
        let mut queued: std::collections::HashSet<u32> =
            self.pending_slot_clears.iter().copied().collect();
        for &id in slot_ids {
            if queued.insert(id) {
                self.pending_slot_clears.push(id);
            }
        }
    }

    fn handle_slot_set(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let win_id = self.check_routable(msg)?;
        let p: SlotSetPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let writer = self.current_client;
        let bytes = match &p.kind {
            SlotKind::Texture(d) => crate::budget::texture_bytes(d),
        };
        let used = self.client_use(writer).texture_bytes;
        let old = self.per_window.get(&win_id).and_then(|s| s.slot_ledger.get(p.slot_id))
            .filter(|(w, _)| *w == writer).map_or(0, |o| o.1);
        if used - old + bytes > self.limits.texture_bytes {
            let limit = self.limits.texture_bytes;
            return Ok(self.refuse(writer, win_id, fresco_protocol::budget::TEXTURE_BYTES, p.slot_id, used, limit));
        }
        self.accepted(writer, win_id, fresco_protocol::budget::TEXTURE_BYTES);
        let s = self.ensure_window_state(win_id);
        s.slot_table.insert(p.slot_id, p.hash);
        s.slot_writers.insert(p.slot_id, writer);
        let SlotKind::Texture(desc) = p.kind;
        s.slot_kinds.insert(p.slot_id, desc);
        s.slot_ledger.charge(p.slot_id, writer, bytes);
        // Uploads drain sets before region updates; drop any superseded set or
        // region update for this slot so coalesced rebinds emit only the latest
        // binding and do not retain superseded blobs in CAS.
        self.pending_slot_sets.retain(|(s, _, _)| *s != p.slot_id);
        self.pending_region_uploads.retain(|waiting| waiting.0 != p.slot_id);
        self.pending_slot_sets.push((p.slot_id, p.hash, p.kind));
        Ok(Vec::new())
    }

    fn handle_slot_clear(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let win_id = self.check_routable(msg)?;
        let p: SlotClearPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        if let Some(s) = self.per_window.get_mut(&win_id) {
            s.slot_table.remove(&p.slot_id);
            s.slot_writers.remove(&p.slot_id);
            s.slot_kinds.remove(&p.slot_id);
            s.slot_ledger.release(p.slot_id);
        }
        self.purge_and_queue_slot_clears(&[p.slot_id]);
        Ok(Vec::new())
    }

    /// Every texel of a texture the current client holds bound to `slot_id`
    /// in that window, with this very size and format, is overwritten by
    /// `bytes`, its texels by rows. The binding stands, as for a region
    /// update, so nothing is hashed or kept, and an update of the slot not
    /// yet drawn is dropped: however fast a client sends whole textures, at
    /// most one of them waits for each slot. `Err` gives the bytes back
    /// where no such texture is bound, or the window is not the client's.
    pub fn update_whole_slot(
        &mut self, win_id: u32, slot_id: u32, client_id: u8, desc: TextureDesc, bytes: Vec<u8>,
    ) -> Result<(), Vec<u8>> {
        let bound = self.check_window(win_id, client_id).is_ok() && self.per_window.get(&win_id).is_some_and(|s| {
            s.slot_table.contains_key(&slot_id)
                && s.slot_writers.get(&slot_id) == Some(&client_id)
                && s.slot_kinds.get(&slot_id) == Some(&desc)
        });
        if !bound || u64::try_from(bytes.len()).ok() != Some(crate::budget::texture_bytes(&desc)) {
            return Err(bytes);
        }
        let before = self.pending_region_uploads.len();
        self.pending_region_uploads.retain(|waiting| waiting.0 != slot_id);
        self.updates_passed_over += (before - self.pending_region_uploads.len()) as u64;
        self.pending_region_uploads.push((slot_id, 0, 0, desc.width, desc.height, bytes));
        Ok(())
    }

    /// How many updates `update_whole_slot` dropped undrawn so far.
    pub fn updates_passed_over(&self) -> u64 {
        self.updates_passed_over
    }

    /// PT: `OP_SLOT_UPDATE_REGION` — overwrite a sub-rectangle of an
    /// already-bound texture slot in place. The slot's binding
    /// (dimensions/format) is unchanged — only `pixels[region]` are
    /// replaced — so this neither touches `slot_table` nor re-uploads
    /// the whole blob; it queues a device-side region write.
    fn handle_slot_update_region(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        let p: SlotUpdateRegionPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        // Reject a region update to a slot this window never bound:
        // there's no texture to patch, and silently allocating one
        // would mask a client bug.
        let bound = self.per_window.get(&win_id)
            .map(|s| s.slot_table.contains_key(&p.slot_id))
            .unwrap_or(false);
        if !bound {
            log::warn!("slot_update_region win={win_id} slot={}: slot not \
                        bound (no prior OP_SLOT_SET); dropping", p.slot_id);
            return Ok(Vec::new());
        }
        self.pending_region_uploads.push((
            p.slot_id, p.dst_x, p.dst_y, p.width, p.height, p.bytes,
        ));
        Ok(Vec::new())
    }

    // ── Frame boundary handlers ──────────────────────────────────────

    fn handle_scene_frame_begin(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        self.ensure_window_state(win_id).in_frame = true;
        Ok(Vec::new())
    }

    fn handle_scene_frame_end(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        if let Some(s) = self.per_window.get_mut(&win_id) {
            s.in_frame = false;
            s.committed_frames += 1;
        }
        Ok(Vec::new())
    }

    // ── Scene node handlers ──────────────────────────────────────────

    fn handle_scene_node_set(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        // Bound mesh and mesh-view payloads before postcard allocates `params`.
        let (node_id, rest) = fresco_protocol::decode_prefix::<u32>(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let (op_id, rest) = fresco_protocol::decode_prefix::<u32>(rest)
            .map_err(|_| DispatchError::BadPayload)?;
        let (params_len, params_bytes) = fresco_protocol::decode_prefix::<usize>(rest)
            .map_err(|_| DispatchError::BadPayload)?;
        if params_bytes.len() != params_len {
            return Err(DispatchError::BadPayload);
        }
        match op_id {
            scene_ops::ATRIUM_CORE_MESH
                if params_len > fresco_protocol::mesh::MAX_MESH_WIRE =>
            {
                return Err(DispatchError::BadPayload);
            }
            scene_ops::ATRIUM_CORE_MESH_VIEW
                if params_len > fresco_protocol::mesh::MAX_MESH_VIEW_WIRE =>
            {
                return Err(DispatchError::BadPayload);
            }
            _ => {}
        }
        let writer = self.current_client;
        /* A node that would pass the client's budget is not applied
         * (crate::budget). FILL_TRANSFORM, GLYPH_TURN and PLACE change a node that is
         * there already and add nothing that grows. */
        // Retained geometry is scoped to an app-owned window.
        if win_id == 0 && matches!(op_id, scene_ops::ATRIUM_CORE_MESH | scene_ops::ATRIUM_CORE_MESH_VIEW) {
            return Err(DispatchError::Forbidden);
        }
        let charged = !matches!(op_id, scene_ops::ATRIUM_CORE_FILL_TRANSFORM | scene_ops::ATRIUM_CORE_PLACE | scene_ops::ATRIUM_TEXT_GLYPH_TURN);
        let bytes = crate::budget::node_bytes(params_len);
        if charged {
            if let Err(refusal) = self.admit_node(writer, win_id, node_id, bytes) {
                return Ok(refusal);
            }
        }
        let s = self.ensure_window_state(win_id);
        match op_id {
            scene_ops::ATRIUM_CORE_RECT => {
                let inner: RectParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                s.leaf_replaces(node_id);
                s.rect_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_TEXTURE => {
                let inner: TextureParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                s.leaf_replaces(node_id);
                s.texture_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_TEXTURE_XF => {
                let inner: TextureXfParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                inner.validate().map_err(|e| {
                    log::debug!("SCENE_NODE_SET texture_xf {}: {e}", node_id);
                    DispatchError::BadPayload
                })?;
                s.leaf_replaces(node_id);
                s.texture_xf_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_TEXTURE_PERSP => {
                let inner: TexturePerspParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                inner.validate().map_err(|e| {
                    log::debug!("SCENE_NODE_SET texture_persp {}: {e}", node_id);
                    DispatchError::BadPayload
                })?;
                s.leaf_replaces(node_id);
                s.texture_persp_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_PATH => {
                let inner: PathParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                s.leaf_replaces(node_id);
                s.path_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_TEXT_GLYPH_RUN => {
                let mut inner: GlyphRunParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                // A client's colour glyphs (emoji in app-shaped text) are
                // on its atlas's colour twin, which this window must have
                // bound itself; otherwise the mark is dropped.
                let twin = fresco_protocol::color_atlas_slot(inner.atlas_slot_id);
                if !s.slot_table.contains_key(&twin) {
                    for g in &mut inner.glyphs {
                        g.atlas_u &= !fresco_protocol::GLYPH_COLOR;
                    }
                }
                s.leaf_replaces(node_id);
                s.glyph_run_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_FILL => {
                let inner: FillParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                inner.validate().map_err(|e| {
                    log::debug!("SCENE_NODE_SET fill {}: {e}", node_id);
                    DispatchError::BadPayload
                })?;
                s.leaf_replaces(node_id);
                s.fill_nodes.insert(node_id, inner);
            }
            scene_ops::ATRIUM_CORE_MESH => {
                let mesh = fresco_protocol::mesh::MeshParams::from_wire(params_bytes)
                    .ok_or(DispatchError::BadPayload)?;
                s.leaf_replaces(node_id);
                // Geometry is a resource, so a replaced drawable loses its placement.
                s.placements.remove(&node_id);
                s.mesh_nodes.insert(node_id, mesh);
            }
            scene_ops::ATRIUM_CORE_MESH_VIEW => {
                let view = fresco_protocol::mesh::MeshViewParams::from_wire(params_bytes)
                    .ok_or(DispatchError::BadPayload)?;
                if s.mesh_views.len() >= fresco_protocol::mesh::MAX_VIEWS
                    && !s.mesh_views.contains_key(&node_id)
                {
                    return Err(DispatchError::BadPayload);
                }
                s.leaf_replaces(node_id);
                s.mesh_views.insert(node_id, view);
            }
            scene_ops::ATRIUM_CORE_FILL_TRANSFORM => {
                let t: FillTransformParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                t.validate().map_err(|_| DispatchError::BadPayload)?;
                /* Only an existing fill changes; geometry is kept. */
                let f = s.fill_nodes.get_mut(&node_id).ok_or(DispatchError::BadPayload)?;
                f.transform = t.transform;
                f.opacity = t.opacity;
                f.clip = t.clip;
            }
            scene_ops::ATRIUM_TEXT_GLYPH_TURN => {
                let t: fresco_protocol::GlyphTurnParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                t.validate().map_err(|_| DispatchError::BadPayload)?;
                /* Only an existing glyph run turns. */
                if !s.glyph_run_nodes.contains_key(&node_id) {
                    return Err(DispatchError::BadPayload);
                }
                if t.turn == fresco_protocol::GlyphTurnParams::UPRIGHT {
                    s.glyph_turns.remove(&node_id);
                } else {
                    s.glyph_turns.insert(node_id, t.turn);
                }
            }
            scene_ops::ATRIUM_CORE_GROUP => {
                let g: fresco_protocol::GroupParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                s.set_group(node_id, g, writer).map_err(|e| {
                    log::debug!("SCENE_NODE_SET group {}: {e:?}", node_id);
                    DispatchError::BadPayload
                })?;
            }
            scene_ops::ATRIUM_CORE_PLACE => {
                let pl: fresco_protocol::PlaceParams = decode(params_bytes)
                    .map_err(|_| DispatchError::BadPayload)?;
                s.place(node_id, pl, writer).map_err(|e| {
                    log::debug!("SCENE_NODE_SET place {}: {e:?}", node_id);
                    DispatchError::BadPayload
                })?;
            }
            other => {
                /* Unknown / unbundled op-id. The closed registry per
                 * §3.4 ensures stable assignment; an unknown op-id
                 * means either a future bundle that frescod doesn't
                 * have loaded, or a malformed client. Log + skip. */
                log::debug!("SCENE_NODE_SET op_id={:#x} unhandled (no bundle loaded)", other);
                return Ok(Vec::new());
            }
        }
        /* GROUP and PLACE check the writer of the nodes they touch
         * before recording one (command::groups). */
        if !matches!(op_id, scene_ops::ATRIUM_CORE_GROUP | scene_ops::ATRIUM_CORE_PLACE) {
            s.node_writers.insert(node_id, writer);
        }
        if charged {
            s.node_ledger.charge(node_id, writer, bytes);
        }
        Ok(Vec::new())
    }

    fn handle_scene_node_clear(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        let p: SceneNodeClearPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        if let Some(s) = self.per_window.get_mut(&win_id) {
            /* A group goes with its whole subtree. */
            s.remove_node(p.node_id);
        }
        Ok(Vec::new())
    }

    // ── Server-side text handlers (M6.3) ─────────────────────────────

    fn handle_font_open(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: FontOpenPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let mut text = self.text.write().unwrap();
        let resp = match text.open(&p.name) {
            Some((font_id, m)) => FontOpenResponse {
                font_id,
                units_per_em: m.units_per_em,
                ascent_units: m.ascent_units,
                descent_units: m.descent_units,
                mono_advance_units: m.mono_advance_units,
            },
            None => {
                log::warn!("FONT_OPEN '{}' failed — not found in search path",
                           p.name);
                FontOpenResponse {
                    font_id: 0,
                    units_per_em: 0, ascent_units: 0, descent_units: 0,
                    mono_advance_units: 0,
                }
            }
        };
        let payload = encode(&resp).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound {
            op:      control::OP_FONT_OPEN,
            flags:   flag::IS_RESPONSE,
            payload, fds: Vec::new(),
        }])
    }

    fn handle_font_close(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: FontClosePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        self.text.write().unwrap().close(p.font_id);
        Ok(Vec::new())
    }

    fn handle_text_measure(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: TextMeasurePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        /* Measuring rasters into the size's atlas page too. Over budget:
         * an empty answer (as for an unknown font) and the refusal. */
        if !self.atlas_room(p.font_id, p.size_px) {
            let (used, limit) = (self.text.read().unwrap().page_count() as u64, self.limits.atlas_pages);
            let mut out = self.refuse(self.current_client, 0, fresco_protocol::budget::GLYPH_ATLAS, 0, used, limit);
            let payload = encode(&TextMeasureResponse { width_px: 0.0, ascent_px: 0.0, descent_px: 0.0 })
                .map_err(|_| DispatchError::BadPayload)?;
            out.insert(0, Outbound { op: control::OP_TEXT_MEASURE, flags: flag::IS_RESPONSE, payload, fds: Vec::new() });
            return Ok(out);
        }
        let resp = match self.text.write().unwrap().measure(p.font_id, p.size_px, p.weight, &p.text) {
            Some((w, a, d)) => TextMeasureResponse {
                width_px: w, ascent_px: a, descent_px: d,
            },
            None => TextMeasureResponse {
                width_px: 0.0, ascent_px: 0.0, descent_px: 0.0,
            },
        };
        let payload = encode(&resp).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound {
            op:      control::OP_TEXT_MEASURE,
            flags:   flag::IS_RESPONSE,
            payload, fds: Vec::new(),
        }])
    }

    /// `OP_WM_DISPLAY_MODES` — the modes the monitor offers (WM only).
    fn handle_wm_display_modes(&mut self) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let payload = encode(&self.display_modes).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_WM_DISPLAY_MODES, flags: flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    /// `OP_WM_OUTPUTS` — where each monitor sits on the desktop (WM only).
    fn handle_wm_outputs(&mut self) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let payload = encode(&self.outputs).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_WM_OUTPUTS, flags: flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    /// `OP_WM_ARRANGE_OUTPUTS` — queue an arrangement of the monitors (WM
    /// only). Only monitors on the desktop may be named, each once; frescod
    /// checks the geometry when it applies it (a refused one leaves the
    /// desktop as it was, and no EV_DISPLAY_CHANGED follows).
    fn handle_wm_arrange_outputs(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::WmArrangeOutputsPayload =
            decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let mut seen = std::collections::HashSet::new();
        let known = p.placements.iter().all(|pl| {
            seen.insert(pl.identity) && self.outputs.outputs.iter().any(|o| o.identity == pl.identity)
        });
        if p.placements.is_empty() || !known {
            return Err(DispatchError::BadPayload);
        }
        self.arrange_request = Some(p.placements);
        Ok(vec![Outbound { op: control::OP_WM_ARRANGE_OUTPUTS, flags: flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_WM_MIRROR_OUTPUT` — queue a mirroring (WM only): both monitors on
    /// the desktop and different, the source not a mirror, and the mirror
    /// not a source of another.
    fn handle_wm_mirror_output(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::WmMirrorOutputPayload =
            decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let outs = &self.outputs.outputs;
        let find = |id: u64| outs.iter().find(|o| o.identity == id);
        let Some(_) = find(p.identity) else { return Err(DispatchError::BadPayload) };
        if p.of != 0 {
            let Some(src) = find(p.of) else { return Err(DispatchError::BadPayload) };
            let is_source = outs.iter().any(|o| o.mirror_of == p.identity);
            if p.of == p.identity || src.mirror_of != 0 || is_source {
                return Err(DispatchError::BadPayload);
            }
        }
        self.mirror_requests.push(p);
        Ok(vec![Outbound { op: control::OP_WM_MIRROR_OUTPUT, flags: flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_WM_SET_APPEARANCE` — set the system appearance (WM only): light
    /// or dark; high contrast and the accent are reserved (false, 0).
    fn handle_wm_set_appearance(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let a: fresco_protocol::AppearancePayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let text_ok = a.text_size_milli == 0 || fresco_protocol::TEXT_SIZES.contains(&a.text_size_milli);
        if a.scheme > fresco_protocol::APPEARANCE_DARK || a.high_contrast || a.accent != 0 || !text_ok {
            return Err(DispatchError::BadPayload);
        }
        self.set_appearance(a);
        Ok(vec![Outbound { op: control::OP_WM_SET_APPEARANCE, flags: flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_WM_SPAN_GROUP` — queue a span (WM only, fresco-span.md): the
    /// window exists and the monitors make a span (`span::layout`), or the
    /// span ends (no members, or window 0). The reply is the rect the
    /// window must cover, laid out from the desktop as arranged.
    fn handle_wm_span_group(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::WmSpanGroupPayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let mut rect = fresco_protocol::WmRect { x: 0, y: 0, w: 0, h: 0 };
        if p.window_id != 0 && !p.members.is_empty() {
            let exists = u16::try_from(p.window_id)
                .ok()
                .is_some_and(|id| self.compositor.lock().unwrap().windows.contains_key(&id));
            if !exists {
                return Err(DispatchError::BadPayload);
            }
            let refresh = |id: u64| self.outputs.outputs.iter().find(|o| o.identity == id).map(|o| o.refresh_mhz);
            if p.members.iter().any(|&id| refresh(id) != refresh(p.members[0])) {
                return Err(DispatchError::BadPayload);
            }
            let l = crate::span::layout(&self.span_places(), &p.members, &p.gaps_x, &p.gaps_y)
                .map_err(|_| DispatchError::BadPayload)?;
            rect = fresco_protocol::WmRect { x: l.rect[0], y: l.rect[1], w: l.rect[2], h: l.rect[3] };
        }
        self.span_requests.push(p);
        let payload = encode(&fresco_protocol::WmSpanGroupReply { rect }).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_WM_SPAN_GROUP, flags: flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    /// `OP_WM_SET_OUTPUT_UI_SIZE` — queue a monitor's UI size (WM only): a
    /// monitor on the desktop, 0 (its default) or one of `UI_SIZES`.
    fn handle_wm_set_output_ui_size(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::WmSetOutputUiSizePayload =
            decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let listed = p.ui_size_milli == 0 || fresco_protocol::UI_SIZES.contains(&p.ui_size_milli);
        if !listed || !self.outputs.outputs.iter().any(|o| o.identity == p.identity) {
            return Err(DispatchError::BadPayload);
        }
        self.scale_requests.push(p);
        Ok(vec![Outbound { op: control::OP_WM_SET_OUTPUT_UI_SIZE, flags: flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_WM_SET_DISPLAY_MODE` — queue a switch to a listed mode (WM only).
    /// The reply is an empty IS_RESPONSE once the request is accepted; the
    /// switch itself lands at the next frame, announced by EV_DISPLAY_CHANGED.
    fn handle_wm_set_display_mode(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::WmSetDisplayModePayload =
            decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let offered = self.display_modes.modes.iter().any(|m| {
            m.width == p.width && m.height == p.height
                && (p.refresh_mhz == 0 || m.refresh_mhz.abs_diff(p.refresh_mhz) <= 1000)
        });
        if !offered {
            return Err(DispatchError::BadPayload);
        }
        self.mode_request = Some((p.width, p.height, p.refresh_mhz));
        Ok(vec![Outbound { op: control::OP_WM_SET_DISPLAY_MODE, flags: flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_DISPLAY_INFO` — hand back the scanout mode. No payload in, no state
    /// touched, allowed to every client: a surface cannot lay itself out
    /// correctly without knowing the screen, and withholding that from ordinary
    /// apps is what left each of them guessing a different size.
    fn handle_display_info(&mut self) -> Result<Vec<Outbound>, DispatchError> {
        let payload = encode(&self.display_info()).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound {
            op:      control::OP_DISPLAY_INFO,
            flags:   flag::IS_RESPONSE,
            payload, fds: Vec::new(),
        }])
    }

    fn handle_text_run_install(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let win_id = self.check_routable(msg)?;
        let p: TextRunInstallPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let writer = self.current_client;
        if !self.atlas_room(p.font_id, p.size_px) {
            let (used, limit) = (self.text.read().unwrap().page_count() as u64, self.limits.atlas_pages);
            return Ok(self.refuse(writer, win_id, fresco_protocol::budget::GLYPH_ATLAS, p.node_id, used, limit));
        }
        self.accepted(writer, win_id, fresco_protocol::budget::GLYPH_ATLAS);
        /* The run's size is known once shaped; refused before shaping if
         * even an empty run would not fit. */
        if let Err(refusal) = self.admit_node(writer, win_id, p.node_id, crate::budget::glyph_run_bytes(p.text.chars().count())) {
            return Ok(refusal);
        }

        let (run, pending) = {
            let mut text = self.text.write().unwrap();
            text.shape_text_run(
                p.font_id, p.size_px, p.x, p.y,
                [p.r, p.g, p.b, p.a], &p.text, p.weight,
            ).ok_or(DispatchError::BadPayload)?
        };
        self.pending_atlas_uploads.extend(pending);
        let bytes = crate::budget::glyph_run_bytes(run.glyphs.len());
        let s = self.ensure_window_state(win_id);
        s.leaf_replaces(p.node_id);
        s.node_ledger.charge(p.node_id, writer, bytes);
        s.glyph_run_nodes.insert(p.node_id, run);
        s.node_writers.insert(p.node_id, writer);
        Ok(Vec::new())
    }

    // ── Window-management handlers ───────────────────────────────────

    /// `OP_POPUP_CREATE` (docs/spec/fresco-popups.md): a pop-up window of
    /// the client's, placed by frescod. Answered like `OP_WINDOW_CREATE`.
    fn handle_popup_create(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::PopupCreatePayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        if self.embed_only.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let parent = u16::try_from(p.parent).map_err(|_| DispatchError::UnknownWindow)?;
        let mut comp = self.compositor.lock().unwrap();
        // Points from the client; device pixels at the parent's scale here.
        let scale = comp.windows.get(&parent).map_or(1000, |w| w.scale_milli);
        let (anchor, size) = (anchor_to_device(p.anchor, scale), size_to_device((p.width, p.height), scale));
        let id = comp
            .open_popup(self.current_client as u32, parent, anchor, p.side, p.align, size, p.grab)
            .map_err(popup_refused)?;
        if let Some(w) = comp.windows.get_mut(&id) {
            w.owner_uid = self.client_uids.get(&self.current_client).copied().unwrap_or(0);
            w.scale_milli = scale;
        }
        drop(comp);
        self.update_window_scales();
        let payload = encode(&fresco_protocol::WindowCreateReply { window_id: id as u32, scale_milli: scale })
            .map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_POPUP_CREATE, flags: aqueduct::envelope::flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    /// `OP_POPUP_PLACE`: place a pop-up again, or show a dismissed one.
    fn handle_popup_place(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::PopupPlacePayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        let id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        let mut comp = self.compositor.lock().unwrap();
        let scale = comp.windows.get(&id).map_or(1000, |w| w.scale_milli);
        comp.replace_popup(self.current_client as u32, id, anchor_to_device(p.anchor, scale), p.side, p.align, size_to_device((p.width, p.height), scale))
            .map_err(popup_refused)?;
        drop(comp);
        self.update_window_scales();
        Ok(vec![Outbound { op: control::OP_POPUP_PLACE, flags: aqueduct::envelope::flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    /// `OP_POPUP_GRANT` (forum-status-items.md §4): the bar lets another
    /// client hang one pop-up from it; answered with the grant's token.
    fn handle_popup_grant(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::PopupGrantPayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        if self.embed_only.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let parent = u16::try_from(p.parent).map_err(|_| DispatchError::UnknownWindow)?;
        let token = crate::window::random_token();
        let mut comp = self.compositor.lock().unwrap();
        let scale = comp.windows.get(&parent).map_or(1000, |w| w.scale_milli);
        comp.grant_popup(self.current_client as u32, parent, anchor_to_device(p.anchor, scale), p.side, p.align, size_to_device((p.width, p.height), scale), token)
            .map_err(popup_refused)?;
        drop(comp);
        let payload = encode(&token).map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_POPUP_GRANT, flags: aqueduct::envelope::flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    /// `OP_POPUP_CLAIM`: open the pop-up a grant's token names. Answered
    /// like `OP_POPUP_CREATE`.
    fn handle_popup_claim(&mut self, msg: &Message) -> Result<Vec<Outbound>, DispatchError> {
        let p: fresco_protocol::PopupClaimPayload = decode(&msg.payload).map_err(|_| DispatchError::BadPayload)?;
        if self.embed_only.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let mut comp = self.compositor.lock().unwrap();
        // The size is in points; the compositor converts it at the scale
        // of the window the grant hangs from (here, or in frescod for a
        // split renderer, which doesn't know that window).
        let id = comp.claim_popup(self.current_client as u32, p.token, (p.width, p.height)).map_err(popup_refused)?;
        let scale = comp.windows.get(&id).map_or(1000, |w| w.scale_milli);
        if let Some(w) = comp.windows.get_mut(&id) {
            w.owner_uid = self.client_uids.get(&self.current_client).copied().unwrap_or(0);
        }
        drop(comp);
        self.update_window_scales();
        let payload = encode(&fresco_protocol::WindowCreateReply { window_id: id as u32, scale_milli: scale })
            .map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound { op: control::OP_POPUP_CLAIM, flags: aqueduct::envelope::flag::IS_RESPONSE, payload, fds: Vec::new() }])
    }

    fn handle_window_create(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let mut p: WindowCreatePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        if self.embed_only.contains(&self.current_client) {
            p.hints.embed_pending = true;
            p.hints.role = None;
        }
        let mut comp = self.compositor.lock().unwrap();
        // Points from the client, device pixels here, at the scale new
        // windows open at (resolution-independence.md §3).
        let scale = comp.new_scale_milli;
        // With its uid from the start: one that may not be on screen is never put there.
        let uid = self.client_uids.get(&self.current_client).copied();
        let new_id = comp.create_for(self.current_client as u32, uid.unwrap_or(0), size_to_device((p.width, p.height), scale));
        /* Apply title + hints. Compositor's title is set via
         * `rebuild_window_title(cas)`; for M2.6 we just store the
         * literal text in Window::title and let the cutover wire the
         * glyph-baking path. */
        if let Some(win) = comp.windows.get_mut(&new_id) {
            win.title = p.title;
            /* `initial_position` is the only hint the server currently
             * acts on — it lets multi-window apps spread out instead
             * of stacking at the WM's default origin. min_size /
             * max_size / server_decorations / modal are still advisory
             * (no enforcement / chrome path on the M3 stack). */
            if let Some((x, y)) = p.hints.initial_position {
                win.pos = (x as f32, y as f32);
            }
            /* Full screen on a monitor (a slideshow): at its origin until
             * a WM lays it out alone there. */
            if let Some(m) = p.hints.full_screen_on {
                win.full_screen_on = Some(m);
                if let Some(o) = self.outputs.outputs.iter().find(|o| o.identity == m) {
                    win.pos = (o.rect.x as f32, o.rect.y as f32);
                }
            }
            if let Some((w, h)) = p.hints.min_size {
                win.min_size = (w.min(crate::window::MAX_MIN_SIZE_PT), h.min(crate::window::MAX_MIN_SIZE_PT));
            }
            /* Record the declared role so WM_ENUMERATE reports it and the
             * WM can place/layer by role (forum.md §2.2). `hud` is a
             * Forum-reserved layer no app may claim (overlay-safety): only
             * the uids `hud_may` names get it, anyone else's is a Document. Notification and chrome are granted per uid
             * below; the other roles are trusted as declared. */
            /* The notification layer (tabula.md §5) only for the uids
             * frescod grants it (None: a renderer, which passes the ask
             * on and frescod decides). */
            let may_notify = match &self.notification_may {
                None => true,
                Some(f) => uid.is_some_and(|uid| f(uid)),
            };
            let may_chrome = match &self.chrome_may {
                None => true,
                Some(f) => uid.is_some_and(|uid| f(uid)),
            };
            let may_hud = uid.is_some_and(|uid| (self.hud_may)(uid));
            win.role = match p.hints.role {
                Some(fresco_protocol::WmRole::Hud) if may_hud => fresco_protocol::WmRole::Hud,
                Some(fresco_protocol::WmRole::Hud | fresco_protocol::WmRole::Pip) | None => fresco_protocol::WmRole::Document,
                Some(fresco_protocol::WmRole::Notification) if !may_notify => fresco_protocol::WmRole::Document,
                // The bar's layer is above every app's pop-up (fresco-popups.md §2).
                Some(fresco_protocol::WmRole::Chrome) if !may_chrome => fresco_protocol::WmRole::Document,
                Some(r) => r,
            };
            win.embed_pending = p.hints.embed_pending;
            let _ = p.parent_window_id;
        }
        /* An embed child stays off screen until limend binds it (limen.md
         * §4); frescod (which mints tokens) decides, a renderer only
         * passes the hint on. The token goes to the owner alone. */
        if comp.mint_embed_tokens {
            if p.hints.embed_pending {
                comp.hide(new_id);
            }
            let token = comp.windows[&new_id].embed_token;
            comp.emit(crate::window::DisplayEvent::EmbedToken { window_id: new_id as u32, token });
        }
        comp.layer_chrome();
        comp.layer_notifications();

        /* Reply with the assigned window_id. Wire encoding mirrors the
         * payload format (postcard). For a server-assigned u32 the
         * payload is just `window_id`. */
        let reply_payload = fresco_protocol::encode(&fresco_protocol::WindowCreateReply { window_id: new_id as u32, scale_milli: scale })
            .map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound {
            op:      control::OP_WINDOW_CREATE,
            flags:   aqueduct::envelope::flag::IS_RESPONSE,
            payload: reply_payload, fds: Vec::new(),
        }])
    }

    // ── Cross-app window management (the privileged shell side) ──────────

    /// `OP_WM_ENUMERATE` — report every surface in this session to the WM.
    ///
    /// Default-deny: only a client holding `window-management` (in
    /// `wm_capable`) may see across app boundaries; everyone else gets
    /// `Forbidden`. frescod is per-session, so "every window in the
    /// compositor" *is* exactly this seat's surfaces — cross-user
    /// isolation is structural (bob's windows live in bob's frescod).
    ///
    /// `role` is the role the client declared at create time
    /// (`WindowHints.role`, defaulting to `Document`); `owner_app` is
    /// still synthesised from the owning client id (the real app-id
    /// arrives with the peer-cred → registry binding). The shell gets the
    /// geometry + role it needs to place + layer surfaces.
    fn handle_wm_enumerate(&mut self, _msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let comp = self.compositor.lock().unwrap();
        // The WM of somebody who isn't at the machine sees their own
        // windows, as if they were on screen: nobody else's, and it keeps
        // what it knows of them for when they are back.
        let away = self.client_uids.get(&self.current_client)
            .and_then(|&uid| comp.seat().filter(|s| s.away(uid)).map(|s| (s.of)(uid)));
        let listed = |w: &crate::window::Window| match &away {
            Some(crate::window::Whose::Person(person)) => comp.kept_for(w.id, person),
            Some(_) => false,
            None => !w.hidden,
        };
        let mut surfaces: Vec<WmSurfaceInfo> = comp.windows.values()
            // Window 0 is the implicit screen, not an app surface; slots
            // and hidden embeds are frescod's to place, not the WM's.
            .filter(|w| w.id != 0 && listed(w) && w.slot.is_none() && w.popup.is_none())
            .map(|w| WmSurfaceInfo {
                surface_id: w.id as u32,
                owner_app:  format!("client:{}", w.owner),
                owner_uid:  w.owner_uid,
                // A slot child kept on screen out of its slot is PiP.
                role:       if w.kept_by.is_some() { fresco_protocol::WmRole::Pip } else { w.role },
                rect: WmRect {
                    x: w.pos.0 as i32,
                    y: w.pos.1 as i32,
                    w: w.size.0 as i32,
                    h: w.size.1 as i32,
                },
                min_size: w.min_size,
                full_screen_on: w.full_screen_on.unwrap_or(0),
            })
            .collect();
        // Stable order (by surface id) so the WM sees a deterministic set.
        surfaces.sort_by_key(|s| s.surface_id);
        let mut embeds: Vec<[u32; 2]> = comp.windows.values()
            .filter(|w| listed(w))
            .filter_map(|w| w.slot.map(|s| [w.id as u32, s.parent as u32]))
            .collect();
        embeds.sort();

        let reply_payload = encode(&WmEnumerateReply { surfaces, embeds })
            .map_err(|_| DispatchError::BadPayload)?;
        Ok(vec![Outbound {
            op:      control::OP_WM_ENUMERATE,
            flags:   aqueduct::envelope::flag::IS_RESPONSE,
            payload: reply_payload, fds: Vec::new(),
        }])
    }

    /// `OP_WM_DECLARE_LAYOUT` — apply the WM's atomic placement of every
    /// surface: per-surface rect (pos + size), the z-order implied by the
    /// declared layers, and which surface holds focus. This is the state
    /// the WM owns; the renderer reads pos/size/z_order to compose.
    ///
    /// Layer convention follows forum-wm: a *lower* layer is closer to the
    /// viewer (topmost). frescod's `z_order` is bottom→top (last = top), so
    /// we lay the declared surfaces highest-layer-first. The screen window
    /// (id 0) stays pinned at the bottom; any surface created in the race
    /// between enumerate and declare (not named in the layout) is kept on
    /// top so a brand-new window is never silently hidden.
    /// `OP_WM_CREDENTIAL_SLOT` (arca-autofill.md §4): Limen's stand-in,
    /// window management only.
    fn handle_wm_credential_slot(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: fresco_protocol::CredentialSlotPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let (Ok(child), Ok(parent)) = (u16::try_from(p.child), u16::try_from(p.parent)) else {
            return Err(DispatchError::UnknownWindow);
        };
        if !self.compositor.lock().unwrap().bind_credential(child, parent, p.rect) {
            return Err(DispatchError::UnknownWindow);
        }
        Ok(vec![Outbound { op: control::OP_WM_CREDENTIAL_SLOT, flags: aqueduct::envelope::flag::IS_RESPONSE, payload: Vec::new(), fds: Vec::new() }])
    }

    fn handle_wm_declare_layout(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let layout: WmDeclareLayoutPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let arc = self.compositor.clone();
        let mut comp = arc.lock().unwrap();

        // 1. geometry — apply each declared rect to the surface it names.
        //    A new size is told to the window's client (EV_WINDOW_RESIZED,
        //    in its points): the WM's sizes are the ones it lays out in.
        //    Set silently, a client kept its old size: after a live scale
        //    change the bar kept its old height in points and clamped its
        //    panels' anchors to it, and an app laid out past a window the
        //    WM had made smaller.
        for slot in &layout.slots {
            let id = slot.surface_id as u16;
            let Some(w) = comp.windows.get_mut(&id).filter(|w| !w.hidden && w.slot.is_none() && w.popup.is_none()) else {
                continue;
            };
            w.pos = (slot.rect.x as f32, slot.rect.y as f32);
            comp.resize_window(id, slot.rect.w.max(0) as u32, slot.rect.h.max(0) as u32);
        }

        // 2. z-order — screen at the bottom, then declared surfaces
        //    highest-layer-first (so the lowest layer lands on top), then
        //    any unnamed surviving surface on top of all.
        let mut named: Vec<&fresco_protocol::WmSlot> = layout.slots.iter()
            .filter(|s| comp.windows.get(&(s.surface_id as u16)).is_some_and(|w| !w.hidden))
            .collect();
        named.sort_by(|a, b| b.layer.cmp(&a.layer)); // highest layer = bottom
        let named_ids: std::collections::HashSet<u16> =
            named.iter().map(|s| s.surface_id as u16).collect();

        let mut new_z: Vec<u16> = Vec::with_capacity(comp.windows.len());
        if comp.windows.contains_key(&0) { new_z.push(0); }
        for s in &named { new_z.push(s.surface_id as u16); }
        // unnamed survivors (excluding screen + already-placed) on top.
        let mut unnamed: Vec<u16> = comp.windows.iter()
            .filter(|(&id, w)| id != 0 && !w.hidden && !named_ids.contains(&id))
            .map(|(&id, _)| id)
            .collect();
        unnamed.sort();
        new_z.extend(unnamed);

        // write the new order + keep each Window.z consistent with it.
        for (i, &id) in new_z.iter().enumerate() {
            if let Some(w) = comp.windows.get_mut(&id) { w.z = i as u32; }
        }
        comp.z_order = new_z;
        comp.layer_chrome();
        comp.layer_notifications();
        comp.place_slots(); // each slot back right above its parent

        // 3. focus — set the declared focus (0 = leave unfocused). z is set
        //    above from roles, so focus here must not raise.
        let new_focus = (layout.focus != 0
            && comp.windows.contains_key(&(layout.focus as u16)))
            .then_some(layout.focus as u16);
        comp.set_focus_no_raise_by(new_focus, layout.focus_cause);
        // Scales under the same lock: see `update_window_scales_in`.
        self.update_window_scales_in(&mut comp);
        drop(comp);

        Ok(Vec::new()) // atomic apply; no reply
    }

    /// `OP_WM_SET_RENDERING` — record that a surface is (not) rendering. The
    /// WM sets this false for a fully-occluded surface so its GPU work can
    /// stop and the idle blocks power-gate. For now it records the decision
    /// on the surface; the renderer honoring it (skip-compose) and the
    /// power-gate signal are the follow-up.
    fn handle_wm_set_rendering(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        if !self.wm_capable.contains(&self.current_client) {
            return Err(DispatchError::Forbidden);
        }
        let p: WmSetRenderingPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let mut comp = self.compositor.lock().unwrap();
        if comp.set_rendering(p.surface_id as u16, p.rendering) {
            Ok(Vec::new())
        } else {
            Err(DispatchError::UnknownWindow)
        }
    }

    fn handle_window_destroy(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowDestroyPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let win_id = p.window_id as u16;
        let mut comp = self.compositor.lock().unwrap();
        let ok = comp.destroy(win_id, self.current_client as u32);
        if ok {
            drop(comp);
            self.forget_window(p.window_id);
        }
        /* M2.6d adds a focus-shift event here when the destroyed window
         * was focused — the legacy frontend's destroy_with_focus_shift
         * path computes it; this handler will adopt that mechanism. */
        Ok(Vec::new())
    }

    fn handle_window_set_title(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowSetTitlePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let win_id = p.window_id as u16;
        let mut comp = self.compositor.lock().unwrap();
        let win = comp.windows.get_mut(&win_id)
            .ok_or(DispatchError::UnknownWindow)?;
        if win.owner != self.current_client as u32 {
            return Err(DispatchError::NotOwner);
        }
        win.title = p.title;
        /* M2.7 cutover wires `comp.rebuild_window_title(cas)` here so
         * the title-glyph cache regenerates. For now title is just
         * stored. */
        Ok(Vec::new())
    }

    fn handle_window_set_hints(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowSetHintsPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let win_id = p.window_id as u16;
        let mut comp = self.compositor.lock().unwrap();
        let win = comp.windows.get(&win_id)
            .ok_or(DispatchError::UnknownWindow)?;
        if win.owner != self.current_client as u32 {
            return Err(DispatchError::NotOwner);
        }
        /* The minimum size goes to the WM (resolution-independence.md
         * §6.3); the other hints are still advisory. */
        if let Some(min) = p.hints.min_size {
            comp.set_min_size(win_id, min);
        }
        Ok(Vec::new())
    }

    /// `OP_WINDOW_CAPTURE_EXCLUDE`: the owner keeps its window out of every
    /// capture, for good (screenshot.md §3.3).
    fn handle_window_capture_exclude(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: fresco_protocol::WindowCaptureExcludePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let win_id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        let mut comp = self.compositor.lock().unwrap();
        let win = comp.windows.get_mut(&win_id).ok_or(DispatchError::UnknownWindow)?;
        if win.owner != self.current_client as u32 {
            return Err(DispatchError::NotOwner);
        }
        win.capture_excluded = true;
        Ok(Vec::new())
    }

    fn handle_window_request_close(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowRequestClosePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        /* Toolkit-initiated close = same effect as DESTROY. (User-
         * initiated close goes the other direction: server emits
         * EV_WINDOW_CLOSE_REQUESTED, toolkit decides whether to send
         * DESTROY or REQUEST_CLOSE in response. M2.6d wires that.) */
        let mut comp = self.compositor.lock().unwrap();
        let ok = comp.destroy(p.window_id as u16, self.current_client as u32);
        if ok {
            drop(comp);
            self.forget_window(p.window_id);
        }
        Ok(Vec::new())
    }

    fn handle_window_focus_parent(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowFocusParentPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        if !self.compositor.lock().unwrap().focus_parent(id, self.current_client as u32) {
            eprintln!("frescod: client {} may not give focus from window {}", self.current_client, p.window_id);
        }
        Ok(Vec::new())
    }

    fn handle_window_focus_embed(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowFocusParentPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        if !self.compositor.lock().unwrap().focus_embed(id, self.current_client as u32) {
            eprintln!("frescod: client {} may not give the keys to what window {} embeds", self.current_client, p.window_id);
        }
        Ok(Vec::new())
    }

    fn handle_window_focus_embed_at(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: fresco_protocol::WindowFocusEmbedAtPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        if !(p.x.is_finite() && p.y.is_finite())
            || !self.compositor.lock().unwrap().focus_embed_at(id, self.current_client as u32, Some([p.x, p.y]))
        {
            eprintln!("frescod: client {} may not give the keys to a slot of window {}", self.current_client, p.window_id);
        }
        Ok(Vec::new())
    }

    fn handle_window_guard(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: fresco_protocol::WindowGuardPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let id = u16::try_from(p.window_id).map_err(|_| DispatchError::UnknownWindow)?;
        if !self.compositor.lock().unwrap().set_guard(id, self.current_client as u32, p.rect) {
            eprintln!("frescod: client {} may not guard window {}", self.current_client, p.window_id);
        }
        Ok(Vec::new())
    }

    fn handle_window_present(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowPresentPayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        /* Per-window frame commit. Single-window apps can stick with
         * SCENE_FRAME_END; multi-window apps use this to commit one
         * window's frame at a time. M2.7 wires the present trigger
         * into frescod's render loop. */
        let _ = p.window_id;
        Ok(Vec::new())
    }

    /// PT: `OP_WINDOW_PRESENT_DAMAGE` — per-window present carrying a
    /// dirty rectangle. Records the damage on the window's state so the
    /// renderer/compositor can scissor its recomposite to that region
    /// (frescod's render loop consumes `pending_damage`). An empty rect
    /// is treated as no-damage (cleared to `None`). Otherwise identical
    /// to `OP_WINDOW_PRESENT`.
    fn handle_window_present_damage(&mut self, msg: &Message)
        -> Result<Vec<Outbound>, DispatchError>
    {
        let p: WindowPresentDamagePayload = decode(&msg.payload)
            .map_err(|_| DispatchError::BadPayload)?;
        let damage = if p.damage.w == 0 || p.damage.h == 0 {
            None
        } else {
            Some(p.damage)
        };
        let s = self.ensure_window_state(p.window_id);
        s.pending_damage = damage;
        Ok(Vec::new())
    }
}

/// A size in points from a client, in device pixels at `scale_milli`.
fn size_to_device(size: (u32, u32), scale_milli: u32) -> (u32, u32) {
    let d = |v: u32| if v == 0 { 0 } else { fresco_protocol::pt_to_device(v as f32, scale_milli) };
    (d(size.0), d(size.1))
}

/// A rect in points from a client (a pop-up's anchor), in device pixels.
fn anchor_to_device(a: [f32; 4], scale_milli: u32) -> [f32; 4] {
    let k = scale_milli as f32 / 1000.0;
    a.map(|v| v * k)
}

#[cfg(test)]
mod tests {
    use aqueduct::MessageKind;
    use super::*;
    use fresco_protocol::*;

    fn fixture() -> EnvelopeFrontend {
        let cas = Arc::new(Mutex::new(CasStore::new()));
        let scene = Arc::new(Mutex::new(crate::scene::graph::SceneGraph::new()));
        let slots = Arc::new(Mutex::new(crate::scene::slots::SlotTable::new()));
        let comp = Arc::new(Mutex::new(Compositor::new_with_window0(scene, slots)));
        EnvelopeFrontend::new(cas, comp)
    }

    fn msg(op: u16, flags: u16, payload: Vec<u8>) -> Message {
        Message {
            opcode_class: CLASS_DISPLAY,
            op,
            flags,
            kind: MessageKind::Request,
            payload,
        }
    }

    #[test]
    fn window0_routable_no_owner_check() {
        let mut f = fixture();
        let payload = encode(&SceneFrameBeginPayload::default()).unwrap();
        let m = msg(control::OP_SCENE_FRAME_BEGIN, /*window_id=*/ 0, payload);
        let out = f.dispatch(&m, /*client_id=*/ 1).expect("dispatch");
        assert!(out.is_empty());
        assert!(f.window_state(0).unwrap().in_frame);
    }

    #[test]
    fn scene_node_set_records_rect() {
        let mut f = fixture();

        /* Begin frame on window 0. */
        let payload = encode(&SceneFrameBeginPayload::default()).unwrap();
        f.dispatch(&msg(control::OP_SCENE_FRAME_BEGIN, 0, payload), 1)
            .expect("frame begin");

        /* Set node 7 = a rect. */
        let inner = RectParams {
            x: 100.0, y: 200.0, w: 64.0, h: 48.0,
            r: 0.5, g: 0.25, b: 1.0, a: 1.0, radius: 0.0,
        };
        let inner_bytes = encode(&inner).unwrap();
        let outer = SceneNodeSetPayload {
            node_id: 7,
            op_id:   scene_ops::ATRIUM_CORE_RECT,
            params:  inner_bytes,
        };
        let outer_bytes = encode(&outer).unwrap();
        f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, outer_bytes), 1)
            .expect("node set");

        /* Verify state. */
        let s = f.window_state(0).unwrap();
        assert_eq!(s.rect_nodes.len(), 1);
        let stored = &s.rect_nodes[&7];
        assert_eq!(stored.x, 100.0);
        assert_eq!(stored.b, 1.0);

        /* Extract → renderer-shape SceneNode. */
        let nodes = s.extract_rect_nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].position, [100.0, 200.0]);
        assert_eq!(nodes[0].size,     [64.0, 48.0]);
        assert_eq!(nodes[0].color,    [0.5, 0.25, 1.0, 1.0]);
    }

    #[test]
    fn texture_nodes_grouped_by_slot() {
        let mut f = fixture();

        for (node_id, slot) in [(1, 1), (2, 1), (3, 2), (4, 1)] {
            let inner = TextureParams { x: 0.0, y: 0.0, w: 10.0, h: 10.0, slot_id: slot };
            let outer = SceneNodeSetPayload {
                node_id,
                op_id:   scene_ops::ATRIUM_CORE_TEXTURE,
                params:  encode(&inner).unwrap(),
            };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
                .expect("texture set");
        }

        let s = f.window_state(0).unwrap();
        let batches = s.extract_texture_batches();
        let slot_counts: std::collections::HashMap<u32, usize> =
            batches.iter().map(|b| (b.slot_id, b.nodes.len())).collect();
        assert_eq!(slot_counts.get(&1), Some(&3));
        assert_eq!(slot_counts.get(&2), Some(&1));
    }

    #[test]
    fn scene_node_clear_removes() {
        let mut f = fixture();
        let inner = RectParams { x: 0.0, y: 0.0, w: 1.0, h: 1.0, r: 0.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
        let outer = SceneNodeSetPayload {
            node_id: 5,
            op_id:   scene_ops::ATRIUM_CORE_RECT,
            params:  encode(&inner).unwrap(),
        };
        f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
            .expect("set");

        let clear = SceneNodeClearPayload { node_id: 5 };
        f.dispatch(&msg(control::OP_SCENE_NODE_CLEAR, 0, encode(&clear).unwrap()), 1)
            .expect("clear");

        assert!(f.window_state(0).unwrap().rect_nodes.is_empty());
    }

    #[test]
    fn slot_set_and_clear() {
        let mut f = fixture();
        let p = SlotSetPayload {
            slot_id: 3,
            hash:    [0xAB; 32],
            kind:    SlotKind::Texture(TextureDesc {
                width: 256, height: 256,
                format: TextureFormat::Rgba8UnormSrgb,
            }),
        };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&p).unwrap()), 1)
            .expect("slot set");
        assert_eq!(f.window_state(0).unwrap().slot_table.get(&3),
                   Some(&[0xAB; 32]));

        let cl = SlotClearPayload { slot_id: 3 };
        f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&cl).unwrap()), 1)
            .expect("slot clear");
        assert!(f.window_state(0).unwrap().slot_table.is_empty());
    }

    fn rect_msg(win: u16, id: u32) -> Message {
        let inner = RectParams { x: 0.0, y: 0.0, w: 8.0, h: 8.0, r: 1.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
        let p = SceneNodeSetPayload { node_id: id, op_id: scene_ops::ATRIUM_CORE_RECT, params: encode(&inner).unwrap() };
        msg(control::OP_SCENE_NODE_SET, win, encode(&p).unwrap())
    }

    fn budget_events(out: &[Outbound]) -> Vec<BudgetRefusedEvent> {
        out.iter().filter(|o| o.op == control::EV_BUDGET_REFUSED)
            .map(|o| decode(&o.payload).unwrap()).collect()
    }

    /// Past the node budget the op is not applied and the client is told
    /// once; after it evicts, it can add again, and is told again if it
    /// passes the limit again.
    #[test]
    fn node_budget_refuses_and_tells_once() {
        let mut f = fixture();
        f.limits.nodes = 3;
        for id in 1..=3 {
            assert!(f.dispatch(&rect_msg(0, id), 1).unwrap().is_empty());
        }
        let out = f.dispatch(&rect_msg(0, 4), 1).unwrap();
        let ev = budget_events(&out);
        assert_eq!(ev, vec![BudgetRefusedEvent { window_id: 0, resource: budget::NODES, id: 4, used: 3, limit: 3 }]);
        assert!(!f.window_state(0).unwrap().rect_nodes.contains_key(&4), "not applied");
        assert!(f.dispatch(&rect_msg(0, 5), 1).unwrap().is_empty(), "told once");
        // Replacing a node it has is not a new node.
        assert!(f.dispatch(&rect_msg(0, 2), 1).unwrap().is_empty());
        assert_eq!(f.client_use(1).nodes, 3);
        // It evicts, then adds.
        let cl = SceneNodeClearPayload { node_id: 1 };
        f.dispatch(&msg(control::OP_SCENE_NODE_CLEAR, 0, encode(&cl).unwrap()), 1).unwrap();
        assert!(f.dispatch(&rect_msg(0, 6), 1).unwrap().is_empty());
        assert!(f.window_state(0).unwrap().rect_nodes.contains_key(&6));
        let out = f.dispatch(&rect_msg(0, 7), 1).unwrap();
        assert_eq!(budget_events(&out).len(), 1, "told again after an accepted op");
        // Another client has its own budget.
        assert!(f.dispatch(&rect_msg(0, 100), 2).unwrap().is_empty());
    }

    #[test]
    fn scene_bytes_budget() {
        let mut f = fixture();
        let per = f.dispatch(&rect_msg(0, 1), 1).map(|_| f.client_use(1).scene_bytes).unwrap();
        f.limits.scene_bytes = per * 2;
        assert!(f.dispatch(&rect_msg(0, 2), 1).unwrap().is_empty());
        let ev = budget_events(&f.dispatch(&rect_msg(0, 3), 1).unwrap());
        assert_eq!(ev[0].resource, budget::SCENE_BYTES);
        assert_eq!(f.client_use(1).scene_bytes, per * 2);
    }

    /// A group's subtree going gives its nodes back.
    #[test]
    fn clearing_a_group_gives_its_subtree_back() {
        let mut f = fixture();
        let g = GroupParams { parent: None, order: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], clip: None, opacity: 1.0, flags: 0 };
        let p = SceneNodeSetPayload { node_id: 10, op_id: scene_ops::ATRIUM_CORE_GROUP, params: encode(&g).unwrap() };
        f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&p).unwrap()), 1).unwrap();
        for id in 1..=4 {
            f.dispatch(&rect_msg(0, id), 1).unwrap();
            let pl = PlaceParams { parent: Some(10), order: id };
            let p = SceneNodeSetPayload { node_id: id, op_id: scene_ops::ATRIUM_CORE_PLACE, params: encode(&pl).unwrap() };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&p).unwrap()), 1).unwrap();
        }
        assert_eq!(f.client_use(1).nodes, 5);
        let cl = SceneNodeClearPayload { node_id: 10 };
        f.dispatch(&msg(control::OP_SCENE_NODE_CLEAR, 0, encode(&cl).unwrap()), 1).unwrap();
        assert_eq!(f.client_use(1), crate::budget::Use::default());
    }

    #[test]
    fn texture_budget_and_unbound_blobs_are_dropped() {
        let mut f = fixture();
        f.limits.texture_bytes = 64 * 64 * 4;
        let tex = |slot: u32, hash: [u8; 32]| SlotSetPayload { slot_id: slot, hash,
            kind: SlotKind::Texture(TextureDesc { width: 64, height: 64, format: TextureFormat::Rgba8UnormSrgb }) };
        let a = vec![1u8; 64 * 64 * 4];
        let b = vec![2u8; 64 * 64 * 4];
        let ha = f.cas.lock().unwrap().store(&a);
        let hb = f.cas.lock().unwrap().store(&b);
        assert!(f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&tex(1, ha)).unwrap()), 1).unwrap().is_empty());
        let ev = budget_events(&f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&tex(2, hb)).unwrap()), 1).unwrap());
        assert_eq!(ev[0].resource, budget::TEXTURE_BYTES);
        assert!(!f.window_state(0).unwrap().slot_table.contains_key(&2));
        let (up, _) = f.take_pending_uploads();
        assert_eq!(up.len(), 1);
        // The refused blob came since the last drain: kept once, then gone.
        assert!(f.cas.lock().unwrap().exists(&hb));
        f.take_pending_uploads();
        assert!(!f.cas.lock().unwrap().exists(&hb), "never bound: dropped");
        assert!(f.cas.lock().unwrap().exists(&ha), "bound: kept");
        // Rebinding the same slot replaces its cost.
        assert!(f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&tex(1, ha)).unwrap()), 1).unwrap().is_empty());
        f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id: 1 }).unwrap()), 1).unwrap();
        assert_eq!(f.client_use(1).texture_bytes, 0);
        f.take_pending_uploads(); // the rebind was still pending here
        f.take_pending_uploads();
        assert!(!f.cas.lock().unwrap().exists(&ha), "unbound: dropped");
    }

    #[test]
    fn slot_update_region_queues_texture_region_upload() {
        let mut f = fixture();
        // Bind the slot first (region update requires an existing slot).
        let set = SlotSetPayload {
            slot_id: 5, hash: [0xCD; 32],
            kind: SlotKind::Texture(TextureDesc {
                width: 64, height: 64, format: TextureFormat::Rgba8UnormSrgb,
            }),
        };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set).unwrap()), 1)
            .expect("slot set");

        let upd = SlotUpdateRegionPayload {
            slot_id: 5, dst_x: 8, dst_y: 4, width: 2, height: 3,
            bytes: vec![0x11; 2 * 3 * 4],
        };
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&upd).unwrap()), 1)
            .expect("slot update region");

        let (uploads, _clears) = f.take_pending_uploads();
        let region = uploads.iter().find_map(|u| match u {
            UploadRequest::TextureRegion { slot_id, dst_x, dst_y, width, height, bytes }
                if *slot_id == 5 => Some((*dst_x, *dst_y, *width, *height, bytes.len())),
            _ => None,
        });
        assert_eq!(region, Some((8, 4, 2, 3, 24)));
    }

    /// A whole texture sent for a slot bound so replaces its texels and
    /// every update of it that waits; nothing is kept in the store; and any
    /// other slot, size, window or client is handed its bytes back.
    #[test]
    fn a_whole_texture_replaces_the_updates_waiting_for_its_slot_alone() {
        let mut f = fixture();
        let desc = TextureDesc { width: 4, height: 2, format: TextureFormat::Rgba8UnormSrgb };
        for slot_id in [5, 6] {
            let set = SlotSetPayload { slot_id, hash: [0xCD; 32], kind: SlotKind::Texture(desc) };
            f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set).unwrap()), 1).unwrap();
            let part = SlotUpdateRegionPayload { slot_id, dst_x: 0, dst_y: 0, width: 1, height: 1, bytes: vec![1; 4] };
            f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&part).unwrap()), 1).unwrap();
        }
        let whole = |v: u8| vec![v; 32];
        let taller = TextureDesc { height: 4, ..desc };
        assert_eq!(f.update_whole_slot(0, 7, 1, desc, whole(2)), Err(whole(2)), "a slot never bound");
        assert_eq!(f.update_whole_slot(0, 5, 2, desc, whole(2)), Err(whole(2)), "another client's slot");
        assert_eq!(f.update_whole_slot(9, 5, 1, desc, whole(2)), Err(whole(2)), "another window's");
        assert_eq!(f.update_whole_slot(0, 5, 1, taller, vec![2; 64]), Err(vec![2; 64]), "another size");
        assert_eq!(f.update_whole_slot(0, 5, 1, desc, vec![2; 28]), Err(vec![2; 28]), "too few bytes");
        for v in 3..=9 {
            assert_eq!(f.update_whole_slot(0, 5, 1, desc, whole(v)), Ok(()));
        }
        assert_eq!(f.updates_passed_over(), 7);
        let waiting: Vec<_> = f.take_pending_uploads().0.into_iter().filter_map(|u| match u {
            UploadRequest::TextureRegion { slot_id, width, height, bytes, .. } => Some((slot_id, width, height, bytes)),
            _ => None,
        }).collect();
        assert_eq!(waiting, [(6, 1, 1, vec![1; 4]), (5, 4, 2, whole(9))]);
        // A window that is gone, or another client's, though a binding of
        // this client's were still on record there.
        let state = f.per_window.get(&0).unwrap();
        let (table, writers, kinds) = (state.slot_table.clone(), state.slot_writers.clone(), state.slot_kinds.clone());
        let theirs = u32::from(f.compositor.lock().unwrap().create(2, (8, 8)));
        for id in [theirs, 99] {
            let s = f.ensure_window_state(id);
            (s.slot_table, s.slot_writers, s.slot_kinds) = (table.clone(), writers.clone(), kinds.clone());
            assert_eq!(f.update_whole_slot(id, 5, 1, desc, whole(2)), Err(whole(2)), "window {id}");
        }
        // A texture set after an update is not drawn under it.
        f.update_whole_slot(0, 5, 1, desc, whole(4)).unwrap();
        let set = SlotSetPayload { slot_id: 5, hash: [0xCD; 32], kind: SlotKind::Texture(desc) };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set).unwrap()), 1).unwrap();
        assert!(!f.take_pending_uploads().0.iter().any(|u| matches!(u, UploadRequest::TextureRegion { .. })));
        // Unbound, it is a slot never bound again.
        f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id: 5 }).unwrap()), 1).unwrap();
        assert!(f.update_whole_slot(0, 5, 1, desc, whole(2)).is_err());
    }

    #[test]
    fn slot_update_region_unbound_slot_dropped() {
        let mut f = fixture();
        // No prior OP_SLOT_SET for slot 9.
        let upd = SlotUpdateRegionPayload {
            slot_id: 9, dst_x: 0, dst_y: 0, width: 1, height: 1,
            bytes: vec![0u8; 4],
        };
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&upd).unwrap()), 1)
            .expect("dispatch (dropped, not errored)");
        let (uploads, _) = f.take_pending_uploads();
        assert!(!uploads.iter().any(|u|
            matches!(u, UploadRequest::TextureRegion { slot_id: 9, .. })));
    }

    #[test]
    fn glyph_runs_turn_and_setting_them_again_puts_them_upright() {
        use fresco_protocol::{GlyphInstance, GlyphTurnParams};
        let mut f = fixture();
        let set = |f: &mut EnvelopeFrontend, node_id: u32, op_id: u32, params: Vec<u8>| {
            let outer = SceneNodeSetPayload { node_id, op_id, params };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
        };
        let run = GlyphRunParams {
            x: 10.0, y: 20.0, atlas_slot_id: 7, atlas_width: 64, atlas_height: 64,
            r: 0.0, g: 0.0, b: 0.0, a: 1.0,
            glyphs: vec![GlyphInstance { dx: 0.0, dy: 0.0, atlas_u: 0, atlas_v: 0, atlas_w: 4, atlas_h: 8, bearing_x: 0.0, bearing_y: 7.0 }],
        };
        let quarter = GlyphTurnParams { turn: [0.0, 1.0, -1.0, 0.0] };
        // Only a glyph run turns.
        assert!(set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&quarter).unwrap()).is_err());
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_RUN, encode(&run).unwrap()).expect("run");
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&quarter).unwrap()).expect("turn");
        assert_eq!(f.window_state(0).unwrap().glyph_turns.get(&3), Some(&quarter.turn));
        // Refused: not invertible, past the bound, NaN; the turn stays.
        for t in [[0.0; 4], [1.0, 2.0, 2.0, 4.0], [65.0, 0.0, 0.0, 1.0], [f32::NAN, 0.0, 0.0, 1.0]] {
            assert!(set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&GlyphTurnParams { turn: t }).unwrap()).is_err(), "{t:?}");
        }
        assert_eq!(f.window_state(0).unwrap().glyph_turns.get(&3), Some(&quarter.turn));
        // Set again: upright. Turned back to the identity: no entry.
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_RUN, encode(&run).unwrap()).expect("run again");
        assert!(f.window_state(0).unwrap().glyph_turns.is_empty());
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&GlyphTurnParams::rotation(0.5)).unwrap()).expect("turn");
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&GlyphTurnParams { turn: GlyphTurnParams::UPRIGHT }).unwrap()).expect("upright");
        assert!(f.window_state(0).unwrap().glyph_turns.is_empty());
        // The id becoming another kind, or cleared, drops the turn.
        set(&mut f, 3, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&quarter).unwrap()).expect("turn");
        let rect = RectParams { x: 0.0, y: 0.0, w: 1.0, h: 1.0, r: 0.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
        set(&mut f, 3, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap()).expect("rect");
        assert!(f.window_state(0).unwrap().glyph_turns.is_empty());
        set(&mut f, 4, scene_ops::ATRIUM_TEXT_GLYPH_RUN, encode(&run).unwrap()).expect("run");
        set(&mut f, 4, scene_ops::ATRIUM_TEXT_GLYPH_TURN, encode(&quarter).unwrap()).expect("turn");
        f.dispatch(&msg(control::OP_SCENE_NODE_CLEAR, 0, encode(&SceneNodeClearPayload { node_id: 4 }).unwrap()), 1).expect("clear");
        assert!(f.window_state(0).unwrap().glyph_turns.is_empty());
    }

    #[test]
    fn texture_xf_node_validates_places_replaces_and_evicts() {
        use fresco_protocol::{GroupParams, PlaceParams};
        let mut f = fixture();
        let set = |f: &mut EnvelopeFrontend, node_id: u32, op_id: u32, params: Vec<u8>| {
            let outer = SceneNodeSetPayload { node_id, op_id, params };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
        };
        let valid = TextureXfParams {
            slot_id: 42,
            transform: [0.0, 1.0, -1.0, 0.0, 80.0, 20.0],
            w: 32.0,
            h: 16.0,
            uv_rect: [0.25, 0.25, 0.75, 0.75],
            opacity: 0.5,
            clip: Some([0.0, 0.0, 100.0, 100.0]),
        };

        // Hostile / invalid payloads refused without inserting state or charging ledger.
        for bad in [
            TextureXfParams { transform: [0.0; 6], ..valid },
            TextureXfParams { w: 0.0, ..valid },
            TextureXfParams { uv_rect: [0.8, 0.0, 0.2, 1.0], ..valid },
            TextureXfParams { opacity: 1.5, ..valid },
            TextureXfParams { transform: [f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0], ..valid },
        ] {
            assert!(set(&mut f, 10, scene_ops::ATRIUM_CORE_TEXTURE_XF, encode(&bad).unwrap()).is_err());
        }
        assert!(f.window_state(0).unwrap().texture_xf_nodes.is_empty());

        // Valid insert, group placement, and ledger charge.
        let g = GroupParams { parent: None, order: 0, transform: GroupParams::IDENTITY, clip: None, opacity: 0.5, flags: 0 };
        set(&mut f, 1, scene_ops::ATRIUM_CORE_GROUP, encode(&g).unwrap()).expect("group");
        set(&mut f, 10, scene_ops::ATRIUM_CORE_TEXTURE_XF, encode(&valid).unwrap()).expect("tex_xf");
        assert_eq!(f.window_state(0).unwrap().texture_xf_nodes.get(&10), Some(&valid));
        set(&mut f, 10, scene_ops::ATRIUM_CORE_PLACE, encode(&PlaceParams { parent: Some(1), order: 2 }).unwrap()).expect("place");
        assert_eq!(f.window_state(0).unwrap().placements.get(&10), Some(&PlaceParams { parent: Some(1), order: 2 }));

        // Replacing node 10 with a Rect evicts its texture_xf entry.
        let rect = RectParams { x: 0.0, y: 0.0, w: 10.0, h: 10.0, r: 1.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
        set(&mut f, 10, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap()).expect("rect replace");
        assert!(!f.window_state(0).unwrap().texture_xf_nodes.contains_key(&10));

        // Re-insert at node 11 and verify disconnect (`forget_client_writes`) cleans it up.
        set(&mut f, 11, scene_ops::ATRIUM_CORE_TEXTURE_XF, encode(&valid).unwrap()).expect("tex_xf 11");
        assert!(f.window_state(0).unwrap().texture_xf_nodes.contains_key(&11));
        f.forget_client_writes(1);
        assert!(f.window_state(0).unwrap().texture_xf_nodes.is_empty());
    }

    #[test]
    fn texture_persp_node_validates_places_replaces_and_evicts() {
        use fresco_protocol::{GroupParams, PlaceParams};
        let mut f = fixture();
        let set = |f: &mut EnvelopeFrontend, node_id: u32, op_id: u32, params: Vec<u8>| {
            let outer = SceneNodeSetPayload { node_id, op_id, params };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
        };
        let valid = TexturePerspParams {
            slot_id: 42,
            homography: [
                32.0, 4.0, 20.0,
                0.0, 16.0, 10.0,
                0.05, 0.0, 1.0,
            ],
            uv_rect: [0.25, 0.25, 0.75, 0.75],
            opacity: 0.5,
            clip: Some([0.0, 0.0, 100.0, 100.0]),
        };

        // Hostile / invalid payloads refused without inserting state or charging ledger.
        for bad in [
            TexturePerspParams { homography: [0.0; 9], ..valid },
            TexturePerspParams { homography: [32.0, 0.0, 20.0, 0.0, 16.0, 10.0, -1.5, 0.0, 1.0], ..valid },
            TexturePerspParams { uv_rect: [0.8, 0.0, 0.2, 1.0], ..valid },
            TexturePerspParams { opacity: 1.5, ..valid },
            TexturePerspParams { homography: [f32::NAN, 0.0, 0.0, 0.0, 16.0, 0.0, 0.0, 0.0, 1.0], ..valid },
            TexturePerspParams { homography: [32.0, 0.0, 20.0, 0.0, 16.0, 10.0, 65.0, 0.0, 1.0], ..valid },
            TexturePerspParams { clip: Some([50.0, 0.0, 10.0, 100.0]), ..valid },
        ] {
            assert!(set(&mut f, 10, scene_ops::ATRIUM_CORE_TEXTURE_PERSP, encode(&bad).unwrap()).is_err());
        }
        assert!(f.window_state(0).unwrap().texture_persp_nodes.is_empty());

        // Valid insert, group placement, and ledger charge.
        let g = GroupParams { parent: None, order: 0, transform: GroupParams::IDENTITY, clip: None, opacity: 0.5, flags: 0 };
        set(&mut f, 1, scene_ops::ATRIUM_CORE_GROUP, encode(&g).unwrap()).expect("group");
        set(&mut f, 10, scene_ops::ATRIUM_CORE_TEXTURE_PERSP, encode(&valid).unwrap()).expect("tex_persp");
        assert_eq!(f.window_state(0).unwrap().texture_persp_nodes.get(&10), Some(&valid));
        set(&mut f, 10, scene_ops::ATRIUM_CORE_PLACE, encode(&PlaceParams { parent: Some(1), order: 2 }).unwrap()).expect("place");
        assert_eq!(f.window_state(0).unwrap().placements.get(&10), Some(&PlaceParams { parent: Some(1), order: 2 }));

        // Replacing node 10 with a Rect evicts its texture_persp entry.
        let rect = RectParams { x: 0.0, y: 0.0, w: 10.0, h: 10.0, r: 1.0, g: 0.0, b: 0.0, a: 1.0, radius: 0.0 };
        set(&mut f, 10, scene_ops::ATRIUM_CORE_RECT, encode(&rect).unwrap()).expect("rect replace");
        assert!(!f.window_state(0).unwrap().texture_persp_nodes.contains_key(&10));

        // Re-insert at node 11 and verify disconnect (`forget_client_writes`) cleans it up.
        set(&mut f, 11, scene_ops::ATRIUM_CORE_TEXTURE_PERSP, encode(&valid).unwrap()).expect("tex_persp 11");
        assert!(f.window_state(0).unwrap().texture_persp_nodes.contains_key(&11));
        f.forget_client_writes(1);
        assert!(f.window_state(0).unwrap().texture_persp_nodes.is_empty());
    }

    #[test]
    fn fill_node_validates_and_takes_transform_updates() {
        use fresco_protocol::{fill_verb as v, FillPaint};
        let mut f = fixture();
        let set = |f: &mut EnvelopeFrontend, node_id: u32, op_id: u32, params: Vec<u8>| {
            let outer = SceneNodeSetPayload { node_id, op_id, params };
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, 0, encode(&outer).unwrap()), 1)
        };
        let tri = FillParams {
            rule: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            paint: FillPaint::Solid { r: 1.0, g: 0.0, b: 0.0, a: 1.0 },
            opacity: 1.0,
            clip: None,
            verbs: vec![v::MOVE, v::LINE, v::LINE, v::CLOSE],
            points: vec![[0.0, 0.0], [10.0, 0.0], [0.0, 10.0]],
        };
        set(&mut f, 3, scene_ops::ATRIUM_CORE_FILL, encode(&tri).unwrap()).expect("fill");
        assert_eq!(f.window_state(0).unwrap().fill_nodes[&3], tri);
        // Zoom: the geometry stays, the transform changes.
        let t = FillTransformParams { transform: [2.0, 0.0, 0.0, 2.0, 5.0, -900.0], opacity: 0.5, clip: Some([0.0, 0.0, 50.0, 50.0]) };
        set(&mut f, 3, scene_ops::ATRIUM_CORE_FILL_TRANSFORM, encode(&t).unwrap()).expect("transform");
        let got = &f.window_state(0).unwrap().fill_nodes[&3];
        assert_eq!((got.transform, got.opacity, got.clip, &got.points), (t.transform, 0.5, t.clip, &tri.points));
        // Refused: a transform for a node that is not a fill, a point past
        // the bound, a verb with too few points, NaN.
        assert!(set(&mut f, 9, scene_ops::ATRIUM_CORE_FILL_TRANSFORM, encode(&t).unwrap()).is_err());
        let mut bad = tri.clone();
        bad.points[1] = [40000.0, 0.0];
        assert!(set(&mut f, 4, scene_ops::ATRIUM_CORE_FILL, encode(&bad).unwrap()).is_err());
        let mut bad = tri.clone();
        bad.verbs.push(v::CUBIC);
        assert!(set(&mut f, 4, scene_ops::ATRIUM_CORE_FILL, encode(&bad).unwrap()).is_err());
        let mut bad = tri.clone();
        bad.transform[0] = f32::NAN;
        assert!(set(&mut f, 4, scene_ops::ATRIUM_CORE_FILL, encode(&bad).unwrap()).is_err());
        assert!(!f.window_state(0).unwrap().fill_nodes.contains_key(&4));
        // Gradients: valid stops pass; decreasing offsets do not.
        let st = |offset: f32| fresco_protocol::GradientStop { offset, r: 1.0, g: 0.0, b: 0.0, a: 1.0 };
        let mut g = tri.clone();
        g.paint = FillPaint::Radial { cx: 0.0, cy: 0.0, radius: 5.0, stops: vec![st(0.0), st(1.0)] };
        set(&mut f, 5, scene_ops::ATRIUM_CORE_FILL, encode(&g).unwrap()).expect("radial");
        g.paint = FillPaint::Linear { x0: 0.0, y0: 0.0, x1: 1.0, y1: 0.0, stops: vec![st(0.7), st(0.2)] };
        assert!(set(&mut f, 6, scene_ops::ATRIUM_CORE_FILL, encode(&g).unwrap()).is_err());
        // A rect on the same id replaces the fill.
        let r = RectParams { x: 0.0, y: 0.0, w: 1.0, h: 1.0, r: 1.0, g: 1.0, b: 1.0, a: 1.0, radius: 0.0 };
        set(&mut f, 3, scene_ops::ATRIUM_CORE_RECT, encode(&r).unwrap()).expect("rect");
        assert!(!f.window_state(0).unwrap().fill_nodes.contains_key(&3));
    }

    #[test]
    fn window_present_damage_records_rect() {
        let mut f = fixture();
        let p = WindowPresentDamagePayload {
            window_id: 0,
            damage: DamageRect { x: 12, y: 24, w: 40, h: 30 },
        };
        f.dispatch(&msg(control::OP_WINDOW_PRESENT_DAMAGE, 0, encode(&p).unwrap()), 1)
            .expect("present damage");
        assert_eq!(f.window_state(0).unwrap().pending_damage,
                   Some(DamageRect { x: 12, y: 24, w: 40, h: 30 }));

        // An empty rect clears damage to None (whole-surface present).
        let empty = WindowPresentDamagePayload {
            window_id: 0, damage: DamageRect { x: 0, y: 0, w: 0, h: 0 },
        };
        f.dispatch(&msg(control::OP_WINDOW_PRESENT_DAMAGE, 0, encode(&empty).unwrap()), 1)
            .expect("present no-damage");
        assert_eq!(f.window_state(0).unwrap().pending_damage, None);
    }

    #[test]
    fn window_create_returns_id() {
        let mut f = fixture();
        let p = WindowCreatePayload {
            width: 1280, height: 720, title: "test".into(),
            hints: WindowHints::default(),
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1)
            .expect("window create");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].op, control::OP_WINDOW_CREATE);
        assert_eq!(out[0].flags & aqueduct::envelope::flag::IS_RESPONSE,
                   aqueduct::envelope::flag::IS_RESPONSE);

        /* Decoded reply is a u32 window_id; should be > 0 (window 0
         * is the screen). */
        let new_id: u32 = decode(&out[0].payload).expect("decode reply");
        assert!(new_id > 0);
    }

    #[test]
    fn a_wm_sees_its_own_persons_windows_only() {
        // Clients 1 and 2 are Ana's app and WM, 3 and 4 Ben's.
        fn of(uid: u32) -> crate::window::Whose {
            use crate::window::Whose::{Person, Unknown};
            match uid { 101 | 102 => Person("ana".into()), 103 | 104 => Person("ben".into()), _ => Unknown }
        }
        let mut f = fixture();
        for c in 1..=4u8 {
            f.register_client_uid(c, 100 + u32::from(c));
        }
        f.grant_window_management(2);
        f.grant_window_management(4);
        let comp = f.compositor.clone();
        let (ana, ben) = {
            let mut c = comp.lock().unwrap();
            let ids = (c.create_for(1, 101, (100, 100)), c.create_for(3, 103, (100, 100)));
            c.set_seat(Some(crate::window::Seat { person: Some("ana".into()), of }));
            ids
        };
        let mut sees = |client: u8| -> Vec<u32> {
            let m = msg(control::OP_WM_ENUMERATE, 0, Vec::new());
            let r: WmEnumerateReply = decode(&f.dispatch(&m, client).unwrap()[0].payload).unwrap();
            r.surfaces.iter().map(|s| s.surface_id).collect()
        };
        assert_eq!((sees(2), sees(4)), (vec![ana as u32], vec![ben as u32]));
        comp.lock().unwrap().set_seat(Some(crate::window::Seat { person: Some("ben".into()), of }));
        assert_eq!((sees(2), sees(4)), (vec![ana as u32], vec![ben as u32]));
    }

    #[test]
    fn wm_enumerate_is_default_deny() {
        let mut f = fixture();
        // An ordinary app (client 1) creates a surface...
        let p = WindowCreatePayload {
            width: 800, height: 600, title: "app".into(),
            hints: WindowHints::default(), parent_window_id: 0,
        };
        f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1)
            .expect("create");
        // ...and is refused the cross-app enumerate (no window-management cap).
        let r = f.dispatch(&msg(control::OP_WM_ENUMERATE, 0, Vec::new()), 1);
        assert!(matches!(r, Err(DispatchError::Forbidden)),
            "an app without the cap cannot see across app boundaries");
    }

    #[test]
    fn wm_enumerate_reports_session_surfaces_for_the_shell() {
        let mut f = fixture();
        let p = WindowCreatePayload {
            width: 800, height: 600, title: "app".into(),
            hints: WindowHints::default(), parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1)
            .expect("create");
        let app_win: u32 = decode(&out[0].payload).unwrap();

        // The shell (client 9) holds window-management → it enumerates.
        f.grant_window_management(9);
        let out = f.dispatch(&msg(control::OP_WM_ENUMERATE, 0, Vec::new()), 9)
            .expect("enumerate");
        let reply: WmEnumerateReply = decode(&out[0].payload).unwrap();
        assert!(reply.surfaces.iter().any(|s| s.surface_id == app_win),
            "the shell sees the app's surface");
        assert!(!reply.surfaces.iter().any(|s| s.surface_id == 0),
            "window 0 (the screen) is not an app surface");
    }

    #[test]
    fn only_forum_opens_hud_windows() {
        let mut f = fixture();
        f.register_client_uid(3, 777);
        f.register_client_uid(4, 888);
        f.set_hud_may(Box::new(|uid| uid == 777));
        let hud = |f: &mut EnvelopeFrontend, client: u8| {
            let p = WindowCreatePayload {
                width: 100, height: 100, title: "overlay".into(),
                hints: WindowHints { role: Some(fresco_protocol::WmRole::Hud), ..Default::default() },
                parent_window_id: 0,
            };
            let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), client).expect("create");
            decode::<fresco_protocol::WindowCreateReply>(&out[0].payload).unwrap().window_id
        };
        let (forum, app) = (hud(&mut f, 3), hud(&mut f, 4));
        f.grant_window_management(9);
        let out = f.dispatch(&msg(control::OP_WM_ENUMERATE, 0, Vec::new()), 9).expect("enumerate");
        let reply: WmEnumerateReply = decode(&out[0].payload).unwrap();
        let role = |id| reply.surfaces.iter().find(|s| s.surface_id == id).map(|s| s.role);
        assert_eq!(role(forum), Some(fresco_protocol::WmRole::Hud));
        assert_eq!(role(app), Some(fresco_protocol::WmRole::Document), "an app's hud is a document");
    }

    fn make_window(f: &mut EnvelopeFrontend, client: u8, w: u32, h: u32) -> u32 {
        let p = WindowCreatePayload {
            width: w, height: h, title: "app".into(),
            hints: WindowHints::default(), parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), client)
            .expect("create");
        decode::<fresco_protocol::WindowCreateReply>(&out[0].payload).unwrap().window_id
    }

    /// frescod's strip is in points (resolution-independence.md §8): its
    /// rows, which no window or app pop-up gets, follow the scale of the
    /// monitor at the desktop's origin, and pointer motion is turned into
    /// pixels at the scale of the monitor under it.
    #[test]
    fn the_strip_and_the_pointer_follow_the_scale() {
        use fresco_protocol::{WmOutput, WmRect};
        let mut f = fixture();
        f.set_strip_pt(24);
        assert_eq!(f.reserved_top(), 24);
        let out = |output, identity, x, scale_milli| WmOutput {
            output, identity, rect: WmRect { x, y: 0, w: 1920, h: 1080 },
            refresh_mhz: 60000, present: true, scale_milli, auto_scale_milli: scale_milli, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0, 2000), out(1, 20, 1920, 1000)]);
        assert_eq!((f.reserved_top(), f.display_info().reserved_top), (48, 48));
        let comp = f.compositor_arc();
        let c = comp.lock().unwrap();
        assert_eq!(c.popup_top, 48.0);
        assert_eq!((c.scale_at(100.0, 100.0), c.scale_at(2000.0, 100.0), c.scale_at(5000.0, 0.0)), (2000, 1000, 2000));
    }

    /// A slideshow (officina.md §9.1): an app lists the monitors, opens
    /// a window full screen on the second, and animates its groups; frescod
    /// moves them frame by frame and tells the app when they end.
    #[test]
    fn full_screen_on_a_monitor_and_animations() {
        use fresco_protocol::{AnimTrack, AnimValue, AnimationStartPayload, DisplayOutputsReply, GroupParams, WmOutput, WmRect};
        let mut f = fixture();
        let (tx, rx) = std::sync::mpsc::channel();
        f.compositor_arc().lock().unwrap().set_event_sink(tx);
        let out = |output, identity, x, mirror_of| WmOutput {
            output, identity, rect: WmRect { x, y: 0, w: 1920, h: 1080 },
            refresh_mhz: 60000, present: true, scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0, 0), out(1, 20, 1920, 0), out(2, 30, 0, 10)]);
        let r = f.dispatch(&msg(control::OP_DISPLAY_OUTPUTS, 0, Vec::new()), 1).unwrap();
        let mons: DisplayOutputsReply = decode(&r[0].payload).unwrap();
        assert_eq!(mons.outputs.iter().map(|o| (o.identity, o.primary)).collect::<Vec<_>>(), vec![(10, true), (20, false)], "the mirror is no place of its own");
        let p = WindowCreatePayload {
            width: 1920, height: 1080, title: "show".into(),
            hints: WindowHints { full_screen_on: Some(20), server_decorations: Some(false), ..Default::default() },
            parent_window_id: 0,
        };
        let id: u32 = decode(&f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1).unwrap()[0].payload).unwrap();
        assert_eq!(f.compositor_arc().lock().unwrap().windows[&(id as u16)].pos, (1920.0, 0.0));
        f.grant_window_management(1);
        let r = f.dispatch(&msg(control::OP_WM_ENUMERATE, 0, Vec::new()), 1).unwrap();
        let e: WmEnumerateReply = decode(&r[0].payload).unwrap();
        assert_eq!(e.surfaces.iter().find(|s| s.surface_id == id).unwrap().full_screen_on, 20);

        let g = GroupParams { parent: None, order: 0, transform: GroupParams::IDENTITY, clip: None, opacity: 1.0, flags: 0 };
        let set = SceneNodeSetPayload { node_id: 5, op_id: scene_ops::ATRIUM_CORE_GROUP, params: encode(&g).unwrap() };
        f.dispatch(&msg(control::OP_SCENE_NODE_SET, id as u16, encode(&set).unwrap()), 1).unwrap();
        let track = AnimTrack { node: 5, delay_ms: 0, duration_ms: 100, curve: fresco_protocol::anim_curve::LINEAR, hold_before: true, value: AnimValue::Opacity { from: 0.0, to: 1.0 } };
        let start = AnimationStartPayload { window_id: id, handle: 3, tracks: vec![track] };
        assert!(f.dispatch(&msg(control::OP_ANIMATION_START, 0, encode(&start).unwrap()), 2).is_err(), "not the owner's window");
        f.dispatch(&msg(control::OP_ANIMATION_START, 0, encode(&start).unwrap()), 1).unwrap();
        assert!(f.tick_animations(0));
        assert_eq!(f.window_state(id).unwrap().group_now(5).unwrap().opacity, 0.0);
        assert!(f.tick_animations(40_000_000));
        assert!((f.window_state(id).unwrap().group_now(5).unwrap().opacity - 0.4).abs() < 1e-6);
        assert!(!f.tick_animations(100_000_000));
        let ended = rx.try_iter().find_map(|e| match e { crate::window::DisplayEvent::AnimationFinished(a) => Some(a), _ => None }).expect("told");
        assert_eq!((ended.window_id, ended.handle, ended.cancelled, ended.frames), (id, 3, false, 3));
    }

    #[test]
    fn windows_are_told_the_scale_of_the_monitor_they_land_on() {
        use fresco_protocol::{WmOutput, WmRect, WmSlot};
        let mut f = fixture();
        let (tx, rx) = std::sync::mpsc::channel();
        f.compositor_arc().lock().unwrap().set_event_sink(tx);
        let a = make_window(&mut f, 1, 100, 100);
        let out = |output, identity, x, scale_milli| WmOutput {
            output, identity, rect: WmRect { x, y: 0, w: 1920, h: 1080 },
            refresh_mhz: 60000, present: true, scale_milli, auto_scale_milli: scale_milli, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0, 1000), out(1, 20, 1920, 1500)]);
        let dpi = |rx: &std::sync::mpsc::Receiver<crate::window::DisplayEvent>| -> Vec<(u32, f32)> {
            rx.try_iter().filter_map(|e| match e {
                crate::window::DisplayEvent::WindowDpiChanged { window_id, scale_factor, .. } => Some((window_id, scale_factor)),
                _ => None,
            }).collect()
        };
        assert!(dpi(&rx).is_empty(), "on the 1.0 monitor: nothing to tell");
        f.grant_window_management(9);
        // Mostly on the second monitor: told 1.5, once.
        let to = |x| WmDeclareLayoutPayload {
            slots: vec![WmSlot { surface_id: a, rect: WmRect { x, y: 0, w: 800, h: 600 }, layer: 4 }],
            focus: a,
            focus_cause: 0,
        };
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&to(1800)).unwrap()), 9).unwrap();
        assert_eq!(dpi(&rx), vec![(a, 1.5)]);
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&to(2000)).unwrap()), 9).unwrap();
        assert!(dpi(&rx).is_empty());
        // Its monitor's scale changes: told again.
        f.set_outputs(vec![out(0, 10, 0, 1000), out(1, 20, 1920, 2000)]);
        assert_eq!(dpi(&rx), vec![(a, 2.0)]);
        // A scale request is checked and queued for frescod.
        let ok = WmSetOutputUiSizePayload { identity: 20, ui_size_milli: 1250 };
        f.dispatch(&msg(control::OP_WM_SET_OUTPUT_UI_SIZE, 0, encode(&ok).unwrap()), 9).unwrap();
        let bad = WmSetOutputUiSizePayload { identity: 99, ui_size_milli: 1250 };
        assert!(f.dispatch(&msg(control::OP_WM_SET_OUTPUT_UI_SIZE, 0, encode(&bad).unwrap()), 9).is_err());
        let unlisted = WmSetOutputUiSizePayload { identity: 20, ui_size_milli: 1300 };
        assert!(f.dispatch(&msg(control::OP_WM_SET_OUTPUT_UI_SIZE, 0, encode(&unlisted).unwrap()), 9).is_err());
        assert!(f.dispatch(&msg(control::OP_WM_SET_OUTPUT_UI_SIZE, 0, encode(&ok).unwrap()), 1).is_err(), "WM only");
        assert_eq!(f.take_ui_size_requests(), vec![ok]);
    }

    /// Moved by the WM to a monitor of another scale, at its size in
    /// points there: its client, reading the window as events arrive (as
    /// frescod's fan-out does), only ever sees the new size at the new
    /// scale, the same size in points (resolution-independence.md §7).
    #[test]
    fn a_window_moved_to_a_denser_monitor_keeps_its_size_in_points() {
        use fresco_protocol::{WmOutput, WmRect, WmSlot};
        let mut f = fixture();
        let a = make_window(&mut f, 1, 100, 100);
        let out = |output, identity, x, scale_milli| WmOutput {
            output, identity, rect: WmRect { x, y: 0, w: 3840, h: 2160 },
            refresh_mhz: 60000, present: true, scale_milli, auto_scale_milli: scale_milli, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0, 1000), out(1, 20, 3840, 2000)]);
        f.grant_window_management(9);
        let to = |x, w, h| WmDeclareLayoutPayload {
            slots: vec![WmSlot { surface_id: a, rect: WmRect { x, y: 0, w, h }, layer: 4 }],
            focus: a,
            focus_cause: 0,
        };
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&to(0, 800, 600)).unwrap()), 9).unwrap();
        let comp = f.compositor_arc();
        let (tx, rx) = std::sync::mpsc::channel();
        comp.lock().unwrap().set_event_sink(tx);
        let seen = std::thread::spawn({
            let comp = comp.clone();
            move || {
                let mut seen = Vec::new();
                while let Ok(e) = rx.recv_timeout(std::time::Duration::from_millis(500)) {
                    if let crate::window::DisplayEvent::WindowResized { window_id, .. } | crate::window::DisplayEvent::WindowDpiChanged { window_id, .. } = e {
                        let c = comp.lock().unwrap();
                        let w = &c.windows[&(window_id as u16)];
                        seen.push((w.scale_milli, fresco_protocol::device_to_pt(w.size.0, w.scale_milli), fresco_protocol::device_to_pt(w.size.1, w.scale_milli)));
                    }
                }
                seen
            }
        });
        // To the 2x monitor, twice the pixels: the same 800 x 600 pt.
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&to(4000, 1600, 1200)).unwrap()), 9).unwrap();
        let seen = seen.join().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|s| *s == (2000, 800.0, 600.0)), "{seen:?}");
    }

    /// Clients ask in points (resolution-independence.md §3): a window
    /// opens at the scale of the monitor at the desktop's origin, its
    /// pop-ups at its own, and the create replies say which.
    #[test]
    fn sizes_from_clients_are_points() {
        use fresco_protocol::{PopupCreatePayload, WindowCreateReply, WmOutput, WmRect};
        let mut f = fixture();
        let out = |output, identity, x, scale_milli| WmOutput {
            output, identity, rect: WmRect { x, y: 0, w: 3840, h: 2160 },
            refresh_mhz: 60000, present: true, scale_milli, auto_scale_milli: scale_milli, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0, 1500), out(1, 20, 3840, 1000)]);
        assert_eq!(f.display_info().scale_milli, 1500);
        let p = WindowCreatePayload { width: 800, height: 600, title: "app".into(), hints: WindowHints::default(), parent_window_id: 0 };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1).unwrap();
        let r: WindowCreateReply = decode(&out[0].payload).unwrap();
        assert_eq!(r.scale_milli, 1500);
        let id = r.window_id as u16;
        assert_eq!(f.compositor_arc().lock().unwrap().windows[&id].size, (1200.0, 900.0), "800 x 600 points at 1.5");
        f.compositor_arc().lock().unwrap().set_focus_no_raise(Some(id));
        let pp = PopupCreatePayload { parent: id as u32, anchor: [10.0, 20.0, 40.0, 10.0], side: 0, align: 0, width: 200, height: 100, grab: true };
        let out = f.dispatch(&msg(control::OP_POPUP_CREATE, 0, encode(&pp).unwrap()), 1).unwrap();
        let r: WindowCreateReply = decode(&out[0].payload).unwrap();
        assert_eq!(r.scale_milli, 1500, "a pop-up takes its parent's scale");
        let c = f.compositor_arc();
        let c = c.lock().unwrap();
        let w = &c.windows[&(r.window_id as u16)];
        let p = w.popup.unwrap();
        assert_eq!((p.want, p.anchor), ((300, 150), [15.0, 30.0, 60.0, 15.0]));
    }

    #[test]
    fn mirror_requests_are_checked() {
        use fresco_protocol::{WmOutput, WmRect};
        let mut f = fixture();
        f.grant_window_management(9);
        let out = |output, identity, mirror_of| WmOutput {
            output, identity, rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 },
            refresh_mhz: 60000, present: true, scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of, width_mm: 0, height_mm: 0, flapping: false,
        };
        f.set_outputs(vec![out(0, 10, 0), out(1, 20, 10), out(2, 30, 0)]);
        let ask = |f: &mut EnvelopeFrontend, identity, of| {
            let p = WmMirrorOutputPayload { identity, of };
            f.dispatch(&msg(control::OP_WM_MIRROR_OUTPUT, 0, encode(&p).unwrap()), 9).is_ok()
        };
        assert!(ask(&mut f, 30, 10), "a plain monitor mirrors a plain one");
        assert!(ask(&mut f, 20, 0), "a mirror stops");
        assert!(!ask(&mut f, 30, 30), "not itself");
        assert!(!ask(&mut f, 30, 20), "not a mirror's mirror");
        assert!(!ask(&mut f, 10, 30), "a source can't become a mirror");
        assert!(!ask(&mut f, 99, 10), "not an unknown monitor");
        assert_eq!(f.take_mirror_requests().len(), 2);
    }

    #[test]
    fn wm_declare_layout_applies_geometry_z_and_focus() {
        use fresco_protocol::{WmSlot, WmRect};
        let mut f = fixture();
        let a = make_window(&mut f, 1, 100, 100); // a document
        let b = make_window(&mut f, 2, 100, 100); // a dialog (lower layer = on top)

        f.grant_window_management(9);
        let layout = WmDeclareLayoutPayload {
            slots: vec![
                WmSlot { surface_id: a, rect: WmRect { x: 0, y: 24, w: 1920, h: 1000 }, layer: 4 },
                WmSlot { surface_id: b, rect: WmRect { x: 720, y: 380, w: 480, h: 320 }, layer: 0 },
            ],
            focus: b,
            focus_cause: 0,
        };
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&layout).unwrap()), 9)
            .expect("declare layout");

        let comp = f.compositor_arc().lock().unwrap();
        // geometry applied.
        let wa = comp.windows.get(&(a as u16)).unwrap();
        assert_eq!((wa.pos, wa.size), ((0.0, 24.0), (1920.0, 1000.0)));
        // z-order: screen at bottom, then the higher-layer doc, then the dialog on top.
        assert_eq!(comp.z_order.first(), Some(&0u16), "screen pinned at the bottom");
        assert_eq!(comp.z_order.last(), Some(&(b as u16)), "lowest layer (dialog) on top");
        // focus on the dialog, without it being raised by a separate raise().
        assert_eq!(comp.focus, Some(b as u16));
        assert!(comp.windows.get(&(b as u16)).unwrap().focus);
        assert!(!comp.windows.get(&(a as u16)).unwrap().focus);
    }

    /// The WM's new size for a window reaches its client (EV_WINDOW_RESIZED);
    /// a layout that keeps the size says nothing. Before, the size was set
    /// silently: after a live scale change the bar went on clamping its
    /// panels' anchors to its old height.
    #[test]
    fn wm_declare_layout_tells_a_client_its_new_size() {
        use fresco_protocol::{WmSlot, WmRect};
        let mut f = fixture();
        let a = make_window(&mut f, 1, 100, 100);
        f.grant_window_management(9);
        let (tx, rx) = std::sync::mpsc::channel();
        f.compositor_arc().lock().unwrap().set_event_sink(tx);
        let layout = |h| WmDeclareLayoutPayload {
            slots: vec![WmSlot { surface_id: a, rect: WmRect { x: 0, y: 0, w: 1920, h }, layer: 1 }],
            focus: 0,
            focus_cause: 0,
        };
        let resized = |rx: &std::sync::mpsc::Receiver<crate::window::DisplayEvent>| {
            rx.try_iter()
                .filter_map(|e| match e {
                    crate::window::DisplayEvent::WindowResized { window_id, width, height, .. } => Some((window_id, width, height)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&layout(57)).unwrap()), 9).unwrap();
        assert_eq!(resized(&rx), vec![(a, 1920, 57)]);
        f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&layout(57)).unwrap()), 9).unwrap();
        assert_eq!(resized(&rx), vec![], "the same size again is not news");
    }

    #[test]
    fn wm_declare_layout_is_gated() {
        use fresco_protocol::{WmSlot, WmRect};
        let mut f = fixture();
        let a = make_window(&mut f, 1, 100, 100);
        let layout = WmDeclareLayoutPayload {
            slots: vec![WmSlot { surface_id: a, rect: WmRect { x: 0, y: 0, w: 10, h: 10 }, layer: 4 }],
            focus: a,
            focus_cause: 0,
        };
        // client 1 (not the shell) cannot declare a layout.
        let r = f.dispatch(&msg(control::OP_WM_DECLARE_LAYOUT, 0, encode(&layout).unwrap()), 1);
        assert!(matches!(r, Err(DispatchError::Forbidden)));
    }

    #[test]
    fn wm_set_rendering_records_the_decision() {
        let mut f = fixture();
        let a = make_window(&mut f, 1, 100, 100);
        f.grant_window_management(9);

        // default: rendering.
        assert!(f.compositor_arc().lock().unwrap().windows.get(&(a as u16)).unwrap().rendering);

        let p = WmSetRenderingPayload { surface_id: a, rendering: false };
        f.dispatch(&msg(control::OP_WM_SET_RENDERING, 0, encode(&p).unwrap()), 9)
            .expect("set rendering");
        assert!(!f.compositor_arc().lock().unwrap().windows.get(&(a as u16)).unwrap().rendering,
            "the WM gated the fully-occluded surface");

        // ungranted client is refused.
        let r = f.dispatch(&msg(control::OP_WM_SET_RENDERING, 0, encode(&p).unwrap()), 1);
        assert!(matches!(r, Err(DispatchError::Forbidden)));
    }

    // ── F0 end-to-end: the REAL forum_wm daemon loop vs the REAL handlers ──────
    //
    // The forum-wm binary talks to frescod over a socket via fresco-client; here we
    // splice the same `forum_wm::daemon::Wm::reconcile` loop directly onto the
    // frontend's dispatch (the shell client), so the policy crate and the server
    // handlers are exercised together without a VM or socket. Only the wire
    // transport + the uid gate are left for the in-VM run.

    use forum_wm::daemon::{FrescoConn, Wm};
    use forum_wm::Screen;

    struct FrontendConn<'a> {
        fe: &'a mut EnvelopeFrontend,
        shell: u8,
    }
    impl FrontendConn<'_> {
        fn dispatch(&mut self, op: u16, payload: Vec<u8>) -> std::io::Result<Vec<Outbound>> {
            self.fe.dispatch(&msg(op, 0, payload), self.shell)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("{e:?}")))
        }
    }
    impl FrescoConn for FrontendConn<'_> {
        fn enumerate(&mut self) -> std::io::Result<Vec<WmSurfaceInfo>> {
            let out = self.dispatch(control::OP_WM_ENUMERATE, Vec::new())?;
            let reply: WmEnumerateReply = decode(&out[0].payload).unwrap();
            Ok(reply.surfaces)
        }
        fn declare_layout(&mut self, layout: &WmDeclareLayoutPayload) -> std::io::Result<()> {
            self.dispatch(control::OP_WM_DECLARE_LAYOUT, encode(layout).unwrap())?;
            Ok(())
        }
        fn set_rendering(&mut self, decisions: &[WmSetRenderingPayload]) -> std::io::Result<()> {
            for d in decisions {
                self.dispatch(control::OP_WM_SET_RENDERING, encode(d).unwrap())?;
            }
            Ok(())
        }
        fn display_modes(&mut self) -> std::io::Result<WmDisplayModesReply> {
            let out = self.dispatch(control::OP_WM_DISPLAY_MODES, Vec::new())?;
            Ok(decode(&out[0].payload).unwrap())
        }
        fn set_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32) -> std::io::Result<()> {
            let p = WmSetDisplayModePayload { width, height, refresh_mhz };
            self.dispatch(control::OP_WM_SET_DISPLAY_MODE, encode(&p).unwrap()).map(|_| ())
        }
        fn outputs(&mut self) -> std::io::Result<Vec<WmOutput>> {
            let out = self.dispatch(control::OP_WM_OUTPUTS, Vec::new())?;
            Ok(decode::<WmOutputsReply>(&out[0].payload).unwrap().outputs)
        }
        fn arrange_outputs(&mut self, placements: Vec<WmOutputPlacement>) -> std::io::Result<()> {
            let p = WmArrangeOutputsPayload { placements };
            self.dispatch(control::OP_WM_ARRANGE_OUTPUTS, encode(&p).unwrap()).map(|_| ())
        }
        fn set_output_ui_size(&mut self, identity: u64, ui_size_milli: u32) -> std::io::Result<()> {
            let p = WmSetOutputUiSizePayload { identity, ui_size_milli };
            self.dispatch(control::OP_WM_SET_OUTPUT_UI_SIZE, encode(&p).unwrap()).map(|_| ())
        }
        fn mirror_output(&mut self, identity: u64, of: u64) -> std::io::Result<()> {
            let p = WmMirrorOutputPayload { identity, of };
            self.dispatch(control::OP_WM_MIRROR_OUTPUT, encode(&p).unwrap()).map(|_| ())
        }
        fn set_appearance(&mut self, a: fresco_protocol::AppearancePayload) -> std::io::Result<()> {
            self.dispatch(control::OP_WM_SET_APPEARANCE, encode(&a).unwrap()).map(|_| ())
        }
        fn appearance(&mut self) -> std::io::Result<fresco_protocol::AppearancePayload> {
            let out = self.dispatch(control::OP_APPEARANCE, Vec::new())?;
            Ok(decode(&out[0].payload).unwrap())
        }
        fn span_group(&mut self, p: fresco_protocol::WmSpanGroupPayload) -> std::io::Result<WmRect> {
            let out = self.dispatch(control::OP_WM_SPAN_GROUP, encode(&p).unwrap())?;
            Ok(decode::<fresco_protocol::WmSpanGroupReply>(&out[0].payload).unwrap().rect)
        }
        // Pads are frescod's (its socket layer answers these), not the
        // frontend's.
        fn pads(&mut self) -> std::io::Result<Vec<fresco_protocol::WmPad>> {
            Ok(Vec::new())
        }
        fn pad_release(&mut self, _: u32) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn f0_forum_wm_reconcile_against_frescod() {
        let mut f = fixture();
        // two apps create surfaces; the shell (client 9) holds the cap.
        let a = make_window(&mut f, 1, 400, 300);
        let b = make_window(&mut f, 2, 400, 300);
        f.grant_window_management(9);

        // run the REAL forum-wm daemon loop against the REAL handlers.
        let wm = Wm::new(Screen {
            rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 },
            bar_h: 24, dock_h: 48, scale_milli: 1000,
        });
        {
            let mut conn = FrontendConn { fe: &mut f, shell: 9 };
            let layout = wm.reconcile(&mut conn).expect("reconcile");
            assert_eq!(layout.slots.len(), 2, "both surfaces placed");
        }

        // the compositor now reflects the WM's declared layout.
        let comp = f.compositor_arc().lock().unwrap();
        // both app windows were repositioned to fill the work area (below the bar).
        for id in [a, b] {
            let w = comp.windows.get(&(id as u16)).unwrap();
            assert_eq!(w.pos.1, 24.0, "placed below the 24px bar");
            assert_eq!(w.size, (1920.0, 1008.0), "document fills the work area (1080-24-48)");
        }
        // a focus was chosen; the screen (window 0) stays at the bottom of z-order.
        assert!(comp.focus.is_some(), "the WM picked a focus");
        assert_eq!(comp.z_order.first(), Some(&0u16), "screen pinned at the bottom");
        // two identical full-area documents → the lower is fully occluded → gated.
        let gated = [a, b].iter()
            .filter(|&&id| !comp.windows.get(&(id as u16)).unwrap().rendering)
            .count();
        assert_eq!(gated, 1, "one of two stacked documents is occluded → render-gated");
    }

    #[test]
    fn window_create_honors_initial_position() {
        let mut f = fixture();
        let p = WindowCreatePayload {
            width: 480, height: 480, title: "clock".into(),
            hints: WindowHints {
                initial_position: Some((380, 80)),
                ..Default::default()
            },
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1)
            .expect("window create");
        let new_id: u32 = decode(&out[0].payload).unwrap();

        /* Compositor's window.pos should reflect the hint. */
        let comp = f.compositor_arc().lock().unwrap();
        let win = comp.windows.get(&(new_id as u16)).expect("window exists");
        assert_eq!(win.pos, (380.0, 80.0));
    }

    /// The minimum size an app gives (points, at create and later) reaches
    /// the WM in points whatever the window's scale (the WM converts at the
    /// monitor it lays it out on), capped, and only the window's owner may
    /// set it (resolution-independence.md §6.3, §7).
    #[test]
    fn the_min_size_reaches_the_wm_in_points() {
        let mut f = fixture();
        let p = WindowCreatePayload {
            width: 400, height: 300, title: "".into(),
            hints: WindowHints { min_size: Some((200, 100)), ..Default::default() },
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1).expect("create");
        let id: u32 = decode(&out[0].payload).unwrap();
        f.compositor_arc().lock().unwrap().windows.get_mut(&(id as u16)).unwrap().scale_milli = 1500;
        f.grant_window_management(1);
        let min = |f: &mut EnvelopeFrontend| {
            let out = f.dispatch(&msg(control::OP_WM_ENUMERATE, 0, Vec::new()), 1).expect("enumerate");
            let r: WmEnumerateReply = decode(&out[0].payload).unwrap();
            r.surfaces.iter().find(|s| s.surface_id == id).unwrap().min_size
        };
        assert_eq!(min(&mut f), (200, 100));
        let set = |min| WindowSetHintsPayload { window_id: id, hints: WindowHints { min_size: min, ..Default::default() } };
        f.dispatch(&msg(control::OP_WINDOW_SET_HINTS, 0, encode(&set(Some((320, 9999)))).unwrap()), 1).expect("set");
        assert_eq!(min(&mut f), (320, 8192), "capped at MAX_MIN_SIZE_PT");
        f.dispatch(&msg(control::OP_WINDOW_SET_HINTS, 0, encode(&set(None)).unwrap()), 1).expect("set");
        assert_eq!(min(&mut f), (320, 8192), "None leaves it");
        assert!(f.dispatch(&msg(control::OP_WINDOW_SET_HINTS, 0, encode(&set(Some((0, 0)))).unwrap()), 2).is_err(), "not the owner");
        f.dispatch(&msg(control::OP_WINDOW_SET_HINTS, 0, encode(&set(Some((0, 0)))).unwrap()), 1).expect("set");
        assert_eq!(min(&mut f), (0, 0), "cleared");
    }

    #[test]
    fn window_create_default_position_is_origin() {
        let mut f = fixture();
        let p = WindowCreatePayload {
            width: 100, height: 100, title: "".into(),
            hints: WindowHints::default(), /* no initial_position */
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&p).unwrap()), 1)
            .expect("create");
        let new_id: u32 = decode(&out[0].payload).unwrap();
        let comp = f.compositor_arc().lock().unwrap();
        let win = comp.windows.get(&(new_id as u16)).expect("window exists");
        assert_eq!(win.pos, (0.0, 0.0));
    }

    #[test]
    fn unknown_op_returns_unknown_op_error() {
        let mut f = fixture();
        let m = msg(/*op=*/ 0xDEAD, 0, Vec::new());
        let r = f.dispatch(&m, 1);
        match r {
            Err(DispatchError::UnknownOp(0xDEAD)) => {}
            other => panic!("expected UnknownOp(0xDEAD), got {other:?}"),
        }
    }

    #[test]
    fn unowned_window_op_rejected() {
        let mut f = fixture();
        /* Client 1 creates a window. */
        let create = WindowCreatePayload {
            width: 100, height: 100, title: "".into(),
            hints: WindowHints::default(),
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&create).unwrap()), 1)
            .expect("create");
        let new_id: u32 = decode(&out[0].payload).unwrap();

        /* Client 2 tries to set title — must fail. */
        let st = WindowSetTitlePayload { window_id: new_id, title: "hijack".into() };
        let r = f.dispatch(&msg(control::OP_WINDOW_SET_TITLE, 0, encode(&st).unwrap()), 2);
        match r {
            Err(DispatchError::NotOwner) => {}
            other => panic!("expected NotOwner, got {other:?}"),
        }
    }

    #[test]
    fn mesh_and_view_ops_enforce_bounds_before_accepting() {
        use fresco_protocol::mesh::{MeshParams, MeshViewParams, MAX_MESH_VIEW_WIRE, MAX_MESH_WIRE, MAX_VIEWS};
        let mut f = fixture();
        let create = WindowCreatePayload {
            width: 192, height: 128, title: "".into(),
            hints: WindowHints::default(),
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&create).unwrap()), 1).expect("create");
        let win: u16 = decode::<u32>(&out[0].payload).unwrap() as u16;

        // Oversized mesh params declared on wire (even if truncated or padded).
        let bad_mesh = encode(&SceneNodeSetPayload {
            node_id: 1,
            op_id: scene_ops::ATRIUM_CORE_MESH,
            params: vec![0u8; MAX_MESH_WIRE + 1],
        }).unwrap();
        assert!(matches!(f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, bad_mesh), 1), Err(DispatchError::BadPayload)));

        // Oversized mesh view params declared on wire.
        let bad_view = encode(&SceneNodeSetPayload {
            node_id: 2,
            op_id: scene_ops::ATRIUM_CORE_MESH_VIEW,
            params: vec![0u8; MAX_MESH_VIEW_WIRE + 1],
        }).unwrap();
        assert!(matches!(f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, bad_view), 1), Err(DispatchError::BadPayload)));

        // Valid mesh + view with trailing byte in SceneNodeSetPayload must be rejected.
        let valid_mesh = MeshParams {
            positions: vec![[0., 0., 1.], [1., 0., 1.], [0., 1., 1.]],
            triangles: vec![[0, 1, 2]],
        };
        let mut with_trailing = encode(&SceneNodeSetPayload {
            node_id: 1,
            op_id: scene_ops::ATRIUM_CORE_MESH,
            params: encode(&valid_mesh).unwrap(),
        }).unwrap();
        with_trailing.push(0xAA);
        assert!(matches!(f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, with_trailing), 1), Err(DispatchError::BadPayload)));
        assert!(f.window_state(u32::from(win)).map_or(true, |s| s.mesh_nodes.is_empty()));

        // Valid mesh accepted; up to MAX_VIEWS views accepted; MAX_VIEWS + 1 refused.
        f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, encode(&SceneNodeSetPayload {
            node_id: 1,
            op_id: scene_ops::ATRIUM_CORE_MESH,
            params: encode(&valid_mesh).unwrap(),
        }).unwrap()), 1).unwrap();
        let view = MeshViewParams {
            mesh: 1,
            clip_from_mesh: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]],
            viewport: [0., 0., 192., 128.],
            color: [1., 0., 0., 1.],
        };
        for id in 10..10 + MAX_VIEWS as u32 {
            f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, encode(&SceneNodeSetPayload {
                node_id: id,
                op_id: scene_ops::ATRIUM_CORE_MESH_VIEW,
                params: encode(&view).unwrap(),
            }).unwrap()), 1).unwrap();
        }
        assert!(matches!(f.dispatch(&msg(control::OP_SCENE_NODE_SET, win, encode(&SceneNodeSetPayload {
            node_id: 999,
            op_id: scene_ops::ATRIUM_CORE_MESH_VIEW,
            params: encode(&view).unwrap(),
        }).unwrap()), 1), Err(DispatchError::BadPayload)));
    }

    #[test]
    fn coalesced_slot_set_region_clear_emits_zero_uploads_and_drops_cas_blob() {
        let mut f = fixture();
        let desc = TextureDesc { width: 8, height: 8, format: TextureFormat::Rgba8UnormSrgb };
        let pixels = vec![0xA5u8; 8 * 8 * 4];
        let hash = f.cas.lock().unwrap().store(&pixels);
        // Advance CAS generation past arrival so keep_bound_and_recent drops
        // any blob not retained by `slot_table` or pending `sets`.
        f.take_pending_uploads();
        assert!(f.cas.lock().unwrap().exists(&hash));

        let set = SlotSetPayload { slot_id: 41, hash, kind: SlotKind::Texture(desc) };
        let reg = SlotUpdateRegionPayload {
            slot_id: 41, dst_x: 0, dst_y: 0, width: 2, height: 2,
            bytes: vec![0x5Au8; 2 * 2 * 4],
        };
        let clr = SlotClearPayload { slot_id: 41 };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set).unwrap()), 1).unwrap();
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&reg).unwrap()), 1).unwrap();
        f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&clr).unwrap()), 1).unwrap();

        let (uploads, clears) = f.take_pending_uploads();
        assert!(
            uploads.is_empty(),
            "cleared slot must not emit Texture or TextureRegion uploads; got {}",
            uploads.len()
        );
        assert_eq!(clears, vec![41]);
        assert!(!f.cas.lock().unwrap().exists(&hash), "cleared blob must not be kept in CAS");
        assert_eq!(f.client_use(1).texture_bytes, 0);

        // Repeat coalesced SET + CLEAR past the 96 MiB texture budget (28 x 4 MiB = 112 MiB).
        let big_desc = TextureDesc { width: 1024, height: 1024, format: TextureFormat::Rgba8UnormSrgb };
        let mut big = vec![0u8; 1024 * 1024 * 4];
        for i in 0..28u32 {
            big[0] = i as u8;
            let h = f.cas.lock().unwrap().store(&big);
            let slot_id = 200 + i;
            let s = SlotSetPayload { slot_id, hash: h, kind: SlotKind::Texture(big_desc) };
            f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&s).unwrap()), 1).unwrap();
            f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id }).unwrap()), 1).unwrap();
            let (u, c) = f.take_pending_uploads();
            assert!(u.is_empty(), "iteration {i}: cleared 4 MiB slot leaked upload");
            assert_eq!(c, vec![slot_id]);
            assert_eq!(f.client_use(1).texture_bytes, 0);
        }
    }

    #[test]
    fn coalesced_slot_clear_then_set_keeps_replacement_upload() {
        let mut f = fixture();
        let desc = TextureDesc { width: 4, height: 4, format: TextureFormat::Rgba8UnormSrgb };
        let old_px = vec![0x11u8; 4 * 4 * 4];
        let new_px = vec![0xEEu8; 4 * 4 * 4];
        let h_old = f.cas.lock().unwrap().store(&old_px);
        let h_new = f.cas.lock().unwrap().store(&new_px);

        let set_old = SlotSetPayload { slot_id: 50, hash: h_old, kind: SlotKind::Texture(desc) };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set_old).unwrap()), 1).unwrap();
        let _ = f.take_pending_uploads();

        // Coalesced CLEAR + SET in the same frame before drain.
        f.dispatch(&msg(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id: 50 }).unwrap()), 1).unwrap();
        let set_new = SlotSetPayload { slot_id: 50, hash: h_new, kind: SlotKind::Texture(desc) };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set_new).unwrap()), 1).unwrap();

        let (uploads, clears) = f.take_pending_uploads();
        assert_eq!(clears, vec![50]);
        assert_eq!(uploads.len(), 1);
        match &uploads[0] {
            UploadRequest::Texture { slot_id, bytes, width, height, .. } => {
                assert_eq!((*slot_id, *width, *height), (50, 4, 4));
                assert_eq!(bytes, &new_px);
            }
            _ => panic!("expected replacement Texture upload"),
        }
    }

    #[test]
    fn coalesced_slot_rebind_purges_superseded_set_and_region_uploads() {
        let mut f = fixture();
        let desc = TextureDesc { width: 4, height: 4, format: TextureFormat::Rgba8UnormSrgb };
        let px1 = vec![0x22u8; 4 * 4 * 4];
        let px2 = vec![0x77u8; 4 * 4 * 4];
        let h1 = f.cas.lock().unwrap().store(&px1);
        // Advance generation so superseded h1 is immediately eligible for GC.
        f.take_pending_uploads();
        let h2 = f.cas.lock().unwrap().store(&px2);

        let set1 = SlotSetPayload { slot_id: 60, hash: h1, kind: SlotKind::Texture(desc) };
        let reg = SlotUpdateRegionPayload {
            slot_id: 60, dst_x: 0, dst_y: 0, width: 2, height: 2,
            bytes: vec![0x99u8; 2 * 2 * 4],
        };
        let set2 = SlotSetPayload { slot_id: 60, hash: h2, kind: SlotKind::Texture(desc) };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set1).unwrap()), 1).unwrap();
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&reg).unwrap()), 1).unwrap();
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set2).unwrap()), 1).unwrap();

        let (uploads, clears) = f.take_pending_uploads();
        assert!(clears.is_empty());
        assert_eq!(uploads.len(), 1, "superseded SET and region upload must be purged");
        match &uploads[0] {
            UploadRequest::Texture { slot_id, bytes, .. } => {
                assert_eq!(*slot_id, 60);
                assert_eq!(bytes, &px2);
            }
            _ => panic!("expected single replacement Texture upload"),
        }
        assert!(!f.cas.lock().unwrap().exists(&h1), "superseded blob1 must not stay bound in CAS");
    }

    #[test]
    fn disconnect_and_window_destroy_purge_pending_slot_uploads() {
        let mut f = fixture();
        let desc = TextureDesc { width: 4, height: 4, format: TextureFormat::Rgba8UnormSrgb };
        let px = vec![0x33u8; 4 * 4 * 4];
        let h = f.cas.lock().unwrap().store(&px);

        // Path 1: window 0 SET + UPDATE_REGION + client disconnect (`forget_client_writes`).
        let set1 = SlotSetPayload { slot_id: 71, hash: h, kind: SlotKind::Texture(desc) };
        let reg1 = SlotUpdateRegionPayload {
            slot_id: 71, dst_x: 0, dst_y: 0, width: 1, height: 1,
            bytes: vec![0x44u8; 4],
        };
        f.dispatch(&msg(control::OP_SLOT_SET, 0, encode(&set1).unwrap()), 1).unwrap();
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, 0, encode(&reg1).unwrap()), 1).unwrap();
        f.forget_client_writes(1);

        let (uploads, clears) = f.take_pending_uploads();
        assert!(uploads.is_empty(), "disconnected client's pending uploads must be purged");
        assert_eq!(clears, vec![71]);

        // Path 2: owned window SET + UPDATE_REGION + OP_WINDOW_DESTROY before drain.
        let create = WindowCreatePayload {
            width: 64, height: 64, title: "".into(),
            hints: WindowHints::default(),
            parent_window_id: 0,
        };
        let out = f.dispatch(&msg(control::OP_WINDOW_CREATE, 0, encode(&create).unwrap()), 2).unwrap();
        let win_id = decode::<u32>(&out[0].payload).unwrap();
        let set2 = SlotSetPayload { slot_id: 72, hash: h, kind: SlotKind::Texture(desc) };
        let reg2 = SlotUpdateRegionPayload {
            slot_id: 72, dst_x: 0, dst_y: 0, width: 1, height: 1,
            bytes: vec![0x55u8; 4],
        };
        f.dispatch(&msg(control::OP_SLOT_SET, win_id as u16, encode(&set2).unwrap()), 2).unwrap();
        f.dispatch(&msg(control::OP_SLOT_UPDATE_REGION, win_id as u16, encode(&reg2).unwrap()), 2).unwrap();
        f.dispatch(&msg(control::OP_WINDOW_DESTROY, 0, encode(&WindowDestroyPayload { window_id: win_id }).unwrap()), 2).unwrap();

        let (uploads2, clears2) = f.take_pending_uploads();
        assert!(uploads2.is_empty(), "destroyed window's pending uploads must be purged");
        assert_eq!(clears2, vec![72]);
    }
}

/// A refused pop-up request as a dispatch error.
/// `EV_BUDGET_REFUSED` to the dispatching client.
pub fn budget_event(window: u32, resource: u8, id: u32, used: u64, limit: u64) -> Vec<Outbound> {
    let ev = fresco_protocol::BudgetRefusedEvent { window_id: window, resource, id, used, limit };
    match encode(&ev) {
        Ok(payload) => vec![Outbound { op: control::EV_BUDGET_REFUSED, flags: flag::ASYNC_EVENT, payload, fds: Vec::new() }],
        Err(_) => Vec::new(),
    }
}

fn popup_refused(e: crate::window::PopupRefused) -> DispatchError {
    use crate::window::PopupRefused as R;
    match e {
        R::UnknownWindow => DispatchError::UnknownWindow,
        R::NotActive => DispatchError::Forbidden,
        R::Invalid => DispatchError::BadPayload,
    }
}
