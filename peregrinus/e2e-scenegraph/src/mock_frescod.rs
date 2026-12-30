//! Independent opaque-box mock `frescod` server over `UnixStream::pair()` +
//! `aqueduct::Connection`.
//!
//! Dispatches strictly on `(msg.opcode_class == CLASS_DISPLAY, msg.op)` — NEVER
//! on `msg.kind` — because `fresco_client::Connection::send_routable` places
//! the raw `default_window: u16` into envelope `flags`.

use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn, MAX_PAYLOAD};
use fresco_client::Connection as FrescoConn;
use fresco_protocol::{
    control, decode, encode, scene_ops, AppearancePayload, FillParams, FillTransformParams,
    FontClosePayload, FontOpenPayload, FontOpenResponse, GlyphRunParams, GroupParams,
    InputKeyEvent, InputPointerButtonEvent, InputPointerMotionEvent, PlaceParams,
    PopupCreatePayload, PopupDismissedEvent, PopupPlacePayload, PopupPlacedEvent, RectParams,
    SceneNodeClearPayload, SceneNodeSetPayload, SlotClearPayload, SlotKind, SlotSetPayload,
    SlotSetShmPayload, SlotUpdateRegionPayload, TextMeasurePayload, TextMeasureResponse,
    TextRunInstallPayload, TextureDesc, TextureFormat, TextureParams, TexturePerspParams,
    TextureXfParams, WindowCloseRequestedEvent, WindowCreatePayload, WindowCreateReply,
    WindowDestroyPayload, WindowFocusChangedEvent, WindowPresentDamagePayload,
    WindowPresentPayload, WindowResizedEvent, WindowSetTitlePayload, APPEARANCE_LIGHT,
};

/// Upper bound on recorded ops to keep memory bounded even under quota tests.
pub const MAX_RECORDED_OPS: usize = 131_072;

/// Upper bound on live tracked `(window_id, slot_id)` entries.
pub const MAX_TRACKED_SLOTS: usize = 4096;

/// Tracked live texture slot state per `(target_window_id, slot_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSlotInfo {
    pub slot_id: u32,
    pub hash: [u8; 32],
    pub desc: TextureDesc,
    /// Byte length of the CAS blob verified in `aqueduct::Connection` cache at bind time, if present.
    pub blob_len: Option<usize>,
    /// Number of `OP_SLOT_UPDATE_REGION` patches applied since the last `OP_SLOT_SET`.
    pub update_count: usize,
}

/// Deterministic font metrics returned by `OP_FONT_OPEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontMetrics {
    pub units_per_em: u32,
    pub ascent_units: i32,
    pub descent_units: i32,
    pub mono_advance_units: i32,
}

impl FontMetrics {
    pub const SANS: Self = Self {
        units_per_em: 1000,
        ascent_units: 780,
        descent_units: -220,
        mono_advance_units: 0,
    };
    pub const MONO: Self = Self {
        units_per_em: 1000,
        ascent_units: 780,
        descent_units: -220,
        mono_advance_units: 600,
    };
    pub const ICONS: Self = Self {
        units_per_em: 1000,
        ascent_units: 850,
        descent_units: -150,
        mono_advance_units: 1000,
    };
}

/// Configuration for [`MockFrescod`].
#[derive(Debug, Clone)]
pub struct MockFrescodConfig {
    /// Device pixels per point in thousandths (`1000` = 1x, `2000` = 2x HiDPI).
    pub scale_milli: u32,
    /// Initial system appearance returned by `OP_APPEARANCE`.
    pub initial_appearance: AppearancePayload,
    /// First window/popup ID handed out by `OP_WINDOW_CREATE`/`OP_POPUP_CREATE`.
    pub first_window_id: u32,
    /// Known fonts map. Names starting with `"test-font-"` are also accepted
    /// with deterministic metrics so 64-font cap tests work without boilerplate.
    pub fonts: HashMap<String, FontMetrics>,
}

impl Default for MockFrescodConfig {
    fn default() -> Self {
        let mut fonts = HashMap::new();
        fonts.insert("system-sans".to_string(), FontMetrics::SANS);
        fonts.insert("system-mono".to_string(), FontMetrics::MONO);
        fonts.insert("system-icons".to_string(), FontMetrics::ICONS);
        Self {
            scale_milli: 1000,
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_LIGHT,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            first_window_id: 10,
            fonts,
        }
    }
}

