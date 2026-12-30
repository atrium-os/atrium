//! Multi-window state — phase B1 of the Fresco compositor protocol.
//!
//! Each window owns an isolated SceneGraph + SlotTable. Routable
//! opcodes (slot/frame/scene ops) carry the target window_id in
//! `cmd.flags`; the frontend rebinds its current scene/slot Arcs to
//! that window for the duration of the handler call.
//!
//! Window 0 is created at server startup as the "screen" window
//! (the renderer reads its scene). Additional windows come from
//! CMD_CREATE_WINDOW.

#![allow(dead_code)]

use crate::cas::store::CasStore;
use crate::command::protocol::{Hash256, NULL_HASH};
use crate::render::font::FontData;
use crate::scene::graph::SceneGraph;
use crate::scene::slots::SlotTable;
use fresco_protocol::WmRole;
use std::sync::{Arc, Mutex, mpsc};

mod popup;
mod lock;
pub use lock::{Seat, Whose};
pub use popup::place as place_popup;
pub use popup::HOSTED_LABEL_GAP;

/// Server-driven async events emitted by the compositor when its
/// state changes (resize, focus, close-request, DPI). Per
/// `docs/spec/fresco-rendering-stack.md` §3.8.1, these correspond
/// to the `EV_WINDOW_*` op codes in fresco-protocol.
///
/// Compositor accumulates events through `event_sink` (optional
/// `mpsc::Sender`); the consumer (frescod's per-connection writer
/// thread) drains, filters by ownership, encodes via `encode_event`,
/// and sends as aqueduct envelopes with the `ASYNC_EVENT` flag.
/// Set by a real input device's reader on a press: frescod's event
/// fan-out replaces it with a fresh activation token (or zero). Never
/// sent to a client as is: encoding turns a leftover one into zero.
pub const MINT_HERE: [u8; 16] = [0xff; 16];

#[derive(Clone, Debug)]
pub enum DisplayEvent {
    /// Window dimensions changed (compositor / WM resized; user
    /// dragged corner; DPI scaling shift). `scale_milli`: the window's
    /// scale when it changed. The event carries the window's size and
    /// scale as of the change, and its client is told those, never what
    /// the window has become by the time the event is sent: a size read
    /// later, beside a scale from the event (or the reverse), is a window
    /// that never was, and a client laid out for it.
    WindowResized        { window_id: u32, width: u32, height: u32, scale_milli: u32 },
    /// Focus gained or lost. Toolkits redraw active-state visuals.
    WindowFocusChanged   { window_id: u32, gained: bool, cause: u8 },
    /// Whether `window_id` is currently visible on screen (`false` when
    /// occluded by the WM or hidden behind the lock screen; `true` when
    /// exposed again).
    WindowVisibilityChanged { window_id: u32, visible: bool },
    /// User clicked X (or equivalent gesture). Toolkit decides
    /// whether to confirm; not the same as a server-initiated
    /// close (which destroys directly).
    WindowCloseRequested { window_id: u32 },
    /// The window's scale changed (it moved to a monitor of another
    /// density, or the monitor's scale changed): device pixels per point,
    /// 1.0 at 110 ppi. Clients are told it as `EV_WINDOW_RESIZED`, with
    /// `width` x `height`, the window's size in device pixels as of the
    /// change (see `WindowResized`).
    WindowDpiChanged     { window_id: u32, scale_factor: f32, width: u32, height: u32 },
    /// A surface was created. The signal the WM reconciles on to place
    /// the newcomer (every client receives it; only the WM acts).
    WindowCreated        { window_id: u32 },
    /// A surface was destroyed. The WM reconciles to reclaim its slot.
    WindowDestroyed      { window_id: u32 },
    /// A window's minimum size changed: to the WM, which places it again.
    WindowMinSize        { window_id: u32 },
    /// To the WM: bring the window forward and focus it.
    WindowActivate       { window_id: u32 },
    /// The display's mode changed; every client lays out again.
    /// `scale_milli`: the scale new windows open at.
    DisplayChanged       { width: u32, height: u32, refresh_mhz: u32, reserved_top: u32, scale_milli: u32 },
    /// The system appearance changed (light/dark); every client redraws.
    AppearanceChanged(fresco_protocol::AppearancePayload),
    /// The window spans several monitors (fresco-span.md): its tiles and
    /// the hidden bezel strips, to its owner only; no tiles = ended.
    WindowSpan { window_id: u32, tiles: Vec<fresco_protocol::SpanTile>, hidden: Vec<[u32; 4]> },

    /// Keyboard press/release routed to the focused window's owner.
    /// `window_id == 0` = no focus, broadcast to all clients. See
    /// `fresco_protocol::InputKeyEvent` for field semantics.
    InputKey {
        window_id: u32,
        hid_usage: u16,
        pressed:   bool,
        modifiers: u8,
        /// See [`MINT_HERE`] and `fresco_protocol::InputKeyEvent::activation`.
        activation: [u8; 16],
        /// See `fresco_protocol::InputKeyEvent::repeat`.
        repeat: bool,
    },
    /// Pointer cursor moved over a window's content region.
    InputPointerMotion { window_id: u32, x: f32, y: f32 },
    /// Pointer button press/release on a window. `button`: 1=primary,
    /// 2=secondary, 3=middle, 4-N reserved.
    InputPointerButton {
        window_id: u32,
        x: f32, y: f32,
        button: u8,
        pressed: bool,
        modifiers: u8,
        activation: [u8; 16],
    },
    /// Pointer scroll (wheel / two-finger). `dy > 0` = content scrolls
    /// down (matches macOS/Wayland convention).
    /// `phase`: `fresco_protocol::scroll_phase`.
    InputPointerScroll { window_id: u32, dx: f32, dy: f32, phase: u8 },
    /// A touchpad pinch (`fresco_protocol::InputPointerMagnifyEvent`).
    InputPointerMagnify { window_id: u32, x: f32, y: f32, scale: f32, phase: u8 },
    /// A three- or four-finger swipe, to the WM (window 0) only
    /// (`fresco_protocol::InputSwipeEvent`).
    InputSwipe { window_id: u32, fingers: u8, dx: f32, dy: f32, phase: u8 },
    /// A gamepad became this window's (`fresco_protocol::GamepadConnectEvent`).
    GamepadConnect { window_id: u32, device_id: u32, vendor: u16, product: u16, buttons: u16, axes: u16, name: String },
    /// `kind`: `fresco_protocol::control::EV_GAMEPAD_DISCONNECT`, `_BUTTON`
    /// or `_AXIS` (`fresco_protocol::GamepadEvent`).
    Gamepad { window_id: u32, kind: u16, device_id: u32, usage: u32, value: i32 },
    /// The nodes of this window that are not drawn (fills, or any node
    /// past the op budget), by node id with a `fresco_protocol::fill_drop`
    /// reason. Sent whenever the set changes, so an empty list says every
    /// node draws again.
    WindowFillsDropped { window_id: u32, dropped: Vec<(u32, u8)> },
    /// To the window's owner: a declarative animation ended
    /// (`EV_ANIMATION_FINISHED`).
    AnimationFinished(fresco_protocol::AnimationFinishedEvent),
    /// To the window's owner: something of it was refused for a budget
    /// (`fresco_protocol::BudgetRefusedEvent`; frescod sends
    /// `budget::RASTER_TIME` when a frame is far too costly to raster).
    BudgetRefused { window_id: u32, resource: u8, id: u32, used: u64, limit: u64 },
    /// A drag (docs/spec/tabula.md §4) came over, moved over or left the
    /// window; `formats` on `Enter` only.
    Drag { phase: DragPhase, window_id: u32, drag_id: u64, x: f32, y: f32, formats: Vec<String> },
    /// The drag was released over the window; `activation` is its `DROP` token.
    Drop { window_id: u32, x: f32, y: f32, activation: [u8; 16] },
    /// To the drag's source window: the drag ended.
    DragEnd { window_id: u32, drag_id: u64, dropped: bool },
    /// To the window's owner alone: its embed token (limen.md §5).
    EmbedToken { window_id: u32, token: [u8; 16] },
    /// To the owner: where its pop-up landed, in the parent's coordinates
    /// (docs/spec/fresco-popups.md).
    PopupPlaced { window_id: u32, x: f32, y: f32, width: u32, height: u32, side: u8 },
    /// To the owner: its pop-up went off screen (`popup_dismiss`).
    PopupDismissed { window_id: u32, reason: u8 },
    /// To the owner of `window_id` (the granting chrome): the pop-up its
    /// grant `token` let another client open is open, or went.
    PopupHosted { window_id: u32, token: [u8; 16], open: bool },
    /// To the owner: a video layer's buffer may be filled again.
    VideoReleased { window_id: u32, layer: u32, buffer: u32 },
    /// To the owner: a video frame first showed at `vblank_ns`.
    VideoPresented { window_id: u32, layer: u32, seq: u32, vblank_ns: u64, dropped: u32 },
}

/// Where a slot sits (limen.md §5): `rect` (`[x, y, w, h]`) in `parent`;
/// `kind` is a `fresco_protocol::slot::kind`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slot {
    pub parent: WindowId,
    pub rect: [f32; 4],
    pub kind: u8,
    /// Stacking among the parent's slots (`SlotBind::z`).
    pub z: u8,
}

/// A pop-up window (docs/spec/fresco-popups.md): hung from `anchor`
/// (`[x, y, w, h]` in `parent`) on `side`, `want` the size asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Popup {
    pub parent: WindowId,
    pub anchor: [f32; 4],
    pub side: u8,
    /// `fresco_protocol::popup_align`.
    pub align: u8,
    pub want: (u32, u32),
    pub grab: bool,
    /// What the owner was last told (`EV_POPUP_PLACED`): position in the
    /// parent, size, side. `None` until placed, and after a dismissal.
    pub told: Option<(f32, f32, u32, u32, u8)>,
    /// Times it was shown (opened, or placed again after a dismissal): a
    /// split renderer sends its place again when this changes.
    pub shown: u32,
    /// Opened with this grant's token from another client's window (the
    /// bar's; forum-status-items.md §4): it and its chain are the app's,
    /// not the shell's, and it is never placed again.
    pub hosted: Option<[u8; 16]>,
}

/// A pop-up grant (`OP_POPUP_GRANT`): `owner`'s chrome window `parent`
/// lets the holder of `token` open one pop-up of at most `max` there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupGrant {
    pub token: [u8; 16],
    pub owner: u32,
    pub parent: WindowId,
    pub anchor: [f32; 4],
    pub side: u8,
    pub align: u8,
    pub max: (u32, u32),
    pub at: std::time::Instant,
}

/// Why a pop-up request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopupRefused {
    /// No such window, or not the client's.
    UnknownWindow,
    /// The parent is not on screen, or neither focused nor just pressed.
    NotActive,
    /// A bad anchor, side or size, too deep, or the parent cannot have one.
    Invalid,
}

/// A 16-byte token from the kernel's CSPRNG.
pub fn random_token() -> [u8; 16] {
    let mut t = [0u8; 16];
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    // SAFETY: arc4random_buf fills exactly `len` bytes of the buffer.
    unsafe {
        libc::arc4random_buf(t.as_mut_ptr().cast(), t.len())
    };
    #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut t)).expect("/dev/urandom");
    }
    t
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragPhase {
    Enter,
    Over,
    Leave,
}

/// Encode a `DisplayEvent` as a fresco-protocol payload, every window at
/// scale 1.0 (a test, a client with no windows). See
/// [`encode_event_with`].
pub fn encode_event(ev: &DisplayEvent)
    -> Result<(u16, Vec<u8>), fresco_protocol::CodecError>
{
    encode_event_with(ev, &|_| None)
}

/// A window's scale (thousandths) and size in device pixels, for
/// [`encode_event_with`].
pub type ScaleOf<'a> = dyn Fn(u32) -> Option<(u32, (f32, f32))> + 'a;

/// Encode a `DisplayEvent` for a client. Returns `(op, payload)`; the
/// caller wraps it in an aqueduct envelope with the `ASYNC_EVENT` flag.
///
/// Events are in device pixels inside frescod; clients get points
/// (resolution-independence.md §3): window sizes, pop-up places, pointer
/// positions, scroll deltas and drag positions are divided by the
/// window's scale, which `scale_of` gives with the window's size. A scale
/// change (`WindowDpiChanged`) goes out as `EV_WINDOW_RESIZED`. A resize
/// or a scale change carries its own size and scale and is told those;
/// `scale_of` is not asked for either.
pub fn encode_event_with(ev: &DisplayEvent, scale_of: &ScaleOf<'_>)
    -> Result<(u16, Vec<u8>), fresco_protocol::CodecError>
{
    use fresco_protocol::{control, encode, *};
    let scale = |w: u32| scale_of(w).map_or(1000, |(s, _)| s);
    let pt = |w: u32, v: f32| device_to_pt(v, scale(w));
    let resized = |window_id: u32, size: (u32, u32), scale_milli: u32| {
        let p = WindowResizedEvent {
            window_id,
            width: device_to_pt(size.0 as f32, scale_milli),
            height: device_to_pt(size.1 as f32, scale_milli),
            scale_milli,
            buffer_width: size.0,
            buffer_height: size.1,
        };
        Ok((control::EV_WINDOW_RESIZED, encode(&p)?))
    };
    match ev {
        DisplayEvent::WindowResized { window_id, width, height, scale_milli } => {
            resized(*window_id, (*width, *height), *scale_milli)
        }
        DisplayEvent::WindowFocusChanged { window_id, gained, cause } => {
            let p = WindowFocusChangedEvent {
                window_id: *window_id, gained: *gained, cause: *cause,
            };
            Ok((control::EV_WINDOW_FOCUS_CHANGED, encode(&p)?))
        }
        DisplayEvent::WindowVisibilityChanged { window_id, visible } => {
            let p = WindowVisibilityChangedEvent {
                window_id: *window_id, visible: *visible,
            };
            Ok((control::EV_WINDOW_VISIBILITY_CHANGED, encode(&p)?))
        }
        DisplayEvent::WindowCloseRequested { window_id } => {
            let p = WindowCloseRequestedEvent { window_id: *window_id };
            Ok((control::EV_WINDOW_CLOSE_REQUESTED, encode(&p)?))
        }
        DisplayEvent::WindowDpiChanged { window_id, scale_factor, width, height } => {
            resized(*window_id, (*width, *height), (scale_factor * 1000.0).round() as u32)
        }
        DisplayEvent::WindowCreated { window_id } => {
            let p = WindowCreatedEvent { window_id: *window_id };
            Ok((control::EV_WINDOW_CREATED, encode(&p)?))
        }
        DisplayEvent::WindowDestroyed { window_id } => {
            let p = WindowDestroyedEvent { window_id: *window_id };
            Ok((control::EV_WINDOW_DESTROYED, encode(&p)?))
        }
        DisplayEvent::WindowMinSize { window_id } => {
            let p = fresco_protocol::WindowMinSizeEvent { window_id: *window_id };
            Ok((control::EV_WINDOW_MIN_SIZE, encode(&p)?))
        }
        DisplayEvent::WindowActivate { window_id } => {
            let p = fresco_protocol::WindowActivateEvent { window_id: *window_id };
            Ok((control::EV_WINDOW_ACTIVATE, encode(&p)?))
        }
        DisplayEvent::AppearanceChanged(p) => Ok((control::EV_APPEARANCE_CHANGED, encode(p)?)),
        DisplayEvent::WindowSpan { window_id, tiles, hidden } => {
            let p = fresco_protocol::WindowSpanEvent { window_id: *window_id, tiles: tiles.clone(), hidden: hidden.clone() };
            Ok((control::EV_WINDOW_SPAN, encode(&p)?))
        }
        DisplayEvent::DisplayChanged { width, height, refresh_mhz, reserved_top, scale_milli } => {
            let p = fresco_protocol::DisplayInfoResponse {
                width: *width, height: *height, refresh_mhz: *refresh_mhz, reserved_top: *reserved_top,
                scale_milli: *scale_milli,
            };
            Ok((control::EV_DISPLAY_CHANGED, encode(&p)?))
        }
        DisplayEvent::InputKey { window_id, hid_usage, pressed, modifiers, activation, repeat } => {
            let p = InputKeyEvent {
                window_id: *window_id,
                hid_usage: *hid_usage,
                pressed:   *pressed,
                modifiers: *modifiers,
                activation: if *activation == MINT_HERE { [0; 16] } else { *activation },
                repeat: *repeat,
            };
            Ok((control::EV_INPUT_KEY, encode(&p)?))
        }
        DisplayEvent::InputPointerMotion { window_id, x, y } => {
            let p = InputPointerMotionEvent {
                window_id: *window_id, x: pt(*window_id, *x), y: pt(*window_id, *y),
            };
            Ok((control::EV_INPUT_POINTER_MOTION, encode(&p)?))
        }
        DisplayEvent::InputPointerButton { window_id, x, y, button, pressed, modifiers, activation } => {
            let p = InputPointerButtonEvent {
                window_id: *window_id, x: pt(*window_id, *x), y: pt(*window_id, *y),
                button: *button, pressed: *pressed, modifiers: *modifiers,
                activation: if *activation == MINT_HERE { [0; 16] } else { *activation },
            };
            Ok((control::EV_INPUT_POINTER_BUTTON, encode(&p)?))
        }
        // Scroll amounts are points already (a wheel detent is 8 pt, a
        // touchpad's travel is the fingers'), not device pixels: a 2.0
        // monitor scrolls as far per detent as a 1.0 one.
        DisplayEvent::InputPointerScroll { window_id, dx, dy, phase } => {
            let p = InputPointerScrollEvent { window_id: *window_id, dx: *dx, dy: *dy, phase: *phase };
            Ok((control::EV_INPUT_POINTER_SCROLL, encode(&p)?))
        }
        DisplayEvent::InputPointerMagnify { window_id, x, y, scale, phase } => {
            let p = InputPointerMagnifyEvent { window_id: *window_id, x: pt(*window_id, *x), y: pt(*window_id, *y), scale: *scale, phase: *phase };
            Ok((control::EV_INPUT_POINTER_MAGNIFY, encode(&p)?))
        }
        DisplayEvent::InputSwipe { window_id, fingers, dx, dy, phase } => {
            let p = InputSwipeEvent { window_id: *window_id, fingers: *fingers, dx: *dx, dy: *dy, phase: *phase };
            Ok((control::EV_INPUT_SWIPE, encode(&p)?))
        }
        DisplayEvent::GamepadConnect { window_id, device_id, vendor, product, buttons, axes, name } => {
            let mut name = name.clone();
            let mut cut = name.len().min(63);
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            name.truncate(cut);
            let p = fresco_protocol::GamepadConnectEvent {
                window_id: *window_id, device_id: *device_id, vendor: *vendor, product: *product,
                buttons: *buttons, axes: *axes, name,
            };
            Ok((control::EV_GAMEPAD_CONNECT, encode(&p)?))
        }
        DisplayEvent::Gamepad { window_id, kind, device_id, usage, value } => {
            let p = fresco_protocol::GamepadEvent { window_id: *window_id, device_id: *device_id, usage: *usage, value: *value };
            Ok((*kind, encode(&p)?))
        }
        DisplayEvent::WindowFillsDropped { window_id, dropped } => {
            let p = WindowFillsDroppedEvent {
                window_id: *window_id,
                dropped: dropped.iter().map(|&(node_id, reason)| FillDrop { node_id, reason }).collect(),
            };
            Ok((control::EV_WINDOW_FILLS_DROPPED, encode(&p)?))
        }
        DisplayEvent::AnimationFinished(e) => Ok((control::EV_ANIMATION_FINISHED, encode(e)?)),
        DisplayEvent::BudgetRefused { window_id, resource, id, used, limit } => {
            let p = fresco_protocol::BudgetRefusedEvent { window_id: *window_id, resource: *resource, id: *id, used: *used, limit: *limit };
            Ok((control::EV_BUDGET_REFUSED, encode(&p)?))
        }
        DisplayEvent::Drag { phase, window_id, drag_id, x, y, formats } => {
            let op = match phase {
                DragPhase::Enter => control::EV_DRAG_ENTER,
                DragPhase::Over => control::EV_DRAG_OVER,
                DragPhase::Leave => control::EV_DRAG_LEAVE,
            };
            let p = DragEvent { window_id: *window_id, drag_id: *drag_id, x: pt(*window_id, *x), y: pt(*window_id, *y), formats: formats.clone() };
            Ok((op, encode(&p)?))
        }
        DisplayEvent::Drop { window_id, x, y, activation } => {
            let p = DropEvent { window_id: *window_id, x: pt(*window_id, *x), y: pt(*window_id, *y), activation: *activation };
            Ok((control::EV_DROP, encode(&p)?))
        }
        DisplayEvent::DragEnd { window_id, drag_id, dropped } => {
            let p = DragEndEvent { window_id: *window_id, drag_id: *drag_id, dropped: *dropped };
            Ok((control::EV_DRAG_END, encode(&p)?))
        }
        DisplayEvent::VideoReleased { window_id, layer, buffer } => {
            let p = fresco_protocol::video::VideoReleasedEvent { window_id: *window_id, layer: *layer, buffer: *buffer };
            Ok((control::EV_VIDEO_RELEASED, encode(&p)?))
        }
        DisplayEvent::VideoPresented { window_id, layer, seq, vblank_ns, dropped } => {
            let p = fresco_protocol::video::VideoPresentedEvent { window_id: *window_id, layer: *layer, seq: *seq, vblank_ns: *vblank_ns, dropped: *dropped };
            Ok((control::EV_VIDEO_PRESENTED, encode(&p)?))
        }
        DisplayEvent::EmbedToken { window_id, token } => {
            let p = fresco_protocol::EmbedTokenEvent { window_id: *window_id, token: *token };
            Ok((control::EV_WINDOW_EMBED_TOKEN, encode(&p)?))
        }
        DisplayEvent::PopupPlaced { window_id, x, y, width, height, side } => {
            // Where it went in its parent, which it takes its scale from.
            let w = *window_id;
            let p = PopupPlacedEvent {
                window_id: w, x: pt(w, *x), y: pt(w, *y),
                width: pt(w, *width as f32), height: pt(w, *height as f32), side: *side,
            };
            Ok((control::EV_POPUP_PLACED, encode(&p)?))
        }
        DisplayEvent::PopupDismissed { window_id, reason } => {
            let p = PopupDismissedEvent { window_id: *window_id, reason: *reason };
            Ok((control::EV_POPUP_DISMISSED, encode(&p)?))
        }
        DisplayEvent::PopupHosted { window_id, token, open } => {
            let p = fresco_protocol::PopupHostedEvent { window_id: *window_id, token: *token, open: *open };
            Ok((control::EV_POPUP_HOSTED, encode(&p)?))
        }
    }
}

/// Server-assigned window identifier. Stable for the window's
/// lifetime, opaque to clients (they only know the ones the server
/// gave them).
///
/// u16 (max 65535 windows) so it fits in `Command::flags` — slot
/// and frame opcodes reuse that field as a window selector. If we
/// ever blow past 65k concurrent windows we'll widen the field.
pub type WindowId = u16;

/// Client identifier — assigned by the kernel module on cdev open()
/// in phase B2. In phase B1 there's only one client (the existing
/// single-process model), so the field exists but is always 0.
pub type ClientId = u32;

/// One renderable window. Owns its scene graph and slot namespace.
///
/// `slots` and `scene` are `Arc<Mutex<>>` so window 0's Arcs can be
/// shared with the renderer's read path — see `Compositor::new_with_window0`.
/// The largest minimum size a window may ask for, points a side.
pub use fresco_protocol::MAX_MIN_SIZE_PT;

pub struct Window {
    pub id:     WindowId,
    pub owner:  ClientId,
    /// Top-left of the window's content area on the screen, in
    /// logical pixels. Decorations are drawn relative to this. Window
    /// content (per-window scene) is rendered through its own camera
    /// independent of this — eventually each non-screen window gets
    /// its own framebuffer; until then content placement is up to
    /// the client's transforms.
    pub pos:    (f32, f32),
    /// Content size in logical pixels (width, height). Used for
    /// hit-testing and decoration sizing.
    pub size:   (f32, f32),
    pub title:  String,
    pub slots:  Arc<Mutex<SlotTable>>,
    pub scene:  Arc<Mutex<SceneGraph>>,
    pub focus:  bool,
    pub z:      u32,        // z-order; higher = on top
    /// Whether this surface is currently rendering. Set false by the WM
    /// (`OP_WM_SET_RENDERING`) when the surface is fully occluded so its
    /// GPU work can stop and the idle blocks power-gate. Default true.
    /// The renderer honoring this (skip-compose) + the power-gate signal
    /// are the follow-up; for now it records the WM's decision.
    pub rendering: bool,
    /// Bound as a slot in another window (limen.md §5).
    pub slot: Option<Slot>,
    /// Off screen: not in `z_order`, so not drawn, hit or focused. An
    /// embed child is, until it is bound and again once released.
    pub hidden: bool,
    /// Created with the `embed_pending` hint (a renderer passes it on).
    pub embed_pending: bool,
    /// Released from its slot in this window but kept on screen
    /// (`SlotBind::keep_shown`, picture-in-picture): it goes when that
    /// window does.
    pub kept_by: Option<WindowId>,
    /// Kept out of every screen capture (`OP_WINDOW_CAPTURE_EXCLUDE`,
    /// screenshot.md §3.3): grey in a picture. One way: set, never cleared.
    pub capture_excluded: bool,
    /// Names the window to limend (limen.md §5); zero where none is minted.
    pub embed_token: [u8; 16],
    /// Limen retirement stream and the last routed input for this binding.
    pub island_stop: Option<(std::os::unix::net::UnixStream, std::time::Instant)>,
    /// Cached title-text glyphs: PathHeader hash + (x, y) baseline
    /// position in pixels relative to the title origin. Regenerated
    /// when title or theme changes; per-frame compose just translates
    /// each glyph by its (x, y) under a shared title_origin.
    pub title_glyphs: Vec<(Hash256, f32, f32)>,
    /// Window-management role the client declared at create time
    /// (`WindowHints.role`), defaulting to `Document`. The WM reads this
    /// over `WM_ENUMERATE` to place + layer the surface (`forum.md` §2.2).
    pub role: WmRole,
    /// The owning client's uid (`getpeereid`) — the stable kernel identity of
    /// the app, reported over `WM_ENUMERATE` so the WM can resolve it to an
    /// app-id (launch registry) for workspace assignment. 0 = unresolved.
    pub owner_uid: u32,
    /// Device pixels per point, thousandths (resolution-independence.md
    /// §3): what its client was last told. A new window takes the
    /// compositor's [`Compositor::new_scale_milli`]; then the monitor it
    /// mostly covers decides (its parent's, for a pop-up or a slot).
    pub scale_milli: u32,
    /// A pop-up: frescod places, stacks and dismisses it.
    pub popup: Option<Popup>,
    /// The smallest content the app can lay out in, points
    /// (`WindowHints.min_size`; 0 = none), reported to the WM at the
    /// window's scale (resolution-independence.md §6.3).
    pub min_size: (u32, u32),
    /// Full screen on this monitor (`WindowHints::full_screen_on`).
    pub full_screen_on: Option<u64>,
    /// The rect of itself it guards (`OP_WINDOW_GUARD`, `[x, y, w, h]`
    /// window pixels): frescod watches it for `purpose::PROMPT` presses.
    pub guard: Option<[i32; 4]>,
    /// Guarded scene commit last confirmed on the display, and observation time.
    pub presented: PresentedScene,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PresentedScene {
    commit: u64,
    at_ns: u64,
}

impl PresentedScene {
    pub fn needs(&self, commit: u64) -> bool { commit > self.commit }

    pub fn landed(&mut self, commit: u64, at_ns: u64) {
        if self.needs(commit) { *self = Self { commit, at_ns }; }
    }

    pub fn precedes_press(&self, required: u64, minted: u64) -> bool {
        required != 0 && self.commit >= required && minted > self.at_ns
    }
}

impl Window {
    pub fn new(id: WindowId, owner: ClientId, size: (f32, f32)) -> Self {
        Self {
            id,
            owner,
            pos:   (0.0, 0.0),
            size,
            title: String::new(),
            slots: Arc::new(Mutex::new(SlotTable::new())),
            scene: Arc::new(Mutex::new(SceneGraph::new())),
            focus: false,
            z:     0,
            rendering: true,
            slot: None,
            hidden: false,
            embed_pending: false,
            kept_by: None,
            capture_excluded: false,
            embed_token: [0; 16],
            island_stop: None,
            min_size: (0, 0),
            full_screen_on: None,
            guard: None,
            presented: PresentedScene::default(),
            title_glyphs: Vec::new(),
            role:  WmRole::Document,
            owner_uid: 0,
            scale_milli: 1000,
            popup: None,
        }
    }

    pub fn from_shared(id: WindowId, owner: ClientId, size: (f32, f32),
                       scene: Arc<Mutex<SceneGraph>>,
                       slots: Arc<Mutex<SlotTable>>) -> Self {
        Self {
            id, owner, pos: (0.0, 0.0), size,
            title: String::new(),
            slots, scene,
            focus: false, z: 0,
            rendering: true,
            slot: None,
            hidden: false,
            embed_pending: false,
            kept_by: None,
            capture_excluded: false,
            embed_token: [0; 16],
            island_stop: None,
            min_size: (0, 0),
            full_screen_on: None,
            guard: None,
            presented: PresentedScene::default(),
            title_glyphs: Vec::new(),
            role:  WmRole::Document,
            owner_uid: 0,
            scale_milli: 1000,
            popup: None,
        }
    }

    /// Whether this window is effectively visible to its client (`rendering && !hidden`).
    pub fn effectively_visible(&self) -> bool {
        self.rendering && !self.hidden
    }
}

/// The alpha (0..=255) a layer's surface holds at a surface pixel.
pub type AlphaProbe = std::sync::Arc<dyn Fn(u32, u32) -> u8 + Send + Sync>;

/// One layer as frescod last composed it.
#[derive(Clone)]
pub struct ShownLayer {
    pub id: WindowId,
    /// Screen rect, x0, y0, x1, y1 (exclusive end).
    pub rect: [i32; 4],
    /// What the surface holds; None means opaque everywhere (a backend
    /// that cannot tell).
    pub alpha: Option<AlphaProbe>,
}

/// A pointer over a pixel whose alpha is below this passes through to the
/// window under it: the user cannot see that window's pixel there, so it
/// must not take the click (threat model §2.5.2, F4c′). About 6%: a
/// window cannot catch clicks with a veil too faint to notice.
pub const MIN_HIT_ALPHA: u8 = 16;

/// The id of frescod's own chrome layer (F4d), drawn above every window.
/// Never a window's: `create` skips it. A click on a chrome pixel goes to
/// the WM alone.
pub const CHROME_LAYER: WindowId = WindowId::MAX;

/// Server-side compositor state. Holds the windows owned by all
/// clients, dispatches commands to the right window, and tracks
/// global UI state (focus, cursor position, z-order).
pub struct Compositor {
    pub windows:  std::collections::HashMap<WindowId, Window>,
    /// The layers frescod last put on screen, bottom to top: each window's
    /// id and its screen rect (x0, y0, x1, y1, exclusive end), as compose
    /// placed it. Pointer input hits these, so the window a pixel shows is
    /// the window that gets the click (threat model §2.5.2, F4c). None
    /// until the first frame.
    pub shown:    Option<Vec<ShownLayer>>,
    pub z_order:  Vec<WindowId>,
    pub focus:    Option<WindowId>,
    /// Which slot of the focused window has the keys (limen.md §6): set
    /// by a press in a slot child, cleared by a press elsewhere in its
    /// parent or by `OP_WINDOW_FOCUS_PARENT`. The window manager decides
    /// which top-level window is focused; this only says where, inside
    /// it, the keys go, and only while its parent is the focus.
    pub embed_focus: Option<WindowId>,
    /// Mint each new window an embed token (frescod; a renderer's ids
    /// and tokens would mean nothing to limend).
    pub mint_embed_tokens: bool,
    pub cursor:   (f32, f32),
    pub next_id:  WindowId,
    /// Active titlebar drag: window id + (offset from cursor to
    /// window.pos at drag start). Updating window.pos = cursor + offset
    /// keeps the drag-anchored point under the cursor.
    pub dragging: Option<(WindowId, f32, f32)>,
    /// Active edge-drag resize state. Set on press near a window
    /// border, cleared on release. Mutually exclusive with `dragging`.
    pub resizing: Option<ResizeAnchor>,
    /// Active WM theme. Decorations consult this for height, fill,
    /// text color, button layout, etc. Replace via set_theme().
    pub theme: Theme,
    /// Pre-uploaded mesh + material for window decorations (titlebar).
    /// init_decorations() populates these once at server startup.
    titlebar_mesh:     Hash256,
    titlebar_material: Hash256,
    /// POSITION-only unit quad. Always available; used by any solid
    /// decoration item (close button, future min/max buttons).
    solid_quad_mesh:   Hash256,
    /// Material used for title-text glyphs (solid fill in
    /// theme.title_text_color). Re-baked on theme change.
    title_text_material: Hash256,
    /// Solid material in theme.close_button_color. Re-baked on theme
    /// change.
    close_button_material: Hash256,
    /// Server's title font. Used to lay out window-title strings
    /// into glyph PathHeader hashes for the overlay pass.
    font: Option<FontData>,
    /// Optional sink for `DisplayEvent`s emitted on state changes
    /// (resize, focus, close-request, DPI). When `None`, events are
    /// silently dropped — useful for tests that don't care. Frescod
    /// wires this to a fan-out bus that broadcasts to per-connection
    /// writer threads (see M2.7 cutover).
    event_sink: Option<mpsc::Sender<DisplayEvent>>,
    /// The fills last reported dropped, per window (see `set_fill_drops`).
    fill_drops: std::collections::HashMap<WindowId, Vec<(u32, u8)>>,
    /// The monitors' desktop rects (`[x, y, w, h]`), which pop-ups are
    /// kept inside (docs/spec/fresco-popups.md). Empty: no limit.
    pub popup_bounds: Vec<[f32; 4]>,
    /// The window the last pointer press went to: it may open a pop-up
    /// even when it does not take focus (the Forum bar).
    pub last_press: Option<WindowId>,
    /// A split renderer's own table: pop-ups are checked, placed and
    /// dismissed by frescod, which tells this side; here they are only
    /// recorded.
    pub popups_upstream: bool,
    /// The rows at the top of the screen only frescod draws (the trusted
    /// strip, F4d): an app's pop-up is kept below them, and a new window
    /// opens just below them until a WM places it, so a session with no
    /// WM (per-app compositing) does not put app content under the strip.
    pub popup_top: f32,
    /// A client with window management (a WM, Forum) is connected. A
    /// remote viewer shows the whole desktop then, and each app on its own
    /// without one (fenestra.md §3.4).
    pub wm_running: bool,
    /// The scale (thousandths) a new window opens at: the monitor new
    /// windows land on (resolution-independence.md §3).
    pub new_scale_milli: u32,
    /// Each monitor's part of the desktop (x0, y0, x1, y1, device px) and
    /// its scale, for [`Compositor::scale_at`].
    pub output_scales: Vec<([f32; 4], u32)>,
    /// Pop-up grants waiting for their claim; in a split renderer, those
    /// to send to frescod.
    pub popup_grants: Vec<PopupGrant>,
    /// The lock screen (docs/spec/lock-screen.md §3): while `Some`, only
    /// windows of these owner uids are on screen. See `lock.rs`.
    lock: Option<Vec<u32>>,
    /// Whose notification windows are on screen: `None` anyone's (no
    /// session layer), else only these owner uids'. See `lock.rs`.
    notifiers: Option<Vec<u32>>,
    /// Who is at the machine: `None` without a session layer. Windows of
    /// anybody else are off screen. See `lock.rs`.
    seat: Option<Seat>,
    /// Windows the lock, the seat or `notifiers` took off screen, bottom
    /// to top.
    lock_hidden: Vec<WindowId>,
}

/// Server-side WM theme — controls how the compositor draws window
/// chrome (titlebar, borders, buttons, title text). Decorations
/// consult this struct during compose; clients have no input here,
/// which preserves the security property that apps can't fake
/// titlebars or buttons.
///
/// Future fields (added as features land): title_font_hash, border
/// width/color, button layout, corner radius, focused vs unfocused
/// titlebar color, etc.
pub struct Theme {
    /// Titlebar height in logical pixels.
    pub titlebar_height:  f32,
    /// Titlebar fill color (RGBA u32, packed little-endian for solid
    /// material). When `titlebar_texture` is set this is used as a
    /// tint multiplier instead.
    pub titlebar_color:   u32,
    /// Optional texture hash for the titlebar fill (e.g. wood). When
    /// set, the titlebar renderable uses a textured material.
    pub titlebar_texture: Option<Hash256>,
    /// Title text color (RGBA u32).
    pub title_text_color: u32,
    /// Title text point size in logical pixels.
    pub title_text_size:  f32,
    /// Horizontal padding from titlebar's left edge to first glyph,
    /// in logical pixels.
    pub title_padding_x:  f32,
    /// Close-button RGBA. Drawn as a solid square (for now) on the
    /// titlebar; clicking it emits COMP_WINDOW_CLOSE_REQUESTED.
    pub close_button_color: u32,
    /// Square close-button edge length in logical pixels.
    pub close_button_size:  f32,
    /// Inset from the titlebar edge to the button center, in logical
    /// pixels.
    pub close_button_inset: f32,
    /// Horizontal gap between title text and the close button, in
    /// logical pixels. Title is truncated with `…` to fit within
    /// (titlebar width − this gutter − button column).
    pub close_button_gutter: f32,
    /// Which side of the titlebar the close button sits on. macOS
    /// convention is `Left`; Windows/Linux convention is `Right`.
    pub close_button_side:  ButtonSide,
}

#[derive(Clone, Copy, Debug)]
pub enum ButtonSide { Left, Right }

#[derive(Clone, Copy, Debug)]
pub struct FocusChange {
    /// Window that lost focus (None if nothing was focused before).
    pub prev: Option<WindowId>,
    /// Window that gained focus.
    pub new:  WindowId,
}

pub const RESIZE_EDGE_L: u8 = 0x01;
pub const RESIZE_EDGE_R: u8 = 0x02;
pub const RESIZE_EDGE_T: u8 = 0x04;
pub const RESIZE_EDGE_B: u8 = 0x08;
/// Pixels of grab tolerance on each side of the window's outer
/// border. Half inside, half outside.
const RESIZE_EDGE_BAND: f32 = 4.0;
/// Lower bound on resized window dimensions so a too-aggressive drag
/// doesn't collapse the window to nothing.
pub const MIN_WINDOW_W: f32 = 120.0;
pub const MIN_WINDOW_H: f32 = 80.0;

/// Active edge-drag resize. `start_cursor` / `start_pos` /
/// `start_size` are the values at the moment the drag began so we
/// can compute the new geometry from a delta — avoids accumulated
/// rounding error.
#[derive(Clone, Copy, Debug)]
pub struct ResizeAnchor {
    pub id:           WindowId,
    pub edges:        u8,
    pub start_cursor: (f32, f32),
    pub start_pos:    (f32, f32),
    pub start_size:   (f32, f32),
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            titlebar_height:  24.0,
            titlebar_color:   0xFF404048,  // dark gray-blue
            titlebar_texture: None,
            title_text_color: 0xFFE0E0E0,  // off-white
            title_text_size:  14.0,
            title_padding_x:  8.0,
            close_button_color: 0xFF3B3BD8,  // ABGR little-endian → reddish
            close_button_size:  24.0,
            close_button_inset: 8.0,
            close_button_gutter: 12.0,
            close_button_side:  ButtonSide::Right,
        }
    }
}