/// Decoded client → mock `frescod` operation.
#[derive(Debug, Clone)]
pub enum DecodedFrescoOp {
    WindowCreate {
        req: WindowCreatePayload,
        assigned_id: u32,
    },
    WindowDestroy(WindowDestroyPayload),
    WindowSetTitle(WindowSetTitlePayload),
    WindowPresent(WindowPresentPayload),
    WindowPresentDamage(WindowPresentDamagePayload),
    PopupCreate {
        req: PopupCreatePayload,
        assigned_id: u32,
    },
    PopupPlace(PopupPlacePayload),
    AppearanceQuery,
    FontOpen {
        req: FontOpenPayload,
        assigned_id: u32,
    },
    FontClose(FontClosePayload),
    TextMeasure(TextMeasurePayload),
    TextRunInstall(TextRunInstallPayload),
    SceneFrameBegin,
    SceneFrameEnd,
    SceneNodeRect {
        node_id: u32,
        params: RectParams,
    },
    SceneNodeGroup {
        node_id: u32,
        params: GroupParams,
    },
    SceneNodePlace {
        node_id: u32,
        params: PlaceParams,
    },
    SceneNodeFill {
        node_id: u32,
        params: FillParams,
    },
    SceneNodeFillTransform {
        node_id: u32,
        params: FillTransformParams,
    },
    SceneNodeTexture {
        node_id: u32,
        params: TextureParams,
    },
    SceneNodeTextureXf {
        node_id: u32,
        params: TextureXfParams,
    },
    SceneNodeTexturePersp {
        node_id: u32,
        params: TexturePerspParams,
    },
    SceneNodeGlyphRun {
        node_id: u32,
        params: GlyphRunParams,
    },
    SceneNodeOther {
        node_id: u32,
        op_id: u32,
        params: Vec<u8>,
    },
    SceneNodeClear(SceneNodeClearPayload),
    SlotSet(SlotSetPayload),
    SlotClear(SlotClearPayload),
    SlotUpdateRegion(SlotUpdateRegionPayload),
    SlotSetShm(SlotSetShmPayload),
    Other(u16),
}

/// One recorded operation received by [`MockFrescod`].
#[derive(Debug, Clone)]
pub struct RecordedFrescoOp {
    pub op: u16,
    /// Routed target window from Aqueduct envelope `flags as u32`.
    pub target_window_id: u32,
    pub payload: Vec<u8>,
    pub decoded: DecodedFrescoOp,
}

enum ServerCmd {
    Event { op: u16, payload: Vec<u8> },
    SetAppearance(AppearancePayload),
}

/// Running mock `frescod` server paired with a `fresco_client::Connection`.
pub struct MockFrescod {
    recorded: Arc<Mutex<Vec<RecordedFrescoOp>>>,
    slots: Arc<Mutex<HashMap<(u32, u32), BoundSlotInfo>>>,
    cmd_tx: mpsc::Sender<ServerCmd>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockFrescod {
    /// Spawn a mock `frescod` server and return `(server_handle, fresco_client::Connection)`.
    pub fn spawn(config: MockFrescodConfig) -> io::Result<(Self, FrescoConn)> {
        let (client_s, server_s) = UnixStream::pair()?;
        client_s.set_read_timeout(Some(Duration::from_secs(5)))?;
        client_s.set_write_timeout(Some(Duration::from_secs(5)))?;
        // Short server read timeout so injected async events flush immediately even when idle.
        server_s.set_read_timeout(Some(Duration::from_millis(10)))?;
        server_s.set_write_timeout(Some(Duration::from_secs(5)))?;

        let client = FrescoConn::wrap(client_s)?;
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let slots = Arc::new(Mutex::new(HashMap::new()));
        let slots_bg = Arc::clone(&slots);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ServerCmd>();

        let handle = thread::Builder::new()
            .name("mock-frescod".to_string())
            .spawn(move || {
                run_server(server_s, config, recorded_bg, slots_bg, cmd_rx, shutdown_bg);
            })?;

        Ok((
            Self {
                recorded,
                slots,
                cmd_tx,
                shutdown,
                handle: Some(handle),
            },
            client,
        ))
    }

    /// Snapshot all recorded operations so far.
    pub fn snapshot_ops(&self) -> Vec<RecordedFrescoOp> {
        self.recorded
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Clear recorded operations (helpful between frames/phases).
    /// Does not clear live tracked `slots`, since bound slots persist across frames.
    pub fn clear_ops(&self) {
        if let Ok(mut g) = self.recorded.lock() {
            g.clear();
        }
    }

    /// Query live tracked metadata for `(window_id, slot_id)`, if currently bound.
    pub fn bound_slot(&self, window_id: u32, slot_id: u32) -> Option<BoundSlotInfo> {
        self.slots
            .lock()
            .ok()
            .and_then(|g| g.get(&(window_id, slot_id)).cloned())
    }

    /// Return all currently bound slots for `window_id` sorted by `slot_id`.
    pub fn bound_slots_for_window(&self, window_id: u32) -> Vec<BoundSlotInfo> {
        let mut out: Vec<BoundSlotInfo> = self
            .slots
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|(&(wid, _), info)| {
                        if wid == window_id {
                            Some(info.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|info| info.slot_id);
        out
    }

    /// Bounded wait until at least `min_ops` operations are recorded or timeout expires.
    pub fn wait_for_ops(&self, min_ops: usize, timeout: Duration) -> Vec<RecordedFrescoOp> {
        self.wait_until(timeout, |ops| ops.len() >= min_ops)
    }

    /// Bounded wait until `predicate` holds on the recorded operations or `timeout` expires.
    pub fn wait_until<F>(&self, timeout: Duration, predicate: F) -> Vec<RecordedFrescoOp>
    where
        F: Fn(&[RecordedFrescoOp]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let ops = self.snapshot_ops();
            if predicate(&ops) || Instant::now() >= deadline {
                return ops;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Bounded wait until at least `min_frame_ends` `OP_SCENE_FRAME_END` ops have been recorded.
    pub fn wait_for_frame_end(
        &self,
        min_frame_ends: usize,
        timeout: Duration,
    ) -> Vec<RecordedFrescoOp> {
        self.wait_until(timeout, |ops| {
            ops.iter()
                .filter(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
                .count()
                >= min_frame_ends
        })
    }

    /// Inject `EV_APPEARANCE_CHANGED` and update the server's current appearance.
    pub fn inject_appearance(&self, payload: AppearancePayload) {
        let _ = self.cmd_tx.send(ServerCmd::SetAppearance(payload));
        if let Ok(bytes) = encode(&payload) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_APPEARANCE_CHANGED,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_POPUP_PLACED`.
    pub fn inject_popup_placed(&self, ev: PopupPlacedEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_POPUP_PLACED,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_POPUP_DISMISSED`.
    pub fn inject_popup_dismissed(&self, ev: PopupDismissedEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_POPUP_DISMISSED,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_WINDOW_FOCUS_CHANGED`.
    pub fn inject_focus_changed(&self, ev: WindowFocusChangedEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_WINDOW_FOCUS_CHANGED,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_WINDOW_RESIZED`.
    pub fn inject_resized(&self, ev: WindowResizedEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_WINDOW_RESIZED,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_INPUT_KEY`.
    pub fn inject_key(&self, ev: InputKeyEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_INPUT_KEY,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_INPUT_POINTER_BUTTON`.
    pub fn inject_pointer_button(&self, ev: InputPointerButtonEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_INPUT_POINTER_BUTTON,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_INPUT_POINTER_MOTION`.
    pub fn inject_pointer_motion(&self, ev: InputPointerMotionEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_INPUT_POINTER_MOTION,
                payload: bytes,
            });
        }
    }

    /// Inject `EV_WINDOW_CLOSE_REQUESTED`.
    pub fn inject_close_requested(&self, ev: WindowCloseRequestedEvent) {
        if let Ok(bytes) = encode(&ev) {
            let _ = self.cmd_tx.send(ServerCmd::Event {
                op: control::EV_WINDOW_CLOSE_REQUESTED,
                payload: bytes,
            });
        }
    }
}

impl Drop for MockFrescod {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Filter recorded `OP_SLOT_SET` operations, optionally matching a specific [`TextureFormat`].
pub fn find_slot_sets(
    ops: &[RecordedFrescoOp],
    format: Option<TextureFormat>,
) -> Vec<(u32, SlotSetPayload)> {
    ops.iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(p) => match format {
                None => Some((o.target_window_id, p.clone())),
                Some(want) => match &p.kind {
                    SlotKind::Texture(desc) if desc.format == want => {
                        Some((o.target_window_id, p.clone()))
                    }
                    _ => None,
                },
            },
            _ => None,
        })
        .collect()
}

/// Filter recorded `OP_SLOT_UPDATE_REGION` operations, optionally matching `slot_id`.
pub fn find_slot_updates(
    ops: &[RecordedFrescoOp],
    slot_id: Option<u32>,
) -> Vec<(u32, SlotUpdateRegionPayload)> {
    ops.iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotUpdateRegion(p)
                if slot_id.is_none() || slot_id == Some(p.slot_id) =>
            {
                Some((o.target_window_id, p.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Collect recorded `ATRIUM_TEXT_GLYPH_RUN` operations as `(target_window_id, node_id, params)`.
pub fn find_glyph_runs(ops: &[RecordedFrescoOp]) -> Vec<(u32, u32, GlyphRunParams)> {
    ops.iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGlyphRun { node_id, params } => {
                Some((o.target_window_id, *node_id, params.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Collect recorded `ATRIUM_CORE_TEXTURE_PERSP` operations as `(target_window_id, node_id, params)`.
pub fn find_texture_persps(ops: &[RecordedFrescoOp]) -> Vec<(u32, u32, TexturePerspParams)> {
    ops.iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeTexturePersp { node_id, params } => {
                Some((o.target_window_id, *node_id, *params))
            }
            _ => None,
        })
        .collect()
}

fn run_server(
    stream: UnixStream,
    config: MockFrescodConfig,
    recorded: Arc<Mutex<Vec<RecordedFrescoOp>>>,
    slots: Arc<Mutex<HashMap<(u32, u32), BoundSlotInfo>>>,
    cmd_rx: mpsc::Receiver<ServerCmd>,
    shutdown: Arc<AtomicBool>,
) {
    let mut conn = match AqConn::wrap(stream) {
        Ok(c) => c,
        Err(_) => return,
    };
    // Match real bridge CAS cache cap for texture uploads.
    conn.set_cache_cap(64 * 1024 * 1024);

    let mut next_win = config.first_window_id;
    let mut next_font = 1u32;
    let mut current_appearance = config.initial_appearance;

    while !shutdown.load(Ordering::Relaxed) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ServerCmd::SetAppearance(a) => current_appearance = a,
                ServerCmd::Event { op, payload } => {
                    let _ = conn.send_message(CLASS_DISPLAY, op, flag::ASYNC_EVENT, &payload);
                }
            }
        }

        let msg = match conn.recv_message() {
            Ok(m) => m,
            Err(e)
                if e.kind() == io::ErrorKind::TimedOut
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => break,
        };

        if msg.payload.len() > MAX_PAYLOAD as usize {
            break;
        }
        // Strictly dispatch on (opcode_class == CLASS_DISPLAY, op) — never msg.kind.
        if msg.opcode_class != CLASS_DISPLAY {
            continue;
        }

        let target_window_id = u32::from(msg.flags);
        let decoded = match msg.op {
            control::OP_WINDOW_CREATE => {
                let req: WindowCreatePayload = match decode(&msg.payload) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let assigned_id = next_win;
                next_win = next_win.saturating_add(1);
                if let Ok(reply) = encode(&WindowCreateReply {
                    window_id: assigned_id,
                    scale_milli: config.scale_milli,
                }) {
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                DecodedFrescoOp::WindowCreate { req, assigned_id }
            }
            control::OP_POPUP_CREATE => {
                let req: PopupCreatePayload = match decode(&msg.payload) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let assigned_id = next_win;
                next_win = next_win.saturating_add(1);
                if let Ok(reply) = encode(&WindowCreateReply {
                    window_id: assigned_id,
                    scale_milli: config.scale_milli,
                }) {
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                DecodedFrescoOp::PopupCreate { req, assigned_id }
            }
            control::OP_POPUP_PLACE => {
                let req: PopupPlacePayload = match decode(&msg.payload) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &[]);
                DecodedFrescoOp::PopupPlace(req)
            }
            control::OP_APPEARANCE => {
                if let Ok(reply) = encode(&current_appearance) {
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                DecodedFrescoOp::AppearanceQuery
            }
            control::OP_FONT_OPEN => {
                let req: FontOpenPayload = match decode(&msg.payload) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let metrics_opt = config.fonts.get(&req.name).copied().or_else(|| {
                    if req.name.starts_with("test-font-") {
                        Some(FontMetrics::SANS)
                    } else {
                        None
                    }
                });
                let (assigned_id, resp) = if let Some(m) = metrics_opt {
                    let id = next_font;
                    next_font = next_font.saturating_add(1);
                    (
                        id,
                        FontOpenResponse {
                            font_id: id,
                            units_per_em: m.units_per_em,
                            ascent_units: m.ascent_units,
                            descent_units: m.descent_units,
                            mono_advance_units: m.mono_advance_units,
                        },
                    )
                } else {
                    (
                        0,
                        FontOpenResponse {
                            font_id: 0,
                            units_per_em: 0,
                            ascent_units: 0,
                            descent_units: 0,
                            mono_advance_units: 0,
                        },
                    )
                };
                if let Ok(reply) = encode(&resp) {
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                DecodedFrescoOp::FontOpen { req, assigned_id }
            }
            control::OP_TEXT_MEASURE => {
                let req: TextMeasurePayload = match decode(&msg.payload) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let char_count = req.text.chars().count() as f32;
                let weight_factor = if req.weight >= 600 { 1.05 } else { 1.0 };
                let resp = TextMeasureResponse {
                    width_px: char_count * req.size_px * 0.6 * weight_factor,
                    ascent_px: req.size_px * 0.78,
                    descent_px: -req.size_px * 0.22,
                };
                if let Ok(reply) = encode(&resp) {
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                DecodedFrescoOp::TextMeasure(req)
            }
            control::OP_FONT_CLOSE => match decode::<FontClosePayload>(&msg.payload) {
                Ok(p) => DecodedFrescoOp::FontClose(p),
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_TEXT_RUN_INSTALL => match decode::<TextRunInstallPayload>(&msg.payload) {
                Ok(p) => DecodedFrescoOp::TextRunInstall(p),
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_WINDOW_DESTROY => match decode::<WindowDestroyPayload>(&msg.payload) {
                Ok(p) => {
                    if let Ok(mut guard) = slots.lock() {
                        guard.retain(|&(wid, _), _| wid != p.window_id);
                    }
                    DecodedFrescoOp::WindowDestroy(p)
                }
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_WINDOW_SET_TITLE => match decode::<WindowSetTitlePayload>(&msg.payload) {
                Ok(p) => DecodedFrescoOp::WindowSetTitle(p),
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_WINDOW_PRESENT => match decode::<WindowPresentPayload>(&msg.payload) {
                Ok(p) => DecodedFrescoOp::WindowPresent(p),
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_WINDOW_PRESENT_DAMAGE => {
                match decode::<WindowPresentDamagePayload>(&msg.payload) {
                    Ok(p) => DecodedFrescoOp::WindowPresentDamage(p),
                    Err(_) => DecodedFrescoOp::Other(msg.op),
                }
            }
            control::OP_SCENE_FRAME_BEGIN => DecodedFrescoOp::SceneFrameBegin,
            control::OP_SCENE_FRAME_END => DecodedFrescoOp::SceneFrameEnd,
            control::OP_SCENE_NODE_CLEAR => match decode::<SceneNodeClearPayload>(&msg.payload) {
                Ok(p) => DecodedFrescoOp::SceneNodeClear(p),
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_SCENE_NODE_SET => decode_scene_node_set(&msg.payload),
            control::OP_SLOT_SET => match decode::<SlotSetPayload>(&msg.payload) {
                Ok(p) => {
                    let SlotKind::Texture(desc) = p.kind;
                    let blob_len = conn.cache_get(&p.hash).map(|b| b.len());
                    if let Ok(mut guard) = slots.lock() {
                        let key = (target_window_id, p.slot_id);
                        if guard.contains_key(&key) || guard.len() < MAX_TRACKED_SLOTS {
                            guard.insert(
                                key,
                                BoundSlotInfo {
                                    slot_id: p.slot_id,
                                    hash: p.hash,
                                    desc,
                                    blob_len,
                                    update_count: 0,
                                },
                            );
                        }
                    }
                    DecodedFrescoOp::SlotSet(p)
                }
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_SLOT_CLEAR => match decode::<SlotClearPayload>(&msg.payload) {
                Ok(p) => {
                    if let Ok(mut guard) = slots.lock() {
                        guard.remove(&(target_window_id, p.slot_id));
                    }
                    DecodedFrescoOp::SlotClear(p)
                }
                Err(_) => DecodedFrescoOp::Other(msg.op),
            },
            control::OP_SLOT_UPDATE_REGION => {
                match decode::<SlotUpdateRegionPayload>(&msg.payload) {
                    Ok(p) => {
                        if let Ok(mut guard) = slots.lock() {
                            if let Some(info) = guard.get_mut(&(target_window_id, p.slot_id)) {
                                info.update_count = info.update_count.saturating_add(1);
                            }
                        }
                        DecodedFrescoOp::SlotUpdateRegion(p)
                    }
                    Err(_) => DecodedFrescoOp::Other(msg.op),
                }
            }
            control::OP_SLOT_SET_SHM => {
                // Drain attached SCM_RIGHTS fd so Aqueduct's infds queue never overflows.
                let _ = conn.take_fds(1);
                match decode::<SlotSetShmPayload>(&msg.payload) {
                    Ok(p) => DecodedFrescoOp::SlotSetShm(p),
                    Err(_) => DecodedFrescoOp::Other(msg.op),
                }
            }
            other => DecodedFrescoOp::Other(other),
        };

        if let Ok(mut guard) = recorded.lock() {
            if guard.len() < MAX_RECORDED_OPS {
                guard.push(RecordedFrescoOp {
                    op: msg.op,
                    target_window_id,
                    payload: msg.payload,
                    decoded,
                });
            }
        }
    }
}

fn decode_scene_node_set(payload: &[u8]) -> DecodedFrescoOp {
    let set: SceneNodeSetPayload = match decode(payload) {
        Ok(s) => s,
        Err(_) => return DecodedFrescoOp::Other(control::OP_SCENE_NODE_SET),
    };
    match set.op_id {
        scene_ops::ATRIUM_CORE_RECT => match decode::<RectParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeRect {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_GROUP => match decode::<GroupParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeGroup {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_PLACE => match decode::<PlaceParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodePlace {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_FILL => match decode::<FillParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeFill {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_FILL_TRANSFORM => {
            match decode::<FillTransformParams>(&set.params) {
                Ok(params) => DecodedFrescoOp::SceneNodeFillTransform {
                    node_id: set.node_id,
                    params,
                },
                Err(_) => DecodedFrescoOp::SceneNodeOther {
                    node_id: set.node_id,
                    op_id: set.op_id,
                    params: set.params,
                },
            }
        }
        scene_ops::ATRIUM_CORE_TEXTURE => match decode::<TextureParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeTexture {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_TEXTURE_XF => match decode::<TextureXfParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeTextureXf {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_CORE_TEXTURE_PERSP => match decode::<TexturePerspParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeTexturePersp {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        scene_ops::ATRIUM_TEXT_GLYPH_RUN => match decode::<GlyphRunParams>(&set.params) {
            Ok(params) => DecodedFrescoOp::SceneNodeGlyphRun {
                node_id: set.node_id,
                params,
            },
            Err(_) => DecodedFrescoOp::SceneNodeOther {
                node_id: set.node_id,
                op_id: set.op_id,
                params: set.params,
            },
        },
        _ => DecodedFrescoOp::SceneNodeOther {
            node_id: set.node_id,
            op_id: set.op_id,
            params: set.params,
        },
    }
}