impl Compositor {
    /// Construct a Compositor whose window 0 (the "screen" window)
    /// shares the given SceneGraph + SlotTable Arcs with the renderer
    /// in GpuServer.
    pub fn new_with_window0(scene: Arc<Mutex<SceneGraph>>,
                            slots: Arc<Mutex<SlotTable>>) -> Self {
        let mut windows = std::collections::HashMap::new();
        let mut win0 = Window::from_shared(0, 0, (1024.0, 768.0), scene, slots);
        win0.z = 0;
        windows.insert(0, win0);
        Self {
            windows,
            shown:    None,
            z_order:  vec![0],
            focus:    Some(0),
            embed_focus: None,
            mint_embed_tokens: false,
            cursor:   (0.0, 0.0),
            next_id:  1,
            dragging: None,
            resizing: None,
            theme:    Theme::default(),
            titlebar_mesh:     NULL_HASH,
            titlebar_material: NULL_HASH,
            solid_quad_mesh:   NULL_HASH,
            title_text_material:   NULL_HASH,
            close_button_material: NULL_HASH,
            font: None,
            event_sink: None,
            fill_drops: std::collections::HashMap::new(),
            popup_bounds: Vec::new(),
            last_press: None,
            popups_upstream: false,
            popup_top: 0.0,
            wm_running: false,
            new_scale_milli: 1000,
            output_scales: Vec::new(),
            popup_grants: Vec::new(),
            lock: None,
            notifiers: None,
            seat: None,
            lock_hidden: Vec::new(),
        }
    }

    /// Record which of window `id`'s nodes the last drawing dropped
    /// (node id, `fresco_protocol::fill_drop` reason), telling its owner
    /// with `WindowFillsDropped` only when that set changes.
    pub fn set_fill_drops(&mut self, id: WindowId, dropped: Vec<(u32, u8)>) {
        let old = self.fill_drops.get(&id).map(Vec::as_slice).unwrap_or(&[]);
        if old == dropped.as_slice() {
            return;
        }
        self.emit(DisplayEvent::WindowFillsDropped { window_id: id as u32, dropped: dropped.clone() });
        if dropped.is_empty() {
            self.fill_drops.remove(&id);
        } else {
            self.fill_drops.insert(id, dropped);
        }
    }

    /// Wire an `mpsc::Sender<DisplayEvent>` to receive async events
    /// emitted by Compositor state mutations. If unset, events are
    /// silently dropped (tests, headless smoke). Frescod sets this to
    /// a fan-out forwarder that broadcasts to per-connection writer
    /// threads.
    pub fn set_event_sink(&mut self, sink: mpsc::Sender<DisplayEvent>) {
        self.event_sink = Some(sink);
    }

    /// Push an event to the sink if one is wired. No-op if not.
    /// Send failures (receiver dropped) are silently ignored — the
    /// connection is being torn down.
    pub fn emit(&self, ev: DisplayEvent) {
        if let Some(sink) = &self.event_sink {
            let _ = sink.send(ev);
        }
    }

    /// Pre-upload a unit quad mesh and a dark gray material to CAS
    /// for window-decoration rendering. Call once at server startup.
    pub fn init_decorations(&mut self, cas: &mut CasStore) {
        // Unit quad: (-0.5,-0.5)..(0.5,0.5) in world units.
        let verts: [f32; 12] = [
            -0.5, -0.5, 0.0,
             0.5, -0.5, 0.0,
             0.5,  0.5, 0.0,
            -0.5,  0.5, 0.0,
        ];
        let idx: [u16; 6] = [0, 1, 2, 0, 2, 3];

        let mut vb = vec![0u8; 8 + verts.len() * 4];
        vb[0..2].copy_from_slice(&0x0102u16.to_le_bytes()); // vertex_data type
        vb[2..4].copy_from_slice(&1u16.to_le_bytes());
        for (i, f) in verts.iter().enumerate() {
            vb[8 + i * 4..8 + i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        let vh = cas.store_pinned(&vb);

        let mut ib = vec![0u8; 8 + idx.len() * 2];
        ib[0..2].copy_from_slice(&0x0103u16.to_le_bytes()); // index_data type
        ib[2..4].copy_from_slice(&1u16.to_le_bytes());
        for (i, v) in idx.iter().enumerate() {
            ib[8 + i * 2..8 + i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        let ih = cas.store_pinned(&ib);

        // Mesh blob: type=0x0100, flags=0x0100 (POSITION f32x3 only)
        let mut mb = vec![0u8; 80];
        mb[0..2].copy_from_slice(&0x0100u16.to_le_bytes());
        mb[2..4].copy_from_slice(&1u16.to_le_bytes());
        mb[4..8].copy_from_slice(&0x0100u32.to_le_bytes());
        mb[8..12].copy_from_slice(&(verts.len() as u32 / 3).to_le_bytes());
        mb[12..16].copy_from_slice(&(idx.len() as u32).to_le_bytes());
        mb[16..48].copy_from_slice(&vh);
        mb[48..80].copy_from_slice(&ih);
        self.titlebar_mesh = cas.store_pinned(&mb);
        self.solid_quad_mesh = self.titlebar_mesh;

        self.bake_theme_assets(cas);

        log::info!("decorations: titlebar mesh={:02x}{:02x}.. material={:02x}{:02x}..",
            self.titlebar_mesh[0], self.titlebar_mesh[1],
            self.titlebar_material[0], self.titlebar_material[1]);
    }

    /// Bake theme-derived blobs (titlebar material, title-text
    /// material) into CAS. Call after init_decorations and again
    /// whenever the theme changes.
    pub fn bake_theme_assets(&mut self, cas: &mut CasStore) {
        // Titlebar fill material — textured if a titlebar_texture is
        // set, solid otherwise. The titlebar mesh has POSITION-only
        // verts; the textured pipeline expects POSITION+UV. We rebuild
        // the mesh accordingly when texture mode changes.
        if let Some(tex_hash) = self.theme.titlebar_texture {
            // NODE_MATERIAL_TEXTURED (0x0203) — albedo hash + tint.
            let mut tmat = vec![0u8; 44];
            tmat[0..2].copy_from_slice(&0x0203u16.to_le_bytes());
            tmat[2..4].copy_from_slice(&1u16.to_le_bytes());
            tmat[8..40].copy_from_slice(&tex_hash);
            tmat[40..44].copy_from_slice(&self.theme.titlebar_color.to_le_bytes());
            self.titlebar_material = cas.store_pinned(&tmat);
            // POSITION+UV unit quad. Stride 20 bytes = 5 floats.
            self.titlebar_mesh = build_textured_quad_mesh(cas);
        } else {
            // NODE_MATERIAL_SOLID (0x0200).
            let mut mat = vec![0u8; 16];
            mat[0..2].copy_from_slice(&0x0200u16.to_le_bytes());
            mat[2..4].copy_from_slice(&1u16.to_le_bytes());
            mat[8..12].copy_from_slice(&self.theme.titlebar_color.to_le_bytes());
            self.titlebar_material = cas.store_pinned(&mat);
        }

        // Title-text glyph material (always solid — text never uses
        // a texture in this scheme).
        let mut tmat = vec![0u8; 16];
        tmat[0..2].copy_from_slice(&0x0200u16.to_le_bytes());
        tmat[2..4].copy_from_slice(&1u16.to_le_bytes());
        tmat[8..12].copy_from_slice(&self.theme.title_text_color.to_le_bytes());
        self.title_text_material = cas.store_pinned(&tmat);

        // Close-button material.
        let mut cmat = vec![0u8; 16];
        cmat[0..2].copy_from_slice(&0x0200u16.to_le_bytes());
        cmat[2..4].copy_from_slice(&1u16.to_le_bytes());
        cmat[8..12].copy_from_slice(&self.theme.close_button_color.to_le_bytes());
        self.close_button_material = cas.store_pinned(&cmat);

        // Title-text glyph material.
        let mut tmat = vec![0u8; 16];
        tmat[0..2].copy_from_slice(&0x0200u16.to_le_bytes());
        tmat[2..4].copy_from_slice(&1u16.to_le_bytes());
        tmat[8..12].copy_from_slice(&self.theme.title_text_color.to_le_bytes());
        self.title_text_material = cas.store_pinned(&tmat);
    }

    /// Replace the active theme and re-bake any CAS-resident assets.
    /// Decorations on the next compose pass will reflect the new
    /// theme. Window titles are NOT re-laid-out automatically —
    /// caller should call rebuild_titles() if title text size changed.
    pub fn set_theme(&mut self, theme: Theme, cas: &mut CasStore) {
        self.theme = theme;
        self.bake_theme_assets(cas);
    }

    /// Install the title font. Subsequent rebuild_window_title calls
    /// produce glyph paths from this font.
    pub fn set_font(&mut self, font_bytes: &[u8]) {
        self.font = FontData::load(font_bytes);
    }

    /// (Re)build the cached title-glyph hashes for one window. Call
    /// after window.title or theme.title_text_size changes. No-op if
    /// no font is installed or the title is empty.
    pub fn rebuild_window_title(&mut self, id: WindowId, cas: &mut CasStore) {
        if self.font.is_none() {
            log::warn!("rebuild_window_title({}): no font installed", id);
            return;
        }
        let (title, win_w) = match self.windows.get(&id) {
            Some(w) => (w.title.clone(), w.size.0),
            None => { log::warn!("rebuild_window_title({}): unknown window", id); return; }
        };
        let theme = &self.theme;
        let avail = (win_w
            - theme.title_padding_x
            - theme.close_button_size
            - theme.close_button_inset
            - theme.close_button_gutter)
            .max(0.0);
        let font = self.font.as_mut().unwrap();
        let size = theme.title_text_size;
        let layout = if title.is_empty() {
            Vec::new()
        } else if font.text_width(&title, size) <= avail {
            font.layout_text(cas, &title, size, 0.0, 0.0)
        } else {
            // Doesn't fit — find longest prefix p such that
            // width(p + "…") ≤ avail. If even "…" alone doesn't fit,
            // render nothing.
            let ell_w = font.text_width("…", size);
            if ell_w > avail {
                Vec::new()
            } else {
                let target = avail - ell_w;
                let mut acc = 0.0;
                let mut end = 0;
                for (i, ch) in title.char_indices() {
                    let c = if ch == ' ' { 'n' } else { ch };
                    let aw = font.advance_width(c, size);
                    if acc + aw > target { break; }
                    acc += aw;
                    end = i + ch.len_utf8();
                }
                let truncated = format!("{}…", &title[..end]);
                font.layout_text(cas, &truncated, size, 0.0, 0.0)
            }
        };
        let win = self.windows.get_mut(&id).unwrap();
        win.title_glyphs = layout;
        log::info!("rebuild_window_title({}): title={:?} glyphs={}",
            id, title, win.title_glyphs.len());
    }

    /// Rebuild title glyph caches for every window. Use after the
    /// font or title_text_size changes.
    pub fn rebuild_all_titles(&mut self, cas: &mut CasStore) {
        let ids: Vec<WindowId> = self.windows.keys().copied().collect();
        for id in ids {
            self.rebuild_window_title(id, cas);
        }
    }

    pub fn new() -> Self {
        Self::new_with_window0(
            Arc::new(Mutex::new(SceneGraph::new())),
            Arc::new(Mutex::new(SlotTable::new())),
        )
    }

    /// The strip now holds `rows` (device pixels): pop-ups and new windows
    /// go below it, and a window still where frescod opened it, at
    /// `(0, the old rows)`, moves to just below the new strip. Anything
    /// placed by the app's hint, a WM or a drag stays put; a WM lays out
    /// again on the `DisplayChanged` that follows.
    pub fn set_strip_rows(&mut self, rows: f32) {
        let old = self.popup_top;
        self.popup_top = rows;
        if old == rows {
            return;
        }
        for w in self.windows.values_mut() {
            if w.id != 0 && w.popup.is_none() && w.slot.is_none() && w.pos == (0.0, old) {
                w.pos.1 = rows;
            }
        }
    }

    pub fn create(&mut self, owner: ClientId, size: (u32, u32)) -> WindowId {
        self.create_for(owner, 0, size)
    }

    /// [`Compositor::create`] for a client whose uid is known (0: not yet).
    /// A lock decides by the uid whether the window is shown, so it has to
    /// be there from the start.
    pub fn create_for(&mut self, owner: ClientId, uid: u32, size: (u32, u32)) -> WindowId {
        /* Take the next free id, wrapping past u16::MAX and skipping the
         * screen (0). A saturating counter handed id 65535 to every window
         * after the 65535th, replacing a live window (another client's)
         * in the table. Ids in use are bounded far below u16::MAX. */
        let mut id = self.next_id.max(1);
        while self.windows.contains_key(&id) || id == CHROME_LAYER {
            id = id.checked_add(1).unwrap_or(1);
        }
        self.next_id = id.checked_add(1).unwrap_or(1);
        let mut w = Window::new(id, owner, (size.0 as f32, size.1 as f32));
        w.owner_uid = uid;
        w.pos = (0.0, self.popup_top);
        w.z = self.z_order.len() as u32;
        w.scale_milli = self.new_scale_milli;
        if self.mint_embed_tokens {
            w.embed_token = random_token();
        }
        self.windows.insert(id, w);
        self.z_order.push(id);
        self.apply_lock();
        /* Tell the session a surface appeared. The WM reconciles on this
         * to place the newcomer; everyone else ignores it. (next_id starts
         * at 1, so this is never the implicit screen window 0.) */
        self.emit(DisplayEvent::WindowCreated { window_id: id as u32 });
        id
    }

    /// Resize a window to (`width`, `height`) in logical pixels and
    /// emit `DisplayEvent::WindowResized` if dimensions actually
    /// changed. No-op (returns false) if the window doesn't exist.
    /// Used by:
    ///   - the input-reader's edge-drag completion (M2.7 wires this)
    ///   - DPI-watcher (also emits DpiChanged)
    ///   - explicit WM policy paths (snap-to-edge, tiling)
    pub fn resize_window(&mut self, id: WindowId, width: u32, height: u32) -> bool {
        let Some(win) = self.windows.get_mut(&id) else { return false; };
        let new_size = (width as f32, height as f32);
        if win.size == new_size {
            return false;
        }
        win.size = new_size;
        let scale_milli = win.scale_milli;
        self.emit(DisplayEvent::WindowResized {
            window_id: id as u32,
            width, height, scale_milli,
        });
        true
    }

    /// Set window `id`'s scale (device pixels per point). Emits
    /// `WindowDpiChanged`, which its client is told as
    /// `EV_WINDOW_RESIZED`.
    /// The scale (thousandths) of the monitor under desktop point (x, y):
    /// pointer motion is in points, so it is turned into device pixels at
    /// this scale (resolution-independence.md §8). Off every monitor, the
    /// scale new windows open at.
    pub fn scale_at(&self, x: f32, y: f32) -> u32 {
        self.output_scales
            .iter()
            .find(|(r, _)| x >= r[0] && x < r[2] && y >= r[1] && y < r[3])
            .map_or(self.new_scale_milli, |&(_, s)| s)
    }

    pub fn set_window_dpi(&mut self, id: WindowId, scale_factor: f32) -> bool {
        let Some(w) = self.windows.get_mut(&id) else { return false };
        w.scale_milli = (scale_factor * 1000.0).round() as u32;
        let (width, height) = (w.size.0 as u32, w.size.1 as u32);
        self.emit(DisplayEvent::WindowDpiChanged {
            window_id: id as u32, scale_factor, width, height,
        });
        true
    }

    /// Set window `id`'s scale and size together, `width` x `height`
    /// device pixels at `scale_factor`, and tell its client both in one
    /// `WindowDpiChanged`. A split renderer is told a window's new scale
    /// with the size it has at it: set one at a time, the client heard of
    /// the one between, the new scale over the old size (a 48 px bar at
    /// 1.5, 32 pt), and laid out for it.
    pub fn rescale_window(&mut self, id: WindowId, scale_factor: f32, width: u32, height: u32) -> bool {
        let Some(w) = self.windows.get_mut(&id) else { return false };
        w.size = (width as f32, height as f32);
        self.set_window_dpi(id, scale_factor)
    }

    /// Notify the window's owner that the user has requested close
    /// (clicked the X / pressed the close key). Toolkit decides
    /// whether to confirm + send `OP_WINDOW_DESTROY` or
    /// `OP_WINDOW_REQUEST_CLOSE` in response.
    pub fn request_close(&mut self, id: WindowId) -> bool {
        if !self.windows.contains_key(&id) {
            return false;
        }
        self.emit(DisplayEvent::WindowCloseRequested { window_id: id as u32 });
        true
    }

    /// Record the WM's occlusion decision (`OP_WM_SET_RENDERING`) and emit
    /// `WindowVisibilityChanged` when effective visibility (`rendering && !hidden`)
    /// actually transitions. Returns `false` if `id` is unknown.
    pub fn set_rendering(&mut self, id: WindowId, rendering: bool) -> bool {
        let Some(w) = self.windows.get_mut(&id) else {
            return false;
        };
        let before = w.effectively_visible();
        w.rendering = rendering;
        let after = w.effectively_visible();
        if before != after {
            self.emit(DisplayEvent::WindowVisibilityChanged {
                window_id: id as u32,
                visible: after,
            });
        }
        true
    }

    /// Set whether `id` is off screen, and say so where that changes whether
    /// it is seen: a renderer draws no window it was told is hidden, so one
    /// shown without this word stays blank. A window that the lock or the
    /// seat keeps out is not shown: it waits for them, and comes back with
    /// the others unless it is hidden meanwhile.
    fn set_hidden(&mut self, id: WindowId, hidden: bool) {
        self.lock_hidden.retain(|&w| w != id);
        if !hidden && self.kept_out(id) {
            self.lock_hidden.push(id);
            return self.set_hidden_now(id, true);
        }
        self.set_hidden_now(id, hidden);
    }

    /// [`Self::set_hidden`], whatever the lock and the seat say.
    fn set_hidden_now(&mut self, id: WindowId, hidden: bool) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        let before = w.effectively_visible();
        w.hidden = hidden;
        let visible = w.effectively_visible();
        if before != visible {
            self.emit(DisplayEvent::WindowVisibilityChanged { window_id: id as u32, visible });
        }
    }

    /// The topmost window that can have the focus unasked, or else the screen
    /// (0). Not a pop-up:
    /// one that grabs has the keys as such, a tooltip takes none; nor a
    /// notification. Nor a slot's child, which has the keys only once a
    /// press (or its parent) gives them, within its parent (`embed_focus`):
    /// with the focus itself it would keep them from a press on the parent.
    fn next_focus(&self) -> Option<WindowId> {
        let can = |&id: &WindowId| id != 0 && !self.is_notification(id) && self.windows.get(&id).is_some_and(|w| !w.hidden && w.popup.is_none() && w.slot.is_none());
        self.z_order.iter().rev().copied().find(can).or_else(|| self.windows.contains_key(&0).then_some(0))
    }

    /// Destroy returns the focus shift caused by removing `id`, if
    /// any (the destroyed window had focus and a new top now owns
    /// it). Caller emits a FOCUS-blurred for `id` regardless.
    pub fn destroy_with_focus_shift(&mut self, id: WindowId, by: ClientId)
        -> (bool, Option<FocusChange>)
    {
        let allowed = self.windows.get(&id).map(|w| w.owner == by).unwrap_or(false);
        if !allowed { return (false, None); }
        self.dismiss_popups(|_, at| at == id, fresco_protocol::popup_dismiss::PARENT);
        self.windows.remove(&id);
        self.fill_drops.remove(&id);
        self.z_order.retain(|&w| w != id);
        self.release_slots_in(id);
        let shift = if self.focus == Some(id) {
            let new_focus = self.next_focus();
            self.focus = new_focus;
            new_focus.map(|n| FocusChange { prev: Some(id), new: n })
        } else { None };
        if let Some(fc) = &shift {
            self.emit(DisplayEvent::WindowFocusChanged {
                window_id: fc.new as u32, gained: true, cause: fresco_protocol::focus_cause::PROGRAM,
            });
        }
        self.emit(DisplayEvent::WindowDestroyed { window_id: id as u32 });
        (true, shift)
    }

    /// Backward-compat wrapper. New callers should prefer
    /// `destroy_with_focus_shift` so they can emit FOCUS completions.
    /// `OP_WINDOW_FOCUS_PARENT`: `by`'s embedded window `id`, with the
    /// keys, gives them to the window it is embedded in. Refused (false)
    /// for another client's window, one in no slot, or one without the
    /// keys: a child gives focus away, it never takes it.
    pub fn focus_parent(&mut self, id: WindowId, by: ClientId) -> bool {
        let Some(w) = self.windows.get(&id) else { return false };
        let Some(slot) = w.slot.filter(|_| w.owner == by) else { return false };
        if self.embed_child_focused() == Some(id) {
            self.set_embed_focus(None, fresco_protocol::focus_cause::KEYBOARD);
            return true;
        }
        if self.focus != Some(id) {
            return false;
        }
        self.set_focus_no_raise_by(Some(slot.parent), fresco_protocol::focus_cause::KEYBOARD);
        self.focus == Some(slot.parent)
    }

    /// `OP_WINDOW_GUARD`: `by`'s own window guards `rect` of itself, or
    /// none. A rect must be non-empty and start inside the window (frescod
    /// checks it fits each frame); refused (false) for another client's
    /// window.
    pub fn set_guard(&mut self, id: WindowId, by: ClientId, rect: Option<[i32; 4]>) -> bool {
        let Some(w) = self.windows.get_mut(&id).filter(|w| w.owner == by) else { return false };
        if rect.is_some_and(|[x, y, rw, rh]| x < 0 || y < 0 || rw <= 0 || rh <= 0) {
            w.guard = None;
            return false;
        }
        w.guard = rect;
        true
    }

    /// `OP_WINDOW_FOCUS_EMBED`: `by`'s window `parent`, with the keys,
    /// gives them to the child shown in its topmost slot (a sheet's
    /// parent never: the sheet holds them). Refused for another client's
    /// window, one without the keys, or one with no child shown.
    pub fn focus_embed(&mut self, parent: WindowId, by: ClientId) -> bool {
        self.focus_embed_at(parent, by, None)
    }

    /// `OP_WINDOW_FOCUS_EMBED_AT`: as [`Self::focus_embed`], for the
    /// topmost child whose slot holds `at` (parent window pixels), or any
    /// slot with `None`.
    pub fn focus_embed_at(&mut self, parent: WindowId, by: ClientId, at: Option<[f32; 2]>) -> bool {
        let Some(w) = self.windows.get(&parent) else { return false };
        if w.owner != by || (w.slot.is_some() && !self.is_sheet(parent)) || self.base_keyboard_window() != parent || self.key_popup().is_some() || self.lock.is_some() {
            return false;
        }
        let child = self
            .windows
            .iter()
            .filter(|(_, c)| !c.hidden && c.slot.is_some_and(|s| s.parent == parent && at.is_none_or(|[x, y]| {
                let [sx, sy, sw, sh] = s.rect;
                x >= sx && y >= sy && x < sx + sw && y < sy + sh
            })))
            .max_by_key(|(&id, c)| (c.slot.map_or(0, |s| s.z), id))
            .map(|(&id, _)| id);
        match child {
            Some(c) => {
                self.set_embed_focus(Some(c), fresco_protocol::focus_cause::KEYBOARD);
                true
            }
            None => false,
        }
    }

    /// The slot child that has the keys now: the press-chosen one, while
    /// it is shown in a slot of the focused window.
    pub fn embed_child_focused(&self) -> Option<WindowId> {
        let e = self.embed_focus?;
        (self.lock.is_none() && self.key_popup().is_none() && self.embed_in(e, self.base_keyboard_window()) && !self.island_held(e)).then_some(e)
    }

    /// Whether `e` is an island something is composed over: it takes no
    /// input, pointer or keys, while it is.
    pub fn island_held(&self, e: WindowId) -> bool {
        self.is_island(e) && self.shown.as_ref().is_some_and(|s| self.island_covered_in(s.iter().map(|l| (l.id, l.rect)), e))
    }

    /// `cause`: POINTER for a press, KEYBOARD for a hand-over by Tab or F6
    /// (`focus_parent`, `focus_embed_at`).
    fn set_embed_focus(&mut self, to: Option<WindowId>, cause: u8) {
        if self.embed_focus == to {
            return;
        }
        if let Some(old) = self.embed_focus.take() {
            if self.windows.contains_key(&old) {
                self.emit(DisplayEvent::WindowFocusChanged { window_id: old as u32, gained: false, cause });
            }
        }
        self.embed_focus = to;
        if let Some(n) = to {
            self.emit(DisplayEvent::WindowFocusChanged { window_id: n as u32, gained: true, cause });
        }
    }

    /// A primary press landed on `target` (frescod's input paths): a
    /// press in a slot child gives that child the keys within its parent
    /// (limen.md §6); a press on a window that is no slot takes them back
    /// to the window itself. Which top-level window is focused stays the
    /// window manager's.
    pub fn press_focus(&mut self, target: WindowId) {
        let Some(w) = self.windows.get(&target) else { return };
        if w.slot.is_some() {
            self.set_embed_focus(Some(target), fresco_protocol::focus_cause::POINTER);
        } else if self.embed_focus.and_then(|e| self.windows.get(&e)).and_then(|e| e.slot).is_some_and(|s| s.parent == target) {
            self.set_embed_focus(None, fresco_protocol::focus_cause::POINTER);
        }
    }

    /// Set `id`'s minimum size (points, each side at most
    /// [`MAX_MIN_SIZE_PT`]; 0 = none) and tell the WM if it changed.
    pub fn set_min_size(&mut self, id: WindowId, pt: (u32, u32)) {
        let pt = (pt.0.min(MAX_MIN_SIZE_PT), pt.1.min(MAX_MIN_SIZE_PT));
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.min_size != pt {
            w.min_size = pt;
            self.emit(DisplayEvent::WindowMinSize { window_id: id as u32 });
            // A sheet is sized by frescod: it grows to its minimum.
            if self.is_sheet(id) {
                self.place_slots();
            }
        }
    }

    pub fn destroy(&mut self, id: WindowId, by: ClientId) -> bool {
        let allowed = self.windows.get(&id).map(|w| w.owner == by).unwrap_or(false);
        if !allowed { return false; }
        self.dismiss_popups(|_, at| at == id, fresco_protocol::popup_dismiss::PARENT);
        self.windows.remove(&id);
        self.z_order.retain(|&w| w != id);
        self.release_slots_in(id);
        if self.focus == Some(id) { self.focus = self.next_focus(); }
        self.emit(DisplayEvent::WindowDestroyed { window_id: id as u32 });
        true
    }

    /// Collect render items from windows above the screen (id != 0)
    /// in z-order, translating each item's world matrix by the
    /// window's screen position. The screen window (id 0) is rendered
    /// from its own scene; this returns just the floating overlay.
    /// Decoration items for a single window. Used by backends that
    /// interleave decorations with per-window FBO blits so a
    /// lower-z window's titlebar doesn't end up on top of a higher-z
    /// window's content.
    pub fn compose_overlay_for(&self, id: u16) -> Vec<crate::scene::graph::RenderItem> {
        let mut out = Vec::new();
        if id == 0 { return out; }
        if let Some(win) = self.windows.get(&id) {
            self.append_decorations(win, &mut out);
        }
        out
    }

    pub fn compose_overlay(&self) -> Vec<crate::scene::graph::RenderItem> {
        let mut out = Vec::new();
        for &id in &self.z_order {
            if id == 0 { continue; }
            let Some(win) = self.windows.get(&id) else { continue; };
            self.append_decorations(win, &mut out);
        }
        out
    }

    /// Emit titlebar + close-button + title-text RenderItems for one
    /// window into `out`. Shared by `compose_overlay` (all windows in
    /// z-order) and `compose_overlay_for` (single window).
    fn append_decorations(
        &self,
        win: &Window,
        out: &mut Vec<crate::scene::graph::RenderItem>,
    ) {
        // Decorations are drawn in screen-pixel space via
        // FLAG_OVERLAY (renderer uses ortho-pixel projection for
        // these). The titlebar sits just above the window's content
        // rect.
        let bar_h = self.theme.titlebar_height;
        let bar_w = win.size.0;
        let bar_x = win.pos.0;
        let bar_y = win.pos.1 - bar_h;

        // Titlebar.
        if self.titlebar_mesh != NULL_HASH {
            let cx = bar_x + bar_w * 0.5;
            let cy = bar_y + bar_h * 0.5;
            let mut m = [0.0f32; 16];
            m[0]  = bar_w;
            m[5]  = bar_h;
            m[10] = 1.0;
            m[15] = 1.0;
            m[12] = cx;
            m[13] = cy;
            out.push(crate::scene::graph::RenderItem {
                world_matrix: m,
                mesh:         self.titlebar_mesh,
                material:     self.titlebar_material,
                render_order: 0,
                flags:        0x01,
                stencil_fill: false,
                clip_rect:    None,
            });
        }

        // Close button drawn BEFORE text so subsequent stencil ops
        // can't corrupt its render.
        let (cbx, cby) = close_button_center(&self.theme, win);
        let cs = self.theme.close_button_size;
        if self.close_button_material != NULL_HASH
           && self.solid_quad_mesh != NULL_HASH
        {
            let mut bm = [0.0f32; 16];
            bm[0]  = cs;
            bm[5]  = cs;
            bm[10] = 1.0;
            bm[15] = 1.0;
            bm[12] = cbx;
            bm[13] = cby;
            out.push(crate::scene::graph::RenderItem {
                world_matrix: bm,
                mesh:         self.solid_quad_mesh,
                material:     self.close_button_material,
                render_order: 2,
                flags:        0x01,
                stencil_fill: false,
                clip_rect:    None,
            });
        }

        // Title text. Clipped so glyphs can't bleed into the
        // close-button column on long titles.
        if !win.title_glyphs.is_empty()
           && self.title_text_material != NULL_HASH
        {
            let baseline_y = bar_y + bar_h * 0.7;
            let origin_x = bar_x + self.theme.title_padding_x;
            let gap = self.theme.close_button_gutter;
            let (clip_x, clip_w) = match self.theme.close_button_side {
                ButtonSide::Right => {
                    let right = (cbx - cs * 0.5 - gap).max(origin_x);
                    (origin_x, right - origin_x)
                }
                ButtonSide::Left => {
                    let left = (cbx + cs * 0.5 + gap).max(origin_x);
                    let right = bar_x + bar_w - self.theme.title_padding_x;
                    (left, (right - left).max(0.0))
                }
            };
            let title_clip = Some([clip_x, bar_y, clip_w, bar_h]);
            for (ph_hash, gx, gy) in &win.title_glyphs {
                let mut tm = [0.0f32; 16];
                tm[0]  =  1.0;
                tm[5]  = -1.0;
                tm[10] =  1.0;
                tm[15] =  1.0;
                tm[12] = origin_x + *gx;
                tm[13] = baseline_y + *gy;
                out.push(crate::scene::graph::RenderItem {
                    world_matrix: tm,
                    mesh:         *ph_hash,
                    material:     self.title_text_material,
                    render_order: 1,
                    flags:        0x01,
                    stencil_fill: true,
                    clip_rect:    title_clip,
                });
            }
        }
    }

    /// Cursor (logical pixels) hits the titlebar of which window?
    /// Walks z-order top-down. Window 0 (the screen) has no titlebar.
    pub fn hit_titlebar(&self, x: f32, y: f32) -> Option<WindowId> {
        for &id in self.z_order.iter().rev() {
            if id == 0 { continue; }
            let Some(w) = self.windows.get(&id) else { continue; };
            let (px, py) = w.pos;
            let bw = w.size.0;
            let bh = self.theme.titlebar_height;
            if x >= px && x < px + bw && y >= py - bh && y < py {
                return Some(id);
            }
        }
        None
    }

    /// Cursor near a window's outer border, returning the edges to
    /// drag. Searches top-down z-order. Hit zone is a band of width
    /// `RESIZE_EDGE_BAND` straddling the window's outer perimeter
    /// (titlebar top + content sides/bottom). Returns the bitmask of
    /// involved edges; corners produce two bits set.
    pub fn hit_resize_edge(&self, x: f32, y: f32) -> Option<(WindowId, u8)> {
        let band = RESIZE_EDGE_BAND;
        let bh = self.theme.titlebar_height;
        for &id in self.z_order.iter().rev() {
            if id == 0 { continue; }
            let Some(w) = self.windows.get(&id) else { continue; };
            let (px, py) = w.pos;
            let (sw, sh) = w.size;
            // Outer rect: x ∈ [px, px+sw), y ∈ [py-bh, py+sh).
            let x0 = px;
            let y0 = py - bh;
            let x1 = px + sw;
            let y1 = py + sh;
            // Outside the outer band? skip.
            if x < x0 - band || x >= x1 + band || y < y0 - band || y >= y1 + band {
                continue;
            }
            // In the safe interior (more than `band` from any edge)?
            // not a resize hit — fall through to titlebar/content.
            if x >= x0 + band && x < x1 - band && y >= y0 + band && y < y1 - band {
                continue;
            }
            let mut e = 0u8;
            if x < x0 + band { e |= RESIZE_EDGE_L; }
            if x >= x1 - band { e |= RESIZE_EDGE_R; }
            if y < y0 + band { e |= RESIZE_EDGE_T; }
            if y >= y1 - band { e |= RESIZE_EDGE_B; }
            if e != 0 { return Some((id, e)); }
        }
        None
    }

    /// Cursor hits the content area of which window? Top-down.
    pub fn hit_content(&self, x: f32, y: f32) -> Option<WindowId> {
        for &id in self.z_order.iter().rev() {
            if id == 0 { continue; }
            let Some(w) = self.windows.get(&id) else { continue; };
            let (px, py) = w.pos;
            let (sw, sh) = w.size;
            if x >= px && x < px + sw && y >= py && y < py + sh {
                return Some(id);
            }
        }
        None
    }

    /// Move a window to the top of the z-order and give it focus.
    /// Returns `Some(FocusChange)` only if focus actually moved;
    /// caller emits FOCUS completions for `prev` (blurred) and `new`
    /// (focused). Window 0 (screen) is treated as a normal id here.
    /// Set focus to `id` (or `None`) **without** touching the z-order —
    /// the WM's declarative layout (`OP_WM_DECLARE_LAYOUT`) declares z from
    /// roles separately from which surface holds focus, so focus must not
    /// imply raise here (a focused document can sit under a HUD). Updates
    /// the per-window focus flags and emits the focus-change events.
    pub fn set_focus_no_raise(&mut self, id: Option<WindowId>) {
        self.set_focus_no_raise_by(id, fresco_protocol::focus_cause::UNKNOWN)
    }

    /// [`Self::set_focus_no_raise`], saying what moved the focus
    /// (`fresco_protocol::focus_cause`): the WM declares it.
    pub fn set_focus_no_raise_by(&mut self, id: Option<WindowId>, cause: u8) {
        let id = id.filter(|i| !self.windows.get(i).is_some_and(|w| w.hidden));
        if self.focus == id { return; }
        self.focus_dismisses_popups(id);
        let prev = self.focus;
        if let Some(p) = prev { if let Some(w) = self.windows.get_mut(&p) { w.focus = false; } }
        if let Some(n) = id  { if let Some(w) = self.windows.get_mut(&n) { w.focus = true; } }
        self.focus = id;
        if let Some(p) = prev {
            self.emit(DisplayEvent::WindowFocusChanged { window_id: p as u32, gained: false, cause });
        }
        if let Some(n) = id {
            self.emit(DisplayEvent::WindowFocusChanged { window_id: n as u32, gained: true, cause });
        }
    }

    fn is_chrome_layer(&self, id: WindowId) -> bool {
        let Some(w) = self.windows.get(&id) else {
            return false;
        };
        w.role == WmRole::Chrome
            || (w.popup.is_some()
                && self.hosted_by(id).is_none()
                && self
                    .windows
                    .get(&self.popup_root(id))
                    .is_some_and(|r| r.role == WmRole::Chrome))
    }

    /// Put shell chrome (`WmRole::Chrome`) and its own pop-ups above every
    /// application surface so apps cannot draw over the bar or dock overlay,
    /// and Forum's `Hud` windows (only forum-wm gets the role) above those:
    /// no app pop-up can cover the screenshot overlay's words or buttons.
    pub fn layer_chrome(&mut self) {
        let is_hud = |s: &Self, id: WindowId| s.windows.get(&id).is_some_and(|w| w.role == WmRole::Hud);
        let (rest, hud): (Vec<WindowId>, Vec<WindowId>) = self.z_order.iter().partition(|&&id| !is_hud(self, id));
        let (mut z, chrome): (Vec<WindowId>, Vec<WindowId>) =
            rest.iter().partition(|&&id| !self.is_chrome_layer(id));
        z.extend(chrome);
        z.extend(hud);
        if z != self.z_order {
            for (i, &id) in z.iter().enumerate() {
                if let Some(w) = self.windows.get_mut(&id) {
                    w.z = i as u32;
                }
            }
            self.z_order = z;
        }
    }

    fn is_notification(&self, id: WindowId) -> bool {
        self.windows.get(&id).is_some_and(|w| w.role == WmRole::Notification)
    }

    /// Put notification windows above every other window, keeping each
    /// group's order (docs/spec/tabula.md §5).
    pub fn layer_notifications(&mut self) {
        let (mut z, notes): (Vec<WindowId>, Vec<WindowId>) =
            self.z_order.iter().partition(|&&id| !self.is_notification(id));
        z.extend(notes);
        if z != self.z_order {
            for (i, &id) in z.iter().enumerate() {
                if let Some(w) = self.windows.get_mut(&id) {
                    w.z = i as u32;
                }
            }
            self.z_order = z;
        }
    }

    /// Keep notification windows inside `band` (`[x, y, w, h]`): shrink
    /// one that is larger (its client hears the new size) and move it in.
    pub fn clamp_notifications(&mut self, band: [i32; 4]) {
        self.place_slots();
        let (bx, by, bw, bh) = (band[0] as f32, band[1] as f32, band[2].max(1) as f32, band[3].max(1) as f32);
        let ids: Vec<WindowId> = self.windows.keys().copied().filter(|&id| self.is_notification(id)).collect();
        for id in ids {
            let size = self.windows[&id].size;
            // No size yet means "the screen's": the band's, here.
            let fit = |v: f32, max: f32| if v >= 1.0 { v.min(max).floor() } else { max };
            let (w, h) = (fit(size.0, bw), fit(size.1, bh));
            if (w, h) != size {
                self.resize_window(id, w as u32, h as u32);
            }
            if let Some(win) = self.windows.get_mut(&id) {
                win.pos = (win.pos.0.clamp(bx, bx + bw - w), win.pos.1.clamp(by, by + bh - h));
            }
        }
        self.layer_notifications();
    }

    /// The window keys go to: the focused one, else the topmost that is
    /// not a notification (0: none).
    pub fn keyboard_window(&self) -> u32 {
        if self.lock.is_some() {
            return self.lock_keyboard_window();
        }
        // An open menu takes the keys (fresco-popups.md §1).
        if let Some(p) = self.key_popup() {
            return p as u32;
        }
        let base = self.base_keyboard_window();
        // ★ A covered island takes no keys either, even one it already had
        // (navigator-ui.md §6.3): they go to its parent until it is clear.
        match self.embed_focus.filter(|&e| self.embed_in(e, base) && !self.island_held(e)) {
            Some(e) => e as u32,
            None => base as u32,
        }
    }

    /// The window the keys go to before a slot's child is considered: the
    /// focus, or with none the topmost window (a sheet's, while it holds it).
    fn base_keyboard_window(&self) -> WindowId {
        let w = match self.focus.unwrap_or(0) {
            0 => self.next_focus().unwrap_or(0),
            f => f,
        };
        // A sheet takes the keys of the window it holds (scrinium.md §4.4).
        if w != 0 && self.held(w) {
            let parent = self.windows.get(&w).and_then(|x| x.slot).map_or(w, |s| s.parent);
            return self.key_target(parent);
        }
        w
    }

    /// Whether `e` is shown in a slot of `parent`.
    fn embed_in(&self, e: WindowId, parent: WindowId) -> bool {
        self.z_order.contains(&e) && self.windows.get(&e).is_some_and(|w| !w.hidden && w.slot.is_some_and(|s| s.parent == parent))
    }

    /// Make `child` a credential slot at `rect` in `parent` (`None`:
    /// release it): the window-management stand-in for limend.
    pub fn bind_credential(&mut self, child: WindowId, parent: WindowId, rect: Option<[f32; 4]>) -> bool {
        self.bind_slot(child, parent, fresco_protocol::slot::kind::CREDENTIAL, rect, 0).is_ok()
    }

    /// The window `token` names, if any lives.
    pub fn window_by_token(&self, token: &[u8; 16]) -> Option<WindowId> {
        if *token == [0; 16] {
            return None;
        }
        self.windows.iter().find(|(_, w)| w.embed_token == *token).map(|(&id, _)| id)
    }

    /// Make `child` a slot of `kind` at `rect` in `parent`, shown right
    /// above it (with the parent's other slots in `z` order, see
    /// [`Compositor::place_slots`]); `None` releases it and hides `child`
    /// again. Refused
    /// (a `fresco_protocol::slot::refusal`) for an unknown window, the
    /// same window twice, a parent that is a slot itself, a child that
    /// hosts slots, is a notification or sits in another parent, or a
    /// bad kind or rect.
    pub fn bind_slot(&mut self, child: WindowId, parent: WindowId, kind: u8, rect: Option<[f32; 4]>, z: u8) -> Result<(), u8> {
        self.bind_slot_keep(child, parent, kind, rect, z, false)
    }

    /// [`Self::bind_slot`]; with `keep_shown` a release (`rect: None`)
    /// leaves the child on screen as a window of its own, tied to `parent`
    /// (picture-in-picture), instead of hiding it.
    pub fn bind_slot_keep(&mut self, child: WindowId, parent: WindowId, kind: u8, rect: Option<[f32; 4]>, z: u8, keep_shown: bool) -> Result<(), u8> {
        use fresco_protocol::slot::{kind as k, refusal};
        if child == 0 || parent == 0 || !self.windows.contains_key(&child) || !self.windows.contains_key(&parent) {
            return Err(refusal::UNKNOWN_WINDOW);
        }
        let sign_in_page = kind == k::SIGN_IN_PAGE;
        let parent_slot = self.windows[&parent].slot;
        let smime_picker = kind == k::SMIME_PICKER;
        let parent_is_outer_sheet = parent_slot.is_some_and(|s| {
            s.kind == k::SHEET && self.windows.get(&s.parent).is_some_and(|w| w.slot.is_none())
        });
        if (sign_in_page || smime_picker) && !parent_is_outer_sheet {
            return Err(refusal::INVALID);
        }
        let kind = match kind {
            k::SIGN_IN_PAGE => k::ISLAND,
            k::SMIME_PICKER => k::SHEET,
            other => other,
        };
        let c = &self.windows[&child];
        let ok = child != parent
            && (parent_slot.is_none() || (parent_is_outer_sheet && (kind == k::CREDENTIAL || sign_in_page || smime_picker)))
            && c.role != WmRole::Notification
            && c.slot.is_none_or(|s| s.parent == parent)
            && c.kept_by.is_none_or(|p| p == parent)
            && (!self.windows.values().any(|w| w.slot.is_some_and(|s| s.parent == child))
                || (kind == k::SHEET && c.slot.is_some_and(|s| s.kind == k::SHEET && s.parent == parent)))
            && matches!(kind, k::PLAIN | k::CREDENTIAL | k::ISLAND | k::SHEET | k::UNDER)
            // One sheet per parent.
            && (kind != k::SHEET || !self.windows.iter().any(|(&id, w)| id != child && w.slot.is_some_and(|s| s.parent == parent && s.kind == k::SHEET)))
            && rect.is_none_or(|r| r.iter().all(|v| v.is_finite()) && r[2] >= 1.0 && r[3] >= 1.0);
        if !ok {
            return Err(refusal::INVALID);
        }
        match rect {
            Some(rect) => {
                let w = self.windows.get_mut(&child).unwrap();
                w.slot = Some(Slot { parent, rect, kind, z });
                w.kept_by = None;
                self.set_hidden(child, false);
                self.place_slots();
            }
            None if keep_shown => {
                // Only a child shown in its slot now: keep_shown never
                // brings a hidden window up.
                let w = self.windows.get_mut(&child).unwrap();
                if w.slot.is_none() || w.hidden {
                    return Err(refusal::INVALID);
                }
                w.island_stop = None;
                w.slot = None;
                w.kept_by = Some(parent);
                if !self.z_order.contains(&child) {
                    self.z_order.push(child);
                }
                self.apply_lock();
            }
            None => {
                let w = self.windows.get_mut(&child).unwrap();
                w.island_stop = None;
                w.slot = None;
                w.kept_by = None;
                self.release_slots_in(child);
                self.hide(child);
            }
        }
        Ok(())
    }

    /// Release every slot in `parent` (it went): their windows hide.
    fn release_slots_in(&mut self, parent: WindowId) {
        let kids: Vec<WindowId> = self.windows.iter()
            .filter(|(_, w)| w.slot.is_some_and(|s| s.parent == parent) || w.kept_by == Some(parent))
            .map(|(&id, _)| id).collect();
        for id in kids {
            let w = self.windows.get_mut(&id).unwrap();
            w.island_stop = None;
            w.slot = None;
            w.kept_by = None;
            self.release_slots_in(id);
            self.hide(id);
        }
    }

    /// Take `id` off screen: out of `z_order`, and out of focus.
    pub fn hide(&mut self, id: WindowId) {
        if !self.windows.contains_key(&id) { return; }
        // Its pop-ups go with it.
        self.dismiss_popups(|_, at| at == id && at != 0, fresco_protocol::popup_dismiss::PARENT);
        self.set_hidden(id, true);
        self.z_order.retain(|&z| z != id);
        if self.focus == Some(id) {
            self.set_focus_no_raise(None);
        }
        if self.embed_focus == Some(id) {
            self.embed_focus = None;
        }
    }

    /// Put each slot where its parent says, at its size clipped to the
    /// parent, right above its parent (so the parent cannot draw over
    /// it), or for `UNDER` right below. A parent's slots stack plain below
    /// credential, then by `z`, then by window id. A slot whose parent is off screen, or that the
    /// parent's edge clips away entirely, is off screen too.
    pub fn place_slots(&mut self) {
        let mut slots: Vec<(WindowId, Slot)> =
            self.windows.iter().filter_map(|(&id, w)| w.slot.map(|c| (id, c))).collect();
        /* Each goes in right above its parent, under those placed before
         * it: the topmost first. */
        let rank = |id: WindowId, c: &Slot| {
            use fresco_protocol::slot::kind;
            let outer_sheet = c.kind == kind::SHEET && self.windows.get(&c.parent).is_some_and(|w| w.slot.is_none());
            (outer_sheet, c.kind == kind::SHEET, c.kind == kind::CREDENTIAL, c.z, id)
        };
        slots.sort_by(|a, b| rank(b.0, &b.1).cmp(&rank(a.0, &a.1)));
        // By parent, the lowest window placed under it so far.
        let mut lowest: std::collections::HashMap<WindowId, WindowId> = Default::default();
        for (id, c) in slots {
            let Some((ppos, psize, pscale)) = self.windows.get(&c.parent).map(|p| (p.pos, p.size, p.scale_milli)) else {
                self.windows.get_mut(&id).unwrap().slot = None;
                self.hide(id);
                continue;
            };
            self.z_order.retain(|&w| w != id);
            let [x, y, w, h] = if c.kind == fresco_protocol::slot::kind::SHEET {
                // The larger of the role's size and the sheet's own
                // minimum, capped to the parent's monitor below the bar,
                // and kept on it (resolution-independence.md §7.1).
                let min = self.windows[&id].min_size;
                let want = (c.rect[2].max(min.0 as f32), c.rect[3].max(min.1 as f32));
                let centre = (ppos.0 + psize.0 / 2.0, ppos.1 + psize.1 / 2.0);
                let room = self.bounds_at(centre.0, centre.1, false).map(|b| [b[0] - ppos.0, b[1] - ppos.1, b[2], b[3]]);
                sheet_rect_in(psize, want, pscale, room)
            } else {
                c.rect
            };
            let (w, h) = if c.kind == fresco_protocol::slot::kind::SHEET {
                (w, h) // placed by frescod, not clipped to the parent
            } else {
                ((x + w).min(psize.0) - x.max(0.0), (y + h).min(psize.1) - y.max(0.0))
            };
            let Some(at) = self.z_order.iter().position(|&w| w == c.parent).filter(|_| w >= 1.0 && h >= 1.0) else {
                continue;
            };
            let size = (w.floor(), h.floor());
            if self.windows[&id].size != size {
                self.resize_window(id, size.0 as u32, size.1 as u32);
            }
            let (x, y) = if c.kind == fresco_protocol::slot::kind::SHEET { (x, y) } else { (x.max(0.0), y.max(0.0)) };
            self.windows.get_mut(&id).unwrap().pos = (ppos.0 + x, ppos.1 + y);
            if c.kind == fresco_protocol::slot::kind::UNDER {
                let over = lowest.insert(c.parent, id).unwrap_or(c.parent);
                let at = self.z_order.iter().position(|&w| w == over).unwrap_or(at);
                self.z_order.insert(at, id);
            } else {
                self.z_order.insert(at + 1, id);
            }
        }
        for (i, &id) in self.z_order.iter().enumerate() {
            if let Some(w) = self.windows.get_mut(&id) {
                w.z = i as u32;
            }
        }
        self.place_popups();
        self.apply_lock();
    }

    pub fn raise(&mut self, id: WindowId) -> Option<FocusChange> {
        self.raise_by(id, fresco_protocol::focus_cause::UNKNOWN)
    }

    /// [`Self::raise`], saying what moved the focus
    /// (`fresco_protocol::focus_cause`).
    pub fn raise_by(&mut self, id: WindowId, cause: u8) -> Option<FocusChange> {
        if !self.z_order.iter().any(|&w| w == id) {
            return None;
        }
        self.z_order.retain(|&w| w != id);
        self.z_order.push(id);
        self.layer_chrome();
        self.layer_notifications();
        if self.focus != Some(id) {
            self.focus_dismisses_popups(Some(id));
        }
        self.place_slots(); // its slots come up with it
        let prev = self.focus;
        self.focus = Some(id);
        if prev == Some(id) {
            None
        } else {
            if let Some(p) = prev {
                self.emit(DisplayEvent::WindowFocusChanged {
                    window_id: p as u32, gained: false, cause,
                });
            }
            self.emit(DisplayEvent::WindowFocusChanged {
                window_id: id as u32, gained: true, cause,
            });
            Some(FocusChange { prev, new: id })
        }
    }

    /// A top-level window that remote input may act on (fenestra.md §3.4):
    /// on screen (so not behind the lock), not held by a sheet, not a
    /// slot or a pop-up.
    fn remote_target(&self, id: WindowId) -> bool {
        id != 0
            && self.z_order.contains(&id)
            && !self.held(id)
            && self.windows.get(&id).is_some_and(|w| !w.hidden && w.slot.is_none() && w.popup.is_none())
    }

    /// Per-app remote sessions: the person moved to window `id` on the
    /// viewer. It is raised and takes the keys (cause `REMOTE`). False when
    /// it may not, which includes while a window of a trusted sheet uid
    /// (`guarded`: Sigillum, Arca's prompts) is on screen: a viewer never
    /// covers one or takes the local person's keys from it.
    pub fn remote_focus(&mut self, id: WindowId, guarded: &[u32]) -> bool {
        if !self.remote_target(id) {
            return false;
        }
        let trusted_up = self.z_order.iter().any(|w| self.windows.get(w).is_some_and(|w| !w.hidden && w.owner_uid != 0 && guarded.contains(&w.owner_uid)));
        if trusted_up {
            return false;
        }
        self.raise_by(id, fresco_protocol::focus_cause::REMOTE);
        true
    }

    /// Per-app remote sessions: the person resized window `id` on the
    /// viewer to `w` x `h` device pixels (§6.4). Never below the window's
    /// minimum size at its scale, never past `max` (the screen). False
    /// when it may not.
    pub fn remote_resize(&mut self, id: WindowId, w: u32, h: u32, max: (u32, u32)) -> bool {
        if !self.remote_target(id) {
            return false;
        }
        let Some(win) = self.windows.get(&id) else { return false };
        let min = |pt: u32| fresco_protocol::pt_to_device(pt as f32, win.scale_milli);
        let (w, h) = (w.max(min(win.min_size.0)).min(max.0).max(1), h.max(min(win.min_size.1)).min(max.1).max(1));
        self.resize_window(id, w, h);
        true
    }

    /// Per-app remote sessions (fenestra.md §3.4): the pointer at `(x, y)`
    /// inside window `id`, which the viewer shows apart from the others
    /// even where the host stacks them over each other. The cursor moves
    /// to that point of the screen; what is hit there is taken when it is
    /// `id` or a slot or pop-up of it, else `id` itself. A window that is
    /// not on screen, or that a sheet holds, takes nothing (0), nor does
    /// a point on one of its islands that the host's screen shows covered
    /// (navigator-ui.md §6.3): the island's own rule, whoever covers it.
    pub fn pointer_in(&mut self, id: WindowId, x: f32, y: f32) -> (WindowId, (f32, f32)) {
        let Some(pos) = self.windows.get(&id).filter(|w| !w.hidden && id != 0).map(|w| w.pos) else {
            return (0, (x, y));
        };
        if !self.z_order.contains(&id) || self.held(id) {
            return (0, (x, y));
        }
        let at = (pos.0 + x, pos.1 + y);
        self.cursor = at;
        let (hit, local) = self.pointer_target(at.0, at.1);
        let ours = hit == id
            || self.windows.get(&hit).is_some_and(|w| w.slot.is_some_and(|s| s.parent == id) || w.popup.as_ref().is_some_and(|p| p.parent == id));
        if ours {
            return (hit, local);
        }
        let covered_island = self.shown.as_ref().is_some_and(|shown| {
            shown.iter().any(|l| {
                let [x0, y0, x1, y1] = l.rect;
                let inside = at.0 >= x0 as f32 && at.0 < x1 as f32 && at.1 >= y0 as f32 && at.1 < y1 as f32;
                inside
                    && self.is_island(l.id)
                    && self.windows.get(&l.id).and_then(|w| w.slot).is_some_and(|s| s.parent == id)
                    && self.island_covered_in(shown.iter().map(|l| (l.id, l.rect)), l.id)
            })
        });
        if covered_island {
            (0, (x, y))
        } else {
            (id, (x, y))
        }
    }

    /// The window the pointer at screen (`x`, `y`) is over, and the point
    /// in that window's coordinates. Hits the layers last composed
    /// ([`Compositor::shown`]): a window the WM stopped rendering, or one
    /// with no frame yet, is not on screen and gets nothing, and a pixel a
    /// window left (nearly) transparent goes to whatever shows through it. Over no
    /// window it is window 0, the background, whose events go to the WM
    /// alone.
    pub fn pointer_target(&self, x: f32, y: f32) -> (WindowId, (f32, f32)) {
        let Some(shown) = &self.shown else {
            let id = self.hit_test(x, y).filter(|&id| !self.held(id)).unwrap_or(0);
            let pos = if id == 0 { (0.0, 0.0) } else { self.windows.get(&id).map(|w| w.pos).unwrap_or((0.0, 0.0)) };
            return (id, (x - pos.0, y - pos.1));
        };
        for l in shown.iter().rev() {
            let [x0, y0, x1, y1] = l.rect;
            let inside = x >= x0 as f32 && x < x1 as f32 && y >= y0 as f32 && y < y1 as f32;
            let chrome = l.id == CHROME_LAYER;
            if l.id == 0 || !inside || (!chrome && !self.windows.contains_key(&l.id)) {
                continue;
            }
            // A window with a sheet over it takes no pointer input, nor
            // do its other slots.
            if self.held(l.id) {
                return (0, (x, y));
            }
            let local = (x - x0 as f32, y - y0 as f32);
            if let Some(a) = &l.alpha {
                if a(local.0 as u32, local.1 as u32) < MIN_HIT_ALPHA {
                    continue; // nothing visible of this window here
                }
            }
            if chrome {
                return (0, (x, y)); // the WM's, like the background
            }
            // A covered island takes no input (navigator-ui.md §6.3).
            if self.is_island(l.id) && self.island_covered_in(shown.iter().map(|l| (l.id, l.rect)), l.id) {
                return (0, (x, y));
            }
            return (l.id, local);
        }
        (0, (x, y))
    }

    /// The sheet shown over `parent`, if one is (scrinium.md §4.4).
    pub fn sheet_of(&self, parent: WindowId) -> Option<WindowId> {
        self.windows.iter()
            .find(|(_, w)| w.slot.is_some_and(|s| s.parent == parent && s.kind == fresco_protocol::slot::kind::SHEET) && !w.hidden)
            .map(|(&id, _)| id)
            .filter(|id| self.z_order.contains(id))
    }

    /// Whether `id` is held by a sheet: it has one over it, or it is
    /// another slot of a parent that has one.
    pub fn held(&self, id: WindowId) -> bool {
        if self.sheet_of(id).is_some() {
            return true;
        }
        let parent = self.windows.get(&id).and_then(|w| w.slot).map(|s| s.parent);
        parent.is_some_and(|p| self.sheet_of(p).is_some_and(|sh| sh != id))
    }

    /// Where keys for `id` go: the sheet over it while one is shown, else
    /// `id` itself.
    pub fn key_target(&self, id: WindowId) -> WindowId {
        match self.sheet_of(id) {
            Some(sheet) => self.sheet_of(sheet).unwrap_or(sheet),
            None => id,
        }
    }

    /// Whether `id` is bound as a sheet slot.
    pub fn is_sheet(&self, id: WindowId) -> bool {
        self.windows.get(&id).and_then(|w| w.slot).is_some_and(|s| s.kind == fresco_protocol::slot::kind::SHEET)
    }

    /// Whether `id` is bound as an island slot.
    pub fn is_island(&self, id: WindowId) -> bool {
        self.windows.get(&id).and_then(|w| w.slot).is_some_and(|s| s.kind == fresco_protocol::slot::kind::ISLAND)
    }

    /// Whether `island` is covered among `layers`, another island of its
    /// own parent wholly inside it aside ([`island_covered_but`]).
    pub fn island_covered_in(&self, layers: impl Iterator<Item = (WindowId, [i32; 4])>, island: WindowId) -> bool {
        let parent = self.windows.get(&island).and_then(|w| w.slot).map(|s| s.parent);
        island_covered_but(layers, island, |id| {
            id != island && self.is_island(id) && parent.is_some() && self.windows.get(&id).and_then(|w| w.slot).map(|s| s.parent) == parent
        })
    }

    /// Phase-B1c entry point: which window contains (x, y) at the top
    /// of the z-order? Returns None if none.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<WindowId> {
        for &id in self.z_order.iter().rev() {
            if let Some(w) = self.windows.get(&id) {
                let (wx, wy) = w.pos;
                let (ww, wh) = (w.size.0 as f32, w.size.1 as f32);
                if x >= wx && x < wx + ww && y >= wy && y < wy + wh {
                    return Some(id);
                }
            }
        }
        None
    }
}

/// Where a sheet of `size` points goes in a parent of `psize` device
/// pixels at `scale_milli` (parent coordinates, device pixels): centred
/// across, `SHEET_TOP` points down or centred if the parent is shorter
/// than that leaves room for, never above the parent's top; whole pixels.
pub fn sheet_rect(psize: (f32, f32), size: (f32, f32), scale_milli: u32) -> [f32; 4] {
    let k = scale_milli as f32 / 1000.0;
    let (w, h) = ((size.0 * k).floor().max(1.0), (size.1 * k).floor().max(1.0));
    let x = ((psize.0 - w) / 2.0).floor();
    let y = (SHEET_TOP * k).floor().min(((psize.1 - h) / 2.0).floor()).max(0.0);
    [x, y, w, h]
}

/// [`sheet_rect`], with the sheet kept inside `room` (parent coordinates,
/// device pixels: the parent's monitor below the bar) when given: no
/// larger than it, less [`SHEET_MARGIN`] points each side where it fits,
/// and moved onto it where the parent hangs off it.
pub fn sheet_rect_in(psize: (f32, f32), size: (f32, f32), scale_milli: u32, room: Option<[f32; 4]>) -> [f32; 4] {
    let Some([rx, ry, rw, rh]) = room else { return sheet_rect(psize, size, scale_milli) };
    let k = scale_milli as f32 / 1000.0;
    let m = SHEET_MARGIN * k;
    let cap = |want: f32, room: f32| (want * k).floor().min(if room > 2.0 * m + 1.0 { room - 2.0 * m } else { room }).max(1.0);
    let (w, h) = (cap(size.0, rw), cap(size.1, rh));
    let x = ((psize.0 - w) / 2.0).floor();
    let y = (SHEET_TOP * k).floor().min(((psize.1 - h) / 2.0).floor()).max(0.0);
    let fit = |v: f32, len: f32, lo: f32, room: f32| {
        let (lo_m, hi_m) = if room >= len + 2.0 * m { (lo + m, lo + room - m) } else { (lo, lo + room) };
        if v + len > hi_m { (hi_m - len).floor().max(lo) } else if v < lo_m { lo_m.ceil().min(lo + room - len) } else { v }
    };
    [fit(x, w, rx, rw), fit(y, h, ry, rh), w, h]
}

/// The least gap between a sheet and its monitor's edges, in points,
/// where the monitor has room for it.
pub const SHEET_MARGIN: f32 = 16.0;

/// How far below its parent's top edge a sheet sits, in points.
pub const SHEET_TOP: f32 = 48.0;

/// Whether anything composed above `island` overlaps it: `layers` bottom
/// to top as composed, frescod's own chrome (which frames the island)
/// left out.
pub fn island_covered(layers: impl Iterator<Item = (WindowId, [i32; 4])>, island: WindowId) -> bool {
    island_covered_but(layers, island, |_| false)
}

/// As [`island_covered`], leaving out the layers `nested` names when they
/// lie wholly inside the island: another island of the same parent, such
/// as a live page's frame over its page (navigator-islands.md I6.5). It is
/// an engine of its own, framed and tagged by frescod, so the island under
/// it keeps its input everywhere else, and the frame takes its own.
pub fn island_covered_but(layers: impl Iterator<Item = (WindowId, [i32; 4])>, island: WindowId, nested: impl Fn(WindowId) -> bool) -> bool {
    let mut at: Option<[i32; 4]> = None;
    for (id, r) in layers {
        match at {
            None if id == island => at = Some(r),
            None => {}
            Some(a) => {
                let inside = r[0] >= a[0] && r[1] >= a[1] && r[2] <= a[2] && r[3] <= a[3];
                if id != CHROME_LAYER && a[0] < r[2] && r[0] < a[2] && a[1] < r[3] && r[1] < a[3] && !(inside && nested(id)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Center pixel position of the close button on a window's
/// titlebar. Theme controls inset, side, and size.
fn close_button_center(theme: &Theme, win: &Window) -> (f32, f32) {
    let bar_y = win.pos.1 - theme.titlebar_height;
    let cy = bar_y + theme.titlebar_height * 0.5;
    let half = theme.close_button_size * 0.5;
    let cx = match theme.close_button_side {
        ButtonSide::Left  => win.pos.0 + theme.close_button_inset + half,
        ButtonSide::Right => win.pos.0 + win.size.0 - theme.close_button_inset - half,
    };
    (cx, cy)
}

/// Cursor (logical pixels) hits the close button of which window?
/// Top-down z-order. Returns None if no hit.
pub fn hit_close_button(comp: &Compositor, x: f32, y: f32) -> Option<WindowId> {
    let half = comp.theme.close_button_size * 0.5;
    for &id in comp.z_order.iter().rev() {
        if id == 0 { continue; }
        let Some(w) = comp.windows.get(&id) else { continue; };
        let (cx, cy) = close_button_center(&comp.theme, w);
        if (x - cx).abs() <= half && (y - cy).abs() <= half {
            return Some(id);
        }
    }
    None
}

// ★ No image decoder lives in Fresco (navigator threat model §2.4). A
// `load_texture_from_path` that decoded JPEG/PNG with the `image` crate sat
// here with no caller; it was removed with the dependency, so a decoder
// cannot drift back onto the display path by being already linked. Pixels
// reach Fresco decoded and shape-checked, never as encoded bytes.

/// POSITION+UV unit quad (stride 20 = f32x5). Replaces the
/// position-only titlebar mesh when the theme uses a textured fill.
fn build_textured_quad_mesh(cas: &mut CasStore) -> Hash256 {
    #[rustfmt::skip]
    let verts: [f32; 20] = [
        -0.5, -0.5, 0.0, 0.0, 0.0,
         0.5, -0.5, 0.0, 1.0, 0.0,
         0.5,  0.5, 0.0, 1.0, 1.0,
        -0.5,  0.5, 0.0, 0.0, 1.0,
    ];
    let idx: [u16; 6] = [0, 1, 2, 0, 2, 3];

    let mut vb = vec![0u8; 8 + verts.len() * 4];
    vb[0..2].copy_from_slice(&0x0102u16.to_le_bytes());
    vb[2..4].copy_from_slice(&1u16.to_le_bytes());
    for (i, f) in verts.iter().enumerate() {
        vb[8 + i * 4..8 + i * 4 + 4].copy_from_slice(&f.to_le_bytes());
    }
    let vh = cas.store_pinned(&vb);

    let mut ib = vec![0u8; 8 + idx.len() * 2];
    ib[0..2].copy_from_slice(&0x0103u16.to_le_bytes());
    ib[2..4].copy_from_slice(&1u16.to_le_bytes());
    for (i, v) in idx.iter().enumerate() {
        ib[8 + i * 2..8 + i * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }
    let ih = cas.store_pinned(&ib);

    let mut mb = vec![0u8; 80];
    mb[0..2].copy_from_slice(&0x0100u16.to_le_bytes());
    mb[2..4].copy_from_slice(&1u16.to_le_bytes());
    // POSITION (0x0100) | UV0 (0x0400) → stride 20.
    mb[4..8].copy_from_slice(&(0x0100u32 | 0x0400u32).to_le_bytes());
    mb[8..12].copy_from_slice(&4u32.to_le_bytes());
    mb[12..16].copy_from_slice(&6u32.to_le_bytes());
    mb[16..48].copy_from_slice(&vh);
    mb[48..80].copy_from_slice(&ih);
    cas.store_pinned(&mb)
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn comp_with_sink() -> (Compositor, mpsc::Receiver<DisplayEvent>) {
        let (tx, rx) = mpsc::channel();
        let mut c = Compositor::new();
        c.set_event_sink(tx);
        (c, rx)
    }

    /// Helper: assert the next event matches a pattern, with a short
    /// timeout to avoid hanging if the event was never emitted.
    fn expect_event(rx: &mpsc::Receiver<DisplayEvent>) -> DisplayEvent {
        rx.recv_timeout(Duration::from_millis(100))
            .expect("expected DisplayEvent within 100ms")
    }

    /// Drain queued events — notably the `WindowCreated` that `create()`
    /// now emits — so a test can assert on the event under test alone.
    fn drain(rx: &mpsc::Receiver<DisplayEvent>) {
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn no_sink_silently_drops() {
        let mut c = Compositor::new();
        let id = c.create(/*owner=*/ 7, (100, 100));
        /* No sink wired; resize must not panic. */
        assert!(c.resize_window(id, 200, 200));
    }

    #[test]
    fn resize_emits_event() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx); // discard the WindowCreated from create()
        assert!(c.resize_window(id, 320, 240));
        match expect_event(&rx) {
            DisplayEvent::WindowResized { window_id, width, height, scale_milli } => {
                assert_eq!(window_id, id as u32);
                assert_eq!((width, height, scale_milli), (320, 240, 1000));
            }
            other => panic!("expected WindowResized, got {other:?}"),
        }
    }

    #[test]
    fn resize_no_op_emits_nothing() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx); // discard the WindowCreated from create()
        /* Same dimensions — must not emit. */
        assert!(!c.resize_window(id, 100, 100));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn raise_emits_focus_changed_pair() {
        let (mut c, rx) = comp_with_sink();
        let a = c.create(7, (100, 100));
        let b = c.create(7, (100, 100));
        drain(&rx); // discard the WindowCreated events from create()
        /* Initial focus is window 0; raise a → focus shifts. */
        let fc = c.raise(a).expect("focus moved");
        assert_eq!(fc.new, a);
        /* Two events: window 0 lost focus, window a gained. */
        match expect_event(&rx) {
            DisplayEvent::WindowFocusChanged { window_id: 0, gained: false, .. } => {}
            other => panic!("expected window 0 lost focus, got {other:?}"),
        }
        match expect_event(&rx) {
            DisplayEvent::WindowFocusChanged { window_id, gained: true, .. } => {
                assert_eq!(window_id, a as u32);
            }
            other => panic!("expected window a gained focus, got {other:?}"),
        }
        /* Raise b → another shift. */
        let _ = c.raise(b);
        match expect_event(&rx) {
            DisplayEvent::WindowFocusChanged { gained: false, .. } => {}
            other => panic!("expected lost-focus, got {other:?}"),
        }
        match expect_event(&rx) {
            DisplayEvent::WindowFocusChanged { gained: true, .. } => {}
            other => panic!("expected gained-focus, got {other:?}"),
        }
    }

    #[test]
    fn destroy_with_focus_shift_emits_event() {
        let (mut c, rx) = comp_with_sink();
        let a = c.create(7, (100, 100));
        c.raise(a);
        /* Drain the focus-shift events from raise(). */
        while rx.try_recv().is_ok() {}
        /* Destroy a — focus shifts back to whatever was second. */
        let (ok, _shift) = c.destroy_with_focus_shift(a, 7);
        assert!(ok);
        match expect_event(&rx) {
            DisplayEvent::WindowFocusChanged { gained: true, .. } => {}
            other => panic!("expected focus event from destroy, got {other:?}"),
        }
    }

    #[test]
    fn close_request_emits() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx); // discard the WindowCreated from create()
        assert!(c.request_close(id));
        match expect_event(&rx) {
            DisplayEvent::WindowCloseRequested { window_id } => {
                assert_eq!(window_id, id as u32);
            }
            other => panic!("expected close-requested, got {other:?}"),
        }
    }

    #[test]
    fn dpi_change_emits() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx); // discard the WindowCreated from create()
        assert!(c.set_window_dpi(id, 2.0));
        match expect_event(&rx) {
            DisplayEvent::WindowDpiChanged { window_id, scale_factor, width, height } => {
                assert_eq!(window_id, id as u32);
                assert_eq!((scale_factor, width, height), (2.0, 100, 100));
            }
            other => panic!("expected DPI event, got {other:?}"),
        }
    }

    #[test]
    fn create_emits_window_created() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        match expect_event(&rx) {
            DisplayEvent::WindowCreated { window_id } => assert_eq!(window_id, id as u32),
            other => panic!("expected WindowCreated, got {other:?}"),
        }
    }

    #[test]
    fn destroy_emits_window_destroyed() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx); // discard WindowCreated
        assert!(c.destroy(id, 7));
        match expect_event(&rx) {
            DisplayEvent::WindowDestroyed { window_id } => assert_eq!(window_id, id as u32),
            other => panic!("expected WindowDestroyed, got {other:?}"),
        }
    }

    #[test]
    fn fill_drops_are_told_only_when_they_change() {
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (100, 100));
        drain(&rx);
        c.set_fill_drops(id, vec![]);
        assert!(rx.try_recv().is_err(), "nothing dropped, nothing to say");
        c.set_fill_drops(id, vec![(4, 2)]);
        match expect_event(&rx) {
            DisplayEvent::WindowFillsDropped { window_id, dropped } => {
                assert_eq!((window_id, dropped), (id as u32, vec![(4, 2)]));
            }
            other => panic!("expected WindowFillsDropped, got {other:?}"),
        }
        c.set_fill_drops(id, vec![(4, 2)]);
        assert!(rx.try_recv().is_err(), "same set: no event");
        c.set_fill_drops(id, vec![]);
        match expect_event(&rx) {
            DisplayEvent::WindowFillsDropped { dropped, .. } => assert!(dropped.is_empty()),
            other => panic!("expected WindowFillsDropped, got {other:?}"),
        }
        let (op, payload) = encode_event(&DisplayEvent::WindowFillsDropped { window_id: 3, dropped: vec![(9, 1)] }).unwrap();
        assert_eq!(op, fresco_protocol::control::EV_WINDOW_FILLS_DROPPED);
        let e: fresco_protocol::WindowFillsDroppedEvent = fresco_protocol::decode(&payload).unwrap();
        assert_eq!((e.window_id, e.dropped[0].node_id, e.dropped[0].reason), (3, 9, 1));
    }

    #[test]
    fn encode_event_roundtrip() {
        use fresco_protocol::{control, decode, WindowResizedEvent};
        let ev = DisplayEvent::WindowResized {
            window_id: 7, width: 1280, height: 720, scale_milli: 1000,
        };
        let (op, payload) = encode_event(&ev).expect("encode");
        assert_eq!(op, control::EV_WINDOW_RESIZED);
        let decoded: WindowResizedEvent = decode(&payload).expect("decode");
        assert_eq!(decoded.window_id, 7);
        assert_eq!((decoded.width, decoded.height), (1280.0, 720.0));
        assert_eq!((decoded.scale_milli, decoded.buffer_width, decoded.buffer_height), (1000, 1280, 720));
    }

    /// Clients get points: sizes, pointer positions, scroll deltas and
    /// pop-up places divided by the window's scale; a scale change goes
    /// out as a resize (resolution-independence.md §3).
    #[test]
    fn clients_are_told_points() {
        use fresco_protocol::{control, decode, InputPointerButtonEvent, InputPointerScrollEvent, PopupPlacedEvent, WindowResizedEvent};
        let scale_of = |w: u32| (w == 7).then_some((1500, (1200.0, 900.0)));
        let (op, p) = encode_event_with(&DisplayEvent::WindowResized { window_id: 7, width: 1200, height: 900, scale_milli: 1500 }, &scale_of).unwrap();
        assert_eq!(op, control::EV_WINDOW_RESIZED);
        let r: WindowResizedEvent = decode(&p).unwrap();
        assert_eq!((r.width, r.height, r.scale_milli, r.buffer_width, r.buffer_height), (800.0, 600.0, 1500, 1200, 900));
        let (op, p) = encode_event_with(&DisplayEvent::WindowDpiChanged { window_id: 7, scale_factor: 1.5, width: 1200, height: 900 }, &scale_of).unwrap();
        assert_eq!(op, control::EV_WINDOW_RESIZED, "a scale change is a resize");
        assert_eq!(decode::<WindowResizedEvent>(&p).unwrap().width, 800.0);
        let ev = DisplayEvent::InputPointerButton { window_id: 7, x: 300.0, y: 150.0, button: 1, pressed: true, modifiers: 0, activation: [0; 16] };
        let b: InputPointerButtonEvent = decode(&encode_event_with(&ev, &scale_of).unwrap().1).unwrap();
        assert_eq!((b.x, b.y), (200.0, 100.0));
        let ev = DisplayEvent::InputPointerScroll { window_id: 7, dx: 0.0, dy: 45.0, phase: 0 };
        let sc: InputPointerScrollEvent = decode(&encode_event_with(&ev, &scale_of).unwrap().1).unwrap();
        assert_eq!(sc.dy, 45.0, "scroll amounts are points at the source");
        let ev = DisplayEvent::PopupPlaced { window_id: 7, x: 30.0, y: 60.0, width: 300, height: 450, side: 0 };
        let pp: PopupPlacedEvent = decode(&encode_event_with(&ev, &scale_of).unwrap().1).unwrap();
        assert_eq!((pp.x, pp.y, pp.width, pp.height), (20.0, 40.0, 200.0, 300.0));
        // A window it knows nothing of (none, the background): as is.
        let ev = DisplayEvent::InputPointerButton { window_id: 0, x: 300.0, y: 150.0, button: 1, pressed: true, modifiers: 0, activation: [0; 16] };
        let b: InputPointerButtonEvent = decode(&encode_event_with(&ev, &scale_of).unwrap().1).unwrap();
        assert_eq!((b.x, b.y), (300.0, 150.0));
    }

    #[test]
    fn encodes_window_visibility_changed() {
        use fresco_protocol::{control, decode, WindowVisibilityChangedEvent};
        for visible in [false, true] {
            let (op, payload) = encode_event(&DisplayEvent::WindowVisibilityChanged { window_id: 9, visible }).unwrap();
            assert_eq!(op, control::EV_WINDOW_VISIBILITY_CHANGED);
            let p: WindowVisibilityChangedEvent = decode(&payload).unwrap();
            assert_eq!((p.window_id, p.visible), (9, visible));
        }
    }

    /// Each resize or scale change tells its client the window as it was
    /// at that change, however late it is sent: frescod's event fan-out
    /// encodes on another thread, by when the window may have changed
    /// again. Read from the compositor at send time, a resize to 57 px at
    /// 1.25 went out at the later 1.5 (38 pt), and a scale change went
    /// out over a size the window took after it.
    #[test]
    fn resizes_and_scale_changes_are_told_as_they_were() {
        use fresco_protocol::{decode, WindowResizedEvent};
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (1920, 48));
        assert!(c.set_window_dpi(id, 1.25));
        drain(&rx);
        // The WM's new size at the old scale, again, then the new scale.
        assert!(c.resize_window(id, 1920, 57));
        assert!(c.resize_window(id, 1920, 60));
        assert!(c.set_window_dpi(id, 1.5));
        assert!(c.resize_window(id, 1920, 57));
        // Sent only now, the window final at 57 px and 1.5.
        let w = |c: &Compositor| c.windows.get(&id).map(|w| (w.scale_milli, w.size));
        let told: Vec<(f32, u32, u32)> = rx.try_iter().map(|e| {
            let p: WindowResizedEvent = decode(&encode_event_with(&e, &|_| w(&c)).unwrap().1).unwrap();
            (p.height, p.scale_milli, p.buffer_height)
        }).collect();
        assert_eq!(told, vec![
            (45.6, 1250, 57),
            (48.0, 1250, 60),
            (40.0, 1500, 60),
            (38.0, 1500, 57),
        ]);
    }

    /// A scale and the size that goes with it are one change to the
    /// client: one event, both new.
    #[test]
    fn a_rescale_is_one_event_with_both() {
        use fresco_protocol::{decode, WindowResizedEvent};
        let (mut c, rx) = comp_with_sink();
        let id = c.create(7, (1920, 48));
        assert!(c.set_window_dpi(id, 1.25));
        drain(&rx);
        assert!(c.rescale_window(id, 1.5, 1920, 57));
        let told: Vec<WindowResizedEvent> = rx.try_iter().map(|e| decode(&encode_event(&e).unwrap().1).unwrap()).collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!((told[0].width, told[0].height, told[0].scale_milli, told[0].buffer_height), (1280.0, 38.0, 1500, 57));
        assert_eq!(c.windows[&id].size, (1920.0, 57.0));
        assert!(!c.rescale_window(999, 1.5, 1, 1), "no such window");
    }

    /// A sheet's size and its gap below the parent's top are points.
    #[test]
    fn a_sheet_is_placed_in_points() {
        assert_eq!(super::sheet_rect((2000.0, 1500.0), (640.0, 440.0), 1500), [520.0, 72.0, 960.0, 660.0]);
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn a_pointer_in_a_window_reaches_it_under_another() {
        let mut c = Compositor::new();
        let a = c.create(1, (300, 200));
        let b = c.create(2, (300, 200));
        // b is on top of a at the same place; the viewer shows them apart.
        assert_eq!(c.pointer_target(10.0, 10.0).0, b);
        assert_eq!(c.pointer_in(a, 10.0, 10.0), (a, (10.0, 10.0)));
        assert_eq!(c.cursor, (10.0, 10.0));
        assert_eq!(c.pointer_in(b, 5.0, 6.0), (b, (5.0, 6.0)));
        assert_eq!(c.pointer_in(77, 5.0, 6.0).0, 0, "no such window");
        c.windows.get_mut(&a).unwrap().hidden = true;
        assert_eq!(c.pointer_in(a, 5.0, 6.0).0, 0, "not on screen");
    }

    #[test]
    fn a_remote_focus_and_resize_reach_only_a_window_on_screen() {
        let mut c = Compositor::new();
        let a = c.create(1, (300, 200));
        let b = c.create(2, (300, 200));
        assert_ne!(c.focus, Some(a));
        assert!(c.remote_focus(a, &[]));
        assert_eq!((c.focus, c.z_order.last()), (Some(a), Some(&a)), "focused and raised");
        let screen = (1280, 720);
        assert!(c.remote_resize(b, 640, 480, screen));
        assert_eq!(c.windows[&b].size, (640.0, 480.0));
        assert!(c.remote_resize(b, 8192, 8192, screen));
        assert_eq!(c.windows[&b].size, (1280.0, 720.0), "never past the screen");
        c.windows.get_mut(&b).unwrap().min_size = (400, 300);
        assert!(c.remote_resize(b, 100, 100, screen));
        assert_eq!(c.windows[&b].size, (400.0, 300.0), "not below its minimum");
        assert!(!c.remote_focus(77, &[]) && !c.remote_resize(77, 100, 100, screen), "no such window");
        // A trusted sheet's window on screen: no remote focus over it.
        let t = c.create(3, (200, 100));
        c.windows.get_mut(&t).unwrap().owner_uid = 65020;
        assert!(!c.remote_focus(b, &[65020]));
        assert_eq!(c.z_order.last(), Some(&t), "it stays on top");
        assert!(c.remote_focus(b, &[]));
        c.windows.get_mut(&a).unwrap().owner_uid = 1001;
        c.set_lock(Some(vec![65001]));
        assert!(!c.remote_focus(a, &[]) && !c.remote_resize(a, 100, 100, screen), "behind the lock");
    }

    #[test]
    fn a_pointer_in_a_window_reaches_nothing_while_locked() {
        let mut c = Compositor::new();
        let a = c.create(1, (300, 200));
        c.windows.get_mut(&a).unwrap().owner_uid = 1001;
        assert_eq!(c.pointer_in(a, 5.0, 6.0).0, a);
        c.set_lock(Some(vec![65001]));
        assert_eq!(c.pointer_in(a, 5.0, 6.0).0, 0, "an app window behind the lock takes nothing");
        c.set_lock(None);
        assert_eq!(c.pointer_in(a, 5.0, 6.0).0, a);
    }

    #[test]
    fn a_pointer_in_a_window_does_not_reach_its_covered_island() {
        let mut c = Compositor::new();
        let p = c.create(1, (300, 200));
        let i = c.create(1, (100, 100));
        c.windows.get_mut(&i).unwrap().slot = Some(Slot { parent: p, rect: [0.0, 0.0, 100.0, 100.0], kind: fresco_protocol::slot::kind::ISLAND, z: 0 });
        c.windows.get_mut(&i).unwrap().pos = (0.0, 0.0);
        let x = c.create(2, (50, 50));
        c.windows.get_mut(&x).unwrap().pos = (80.0, 80.0);
        // On the host's screen: the parent, its island, and another app's
        // window over the island's corner.
        let layer = |id, rect| ShownLayer { id, rect, alpha: None };
        c.shown = Some(vec![layer(p, [0, 0, 300, 200]), layer(i, [0, 0, 100, 100]), layer(x, [80, 80, 130, 130])]);
        assert_eq!(c.pointer_in(p, 10.0, 10.0).0, 0, "the island is covered: nobody takes it");
        assert_eq!(c.pointer_in(p, 200.0, 150.0).0, p, "the parent's own part");
        c.shown = Some(vec![layer(p, [0, 0, 300, 200]), layer(i, [0, 0, 100, 100])]);
        assert_eq!(c.pointer_in(p, 10.0, 10.0).0, i, "uncovered, the island takes it");
    }

    #[test]
    fn a_new_window_opens_below_the_strip() {
        let mut c = Compositor::new();
        c.popup_top = 36.0;
        let a = c.create(1, (300, 200));
        assert_eq!(c.windows[&a].pos, (0.0, 36.0), "no app content under the trusted strip");
        let b = c.create(1, (300, 200));
        c.windows.get_mut(&b).unwrap().pos = (0.0, 10.0);
        c.set_strip_rows(48.0);
        assert_eq!(c.windows[&a].pos, (0.0, 48.0), "follows the strip when it grows");
        assert_eq!(c.windows[&b].pos, (0.0, 10.0), "a placed window stays");
        c.set_strip_rows(24.0);
        assert_eq!(c.windows[&a].pos, (0.0, 24.0), "and when it shrinks");
    }

    #[test]
    fn notifications_stay_on_top_inside_their_band() {
        let mut c = Compositor::new();
        let a = c.create(1, (300, 200));
        let n = c.create(2, (2000, 50));
        c.windows.get_mut(&n).unwrap().role = WmRole::Notification;
        c.windows.get_mut(&n).unwrap().pos = (-40.0, 900.0);
        let b = c.create(1, (300, 200));
        c.clamp_notifications([1500, 24, 420, 500]);
        assert_eq!(c.z_order.last(), Some(&n), "above a window opened after it");
        let w = &c.windows[&n];
        assert_eq!(w.size, (420.0, 50.0));
        assert_eq!(w.pos, (1500.0, 474.0));
        c.raise(a);
        assert_eq!(c.z_order, vec![0, b, a, n], "a raise does not cover it");
        c.focus = None;
        assert_eq!(c.keyboard_window(), a as u32, "keys never fall to a toast");
        // A credential slot rides just above its parent, at its rect.
        assert!(c.bind_credential(b, a, Some([10.0, 20.0, 150.0, 30.0])));
        c.windows.get_mut(&a).unwrap().pos = (100.0, 100.0);
        c.raise(b);
        c.clamp_notifications([1500, 24, 420, 500]);
        assert_eq!(c.z_order, vec![0, a, b, n]);
        assert_eq!((c.windows[&b].pos, c.windows[&b].size), ((110.0, 120.0), (150.0, 30.0)));
        assert!(!c.bind_credential(a, b, Some([0.0, 0.0, 10.0, 10.0])), "a slot hosts no slot");
    }

    #[test]
    fn an_embed_shows_only_while_bound_in_its_parent() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        c.mint_embed_tokens = true;
        let p = c.create(1, (400, 300));
        let e = c.create(2, (10, 10));
        let other = c.create(3, (100, 100));
        c.hide(e); // what an embed_pending create does
        assert!(!c.z_order.contains(&e));
        c.set_focus_no_raise(Some(e));
        assert_ne!(c.focus, Some(e), "a hidden window takes no focus");
        assert_eq!(c.window_by_token(&c.windows[&e].embed_token), Some(e));
        assert_eq!(c.window_by_token(&[0; 16]), None);

        assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([350.0, 10.0, 100.0, 40.0]), 0), Ok(()));
        let at = c.z_order.iter().position(|&w| w == p).unwrap();
        assert_eq!(c.z_order[at + 1], e, "right above its parent");
        assert_eq!(c.windows[&e].size, (50.0, 40.0), "clipped to the parent's edge");
        assert_eq!(c.bind_slot(e, other, kind::PLAIN, Some([0.0, 0.0, 10.0, 10.0]), 0), Err(refusal::INVALID), "already in another parent");
        assert_eq!(c.bind_slot(e, p, 9, Some([0.0, 0.0, 10.0, 10.0]), 0), Err(refusal::INVALID));
        assert_eq!(c.bind_slot(p, e, kind::PLAIN, Some([0.0, 0.0, 10.0, 10.0]), 0), Err(refusal::INVALID), "a host can't be a slot");
        assert_eq!(c.bind_slot(e, 999, kind::PLAIN, None, 0), Err(refusal::UNKNOWN_WINDOW));

        assert_eq!(c.bind_slot(e, p, kind::PLAIN, None, 0), Ok(()));
        assert!(c.windows[&e].hidden && !c.z_order.contains(&e), "released: hidden again");
        assert_eq!(c.bind_slot(e, p, kind::CREDENTIAL, Some([10.0, 10.0, 200.0, 40.0]), 0), Ok(()));
        assert!(c.z_order.contains(&e));
        assert!(c.destroy(p, 1));
        assert!(c.windows[&e].slot.is_none() && !c.z_order.contains(&e), "its parent went: released and hidden");
    }

    #[test]
    fn a_sheet_is_placed_by_frescod_and_holds_its_parents_input() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        let p = c.create(1, (760, 540));
        let s = c.create(2, (10, 10));
        let s2 = c.create(2, (10, 10));
        // The parent's rect is ignored: only the size counts.
        assert_eq!(c.bind_slot(s, p, kind::SHEET, Some([500.0, 500.0, 640.0, 440.0]), 0), Ok(()));
        let pp = c.windows[&p].pos;
        assert_eq!(c.windows[&s].size, (640.0, 440.0));
        assert_eq!(c.windows[&s].pos, (pp.0 + 60.0, pp.1 + 48.0), "centred across, near the top");
        assert_eq!(c.sheet_of(p), Some(s));
        assert_eq!(c.key_target(p), s, "keys for the parent go to the sheet");
        c.set_focus_no_raise(Some(p));
        assert_eq!(c.keyboard_window(), s as u32, "the focused parent's keys go to its sheet");
        assert_eq!(c.bind_slot(s2, p, kind::SHEET, Some([0.0, 0.0, 10.0, 10.0]), 0), Err(refusal::INVALID), "one sheet per parent");
        // A plain slot of the same parent stays under the sheet.
        assert_eq!(c.bind_slot(s2, p, kind::PLAIN, Some([0.0, 0.0, 760.0, 540.0]), 9), Ok(()));
        let z = |w| c.z_order.iter().position(|&x| x == w).unwrap();
        assert!(z(s) > z(s2) && z(s2) > z(p));
        // No pointer input for the parent, or its slots... the sheet gets its own.
        let (t, _) = c.pointer_target(pp.0 + 10.0, pp.1 + 10.0);
        assert_eq!(t, 0, "the parent and its other slots are held while the sheet is up");
        let (t, local) = c.pointer_target(pp.0 + 70.0, pp.1 + 60.0);
        assert_eq!((t, local), (s, (10.0, 12.0)));
        // A parent smaller than the sheet: it hangs past the edges, centred.
        assert_eq!(super::sheet_rect((400.0, 300.0), (640.0, 440.0), 1000), [-120.0, 0.0, 640.0, 440.0]);
        // Released: the parent takes input again.
        assert_eq!(c.bind_slot(s, p, kind::SHEET, None, 0), Ok(()));
        assert_eq!(c.sheet_of(p), None);
        assert_eq!(c.key_target(p), p);
        assert_eq!(c.keyboard_window(), p as u32);
    }

    #[test]
    fn a_sign_in_page_is_an_island_only_inside_a_sheet() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        let mail = c.create(1, (900, 640));
        let sheet = c.create(2, (720, 540));
        let page = c.create(3, (640, 360));
        let rect = Some([0., 0., 640., 360.]);
        assert_eq!(c.bind_slot(page, mail, kind::SIGN_IN_PAGE, rect, 0), Err(refusal::INVALID));
        c.bind_slot(sheet, mail, kind::SHEET, rect, 0).unwrap();
        assert_eq!(c.bind_slot(page, sheet, kind::ISLAND, rect, 0), Err(refusal::INVALID));
        c.bind_slot(page, sheet, kind::SIGN_IN_PAGE, rect, 0).unwrap();
        assert!(c.is_island(page));
        assert!(c.embed_in(page, sheet));
        c.bind_slot(sheet, mail, kind::SHEET, None, 0).unwrap();
        assert!(!c.z_order.contains(&page));
    }

    #[test]
    fn an_arca_picker_is_modal_inside_one_sheet_and_tears_down_with_it() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        let mail = c.create(1, (900, 640));
        let picker = c.create(2, (640, 440));
        let arca = c.create(3, (680, 520));
        let extra = c.create(4, (100, 100));
        let outer = Some([0., 0., 680., 520.]);
        let inner = Some([0., 0., 640., 440.]);

        assert_eq!(c.bind_slot(picker, mail, kind::SMIME_PICKER, inner, 0), Err(refusal::INVALID));
        c.bind_slot(arca, mail, kind::SHEET, outer, 0).unwrap();
        assert_eq!(c.bind_slot(picker, arca, kind::SHEET, inner, 0), Err(refusal::INVALID));
        c.bind_slot(picker, arca, kind::SMIME_PICKER, inner, 0).unwrap();
        assert_eq!(c.bind_slot(extra, picker, kind::SMIME_PICKER, inner, 0), Err(refusal::INVALID));
        assert_eq!(c.sheet_of(mail), Some(arca));
        assert_eq!(c.sheet_of(arca), Some(picker));
        assert_eq!(c.key_target(mail), picker);
        assert!(c.held(mail) && c.held(arca) && !c.held(picker));
        assert!(c.embed_in(picker, arca));
        let (x, y) = c.windows[&picker].pos;
        assert_eq!(c.pointer_target(x + 4., y + 4.).0, picker);

        c.bind_slot(arca, mail, kind::SHEET, None, 0).unwrap();
        assert!(!c.z_order.contains(&picker));
        assert!(!c.z_order.contains(&arca));
        assert_eq!(c.key_target(mail), mail);
    }

    #[test]
    fn a_sheet_can_host_one_level_of_credential_input() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        let p = c.create(1, (900, 640));
        let sheet = c.create(2, (760, 540));
        let credential = c.create(3, (200, 36));
        let other = c.create(4, (200, 36));
        let rect = Some([20.0, 400.0, 200.0, 36.0]);
        c.bind_slot(sheet, p, kind::SHEET, Some([0.0, 0.0, 760.0, 540.0]), 0).unwrap();
        assert_eq!(c.bind_slot(other, sheet, kind::PLAIN, rect, 0), Err(refusal::INVALID));
        c.bind_slot(credential, sheet, kind::CREDENTIAL, rect, 0).unwrap();
        assert_eq!(c.bind_slot(other, credential, kind::CREDENTIAL, rect, 0), Err(refusal::INVALID));
        let pos = c.windows[&sheet].pos;
        assert_eq!(c.pointer_target(pos.0 + 25.0, pos.1 + 405.0).0, credential);
        c.set_focus_no_raise(Some(p));
        c.press_focus(credential);
        assert_eq!(c.keyboard_window(), credential as u32);
        c.bind_slot(sheet, p, kind::SHEET, None, 0).unwrap();
        assert!(!c.z_order.contains(&credential));
        assert_eq!(c.keyboard_window(), p as u32);
    }

    #[test]
    fn a_sheet_grows_to_its_own_minimum_but_stays_on_its_monitor() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        c.popup_bounds = vec![[0.0, 0.0, 1920.0, 1080.0]];
        let p = c.create(1, (760, 540));
        let s = c.create(2, (10, 10));
        assert_eq!(c.bind_slot(s, p, kind::SHEET, Some([0.0, 0.0, 640.0, 440.0]), 0), Ok(()));
        assert_eq!(c.windows[&s].size, (640.0, 440.0), "the role's size");
        // Text size 200: the picker's minimum outgrows the role's size.
        c.set_min_size(s, (900, 600));
        assert_eq!(c.windows[&s].size, (900.0, 600.0), "grows to its minimum");
        // Only where it is larger: a small minimum keeps the role's size.
        c.set_min_size(s, (300, 700));
        assert_eq!(c.windows[&s].size, (640.0, 700.0));
        // Never past the monitor, less a margin each side, and kept on it.
        c.set_min_size(s, (3000, 3000));
        let (pos, size) = (c.windows[&s].pos, c.windows[&s].size);
        let m = SHEET_MARGIN;
        assert_eq!(size, (1920.0 - 2.0 * m, 1080.0 - 2.0 * m));
        assert_eq!(pos, (m, m), "moved onto the monitor");
        // At scale 2 the same minimum in points is twice the pixels, still capped.
        assert_eq!(sheet_rect_in((760.0, 540.0), (900.0, 600.0), 2000, Some([-200.0, -100.0, 3840.0, 2160.0])), [-168.0, 0.0, 1800.0, 1200.0], "and kept a margin inside the monitor");
    }

    #[test]
    fn an_embed_gives_focus_back_to_its_parent_only() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (400, 300));
        let e = c.create(2, (10, 10));
        let other = c.create(3, (100, 100));
        assert!(!c.focus_parent(e, 2), "in no slot");
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([0.0, 40.0, 400.0, 260.0]), 0), Ok(()));
        c.set_focus_no_raise(Some(other));
        assert!(!c.focus_parent(e, 2), "it has no focus to give");
        assert_eq!(c.focus, Some(other));
        c.set_focus_no_raise(Some(e));
        assert!(!c.focus_parent(e, 3), "not the caller's window");
        assert!(!c.focus_parent(p, 1), "a parent is in no slot");
        assert!(c.focus_parent(e, 2));
        assert_eq!(c.focus, Some(p));
    }

    #[test]
    fn a_new_slot_child_takes_no_keys_by_being_on_top() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (400, 300));
        let e = c.create(2, (10, 10));
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([0.0, 40.0, 400.0, 260.0]), 0), Ok(()));
        c.set_focus_no_raise(None);
        assert_eq!(c.keyboard_window(), p as u32, "no focus: the topmost window, not its viewer");
        c.press_focus(e);
        assert_eq!(c.keyboard_window(), e as u32, "a press in the viewer gives it the keys");
    }

    #[test]
    fn the_focus_of_a_window_that_goes_falls_to_no_slots_child() {
        use fresco_protocol::slot::kind;
        for shift in [false, true] {
            let mut c = Compositor::new();
            let p = c.create(1, (400, 300));
            let e = c.create(2, (10, 10));
            let game = c.create(3, (100, 100));
            assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([0.0, 40.0, 400.0, 260.0]), 0), Ok(()));
            c.raise(game);
            assert_eq!(c.keyboard_window(), game as u32);
            if shift {
                assert!(c.destroy_with_focus_shift(game, 3).0);
            } else {
                assert!(c.destroy(game, 3));
            }
            assert_eq!(c.focus, Some(p));
            c.press_focus(e);
            assert_eq!(c.keyboard_window(), e as u32);
            c.press_focus(p);
            assert_eq!(c.keyboard_window(), p as u32, "a press in the parent has the keys there");
        }
    }

    #[test]
    fn the_focus_of_a_window_that_goes_falls_to_no_hidden_one() {
        let mut c = Compositor::new();
        let seen = c.create(1, (400, 300));
        let kept = c.create(2, (400, 300));
        let gone = c.create(3, (100, 100));
        c.raise(gone);
        c.set_hidden(kept, true);
        assert!(c.destroy(gone, 3));
        assert_eq!(c.focus, Some(seen));
    }

    #[test]
    fn a_press_in_a_slot_gives_its_child_the_keys_inside_the_focused_parent() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (400, 300));
        let e = c.create(2, (10, 10));
        let other = c.create(3, (100, 100));
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([0.0, 40.0, 400.0, 260.0]), 0), Ok(()));
        c.set_focus_no_raise(Some(p));
        assert_eq!(c.keyboard_window(), p as u32);
        c.press_focus(e);
        assert_eq!(c.keyboard_window(), e as u32, "a press in the page: the page has the keys");
        c.set_focus_no_raise(Some(other));
        assert_eq!(c.keyboard_window(), other as u32, "the window manager moved focus away");
        c.set_focus_no_raise(Some(p));
        assert_eq!(c.keyboard_window(), e as u32, "and back: the page still has them");
        c.press_focus(p);
        assert_eq!(c.keyboard_window(), p as u32, "a press in the chrome takes them back");
        c.press_focus(e);
        assert!(!c.focus_parent(e, 3), "not the caller's window");
        assert!(c.focus_parent(e, 2), "the page gives them back");
        assert_eq!(c.keyboard_window(), p as u32);
        assert!(!c.focus_parent(e, 2), "it has none to give now");
        c.press_focus(e);
        c.set_focus_no_raise(None);
        c.raise(p);
        assert_eq!(c.keyboard_window(), e as u32, "no focus (a pop-up went): the topmost window's page has the keys");
        c.hide(e);
        assert_eq!(c.keyboard_window(), p as u32, "a withdrawn page has none");
        assert!(!c.focus_embed(p, 1), "nothing shown to give them to");
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, Some([0.0, 40.0, 400.0, 260.0]), 0), Ok(()));
        c.set_focus_no_raise(Some(p));
        c.press_focus(p);
        assert!(!c.focus_embed(p, 3), "not the caller's window");
        assert!(!c.focus_embed(e, 2), "a child has no slot of its own");
        assert!(!c.focus_embed_at(p, 1, Some([10.0, 10.0])), "no slot under that point");
        assert!(c.focus_embed(p, 1), "F6: the chrome gives the page the keys");
        assert_eq!(c.keyboard_window(), e as u32);
        assert!(c.focus_parent(e, 2));
        let (tx, rx) = mpsc::channel();
        c.set_event_sink(tx);
        assert!(c.focus_embed_at(p, 1, Some([10.0, 50.0])), "Tab into the slot under a point");
        assert_eq!(c.keyboard_window(), e as u32);
        let causes: Vec<u8> = rx.try_iter().filter_map(|ev| match ev { DisplayEvent::WindowFocusChanged { cause, .. } => Some(cause), _ => None }).collect();
        assert!(!causes.is_empty() && causes.iter().all(|c| *c == fresco_protocol::focus_cause::KEYBOARD), "a Tab hand-over is a key, not a click: {causes:?}");
        c.set_focus_no_raise(Some(other));
        assert!(!c.focus_embed(p, 1), "a window without the keys can't hand them on");
    }

    #[test]
    fn a_window_is_told_each_time_it_goes_off_screen_and_comes_back() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let parent = c.create(1, (800, 600));
        let child = c.create(2, (10, 10));
        let menu = c.create(1, (10, 10));
        let (tx, rx) = mpsc::channel();
        c.set_event_sink(tx);
        let told = || -> Vec<(u32, bool)> {
            rx.try_iter()
                .filter_map(|ev| match ev {
                    DisplayEvent::WindowVisibilityChanged { window_id, visible } => Some((window_id, visible)),
                    _ => None,
                })
                .collect()
        };
        // As frescod opens a window that waits to be bound or placed.
        c.hide(child);
        c.hide(menu);
        let (kid, pop) = (child as u32, menu as u32);
        assert_eq!(told(), [(kid, false), (pop, false)]);
        // Bound, moved, and its slot gone again.
        c.bind_slot(child, parent, kind::PLAIN, Some([10.0, 10.0, 100.0, 80.0]), 0).unwrap();
        assert_eq!(told(), [(kid, true)]);
        c.bind_slot(child, parent, kind::PLAIN, Some([20.0, 10.0, 100.0, 80.0]), 0).unwrap();
        assert_eq!(told(), []);
        c.bind_slot(child, parent, kind::PLAIN, None, 0).unwrap();
        assert_eq!(told(), [(kid, false)]);
        // A pop-up shown, dismissed, and shown again.
        c.set_focus_no_raise(Some(parent));
        let ask = |c: &mut Compositor| c.attach_popup(1, menu, parent, [10.0, 10.0, 80.0, 20.0], fresco_protocol::popup_side::BELOW, 0, (150, 200), true);
        ask(&mut c).unwrap();
        assert_eq!(told(), [(pop, true)]);
        assert!(c.press_dismisses_popups(parent));
        assert_eq!(told(), [(pop, false)]);
        ask(&mut c).unwrap();
        assert_eq!(told(), [(pop, true)]);
        // Its parent's end is its own.
        c.destroy(parent, 1);
        assert_eq!(told(), [(pop, false)]);
    }

    #[test]
    fn a_covered_island_takes_no_pointer_input() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (800, 600));
        let island = c.create(2, (10, 10));
        let over = c.create(3, (10, 10));
        c.hide(island);
        c.hide(over);
        assert_eq!(c.bind_slot(island, p, kind::ISLAND, Some([100.0, 100.0, 200.0, 100.0]), 2), Ok(()));
        assert!(c.is_island(island) && !c.is_island(p));
        let layer = |id, rect| ShownLayer { id, rect, alpha: None };
        // Clear: the island's clicks are its own. The chrome over it (its
        // frame and tag) doesn't cover it.
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(island, [100, 100, 300, 200]), layer(CHROME_LAYER, [0, 0, 10, 10])]);
        assert_eq!(c.pointer_target(150.0, 150.0).0, island);
        assert_eq!(c.pointer_target(5.0, 5.0).0, 0, "the chrome is the WM's");
        // Something of the page's drawn over a corner of it: a click
        // anywhere on the island goes nowhere.
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(island, [100, 100, 300, 200]), layer(over, [280, 180, 400, 260])]);
        assert_eq!(c.pointer_target(150.0, 150.0).0, 0);
        assert_eq!(c.pointer_target(290.0, 190.0).0, over, "what covers it takes its own clicks");
        assert_eq!(c.pointer_target(50.0, 50.0).0, p);
        // A plain slot in the same place is not held back.
        assert_eq!(c.bind_slot(island, p, kind::PLAIN, Some([100.0, 100.0, 200.0, 100.0]), 2), Ok(()));
        assert_eq!(c.pointer_target(150.0, 150.0).0, island);
    }

    #[test]
    fn an_island_of_the_same_parent_inside_an_island_does_not_hold_it() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (800, 600));
        let page = c.create(2, (10, 10));
        let frame = c.create(3, (10, 10));
        let other = c.create(4, (10, 10));
        let q = c.create(5, (800, 600));
        for w in [page, frame, other] { c.hide(w); }
        assert_eq!(c.bind_slot(page, p, kind::ISLAND, Some([0.0, 0.0, 800.0, 600.0]), 1), Ok(()));
        assert_eq!(c.bind_slot(frame, p, kind::ISLAND, Some([100.0, 100.0, 320.0, 80.0]), 2), Ok(()));
        let layer = |id, rect| ShownLayer { id, rect, alpha: None };
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(page, [0, 0, 800, 600]), layer(frame, [100, 100, 420, 180])]);
        // A live page's frame over its page: each takes its own input.
        assert_eq!(c.pointer_target(50.0, 50.0).0, page);
        assert_eq!(c.pointer_target(150.0, 150.0).0, frame);
        assert!(!c.island_held(page));
        // Reaching outside the island, it holds it as anything else does.
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(page, [0, 0, 700, 600]), layer(frame, [600, 100, 920, 180])]);
        assert!(c.island_held(page));
        // A plain slot of the parent, or another window's island, holds it.
        assert_eq!(c.bind_slot(other, p, kind::PLAIN, Some([100.0, 100.0, 50.0, 50.0]), 3), Ok(()));
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(page, [0, 0, 800, 600]), layer(other, [100, 100, 150, 150])]);
        assert!(c.island_held(page));
        let away = c.create(6, (10, 10));
        c.hide(away);
        assert_eq!(c.bind_slot(away, q, kind::ISLAND, Some([100.0, 100.0, 50.0, 50.0]), 3), Ok(()));
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(page, [0, 0, 800, 600]), layer(away, [100, 100, 150, 150])]);
        assert!(c.island_held(page));
    }

    #[test]
    fn a_covered_island_takes_no_keys_even_with_the_focus() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (800, 600));
        let island = c.create(2, (10, 10));
        let over = c.create(3, (10, 10));
        c.hide(island);
        c.hide(over);
        assert_eq!(c.bind_slot(island, p, kind::ISLAND, Some([100.0, 100.0, 200.0, 100.0]), 2), Ok(()));
        c.focus = Some(p);
        let layer = |id, rect| ShownLayer { id, rect, alpha: None };
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(island, [100, 100, 300, 200])]);
        c.press_focus(island);
        assert_eq!(c.keyboard_window(), island as u32, "a press gives the clear island the keys");
        assert_eq!(c.embed_child_focused(), Some(island));
        // Something drawn over it: its keys go to its parent, not to it.
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(island, [100, 100, 300, 200]), layer(over, [280, 180, 400, 260])]);
        assert!(c.island_held(island));
        assert_eq!(c.keyboard_window(), p as u32);
        assert_eq!(c.embed_child_focused(), None);
        // Clear again: it has them back.
        c.shown = Some(vec![layer(p, [0, 0, 800, 600]), layer(island, [100, 100, 300, 200])]);
        assert_eq!(c.keyboard_window(), island as u32);
    }

    #[test]
    fn a_slot_under_its_parent_shows_and_is_pressed_only_through_it() {
        use fresco_protocol::slot::{kind, refusal};
        let mut c = Compositor::new();
        let below = c.create(9, (800, 600));
        let p = c.create(1, (800, 600));
        let [scene, next, cred, plain] = [2, 3, 4, 5].map(|o| {
            let w = c.create(o, (10, 10));
            c.hide(w);
            w
        });
        let r = Some([0.0, 0.0, 800.0, 600.0]);
        assert_eq!(c.bind_slot(scene, p, kind::UNDER, r, 1), Ok(()));
        assert_eq!(c.bind_slot(cred, p, kind::CREDENTIAL, Some([10.0, 10.0, 200.0, 40.0]), 0), Ok(()));
        assert_eq!(c.bind_slot(plain, p, kind::PLAIN, Some([400.0, 0.0, 100.0, 100.0]), 0), Ok(()));
        assert_eq!(c.bind_slot(next, p, kind::UNDER, r, 0), Ok(()));
        let own = |c: &Compositor| c.z_order[c.z_order.iter().position(|&w| w == below).unwrap() + 1..].to_vec();
        assert_eq!(own(&c), vec![next, scene, p, plain, cred]);
        assert_eq!(c.windows[&scene].size, (800.0, 600.0));
        // Placed again and raised, they stay where they are.
        assert_eq!(c.bind_slot(scene, p, kind::UNDER, r, 1), Ok(()));
        c.raise(below);
        c.raise(p);
        assert_eq!(own(&c), vec![next, scene, p, plain, cred]);

        // The parent has a menu in its left half, and is clear elsewhere.
        let layer = |id, alpha: Option<AlphaProbe>| ShownLayer { id, rect: [0, 0, 800, 600], alpha };
        let menu: AlphaProbe = std::sync::Arc::new(|x, _| if x < 400 { 160 } else { 0 });
        c.shown = Some(vec![layer(below, None), layer(scene, None), layer(p, Some(menu))]);
        assert_eq!(c.pointer_target(100.0, 300.0).0, p);
        assert_eq!(c.pointer_target(600.0, 300.0), (scene, (600.0, 300.0)));
        c.raise(p);
        assert_eq!(c.keyboard_window(), u32::from(p));
        c.press_focus(scene);
        assert_eq!(c.keyboard_window(), u32::from(scene));
        c.press_focus(p);
        assert_eq!(c.keyboard_window(), u32::from(p));

        // No window goes under a slot, and it goes with its parent.
        let other = c.create(6, (10, 10));
        c.hide(other);
        assert_eq!(c.bind_slot(other, cred, kind::UNDER, r, 0), Err(refusal::INVALID));
        c.hide(p);
        c.place_slots();
        assert!(!c.z_order.contains(&scene) && !c.z_order.contains(&next));
        assert!(c.destroy(p, 1));
        assert!(c.windows[&scene].hidden && c.windows[&scene].slot.is_none());
    }

    #[test]
    fn overlapping_slots_stack_by_z_with_credentials_on_top() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (800, 600));
        let [doc, video, cred, over] = [2, 3, 4, 5].map(|o| {
            let w = c.create(o, (10, 10));
            c.hide(w);
            w
        });
        let r = Some([0.0, 0.0, 400.0, 300.0]);
        assert_eq!(c.bind_slot(cred, p, kind::CREDENTIAL, r, 0), Ok(()));
        assert_eq!(c.bind_slot(video, p, kind::PLAIN, r, 2), Ok(()));
        assert_eq!(c.bind_slot(doc, p, kind::PLAIN, r, 1), Ok(()));
        let above = |c: &Compositor| {
            let at = c.z_order.iter().position(|&w| w == p).unwrap();
            c.z_order[at + 1..].to_vec()
        };
        assert_eq!(above(&c), vec![doc, video, cred], "z 1 under z 2, the credential slot on top");
        // Moving a slot (a rebind at another rect) keeps the stacking.
        assert_eq!(c.bind_slot(doc, p, kind::PLAIN, Some([0.0, 50.0, 400.0, 300.0]), 1), Ok(()));
        assert_eq!(above(&c), vec![doc, video, cred]);
        // Equal z: by window, whatever the bind order.
        assert_eq!(c.bind_slot(over, p, kind::PLAIN, r, 2), Ok(()));
        assert_eq!(above(&c), vec![doc, video, over, cred]);
        // The parent raised: its slots come with it, in order.
        let other = c.create(6, (100, 100));
        c.raise(p);
        assert_eq!(above(&c), vec![doc, video, over, cred]);
        assert!(c.z_order.iter().position(|&w| w == other).unwrap() < c.z_order.iter().position(|&w| w == p).unwrap());
    }

    #[test]
    fn a_child_released_for_picture_in_picture_stays_shown_until_its_parent_goes() {
        use fresco_protocol::slot::kind;
        let mut c = Compositor::new();
        let p = c.create(1, (800, 600));
        let e = c.create(2, (10, 10));
        c.hide(e);
        let r = Some([0.0, 0.0, 400.0, 300.0]);
        assert_eq!(c.bind_slot_keep(e, p, kind::PLAIN, None, 0, true), Err(fresco_protocol::slot::refusal::INVALID), "never brings a hidden child up");
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, r, 0), Ok(()));
        assert_eq!(c.bind_slot_keep(e, p, kind::PLAIN, None, 0, true), Ok(()));
        let w = &c.windows[&e];
        assert!(w.slot.is_none() && !w.hidden && c.z_order.contains(&e) && w.kept_by == Some(p), "out of the slot, still shown");
        // Another parent can't take it while it is kept.
        let q = c.create(3, (800, 600));
        assert_eq!(c.bind_slot(e, q, kind::PLAIN, r, 0), Err(fresco_protocol::slot::refusal::INVALID));
        // Back into its slot, out again, then the parent goes: it goes too.
        assert_eq!(c.bind_slot(e, p, kind::PLAIN, r, 0), Ok(()));
        assert!(c.windows[&e].kept_by.is_none());
        assert_eq!(c.bind_slot_keep(e, p, kind::PLAIN, None, 0, true), Ok(()));
        assert!(c.destroy(p, 1));
        assert!(c.windows[&e].hidden && !c.z_order.contains(&e) && c.windows[&e].kept_by.is_none());
    }

    #[test]
    fn chrome_stacks_above_documents_and_dialogs_even_without_popups() {
        let mut c = Compositor::new();
        let bar = c.create(9, (1280, 38));
        c.windows.get_mut(&bar).unwrap().role = WmRole::Chrome;
        let dock = c.create(9, (340, 62));
        c.windows.get_mut(&dock).unwrap().role = WmRole::Chrome;
        let doc = c.create(3, (1280, 682));
        let dlg = c.create(4, (400, 300));
        c.windows.get_mut(&dlg).unwrap().role = WmRole::Dialog;
        c.layer_chrome();
        let pos = |c: &Compositor, id| c.z_order.iter().position(|&w| w == id).unwrap();
        assert!(pos(&c, doc) < pos(&c, bar) && pos(&c, dlg) < pos(&c, bar), "chrome bar above doc & dialog");
        assert!(pos(&c, doc) < pos(&c, dock) && pos(&c, dlg) < pos(&c, dock), "chrome dock above doc & dialog");
        // Raising an app document or dialog cannot cross above Chrome.
        c.raise(doc);
        c.raise(dlg);
        assert!(pos(&c, dlg) < pos(&c, bar) && pos(&c, dlg) < pos(&c, dock), "raise preserves chrome barrier");
    }

    #[test]
    fn forum_s_hud_stacks_above_apps_and_chrome() {
        let mut c = Compositor::new();
        let overlay = c.create(9, (1280, 720));
        c.windows.get_mut(&overlay).unwrap().role = WmRole::Hud;
        let bar = c.create(8, (1280, 38));
        c.windows.get_mut(&bar).unwrap().role = WmRole::Chrome;
        let doc = c.create(3, (1280, 682));
        c.layer_chrome();
        c.raise(doc);
        let pos = |c: &Compositor, id| c.z_order.iter().position(|&w| w == id).unwrap();
        assert_eq!(c.z_order.last(), Some(&overlay), "an app raised after it stays under it");
        assert!(pos(&c, bar) < pos(&c, overlay));
    }
}
