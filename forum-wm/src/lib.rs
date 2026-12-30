//! forum-wm — the Forum WM **core** (`docs/spec/forum.md`): the privileged
//! window-management component, the only holder of the `window-management`
//! capability. Its job each frame:
//!
//!   surfaces (OP_WM_ENUMERATE)
//!     → `arrange`  : role-driven placement → the atomic OP_WM_DECLARE_LAYOUT
//!     → `rendering_decisions` : occlusion → OP_WM_SET_RENDERING (gate the hidden)
//!
//! This is the production implementation of the policy the gpusim models pinned
//! (`engine/src/forum_layout.rs` placement + `forum_engine.rs` visibility), now
//! against the real `fresco-protocol` wire types. The frescod side (the cap gate +
//! cross-app enumerate/composite mechanism) is the remaining seam; this is the
//! logic that drives it.

#![deny(clippy::undocumented_unsafe_blocks)]

use fresco_protocol::{
    WmDeclareLayoutPayload, WmRect, WmRole, WmSetRenderingPayload, WmSlot, WmSurfaceInfo,
};

/// The output region: the screen plus the chrome-reserved edges (a top bar, a
/// bottom dock). Documents get the work area; chrome reserves the edges.
///
/// `rect` is in device pixels, as frescod's desktop is; the bar and dock
/// heights are in points (what the bar and dock lay out in), turned into
/// device pixels at the monitor's `scale_milli` (resolution-independence.md
/// §7.2), so the bar and the work area meet exactly at any scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub rect: WmRect,
    pub bar_h: i32,
    pub dock_h: i32,
    /// Device pixels per point, thousandths.
    pub scale_milli: u32,
}

impl Screen {
    /// `pt` points in this screen's device pixels (rounded up, so a
    /// reservation never comes out short of what is drawn in it).
    pub fn px(&self, pt: i32) -> i32 {
        safe_screen_px(pt, self.scale_milli)
    }

    pub fn work_area(&self) -> WmRect {
        safe_work_area(*self)
    }
}

pub(crate) fn safe_screen_px(pt: i32, scale_milli: u32) -> i32 {
    let scale = i64::from(scale_milli.max(1));
    let num = i64::from(pt).saturating_mul(scale).saturating_add(999);
    num.div_euclid(1000).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(crate) fn safe_work_area(screen: Screen) -> WmRect {
    let bar = i64::from(safe_screen_px(screen.bar_h, screen.scale_milli)).max(0);
    let dock = i64::from(safe_screen_px(screen.dock_h, screen.scale_milli)).max(0);
    let y = i64::from(screen.rect.y)
        .saturating_add(bar)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let h = i64::from(screen.rect.h)
        .saturating_sub(bar)
        .saturating_sub(dock)
        .max(0)
        .min(i64::from(i32::MAX)) as i32;
    WmRect {
        x: screen.rect.x,
        y,
        w: screen.rect.w.max(0),
        h,
    }
}

/// Lower layer = closer to the viewer (drawn on top). Reserved roles sit above app
/// content so the shell/system is never coverable by an app.
///
/// Documents split into two layers by focus (see [`slot_layer`]): the *focused*
/// document sits at [`DOC_FOCUSED`] on top of its peers at [`DOC_UNFOCUSED`], so
/// the occlusion pass ([`rendering_decisions`]) render-gates the unfocused ones
/// (they share the work area, fully covered by the focused document). This is the
/// F1 "occluded surface render-gated" tie — the default arrangement is one focused
/// document filling the work area, the rest stacked + gated (forum.md §2.3), not
/// tiled (that's an F2 split/group intent).
const DOC_FOCUSED: i32 = 5;
const DOC_UNFOCUSED: i32 = 6;
/// Picture-in-picture (atrium-player-pip-keys.md §3): above documents and
/// panels, below chrome, HUDs and dialogs, so it never covers a prompt or a
/// credential slot.
pub const PIP_LAYER: i32 = 3;

fn layer(role: WmRole) -> i32 {
    match role {
        // frescod keeps toasts on top whatever the layout says.
        WmRole::Notification => -1,
        WmRole::Dialog => 0,
        WmRole::Hud => 1,
        WmRole::Chrome => 2,
        WmRole::Panel => 4,
        WmRole::Pip => PIP_LAYER,
        WmRole::Document => DOC_FOCUSED,
        WmRole::Background => 7,
    }
}

/// A surface's layer by its role, the screenshot overlay above all.
fn surface_layer(s: &WmSurfaceInfo) -> i32 {
    if crate::capture::is_overlay(s.surface_id) {
        return crate::capture::OVERLAY_LAYER;
    }
    layer(s.role)
}

/// The layer a surface occupies given the resolved focus and tiling mode.
/// Stacked (default): a *document that isn't the focused surface* drops behind
/// the focused one ([`DOC_UNFOCUSED`]) so it gets occluded + render-gated. Tiled
/// (split intent): all documents sit at [`DOC_FOCUSED`] — they're laid out
/// side-by-side (non-overlapping), so none should gate the others.
fn slot_layer(s: &WmSurfaceInfo, front: u32, tiled: bool) -> i32 {
    if crate::capture::is_overlay(s.surface_id) {
        return crate::capture::OVERLAY_LAYER;
    }
    match s.role {
        WmRole::Document if !tiled && s.surface_id != front => DOC_UNFOCUSED,
        r => layer(r),
    }
}

pub(crate) fn safe_tile_column(wa: WmRect, i: usize, n: usize) -> WmRect {
    if n <= 1 || i >= n || wa.w <= 0 || wa.h <= 0 {
        return WmRect { w: wa.w.max(0), h: wa.h.max(0), ..wa };
    }
    let n_i64 = i64::try_from(n).unwrap_or(i64::MAX).max(1);
    let i_i64 = i64::try_from(i).unwrap_or(n_i64 - 1);
    let wa_w = i64::from(wa.w);
    let wa_x = i64::from(wa.x);
    let col_w = wa_w / n_i64;
    let x = wa_x.saturating_add(i_i64.saturating_mul(col_w));
    let width = if i == n - 1 {
        wa_x.saturating_add(wa_w).saturating_sub(x)
    } else {
        col_w
    };
    WmRect {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: wa.y,
        w: width.clamp(0, i64::from(i32::MAX)) as i32,
        h: wa.h,
    }
}

/// The i-th of `n` equal columns across the work area (the split-intent tiling).
/// The last column absorbs any rounding remainder so there's no gap.
fn tile_column(wa: WmRect, i: usize, n: usize) -> WmRect {
    safe_tile_column(wa, i, n)
}

/// Columns across the work area for documents with minimum widths `mins`
/// (device px, 0 = none): equal where that fits them, else each at least its
/// minimum and the rest shared out; `None` when the minimums don't fit.
fn tile_columns_fit(wa: WmRect, mins: &[i32]) -> Option<Vec<WmRect>> {
    let n = mins.len();
    if n == 0 {
        return Some(Vec::new());
    }
    if mins.iter().sum::<i32>() > wa.w {
        return None;
    }
    if mins.iter().all(|&m| m <= wa.w / n as i32) {
        return Some((0..n).map(|i| tile_column(wa, i, n)).collect());
    }
    // Water-filling: columns whose minimum exceeds the equal share of
    // what is left keep their minimum; the others share the rest.
    let mut fixed = vec![false; n];
    loop {
        let free: Vec<usize> = (0..n).filter(|&i| !fixed[i]).collect();
        let left = wa.w - (0..n).filter(|&i| fixed[i]).map(|i| mins[i]).sum::<i32>();
        let share = if free.is_empty() { 0 } else { left / free.len() as i32 };
        let more: Vec<usize> = free.iter().copied().filter(|&i| mins[i] > share).collect();
        if more.is_empty() {
            let mut widths: Vec<i32> = (0..n).map(|i| if fixed[i] { mins[i] } else { share }).collect();
            // The rounding remainder to the last shared column (or the last).
            let last = free.last().copied().unwrap_or(n - 1);
            widths[last] += wa.w - widths.iter().sum::<i32>();
            let mut x = wa.x;
            return Some(widths.into_iter().map(|w| {
                let r = WmRect { x, y: wa.y, w, h: wa.h };
                x += w;
                r
            }).collect());
        }
        for i in more {
            fixed[i] = true;
        }
    }
}

pub(crate) fn safe_grow_to_min(r: WmRect, min: (i32, i32), wa: WmRect, keep_right: bool) -> WmRect {
    let wa_w = i64::from(wa.w).max(0);
    let wa_h = i64::from(wa.h).max(0);
    let w = i64::from(r.w).max(0).max(i64::from(min.0)).min(wa_w);
    let h = i64::from(r.h).max(0).max(i64::from(min.1)).min(wa_h);
    let raw_x = if keep_right {
        i64::from(r.x).saturating_add(i64::from(r.w)).saturating_sub(w)
    } else {
        i64::from(r.x).saturating_sub((w.saturating_sub(i64::from(r.w))) / 2)
    };
    let raw_y = i64::from(r.y).saturating_sub((h.saturating_sub(i64::from(r.h))) / 2);
    let max_x = i64::from(wa.x).saturating_add(wa_w).saturating_sub(w);
    let max_y = i64::from(wa.y).saturating_add(wa_h).saturating_sub(h);
    let x = if max_x < i64::from(wa.x) {
        i64::from(wa.x)
    } else {
        raw_x.clamp(i64::from(wa.x), max_x)
    };
    let y = if max_y < i64::from(wa.y) {
        i64::from(wa.y)
    } else {
        raw_y.clamp(i64::from(wa.y), max_y)
    };
    WmRect {
        x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        w: w.clamp(0, i64::from(i32::MAX)) as i32,
        h: h.clamp(0, i64::from(i32::MAX)) as i32,
    }
}

/// `r` grown to at least `min` (device px), within the work area `wa`:
/// centred on where it was for a dialog, its right edge kept for a panel.
fn grow_to_min(r: WmRect, min: (i32, i32), wa: WmRect, keep_right: bool) -> WmRect {
    safe_grow_to_min(r, min, wa, keep_right)
}

/// `s`'s minimum size (points) in device pixels on `screen`.
fn min_px(screen: &Screen, s: &WmSurfaceInfo) -> (i32, i32) {
    (screen.px(s.min_size.0.min(i32::MAX as u32) as i32), screen.px(s.min_size.1.min(i32::MAX as u32) as i32))
}

/// Where a dialog may grow: the work area, or, when its minimum height
/// doesn't fit there, down over the dock to the screen's foot (a dialog is
/// layered above the dock, and a prompt at full text size beats a dock in
/// view while it is up: a sheet at UI size 2 and text 200 on a 1080p
/// monitor). Never over the bar. A dialog asking for at least the whole
/// screen (the Applications view) means "all you can": the work area, so
/// the dock's strip stays.
fn dialog_area(screen: &Screen, wa: WmRect, min: (i32, i32)) -> WmRect {
    let whole_screen = min.0 >= screen.rect.w && min.1 >= screen.rect.h;
    if min.1 <= wa.h || whole_screen {
        return wa;
    }
    WmRect { h: screen.rect.y + screen.rect.h - wa.y, ..wa }
}

/// Give each dialog, panel and snapped document in `layout` at least its
/// minimum size where the screen allows (resolution-independence.md §6.3):
/// a dialog grows about its centre, a panel leftwards, and a snapped
/// document whose minimum is wider than its half takes the work area.
pub fn fit_min_sizes(layout: &mut WmDeclareLayoutPayload, screen: &Screen, surfaces: &[WmSurfaceInfo]) {
    let wa = screen.work_area();
    for slot in &mut layout.slots {
        let Some(s) = surfaces.iter().find(|s| s.surface_id == slot.surface_id) else { continue };
        if s.min_size == (0, 0) {
            continue;
        }
        // Points from frescod; device pixels on this monitor.
        let min = min_px(screen, s);
        slot.rect = match s.role {
            WmRole::Dialog => grow_to_min(slot.rect, min, dialog_area(screen, wa, min), false),
            WmRole::Panel => grow_to_min(slot.rect, min, wa, true),
            WmRole::Document if slot.rect.w < min.0 && slot.rect.w < wa.w => WmRect { x: wa.x, w: wa.w, ..slot.rect },
            _ => slot.rect,
        };
    }
}

/// Resolve which surface holds focus: a dialog grabs it; else the caller's intent
/// (if that surface still exists); else the topmost document; else nothing (0).
fn resolve_focus(surfaces: &[WmSurfaceInfo], focus_intent: Option<u32>) -> u32 {
    surfaces
        .iter()
        .find(|s| s.role == WmRole::Dialog)
        .map(|s| s.surface_id)
        .or_else(|| focus_intent.filter(|f| surfaces.iter().any(|s| s.surface_id == *f)))
        .or_else(|| surfaces.iter().find(|s| s.role == WmRole::Document).map(|s| s.surface_id))
        .unwrap_or(0)
}

/// App surfaces a person works in (what can be focused and moved).
fn click_focusable_role(role: WmRole) -> bool {
    matches!(role, WmRole::Document | WmRole::Dialog | WmRole::Panel | WmRole::Pip)
}

fn rect_for(screen: &Screen, role: WmRole) -> WmRect {
    let wa = screen.work_area();
    match role {
        WmRole::Background => screen.rect,
        WmRole::Document => wa,
        WmRole::Panel => {
            let pw = wa.w / 4;
            WmRect { x: wa.x + wa.w - pw, y: wa.y, w: pw, h: wa.h }
        }
        WmRole::Dialog => {
            let (dw, dh) = (screen.px(480), screen.px(320));
            WmRect { x: wa.x + (wa.w - dw) / 2, y: wa.y + (wa.h - dh) / 2, w: dw, h: dh }
        }
        WmRole::Hud => {
            let h = screen.px(if screen.bar_h > 0 { screen.bar_h } else { 38 });
            WmRect { x: screen.rect.x, y: screen.rect.y, w: screen.rect.w, h }
        }
        WmRole::Chrome => {
            WmRect { x: screen.rect.x, y: screen.rect.y, w: screen.rect.w, h: screen.px(screen.bar_h) }
        }
        // The default corner and aspect; `Wm` places it by the player's
        // aspect at the user's corner (`place_pip`).
        WmRole::Pip => pip_rect(wa, (16, 9), forum_ctl::Corner::default(), screen.scale_milli),
        // frescod's band for toasts (it clamps them there anyway).
        WmRole::Notification => {
            let top = (wa.y - screen.rect.y).max(0) as u32;
            let [x, y, w, h] = fresco_protocol::notification_band(screen.rect.w.max(0) as u32, screen.rect.h.max(0) as u32, top);
            WmRect { x: screen.rect.x + x, y: screen.rect.y + y, w, h }
        }
    }
}

fn rect_for_surface(screen: &Screen, s: &WmSurfaceInfo) -> WmRect {
    if crate::capture::is_overlay(s.surface_id) {
        return screen.rect;
    }
    if s.role == WmRole::Hud && s.min_size != (0, 0) {
        let pw = screen
            .px(s.min_size.0.min(i32::MAX as u32) as i32)
            .clamp(1, screen.rect.w.max(1));
        let ph = screen
            .px(s.min_size.1.min(i32::MAX as u32) as i32)
            .clamp(1, screen.rect.h.max(1));
        let margin = screen.px(12);
        return WmRect {
            x: screen.rect.x + (screen.rect.w - pw) / 2,
            y: (screen.rect.y + margin).min(screen.rect.y + screen.rect.h - ph),
            w: pw,
            h: ph,
        };
    }
    rect_for(screen, s.role)
}

/// Place the session's surfaces by role → the atomic layout + focus. A dialog
/// grabs focus; else `focus_intent` (if still present); else the topmost document.
///
/// Focus-aware layering: the focused document sits on top ([`DOC_FOCUSED`]) and any
/// other documents drop behind it ([`DOC_UNFOCUSED`]), so [`rendering_decisions`]
/// render-gates the ones the focused document fully covers. The default is one
/// focused document filling the work area with the rest stacked + gated — the
/// intent-managed default (forum.md §2.3), not tiling.
pub fn arrange(
    screen: &Screen,
    surfaces: &[WmSurfaceInfo],
    focus_intent: Option<u32>,
) -> WmDeclareLayoutPayload {
    arrange_for(screen, surfaces, focus_intent, false)
}

/// `arrange` with an explicit tiling mode. `tiled = true` is the split intent
/// (forum.md §2.3): the space's documents are laid out side-by-side in equal
/// columns of the work area, all visible. `tiled = false` is the stacked default
/// (one focused document fills the work area, the rest render-gated). Non-document
/// roles (chrome/panel/dialog/background) place identically either way.
pub fn arrange_for(
    screen: &Screen,
    surfaces: &[WmSurfaceInfo],
    focus_intent: Option<u32>,
    tiled: bool,
) -> WmDeclareLayoutPayload {
    arrange_front(screen, surfaces, focus_intent, None, tiled)
}

/// The document in front: the one the focus intent names, else `front`
/// (the last document the person was in), else the first. A dialog takes
/// the focus but not the front: a sheet a window asked for comes up over
/// that window, not over whichever document was opened first.
fn front_document(surfaces: &[WmSurfaceInfo], focus_intent: Option<u32>, front: Option<u32>) -> u32 {
    let doc = |id: u32| surfaces.iter().any(|s| s.surface_id == id && s.role == WmRole::Document);
    focus_intent
        .filter(|f| doc(*f))
        .or(front.filter(|f| doc(*f)))
        .or_else(|| surfaces.iter().find(|s| s.role == WmRole::Document).map(|s| s.surface_id))
        .unwrap_or(0)
}

/// `arrange_for`, with the document that was last in front when the focus
/// intent names something else (a dialog, a panel).
pub fn arrange_front(
    screen: &Screen,
    surfaces: &[WmSurfaceInfo],
    focus_intent: Option<u32>,
    front: Option<u32>,
    tiled: bool,
) -> WmDeclareLayoutPayload {
    let focus = resolve_focus(surfaces, focus_intent);
    let front = front_document(surfaces, focus_intent, front);

    // In tiled mode, assign each document a column (stable order by surface_id).
    let mut doc_rect: std::collections::HashMap<u32, WmRect> = std::collections::HashMap::new();
    if tiled {
        let mut doc_ids: Vec<u32> = surfaces
            .iter()
            .filter(|s| s.role == WmRole::Document)
            .map(|s| s.surface_id)
            .collect();
        doc_ids.sort_unstable();
        let mins: Vec<i32> = doc_ids
            .iter()
            .map(|id| surfaces.iter().find(|s| s.surface_id == *id).map_or(0, |s| min_px(screen, s).0))
            .collect();
        match tile_columns_fit(screen.work_area(), &mins) {
            Some(cols) => {
                for (id, r) in doc_ids.iter().zip(cols) {
                    doc_rect.insert(*id, r);
                }
            }
            // The documents' minimums don't fit side by side: stacked
            // instead, rather than squeezed (resolution-independence.md §6.3).
            None => return arrange_front(screen, surfaces, focus_intent, Some(front), false),
        }
    }

    let mut ordered: Vec<&WmSurfaceInfo> = surfaces.iter().collect();
    ordered.sort_by_key(|s| slot_layer(s, front, tiled));
    let slots: Vec<WmSlot> = ordered
        .iter()
        .map(|s| WmSlot {
            surface_id: s.surface_id,
            rect: doc_rect.get(&s.surface_id).copied().unwrap_or_else(|| rect_for_surface(screen, s)),
            layer: slot_layer(s, front, tiled),
        })
        .collect();

    WmDeclareLayoutPayload { slots, focus, focus_cause: 0 }
}

/// Where the PiP window sits (forum_ctl::Corner), and where it is placed:
/// `aspect` (width:height, from the player's hints; 0 → 16:9) at a quarter
/// of the work area's width, no more than a quarter of its height, at least
/// 160×90, `PIP_MARGIN` from the corner's edges.
pub const PIP_MARGIN: i32 = 16;
pub fn pip_rect(wa: WmRect, aspect: (u32, u32), corner: forum_ctl::Corner, scale_milli: u32) -> WmRect {
    let k = scale_milli.max(1) as f64 / 1000.0;
    let margin = (PIP_MARGIN as f64 * k).round() as i32;
    use forum_ctl::Corner;
    let (aw, ah) = if aspect.0 == 0 || aspect.1 == 0 { (16, 9) } else { aspect };
    let ratio = ah as f64 / aw as f64;
    let mut w = wa.w as f64 / 4.0;
    let mut h = w * ratio;
    if h > wa.h as f64 / 4.0 {
        h = wa.h as f64 / 4.0;
        w = h / ratio;
    }
    if w < 160.0 * k {
        w = 160.0 * k;
        h = w * ratio;
    }
    if h < 90.0 * k {
        h = 90.0 * k;
        w = h / ratio;
    }
    let (w, h) = (w.round() as i32, h.round() as i32);
    let x = match corner {
        Corner::TopLeft | Corner::BottomLeft => wa.x + margin,
        Corner::TopRight | Corner::BottomRight => wa.x + wa.w - margin - w,
    };
    let y = match corner {
        Corner::TopLeft | Corner::TopRight => wa.y + margin,
        Corner::BottomLeft | Corner::BottomRight => wa.y + wa.h - margin - h,
    };
    WmRect { x, y, w, h }
}

/// Put each picture-in-picture surface in `layout` at `corner`, sized by
/// its own aspect (the size it asked for), in the pip layer. One that the
/// arrangement left out (zoom, snap) is added: PiP stays up over them.
pub fn place_pip(layout: &mut WmDeclareLayoutPayload, screen: &Screen, active: &[WmSurfaceInfo], corner: forum_ctl::Corner) {
    let wa = screen.work_area();
    for s in active.iter().filter(|s| s.role == WmRole::Pip) {
        let aspect = (s.rect.w.max(0) as u32, s.rect.h.max(0) as u32);
        let slot = WmSlot { surface_id: s.surface_id, rect: pip_rect(wa, aspect, corner, screen.scale_milli), layer: PIP_LAYER };
        match layout.slots.iter_mut().find(|x| x.surface_id == s.surface_id) {
            Some(x) => *x = slot,
            None => layout.slots.push(slot),
        }
    }
}

/// The corner nearest `(x, y)`: where a PiP drag that ends there snaps.
pub fn nearest_corner(wa: WmRect, x: i32, y: i32) -> forum_ctl::Corner {
    use forum_ctl::Corner;
    let right = x >= wa.x + wa.w / 2;
    let bottom = y >= wa.y + wa.h / 2;
    match (right, bottom) {
        (false, false) => Corner::TopLeft,
        (true, false) => Corner::TopRight,
        (false, true) => Corner::BottomLeft,
        (true, true) => Corner::BottomRight,
    }
}

/// A snap target — a half of the work area (the snap intent, forum.md §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Snap {
    Left,
    Right,
}

/// The rect a [`Snap`] occupies within the work area (left/right half; the right
/// half absorbs the rounding remainder).
pub fn snap_region(wa: WmRect, snap: Snap) -> WmRect {
    let half = wa.w / 2;
    match snap {
        Snap::Left => WmRect { x: wa.x, y: wa.y, w: half, h: wa.h },
        Snap::Right => WmRect { x: wa.x + half, y: wa.y, w: wa.w - half, h: wa.h },
    }
}

/// Snap-mode layout: when any document is snapped, the space becomes a manual
/// tile — each snapped document occupies its half (all rendering); unsnapped
/// documents are omitted (the caller render-gates anything not placed). Non-
/// document roles (chrome/panel/dialog/background) place as usual. This is the
/// "float-with-snap, without floating" assist (forum.md §2.3).
pub fn arrange_snapped(
    screen: &Screen,
    surfaces: &[WmSurfaceInfo],
    focus_intent: Option<u32>,
    snapped: &std::collections::HashMap<u32, Snap>,
) -> WmDeclareLayoutPayload {
    let focus = resolve_focus(surfaces, focus_intent);
    let wa = screen.work_area();
    let mut slots: Vec<WmSlot> = Vec::new();
    for s in surfaces {
        match s.role {
            WmRole::Document => {
                if let Some(snap) = snapped.get(&s.surface_id) {
                    slots.push(WmSlot { surface_id: s.surface_id, rect: snap_region(wa, *snap), layer: DOC_FOCUSED });
                }
                // unsnapped documents are omitted → render-gated by the caller.
            }
            _ => slots.push(WmSlot { surface_id: s.surface_id, rect: rect_for_surface(screen, s), layer: surface_layer(s) }),
        }
    }
    WmDeclareLayoutPayload { slots, focus, focus_cause: 0 }
}

/// From a declared layout, the occlusion-driven rendering decisions: a surface
/// fully covered by those above it renders nothing → mark it non-rendering so its
/// GPU work stops and the idle blocks power-gate. Partially-visible surfaces stay
/// rendering (Fresco clips); only *full* occlusion gates.
pub fn rendering_decisions(layout: &WmDeclareLayoutPayload) -> Vec<WmSetRenderingPayload> {
    // front-to-back: lowest layer first.
    let mut order: Vec<&WmSlot> = layout.slots.iter().collect();
    order.sort_by_key(|s| s.layer);
    let mut out = Vec::with_capacity(order.len());
    for (i, s) in order.iter().enumerate() {
        let mut region = vec![s.rect];
        for above in &order[..i] {
            region = region.iter().flat_map(|r| subtract(r, &above.rect)).collect();
        }
        let visible: i64 = region.iter().map(area).sum();
        out.push(WmSetRenderingPayload { surface_id: s.surface_id, rendering: visible > 0 });
    }
    out
}

// ── rect helpers (WmRect comes from another crate, so free fns) ──────────────

fn area(r: &WmRect) -> i64 {
    (r.w.max(0) as i64) * (r.h.max(0) as i64)
}
fn right(r: &WmRect) -> i32 {
    r.x + r.w
}
fn bottom(r: &WmRect) -> i32 {
    r.y + r.h
}
fn intersect(a: &WmRect, b: &WmRect) -> Option<WmRect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let r = right(a).min(right(b));
    let bo = bottom(a).min(bottom(b));
    if r > x && bo > y {
        Some(WmRect { x, y, w: r - x, h: bo - y })
    } else {
        None
    }
}
/// `r` minus `cut` → up to four rects (above/below/left/right of the overlap).
fn subtract(r: &WmRect, cut: &WmRect) -> Vec<WmRect> {
    let i = match intersect(r, cut) {
        None => return vec![*r],
        Some(i) => i,
    };
    let mut out = Vec::new();
    if i.y > r.y {
        out.push(WmRect { x: r.x, y: r.y, w: r.w, h: i.y - r.y });
    }
    if bottom(&i) < bottom(r) {
        out.push(WmRect { x: r.x, y: bottom(&i), w: r.w, h: bottom(r) - bottom(&i) });
    }
    if i.x > r.x {
        out.push(WmRect { x: r.x, y: i.y, w: i.x - r.x, h: i.h });
    }
    if right(&i) < right(r) {
        out.push(WmRect { x: right(&i), y: i.y, w: right(r) - right(&i), h: i.h });
    }
    out
}

/// The daemon reconcile loop. The WM core's job each time the surface set or focus
/// changes: enumerate → arrange → declare the layout + the rendering decisions.
/// What the session remembers about its monitors across restarts (of
/// frescod, the WM, or the machine): where each set of monitors sat, and the
/// scale set for a monitor. frescod remembers the same while it runs; this
/// is what puts it back after it starts again. Kept per user in
/// `/var/db/atrium/<user>/forum-displays.state` (`$FORUM_DISPLAYS`), a text
/// file of lines
///
/// ```text
/// scale <identity> <thousandths>
/// set <identity>@<x>,<y>:<w>x<h> ... [mirror <identity>=<source> ...]
/// ```
pub mod capture;
pub mod take;
pub mod peers;
pub mod game_mode;
pub mod media;
pub mod status;

/// A file forum-wm keeps things in: in the state folder portcullisd mounts for
/// a session component (forum.md §6.1), else `/var/db/atrium/<user>/`.
pub fn state_file(name: &str) -> String {
    if let Some(d) = std::env::var("ATRIUM_STATE_DIR").ok().filter(|d| !d.is_empty()) {
        return format!("{d}/{name}");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    format!("/var/db/atrium/{user}/{name}")
}

pub mod displays {
    use fresco_protocol::{WmOutput, WmOutputPlacement};
    use std::collections::HashMap;

    /// One monitor's remembered place and the size it had there.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Place {
        pub identity: u64,
        pub x: i32,
        pub y: i32,
        pub w: i32,
        pub h: i32,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct DisplayMemory {
        /// By set of monitors (sorted identities): where each one sat
        /// (mirrors have no place of their own and are not listed).
        pub sets: HashMap<Vec<u64>, Vec<Place>>,
        /// By set of monitors: which mirrored which, (mirror, source).
        pub mirrors: HashMap<Vec<u64>, Vec<(u64, u64)>>,
        /// UI sizes the user set, by monitor (thousandths,
        /// `fresco_protocol::UI_SIZES`): relative to the monitor's automatic
        /// scale, so they hold at any mode (resolution-independence.md §4.2).
        pub scales: HashMap<u64, u32>,
        /// By set of monitors: its span groups (fresco-span.md §3).
        pub spans: HashMap<Vec<u64>, Vec<forum_ctl::SpanGroupInfo>>,
        /// Apps whose zoom stays on one monitor.
        pub no_span: std::collections::BTreeSet<String>,
        /// The dock's reported height in points (`Intent::ReserveBottom`),
        /// so a restarted WM keeps the dock's space before the dock (which
        /// reports once, at its start) says it again. 0: none reported.
        pub dock_pt: u32,
        /// The bar's reported height in points (`Intent::ReserveTop`);
        /// 0: none reported (the 38 pt default).
        pub bar_pt: u32,
        /// The system text size the user set (thousandths; 0 = 100%).
        pub text_size_milli: u32,
        /// Relative dock height as a percentage of screen height (`0` = default 10%).
        pub dock_size_pct: u32,
        /// Dock visibility mode (`AutoHide` = Intellihide default, `Always` = fixed).
        pub dock_mode: forum_ctl::DockMode,
    }

    /// The set a list of monitors makes, as `sets` keys it: every monitor
    /// on the desktop, present or within its grace.
    pub fn set_of(outputs: &[WmOutput]) -> Vec<u64> {
        let mut v: Vec<u64> = outputs.iter().map(|o| o.identity).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The mirrorings, (mirror, source), sorted.
    pub fn mirrors_of(outputs: &[WmOutput]) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = outputs.iter().filter(|o| o.mirror_of != 0).map(|o| (o.identity, o.mirror_of)).collect();
        v.sort_unstable();
        v
    }

    /// The places of the monitors that aren't mirrors, shifted so the
    /// desktop starts at (0, 0) (as frescod keeps it), in identity order.
    pub fn places_of(outputs: &[WmOutput]) -> Vec<Place> {
        let plain = || outputs.iter().filter(|o| o.mirror_of == 0);
        let mx = plain().map(|o| o.rect.x).min().unwrap_or(0);
        let my = plain().map(|o| o.rect.y).min().unwrap_or(0);
        let mut v: Vec<Place> = plain()
            .map(|o| Place { identity: o.identity, x: o.rect.x - mx, y: o.rect.y - my, w: o.rect.w, h: o.rect.h })
            .collect();
        v.sort_by_key(|p| p.identity);
        v
    }

    impl DisplayMemory {
        /// Remember where this set sits now. Returns whether that changed.
        pub fn remember(&mut self, outputs: &[WmOutput]) -> bool {
            if outputs.is_empty() {
                return false;
            }
            let places = places_of(outputs);
            let mirrors = mirrors_of(outputs);
            let key = set_of(outputs);
            if self.sets.get(&key) == Some(&places) && self.mirrors.get(&key).map_or(mirrors.is_empty(), |m| *m == mirrors) {
                return false;
            }
            self.sets.insert(key.clone(), places);
            if mirrors.is_empty() {
                self.mirrors.remove(&key);
            } else {
                self.mirrors.insert(key, mirrors);
            }
            true
        }

        /// The mirrorings to change so this set mirrors as it was left:
        /// (mirror, source), source 0 to stop. Empty when it already does.
        pub fn restore_mirrors(&self, outputs: &[WmOutput]) -> Vec<(u64, u64)> {
            let key = set_of(outputs);
            if !self.sets.contains_key(&key) {
                return Vec::new();
            }
            let want = self.mirrors.get(&key).cloned().unwrap_or_default();
            let now = mirrors_of(outputs);
            let mut v: Vec<(u64, u64)> = now.iter().filter(|m| !want.iter().any(|w| w.0 == m.0)).map(|m| (m.0, 0)).collect();
            v.extend(want.iter().filter(|w| !now.contains(w)).copied());
            v
        }

        /// The arrangement to ask for so this set sits where it was left:
        /// `None` when it is there already, was never seen, or its monitors
        /// now run at other sizes (the old places would not fit).
        pub fn restore(&self, outputs: &[WmOutput]) -> Option<Vec<WmOutputPlacement>> {
            let saved = self.sets.get(&set_of(outputs))?;
            let now = places_of(outputs);
            if *saved == now {
                return None;
            }
            let sizes_match = saved.iter().all(|p| now.iter().any(|n| n.identity == p.identity && (n.w, n.h) == (p.w, p.h)));
            if !sizes_match {
                return None;
            }
            Some(saved.iter().map(|p| WmOutputPlacement { identity: p.identity, x: p.x, y: p.y }).collect())
        }

        pub fn to_text(&self) -> String {
            let mut lines: Vec<String> = Vec::new();
            let mut scales: Vec<(&u64, &u32)> = self.scales.iter().collect();
            scales.sort();
            for (id, s) in scales {
                lines.push(format!("uisize {id:016x} {s}"));
            }
            let mut sets: Vec<(&Vec<u64>, &Vec<Place>)> = self.sets.iter().collect();
            sets.sort_by(|a, b| a.0.cmp(b.0));
            for (key, v) in sets {
                let mut ps: Vec<String> = v.iter().map(|p| format!("{:016x}@{},{}:{}x{}", p.identity, p.x, p.y, p.w, p.h)).collect();
                if let Some(m) = self.mirrors.get(key).filter(|m| !m.is_empty()) {
                    ps.push("mirror".into());
                    ps.extend(m.iter().map(|(a, b)| format!("{a:016x}={b:016x}")));
                }
                lines.push(format!("set {}", ps.join(" ")));
            }
            let hex = |v: &[u64]| v.iter().map(|i| format!("{i:016x}")).collect::<Vec<_>>().join(",");
            let mut spans: Vec<(&Vec<u64>, &Vec<forum_ctl::SpanGroupInfo>)> = self.spans.iter().collect();
            spans.sort_by(|a, b| a.0.cmp(b.0));
            for (key, groups) in spans {
                for g in groups {
                    lines.push(format!("span {} {} {} {}", hex(key), hex(&g.members), g.gap, g.gap_mm));
                }
            }
            for a in &self.no_span {
                lines.push(format!("nospan {a}"));
            }
            if self.dock_pt != 0 {
                lines.push(format!("dock {}", self.dock_pt));
            }
            if self.bar_pt != 0 {
                lines.push(format!("bar {}", self.bar_pt));
            }
            if self.text_size_milli != 0 {
                lines.push(format!("textsize {}", self.text_size_milli));
            }
            if self.dock_size_pct != 0 {
                lines.push(format!("docksize {}", self.dock_size_pct));
            }
            if self.dock_mode == forum_ctl::DockMode::Always {
                lines.push("dockmode always".into());
            }
            let mut t = String::from("# forum-wm: where each set of monitors sat, monitor UI sizes, span groups\n");
            for l in lines {
                t.push_str(&l);
                t.push('\n');
            }
            t
        }

        /// Parse what [`Self::to_text`] wrote; a line it can't read is
        /// skipped (a damaged file loses that line, not the rest).
        pub fn from_text(t: &str) -> Self {
            let mut m = DisplayMemory::default();
            for line in t.lines() {
                let w: Vec<&str> = line.split_whitespace().collect();
                match w.first() {
                    // UI sizes; the absolute "scale" lines of before are dropped.
                    Some(&"uisize") if w.len() == 3 => {
                        if let (Ok(id), Ok(s)) = (u64::from_str_radix(w[1], 16), w[2].parse::<u32>()) {
                            if fresco_protocol::UI_SIZES.contains(&s) {
                                m.scales.insert(id, s);
                            }
                        }
                    }
                    Some(&"span") if w.len() == 5 => {
                        let ids = |s: &str| -> Option<Vec<u64>> { s.split(',').map(|x| u64::from_str_radix(x, 16).ok()).collect() };
                        if let (Some(key), Some(members), Ok(gap), Ok(gap_mm)) = (ids(w[1]), ids(w[2]), w[3].parse::<u32>(), w[4].parse::<u32>()) {
                            if members.len() >= 2 {
                                m.spans.entry(key).or_default().push(forum_ctl::SpanGroupInfo { members, gap, gap_mm });
                            }
                        }
                    }
                    Some(&"textsize") if w.len() == 2 => {
                        if let Ok(t) = w[1].parse::<u32>() {
                            if fresco_protocol::TEXT_SIZES.contains(&t) {
                                m.text_size_milli = t;
                            }
                        }
                    }
                    Some(&"docksize") if w.len() == 2 => {
                        if let Ok(pct) = w[1].parse::<u32>() {
                            if forum_ctl::DOCK_SIZE_PERCENTS.contains(&pct) {
                                m.dock_size_pct = pct;
                            }
                        }
                    }
                    Some(&"dockmode") if w.len() == 2 => match w[1] {
                        "always" => m.dock_mode = forum_ctl::DockMode::Always,
                        "auto" => m.dock_mode = forum_ctl::DockMode::AutoHide,
                        _ => {}
                    },
                    Some(&"bar") if w.len() == 2 => {
                        if let Ok(pt) = w[1].parse::<u32>() {
                            m.bar_pt = pt.clamp(forum_ctl::MIN_BAR_PT, forum_ctl::MAX_BAR_PT);
                        }
                    }
                    Some(&"dock") if w.len() == 2 => {
                        if let Ok(pt) = w[1].parse::<u32>() {
                            m.dock_pt = pt.min(forum_ctl::MAX_RESERVE_PT);
                        }
                    }
                    Some(&"nospan") if w.len() == 2 => {
                        m.no_span.insert(w[1].to_string());
                    }
                    Some(&"set") if w.len() > 1 => {
                        let cut = w.iter().position(|&x| x == "mirror").unwrap_or(w.len());
                        let places: Option<Vec<Place>> = w[1..cut].iter().map(|p| parse_place(p)).collect();
                        let mirrors: Option<Vec<(u64, u64)>> = w[cut.min(w.len())..].iter().skip(1).map(|p| {
                            let (a, b) = p.split_once('=')?;
                            Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
                        }).collect();
                        if let (Some(mut v), Some(mut mi)) = (places, mirrors) {
                            v.sort_by_key(|p| p.identity);
                            mi.sort_unstable();
                            let mut key: Vec<u64> = v.iter().map(|p| p.identity).chain(mi.iter().map(|x| x.0)).collect();
                            key.sort_unstable();
                            key.dedup();
                            if !v.is_empty() {
                                if !mi.is_empty() {
                                    m.mirrors.insert(key.clone(), mi);
                                }
                                m.sets.insert(key, v);
                            }
                        }
                    }
                    _ => {}
                }
            }
            m
        }
    }

    fn parse_place(s: &str) -> Option<Place> {
        let (id, rest) = s.split_once('@')?;
        let (xy, wh) = rest.split_once(':')?;
        let (x, y) = xy.split_once(',')?;
        let (w, h) = wh.split_once('x')?;
        Some(Place {
            identity: u64::from_str_radix(id, 16).ok()?,
            x: x.parse().ok()?,
            y: y.parse().ok()?,
            w: w.parse().ok()?,
            h: h.parse().ok()?,
        })
    }

    /// `$FORUM_DISPLAYS` → [`crate::state_file`].
    pub fn default_path() -> std::path::PathBuf {
        if let Some(p) = std::env::var_os("FORUM_DISPLAYS") {
            return p.into();
        }
        crate::state_file("forum-displays.state").into()
    }

    /// Load the memory (empty when there is none or it can't be read).
    pub fn load(path: &std::path::Path) -> DisplayMemory {
        std::fs::read_to_string(path).map(|t| DisplayMemory::from_text(&t)).unwrap_or_default()
    }

    /// Write it whole: a temporary file renamed over the old one, so a
    /// crash leaves the old memory or the new, never half of one.
    pub fn save(path: &std::path::Path, m: &DisplayMemory) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, m.to_text())?;
        std::fs::rename(&tmp, path)
    }
}

pub mod daemon {
    use super::{arrange, arrange_snapped, rendering_decisions, resolve_focus, Screen, Snap};
    use fresco_protocol::{WmDeclareLayoutPayload, WmOutput, WmOutputPlacement, WmRect, WmRole, WmSetRenderingPayload, WmSlot, WmSurfaceInfo};
    use std::cell::RefCell;
    use portcullis_peer::AppRegistry;
    use std::collections::{HashMap, HashSet};
    use std::io;

    /// `mm` between neighbouring pictures in pixels of the monitors `outs`
    /// (fresco-span.md §4): their mean density along one axis, `axis`
    /// giving a monitor's (pixels, millimetres) on it; 0 if none says.
    pub fn bezel_px(mm: u32, outs: &[&WmOutput], axis: impl Fn(&WmOutput) -> (i32, u32)) -> u32 {
        let sized: Vec<(f64, f64)> = outs.iter().map(|o| axis(o)).filter(|&(px, mm)| px > 0 && mm > 0).map(|(px, mm)| (f64::from(px), f64::from(mm))).collect();
        if sized.is_empty() {
            return 0;
        }
        let per_mm = sized.iter().map(|(px, mm)| px / mm).sum::<f64>() / sized.len() as f64;
        (f64::from(mm) * per_mm).round() as u32
    }

    /// Default number of spaces (virtual desktops) when no per-user config
    /// overrides it. App surfaces live on one space each; the user switches
    /// the active space (Super+1..N). Chrome + background are global.
    pub const DEFAULT_SPACES: usize = 4;

    /// Whether surface `s` is visible on space `active`. Chrome, background,
    /// and hud are *global* — Forum's shell + wallpaper show on every space.
    /// App surfaces (document/panel/dialog) show only on the space they're
    /// assigned to; an unassigned surface is treated as the active one (a
    /// just-appeared surface is visible until it's explicitly placed elsewhere).
    pub fn shown_in_space(
        s: &WmSurfaceInfo, assignment: &HashMap<u32, usize>, active: usize,
    ) -> bool {
        matches!(s.role, WmRole::Chrome | WmRole::Background | WmRole::Hud | WmRole::Notification)
            || assignment.get(&s.surface_id).copied().unwrap_or(active) == active
    }

    /// Roles a pointer click moves keyboard focus to. Clicking chrome (bar /
    /// dock / hud) or the wallpaper must NOT steal focus from the document the
    /// human is working in — only app surfaces (a document, a dialog, a side
    /// panel, a PiP window for its keys) are focus targets.
    fn click_focusable(role: WmRole) -> bool {
        matches!(role, WmRole::Document | WmRole::Dialog | WmRole::Panel | WmRole::Pip)
    }

    /// Resolve a pointer click on surface `clicked` to a focus change, if any.
    /// Returns `Some(id)` when the click should move focus there — the clicked
    /// surface is a focusable app surface, present in the set, and not already
    /// the resolved focus — else `None` (chrome/background, an unknown id, or a
    /// click on the already-focused surface, all of which are no-ops).
    pub fn resolve_click_focus(
        surfaces: &[WmSurfaceInfo], clicked: u32, current_focus: Option<u32>,
    ) -> Option<u32> {
        if Some(clicked) == current_focus {
            return None;
        }
        surfaces
            .iter()
            .find(|s| s.surface_id == clicked && click_focusable(s.role))
            .map(|s| s.surface_id)
    }

    /// The frescod connection seam — the only I/O. Production wraps a
    /// `fresco_client::Connection` (OP_WM_ENUMERATE → reply, OP_WM_DECLARE_LAYOUT,
    /// OP_WM_SET_RENDERING); tests use a recorder. Splitting it keeps the reconcile
    /// loop pure and testable without a live frescod.
    pub trait FrescoConn {
        fn enumerate(&mut self) -> io::Result<Vec<WmSurfaceInfo>>;
        /// The window `child` is shown in a slot of, if any (limen.md §5):
        /// a click in a page embedded in a window focuses that window.
        fn embed_parent(&mut self, _child: u32) -> io::Result<Option<u32>> {
            Ok(None)
        }
        fn declare_layout(&mut self, layout: &WmDeclareLayoutPayload) -> io::Result<()>;
        fn set_rendering(&mut self, decisions: &[WmSetRenderingPayload]) -> io::Result<()>;
        /// The monitor's modes + the lit one (OP_WM_DISPLAY_MODES).
        fn display_modes(&mut self) -> io::Result<fresco_protocol::WmDisplayModesReply>;
        /// Ask frescod to switch mode (OP_WM_SET_DISPLAY_MODE). It switches
        /// at its next frame and broadcasts EV_DISPLAY_CHANGED, on which the
        /// WM adopts the new screen ([`Wm::set_screen`]).
        fn set_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32) -> io::Result<()>;
        /// Where each monitor sits on the desktop (OP_WM_OUTPUTS).
        fn outputs(&mut self) -> io::Result<Vec<WmOutput>>;
        /// Move monitors on the desktop (OP_WM_ARRANGE_OUTPUTS); frescod
        /// applies it at its next frame and broadcasts EV_DISPLAY_CHANGED.
        fn arrange_outputs(&mut self, placements: Vec<WmOutputPlacement>) -> io::Result<()>;
        /// Set a monitor's UI size, thousandths, 0 = its default
        /// (OP_WM_SET_OUTPUT_UI_SIZE); EV_DISPLAY_CHANGED follows.
        fn set_output_ui_size(&mut self, identity: u64, ui_size_milli: u32) -> io::Result<()>;
        /// Make a monitor mirror another, `of` = 0 stops (OP_WM_MIRROR_OUTPUT);
        /// EV_DISPLAY_CHANGED follows.
        fn mirror_output(&mut self, identity: u64, of: u64) -> io::Result<()>;
        /// Set the system appearance (OP_WM_SET_APPEARANCE); every client
        /// hears EV_APPEARANCE_CHANGED.
        fn set_appearance(&mut self, a: fresco_protocol::AppearancePayload) -> io::Result<()>;
        /// The system appearance as frescod has it (OP_APPEARANCE).
        fn appearance(&mut self) -> io::Result<fresco_protocol::AppearancePayload>;
        /// Span window `p.window_id` over monitors `p.members`
        /// (OP_WM_SPAN_GROUP), or end the span (no members); the reply is
        /// the rect the window must cover. EV_DISPLAY_CHANGED follows.
        fn span_group(&mut self, p: fresco_protocol::WmSpanGroupPayload) -> io::Result<WmRect>;
        /// Every gamepad and the window holding each (OP_WM_PADS).
        fn pads(&mut self) -> io::Result<Vec<fresco_protocol::WmPad>>;
        /// Take a pad back from its holder, 0 every held one
        /// (OP_WM_PAD_RELEASE, fresco-capabilities.md §4).
        fn pad_release(&mut self, device_id: u32) -> io::Result<()>;
        /// Read-only F6 / slot-cadence activity signal from frescod
        /// (`game-mode.md` §2.3, never keyed on `OP_WM_SET_RENDERING`).
        fn game_activity(&mut self) -> io::Result<Vec<fresco_protocol::WmWindowActivity>> {
            Ok(Vec::new())
        }
        /// Show or dismiss the brief non-focusable `WmRole::Hud` pill (`game-mode.md` §10).
        fn sync_hud_pill(&mut self, _pill: &super::game_mode::HudPillState) -> io::Result<()> {
            Ok(())
        }
        /// Show, update, or dismiss the optional single-line performance HUD (`game_mode_hud`).
        fn sync_perf_hud(&mut self, _hud: &super::game_mode::PerfHudState) -> io::Result<()> {
            Ok(())
        }
    }

    /// A window spanning a group of monitors, as frescod granted it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SpanUp {
        pub window: u32,
        pub members: Vec<u64>,
        /// Hidden pixels between columns and between rows.
        pub gaps: (u32, u32),
        /// The desktop rect the window covers.
        pub rect: WmRect,
    }

    /// Registered floating `WmRole::Chrome` dock overlay geometry (points).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DockOverlaySpec {
        pub surface_id: u32,
        pub w_pt: u32,
        pub h_pt: u32,
        pub margin_pt: u32,
    }

    /// The WM core state: output geometry, the human's focus intent, and the
    /// space model (N virtual desktops + which is active + each app
    /// surface's space assignment).
    pub struct Wm {
        pub screen: Screen,
        pub focus_intent: Option<u32>,
        /// The document last in front, kept while the focus is on a dialog
        /// or a panel, so the window that asked stays under its sheet.
        front_doc: std::cell::Cell<Option<u32>>,
        /// What moved the focus since the last layout
        /// (`fresco_protocol::focus_cause`), declared with it.
        focus_cause: std::cell::Cell<u8>,
        /// Number of spaces (virtual desktops).
        pub spaces: usize,
        /// The currently-visible space (0-based).
        pub active: usize,
        /// surface_id → space. Unlisted surfaces default to the active
        /// space (see [`shown_in_space`]); chrome/background ignore this.
        pub assignment: HashMap<u32, usize>,
        /// Per-app landing rules from config: app-id → space. Applied to a
        /// new surface by its `owner_app` (inert until frescod reports real
        /// app-ids; then a configured app opens on its assigned space).
        pub assign_rules: HashMap<String, usize>,
        /// Optional space names (cosmetic; from config). Indexed by space.
        pub names: Vec<String>,
        /// The launch registry (uid → app-id), loaded by the binary from
        /// portcullis-peer. Used to resolve a surface's `owner_uid` to its
        /// app-id so [`assign_rules`](Self::assign_rules) (keyed by app-id) apply.
        pub registry: AppRegistry,
        /// Spaces currently in *split* (tiled) mode — the split intent
        /// (forum.md §2.3). A tiled space lays its documents side-by-side in
        /// columns (all visible); a non-tiled one stacks them (one focused +
        /// fills, the rest render-gated — the default).
        pub tiled_spaces: HashSet<usize>,
        /// The surface currently *zoomed* to fill the whole screen (the zoom
        /// intent, forum.md §2.3) — a true fullscreen that even covers chrome;
        /// everything else render-gates. `None` = the normal arrangement.
        pub zoomed: Option<u32>,
        /// Per-space zoom state so switching spaces restores zoom on return.
        zoomed_spaces: HashMap<usize, u32>,
        /// Documents snapped to a half of the work area (the snap intent). When
        /// any document on the active space is snapped, it enters snap mode
        /// (manual tile: snapped docs show in their halves, the rest gate).
        pub snapped: HashMap<u32, Snap>,
        /// Where the picture-in-picture window sits (`Intent::PipCorner`).
        pub pip_corner: forum_ctl::Corner,
        /// The focus of the layout declared last (0: none).
        declared_focus: std::cell::Cell<u32>,
        /// The monitors (display 3.0), as frescod places them on the desktop.
        /// With fewer than two present the WM lays out on `screen` alone.
        pub outputs: Vec<WmOutput>,
        /// surface_id → the monitor (identity) it lives on. A window whose
        /// monitor is gone shows on the primary one meanwhile (rescued) and
        /// goes back when that monitor returns, on whatever output it is
        /// plugged into (restored): the home is kept, not rewritten.
        pub home: HashMap<u32, u64>,
        /// The document last on top of each monitor, so focusing a window on
        /// one monitor doesn't change what another one shows.
        pub top: RefCell<HashMap<u64, u32>>,
        /// Where each set of monitors sat and the scales set, kept across
        /// restarts in `display_store` (None: in memory only, as in tests).
        pub displays: super::displays::DisplayMemory,
        pub display_store: Option<std::path::PathBuf>,
        /// Mirrorings were asked for to put a set back: when they land
        /// (same set), its arrangement is put back too, not overwritten.
        pub restoring: bool,
        /// The window spanning a group of monitors now (fresco-span.md).
        pub span_up: RefCell<Option<SpanUp>>,
        /// The last span frescod refused (window, members): not asked
        /// again until something changes, so a refusal doesn't loop.
        span_refused: RefCell<Option<(u32, Vec<u64>)>>,
        /// Notifications for the user, (title, body), that the binary posts
        /// to Praeco: a span member held out for flapping (fresco-span.md §6).
        pub notices: Vec<(String, String)>,
        /// Session-owned `WmRole::Chrome` dock overlay surface + point size.
        dock_overlay: std::cell::Cell<Option<DockOverlaySpec>>,
        /// Revealed by bottom hot-edge hover while in `AutoHide` mode.
        dock_revealed: bool,
        /// Temporarily pinned open (e.g. while the Applications view is open).
        dock_pinned_open: bool,
        /// Temporary preview deadline after resizing the dock in `AutoHide`.
        dock_preview_until: std::cell::Cell<Option<std::time::Instant>>,
        /// Last declared slot rects + monitor scale for pointer hit-mapping.
        last_slots: std::cell::RefCell<Vec<(u32, WmRect, u32)>>,
        /// Target output id for `WmRole::Hud` pills and Game Mode Tier 1/2
        /// toasts (extending `mons.first()` pinning; `game-mode.md` §§7, 9.3).
        pub hud_output: Option<u32>,
        /// Target output id while the brief (~2 s) Game Mode HUD pill is visible.
        pub hud_pill_output: Option<u32>,
        /// Optional persistent `WmRole::Hud` pill surface hidden after 2 s auto-dismissal.
        pub hud_pill_surface: Option<u32>,
        /// Game Mode lease controller (`forum-wm -> moderamend`).
        pub game_mode: super::game_mode::GameModeController,
        /// Curia › Game Mode auto-detect setting (default on).
        pub game_mode_auto_detect: bool,
        /// Curia › Game Mode lightweight performance HUD setting (`game_mode_hud`, default off).
        pub game_mode_hud: bool,
        /// Current lightweight performance HUD state (`visible` iff `game_mode_hud && active && unlocked`).
        pub perf_hud: super::game_mode::PerfHudState,
        /// Bounded JSON telemetry path read for `perf_hud` (`$FORUM_STUTTER_TELEMETRY`).
        pub telemetry_path: std::path::PathBuf,
        /// Per-app Game Mode policy overrides (`Auto | Always | Never`).
        pub game_mode_policy: HashMap<String, super::game_mode::AppGameModePolicy>,
        /// Apps with user-consented signed manifest Game Mode hints.
        pub game_mode_consented_hints: HashSet<String>,
        /// Active seat file path (defaults to `ACTIVE_SESSION`; overridable in tests).
        pub seat_path: Option<String>,
        last_hud_pill_synced: Option<(bool, bool, &'static str, u32)>,
        last_perf_hud_synced: Option<super::game_mode::PerfHudState>,
    }

    pub use forum_ctl::Side;

    impl Wm {
        pub fn new(screen: Screen) -> Self {
            Self::new_with_moderamen(screen, Box::new(super::game_mode::NullModeramenSink))
        }

        pub fn new_with_moderamen(screen: Screen, sink: Box<dyn super::game_mode::ModeramenSink>) -> Self {
            Wm {
                screen,
                focus_intent: None,
                front_doc: std::cell::Cell::new(None),
                focus_cause: std::cell::Cell::new(0),
                spaces: DEFAULT_SPACES,
                active: 0,
                assignment: HashMap::new(),
                assign_rules: HashMap::new(),
                names: Vec::new(),
                registry: AppRegistry::default(),
                tiled_spaces: HashSet::new(),
                zoomed: None,
                zoomed_spaces: HashMap::new(),
                snapped: HashMap::new(),
                pip_corner: forum_ctl::Corner::default(),
                declared_focus: std::cell::Cell::new(0),
                outputs: Vec::new(),
                home: HashMap::new(),
                top: RefCell::new(HashMap::new()),
                displays: Default::default(),
                display_store: None,
                restoring: false,
                span_up: RefCell::new(None),
                span_refused: RefCell::new(None),
                notices: Vec::new(),
                dock_overlay: std::cell::Cell::new(None),
                dock_revealed: false,
                dock_pinned_open: false,
                dock_preview_until: std::cell::Cell::new(None),
                last_slots: RefCell::new(Vec::new()),
                hud_output: None,
                hud_pill_output: None,
                hud_pill_surface: None,
                game_mode: super::game_mode::GameModeController::new(sink),
                game_mode_auto_detect: true,
                game_mode_hud: false,
                perf_hud: super::game_mode::PerfHudState::hidden(),
                telemetry_path: super::game_mode::default_telemetry_path(),
                game_mode_policy: HashMap::new(),
                game_mode_consented_hints: HashSet::new(),
                seat_path: None,
                last_hud_pill_synced: None,
                last_perf_hud_synced: None,
            }
        }

        /// Apply live-reloaded `forum.toml` Game Mode preferences.
        pub fn apply_game_mode_config(
            &mut self,
            auto_detect: bool,
            hud: bool,
            policy: HashMap<String, super::game_mode::AppGameModePolicy>,
            consented_hints: HashSet<String>,
        ) {
            self.game_mode_auto_detect = auto_detect;
            self.game_mode_hud = hud;
            self.game_mode_policy = policy;
            self.game_mode_consented_hints = consented_hints;
        }

        /// Re-evaluate and push `perf_hud` (e.g., immediately after `apply_game_mode_config`).
        pub fn sync_perf_hud_state(&mut self, conn: &mut impl FrescoConn) -> io::Result<()> {
            self.sync_perf_hud_state_at(conn, std::time::Instant::now())
        }

        /// Deterministic clock variant of [`Self::sync_perf_hud_state`].
        pub fn sync_perf_hud_state_at(
            &mut self,
            conn: &mut impl FrescoConn,
            now: std::time::Instant,
        ) -> io::Result<()> {
            let unlocked = self.is_seat_unlocked();
            let pill = if unlocked {
                self.game_mode.hud_pill(now)
            } else {
                super::game_mode::HudPillState::hidden()
            };
            if self.sync_hud_outputs(conn, pill, unlocked)? {
                let surfaces = conn.enumerate()?;
                if surfaces
                    .iter()
                    .any(|s| matches!(s.role, WmRole::Hud | WmRole::Notification))
                {
                    self.declare(conn, &surfaces)?;
                }
            }
            Ok(())
        }

        fn hidden_hud_pill_id(&self) -> Option<u32> {
            if self.hud_pill_output.is_none() && !self.perf_hud.visible {
                self.hud_pill_surface
            } else {
                None
            }
        }

        /// The monitors to lay out on: the present ones, primary first. The
        /// primary is the top-left one (top row, then leftmost); it holds the
        /// bar and the dock, and takes the windows whose monitor is gone.
        pub fn monitors(&self) -> Vec<WmOutput> {
            let mut v: Vec<WmOutput> = self.outputs.iter().filter(|o| o.present && o.mirror_of == 0).copied().collect();
            v.sort_by_key(|o| (o.rect.y, o.rect.x, o.output));
            v
        }

        /// The monitor surface `s` shows on: chrome and the wallpaper on the
        /// primary; `Hud` and `Notification` target `self.hud_output` (or
        /// `self.hud_pill_output` / `self.perf_hud.output_id`) when set
        /// and present, else the primary; an app surface on its home if that
        /// monitor is here, else on the primary.
        pub fn monitor_of(&self, s: &WmSurfaceInfo, mons: &[WmOutput]) -> u64 {
            let primary = mons.first().map_or(0, |m| m.identity);
            if s.role == WmRole::Hud {
                let perf_out = self.perf_hud.visible.then_some(self.perf_hud.output_id);
                if let Some(target_out) = self.hud_pill_output.or(perf_out).or(self.hud_output) {
                    if let Some(m) = mons.iter().find(|m| m.output == target_out) {
                        return m.identity;
                    }
                }
                return primary;
            }
            if s.role == WmRole::Notification {
                if let Some(target_out) = self.hud_output {
                    if let Some(m) = mons.iter().find(|m| m.output == target_out) {
                        return m.identity;
                    }
                }
                return primary;
            }
            if matches!(s.role, WmRole::Chrome | WmRole::Background) {
                return primary;
            }
            // Full screen on a monitor the app named (a slideshow on the
            // projector), while that monitor is there.
            if s.full_screen_on != 0 && mons.iter().any(|m| m.identity == s.full_screen_on) {
                return s.full_screen_on;
            }
            self.home
                .get(&s.surface_id)
                .copied()
                .filter(|h| mons.iter().any(|m| m.identity == *h))
                .unwrap_or(primary)
        }

        /// Monitor `m`'s screen: its part of the desktop below frescod's
        /// trusted strip (the strip runs along the desktop's top), with the
        /// bar and dock reserved on the primary only.
        fn screen_of(&self, m: &WmOutput, primary: bool) -> Screen {
            let top = self.screen.rect.y;
            let y = m.rect.y.max(top);
            let h = m.rect.h - (y - m.rect.y);
            Screen {
                rect: WmRect { x: m.rect.x, y, w: m.rect.w, h },
                bar_h: if primary { self.screen.bar_h } else { 0 },
                dock_h: if primary { self.effective_dock_h() } else { 0 },
                scale_milli: m.scale_milli,
            }
        }

        /// Adopt frescod's monitors (after EV_DISPLAY_CHANGED) and re-lay out
        /// if they moved, came or went. Returns the new layout if it changed.
        pub fn set_outputs(&mut self, conn: &mut impl FrescoConn, outputs: Vec<WmOutput>)
            -> io::Result<Option<WmDeclareLayoutPayload>>
        {
            if outputs == self.outputs {
                return Ok(None);
            }
            // A span member newly held out for flapping: say which.
            for o in outputs.iter().filter(|o| o.flapping) {
                if !self.outputs.iter().any(|p| p.identity == o.identity && p.flapping) {
                    self.notices.push((
                        "A monitor keeps disconnecting".into(),
                        format!(
                            "The monitor on output {} dropped out 3 times in a minute. Its part of the \
                             game stays dark until it has stayed connected for 10 seconds; check its cable.",
                            o.output
                        ),
                    ));
                }
            }
            // The same monitors as before, moved: the session moved them, so
            // remember it. Another set: put it back where it was last left
            // (frescod knows only what it has seen since it started); what
            // it was then lands with the next EV_DISPLAY_CHANGED.
            let same_set = super::displays::set_of(&outputs) == super::displays::set_of(&self.outputs);
            let restore = !same_set || std::mem::take(&mut self.restoring);
            self.apply_remembered_displays(conn, &outputs, restore)?;
            // Windows with no home yet (opened while there was one monitor)
            // belong to the monitor they are on now, so a new monitor
            // becoming the primary doesn't pull them over to it.
            let mons = self.monitors();
            if !mons.is_empty() {
                for s in conn.enumerate()? {
                    if super::click_focusable_role(s.role) && !self.home.contains_key(&s.surface_id) {
                        let at = self.monitor_of(&s, &mons);
                        self.home.insert(s.surface_id, at);
                    }
                }
            }
            self.outputs = outputs;
            self.reconcile(conn).map(Some)
        }

        /// Bring monitors back as the session left them: a remembered UI size
        /// for each one frescod doesn't have it for, and, with `restore`, the
        /// remembered arrangement for this set. Otherwise (or when it is
        /// already in place) remember the arrangement as it is.
        pub fn apply_remembered_displays(&mut self, conn: &mut impl FrescoConn, outputs: &[WmOutput], restore: bool)
            -> io::Result<()>
        {
            for o in outputs {
                match self.displays.scales.get(&o.identity) {
                    Some(&s) if !o.ui_size_set || o.ui_size_milli != s => conn.set_output_ui_size(o.identity, s)?,
                    _ => {}
                }
            }
            /* A span moves its monitors apart for the bezels: that is not
             * an arrangement to keep, nor one to put back. */
            if self.span_up.borrow().is_some() {
                return Ok(());
            }
            if restore {
                let mirrors = self.displays.restore_mirrors(outputs);
                for &(m, src) in &mirrors {
                    conn.mirror_output(m, src)?;
                }
                if !mirrors.is_empty() {
                    eprintln!("forum-wm: mirroring as this set was left");
                    self.restoring = true; // the arrangement follows once they land
                    return Ok(());
                }
                if let Some(p) = self.displays.restore(outputs) {
                    eprintln!("forum-wm: putting {} monitor(s) back where they were", p.len());
                    return conn.arrange_outputs(p);
                }
            }
            if self.displays.remember(outputs) {
                self.save_displays();
            }
            Ok(())
        }

        /// Make output `which` mirror output `of` (None: stop). frescod
        /// checks it; the WM re-lays out on the EV_DISPLAY_CHANGED that
        /// follows, which also remembers it.
        pub fn mirror(&mut self, conn: &mut impl FrescoConn, which: u32, of: Option<u32>) -> io::Result<()> {
            let find = |n: u32| self.outputs.iter().find(|o| o.output == n).copied();
            let Some(a) = find(which) else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such output"));
            };
            let src = match of {
                None => 0,
                Some(n) => find(n).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such output"))?.identity,
            };
            conn.mirror_output(a.identity, src)
        }

        /// Set output `which`'s UI size (thousandths, one of
        /// `fresco_protocol::UI_SIZES`; 0 = the monitor's default) and
        /// remember it for that monitor.
        pub fn set_ui_size(&mut self, conn: &mut impl FrescoConn, which: u32, ui_size_milli: u32) -> io::Result<()> {
            let Some(o) = self.outputs.iter().find(|o| o.output == which).copied() else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such output"));
            };
            if ui_size_milli != 0 && !fresco_protocol::UI_SIZES.contains(&ui_size_milli) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a UI size"));
            }
            conn.set_output_ui_size(o.identity, ui_size_milli)?;
            if ui_size_milli == 0 {
                self.displays.scales.remove(&o.identity);
            } else {
                self.displays.scales.insert(o.identity, ui_size_milli);
            }
            self.save_displays();
            Ok(())
        }

        fn save_displays(&self) {
            if let Some(p) = &self.display_store {
                if let Err(e) = super::displays::save(p, &self.displays) {
                    eprintln!("forum-wm: {}: {e}", p.display());
                }
            }
        }

        /// Send the focused window to the next monitor (in the primary-first
        /// order, wrapping) and re-declare; it becomes that window's home.
        /// Returns the monitor it went to, `None` with one monitor or nothing
        /// focusable.
        pub fn move_focused_to_next_monitor(&mut self, conn: &mut impl FrescoConn)
            -> io::Result<Option<u64>>
        {
            let mons = self.monitors();
            if mons.len() < 2 {
                return Ok(None);
            }
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let focus = resolve_focus(&active, self.focus_intent);
            let Some(s) = active.iter().find(|s| s.surface_id == focus && super::click_focusable_role(s.role)) else {
                return Ok(None);
            };
            let here = self.monitor_of(s, &mons);
            let i = mons.iter().position(|m| m.identity == here).unwrap_or(0);
            let to = mons[(i + 1) % mons.len()].identity;
            self.home.insert(focus, to);
            self.snapped.remove(&focus); // a half of the old monitor means nothing on the new one
            self.focus_intent = Some(focus);
            self.declare(conn, &surfaces)?;
            Ok(Some(to))
        }

        /// Put output `which` beside output `of` (by output number), keeping
        /// the top (or left) edges aligned, and ask frescod to move it. The
        /// other monitors stay where they are; frescod refuses an arrangement
        /// that leaves a monitor detached or overlapping.
        pub fn place_output(&mut self, conn: &mut impl FrescoConn, which: u32, side: Side, of: u32)
            -> io::Result<()>
        {
            let find = |n: u32| self.outputs.iter().find(|o| o.output == n).copied();
            let (Some(a), Some(b)) = (find(which), find(of)) else {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such output"));
            };
            if which == of {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "an output can't sit beside itself"));
            }
            // The monitors with a place of their own (mirrors show another's).
            let placed: Vec<WmOutput> = self.outputs.iter().filter(|o| o.mirror_of == 0).copied().collect();
            // Monitors in one row (or one column): moving one in the middle
            // would leave its neighbours touching nothing, which frescod
            // refuses. So the row is put in its new order and packed again.
            let horizontal = matches!(side, Side::LeftOf | Side::RightOf);
            let in_line = placed.len() > 2
                && placed.iter().all(|o| if horizontal { o.rect.y == b.rect.y } else { o.rect.x == b.rect.x });
            if in_line {
                let mut line: Vec<WmOutput> = placed.iter().filter(|o| o.output != which).copied().collect();
                line.sort_by_key(|o| if horizontal { o.rect.x } else { o.rect.y });
                let at = line.iter().position(|o| o.output == of).unwrap_or(0);
                let at = if matches!(side, Side::RightOf | Side::Below) { at + 1 } else { at };
                line.insert(at, a);
                let mut edge = placed.iter().map(|o| if horizontal { o.rect.x } else { o.rect.y }).min().unwrap_or(0);
                let mut v = Vec::new();
                for o in &line {
                    if horizontal {
                        v.push(WmOutputPlacement { identity: o.identity, x: edge, y: o.rect.y });
                        edge += o.rect.w;
                    } else {
                        v.push(WmOutputPlacement { identity: o.identity, x: o.rect.x, y: edge });
                        edge += o.rect.h;
                    }
                }
                return conn.arrange_outputs(v);
            }
            let (x, y) = match side {
                Side::RightOf => (b.rect.x + b.rect.w, b.rect.y),
                Side::LeftOf => (b.rect.x - a.rect.w, b.rect.y),
                Side::Above => (b.rect.x, b.rect.y - a.rect.h),
                Side::Below => (b.rect.x, b.rect.y + b.rect.h),
            };
            // frescod refuses (without an answer) an arrangement where a
            // monitor touches no other; say so here instead.
            let after: Vec<WmRect> = placed
                .iter()
                .map(|o| if o.output == which { WmRect { x, y, ..o.rect } } else { o.rect })
                .collect();
            let touch = |p: &WmRect, q: &WmRect| {
                let ov_y = p.y < q.y + q.h && q.y < p.y + p.h;
                let ov_x = p.x < q.x + q.w && q.x < p.x + p.w;
                ((p.x + p.w == q.x || q.x + q.w == p.x) && ov_y) || ((p.y + p.h == q.y || q.y + q.h == p.y) && ov_x)
            };
            if after.len() > 1 && after.iter().enumerate().any(|(i, p)| !after.iter().enumerate().any(|(j, q)| i != j && touch(p, q))) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "that would leave a monitor touching no other; move the outer ones first"));
            }
            conn.arrange_outputs(vec![WmOutputPlacement { identity: a.identity, x, y }])
        }

        /// A human-facing label for space `i`: its configured name, else
        /// `"Space N"`, counted from 1 like Super+1..4.
        pub fn space_label(&self, i: usize) -> String {
            self.names.get(i).cloned().unwrap_or_else(|| format!("Space {}", i + 1))
        }

        /// The human focuses a surface (an intent); the next reconcile applies it.
        pub fn focus(&mut self, surface_id: u32) {
            self.focus_intent = Some(surface_id);
        }

        /// Assign a (new) surface to the active space — the default landing
        /// rule: a window opens on the space you're looking at.
        pub fn assign_to_active(&mut self, surface_id: u32) {
            self.assignment.insert(surface_id, self.active);
        }

        /// Switch the active space. The previous space's app surfaces
        /// fall out of the active set → render-gated (a whole desktop stops
        /// compositing); the new space's surfaces are arranged + composited.
        /// Focus resets so `arrange` picks the topmost document there. No-op
        /// (returns `None`) for an out-of-range or already-active space.
        fn save_active_zoom(&mut self) {
            if let Some(id) = self.zoomed {
                self.zoomed_spaces.insert(self.active, id);
            } else {
                self.zoomed_spaces.remove(&self.active);
            }
        }

        fn restore_active_zoom(&mut self) {
            self.zoomed = self.zoomed_spaces.get(&self.active).copied();
        }

        fn clear_zoom_for_surface(&mut self, id: u32) {
            if self.zoomed == Some(id) {
                self.zoomed = None;
            }
            self.zoomed_spaces.retain(|_, &mut z| z != id);
        }

        pub fn switch_space(&mut self, conn: &mut impl FrescoConn, ws: usize)
            -> io::Result<Option<usize>>
        {
            if ws >= self.spaces || ws == self.active {
                return Ok(None);
            }
            self.save_active_zoom();
            self.active = ws;
            self.focus_intent = None; // resolve focus within the newly-active space
            self.restore_active_zoom();
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces)?;
            let now = std::time::Instant::now();
            self.game_mode.on_space_switch_at(now);
            let _ = self.apply_hud_output_after_game_mode(conn, self.is_seat_unlocked(), now);
            Ok(Some(ws))
        }

        /// Move the focused surface to another space (the "send to desktop"
        /// intent) and re-declare, staying on the current space. The moved
        /// surface leaves the active set → render-gates; focus re-resolves among
        /// what remains. No-op (returns `None`) for an out-of-range / current
        /// space or when nothing focusable is on screen. Returns the moved
        /// surface id.
        pub fn move_focused_to_space(&mut self, conn: &mut impl FrescoConn, ws: usize)
            -> io::Result<Option<u32>>
        {
            if ws >= self.spaces || ws == self.active {
                return Ok(None);
            }
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let focus = arrange(&self.screen, &active, self.focus_intent).focus;
            if focus == 0 {
                return Ok(None); // nothing to move
            }
            let was_leased =
                self.game_mode.status().active && self.game_mode.status().surface_id == focus;
            self.assignment.insert(focus, ws);
            // Remember the placement by app-id so it persists: future launches of
            // this app (and the next reboot) land it here. The binary writes
            // `assign_rules` out to the state file after the move.
            if let Some((_user, app)) = active
                .iter()
                .find(|s| s.surface_id == focus)
                .and_then(|s| self.registry.resolve(s.owner_uid))
            {
                self.assign_rules.insert(app.to_string(), ws);
            }
            self.clear_zoom_for_surface(focus); // a moved window can't stay zoomed here
            self.focus_intent = None; // it left this space; re-resolve focus among the rest
            self.declare(conn, &surfaces)?;
            if was_leased {
                let now = std::time::Instant::now();
                self.game_mode.on_space_switch_at(now);
                let _ = self.apply_hud_output_after_game_mode(conn, self.is_seat_unlocked(), now);
            }
            Ok(Some(focus))
        }

        /// Toggle the split (tiled) intent for the active space and re-declare
        /// (forum.md §2.3). Tiled → documents side-by-side in columns, all
        /// visible; un-tiled → back to the stacked default (one focused fills,
        /// the rest render-gated). Returns the new tiled state.
        pub fn toggle_split(&mut self, conn: &mut impl FrescoConn) -> io::Result<bool> {
            let now_tiled = if self.tiled_spaces.remove(&self.active) {
                false
            } else {
                self.tiled_spaces.insert(self.active);
                true
            };
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces)?;
            Ok(now_tiled)
        }

        /// Toggle *zoom* (fullscreen) for the focused surface and re-declare
        /// (forum.md §2.3). Zoom on → that surface fills the screen, all else
        /// gates; zoom off → back to the arrangement. Returns the new zoom state.
        /// No-op (returns `false`) when there's no focusable surface.
        /// The surface the last declared layout focused (0: none).
        pub fn declared_focus(&self) -> u32 {
            self.declared_focus.get()
        }

        /// The registry app id of `surface`'s owner.
        pub fn app_of(&self, conn: &mut impl FrescoConn, surface: u32) -> Option<String> {
            let s = conn.enumerate().ok()?.into_iter().find(|s| s.surface_id == surface)?;
            self.registry.resolve(s.owner_uid).map(|(_, a)| a.to_string())
        }

        /// Move the PiP window to `corner` and lay out again.
        /// The bar reported its height (`Intent::ReserveTop`, points; it
        /// grows with the text size): give it that and re-lay out.
        pub fn set_bar_reserve(&mut self, conn: &mut impl FrescoConn, pt: u32) -> io::Result<()> {
            let pt = pt.clamp(forum_ctl::MIN_BAR_PT, forum_ctl::MAX_BAR_PT);
            if self.displays.bar_pt != pt {
                self.displays.bar_pt = pt;
                self.save_displays();
            }
            if pt as i32 == self.screen.bar_h {
                return Ok(());
            }
            self.screen.bar_h = pt as i32;
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces).map(|_| ())
        }

        /// Set the system text size (thousandths, one of
        /// `fresco_protocol::TEXT_SIZES`; 0 = 100%): frescod tells every
        /// client (resolution-independence.md §6). Remembered.
        pub fn set_text_size(&mut self, conn: &mut impl FrescoConn, text_size_milli: u32) -> io::Result<()> {
            let t = if text_size_milli == 1000 { 0 } else { text_size_milli };
            if t != 0 && !fresco_protocol::TEXT_SIZES.contains(&t) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a text size"));
            }
            let a = conn.appearance()?;
            conn.set_appearance(fresco_protocol::AppearancePayload { text_size_milli: t, ..a })?;
            if self.displays.text_size_milli != t {
                self.displays.text_size_milli = t;
                self.save_displays();
            }
            Ok(())
        }

        /// Active relative dock height percentage (`8 | 10 | 12 | 15`).
        pub fn dock_size_pct(&self) -> u32 {
            let pct = self.displays.dock_size_pct;
            if forum_ctl::DOCK_SIZE_PERCENTS.contains(&pct) {
                pct
            } else {
                forum_ctl::DOCK_SIZE_DEFAULT_PCT
            }
        }

        /// Active dock visibility mode (`AutoHide` or `Always`).
        pub fn dock_mode(&self) -> forum_ctl::DockMode {
            self.displays.dock_mode
        }

        /// Registered floating dock overlay (`WmRole::Chrome`), if active.
        pub fn dock_overlay(&self) -> Option<DockOverlaySpec> {
            self.dock_overlay.get()
        }

        /// Work-area bottom reservation actually withheld from windows (`0` when
        /// the dock runs as an Intellihide Chrome overlay).
        pub fn effective_dock_h(&self) -> i32 {
            if self.displays.dock_mode == forum_ctl::DockMode::AutoHide && self.dock_overlay.get().is_some() {
                0
            } else {
                self.screen.dock_h
            }
        }

        /// Primary monitor screen in device pixels (using `monitors()` if known).
        fn primary_screen(&self) -> Screen {
            let mons = self.monitors();
            match mons.first() {
                Some(m) => self.screen_of(m, true),
                None => Screen { dock_h: self.effective_dock_h(), ..self.screen },
            }
        }

        /// Set relative dock height percentage (`DOCK_SIZE_PERCENTS`; 0/10 = default).
        pub fn set_dock_size_pct(&mut self, pct: u32) -> io::Result<()> {
            if !forum_ctl::DOCK_SIZE_PERCENTS.contains(&pct) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a dock size percentage"));
            }
            let stored = if pct == forum_ctl::DOCK_SIZE_DEFAULT_PCT { 0 } else { pct };
            if self.displays.dock_size_pct != stored {
                self.displays.dock_size_pct = stored;
                self.save_displays();
            }
            if self.displays.dock_mode == forum_ctl::DockMode::AutoHide {
                self.dock_preview_until.set(Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(3),
                ));
            }
            Ok(())
        }

        /// Switch between Intellihide (`AutoHide`) and always-visible (`Always`) dock.
        pub fn set_dock_mode(&mut self, conn: &mut impl FrescoConn, mode: forum_ctl::DockMode) -> io::Result<()> {
            if self.displays.dock_mode != mode {
                self.displays.dock_mode = mode;
                self.save_displays();
            }
            if mode == forum_ctl::DockMode::Always {
                self.dock_revealed = false;
                self.dock_preview_until.set(None);
            }
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces).map(|_| ())
        }

        /// Register the session's floating `WmRole::Chrome` dock overlay surface.
        /// When `surface_id == 0`, resolves the session's dock Chrome surface by
        /// registry identity (`org.atrium.forum-dock`) or matching `min_size`.
        /// Any caller trying to register a non-`Chrome` surface is denied.
        pub fn set_dock_overlay(
            &mut self,
            conn: &mut impl FrescoConn,
            surface_id: u32,
            w_pt: u32,
            h_pt: u32,
            margin_pt: u32,
        ) -> io::Result<()> {
            let surfaces = conn.enumerate()?;
            let resolved_id = if surface_id != 0 {
                surfaces
                    .iter()
                    .find(|s| s.surface_id == surface_id && s.role == WmRole::Chrome)
                    .map(|s| s.surface_id)
            } else {
                self.dock_overlay
                    .get()
                    .map(|d| d.surface_id)
                    .filter(|&id| surfaces.iter().any(|s| s.surface_id == id && s.role == WmRole::Chrome))
                    .or_else(|| {
                        surfaces
                            .iter()
                            .find(|s| {
                                s.role == WmRole::Chrome
                                    && self
                                        .registry
                                        .resolve(s.owner_uid)
                                        .is_some_and(|(_, app)| app == "org.atrium.forum-dock")
                            })
                            .map(|s| s.surface_id)
                    })
                    .or_else(|| {
                        surfaces
                            .iter()
                            .find(|s| s.role == WmRole::Chrome && s.min_size == (w_pt, h_pt))
                            .map(|s| s.surface_id)
                    })
            };
            let Some(target_id) = resolved_id else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "dock overlay requires a WmRole::Chrome surface",
                ));
            };
            self.dock_overlay.set(Some(DockOverlaySpec {
                surface_id: target_id,
                w_pt: w_pt.clamp(48, 4096),
                h_pt: h_pt.clamp(24, forum_ctl::MAX_RESERVE_PT),
                margin_pt: margin_pt.min(64),
            }));
            self.declare(conn, &surfaces).map(|_| ())
        }

        /// Pin or unpin the dock overlay open (used by `Applications` view).
        pub fn set_dock_reveal(&mut self, conn: &mut impl FrescoConn, show: bool) -> io::Result<()> {
            self.dock_pinned_open = show;
            if !show {
                self.dock_revealed = false;
            }
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces).map(|_| ())
        }

        /// Bottom-centered screen rectangle (device px) for the Chrome dock overlay.
        pub fn dock_overlay_rect(&self, screen: &Screen, spec: DockOverlaySpec) -> WmRect {
            let w = screen.px(spec.w_pt as i32).clamp(1, screen.rect.w.max(1));
            let h = screen.px(spec.h_pt as i32).clamp(1, screen.rect.h.max(1));
            let m = screen.px(spec.margin_pt as i32);
            let x = screen.rect.x + (screen.rect.w - w) / 2;
            let bar_bottom = screen.rect.y + screen.px(screen.bar_h);
            let y = (screen.rect.y + screen.rect.h - h - m).max(bar_bottom);
            WmRect { x, y, w, h }
        }

        fn dock_overlay_visible(&self, active_primary: &[WmSurfaceInfo], now: std::time::Instant) -> bool {
            let preview = self.dock_preview_until.get().is_some_and(|until| {
                if now < until {
                    true
                } else {
                    self.dock_preview_until.set(None);
                    false
                }
            });
            if self.displays.dock_mode == forum_ctl::DockMode::Always
                || self.dock_pinned_open
                || self.dock_revealed
                || preview
            {
                return true;
            }
            !active_primary.iter().any(|s| {
                matches!(s.role, WmRole::Document | WmRole::Panel | WmRole::Dialog | WmRole::Pip)
            })
        }

        /// React to pointer motion (coordinates in points relative to `window_id`)
        /// for bottom hot-edge Intellihide reveal and sticky auto-hide.
        pub fn on_pointer_motion(
            &mut self,
            conn: &mut impl FrescoConn,
            window_id: u32,
            x_pt: f32,
            y_pt: f32,
        ) -> io::Result<bool> {
            let Some(spec) = self.dock_overlay.get() else {
                return Ok(false);
            };
            if self.displays.dock_mode != forum_ctl::DockMode::AutoHide {
                return Ok(false);
            }
            let primary = self.primary_screen();
            let (ox, oy, scale_milli) = if window_id == 0 {
                (0.0_f32, 0.0_f32, primary.scale_milli.max(1))
            } else if let Some((_, r, sc)) = self.last_slots.borrow().iter().find(|(id, _, _)| *id == window_id) {
                (r.x as f32, r.y as f32, (*sc).max(1))
            } else {
                return Ok(false);
            };
            let scale = scale_milli as f32 / 1000.0;
            let gx = ox + x_pt * scale;
            let gy = oy + y_pt * scale;
            let sr = primary.rect;
            let on_primary = gx >= sr.x as f32
                && gx < (sr.x + sr.w) as f32
                && gy >= sr.y as f32
                && gy <= (sr.y + sr.h) as f32;
            let hot_px = primary.px(4).max(2) as f32;
            let dock_r = self.dock_overlay_rect(&primary, spec);
            let reveal = if self.dock_revealed {
                window_id == spec.surface_id
                    || (on_primary
                        && gy >= (dock_r.y - primary.px(14)) as f32
                        && gx >= (dock_r.x - primary.px(24)) as f32
                        && gx <= (dock_r.x + dock_r.w + primary.px(24)) as f32)
            } else {
                on_primary && gy >= (sr.y + sr.h) as f32 - hot_px
            };
            if reveal == self.dock_revealed {
                return Ok(false);
            }
            self.dock_revealed = reveal;
            self.reconcile(conn)?;
            Ok(true)
        }

        /// Expire temporary dock size preview timer when due.
        pub fn tick_dock_preview(&mut self, conn: &mut impl FrescoConn) -> io::Result<bool> {
            let Some(until) = self.dock_preview_until.get() else {
                return Ok(false);
            };
            if std::time::Instant::now() < until {
                return Ok(false);
            }
            self.dock_preview_until.set(None);
            self.reconcile(conn)?;
            Ok(true)
        }

        /// The dock reported how tall it draws (`Intent::ReserveBottom`, in
        /// points): keep that much free at the bottom of the main monitor and
        /// re-lay out. Clamped to `forum_ctl::MAX_RESERVE_PT`.
        pub fn set_dock_reserve(&mut self, conn: &mut impl FrescoConn, pt: u32) -> io::Result<()> {
            let pt = pt.min(forum_ctl::MAX_RESERVE_PT) as i32;
            if self.displays.dock_pt != pt as u32 {
                self.displays.dock_pt = pt as u32;
                self.save_displays();
            }
            if pt == self.screen.dock_h {
                return Ok(());
            }
            self.screen.dock_h = pt;
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces).map(|_| ())
        }

        pub fn set_pip_corner(&mut self, conn: &mut impl FrescoConn, corner: forum_ctl::Corner) -> io::Result<()> {
            self.pip_corner = corner;
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces).map(|_| ())
        }

        pub fn toggle_zoom(&mut self, conn: &mut impl FrescoConn) -> io::Result<bool> {
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let focus = self.layout_active(&active).focus;
            let now_zoomed = if self.zoomed == Some(focus) {
                self.zoomed = None;
                false
            } else if focus != 0 {
                self.zoomed = Some(focus);
                self.focus_intent = Some(focus);
                true
            } else {
                false // nothing to zoom
            };
            self.save_active_zoom();
            self.declare(conn, &surfaces)?;
            Ok(now_zoomed)
        }

        /// The span the zoom wants now: the zoomed window, if its monitor is
        /// in a span group of this set and the app may span, over the
        /// group's monitors still on the desktop (present, or within their
        /// grace: frescod keeps a member's place while it is briefly gone).
        fn wanted_span(&self, active: &[WmSurfaceInfo]) -> Option<(u32, Vec<u64>, (u32, u32))> {
            let z = self.zoomed?;
            let s = active.iter().find(|s| s.surface_id == z)?;
            if self.displays.no_span.contains(&s.owner_app) {
                return None;
            }
            let mons = self.monitors();
            let home = self.monitor_of(s, &mons);
            // This set's group; else (a member gone for good makes another
            // set) the remembered group with the most monitors still here.
            let here = |g: &&forum_ctl::SpanGroupInfo| g.members.iter().filter(|id| self.outputs.iter().any(|o| o.identity == **id)).count();
            let g = match self.displays.spans.get(&super::displays::set_of(&self.outputs)) {
                Some(groups) => groups.iter().find(|g| g.members.contains(&home))?,
                None => self.displays.spans.values().flatten().filter(|g| g.members.contains(&home)).max_by_key(here)?,
            };
            let members: Vec<u64> = g
                .members
                .iter()
                .copied()
                .filter(|id| self.outputs.iter().any(|o| o.identity == *id && o.mirror_of == 0))
                .collect();
            if members.len() < 2 {
                return None;
            }
            if let Some(fi) = self.focus_intent.filter(|&fi| fi != z) {
                if let Some(other) = active.iter().find(|d| d.surface_id == fi && d.role == WmRole::Document) {
                    let other_mon = self.monitor_of(other, &mons);
                    if other_mon == home || members.contains(&other_mon) {
                        return None;
                    }
                }
            }
            let gaps = if g.gap_mm == 0 {
                (g.gap, g.gap)
            } else {
                let outs: Vec<&WmOutput> = members.iter().filter_map(|id| self.outputs.iter().find(|o| o.identity == *id)).collect();
                (bezel_px(g.gap_mm, &outs, |o| (o.rect.w, o.width_mm)), bezel_px(g.gap_mm, &outs, |o| (o.rect.h, o.height_mm)))
            };
            Some((z, members, gaps))
        }

        /// Ask frescod for the span the zoom wants, or end the one up.
        fn sync_span(&self, conn: &mut impl FrescoConn, active: &[WmSurfaceInfo]) -> io::Result<()> {
            let want = self.wanted_span(active);
            let now = self.span_up.borrow().as_ref().map(|s| (s.window, s.members.clone(), s.gaps));
            if want == now {
                return Ok(());
            }
            if let Some((w, m, _)) = &want {
                if self.span_refused.borrow().as_ref() == Some(&(*w, m.clone())) {
                    // Refused before: zoom stays on one monitor.
                    if now.is_none() {
                        return Ok(());
                    }
                }
            }
            if now.is_some() && want.is_none() {
                let ended = conn.span_group(fresco_protocol::WmSpanGroupPayload {
                    window_id: 0, members: Vec::new(), gaps_x: Vec::new(), gaps_y: Vec::new(),
                });
                *self.span_up.borrow_mut() = None;
                eprintln!("forum-wm: span ended");
                return ended.map(|_| ());
            }
            let Some((window, members, gaps)) = want else { return Ok(()) };
            let rects: Vec<WmRect> = members.iter().filter_map(|id| self.outputs.iter().find(|o| o.identity == *id)).map(|o| o.rect).collect();
            let distinct = |f: fn(&WmRect) -> i32| {
                let mut v: Vec<i32> = rects.iter().map(f).collect();
                v.sort_unstable();
                v.dedup();
                v.len()
            };
            let (cols, rows) = (distinct(|r| r.x), distinct(|r| r.y));
            let between = |n: usize, gap: u32| if gap == 0 { Vec::new() } else { vec![gap; n.saturating_sub(1)] };
            let p = fresco_protocol::WmSpanGroupPayload { window_id: window, members: members.clone(), gaps_x: between(cols, gaps.0), gaps_y: between(rows, gaps.1) };
            match conn.span_group(p) {
                Ok(rect) => {
                    eprintln!("forum-wm: window {window} spans {} monitors ({}x{})", members.len(), rect.w, rect.h);
                    *self.span_up.borrow_mut() = Some(SpanUp { window, members, gaps, rect });
                    *self.span_refused.borrow_mut() = None;
                }
                Err(e) => {
                    eprintln!("forum-wm: span refused ({e}); the zoom stays on one monitor");
                    *self.span_refused.borrow_mut() = Some((window, members));
                    if now.is_some() {
                        *self.span_up.borrow_mut() = None;
                        let _ = conn.span_group(fresco_protocol::WmSpanGroupPayload {
                            window_id: 0, members: Vec::new(), gaps_x: Vec::new(), gaps_y: Vec::new(),
                        });
                    }
                }
            }
            Ok(())
        }

        /// Make outputs `outs` a span group of this set of monitors, with
        /// `gap` hidden pixels between neighbours (fresco-span.md §3, §4):
        /// two or more monitors, all at one mode, none a mirror. They
        /// leave any group they were in; one output alone just leaves.
        /// Remembered; a zoom on one of them now covers them all.
        pub fn set_span_group(&mut self, conn: &mut impl FrescoConn, outs: &[u32], gap: u32, gap_mm: u32) -> io::Result<()> {
            let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
            let mut members = Vec::new();
            for &n in outs {
                let o = self.outputs.iter().find(|o| o.output == n).ok_or_else(|| bad("no such output"))?;
                if o.mirror_of != 0 {
                    return Err(bad("a mirror can't be in a span group"));
                }
                if members.contains(&o.identity) {
                    return Err(bad("an output named twice"));
                }
                members.push(o.identity);
            }
            if members.len() >= 2 {
                let first = self.outputs.iter().find(|o| o.identity == members[0]).unwrap();
                let one_mode = members.iter().all(|id| {
                    self.outputs.iter().any(|o| o.identity == *id && (o.rect.w, o.rect.h, o.refresh_mhz) == (first.rect.w, first.rect.h, first.refresh_mhz))
                });
                if !one_mode {
                    return Err(bad("the monitors of a span group must run one mode"));
                }
                if first.rect.w < first.rect.h {
                    return Err(bad("a span is landscape only"));
                }
                if gap > 1000 {
                    return Err(bad("a bezel gap of more than 1000 pixels"));
                }
                if gap_mm > 200 {
                    return Err(bad("a bezel of more than 200 mm"));
                }
                if gap_mm != 0 && members.iter().any(|id| self.outputs.iter().any(|o| o.identity == *id && o.width_mm == 0)) {
                    return Err(bad("a monitor doesn't give its physical size: give the gap in pixels"));
                }
            }
            let key = super::displays::set_of(&self.outputs);
            let groups = self.displays.spans.entry(key.clone()).or_default();
            for g in groups.iter_mut() {
                g.members.retain(|id| !members.contains(id));
            }
            groups.retain(|g| g.members.len() >= 2);
            if members.len() >= 2 {
                groups.push(forum_ctl::SpanGroupInfo { members, gap: if gap_mm != 0 { 0 } else { gap }, gap_mm });
            }
            if groups.is_empty() {
                self.displays.spans.remove(&key);
            }
            self.save_displays();
            *self.span_refused.borrow_mut() = None;
            self.reconcile(conn).map(|_| ())
        }

        /// This set's span groups, and the window spanning now (0: none).
        pub fn span_groups(&self) -> (Vec<forum_ctl::SpanGroupInfo>, u32) {
            let g = self.displays.spans.get(&super::displays::set_of(&self.outputs)).cloned().unwrap_or_default();
            (g, self.span_up.borrow().as_ref().map_or(0, |s| s.window))
        }

        /// Let app `app` span (or keep its zoom on one monitor); remembered.
        pub fn set_app_spans(&mut self, conn: &mut impl FrescoConn, app: &str, spans: bool) -> io::Result<()> {
            if app.is_empty() || app.len() > 255 || app.chars().any(char::is_whitespace) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "an app id, without spaces"));
            }
            if spans {
                self.displays.no_span.remove(app);
            } else {
                self.displays.no_span.insert(app.to_string());
            }
            self.save_displays();
            self.reconcile(conn).map(|_| ())
        }

        /// Snap the focused document to a half of the work area (the snap intent,
        /// forum.md §2.3) and re-declare. Entering snap mode manually tiles the
        /// snapped docs; unsnapped docs render-gate. Only documents snap (chrome /
        /// dialogs aren't snap targets). No-op (`None`) otherwise. Returns the
        /// snapped surface.
        pub fn snap_focused(&mut self, conn: &mut impl FrescoConn, snap: Snap)
            -> io::Result<Option<u32>>
        {
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let focus = arrange(&self.screen, &active, self.focus_intent).focus;
            let is_doc = active.iter().any(|s| s.surface_id == focus && s.role == WmRole::Document);
            if focus == 0 || !is_doc {
                return Ok(None);
            }
            self.snapped.insert(focus, snap);
            self.clear_zoom_for_surface(focus); // snap supersedes zoom for this surface
            self.declare(conn, &surfaces)?;
            Ok(Some(focus))
        }

        /// Un-snap the focused document (back toward the normal arrangement) and
        /// re-declare. Returns the surface if it had been snapped.
        pub fn unsnap_focused(&mut self, conn: &mut impl FrescoConn) -> io::Result<Option<u32>> {
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let focus = arrange(&self.screen, &active, self.focus_intent).focus;
            let removed = self.snapped.remove(&focus).is_some();
            self.declare(conn, &surfaces)?;
            Ok(removed.then_some(focus))
        }

        /// Pick the layout for the active space's visible surfaces, applying
        /// the active intent: zoom (one surface fills the screen) > snap (manual
        /// tile of the snapped docs) > the space's split/stacked arrangement.
        ///
        /// With several monitors each one is laid out on its own, for the
        /// surfaces that show on it ([`Self::monitor_of`]): the intents apply
        /// per monitor (zoom fills the zoomed window's monitor, split tiles
        /// each monitor's documents), and a monitor without the focused window
        /// keeps showing the document last on top of it.
        fn layout_active(&self, active: &[WmSurfaceInfo]) -> WmDeclareLayoutPayload {
            let mons = self.monitors();
            // A span: its window covers the group's monitors; the others
            // are laid out as usual.
            if let Some(su) = self.span_up.borrow().clone().filter(|su| active.iter().any(|s| s.surface_id == su.window)) {
                let mut slots = vec![WmSlot { surface_id: su.window, rect: su.rect, layer: 0 }];
                for (i, m) in mons.iter().enumerate().filter(|(_, m)| !su.members.contains(&m.identity)) {
                    let sub: Vec<WmSurfaceInfo> = active
                        .iter()
                        .filter(|s| s.surface_id != su.window && self.monitor_of(s, &mons) == m.identity)
                        .cloned()
                        .collect();
                    if sub.is_empty() {
                        continue;
                    }
                    let f = self.top.borrow().get(&m.identity).copied().filter(|t| sub.iter().any(|s| s.surface_id == *t));
                    slots.extend(self.layout_on(&self.screen_of(m, i == 0), &sub, f).slots);
                }
                return WmDeclareLayoutPayload { slots, focus: su.window, focus_cause: 0 };
            }
            match mons.as_slice() {
                [] => {
                    let sc = Screen { dock_h: self.effective_dock_h(), ..self.screen };
                    return self.layout_on(&sc, active, self.focus_intent);
                }
                // One monitor left (the others gone, or within their grace):
                // everything on it, sized to it rather than to the desktop.
                [m] => return self.layout_on(&self.screen_of(m, true), active, self.focus_intent),
                _ => {}
            }
            let focus = if self.focus_intent.is_none() && !active.iter().any(|s| s.role == WmRole::Dialog) {
                self.zoomed
                    .filter(|z| active.iter().any(|s| s.surface_id == *z))
                    .or_else(|| {
                        active
                            .iter()
                            .filter(|s| s.full_screen_on != 0 && s.role == WmRole::Document)
                            .map(|s| s.surface_id)
                            .max()
                    })
                    .unwrap_or_else(|| resolve_focus(active, None))
            } else {
                resolve_focus(active, self.focus_intent)
            };
            let mut slots = Vec::new();
            for (i, m) in mons.iter().enumerate() {
                let sub: Vec<WmSurfaceInfo> =
                    active.iter().filter(|s| self.monitor_of(s, &mons) == m.identity).cloned().collect();
                if sub.is_empty() {
                    continue;
                }
                let has = |id: u32| sub.iter().any(|s| s.surface_id == id);
                let f = if has(focus) {
                    Some(focus)
                } else {
                    self.top.borrow().get(&m.identity).copied().filter(|t| has(*t))
                };
                let l = self.layout_on(&self.screen_of(m, i == 0), &sub, f);
                if l.focus != 0 && sub.iter().any(|s| s.surface_id == l.focus && s.role == WmRole::Document) {
                    self.top.borrow_mut().insert(m.identity, l.focus);
                }
                slots.extend(l.slots);
            }
            WmDeclareLayoutPayload { slots, focus, focus_cause: 0 }
        }

        /// [`Self::layout_active`] on one screen.
        fn layout_on(&self, screen: &Screen, active: &[WmSurfaceInfo], focus_intent: Option<u32>)
            -> WmDeclareLayoutPayload
        {
            let mut l = self.layout_on_roles(screen, active, focus_intent);
            crate::fit_min_sizes(&mut l, screen, active);
            crate::place_pip(&mut l, screen, active, self.pip_corner);
            if let Some(spec) = self.dock_overlay.get() {
                if active.iter().any(|s| s.surface_id == spec.surface_id && s.role == WmRole::Chrome) {
                    if let Some(slot) = l.slots.iter_mut().find(|s| s.surface_id == spec.surface_id) {
                        slot.rect = self.dock_overlay_rect(screen, spec);
                        slot.layer = crate::layer(WmRole::Chrome);
                    }
                }
            }
            l
        }

        fn fullscreen_with_overlays(
            screen: &Screen,
            active: &[WmSurfaceInfo],
            fs_id: u32,
        ) -> WmDeclareLayoutPayload {
            let overlays: Vec<&WmSurfaceInfo> = active
                .iter()
                .filter(|s| matches!(s.role, WmRole::Hud | WmRole::Notification))
                .collect();
            if overlays.is_empty() {
                return WmDeclareLayoutPayload {
                    slots: vec![WmSlot { surface_id: fs_id, rect: screen.rect, layer: 0 }],
                    focus: fs_id,
                    focus_cause: 0,
                };
            }
            let mut slots = Vec::with_capacity(1 + overlays.len());
            for s in overlays {
                slots.push(WmSlot {
                    surface_id: s.surface_id,
                    rect: super::rect_for_surface(screen, s),
                    layer: super::surface_layer(s),
                });
            }
            // Place the fullscreen window below Hud (1) and Notification (-1)
            // so Game Mode HUD pills and Tier 1/2 toasts render on output_id
            // without being occluded behind the fullscreen surface.
            slots.push(WmSlot { surface_id: fs_id, rect: screen.rect, layer: 2 });
            slots.sort_by_key(|s| s.layer);
            WmDeclareLayoutPayload { slots, focus: fs_id, focus_cause: 0 }
        }

        fn layout_on_roles(&self, screen: &Screen, active: &[WmSurfaceInfo], focus_intent: Option<u32>)
            -> WmDeclareLayoutPayload
        {
            let focused_other_doc = |fs_id: u32| {
                focus_intent.is_some_and(|fi| {
                    self.focus_intent == Some(fi)
                        && fi != fs_id
                        && active
                            .iter()
                            .any(|s| s.surface_id == fi && s.role == WmRole::Document)
                })
            };
            // A window the app put full screen (a slideshow) fills its
            // monitor alone, as a zoom does (keeping Hud/Notification overlays),
            // unless another document on this monitor is explicitly focused.
            if let Some(f) = focus_intent
                .filter(|fi| {
                    active.iter().any(|s| {
                        s.surface_id == *fi && s.full_screen_on != 0 && s.role == WmRole::Document
                    })
                })
                .or_else(|| {
                    active
                        .iter()
                        .filter(|s| s.full_screen_on != 0 && s.role == WmRole::Document)
                        .map(|s| s.surface_id)
                        .max()
                })
            {
                if !focused_other_doc(f) {
                    return Self::fullscreen_with_overlays(screen, active, f);
                }
            }
            // Zoom wins: the zoomed surface alone fills the whole screen,
            // unless another document on this monitor is explicitly focused.
            if let Some(zid) = self.zoomed.filter(|z| active.iter().any(|s| s.surface_id == *z)) {
                if !focused_other_doc(zid) {
                    return Self::fullscreen_with_overlays(screen, active, zid);
                }
            }
            // Snap: if any visible document is snapped, enter snap mode.
            if active.iter().any(|s| s.role == WmRole::Document && self.snapped.contains_key(&s.surface_id)) {
                return arrange_snapped(screen, active, focus_intent, &self.snapped);
            }
            // Otherwise the space's split (tiled) or stacked arrangement.
            let tiled = self.tiled_spaces.contains(&self.active);
            if let Some(f) = focus_intent.filter(|f| active.iter().any(|s| s.surface_id == *f && s.role == WmRole::Document)) {
                self.front_doc.set(Some(f));
            }
            crate::arrange_front(screen, active, focus_intent, self.front_doc.get(), tiled)
        }

        /// Compute occlusion-driven rendering decisions independently per
        /// monitor so fullscreen/stacked occlusion on Monitor 0 never gates
        /// visible Tier U1 surfaces on Monitor 1 (`game-mode.md` §7.3).
        pub fn rendering_decisions_for_monitors(
            &self,
            layout: &WmDeclareLayoutPayload,
            active: &[WmSurfaceInfo],
            mons: &[WmOutput],
        ) -> Vec<WmSetRenderingPayload> {
            if mons.len() <= 1 {
                return rendering_decisions(layout);
            }
            let primary = mons.first().map_or(0, |m| m.identity);
            let span_win = self.span_up.borrow().as_ref().map(|su| su.window);
            let mut by_mon: HashMap<u64, Vec<WmSlot>> = HashMap::new();
            let mut spanned_slots = Vec::new();
            for slot in &layout.slots {
                if span_win == Some(slot.surface_id) {
                    spanned_slots.push(slot.clone());
                    continue;
                }
                let mid = active
                    .iter()
                    .find(|s| s.surface_id == slot.surface_id)
                    .map_or(primary, |s| self.monitor_of(s, mons));
                by_mon.entry(mid).or_default().push(slot.clone());
            }
            let mut out = Vec::with_capacity(layout.slots.len());
            for s in spanned_slots {
                out.push(WmSetRenderingPayload { surface_id: s.surface_id, rendering: true });
            }
            for slots in by_mon.into_values() {
                let sub_layout = WmDeclareLayoutPayload {
                    slots,
                    focus: layout.focus,
                    focus_cause: layout.focus_cause,
                };
                out.extend(rendering_decisions(&sub_layout));
            }
            out
        }

        /// The space-aware placement step shared by every reconcile path:
        /// choose the active-space layout, declare it, then render-gate every
        /// surface NOT placed in it — apps on inactive spaces, and (in zoom /
        /// snap mode) the active-space surfaces the intent excluded. So an
        /// inactive space, or a hidden window, fully stops compositing.
        fn declare(&self, conn: &mut impl FrescoConn, surfaces: &[WmSurfaceInfo])
            -> io::Result<WmDeclareLayoutPayload>
        {
            if let Some(spec) = self.dock_overlay.get() {
                if !surfaces.iter().any(|s| s.surface_id == spec.surface_id && s.role == WmRole::Chrome) {
                    self.dock_overlay.set(None);
                }
            }
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            self.sync_span(conn, &active)?;
            let mut layout = self.layout_active(&active);
            layout.focus_cause = self.focus_cause.take();
            conn.declare_layout(&layout)?;
            self.declared_focus.set(layout.focus);

            let mons = self.monitors();
            {
                let mut ls = self.last_slots.borrow_mut();
                ls.clear();
                for s in &layout.slots {
                    let sc = if mons.len() > 1 {
                        active
                            .iter()
                            .find(|info| info.surface_id == s.surface_id)
                            .and_then(|info| {
                                let mid = self.monitor_of(info, &mons);
                                mons.iter().find(|m| m.identity == mid).map(|m| m.scale_milli)
                            })
                            .unwrap_or(self.screen.scale_milli)
                    } else if let Some(m) = mons.first() {
                        m.scale_milli
                    } else {
                        self.screen.scale_milli
                    };
                    ls.push((s.surface_id, s.rect, sc));
                }
            }

            let dock_id = self
                .dock_overlay
                .get()
                .map(|d| d.surface_id)
                .filter(|id| layout.slots.iter().any(|s| s.surface_id == *id))
                .filter(|id| active.iter().any(|s| s.surface_id == *id && s.role == WmRole::Chrome));
            let dock_visible = if dock_id.is_some() {
                let primary = mons.first().map_or(0, |m| m.identity);
                let active_primary: Vec<WmSurfaceInfo> = if mons.len() > 1 {
                    active.iter().filter(|s| self.monitor_of(s, &mons) == primary).cloned().collect()
                } else {
                    active.clone()
                };
                self.dock_overlay_visible(&active_primary, std::time::Instant::now())
            } else {
                true
            };

            let placed: HashSet<u32> = layout.slots.iter().map(|s| s.surface_id).collect();
            let mut decisions = if let Some(did) = dock_id.filter(|_| !dock_visible) {
                let mut vis_layout = layout.clone();
                vis_layout.slots.retain(|s| s.surface_id != did);
                let mut d = self.rendering_decisions_for_monitors(&vis_layout, &active, &mons);
                d.push(WmSetRenderingPayload { surface_id: did, rendering: false });
                d
            } else {
                let mut d = self.rendering_decisions_for_monitors(&layout, &active, &mons);
                if let Some(did) = dock_id {
                    if let Some(entry) = d.iter_mut().find(|x| x.surface_id == did) {
                        entry.rendering = true;
                    }
                }
                d
            };
            for s in surfaces.iter().filter(|s| !placed.contains(&s.surface_id)) {
                decisions.push(WmSetRenderingPayload { surface_id: s.surface_id, rendering: false });
            }
            conn.set_rendering(&decisions)?;
            Ok(layout)
        }

        /// Re-derive and push the layout for the active space: enumerate,
        /// arrange the visible surfaces, declare the atomic layout, gate the
        /// occluded ones + every inactive-space surface. Returns the
        /// declared (active-space) layout.
        /// The output changed size (a mode switch or a monitor swap): adopt the
        /// new screen and re-lay out every surface for it. A screen of zero
        /// area (monitor unplugged) keeps the old layout: there is nothing to
        /// place windows on, and the next plug brings a real size.
        pub fn set_screen(&mut self, conn: &mut impl FrescoConn, screen: Screen)
            -> io::Result<Option<WmDeclareLayoutPayload>>
        {
            // The dock's reservation is the dock's word (`set_dock_reserve`),
            // not the mode's: a new mode keeps it.
            let screen = Screen { dock_h: self.screen.dock_h, bar_h: self.screen.bar_h, ..screen };
            if screen.rect.w <= 0 || screen.rect.h <= 0 || screen == self.screen {
                return Ok(None);
            }
            self.screen = screen;
            self.reconcile(conn).map(Some)
        }

        pub fn reconcile(&self, conn: &mut impl FrescoConn) -> io::Result<WmDeclareLayoutPayload> {
            let surfaces = conn.enumerate()?;
            self.declare(conn, &surfaces)
        }

        /// Focus-follows-click: react to a pointer-button press frescod reported
        /// over surface `clicked` (the compositor tags the event with the
        /// hit-test target, so it's the surface *under the cursor*, not the
        /// currently-focused one). If that surface is a focusable app surface
        /// that isn't already focused, move focus to it and re-declare the
        /// layout. Returns the new focus when it changed, `None` otherwise.
        ///
        /// One enumerate serves both the current-focus check and the re-arrange,
        /// so a click that doesn't change focus costs a single round-trip and no
        /// layout push.
        pub fn focus_click(&mut self, conn: &mut impl FrescoConn, clicked: u32)
            -> io::Result<Option<u32>>
        {
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let resolved = arrange(&self.screen, &active, self.focus_intent).focus;
            // A click in a slot (an embedded page) is a click on the
            // window it is embedded in; frescod gives the slot the keys.
            let clicked = if active.iter().any(|s| s.surface_id == clicked) {
                clicked
            } else {
                conn.embed_parent(clicked)?.unwrap_or(clicked)
            };
            if !self.dock_overlay.get().is_some_and(|d| d.surface_id == clicked)
                && (self.dock_revealed || self.dock_preview_until.get().is_some())
            {
                self.dock_revealed = false;
                self.dock_preview_until.set(None);
                let _ = self.declare(conn, &surfaces);
            }
            match resolve_click_focus(&active, clicked, Some(resolved)) {
                Some(id) => {
                    self.focus_intent = Some(id);
                    self.focus_cause.set(fresco_protocol::focus_cause::POINTER);
                    let layout = self.declare(conn, &surfaces)?;
                    Ok(Some(layout.focus))
                }
                None => Ok(None),
            }
        }

        /// Bring `id` forward and focus it, on its own space (switching to
        /// it): frescod asks this when a link was just handed to the app
        /// on a press in another app (opening-links.md §5). Only a
        /// focusable app surface; `None` for anything else.
        pub fn activate(&mut self, conn: &mut impl FrescoConn, id: u32)
            -> io::Result<Option<u32>>
        {
            let surfaces = conn.enumerate()?;
            let Some(s) = surfaces.iter().find(|s| s.surface_id == id) else { return Ok(None) };
            if !click_focusable(s.role) {
                return Ok(None);
            }
            let mut switched_space = false;
            if let Some(&ws) = self.assignment.get(&id) {
                if ws != self.active && ws < self.spaces {
                    switched_space = true;
                    self.save_active_zoom();
                    self.active = ws;
                    self.restore_active_zoom();
                }
            }
            self.focus_intent = Some(id);
            self.focus_cause.set(fresco_protocol::focus_cause::PROGRAM);
            let layout = self.declare(conn, &surfaces)?;
            if switched_space {
                let now = std::time::Instant::now();
                self.game_mode.on_space_switch_at(now);
                let _ = self.apply_hud_output_after_game_mode(conn, self.is_seat_unlocked(), now);
            }
            Ok(Some(layout.focus))
        }

        /// A newly-created surface. Per forum.md §2.3 a new *document* opens
        /// focused; other roles don't steal focus (a dialog grabs it via
        /// `arrange` already; panels/chrome/background never do). Reconciles
        /// either way to place the newcomer. Returns the declared layout.
        pub fn focus_new(&mut self, conn: &mut impl FrescoConn, new_id: u32)
            -> io::Result<WmDeclareLayoutPayload>
        {
            let surfaces = conn.enumerate()?;
            if let Some(s) = surfaces.iter().find(|s| s.surface_id == new_id) {
                // Land the newcomer: resolve its owning uid → app-id via the
                // launch registry, and if config has a rule for that app-id use
                // its space; else the active space (the default flow).
                let ws = self
                    .registry
                    .resolve(s.owner_uid)
                    .and_then(|(_user, app)| self.assign_rules.get(app).copied())
                    .filter(|w| *w < self.spaces)
                    .unwrap_or(self.active);
                self.assignment.insert(new_id, ws);
                // With several monitors a new window opens on the monitor of
                // the window you're working in (the primary if none).
                let mons = self.monitors();
                if mons.len() > 1 && !self.home.contains_key(&new_id) {
                    let shown: Vec<WmSurfaceInfo> = surfaces
                        .iter()
                        .filter(|t| t.surface_id != new_id && shown_in_space(t, &self.assignment, self.active))
                        .cloned()
                        .collect();
                    let cur = resolve_focus(&shown, self.focus_intent);
                    let mut at = shown
                        .iter()
                        .find(|t| t.surface_id == cur)
                        .map_or(mons[0].identity, |t| self.monitor_of(t, &mons));
                    // Not behind a window full screen there (a slideshow's
                    // presenter view opens beside the show, not under it).
                    let taken = |m: u64| shown.iter().any(|t| t.full_screen_on == m);
                    if s.full_screen_on == 0 && taken(at) {
                        at = mons.iter().map(|m| m.identity).find(|&m| !taken(m)).unwrap_or(at);
                    }
                    self.home.insert(new_id, at);
                }
                // A new document opens focused — but only if it landed on the
                // space you're looking at (a rule may send it elsewhere).
                if s.role == WmRole::Document && ws == self.active {
                    self.focus_intent = Some(new_id);
                    self.focus_cause.set(fresco_protocol::focus_cause::PROGRAM);
                }
            }
            self.declare(conn, &surfaces)
        }

        /// Maximum time the WM input loop may sleep before re-checking
        /// dock-preview expiry or Game Mode sync when unlocked and focused.
        pub fn next_poll_timeout(
            &self,
            now: std::time::Instant,
            last_gm_sync: std::time::Instant,
        ) -> std::time::Duration {
            let mut timeout = std::time::Duration::from_secs(5);
            if let Some(until) = self.dock_preview_until.get() {
                let left = until
                    .saturating_duration_since(now)
                    .max(std::time::Duration::from_millis(5));
                timeout = timeout.min(left);
            }
            if self.is_seat_unlocked()
                && (self.declared_focus() != 0 || self.game_mode.status().active)
            {
                let gm_left = std::time::Duration::from_millis(250)
                    .saturating_sub(now.saturating_duration_since(last_gm_sync));
                timeout = timeout.min(gm_left.max(std::time::Duration::from_millis(5)));
            }
            timeout
        }

        /// Whether the active seat exists, is valid, and is unlocked (`portcullis_peer::seat`).
        ///
        /// Fails closed (`false`) if `active-session` is missing/empty/oversized/malformed,
        /// or if `session-locked` is unreadable/oversized/malformed or matches the active user.
        pub fn is_seat_unlocked(&self) -> bool {
            let path = self
                .seat_path
                .as_deref()
                .unwrap_or(portcullis_peer::seat::ACTIVE_SESSION);
            crate::is_seat_unlocked_at(path)
        }

        /// Resolve output_id (`WmOutput::output`, 0 when single/headless) for `surface`.
        pub fn output_id_of(&self, surface: &WmSurfaceInfo, mons: &[WmOutput]) -> u32 {
            if mons.is_empty() {
                return 0;
            }
            let mid = self.monitor_of(surface, mons);
            mons.iter().find(|m| m.identity == mid).map_or(0, |m| m.output)
        }

        /// Frame period in microseconds for `output_id` (default 16_667 us for 60 Hz).
        pub fn target_period_us_of(&self, output_id: u32, mons: &[WmOutput]) -> u64 {
            let refresh_mhz = mons
                .iter()
                .find(|m| m.output == output_id)
                .or_else(|| mons.first())
                .map(|m| m.refresh_mhz)
                .unwrap_or(0);
            if refresh_mhz == 0 {
                16_667
            } else {
                1_000_000_000 / u64::from(refresh_mhz)
            }
        }

        /// Build authoritative WM focus/fullscreen/eligibility context for Game Mode.
        pub fn build_focus_context(
            &self,
            conn: &mut impl FrescoConn,
            surfaces: &[WmSurfaceInfo],
            seat_unlocked: bool,
        ) -> super::game_mode::FocusContext {
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let mons = self.monitors();
            let layout = self.layout_active(&active);
            let focus = layout.focus;
            let active_surfaces: Vec<u32> = active.iter().map(|s| s.surface_id).collect();
            let Some(s) = active.iter().find(|s| s.surface_id == focus) else {
                return super::game_mode::FocusContext {
                    focused_surface_id: 0,
                    focused_uid: 0,
                    focused_app_id: String::new(),
                    focused_output_id: 0,
                    target_period_us: self.target_period_us_of(0, &mons),
                    true_fullscreen: false,
                    app_policy: super::game_mode::AppGameModePolicy::Auto,
                    consented_manifest_hint: false,
                    auto_detect_enabled: self.game_mode_auto_detect,
                    f6_or_high_cadence: false,
                    pad_claimed: false,
                    seat_unlocked,
                    active_surfaces,
                };
            };
            let app_id = self
                .registry
                .resolve(s.owner_uid)
                .map(|(_, a)| a.to_string())
                .unwrap_or_else(|| s.owner_app.clone());
            let output_id = self.output_id_of(s, &mons);
            let target_period_us = self.target_period_us_of(output_id, &mons);
            let true_fullscreen = super::game_mode::is_true_fullscreen(s, self.zoomed, &mons);
            let app_policy = self
                .game_mode_policy
                .get(&app_id)
                .copied()
                .unwrap_or_default();
            let consented_manifest_hint = self.game_mode_consented_hints.contains(&app_id);
            let pad_claimed = conn
                .pads()
                .map(|pads| pads.iter().any(|p| p.held_by == s.surface_id))
                .unwrap_or(false);
            let f6_or_high_cadence = if true_fullscreen && self.game_mode_auto_detect {
                conn.game_activity()
                    .map(|acts| super::game_mode::has_f6_or_high_cadence(s, &acts))
                    .unwrap_or(false)
            } else {
                false
            };
            super::game_mode::FocusContext {
                focused_surface_id: s.surface_id,
                focused_uid: s.owner_uid,
                focused_app_id: app_id,
                focused_output_id: output_id,
                target_period_us,
                true_fullscreen,
                app_policy,
                consented_manifest_hint,
                auto_detect_enabled: self.game_mode_auto_detect,
                f6_or_high_cadence,
                pad_claimed,
                seat_unlocked,
                active_surfaces,
            }
        }

        fn sync_hud_outputs(
            &mut self,
            conn: &mut impl FrescoConn,
            pill: super::game_mode::HudPillState,
            seat_unlocked: bool,
        ) -> io::Result<bool> {
            let pill_key = (pill.visible, pill.active, pill.text, pill.output_id);
            if Some(pill_key) != self.last_hud_pill_synced {
                self.last_hud_pill_synced = Some(pill_key);
                let _ = conn.sync_hud_pill(&pill);
            }
            let next_perf = if seat_unlocked {
                super::game_mode::build_perf_hud(
                    self.game_mode_hud,
                    self.game_mode.status(),
                    &self.telemetry_path,
                )
            } else {
                super::game_mode::PerfHudState::hidden()
            };
            if self.last_perf_hud_synced.as_ref() != Some(&next_perf) {
                self.last_perf_hud_synced = Some(next_perf.clone());
                let _ = conn.sync_perf_hud(&next_perf);
            }
            let next_out = self.game_mode.active_output_id();
            let next_pill_out = pill.visible.then_some(pill.output_id);
            let layout_changed = next_out != self.hud_output
                || next_pill_out != self.hud_pill_output
                || next_perf.visible != self.perf_hud.visible
                || (next_perf.visible && next_perf.output_id != self.perf_hud.output_id);
            self.hud_output = next_out;
            self.hud_pill_output = next_pill_out;
            self.perf_hud = next_perf;
            Ok(layout_changed)
        }

        fn apply_hud_output_after_game_mode(
            &mut self,
            conn: &mut impl FrescoConn,
            seat_unlocked: bool,
            now: std::time::Instant,
        ) -> io::Result<()> {
            let pill = if seat_unlocked {
                self.game_mode.hud_pill(now)
            } else {
                super::game_mode::HudPillState::hidden()
            };
            if self.sync_hud_outputs(conn, pill, seat_unlocked)? {
                let fresh = conn.enumerate()?;
                if fresh
                    .iter()
                    .any(|s| matches!(s.role, WmRole::Hud | WmRole::Notification))
                {
                    self.declare(conn, &fresh)?;
                }
            }
            Ok(())
        }

        /// Reconcile Game Mode Focus Lease, heartbeat, focus-loss debounce, and HUD target.
        pub fn sync_game_mode(
            &mut self,
            conn: &mut impl FrescoConn,
            now: std::time::Instant,
        ) -> io::Result<super::game_mode::GameModeStatus> {
            let seat_unlocked = self.is_seat_unlocked();
            if !seat_unlocked {
                self.game_mode.on_seat_locked();
                self.apply_hud_output_after_game_mode(conn, false, now)?;
                return Ok(self.game_mode.status());
            }
            let surfaces = conn.enumerate()?;
            let ctx = self.build_focus_context(conn, &surfaces, seat_unlocked);
            let status = self.game_mode.tick(&ctx, now);
            self.apply_hud_output_after_game_mode(conn, seat_unlocked, now)?;
            Ok(status)
        }

        /// Toggle Game Mode manually (`Super+G` / `forum-ctl game-mode`).
        pub fn toggle_game_mode(
            &mut self,
            conn: &mut impl FrescoConn,
            now: std::time::Instant,
        ) -> io::Result<super::game_mode::GameModeStatus> {
            let seat_unlocked = self.is_seat_unlocked();
            let status = if !seat_unlocked {
                self.game_mode.on_seat_locked();
                self.game_mode.status()
            } else {
                let surfaces = conn.enumerate()?;
                let ctx = self.build_focus_context(conn, &surfaces, seat_unlocked);
                self.game_mode.toggle_manual(&ctx, now)
            };
            self.apply_hud_output_after_game_mode(conn, seat_unlocked, now)?;
            Ok(status)
        }

        /// Explicitly force Game Mode on or off (`forum-ctl game-mode on|off`).
        pub fn set_game_mode(
            &mut self,
            conn: &mut impl FrescoConn,
            on: bool,
            now: std::time::Instant,
        ) -> io::Result<super::game_mode::GameModeStatus> {
            let seat_unlocked = self.is_seat_unlocked();
            let status = if !seat_unlocked {
                self.game_mode.on_seat_locked();
                self.game_mode.status()
            } else {
                let surfaces = conn.enumerate()?;
                let ctx = self.build_focus_context(conn, &surfaces, seat_unlocked);
                self.game_mode.set_manual(on, &ctx, now)
            };
            self.apply_hud_output_after_game_mode(conn, seat_unlocked, now)?;
            Ok(status)
        }

        /// The switcher (forum.md §2.3): cycle keyboard focus to the next
        /// document. Re-declares the layout so render-gating follows — the
        /// newly-focused document composites, the prior one drops behind and
        /// gates. No-op (returns `None`) with fewer than two documents.
        pub fn cycle_focus(&mut self, conn: &mut impl FrescoConn)
            -> io::Result<Option<u32>>
        {
            let surfaces = conn.enumerate()?;
            let hidden_hud = self.hidden_hud_pill_id();
            let active: Vec<WmSurfaceInfo> = surfaces
                .iter()
                .filter(|s| shown_in_space(s, &self.assignment, self.active))
                .filter(|s| Some(s.surface_id) != hidden_hud)
                .cloned()
                .collect();
            let mut docs: Vec<u32> = active
                .iter()
                .filter(|s| s.role == WmRole::Document)
                .map(|s| s.surface_id)
                .collect();
            docs.sort_unstable();
            let current = self.layout_active(&active).focus;
            match next_document(&docs, current) {
                Some(next) if next != current => {
                    self.focus_intent = Some(next);
                    self.focus_cause.set(fresco_protocol::focus_cause::KEYBOARD);
                    let layout = self.declare(conn, &surfaces)?;
                    Ok(Some(layout.focus))
                }
                _ => Ok(None),
            }
        }
    }

    /// The document focused after `current` in a forward cycle through `docs`
    /// (ascending surface_id). Wraps around; `None` if there are no documents;
    /// starts at the first if `current` isn't itself a document.
    pub fn next_document(docs: &[u32], current: u32) -> Option<u32> {
        if docs.is_empty() {
            return None;
        }
        match docs.iter().position(|&d| d == current) {
            Some(i) => Some(docs[(i + 1) % docs.len()]),
            None => Some(docs[0]),
        }
    }

    #[cfg(test)]
    mod poll_timeout_tests {
        use super::*;

        #[test]
        fn next_poll_timeout_backs_off_when_locked_or_unfocused() {
            let dir = std::env::temp_dir().join(format!("forum-wm-poll-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let seat = dir.join("active-session");
            let seat_s = seat.to_str().unwrap();

            let screen = Screen {
                rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 },
                bar_h: 24,
                dock_h: 48,
                scale_milli: 1000,
            };
            let mut wm = Wm::new(screen);
            wm.seat_path = Some(seat_s.to_string());
            let now = std::time::Instant::now();

            assert_eq!(wm.next_poll_timeout(now, now), std::time::Duration::from_secs(5));

            portcullis_peer::seat::set_active_at(seat_s, "alice").unwrap();
            assert_eq!(wm.next_poll_timeout(now, now), std::time::Duration::from_secs(5));

            wm.declared_focus.set(42);
            assert_eq!(wm.next_poll_timeout(now, now), std::time::Duration::from_millis(250));

            portcullis_peer::seat::set_locked_at(
                &portcullis_peer::seat::locked_path(seat_s),
                Some("alice"),
            )
            .unwrap();
            assert_eq!(wm.next_poll_timeout(now, now), std::time::Duration::from_secs(5));

            wm.dock_preview_until.set(Some(now + std::time::Duration::from_millis(80)));
            assert_eq!(wm.next_poll_timeout(now, now), std::time::Duration::from_millis(80));

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// The forum-ctl side: the WM core answering chrome apps' intents
/// (`docs/spec/forum.md` §3-4). The chrome apps (dock/bar/shelf/overview) hold no
/// window-management cap; they ask the core, which holds it, to act on their behalf.
pub mod control {
    use super::daemon::{FrescoConn, Wm};
    use forum_ctl::{Intent, Reply};

    /// Carry out one chrome intent against Fresco. The core is the authority: a
    /// read intent (`ListSurfaces`) answers from the Fresco enumerate; an action
    /// intent (`Focus`) updates the focus and re-declares the layout. Errors talking
    /// to Fresco become `Reply::Err` rather than tearing down the control session.
    pub fn handle_intent(wm: &mut Wm, conn: &mut impl FrescoConn, intent: Intent) -> Reply {
        match intent {
            Intent::ListSurfaces => match conn.enumerate() {
                Ok(surfaces) => {
                    // Report the focus the WM actually resolves for this surface set
                    // (a dialog grabs it; else the intent; else the topmost
                    // document) — not the raw intent, which is None until a focus.
                    let focus = super::arrange(&wm.screen, &surfaces, wm.focus_intent).focus;
                    Reply::Surfaces { surfaces, focus }
                }
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::Focus { surface_id } => {
                wm.focus(surface_id);
                match wm.reconcile(conn) {
                    Ok(layout) => {
                        // Report what actually got focus (a dialog can override the
                        // request), so the chrome's highlight matches the screen.
                        if layout.focus == surface_id { Reply::Ack }
                        else { Reply::Surfaces { surfaces: Vec::new(), focus: layout.focus } }
                    }
                    Err(e) => Reply::Err { message: e.to_string() },
                }
            }
            Intent::ListDisplayModes => match conn.display_modes() {
                Ok(r) => Reply::DisplayModes { modes: r.modes, current: r.current },
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::ListOutputs => match conn.outputs() {
                Ok(outputs) => Reply::Outputs { outputs },
                Err(e) => Reply::Err { message: e.to_string() },
            },
            // frescod checks the geometry and moves the monitor at its next
            // frame; the WM re-lays out on the EV_DISPLAY_CHANGED that follows.
            Intent::PlaceOutput { output, side, of } => match wm.place_output(conn, output, side, of) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::MirrorOutput { output, of } => match wm.mirror(conn, output, of) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::SetOutputUiSize { output, ui_size_milli } => match wm.set_ui_size(conn, output, ui_size_milli) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::SetAppearance { dark } => {
                let scheme = if dark { fresco_protocol::APPEARANCE_DARK } else { fresco_protocol::APPEARANCE_LIGHT };
                let r = conn.appearance().and_then(|a| conn.set_appearance(fresco_protocol::AppearancePayload { scheme, ..a }));
                match r {
                    Ok(()) => Reply::Ack,
                    Err(e) => Reply::Err { message: e.to_string() },
                }
            }
            Intent::GetAppearance => match conn.appearance() {
                Ok(a) => Reply::Appearance {
                    dark: a.scheme == fresco_protocol::APPEARANCE_DARK,
                    text_size_milli: if a.text_size_milli == 0 { 1000 } else { a.text_size_milli },
                },
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::SetTextSize { text_size_milli } => match wm.set_text_size(conn, text_size_milli) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::GetDockSize => Reply::DockSize { pct: wm.dock_size_pct() },
            Intent::SetDockSize { pct } => match wm.set_dock_size_pct(pct) {
                Ok(()) => {
                    if wm.dock_mode() == forum_ctl::DockMode::AutoHide && wm.dock_overlay().is_some() {
                        let _ = wm.reconcile(conn);
                    }
                    Reply::Ack
                }
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::GetDockMode => Reply::DockMode { mode: wm.dock_mode() },
            Intent::SetDockMode { mode } => match wm.set_dock_mode(conn, mode) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::DockOverlay { surface_id, w_pt, h_pt, margin_pt } => {
                match wm.set_dock_overlay(conn, surface_id, w_pt, h_pt, margin_pt) {
                    Ok(()) => Reply::Ack,
                    Err(e) => Reply::Err { message: e.to_string() },
                }
            }
            Intent::DockReveal { show } => match wm.set_dock_reveal(conn, show) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::ToggleZoom => match wm.toggle_zoom(conn) {
                Ok(_) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::SetSpanGroup { outputs, gap, gap_mm } => match wm.set_span_group(conn, &outputs, gap, gap_mm) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::ListSpanGroups => {
                let (groups, spanning) = wm.span_groups();
                Reply::SpanGroups { groups, spanning, no_span: wm.displays.no_span.iter().cloned().collect() }
            }
            Intent::ReserveTop { pt } => match wm.set_bar_reserve(conn, pt) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::ReserveBottom { pt } => match wm.set_dock_reserve(conn, pt) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::PipCorner { corner } => match wm.set_pip_corner(conn, corner) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::SetAppSpans { app, spans } => match wm.set_app_spans(conn, &app, spans) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::MoveToNextMonitor => match wm.move_focused_to_next_monitor(conn) {
                Ok(Some(_)) => Reply::Ack,
                Ok(None) => Reply::Err { message: "nothing to move, or only one monitor".into() },
                Err(e) => Reply::Err { message: e.to_string() },
            },
            // The controller menu (fresco-capabilities.md §4): which app
            // holds each pad, by its window's owner.
            Intent::ListPads => match (conn.pads(), conn.enumerate()) {
                (Ok(pads), Ok(surfaces)) => Reply::Pads {
                    pads: pads
                        .into_iter()
                        .map(|pad| {
                            let held_by_app = match pad.held_by {
                                0 => String::new(),
                                w => surfaces.iter().find(|s| s.surface_id == w).map_or_else(|| format!("window {w}"), |s| s.owner_app.clone()),
                            };
                            forum_ctl::PadInfo { pad, held_by_app }
                        })
                        .collect(),
                },
                (Err(e), _) | (_, Err(e)) => Reply::Err { message: e.to_string() },
            },
            Intent::TakeBackPad { device_id } => match conn.pad_release(device_id) {
                Ok(()) => Reply::Ack,
                Err(e) => Reply::Err { message: e.to_string() },
            },
            // Status items (forum-status-items.md): the bar lists them and
            // reports the user's picks, which go to the app.
            Intent::ListStatusItems => Reply::StatusItems { items: crate::status::list() },
            Intent::StatusPick { app_id, index } => match crate::status::pick(&app_id, index) {
                Ok(()) => Reply::Ack,
                Err(message) => Reply::Err { message },
            },
            Intent::StatusSlide { app_id, index, value } => match crate::status::slide(&app_id, index, value) {
                Ok(()) => Reply::Ack,
                Err(message) => Reply::Err { message },
            },
            Intent::StatusInput { app_id, id, value } => match crate::status::input(&app_id, id, value) {
                Ok(()) => Reply::Ack,
                Err(message) => Reply::Err { message },
            },
            Intent::StatusOpenPanel { app_id, token } => match crate::status::open_panel(&app_id, token) {
                Ok(()) => Reply::Ack,
                Err(message) => Reply::Err { message },
            },
            Intent::GetAppMenu => match conn.enumerate() {
                Ok(surfaces) => {
                    let focus = super::arrange(&wm.screen, &surfaces, wm.focus_intent).focus;
                    let menu = surfaces.iter().find(|s| s.surface_id == focus).and_then(|s| {
                        crate::status::app_menu_for(&s.owner_app).or_else(|| {
                            let reg_path = std::env::var("FORUM_STATUS_APP_REGISTRY")
                                .unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
                            let reg = portcullis_peer::AppRegistry::load(&reg_path).unwrap_or_default();
                            reg.resolve(s.owner_uid).and_then(|(_, id)| crate::status::app_menu_for(id))
                        })
                    });
                    Reply::AppMenu { menu }
                }
                Err(e) => Reply::Err { message: e.to_string() },
            },
            Intent::PickAppMenu { app_id, menu, index } => match crate::status::pick_app_menu(&app_id, menu, index) {
                Ok(()) => Reply::Ack,
                Err(message) => Reply::Err { message },
            },
            // Answered late, by the server loop (`apps_key`): it parks the
            // connection instead of calling here.
            Intent::WaitAppsKey => Reply::Err { message: "WaitAppsKey is answered by the forum-ctl server".into() },
            // frescod validates the mode against the monitor's list; the WM
            // re-lays out when frescod's EV_DISPLAY_CHANGED arrives, not here,
            // so a refused or failed switch leaves the layout alone.
            Intent::SetDisplayMode { width, height, refresh_mhz } =>
                match conn.set_display_mode(width, height, refresh_mhz) {
                    Ok(()) => Reply::Ack,
                    Err(e) => Reply::Err { message: e.to_string() },
                },
            Intent::GameMode { action } => {
                use forum_ctl::GameModeCommand;
                let now = std::time::Instant::now();
                let res = match action {
                    GameModeCommand::Toggle => wm.toggle_game_mode(conn, now),
                    GameModeCommand::On => wm.set_game_mode(conn, true, now),
                    GameModeCommand::Off => wm.set_game_mode(conn, false, now),
                    GameModeCommand::Status => Ok(wm.game_mode.status()),
                };
                match res {
                    Ok(st) => Reply::GameMode {
                        active: st.active,
                        manual: st.manual,
                        surface_id: st.surface_id,
                        output_id: st.output_id,
                    },
                    Err(e) => Reply::Err { message: e.to_string() },
                }
            }
        }
    }
}

const MAX_SEAT_FILE_BYTES: usize = 256;

fn read_seat_file_bounded(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take((MAX_SEAT_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SEAT_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "seat state file exceeds MAX_SEAT_FILE_BYTES",
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 seat file"))
}

fn valid_seat_owner_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_single_owner_line(raw: &str) -> Option<&str> {
    let s = raw.strip_suffix('\n').unwrap_or(raw);
    let s = s.strip_suffix('\r').unwrap_or(s);
    valid_seat_owner_token(s).then_some(s)
}

/// Fail-closed seat lock check matching `moderamen::seat`:
/// - Missing, empty, oversized, unreadable, or malformed `active-session` -> `false`.
/// - Missing or empty `session-locked`, or a valid single-token lock for another user -> `true`.
/// - Unreadable, oversized, or malformed `session-locked`, or matching `active-user` -> `false`.
pub fn is_seat_unlocked_at(active_path: &str) -> bool {
    let Ok(Some(active_raw)) = read_seat_file_bounded(std::path::Path::new(active_path)) else {
        return false;
    };
    let Some(active_user) = parse_single_owner_line(&active_raw) else {
        return false;
    };
    let locked = portcullis_peer::seat::locked_path(active_path);
    match read_seat_file_bounded(&locked) {
        Ok(None) => true,
        Ok(Some(lock_raw)) => {
            if matches!(lock_raw.as_str(), "" | "\n" | "\r\n") {
                return true;
            }
            match parse_single_owner_line(&lock_raw) {
                Some(locked_user) => locked_user != active_user,
                None => false,
            }
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Screen {
        Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 24, dock_h: 48, scale_milli: 1000 }
    }
    /// The bar and dock are reserved in points (resolution-independence.md
    /// §7.2): at 1.5 the bar's 38 pt are 57 px, and windows start below
    /// them, so the bar is not cut off and its panels' anchors lie inside
    /// its window.
    #[test]
    fn the_bar_and_dock_are_reserved_at_the_monitors_scale() {
        let s = Screen { rect: WmRect { x: 0, y: 0, w: 3840, h: 2160 }, bar_h: 38, dock_h: 48, scale_milli: 1500 };
        assert_eq!(rect_for(&s, WmRole::Chrome), WmRect { x: 0, y: 0, w: 3840, h: 57 });
        assert_eq!(s.work_area(), WmRect { x: 0, y: 57, w: 3840, h: 2160 - 57 - 72 });
        assert_eq!(rect_for(&s, WmRole::Dialog).w, 720, "a dialog's 480 pt");
        let s1 = Screen { scale_milli: 1250, ..s };
        assert_eq!(s1.px(38), 48, "rounded up: 47.5 px reserves 48");
        let pip = pip_rect(WmRect { x: 0, y: 0, w: 400, h: 300 }, (16, 9), forum_ctl::Corner::TopLeft, 2000);
        assert_eq!((pip.x, pip.y, pip.w, pip.h), (32, 32, 320, 180), "the smallest PiP and its margin in points");
    }

    /// Minimum sizes (resolution-independence.md §6.3): split columns give
    /// each document at least its minimum and stack them when the minimums
    /// don't fit; a dialog grows about its centre, a panel leftwards, a
    /// snapped document too wide for its half takes the work area; nothing
    /// leaves the work area.
    #[test]
    fn windows_get_their_minimum_size_where_the_screen_allows() {
        let sc = screen();
        let wa = sc.work_area();
        let with_min = |id, role, min: (u32, u32)| WmSurfaceInfo { min_size: min, ..surf(id, role) };
        // Three documents, one needing more than a third: it gets its minimum.
        let docs = [with_min(1, WmRole::Document, (0, 0)), with_min(2, WmRole::Document, (wa.w as u32 / 2, 0)), with_min(3, WmRole::Document, (0, 0))];
        let l = arrange_for(&sc, &docs, Some(1), true);
        let rect = |l: &WmDeclareLayoutPayload, id| l.slots.iter().find(|s| s.surface_id == id).unwrap().rect;
        assert_eq!(rect(&l, 2).w, wa.w / 2);
        assert_eq!(rect(&l, 1).w + rect(&l, 2).w + rect(&l, 3).w, wa.w, "the columns fill the work area");
        assert_eq!(rect(&l, 1).x + rect(&l, 1).w, rect(&l, 2).x, "and meet");
        // Minimums wider than the screen together: stacked, each the work area.
        let wide = [with_min(1, WmRole::Document, (wa.w as u32 * 2 / 3, 0)), with_min(2, WmRole::Document, (wa.w as u32 * 2 / 3, 0))];
        let l = arrange_for(&sc, &wide, Some(1), true);
        assert_eq!((rect(&l, 1), rect(&l, 2)), (wa, wa));
        // A dialog and a panel grow, inside the work area.
        let others = [with_min(4, WmRole::Dialog, (900, wa.h as u32)), with_min(5, WmRole::Panel, (wa.w as u32 / 2, 0))];
        let mut l = arrange_for(&sc, &others, None, false);
        fit_min_sizes(&mut l, &sc, &others);
        let d = rect(&l, 4);
        assert_eq!((d.w, d.h), (900.max(sc.px(480)), wa.h), "as tall as the work area");
        assert_eq!(d.x + d.w / 2, wa.x + wa.w / 2, "centred");
        let p = rect(&l, 5);
        assert_eq!((p.w, p.x + p.w), (wa.w / 2, wa.x + wa.w), "a panel keeps its right edge");
        // A snapped document too wide for its half.
        let snapped: std::collections::HashMap<u32, Snap> = [(1, Snap::Left)].into();
        let one = [with_min(1, WmRole::Document, (wa.w as u32 * 3 / 4, 0))];
        let mut l = arrange_snapped(&sc, &one, Some(1), &snapped);
        fit_min_sizes(&mut l, &sc, &one);
        assert_eq!(rect(&l, 1), wa);
    }

    /// A dialog taller than the work area grows down over the dock (it is
    /// layered above it) to the screen's foot, never over the bar; one
    /// taller than that is cut to it.
    #[test]
    fn a_dialog_too_tall_for_the_work_area_grows_over_the_dock() {
        // UI size 2 on 1080p: bar 38 pt, dock 64 pt; a sheet 840 x 460 pt.
        let sc = Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 38, dock_h: 64, scale_milli: 2000 };
        let wa = sc.work_area();
        let sheet = [WmSurfaceInfo { min_size: (840, 460), ..surf(4, WmRole::Dialog) }];
        let mut l = arrange_for(&sc, &sheet, None, false);
        fit_min_sizes(&mut l, &sc, &sheet);
        let d = l.slots[0].rect;
        assert!(920 > wa.h, "it doesn't fit the work area ({} px)", wa.h);
        assert_eq!((d.w, d.h), (1680, 920), "its whole minimum");
        assert!(d.y >= wa.y && d.y + d.h <= 1080, "below the bar, on screen: {d:?}");
        let tall = [WmSurfaceInfo { min_size: (840, 2000), ..surf(4, WmRole::Dialog) }];
        let mut l = arrange_for(&sc, &tall, None, false);
        fit_min_sizes(&mut l, &sc, &tall);
        assert_eq!(l.slots[0].rect, WmRect { x: 120, y: wa.y, w: 1680, h: 1080 - wa.y });
    }

    /// The dock's Applications view (forum.md §6.1) is a dialog whose
    /// minimum is the whole screen: it gets exactly the work area (the bar
    /// and the dock's strip stay visible) and the focus, over a document.
    #[test]
    fn the_applications_view_fills_the_work_area_and_takes_focus() {
        let sc = screen();
        let apps = WmSurfaceInfo { min_size: (1920, 1080), ..surf(7, WmRole::Dialog) };
        let all = [surf(1, WmRole::Background), surf(2, WmRole::Document), apps];
        let mut l = arrange_for(&sc, &all, Some(2), false);
        fit_min_sizes(&mut l, &sc, &all);
        let slot = l.slots.iter().find(|s| s.surface_id == 7).unwrap();
        assert_eq!(slot.rect, sc.work_area());
        assert!(l.slots.iter().all(|s| s.surface_id == 7 || s.layer > slot.layer), "above everything else");
        assert_eq!(l.focus, 7);
    }

    fn surf(id: u32, role: WmRole) -> WmSurfaceInfo {
        WmSurfaceInfo { surface_id: id, owner_app: format!("org.atrium.app{id}"), owner_uid: 0, role, rect: WmRect { x: 0, y: 0, w: 0, h: 0 }, min_size: (0, 0), full_screen_on: 0 }
    }

    #[test]
    fn click_focuses_an_app_surface_but_not_chrome_or_the_focused_one() {
        use super::daemon::resolve_click_focus;
        let surfaces = [
            surf(1, WmRole::Document),
            surf(2, WmRole::Document),
            surf(9, WmRole::Chrome),     // the bar/dock — never a focus target
        ];
        // Clicking the unfocused document moves focus there.
        assert_eq!(resolve_click_focus(&surfaces, 2, Some(1)), Some(2));
        // Clicking chrome is a no-op (focus stays on the document).
        assert_eq!(resolve_click_focus(&surfaces, 9, Some(1)), None);
        // Clicking the already-focused surface is a no-op (no redundant push).
        assert_eq!(resolve_click_focus(&surfaces, 1, Some(1)), None);
        // Clicking an unknown surface id is a no-op.
        assert_eq!(resolve_click_focus(&surfaces, 99, Some(1)), None);
    }

    #[test]
    fn a_document_fills_the_work_area_and_is_focused() {
        let l = arrange(&screen(), &[surf(1, WmRole::Document)], None);
        assert_eq!(l.focus, 1);
        let s = &l.slots[0];
        assert_eq!(s.rect, screen().work_area());
        assert_eq!(s.rect.y, 24); // below the bar
    }

    /// frescod's trusted strip (F4d) holds the top rows: main.rs starts the
    /// screen below it, and nothing the WM places reaches into it.
    #[test]
    fn nothing_is_placed_in_frescods_reserved_strip() {
        let s = Screen { rect: WmRect { x: 0, y: 24, w: 1920, h: 1056 }, bar_h: 24, dock_h: 48, scale_milli: 1000 };
        for role in [WmRole::Background, WmRole::Document, WmRole::Panel, WmRole::Dialog, WmRole::Chrome] {
            let r = rect_for(&s, role);
            assert!(r.y >= 24 && r.y + r.h <= 1080, "{role:?} at {r:?}");
        }
        assert_eq!(rect_for(&s, WmRole::Chrome).y, 24, "the bar sits just below the strip");
        assert_eq!(rect_for(&s, WmRole::Document), WmRect { x: 0, y: 48, w: 1920, h: 1080 - 48 - 48 });
    }

    #[test]
    fn a_dialog_grabs_focus_and_sits_on_top() {
        let l = arrange(&screen(), &[surf(1, WmRole::Document), surf(2, WmRole::Dialog)], None);
        assert_eq!(l.focus, 2, "dialog grabs focus");
        // the dialog slot is the lowest layer (topmost).
        let dialog = l.slots.iter().find(|s| s.surface_id == 2).unwrap();
        let doc = l.slots.iter().find(|s| s.surface_id == 1).unwrap();
        assert!(dialog.layer < doc.layer, "dialog over document");
    }

    #[test]
    fn a_fully_covered_surface_is_marked_non_rendering() {
        // a full-screen document under a full-screen document → the back one gates.
        let mut l = arrange(&screen(), &[surf(1, WmRole::Document)], None);
        // add a second full-area document on top (same work-area rect, lower layer
        // by declaration order won't differ — force a covering slot manually):
        l.slots.push(WmSlot { surface_id: 2, rect: screen().rect, layer: -1 }); // covers all, topmost
        let r = rendering_decisions(&l);
        let back = r.iter().find(|x| x.surface_id == 1).unwrap();
        assert!(!back.rendering, "fully occluded → non-rendering → power-gate");
        let front = r.iter().find(|x| x.surface_id == 2).unwrap();
        assert!(front.rendering, "the top surface renders");
    }

    #[test]
    fn a_partially_covered_surface_keeps_rendering() {
        let layout = WmDeclareLayoutPayload {
            slots: vec![
                WmSlot { surface_id: 1, rect: WmRect { x: 0, y: 0, w: 1000, h: 1080 }, layer: 4 }, // back
                WmSlot { surface_id: 2, rect: WmRect { x: 0, y: 0, w: 500, h: 1080 }, layer: 0 },   // covers left half
            ],
            focus: 1,
            focus_cause: 0,
        };
        let r = rendering_decisions(&layout);
        assert!(r.iter().find(|x| x.surface_id == 1).unwrap().rendering, "partial occlusion still renders (Fresco clips)");
    }

    #[test]
    fn focused_document_renders_and_gates_its_peers() {
        // The F1 default: two documents share the work area; only the focused one
        // is on top + rendering, the other is fully occluded → render-gated.
        let surfaces = [surf(1, WmRole::Document), surf(2, WmRole::Document)];
        let l = arrange(&screen(), &surfaces, Some(2));
        assert_eq!(l.focus, 2);
        let d1 = l.slots.iter().find(|s| s.surface_id == 1).unwrap();
        let d2 = l.slots.iter().find(|s| s.surface_id == 2).unwrap();
        assert!(d2.layer < d1.layer, "focused document sits on top of its peers");
        let r = rendering_decisions(&l);
        assert!(r.iter().find(|x| x.surface_id == 2).unwrap().rendering, "focused document renders");
        assert!(!r.iter().find(|x| x.surface_id == 1).unwrap().rendering, "occluded peer is render-gated");
    }

    #[test]
    fn switching_focus_flips_which_document_is_gated() {
        let surfaces = [surf(1, WmRole::Document), surf(2, WmRole::Document)];
        for (focus, gated) in [(1u32, 2u32), (2, 1)] {
            let r = rendering_decisions(&arrange(&screen(), &surfaces, Some(focus)));
            assert!(r.iter().find(|x| x.surface_id == focus).unwrap().rendering, "focus={focus} renders");
            assert!(!r.iter().find(|x| x.surface_id == gated).unwrap().rendering, "focus={focus}: {gated} gated");
        }
    }

    #[test]
    fn next_document_cycles_and_wraps() {
        use super::daemon::next_document;
        let docs = [1u32, 2, 3];
        assert_eq!(next_document(&docs, 1), Some(2));
        assert_eq!(next_document(&docs, 2), Some(3));
        assert_eq!(next_document(&docs, 3), Some(1)); // wrap
        assert_eq!(next_document(&docs, 9), Some(1)); // current not a document → first
        assert_eq!(next_document(&[], 1), None);      // nothing to cycle
        assert_eq!(next_document(&[5], 5), Some(5));   // single doc → itself (caller no-ops)
    }

    #[test]
    fn spaces_partition_apps_but_chrome_is_global() {
        use super::daemon::shown_in_space;
        use std::collections::HashMap;
        let mut a = HashMap::new();
        a.insert(1u32, 0usize); // doc 1 on space 0
        a.insert(2u32, 1usize); // doc 2 on space 1
        let (doc1, doc2, bar) = (surf(1, WmRole::Document), surf(2, WmRole::Document), surf(9, WmRole::Chrome));
        // active = 0: doc1 shown, doc2 hidden, chrome global.
        assert!(shown_in_space(&doc1, &a, 0));
        assert!(!shown_in_space(&doc2, &a, 0));
        assert!(shown_in_space(&bar, &a, 0));
        // active = 1: doc2 shown, doc1 hidden, chrome still global.
        assert!(!shown_in_space(&doc1, &a, 1));
        assert!(shown_in_space(&doc2, &a, 1));
        assert!(shown_in_space(&bar, &a, 1));
        // an unassigned app surface defaults to the active space (visible).
        assert!(shown_in_space(&surf(5, WmRole::Document), &a, 0));
    }

    #[test]
    fn a_panel_docks_beside_the_document_so_both_render() {
        // A panel gets the right-quarter dock (not the full work area), so it
        // doesn't cover the document — both stay visible + rendering.
        let surfaces = [surf(1, WmRole::Document), surf(2, WmRole::Panel)];
        let l = arrange(&screen(), &surfaces, Some(1));
        let wa = screen().work_area();
        let panel = l.slots.iter().find(|s| s.surface_id == 2).unwrap();
        assert!(panel.rect.w < wa.w, "panel is narrower than the work area");
        assert_eq!(panel.rect.x + panel.rect.w, wa.x + wa.w, "panel docked at the right edge");
        let r = rendering_decisions(&l);
        assert!(r.iter().find(|x| x.surface_id == 1).unwrap().rendering, "document still visible beside the panel");
        assert!(r.iter().find(|x| x.surface_id == 2).unwrap().rendering, "panel renders");
    }

    #[test]
    fn split_tiles_documents_side_by_side_all_rendering() {
        // The split intent: two documents become two columns of the work area,
        // both visible (nothing gated) — vs the stacked default.
        let surfaces = [surf(1, WmRole::Document), surf(2, WmRole::Document)];
        let l = arrange_for(&screen(), &surfaces, Some(1), true);
        let wa = screen().work_area();
        let d1 = l.slots.iter().find(|s| s.surface_id == 1).unwrap();
        let d2 = l.slots.iter().find(|s| s.surface_id == 2).unwrap();
        assert_eq!(d1.rect.x, wa.x);
        assert_eq!(d2.rect.x, wa.x + wa.w / 2);
        assert_eq!(d1.rect.x + d1.rect.w, d2.rect.x, "columns abut — no overlap");
        assert_eq!(d1.layer, d2.layer, "tiled docs share a layer (no occlusion)");
        let r = rendering_decisions(&l);
        assert!(r.iter().all(|x| x.rendering), "every tiled document renders");
    }

    // ── the daemon reconcile loop ────────────────────────────────────────────

    use crate::daemon::{FrescoConn, Side, Wm};
    use std::io;

    /// A recorder standing in for the live frescod connection.
    #[derive(Default)]
    struct MockConn {
        surfaces: Vec<WmSurfaceInfo>,
        declared: Option<WmDeclareLayoutPayload>,
        rendering: Vec<WmSetRenderingPayload>,
        modes: Vec<fresco_protocol::WmDisplayMode>,
        mode_set: Option<(u32, u32, u32)>,
        outputs: Vec<fresco_protocol::WmOutput>,
        arranged: Option<Vec<fresco_protocol::WmOutputPlacement>>,
        scaled: Vec<(u64, u32)>,
        mirrored: Vec<(u64, u64)>,
        appearance: Option<fresco_protocol::AppearancePayload>,
        spans: Vec<fresco_protocol::WmSpanGroupPayload>,
        pads: Vec<fresco_protocol::WmPad>,
        released: Vec<u32>,
        embeds: Vec<[u32; 2]>,
        activities: Vec<fresco_protocol::WmWindowActivity>,
        hud_pills: Vec<crate::game_mode::HudPillState>,
        perf_huds: Vec<crate::game_mode::PerfHudState>,
        spawn_hud_on_sync: Option<WmSurfaceInfo>,
        declare_log: Option<std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>>,
    }
    impl FrescoConn for MockConn {
        fn sync_hud_pill(&mut self, pill: &crate::game_mode::HudPillState) -> io::Result<()> {
            self.hud_pills.push(*pill);
            if pill.visible {
                if let Some(hud_surf) = self.spawn_hud_on_sync.take() {
                    if !self.surfaces.iter().any(|s| s.surface_id == hud_surf.surface_id) {
                        self.surfaces.push(hud_surf);
                    }
                }
            }
            Ok(())
        }
        fn sync_perf_hud(&mut self, hud: &crate::game_mode::PerfHudState) -> io::Result<()> {
            self.perf_huds.push(hud.clone());
            Ok(())
        }
        fn game_activity(&mut self) -> io::Result<Vec<fresco_protocol::WmWindowActivity>> {
            Ok(self.activities.clone())
        }
        fn embed_parent(&mut self, child: u32) -> io::Result<Option<u32>> {
            Ok(self.embeds.iter().find(|e| e[0] == child).map(|e| e[1]))
        }
        fn pads(&mut self) -> io::Result<Vec<fresco_protocol::WmPad>> {
            Ok(self.pads.clone())
        }
        fn pad_release(&mut self, device_id: u32) -> io::Result<()> {
            self.released.push(device_id);
            for p in &mut self.pads {
                if device_id == 0 || p.device_id == device_id {
                    p.held_by = 0;
                }
            }
            Ok(())
        }
        fn span_group(&mut self, p: fresco_protocol::WmSpanGroupPayload) -> io::Result<fresco_protocol::WmRect> {
            let rects: Vec<fresco_protocol::WmRect> =
                p.members.iter().filter_map(|id| self.outputs.iter().find(|o| o.identity == *id)).map(|o| o.rect).collect();
            let r = if rects.is_empty() {
                fresco_protocol::WmRect { x: 0, y: 0, w: 0, h: 0 }
            } else {
                let x0 = rects.iter().map(|r| r.x).min().unwrap();
                let y0 = rects.iter().map(|r| r.y).min().unwrap();
                let x1 = rects.iter().map(|r| r.x + r.w).max().unwrap() + p.gaps_x.iter().sum::<u32>() as i32;
                let y1 = rects.iter().map(|r| r.y + r.h).max().unwrap() + p.gaps_y.iter().sum::<u32>() as i32;
                fresco_protocol::WmRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
            };
            self.spans.push(p);
            Ok(r)
        }
        fn set_appearance(&mut self, a: fresco_protocol::AppearancePayload) -> io::Result<()> {
            self.appearance = Some(a);
            Ok(())
        }
        fn appearance(&mut self) -> io::Result<fresco_protocol::AppearancePayload> {
            Ok(self.appearance.unwrap_or_default())
        }
        fn enumerate(&mut self) -> io::Result<Vec<WmSurfaceInfo>> {
            Ok(self.surfaces.clone())
        }
        fn declare_layout(&mut self, layout: &WmDeclareLayoutPayload) -> io::Result<()> {
            if let Some(log) = &self.declare_log {
                log.lock().unwrap().push("declare_layout");
            }
            self.declared = Some(layout.clone());
            Ok(())
        }
        fn set_rendering(&mut self, decisions: &[WmSetRenderingPayload]) -> io::Result<()> {
            self.rendering = decisions.to_vec();
            Ok(())
        }
        fn display_modes(&mut self) -> io::Result<fresco_protocol::WmDisplayModesReply> {
            Ok(fresco_protocol::WmDisplayModesReply { modes: self.modes.clone(), current: 0 })
        }
        fn set_display_mode(&mut self, w: u32, h: u32, r: u32) -> io::Result<()> {
            if !self.modes.iter().any(|m| m.width == w && m.height == h) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "no such mode"));
            }
            self.mode_set = Some((w, h, r));
            Ok(())
        }
        fn outputs(&mut self) -> io::Result<Vec<fresco_protocol::WmOutput>> {
            Ok(self.outputs.clone())
        }
        fn arrange_outputs(&mut self, p: Vec<fresco_protocol::WmOutputPlacement>) -> io::Result<()> {
            self.arranged = Some(p);
            Ok(())
        }
        fn set_output_ui_size(&mut self, identity: u64, ui_size_milli: u32) -> io::Result<()> {
            self.scaled.push((identity, ui_size_milli));
            Ok(())
        }
        fn mirror_output(&mut self, identity: u64, of: u64) -> io::Result<()> {
            self.mirrored.push((identity, of));
            Ok(())
        }
    }

    #[test]
    fn display_mode_intents_reach_fresco_and_a_new_screen_relays_out() {
        use fresco_protocol::WmDisplayMode;
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document)],
            modes: vec![
                WmDisplayMode { width: 1920, height: 1080, refresh_mhz: 60000, preferred: true },
                WmDisplayMode { width: 1280, height: 720, refresh_mhz: 60000, preferred: false },
            ],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        match handle_intent(&mut wm, &mut conn, Intent::ListDisplayModes) {
            Reply::DisplayModes { modes, current } => { assert_eq!(modes.len(), 2); assert_eq!(current, 0); }
            r => panic!("{r:?}"),
        }
        let r = handle_intent(&mut wm, &mut conn, Intent::SetDisplayMode { width: 1280, height: 720, refresh_mhz: 0 });
        assert_eq!(r, Reply::Ack);
        assert_eq!(conn.mode_set, Some((1280, 720, 0)));
        assert!(conn.declared.is_none(), "the WM waits for frescod's event before re-laying out");
        let r = handle_intent(&mut wm, &mut conn, Intent::SetDisplayMode { width: 800, height: 600, refresh_mhz: 0 });
        assert!(matches!(r, Reply::Err { .. }));

        // frescod's EV_DISPLAY_CHANGED → the WM adopts the screen and re-places.
        let small = Screen { rect: WmRect { x: 0, y: 0, w: 1280, h: 720 }, bar_h: 24, dock_h: 48, scale_milli: 1000 };
        let l = wm.set_screen(&mut conn, small).unwrap().expect("relaid out");
        let doc = &l.slots[0];
        assert!(doc.rect.x + doc.rect.w <= 1280 && doc.rect.y + doc.rect.h <= 720, "{:?}", doc.rect);
        // The same screen again, or an unplugged (empty) one, changes nothing.
        assert!(wm.set_screen(&mut conn, small).unwrap().is_none());
        let none = Screen { rect: WmRect { x: 0, y: 0, w: 0, h: 0 }, bar_h: 24, dock_h: 48, scale_milli: 1000 };
        assert!(wm.set_screen(&mut conn, none).unwrap().is_none());
        assert_eq!(wm.screen, small);
    }

    #[test]
    fn reconcile_enumerates_arranges_and_declares() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Dialog)],
            ..Default::default()
        };
        let wm = Wm::new(screen());
        let layout = wm.reconcile(&mut conn).unwrap();

        // it declared exactly what arrange produced, and pushed rendering decisions.
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2, "dialog focused");
        assert_eq!(layout.slots.len(), 2);
        assert_eq!(conn.rendering.len(), 2, "a rendering decision per surface");
    }

    /// A sheet a window asked for comes up over that window, not over the
    /// document opened first, and the window stays in front while the
    /// person clicks in the sheet.
    #[test]
    fn a_dialog_comes_up_over_the_window_in_front() {
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)], ..Default::default() };
        let mut wm = Wm::new(screen());
        wm.focus_click(&mut conn, 2).unwrap();
        conn.surfaces.push(surf(3, WmRole::Dialog));
        let front = |conn: &MockConn| {
            let l = conn.declared.as_ref().unwrap();
            let top = l.slots.iter().filter(|s| s.surface_id != 3).min_by_key(|s| s.layer).unwrap();
            (l.focus, top.surface_id)
        };
        wm.reconcile(&mut conn).unwrap();
        assert_eq!(front(&conn), (3, 2), "the sheet has the keys, over window 2");
        wm.focus_click(&mut conn, 3).unwrap();
        assert_eq!(front(&conn), (3, 2), "a click in the sheet keeps window 2 in front");
        let l = arrange(&screen(), &[surf(1, WmRole::Document), surf(2, WmRole::Document), surf(3, WmRole::Dialog)], Some(2));
        assert!(l.slots.iter().find(|s| s.surface_id == 2).unwrap().layer < l.slots.iter().find(|s| s.surface_id == 1).unwrap().layer);
    }

    #[test]
    fn a_click_in_an_embedded_page_focuses_its_window() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            embeds: vec![[9, 1]],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.focus_click(&mut conn, 2).unwrap();
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2);
        assert_eq!(wm.focus_click(&mut conn, 9).unwrap(), Some(1), "surface 9 is shown in a slot of 1");
        assert_eq!(wm.focus_click(&mut conn, 77).unwrap(), None, "an unknown window changes nothing");
    }

    #[test]
    fn a_window_handed_a_link_comes_forward_on_its_space() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document), surf(3, WmRole::Background)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.focus_click(&mut conn, 2).unwrap();
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2);
        assert_eq!(wm.activate(&mut conn, 1).unwrap(), Some(1));
        assert_eq!(conn.declared.as_ref().unwrap().focus, 1);
        assert_eq!(wm.activate(&mut conn, 3).unwrap(), None, "not the background");
        assert_eq!(wm.activate(&mut conn, 77).unwrap(), None);
        // On another space: the WM goes there.
        wm.assignment.insert(2, 1);
        assert_eq!(wm.activate(&mut conn, 2).unwrap(), Some(2));
        assert_eq!(wm.active, 1);
    }

    #[test]
    fn focus_intent_steers_the_next_reconcile() {
        // two documents; the human focuses the second.
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.reconcile(&mut conn).unwrap(); // focus falls to the first document
        assert_eq!(conn.declared.as_ref().unwrap().focus, 1);

        wm.focus(2);
        wm.reconcile(&mut conn).unwrap();
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2, "focus intent honored");
    }

    // ── forum-ctl intents (the chrome-app side) ──────────────────────────────

    use crate::control::handle_intent;
    use forum_ctl::{Intent, Reply};

    #[test]
    fn list_surfaces_intent_returns_the_session_surfaces() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Panel)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        match handle_intent(&mut wm, &mut conn, Intent::ListSurfaces) {
            Reply::Surfaces { surfaces, .. } => assert_eq!(surfaces.len(), 2),
            other => panic!("expected Surfaces, got {other:?}"),
        }
    }

    #[test]
    fn focus_intent_from_chrome_refocuses_and_redeclares() {
        // two documents; the dock asks the core to focus #2.
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        let reply = handle_intent(&mut wm, &mut conn, Intent::Focus { surface_id: 2 });
        assert_eq!(reply, Reply::Ack, "the requested surface got focus");
        // the core re-declared the layout to Fresco with #2 focused.
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2);
    }

    #[test]
    fn switching_space_gates_the_other_apps_but_keeps_chrome() {
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Document),
                surf(2, WmRole::Document),
                surf(9, WmRole::Chrome),
            ],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.assign_to_active(1);                       // doc 1 → space 0
        wm.switch_space(&mut conn, 1).unwrap();   // go to space 1
        wm.assign_to_active(2);                        // doc 2 → space 1
        wm.reconcile(&mut conn).unwrap();

        // On space 1: doc 2 + chrome are declared (active); doc 1 is gated.
        let declared: Vec<u32> =
            conn.declared.as_ref().unwrap().slots.iter().map(|s| s.surface_id).collect();
        assert!(declared.contains(&2) && declared.contains(&9), "active doc + chrome placed");
        assert!(!declared.contains(&1), "the other space's doc isn't in the active layout");
        let gated: Vec<u32> =
            conn.rendering.iter().filter(|r| !r.rendering).map(|r| r.surface_id).collect();
        assert_eq!(gated, vec![1], "the inactive space's app is render-gated");

        // Switch back to space 0 → doc 1 visible, doc 2 now gated, chrome stays.
        wm.switch_space(&mut conn, 0).unwrap();
        let gated: Vec<u32> =
            conn.rendering.iter().filter(|r| !r.rendering).map(|r| r.surface_id).collect();
        assert_eq!(gated, vec![2], "switching flips which space's apps are gated");
        let declared: Vec<u32> =
            conn.declared.as_ref().unwrap().slots.iter().map(|s| s.surface_id).collect();
        assert!(declared.contains(&9), "chrome is global — present on every space");
    }

    #[test]
    fn config_rule_lands_a_known_app_on_its_space() {
        use portcullis_peer::AppRegistry;
        // A surface owned by uid 1001, which the launch registry maps to the
        // navigator app; config assigns that app to space 1.
        let mut conn = MockConn {
            surfaces: vec![WmSurfaceInfo {
                surface_id: 7,
                owner_app: "client:1".into(),
                owner_uid: 1001,
                role: WmRole::Document,
                rect: WmRect { x: 0, y: 0, w: 0, h: 0 },
                min_size: (0, 0),
                full_screen_on: 0,
            }],
            ..Default::default()
        };
        let mut wm = Wm::new(screen()); // active space is 0
        wm.registry = AppRegistry::parse("1001 alice org.atrium.navigator");
        wm.assign_rules.insert("org.atrium.navigator".into(), 1);

        wm.focus_new(&mut conn, 7).unwrap();
        assert_eq!(wm.assignment.get(&7), Some(&1), "the app lands on its configured space");
        // It didn't open on the active space, so it isn't auto-focused.
        assert_ne!(wm.focus_intent, Some(7));
        // An unknown uid (no registry entry / no rule) falls back to active.
        let mut conn2 = MockConn {
            surfaces: vec![surf(8, WmRole::Document)], // owner_uid 0
            ..Default::default()
        };
        wm.focus_new(&mut conn2, 8).unwrap();
        assert_eq!(wm.assignment.get(&8), Some(&0), "unconfigured app opens on the active space");
    }

    #[test]
    fn toggle_split_switches_between_stacked_and_tiled() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        // Stacked default: the unfocused document is render-gated.
        wm.reconcile(&mut conn).unwrap();
        assert_eq!(conn.rendering.iter().filter(|r| !r.rendering).count(), 1, "stacked: 1 gated");
        // Split ON → both documents tile + render.
        assert!(wm.toggle_split(&mut conn).unwrap(), "now tiled");
        assert_eq!(conn.rendering.iter().filter(|r| !r.rendering).count(), 0, "tiled: none gated");
        // Split OFF → back to stacked (1 gated again).
        assert!(!wm.toggle_split(&mut conn).unwrap(), "back to stacked");
        assert_eq!(conn.rendering.iter().filter(|r| !r.rendering).count(), 1, "stacked again");
    }

    #[test]
    fn zoom_fills_the_screen_and_gates_everything_else() {
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Document),
                surf(2, WmRole::Document),
                surf(9, WmRole::Chrome),
            ],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.focus_intent = Some(1);
        // Zoom the focused document.
        assert!(wm.toggle_zoom(&mut conn).unwrap(), "zoomed on");
        let layout = conn.declared.as_ref().unwrap();
        assert_eq!(layout.slots.len(), 1, "only the zoomed surface is laid out");
        assert_eq!(layout.slots[0].surface_id, 1);
        assert_eq!(layout.slots[0].rect, screen().rect, "fills the whole screen (covers chrome)");
        // Everything except the zoomed surface is gated — even global chrome.
        let rendered: Vec<u32> = conn.rendering.iter().filter(|r| r.rendering).map(|r| r.surface_id).collect();
        assert_eq!(rendered, vec![1], "only the zoomed surface renders");
        // Toggle off → back to the normal arrangement (chrome + a doc render again).
        assert!(!wm.toggle_zoom(&mut conn).unwrap(), "zoomed off");
        assert!(conn.declared.as_ref().unwrap().slots.len() > 1, "normal arrangement restored");
    }

    #[test]
    fn move_sends_the_focused_window_to_another_space() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.assign_to_active(1); // both docs created on space 0
        wm.assign_to_active(2);
        wm.focus_intent = Some(2); // focus doc 2 on space 0
        let moved = wm.move_focused_to_space(&mut conn, 1).unwrap();
        assert_eq!(moved, Some(2), "the focused doc moved");
        assert_eq!(wm.assignment.get(&2), Some(&1), "doc 2 now belongs to space 1");
        assert_eq!(wm.active, 0, "we stay on the current space");
        // Doc 2 left space 0 → gated; only doc 1 is active.
        let declared: Vec<u32> =
            conn.declared.as_ref().unwrap().slots.iter().map(|s| s.surface_id).collect();
        assert_eq!(declared, vec![1], "only doc 1 remains on the active space");
        // Following it to space 1 shows doc 2.
        wm.switch_space(&mut conn, 1).unwrap();
        let declared: Vec<u32> =
            conn.declared.as_ref().unwrap().slots.iter().map(|s| s.surface_id).collect();
        assert_eq!(declared, vec![2], "doc 2 is on space 1");
    }

    #[test]
    fn snap_tiles_two_docs_to_halves_and_gates_the_rest() {
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Document),
                surf(2, WmRole::Document),
                surf(3, WmRole::Document),
            ],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        let wa = screen().work_area();
        // Snap doc 1 left, doc 2 right.
        wm.focus_intent = Some(1);
        wm.snap_focused(&mut conn, Snap::Left).unwrap();
        wm.focus_intent = Some(2);
        wm.snap_focused(&mut conn, Snap::Right).unwrap();
        let layout = conn.declared.as_ref().unwrap();
        let d1 = layout.slots.iter().find(|s| s.surface_id == 1).unwrap();
        let d2 = layout.slots.iter().find(|s| s.surface_id == 2).unwrap();
        assert_eq!(d1.rect.x, wa.x);
        assert_eq!(d2.rect.x, wa.x + wa.w / 2, "right-snapped at the half line");
        assert!(layout.slots.iter().all(|s| s.surface_id != 3), "the un-snapped doc isn't placed");
        // Doc 3 (un-snapped) is render-gated; 1 and 2 render.
        let gated: Vec<u32> = conn.rendering.iter().filter(|r| !r.rendering).map(|r| r.surface_id).collect();
        assert_eq!(gated, vec![3]);
        // Un-snapping doc 2 leaves only doc 1 snapped (still snap mode).
        wm.unsnap_focused(&mut conn).unwrap(); // focus is doc 2
        assert!(!wm.snapped.contains_key(&2));
        assert!(wm.snapped.contains_key(&1));
    }

    #[test]
    fn moving_a_known_app_records_a_persistent_rule() {
        use portcullis_peer::AppRegistry;
        let mut conn = MockConn {
            surfaces: vec![WmSurfaceInfo {
                surface_id: 5,
                owner_app: "client:1".into(),
                owner_uid: 1001,
                role: WmRole::Document,
                rect: WmRect { x: 0, y: 0, w: 0, h: 0 },
                min_size: (0, 0),
                full_screen_on: 0,
            }],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        wm.assign_to_active(5);
        wm.registry = AppRegistry::parse("1001 alice org.atrium.term");
        wm.focus_intent = Some(5);
        wm.move_focused_to_space(&mut conn, 2).unwrap();
        // The binary persists assign_rules to the state file → survives reboot.
        assert_eq!(
            wm.assign_rules.get("org.atrium.term"),
            Some(&2),
            "moving a known app records its placement for future launches + persistence",
        );
    }

    // ── several monitors ────────────────────────────────────────────────

    fn mon(output: u32, identity: u64, x: i32, w: i32, h: i32) -> fresco_protocol::WmOutput {
        fresco_protocol::WmOutput {
            output, identity, rect: WmRect { x, y: 0, w, h }, refresh_mhz: 60000, present: true,
            scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0,
            // A 24" 1080p monitor's 0.275 mm pixels, at any size.
            width_mm: (w as u32 * 11).div_ceil(40), height_mm: (h as u32 * 11).div_ceil(40), flapping: false,
        }
    }

    fn slot(l: &WmDeclareLayoutPayload, id: u32) -> Option<WmRect> {
        l.slots.iter().find(|s| s.surface_id == id).map(|s| s.rect)
    }

    fn two_monitors() -> (Wm, MockConn) {
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document)], ..Default::default() };
        let mut wm = Wm::new(Screen { rect: WmRect { x: 0, y: 0, w: 4480, h: 1440 }, bar_h: 24, dock_h: 48, scale_milli: 1000 });
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 2560, 1440)]).unwrap();
        (wm, conn)
    }

    #[test]
    fn display_memory_round_trips_and_skips_damaged_lines() {
        use crate::displays::{DisplayMemory, Place};
        let mut m = DisplayMemory::default();
        m.remember(&[mon(0, 10, 1920, 1920, 1080), mon(1, 20, 0, 1920, 1080)]);
        m.scales.insert(20, 1500);
        let t = m.to_text();
        assert!(t.contains("uisize 0000000000000014 1500"), "{t}");
        assert_eq!(DisplayMemory::from_text(&t), m);
        assert_eq!(m.sets[&vec![10, 20]][0], Place { identity: 10, x: 1920, y: 0, w: 1920, h: 1080 });
        let damaged = format!("{t}set zz@1,2:3x4\nscale 14\nuisize 15 1300\nscale 0000000000000016 1500\ngarbage\n");
        assert_eq!(DisplayMemory::from_text(&damaged), m);
    }

    #[test]
    fn a_set_comes_back_as_it_was_left_even_after_a_restart() {
        // Monitor 20 was put left of 10, then the WM (and frescod) restarted:
        // frescod lays them out left to right again; the WM puts them back.
        let mut wm = Wm::new(screen());
        wm.displays.remember(&[mon(0, 10, 1920, 1920, 1080), mon(1, 20, 0, 1920, 1080)]);
        wm.displays.scales.insert(20, 1500);
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document)], ..Default::default() };
        let fresh = vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 1920, 1080)];
        wm.apply_remembered_displays(&mut conn, &fresh, true).unwrap();
        let p = conn.arranged.take().expect("asked to put them back");
        assert!(p.iter().any(|p| p.identity == 20 && p.x == 0) && p.iter().any(|p| p.identity == 10 && p.x == 1920));
        assert_eq!(conn.scaled, vec![(20, 1500)], "the UI size set for 20 comes back");
        // Once in place nothing more is asked, and moving them by hand (same
        // set) is remembered, not undone.
        wm.outputs = fresh;
        let moved = vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 1920, 1080)];
        wm.set_outputs(&mut conn, vec![mon(0, 10, 1920, 1920, 1080), mon(1, 20, 0, 1920, 1080)]).unwrap();
        assert!(conn.arranged.is_none());
        wm.set_outputs(&mut conn, moved).unwrap();
        assert!(conn.arranged.is_none(), "a move of the same set is the user's: kept");
        assert_eq!(wm.displays.sets[&vec![10, 20]][0].x, 0, "and remembered");
        // A monitor running another size now: its old place may not fit, so
        // frescod's layout stands.
        let other = vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 2560, 1440)];
        wm.displays.remember(&[mon(0, 10, 2560, 1920, 1080), mon(1, 20, 0, 1920, 1080)]);
        assert!(wm.displays.restore(&other).is_none());
    }

    #[test]
    fn a_mirror_is_no_monitor_of_its_own_and_comes_back_as_left() {
        use crate::displays::DisplayMemory;
        let mirror = |mut o: fresco_protocol::WmOutput, of| { o.mirror_of = of; o.rect.x = 0; o };
        let (mut wm, mut conn) = two_monitors();
        wm.mirror(&mut conn, 1, Some(0)).unwrap();
        assert_eq!(conn.mirrored, vec![(20, 10)]);
        // frescod applies it: monitor 20 shows 10's part and lays nothing out.
        let both = vec![mon(0, 10, 0, 1920, 1080), mirror(mon(1, 20, 0, 1920, 1080), 10)];
        wm.set_outputs(&mut conn, both.clone()).unwrap();
        assert_eq!(wm.monitors().len(), 1, "a mirror is not a monitor to lay out on");
        let l = wm.reconcile(&mut conn).unwrap();
        assert!(l.slots.iter().all(|s| s.rect.x < 1920), "everything on the source");
        // Remembered with the set, through the file, and put back after a
        // restart that brought the set up unmirrored.
        let m = DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(m, wm.displays);
        assert_eq!(m.mirrors[&vec![10, 20]], vec![(20, 10)]);
        let mut wm2 = Wm::new(screen());
        wm2.displays = m;
        let mut conn2 = MockConn::default();
        wm2.outputs = vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 1920, 1080)];
        let unmirrored = wm2.outputs.clone();
        wm2.apply_remembered_displays(&mut conn2, &unmirrored, true).unwrap();
        assert_eq!(conn2.mirrored, vec![(20, 10)]);
        assert!(wm2.restoring);
        // It lands (same set): not remembered over, and nothing more asked.
        wm2.set_outputs(&mut conn2, both.clone()).unwrap();
        assert!(!wm2.restoring && conn2.mirrored.len() == 1 && conn2.arranged.is_none());
        // Stopping: told to frescod, remembered once it lands.
        wm.mirror(&mut conn, 1, None).unwrap();
        assert_eq!(conn.mirrored.last(), Some(&(20, 0)));
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080), mon(1, 20, 1920, 1920, 1080)]).unwrap();
        assert!(wm.displays.mirrors.get(&vec![10, 20]).is_none());
        assert_eq!(wm.monitors().len(), 2);
    }

    #[test]
    fn setting_a_ui_size_reaches_fresco_and_is_remembered() {
        let (mut wm, mut conn) = two_monitors();
        wm.set_ui_size(&mut conn, 1, 1250).unwrap();
        assert_eq!(conn.scaled, vec![(20, 1250)]);
        assert_eq!(wm.displays.scales.get(&20), Some(&1250));
        wm.set_ui_size(&mut conn, 1, 0).unwrap();
        assert_eq!(wm.displays.scales.get(&20), None, "the monitor's default again");
        assert!(wm.set_ui_size(&mut conn, 7, 1000).is_err());
        assert!(wm.set_ui_size(&mut conn, 1, 1750).is_err(), "not a listed UI size");
    }

    #[test]
    fn each_monitor_shows_its_own_windows_and_chrome_stays_on_the_primary() {
        let (mut wm, mut conn) = two_monitors();
        conn.surfaces.push(surf(9, WmRole::Chrome));
        wm.focus_new(&mut conn, 1).unwrap();
        // Window 1 opened on the primary; send it to the other monitor.
        assert_eq!(wm.move_focused_to_next_monitor(&mut conn).unwrap(), Some(20));
        // A second window opens where you're working: monitor 20.
        conn.surfaces.push(surf(2, WmRole::Document));
        let l = wm.focus_new(&mut conn, 2).unwrap();
        let r2 = slot(&l, 2).unwrap();
        assert!(r2.x >= 1920 && r2.y == 0 && r2.h == 1440, "{r2:?}: no bar or dock off the primary");
        let r9 = slot(&l, 9).unwrap();
        assert!(r9.x == 0 && r9.w == 1920, "{r9:?}: the bar sits on the primary");
        // Focus moves to a window on the primary: monitor 20 keeps showing 2.
        conn.surfaces.push(surf(3, WmRole::Document));
        wm.home.insert(3, 10);
        wm.focus(3);
        let l = wm.reconcile(&mut conn).unwrap();
        assert_eq!(l.focus, 3);
        let on20 = l.slots.iter().filter(|s| s.rect.x >= 1920 && s.layer == DOC_FOCUSED).count();
        assert_eq!(on20, 1, "monitor 20 still has a document on top: {l:?}");
    }

    #[test]
    fn a_window_on_a_monitor_that_left_is_rescued_and_goes_back_when_it_returns() {
        let (mut wm, mut conn) = two_monitors();
        wm.focus_new(&mut conn, 1).unwrap();
        wm.move_focused_to_next_monitor(&mut conn).unwrap();
        let on = |wm: &mut Wm, conn: &mut MockConn| slot(&wm.reconcile(conn).unwrap(), 1).unwrap();
        assert!(on(&mut wm, &mut conn).x >= 1920);
        // Monitor 20 unplugged (frescod drops it after its grace).
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080)]).unwrap();
        let r = on(&mut wm, &mut conn);
        assert!(r.x < 1920 && r.x + r.w <= 1920, "rescued onto the primary: {r:?}");
        // It comes back, on another output and to the left this time.
        wm.set_outputs(&mut conn, vec![mon(2, 20, 0, 2560, 1440), mon(0, 10, 2560, 1920, 1080)]).unwrap();
        let r = on(&mut wm, &mut conn);
        assert!(r.x < 2560 && r.w <= 2560, "back on its monitor: {r:?}");
        assert_eq!(wm.home.get(&1), Some(&20));
    }

    /// Moved to a monitor of another scale, or rescued from one, a window
    /// keeps its size in points: a dialog its points, its minimum its
    /// points, a document its monitor's work area (resolution-independence.md §7).
    #[test]
    fn a_window_keeps_its_points_on_a_monitor_of_another_scale() {
        let dialog = WmSurfaceInfo { min_size: (600, 400), ..surf(2, WmRole::Dialog) };
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document), dialog], ..Default::default() };
        let mut wm = Wm::new(Screen { rect: WmRect { x: 0, y: 0, w: 5760, h: 2160 }, bar_h: 24, dock_h: 48, scale_milli: 1000 });
        let dense = fresco_protocol::WmOutput { scale_milli: 2000, ..mon(1, 20, 1920, 3840, 2160) };
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080), dense]).unwrap();
        wm.focus_new(&mut conn, 2).unwrap();
        let l = wm.reconcile(&mut conn).unwrap();
        let d = slot(&l, 2).unwrap();
        assert_eq!((d.w, d.h), (600, 400), "its minimum, at 1x");
        wm.move_focused_to_next_monitor(&mut conn).unwrap();
        let l = wm.reconcile(&mut conn).unwrap();
        let d = slot(&l, 2).unwrap();
        assert!(d.x >= 1920, "{d:?}");
        assert_eq!((d.w, d.h), (1200, 800), "the same points at 2x");
        // The 2x monitor leaves: rescued at 1x, the same points again.
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080)]).unwrap();
        let d = slot(&wm.reconcile(&mut conn).unwrap(), 2).unwrap();
        assert_eq!((d.w, d.h), (600, 400));
        assert!(d.x + d.w <= 1920);
    }

    #[test]
    fn a_monitor_in_its_grace_shows_nothing_and_keeps_its_windows() {
        let (mut wm, mut conn) = two_monitors();
        wm.focus_new(&mut conn, 1).unwrap();
        wm.move_focused_to_next_monitor(&mut conn).unwrap();
        let mut gone = mon(1, 20, 1920, 2560, 1440);
        gone.present = false;
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080), gone]).unwrap();
        let r = slot(&wm.reconcile(&mut conn).unwrap(), 1).unwrap();
        assert!(r.x + r.w <= 1920, "shown on the primary meanwhile: {r:?}");
        assert_eq!(wm.home.get(&1), Some(&20), "and still at home on 20");
    }

    #[test]
    fn zoom_fills_only_its_own_monitor() {
        let (mut wm, mut conn) = two_monitors();
        wm.focus_new(&mut conn, 1).unwrap();
        wm.move_focused_to_next_monitor(&mut conn).unwrap();
        wm.toggle_zoom(&mut conn).unwrap();
        let l = conn.declared.clone().unwrap();
        assert_eq!(slot(&l, 1), Some(WmRect { x: 1920, y: 0, w: 2560, h: 1440 }));
    }

    /// A slideshow (officina.md §9.1): the show asks to be full screen on
    /// the second monitor and fills it alone; the presenter view stays an
    /// ordinary window on the first, with the focus.
    #[test]
    fn a_window_full_screen_on_a_monitor_fills_it_alone() {
        let (mut wm, mut conn) = two_monitors();
        conn.surfaces.push(WmSurfaceInfo { full_screen_on: 20, ..surf(2, WmRole::Document) });
        conn.surfaces.push(surf(3, WmRole::Document));
        wm.focus_new(&mut conn, 2).unwrap();
        wm.focus_new(&mut conn, 3).unwrap();
        let l = conn.declared.clone().unwrap();
        assert_eq!(slot(&l, 2), Some(WmRect { x: 1920, y: 0, w: 2560, h: 1440 }), "the whole second monitor");
        assert!(slot(&l, 3).is_some_and(|r| r.x < 1920), "the presenter view on the first: {l:?}");
        assert_eq!(l.focus, 3);
        // A monitor that is not there: an ordinary window.
        conn.surfaces[1].full_screen_on = 99;
        wm.focus_new(&mut conn, 2).unwrap();
        let l = conn.declared.clone().unwrap();
        assert!(slot(&l, 2).is_some_and(|r| r.x < 1920));
    }

    #[test]
    fn zoom_on_a_span_group_covers_the_group_and_ends_with_the_zoom() {
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)], ..Default::default() };
        let mut wm = Wm::new(Screen { rect: WmRect { x: 0, y: 0, w: 5760, h: 1080 }, bar_h: 24, dock_h: 48, scale_milli: 1000 });
        let mons = vec![mon(0, 10, 0, 1920, 1080), mon(1, 11, 1920, 1920, 1080), mon(2, 12, 3840, 1920, 1080), mon(3, 13, 5760, 2560, 1440)];
        conn.outputs = mons.clone();
        wm.set_outputs(&mut conn, mons).unwrap();
        // Refused: mixed modes, a mirror-less unknown output.
        assert!(wm.set_span_group(&mut conn, &[2, 3], 0, 0).is_err(), "1080p and 1440p");
        assert!(wm.set_span_group(&mut conn, &[0, 9], 0, 0).is_err(), "no output 9");
        wm.set_span_group(&mut conn, &[0, 1, 2], 40, 0).unwrap();
        assert!(conn.spans.is_empty(), "a group alone spans nothing");
        assert_eq!(wm.span_groups().0, vec![forum_ctl::SpanGroupInfo { members: vec![10, 11, 12], gap: 40, gap_mm: 0 }]);

        wm.focus_new(&mut conn, 1).unwrap();
        wm.toggle_zoom(&mut conn).unwrap();
        let p = conn.spans.last().unwrap().clone();
        assert_eq!((p.window_id, p.members.clone(), p.gaps_x.clone(), p.gaps_y.clone()), (1, vec![10, 11, 12], vec![40, 40], vec![]));
        let l = conn.declared.clone().unwrap();
        assert_eq!(slot(&l, 1), Some(WmRect { x: 0, y: 0, w: 5840, h: 1080 }), "the window covers the group and its bezels");
        assert_eq!(slot(&l, 2), None, "nothing else on the group");
        assert_eq!(wm.span_groups().1, 1);
        // A re-declare asks nothing more.
        let n = conn.spans.len();
        wm.reconcile(&mut conn).unwrap();
        assert_eq!(conn.spans.len(), n);

        // Un-zoom ends it.
        wm.toggle_zoom(&mut conn).unwrap();
        assert_eq!(conn.spans.last().unwrap().members, Vec::<u64>::new());
        assert_eq!(wm.span_groups().1, 0);

        // An app that doesn't span zooms on its monitor alone.
        wm.set_app_spans(&mut conn, "org.atrium.app1", false).unwrap();
        let n = conn.spans.len();
        wm.toggle_zoom(&mut conn).unwrap();
        assert_eq!(conn.spans.len(), n);
        assert_eq!(slot(&conn.declared.clone().unwrap(), 1).map(|r| r.w), Some(1920));
        wm.toggle_zoom(&mut conn).unwrap();
        wm.set_app_spans(&mut conn, "org.atrium.app1", true).unwrap();

        // A member gone for good (no longer on the desktop): the span goes
        // on over the rest, as one new request.
        wm.toggle_zoom(&mut conn).unwrap();
        let fewer = vec![mon(0, 10, 0, 1920, 1080), mon(1, 11, 1920, 1920, 1080), mon(3, 13, 3840, 2560, 1440)];
        conn.outputs = fewer.clone();
        wm.set_outputs(&mut conn, fewer.clone()).unwrap();
        assert_eq!(conn.spans.last().unwrap().members, vec![10, 11]);
        // The group is per set of monitors: the memory round-trips it.
        let m = crate::displays::DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(m, wm.displays);
        // A member held out for flapping: one notice naming its output.
        let mut flap = conn.outputs.clone();
        flap[1].flapping = true;
        conn.outputs = flap.clone();
        wm.set_outputs(&mut conn, flap.clone()).unwrap();
        let mut again = flap.clone();
        again[2].present = false;
        wm.set_outputs(&mut conn, again).unwrap();
        assert_eq!(wm.notices.len(), 1, "told once while it stays held");
        assert!(wm.notices[0].1.contains("output 1"), "{:?}", wm.notices);
        wm.notices.clear();
        conn.outputs = fewer.clone();
        wm.set_outputs(&mut conn, fewer.clone()).unwrap();
        // A bezel in millimetres: 22 mm at 0.275 mm a pixel is 80 pixels,
        // asked again at once for the span up.
        wm.set_span_group(&mut conn, &[0, 1], 0, 22).unwrap();
        assert_eq!(wm.span_groups().0[0].gap_mm, 22);
        assert_eq!(conn.spans.last().unwrap().gaps_x, vec![80]);
        let m = crate::displays::DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(m, wm.displays);
        // One output alone takes it out of the group.
        wm.set_span_group(&mut conn, &[0, 1, 2], 0, 0).ok();
    }

    #[test]
    fn placing_an_output_asks_frescod_for_its_new_corner() {
        let (mut wm, mut conn) = two_monitors();
        wm.place_output(&mut conn, 1, Side::LeftOf, 0).unwrap();
        assert_eq!(conn.arranged, Some(vec![fresco_protocol::WmOutputPlacement { identity: 20, x: -2560, y: 0 }]));
        wm.place_output(&mut conn, 1, Side::Below, 0).unwrap();
        assert_eq!(conn.arranged, Some(vec![fresco_protocol::WmOutputPlacement { identity: 20, x: 0, y: 1080 }]));
        assert!(wm.place_output(&mut conn, 1, Side::Below, 1).is_err());
        assert!(wm.place_output(&mut conn, 5, Side::Below, 0).is_err());
    }

    /// Three in a row: the middle one moved to the left end makes the row
    /// again rather than leaving the right one touching nothing; elsewhere,
    /// a move that would strand a monitor is refused with a reason.
    #[test]
    fn placing_a_middle_monitor_reorders_the_row() {
        let (mut wm, mut conn) = two_monitors();
        let mut third = wm.outputs[1];
        third.output = 2;
        third.identity = 30;
        third.rect.x = wm.outputs[1].rect.x + wm.outputs[1].rect.w;
        wm.outputs.push(third);
        let (w0, w1) = (wm.outputs[0].rect.w, wm.outputs[1].rect.w);
        wm.place_output(&mut conn, 1, Side::LeftOf, 0).unwrap();
        let ids: Vec<(u64, i32)> = conn.arranged.clone().unwrap().iter().map(|p| (p.identity, p.x)).collect();
        assert_eq!(ids, vec![(20, 0), (wm.outputs[0].identity, w1), (30, w1 + w0)]);
        // Not a row any more: the middle one below the first would strand the third.
        wm.outputs[2].rect.y = 50;
        assert!(wm.place_output(&mut conn, 1, Side::Below, 0).is_err());
    }

    #[test]
    fn windows_stay_on_their_monitor_when_a_new_one_becomes_the_primary() {
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document)], ..Default::default() };
        let mut wm = Wm::new(Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 24, dock_h: 48, scale_milli: 1000 });
        wm.set_outputs(&mut conn, vec![mon(0, 10, 0, 1920, 1080)]).unwrap();
        wm.focus_new(&mut conn, 1).unwrap();
        // A second monitor arrives to the left: it is now the top-left one.
        wm.set_outputs(&mut conn, vec![mon(1, 20, 0, 2560, 1440), mon(0, 10, 2560, 1920, 1080)]).unwrap();
        let r = slot(&wm.reconcile(&mut conn).unwrap(), 1).unwrap();
        assert!(r.x >= 2560, "window 1 stayed on monitor 10: {r:?}");
    }

    #[test]
    fn the_controller_menu_lists_pads_and_takes_one_back() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn::default();
        let mut game = surf(5, WmRole::Document);
        game.owner_app = "org.test.game".into();
        conn.surfaces = vec![game, surf(6, WmRole::Document)];
        let pad = |id, held_by| fresco_protocol::WmPad { device_id: id, name: "Pad".into(), vendor: 1, product: 2, window_id: held_by, held_by };
        conn.pads = vec![pad(1, 5), pad(2, 0), pad(3, 9)];
        let Reply::Pads { pads } = handle_intent(&mut wm, &mut conn, Intent::ListPads) else { panic!() };
        let apps: Vec<&str> = pads.iter().map(|p| p.held_by_app.as_str()).collect();
        assert_eq!(apps, ["org.test.game", "", "window 9"]);
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::TakeBackPad { device_id: 1 }), Reply::Ack);
        assert_eq!(conn.released, [1]);
        let Reply::Pads { pads } = handle_intent(&mut wm, &mut conn, Intent::ListPads) else { panic!() };
        assert_eq!(pads[0].held_by_app, "");
    }

    /// The dock says how tall it draws (resolution-independence.md §7.2):
    /// a maximized document ends above it at the monitor's scale, a new
    /// mode keeps the reservation, and an oversized ask is clamped.
    #[test]
    fn the_dock_reports_its_own_height() {
        let s = Screen { rect: WmRect { x: 0, y: 0, w: 3840, h: 2160 }, bar_h: 38, dock_h: 0, scale_milli: 1500 };
        let mut wm = Wm::new(s);
        let mut conn = MockConn { surfaces: vec![surf(1, WmRole::Document)], ..Default::default() };
        assert_eq!(wm.screen.work_area().h, 2160 - 57, "no dock yet: nothing kept free");
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::ReserveBottom { pt: 120 }), Reply::Ack);
        assert_eq!(wm.screen.work_area().h, 2160 - 57 - 180, "120 pt at 1.5");
        wm.set_screen(&mut conn, Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 38, dock_h: 0, scale_milli: 1000 }).unwrap();
        assert_eq!(wm.screen.work_area().h, 1080 - 38 - 120, "a new mode keeps the dock's height");
        handle_intent(&mut wm, &mut conn, Intent::ReserveBottom { pt: 5000 });
        assert_eq!(wm.screen.dock_h, forum_ctl::MAX_RESERVE_PT as i32);
        // Remembered, so a restarted WM keeps the dock's space.
        handle_intent(&mut wm, &mut conn, Intent::ReserveBottom { pt: 120 });
        let m = crate::displays::DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(m.dock_pt, 120);
        // The bar's height follows the text size: 57 pt at 150%.
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::ReserveTop { pt: 57 }), Reply::Ack);
        assert_eq!(rect_for(&wm.screen, WmRole::Chrome).h, 57);
        assert_eq!(wm.screen.work_area().y, 57);
        assert_eq!(crate::displays::DisplayMemory::from_text(&wm.displays.to_text()).bar_pt, 57);
    }

    /// The system text size reaches frescod with the appearance, keeps
    /// the scheme, is remembered, and only listed sizes are taken.
    #[test]
    fn the_text_size_is_set_kept_and_remembered() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn::default();
        handle_intent(&mut wm, &mut conn, Intent::SetAppearance { dark: true });
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::SetTextSize { text_size_milli: 1300 }), Reply::Ack);
        let a = conn.appearance.unwrap();
        assert_eq!((a.scheme, a.text_size_milli), (fresco_protocol::APPEARANCE_DARK, 1300));
        handle_intent(&mut wm, &mut conn, Intent::SetAppearance { dark: false });
        assert_eq!(conn.appearance.unwrap().text_size_milli, 1300, "the scheme switch keeps the text size");
        assert_eq!(crate::displays::DisplayMemory::from_text(&wm.displays.to_text()).text_size_milli, 1300);
        assert!(matches!(handle_intent(&mut wm, &mut conn, Intent::SetTextSize { text_size_milli: 1234 }), Reply::Err { .. }));
        handle_intent(&mut wm, &mut conn, Intent::SetTextSize { text_size_milli: 1000 });
        assert_eq!((conn.appearance.unwrap().text_size_milli, wm.displays.text_size_milli), (0, 0));
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetAppearance), Reply::Appearance { dark: false, text_size_milli: 1000 });
        handle_intent(&mut wm, &mut conn, Intent::SetAppearance { dark: true });
        handle_intent(&mut wm, &mut conn, Intent::SetTextSize { text_size_milli: 1500 });
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetAppearance), Reply::Appearance { dark: true, text_size_milli: 1500 });
    }

    #[test]
    fn the_bar_switch_sets_the_system_appearance() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn::default();
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::SetAppearance { dark: true }), Reply::Ack);
        assert_eq!(conn.appearance.map(|a| a.scheme), Some(fresco_protocol::APPEARANCE_DARK));
        handle_intent(&mut wm, &mut conn, Intent::SetAppearance { dark: false });
        assert_eq!(conn.appearance.map(|a| a.scheme), Some(fresco_protocol::APPEARANCE_LIGHT));
    }

    #[test]
    fn dock_size_percent_validates_remembers_and_round_trips() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn::default();
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetDockSize), Reply::DockSize { pct: 10 });
        assert!(matches!(handle_intent(&mut wm, &mut conn, Intent::SetDockSize { pct: 99 }), Reply::Err { .. }));
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::SetDockSize { pct: 15 }), Reply::Ack);
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetDockSize), Reply::DockSize { pct: 15 });
        let parsed = crate::displays::DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(parsed.dock_size_pct, 15);
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::SetDockSize { pct: 10 }), Reply::Ack);
        assert_eq!(wm.displays.dock_size_pct, 0);
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetDockSize), Reply::DockSize { pct: 10 });
    }

    #[test]
    fn dock_overlay_requires_chrome_and_intellihide_reclaims_work_area() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Background),
                surf(2, WmRole::Chrome), // bar
                surf(3, WmRole::Chrome), // dock overlay
                surf(4, WmRole::Document),
            ],
            ..Default::default()
        };
        // Non-Chrome surface cannot register as dock overlay.
        assert!(matches!(
            handle_intent(&mut wm, &mut conn, Intent::DockOverlay { surface_id: 4, w_pt: 340, h_pt: 62, margin_pt: 11 }),
            Reply::Err { .. }
        ));
        // ReserveBottom keeps its value for Always mode, while AutoHide reclaims full work area.
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::ReserveBottom { pt: 73 }), Reply::Ack);
        assert_eq!(
            handle_intent(&mut wm, &mut conn, Intent::DockOverlay { surface_id: 3, w_pt: 340, h_pt: 62, margin_pt: 11 }),
            Reply::Ack
        );
        let doc_slot = conn.declared.as_ref().unwrap().slots.iter().find(|s| s.surface_id == 4).unwrap().rect;
        assert_eq!(doc_slot, WmRect { x: 0, y: 24, w: 1920, h: 1080 - 24 }, "AutoHide gives full work area");
        let dock_ren = conn.rendering.iter().find(|r| r.surface_id == 3).unwrap().rendering;
        assert!(!dock_ren, "dock overlay hidden while document is open and cursor is away");

        // Hot-edge hover at the bottom reveals the centered floating dock overlay.
        assert!(wm.on_pointer_motion(&mut conn, 4, 500.0, (1080 - 24 - 1) as f32).unwrap());
        let dock_slot = conn.declared.as_ref().unwrap().slots.iter().find(|s| s.surface_id == 3).unwrap().rect;
        assert_eq!(dock_slot, WmRect { x: (1920 - 340) / 2, y: 1080 - 62 - 11, w: 340, h: 62 });
        assert!(conn.rendering.iter().find(|r| r.surface_id == 3).unwrap().rendering, "revealed on bottom hover");

        // Hovering inside the revealed overlay keeps it open; moving up into document hides it.
        assert!(!wm.on_pointer_motion(&mut conn, 3, 100.0, 20.0).unwrap());
        assert!(wm.on_pointer_motion(&mut conn, 4, 500.0, 200.0).unwrap());
        assert!(!conn.rendering.iter().find(|r| r.surface_id == 3).unwrap().rendering, "hides when cursor leaves");

        // Switching to Always mode reserves the bottom band and keeps the overlay visible; DisplayMemory persists it.
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::SetDockMode { mode: forum_ctl::DockMode::Always }), Reply::Ack);
        let doc_slot = conn.declared.as_ref().unwrap().slots.iter().find(|s| s.surface_id == 4).unwrap().rect;
        assert_eq!(doc_slot.h, 1080 - 24 - 73, "Always mode reserves dock height");
        assert!(conn.rendering.iter().find(|r| r.surface_id == 3).unwrap().rendering);
        let parsed = crate::displays::DisplayMemory::from_text(&wm.displays.to_text());
        assert_eq!(parsed.dock_mode, forum_ctl::DockMode::Always);
    }

    #[test]
    fn empty_desktop_keeps_autohide_dock_visible() {
        let mut wm = Wm::new(screen());
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Background), surf(2, WmRole::Chrome), surf(3, WmRole::Chrome)],
            ..Default::default()
        };
        assert_eq!(
            handle_intent(&mut wm, &mut conn, Intent::DockOverlay { surface_id: 3, w_pt: 340, h_pt: 62, margin_pt: 11 }),
            Reply::Ack
        );
        assert!(conn.rendering.iter().find(|r| r.surface_id == 3).unwrap().rendering, "visible when no app covers desktop");
    }

    #[test]
    fn dock_overlay_zero_id_resolves_dock_and_ignores_top_bar() {
        let mut wm = Wm::new(screen());
        let bar = surf(1, WmRole::Chrome);
        let dock_ov = WmSurfaceInfo { min_size: (337, 62), ..surf(3, WmRole::Chrome) };
        let mut conn = MockConn {
            surfaces: vec![bar, surf(2, WmRole::Background), dock_ov, surf(4, WmRole::Document)],
            ..Default::default()
        };
        assert_eq!(
            handle_intent(&mut wm, &mut conn, Intent::DockOverlay { surface_id: 0, w_pt: 337, h_pt: 62, margin_pt: 11 }),
            Reply::Ack
        );
        assert_eq!(wm.dock_overlay().map(|d| d.surface_id), Some(3));
        let bar_slot = conn.declared.as_ref().unwrap().slots.iter().find(|s| s.surface_id == 1).unwrap().rect;
        assert_eq!(bar_slot, WmRect { x: 0, y: 0, w: 1920, h: 24 }, "forum-bar stays full width at top");
    }

    #[test]
    fn focused_app_menu_follows_focus_and_routes_picks() {
        crate::status::reset();
        let (tx, rx) = std::sync::mpsc::channel();
        crate::status::apply(
            "org.atrium.write",
            99,
            &tx,
            forum_ctl::ToStatus::SetAppMenu {
                app_name: "Write".into(),
                menus: vec![forum_ctl::AppMenuSection {
                    title: "File".into(),
                    items: vec![forum_ctl::StatusEntry::Action { label: "Save".into(), enabled: true }],
                }],
            },
        );
        let mut s1 = surf(1, WmRole::Document);
        s1.owner_app = "org.atrium.write".into();
        let mut s2 = surf(2, WmRole::Document);
        s2.owner_app = "org.atrium.curia".into();

        let mut wm = Wm::new(screen());
        let mut conn = MockConn { surfaces: vec![s1, s2], ..Default::default() };

        handle_intent(&mut wm, &mut conn, Intent::Focus { surface_id: 1 });
        match handle_intent(&mut wm, &mut conn, Intent::GetAppMenu) {
            Reply::AppMenu { menu: Some(bar) } => {
                assert_eq!(bar.app_id, "org.atrium.write");
                assert_eq!(bar.menus[0].title, "File");
            }
            other => panic!("expected Write menu, got {other:?}"),
        }
        assert_eq!(
            handle_intent(&mut wm, &mut conn, Intent::PickAppMenu { app_id: "org.atrium.write".into(), menu: 0, index: 0 }),
            Reply::Ack
        );
        assert_eq!(rx.try_recv(), Ok(forum_ctl::FromStatus::AppMenuPicked { menu: 0, index: 0 }));

        handle_intent(&mut wm, &mut conn, Intent::Focus { surface_id: 2 });
        assert_eq!(handle_intent(&mut wm, &mut conn, Intent::GetAppMenu), Reply::AppMenu { menu: None });
        crate::status::closed(99);
    }

#[cfg(test)]
mod pip_tests {
    use super::*;
    use forum_ctl::Corner;

    #[test]
    fn pip_sits_in_its_corner_at_a_quarter_width_and_snaps_to_the_nearest() {
        let wa = WmRect { x: 0, y: 48, w: 1920, h: 984 };
        let r = pip_rect(wa, (16, 9), Corner::BottomRight, 1000);
        assert_eq!((r.w, r.h), (437, 246), "height capped at a quarter of the work area");
        assert_eq!((r.x + r.w, r.y + r.h), (1920 - PIP_MARGIN, 48 + 984 - PIP_MARGIN));
        let r = pip_rect(wa, (0, 0), Corner::TopLeft, 1000);
        assert_eq!((r.x, r.y), (PIP_MARGIN, 48 + PIP_MARGIN), "no aspect: 16:9");
        // A small screen still gets 160×90 at least.
        let r = pip_rect(WmRect { x: 0, y: 0, w: 400, h: 300 }, (16, 9), Corner::TopLeft, 1000);
        assert!(r.w >= 160 && r.h >= 90);
        assert_eq!(nearest_corner(wa, 100, 900), Corner::BottomLeft);
        assert_eq!(nearest_corner(wa, 1800, 100), Corner::TopRight);
        // Above documents and panels, below chrome, HUDs and dialogs.
        assert!(PIP_LAYER < layer(WmRole::Panel) && PIP_LAYER < DOC_FOCUSED);
        assert!(PIP_LAYER > layer(WmRole::Chrome) && PIP_LAYER > layer(WmRole::Dialog) && PIP_LAYER > layer(WmRole::Hud));
    }

    #[test]
    fn a_pip_surface_is_placed_at_the_users_corner_and_never_focused() {
        let screen = Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 24, dock_h: 48, scale_milli: 1000 };
        let surf = |id, role, w, h| WmSurfaceInfo { surface_id: id, owner_app: String::new(), owner_uid: 0, role, rect: WmRect { x: 0, y: 0, w, h }, min_size: (0, 0), full_screen_on: 0 };
        let active = [surf(1, WmRole::Document, 0, 0), surf(7, WmRole::Pip, 640, 480)];
        let mut l = arrange(&screen, &active, None);
        place_pip(&mut l, &screen, &active, Corner::TopLeft);
        let p = l.slots.iter().find(|s| s.surface_id == 7).unwrap();
        assert_eq!(p.layer, PIP_LAYER);
        let wa = screen.work_area();
        assert_eq!((p.rect.x, p.rect.y), (wa.x + PIP_MARGIN, wa.y + PIP_MARGIN));
        assert_eq!(p.rect.w * 3, p.rect.h * 4, "its own 4:3");
        assert_eq!(l.focus, 1, "keyboard focus stays with the document until the PiP is clicked");
        assert!(click_focusable_role(WmRole::Pip), "a click gives it focus (for its keys)");
    }

    #[test]
    fn game_mode_requires_true_fullscreen_not_stacked_and_targets_hud_and_keeps_2nd_monitor_alive() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Clone)]
        struct RecSink(Arc<Mutex<Vec<crate::game_mode::WmFrame>>>);
        impl crate::game_mode::ModeramenSink for RecSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                self.0.lock().unwrap().push(frame.clone());
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusLost { lease_id } => crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusRegained { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::Revoke { lease_id } => crate::game_mode::WmReply::Revoked { lease_id: *lease_id },
                }))
            }
        }

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_uid: 50001, ..surf(1, WmRole::Document) }, // game on mon 1
                WmSurfaceInfo { owner_uid: 50002, ..surf(2, WmRole::Document) }, // Tier U1 companion on mon 0
                WmSurfaceInfo { owner_uid: 50003, ..surf(3, WmRole::Document) }, // stacked behind game on mon 1
                WmSurfaceInfo { min_size: (280, 36), ..surf(8, WmRole::Hud) },
                surf(9, WmRole::Notification),
            ],
            pads: vec![fresco_protocol::WmPad {
                device_id: 1,
                name: "Pad".into(),
                vendor: 1,
                product: 2,
                window_id: 1,
                held_by: 1,
            }],
            activities: vec![fresco_protocol::WmWindowActivity {
                uid: 50001,
                window_id: 1,
                f6_active: true,
                slot_fps: 60,
                high_cadence: true,
            }],
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 4480, h: 1440 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(RecSink(Arc::clone(&sent))),
        );
        let seat_dir = std::env::temp_dir().join(format!("forum-wm-gm-seat-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&seat_dir);
        let seat_file = seat_dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();
        wm.seat_path = Some(seat_s.clone());

        let m0 = mon(0, 10, 0, 1920, 1080);
        let m1 = fresco_protocol::WmOutput { refresh_mhz: 120_000, ..mon(1, 20, 1920, 2560, 1440) };
        wm.set_outputs(&mut conn, vec![m0, m1]).unwrap();
        wm.home.insert(1, 20);
        wm.home.insert(2, 10);
        wm.home.insert(3, 20);
        wm.focus_intent = Some(1);
        wm.reconcile(&mut conn).unwrap();

        // 1. Default stacked layout fills work area on mon 1, NOT true fullscreen -> no auto lease!
        let t0 = Instant::now();
        let st = wm.sync_game_mode(&mut conn, t0).unwrap();
        assert!(!st.active, "default stacked layout must NOT auto-trigger Game Mode");
        assert!(sent.lock().unwrap().is_empty());
        // Before Game Mode, Hud pins to primary (mon 0: x < 1920).
        let layout_pre = conn.declared.as_ref().unwrap();
        assert!(slot(layout_pre, 8).unwrap().x < 1920);

        // 2. Toggle true fullscreen (zoom) on surface 1 (on mon 1) -> auto-acquires lease for output_id = 1!
        wm.toggle_zoom(&mut conn).unwrap();
        let st = wm.sync_game_mode(&mut conn, t0 + Duration::from_millis(10)).unwrap();
        assert!(st.active && !st.manual && st.surface_id == 1 && st.output_id == 1);
        assert_eq!(wm.hud_output, Some(1));
        match sent.lock().unwrap().last() {
            Some(crate::game_mode::WmFrame::Acquire(req)) => {
                assert_eq!((req.surface_id, req.focused_uid, req.output_id, req.target_period_us), (1, 50001, 1, 8_333));
            }
            other => panic!("expected Acquire, got {other:?}"),
        }

        // Hud (8) and Notification (9) now target output 1 (x >= 1920), rendering OVER fullscreen game (1),
        // while Tier U1 surface (2) on monitor 0 stays rendered and occluded surface (3) on monitor 1 is gated!
        let l = conn.declared.as_ref().unwrap();
        let r_hud = slot(l, 8).expect("Hud placed on output 1");
        let r_toast = slot(l, 9).expect("Notification placed on output 1");
        assert!(r_hud.x >= 1920 && r_hud.w > 0 && r_hud.h > 0, "Hud on monitor 1: {r_hud:?}");
        assert!(r_toast.x >= 1920 && r_toast.w > 0 && r_toast.h > 0, "Toast on monitor 1: {r_toast:?}");
        let renders = |id| conn.rendering.iter().find(|r| r.surface_id == id).map(|r| r.rendering);
        assert_eq!(renders(1), Some(true), "fullscreen game renders");
        assert_eq!(renders(8), Some(true), "Hud pill renders on output_id");
        assert_eq!(renders(9), Some(true), "Toast renders on output_id");
        assert_eq!(renders(2), Some(true), "Tier U1 2nd-monitor window stays rendered");
        assert_eq!(renders(3), Some(false), "occluded doc on game monitor is gated");

        // 3. Verify per-monitor occlusion isolation even if monitor rects overlap.
        let overlapped = WmDeclareLayoutPayload {
            slots: vec![
                WmSlot { surface_id: 1, rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, layer: 0 },
                WmSlot { surface_id: 2, rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, layer: 5 },
            ],
            focus: 1,
            focus_cause: 0,
        };
        let dec = wm.rendering_decisions_for_monitors(&overlapped, &conn.surfaces, &[m0, m1]);
        assert!(dec.iter().find(|r| r.surface_id == 2).unwrap().rendering, "monitor 0 occlusion must not gate monitor 1");

        // 4. Locking the seat revokes immediately!
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(&seat_s), Some("alice")).unwrap();
        let st = wm.sync_game_mode(&mut conn, t0 + Duration::from_millis(50)).unwrap();
        assert!(!st.active && wm.hud_output.is_none());
        assert!(matches!(sent.lock().unwrap().last(), Some(crate::game_mode::WmFrame::Revoke { .. })));

        // Unlock, test forum-ctl hook & Space switch immediate revoke.
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(&seat_s), None).unwrap();
        let r = handle_intent(&mut wm, &mut conn, Intent::GameMode { action: forum_ctl::GameModeCommand::On });
        assert!(matches!(r, Reply::GameMode { active: true, manual: true, surface_id: 1, output_id: 1 }));
        wm.switch_space(&mut conn, 1).unwrap();
        assert!(!wm.game_mode.status().active && wm.hud_output.is_none());

        let _ = std::fs::remove_dir_all(&seat_dir);
    }

    #[test]
    fn seat_unlock_check_fails_closed_on_missing_oversized_and_malformed_files() {
        let dir = std::env::temp_dir().join(format!("forum-wm-seat-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let active = dir.join("active-session");
        let active_s = active.to_string_lossy().to_string();
        let locked = portcullis_peer::seat::locked_path(&active_s);

        // 1. Missing active-session -> fail closed.
        assert!(!is_seat_unlocked_at(&active_s));

        // 2. Empty or malformed active-session -> fail closed.
        std::fs::write(&active, "").unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        std::fs::write(&active, "alice\nbob\n").unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        std::fs::write(&active, "../root").unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        std::fs::write(&active, "a".repeat(300)).unwrap();
        assert!(!is_seat_unlocked_at(&active_s));

        // 3. Valid active-session + missing lock -> unlocked.
        portcullis_peer::seat::set_active_at(&active_s, "alice").unwrap();
        assert!(is_seat_unlocked_at(&active_s));

        // 4. Matching lock -> locked; stale other-user lock -> unlocked; empty -> unlocked.
        portcullis_peer::seat::set_locked_at(&locked, Some("alice")).unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        portcullis_peer::seat::set_locked_at(&locked, Some("bob")).unwrap();
        assert!(is_seat_unlocked_at(&active_s));
        std::fs::write(&locked, "").unwrap();
        assert!(is_seat_unlocked_at(&active_s));

        // 5. Malformed or oversized lock file -> fail closed.
        std::fs::write(&locked, "alice\nbob\n").unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        std::fs::write(&locked, "invalid user!").unwrap();
        assert!(!is_seat_unlocked_at(&active_s));
        std::fs::write(&locked, "x".repeat(300)).unwrap();
        assert!(!is_seat_unlocked_at(&active_s));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hud_pill_lifecycle_dismissal_no_focus_steal_and_live_config_reload() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Clone)]
        struct OkSink(Arc<Mutex<Vec<crate::game_mode::WmFrame>>>);
        impl crate::game_mode::ModeramenSink for OkSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                self.0.lock().unwrap().push(frame.clone());
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusLost { lease_id } => crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusRegained { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::Revoke { lease_id } => crate::game_mode::WmReply::Revoked { lease_id: *lease_id },
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-hud-pill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_uid: 50001, owner_app: "org.atrium.game".into(), ..surf(1, WmRole::Document) },
                WmSurfaceInfo { min_size: (280, 36), ..surf(8, WmRole::Hud) },
            ],
            pads: vec![fresco_protocol::WmPad {
                device_id: 1,
                name: "Pad".into(),
                vendor: 1,
                product: 2,
                window_id: 1,
                held_by: 1,
            }],
            activities: vec![fresco_protocol::WmWindowActivity {
                uid: 50001,
                window_id: 1,
                f6_active: true,
                slot_fps: 60,
                high_cadence: true,
            }],
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 4480, h: 1440 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(OkSink(Arc::clone(&sent))),
        );
        wm.seat_path = Some(seat_s);
        wm.hud_pill_surface = Some(8);
        let m0 = mon(0, 10, 0, 1920, 1080);
        let m1 = mon(1, 20, 1920, 2560, 1440);
        wm.set_outputs(&mut conn, vec![m0, m1]).unwrap();
        wm.home.insert(1, 20);
        wm.focus_intent = Some(1);
        wm.toggle_zoom(&mut conn).unwrap();

        // 1. Activate Game Mode -> HUD pill emitted on output 1, placed above game without stealing focus.
        let t0 = Instant::now();
        let st = wm.sync_game_mode(&mut conn, t0).unwrap();
        assert!(st.active && st.output_id == 1);
        assert_eq!(wm.hud_pill_output, Some(1));
        assert_eq!(
            conn.hud_pills.last().copied(),
            Some(crate::game_mode::HudPillState {
                visible: true,
                active: true,
                text: crate::game_mode::HUD_PILL_ACTIVE_TEXT,
                output_id: 1,
                non_focusable: true,
                remaining_ms: crate::game_mode::HUD_PILL_DURATION.as_millis() as u64,
            })
        );
        let l_on = conn.declared.as_ref().unwrap();
        assert_eq!(l_on.focus, 1, "HUD pill must not steal focus on activate");
        assert!(slot(l_on, 8).unwrap().x >= 1920);
        assert_eq!(wm.focus_click(&mut conn, 8).unwrap(), None, "clicking WmRole::Hud must never steal focus");

        // 2. After 2 s dismissal timer -> pill hides and disappears from fullscreen layout so direct scanout resumes cleanly.
        let t_dismiss = t0 + crate::game_mode::HUD_PILL_DURATION;
        let st2 = wm.sync_game_mode(&mut conn, t_dismiss).unwrap();
        assert!(st2.active);
        assert!(wm.hud_pill_output.is_none());
        assert!(!conn.hud_pills.last().unwrap().visible);
        let l_clean = conn.declared.as_ref().unwrap();
        assert!(slot(l_clean, 8).is_none(), "dismissed pill omitted from fullscreen slots for direct scanout");
        assert_eq!(l_clean.slots.len(), 1);
        assert_eq!(
            conn.rendering.iter().find(|r| r.surface_id == 8).map(|r| r.rendering),
            Some(false)
        );

        // 3. Toggle off via `Super+G` -> "Game Mode off" pill targets output 1 for 2 s, then dismisses cleanly.
        let t_off = t_dismiss + Duration::from_millis(100);
        let st_off = wm.toggle_game_mode(&mut conn, t_off).unwrap();
        assert!(!st_off.active);
        assert!(wm.hud_output.is_none());
        assert_eq!(wm.hud_pill_output, Some(1));
        let off_pill = conn.hud_pills.last().unwrap();
        assert!(off_pill.visible && !off_pill.active && off_pill.non_focusable);
        assert_eq!(off_pill.text, crate::game_mode::HUD_PILL_OFF_TEXT);
        assert_eq!(off_pill.output_id, 1);
        assert!(slot(conn.declared.as_ref().unwrap(), 8).unwrap().x >= 1920);

        let t_off_done = t_off + crate::game_mode::HUD_PILL_DURATION;
        wm.sync_game_mode(&mut conn, t_off_done).unwrap();
        assert!(wm.hud_pill_output.is_none());
        assert!(!conn.hud_pills.last().unwrap().visible);
        assert!(slot(conn.declared.as_ref().unwrap(), 8).is_none());

        // 4. Live config update via `apply_game_mode_config` updates policy & auto_detect without restart.
        let policy = std::collections::HashMap::from([(
            "org.atrium.game".into(),
            crate::game_mode::AppGameModePolicy::Always,
        )]);
        wm.apply_game_mode_config(false, true, policy, std::collections::HashSet::new());
        assert!(!wm.game_mode_auto_detect && wm.game_mode_hud);
        // `Always` activates even after manual suppression clears on new focus.
        wm.focus_intent = Some(1);
        conn.surfaces[0].surface_id = 11;
        wm.home.insert(11, 20);
        wm.focus_intent = Some(11);
        wm.zoomed = Some(11);
        let st_always = wm.sync_game_mode(&mut conn, t_off_done + Duration::from_millis(50)).unwrap();
        assert!(st_always.active && st_always.surface_id == 11);

        // Live reload flips app policy to `Never` -> immediately revokes active lease.
        let never = std::collections::HashMap::from([(
            "org.atrium.game".into(),
            crate::game_mode::AppGameModePolicy::Never,
        )]);
        wm.apply_game_mode_config(false, false, never, std::collections::HashSet::new());
        let st_never = wm.sync_game_mode(&mut conn, t_off_done + Duration::from_millis(100)).unwrap();
        assert!(!st_never.active);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn perf_hud_shows_only_with_game_mode_hud_and_active_lease_and_clears_for_direct_scanout() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Clone)]
        struct OkSink(Arc<Mutex<Vec<crate::game_mode::WmFrame>>>);
        impl crate::game_mode::ModeramenSink for OkSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                self.0.lock().unwrap().push(frame.clone());
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusLost { lease_id } => crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusRegained { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::Revoke { lease_id } => crate::game_mode::WmReply::Revoked { lease_id: *lease_id },
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-wm-perf-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();
        let tele = dir.join("stutter-stats.json");
        std::fs::write(
            &tele,
            r#"{"class":"gpu_workload_bound","frame_stats":{"frames_per_sec":120.0,"frame_p99_9_ms":9.2,"total_vblanks":240,"missed_vblanks":0}}"#,
        )
        .unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_uid: 50001, owner_app: "org.atrium.game".into(), ..surf(1, WmRole::Document) },
                WmSurfaceInfo { min_size: (320, 28), ..surf(8, WmRole::Hud) },
            ],
            pads: vec![fresco_protocol::WmPad {
                device_id: 1,
                name: "Pad".into(),
                vendor: 1,
                product: 2,
                window_id: 1,
                held_by: 1,
            }],
            activities: vec![fresco_protocol::WmWindowActivity {
                uid: 50001,
                window_id: 1,
                f6_active: true,
                slot_fps: 120,
                high_cadence: true,
            }],
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 4480, h: 1440 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(OkSink(Arc::clone(&sent))),
        );
        wm.seat_path = Some(seat_s.clone());
        wm.telemetry_path = tele.clone();
        wm.hud_pill_surface = Some(8);
        let m0 = mon(0, 10, 0, 1920, 1080);
        let m1 = mon(1, 20, 1920, 2560, 1440);
        wm.set_outputs(&mut conn, vec![m0, m1]).unwrap();
        wm.home.insert(1, 20);
        wm.focus_intent = Some(1);
        wm.toggle_zoom(&mut conn).unwrap();

        // 1. Default (`game_mode_hud == false`): after 2 s activation pill expires, perf HUD stays hidden and direct scanout has 1 slot.
        let t0 = Instant::now();
        assert!(wm.sync_game_mode(&mut conn, t0).unwrap().active);
        let t_past_pill = t0 + crate::game_mode::HUD_PILL_DURATION;
        assert!(wm.sync_game_mode(&mut conn, t_past_pill).unwrap().active);
        assert!(!wm.perf_hud.visible);
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);

        // 2. Flip `game_mode_hud = true` while Game Mode is active -> single-line perf HUD shows on output 1, non-focusable.
        wm.apply_game_mode_config(true, true, std::collections::HashMap::new(), std::collections::HashSet::new());
        wm.sync_perf_hud_state_at(&mut conn, t_past_pill).unwrap();
        assert!(wm.perf_hud.visible && wm.perf_hud.non_focusable && wm.perf_hud.output_id == 1);
        assert_eq!(wm.perf_hud.text, "GM \u{00b7} 120 fps \u{00b7} p99 9.2 ms \u{00b7} workload-bound");
        assert_eq!(conn.perf_huds.last().unwrap(), &wm.perf_hud);
        assert!(slot(conn.declared.as_ref().unwrap(), 8).unwrap().x >= 1920);
        assert_eq!(wm.focus_click(&mut conn, 8).unwrap(), None);

        // 3. Turn `game_mode_hud = false` live -> perf HUD clears immediately & restores 1-slot direct scanout.
        wm.apply_game_mode_config(true, false, std::collections::HashMap::new(), std::collections::HashSet::new());
        wm.sync_perf_hud_state_at(&mut conn, t_past_pill).unwrap();
        assert!(!wm.perf_hud.visible);
        assert!(!conn.perf_huds.last().unwrap().visible);
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);

        // 4. Re-enable `game_mode_hud = true`, then lock seat -> perf HUD clears immediately.
        wm.apply_game_mode_config(true, true, std::collections::HashMap::new(), std::collections::HashSet::new());
        wm.sync_perf_hud_state_at(&mut conn, t_past_pill).unwrap();
        assert!(wm.perf_hud.visible);
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(&seat_s), Some("alice")).unwrap();
        assert!(!wm.sync_game_mode(&mut conn, t_past_pill + Duration::from_millis(50)).unwrap().active);
        assert!(!wm.perf_hud.visible);
        assert!(!conn.perf_huds.last().unwrap().visible);

        // 5. Unlock, re-enable via `toggle_game_mode`, then toggle off -> perf HUD clears immediately once Game Mode turns off.
        portcullis_peer::seat::set_locked_at(&portcullis_peer::seat::locked_path(&seat_s), None).unwrap();
        assert!(wm.toggle_game_mode(&mut conn, t_past_pill + Duration::from_millis(100)).unwrap().active);
        assert!(wm.perf_hud.visible);
        assert!(!wm.toggle_game_mode(&mut conn, t_past_pill + Duration::from_millis(150)).unwrap().active);
        assert!(!wm.perf_hud.visible);
        assert!(!conn.perf_huds.last().unwrap().visible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_activation_declares_newly_created_hud_surface_after_sync() {
        use std::time::Instant;

        struct GrantSink;
        impl crate::game_mode::ModeramenSink for GrantSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id }
                    | crate::game_mode::WmFrame::FocusRegained { lease_id } => {
                        crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::FocusLost { lease_id } => {
                        crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::Revoke { lease_id } => {
                        crate::game_mode::WmReply::Revoked { lease_id: *lease_id }
                    }
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-first-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let mut conn = MockConn {
            surfaces: vec![WmSurfaceInfo {
                owner_uid: 50010,
                owner_app: "org.atrium.game".into(),
                ..surf(1, WmRole::Document)
            }],
            spawn_hud_on_sync: Some(WmSurfaceInfo {
                min_size: (280, 36),
                ..surf(77, WmRole::Hud)
            }),
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(GrantSink),
        );
        wm.seat_path = Some(seat_s);
        let m0 = mon(0, 10, 0, 1920, 1080);
        wm.set_outputs(&mut conn, vec![m0]).unwrap();
        wm.reconcile(&mut conn).unwrap();
        // Reset declared layout prior to Game Mode activation; no WmRole::Hud exists yet.
        conn.declared = None;
        assert!(!conn.surfaces.iter().any(|s| s.role == WmRole::Hud));

        let t0 = Instant::now();
        let st = wm.set_game_mode(&mut conn, true, t0).unwrap();
        assert!(st.active && st.manual);

        let declared = conn
            .declared
            .as_ref()
            .expect("first activation must call declare_layout with newly spawned WmRole::Hud");
        assert_eq!(declared.focus, 1, "new HUD pill must not steal focus");
        assert!(
            slot(declared, 77).is_some(),
            "newly spawned WmRole::Hud surface 77 must be placed on first activation"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_and_set_game_mode_while_seat_locked_keeps_perf_hud_hidden() {
        use std::time::{Duration, Instant};

        struct GrantSink;
        impl crate::game_mode::ModeramenSink for GrantSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id }
                    | crate::game_mode::WmFrame::FocusRegained { lease_id } => {
                        crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::FocusLost { lease_id } => {
                        crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::Revoke { lease_id } => {
                        crate::game_mode::WmReply::Revoked { lease_id: *lease_id }
                    }
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-locked-hud-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        let lock_file = portcullis_peer::seat::locked_path(&seat_s);
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let mut conn = MockConn {
            surfaces: vec![WmSurfaceInfo {
                owner_uid: 50010,
                owner_app: "org.atrium.game".into(),
                ..surf(1, WmRole::Document)
            }],
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(GrantSink),
        );
        wm.seat_path = Some(seat_s);
        wm.game_mode_hud = true;
        wm.set_outputs(&mut conn, vec![mon(1, 10, 0, 1920, 1080)]).unwrap();
        wm.reconcile(&mut conn).unwrap();

        // Activate while unlocked -> Perf HUD becomes visible.
        let t0 = Instant::now();
        assert!(wm.set_game_mode(&mut conn, true, t0).unwrap().active);
        assert!(wm.perf_hud.visible);

        // Lock seat -> calling toggle_game_mode or set_game_mode(true) revokes/refuses & hides Perf HUD.
        std::fs::write(&lock_file, "alice\n").unwrap();
        let st_toggle = wm.toggle_game_mode(&mut conn, t0 + Duration::from_millis(50)).unwrap();
        assert!(!st_toggle.active);
        assert!(!wm.perf_hud.visible);
        assert!(!conn.perf_huds.last().unwrap().visible);

        let st_set = wm.set_game_mode(&mut conn, true, t0 + Duration::from_millis(100)).unwrap();
        assert!(!st_set.active);
        assert!(!wm.perf_hud.visible);
        assert!(!conn.perf_huds.last().unwrap().visible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_focused_to_space_revokes_leased_surface_immediately() {
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        struct TrackingSink(Arc<Mutex<Vec<crate::game_mode::WmFrame>>>);
        impl crate::game_mode::ModeramenSink for TrackingSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                self.0.lock().unwrap().push(frame.clone());
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id }
                    | crate::game_mode::WmFrame::FocusRegained { lease_id } => {
                        crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::FocusLost { lease_id } => {
                        crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id }
                    }
                    crate::game_mode::WmFrame::Revoke { lease_id } => {
                        crate::game_mode::WmReply::Revoked { lease_id: *lease_id }
                    }
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-move-space-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_uid: 50010, owner_app: "org.atrium.game".into(), ..surf(1, WmRole::Document) },
                WmSurfaceInfo { owner_uid: 50011, owner_app: "org.atrium.other".into(), ..surf(2, WmRole::Document) },
            ],
            ..Default::default()
        };

        let mut wm = Wm::new_with_moderamen(
            Screen { rect: WmRect { x: 0, y: 0, w: 1920, h: 1080 }, bar_h: 38, dock_h: 0, scale_milli: 1000 },
            Box::new(TrackingSink(Arc::clone(&sent))),
        );
        wm.seat_path = Some(seat_s);
        wm.game_mode_hud = true;
        wm.set_outputs(&mut conn, vec![mon(1, 10, 0, 1920, 1080)]).unwrap();
        wm.assignment.insert(1, 0);
        wm.assignment.insert(2, 1);

        // Focus surface 1 on space 0 and activate Game Mode on surface 1.
        wm.focus_intent = Some(1);
        wm.reconcile(&mut conn).unwrap();
        let t0 = Instant::now();
        assert!(wm.set_game_mode(&mut conn, true, t0).unwrap().active);
        assert!(wm.perf_hud.visible);
        assert_eq!(wm.game_mode.status().surface_id, 1);

        // Move focused non-leased surface? First test moving a *different* space's focus:
        // switch to space 1? Wait: switching space revokes; test moving surface 2 while surface 1
        // is leased on space 0 (put surface 2 on space 0 and focus surface 2 via focus_intent
        // WITHOUT running sync_game_mode so surface 1 is still active lease).
        wm.assignment.insert(2, 0);
        wm.focus_intent = Some(2);
        assert_eq!(wm.move_focused_to_space(&mut conn, 1).unwrap(), Some(2));
        assert!(
            wm.game_mode.status().active && wm.game_mode.status().surface_id == 1,
            "moving a different surface must leave surface 1 lease intact"
        );
        assert!(!matches!(sent.lock().unwrap().last(), Some(crate::game_mode::WmFrame::Revoke { .. })));

        // Now move the leased surface 1 itself to space 1 -> must revoke immediately inside move_focused_to_space.
        wm.focus_intent = Some(1);
        assert_eq!(wm.move_focused_to_space(&mut conn, 1).unwrap(), Some(1));
        assert!(!wm.game_mode.status().active, "moving leased surface must revoke immediately");
        assert!(!wm.perf_hud.visible);
        assert!(matches!(sent.lock().unwrap().last(), Some(crate::game_mode::WmFrame::Revoke { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn super_tab_escapes_zoomed_fullscreen_and_restores_on_return() {
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Document),
                surf(2, WmRole::Document),
                surf(9, WmRole::Chrome),
            ],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        // Zoom doc 2 while starting with focus_intent = None.
        wm.zoomed = Some(2);
        wm.focus_intent = None;
        wm.reconcile(&mut conn).unwrap();
        let l0 = conn.declared.as_ref().unwrap();
        assert_eq!(l0.focus, 2);
        assert_eq!(l0.slots.len(), 1, "chrome is gated while zoomed");

        // First Super+Tab from focus_intent = None escapes zoomed doc 2 -> doc 1 + chrome.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(1));
        let l1 = conn.declared.as_ref().unwrap();
        assert_eq!(l1.focus, 1);
        assert!(slot(l1, 9).is_some(), "chrome Bar/Dock restored on Super+Tab away");
        assert!(
            conn.rendering.iter().any(|r| r.surface_id == 9 && r.rendering),
            "chrome un-gated on Super+Tab away"
        );
        assert_eq!(wm.zoomed, Some(2), "zoom intent remains remembered on the space");

        // Second Super+Tab cycles back to doc 2 and re-enters zoomed fullscreen.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(2));
        let l2 = conn.declared.as_ref().unwrap();
        assert_eq!(l2.focus, 2);
        assert_eq!(l2.slots.len(), 1, "zoomed fullscreen + chrome gating restored on return");
    }

    #[test]
    fn super_tab_and_activate_escape_app_claimed_fullscreen_and_restore_on_return() {
        let mut conn = MockConn {
            surfaces: vec![
                surf(1, WmRole::Document),
                WmSurfaceInfo { full_screen_on: 10, ..surf(2, WmRole::Document) },
                surf(9, WmRole::Chrome),
            ],
            outputs: vec![mon(0, 10, 0, 1920, 1080)],
            ..Default::default()
        };
        let mut wm = Wm::new(screen());
        let outs = conn.outputs.clone();
        wm.set_outputs(&mut conn, outs).unwrap();
        wm.focus_intent = None;
        wm.reconcile(&mut conn).unwrap();
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2);
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);

        // Super+Tab escapes app-claimed fullscreen doc 2 -> doc 1 + chrome.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(1));
        let l1 = conn.declared.as_ref().unwrap();
        assert_eq!(l1.focus, 1);
        assert!(slot(l1, 9).is_some(), "chrome restored when Super+Tab escapes app fullscreen");

        // Super+Tab back restores app-claimed fullscreen.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(2));
        assert_eq!(conn.declared.as_ref().unwrap().focus, 2);
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);

        // Programmatic activate(1) also escapes, and activate(2) restores.
        assert_eq!(wm.activate(&mut conn, 1).unwrap(), Some(1));
        assert!(slot(conn.declared.as_ref().unwrap(), 9).is_some());
        assert_eq!(wm.activate(&mut conn, 2).unwrap(), Some(2));
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);
    }

    #[test]
    fn space_switch_preserves_zoom_per_space_and_restores_on_return() {
        use std::collections::{HashMap, HashSet};
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        #[derive(Clone)]
        struct CaptureSink(Arc<Mutex<Vec<crate::game_mode::WmFrame>>>);
        impl crate::game_mode::ModeramenSink for CaptureSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                self.0.lock().unwrap().push(frame.clone());
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusLost { lease_id } => crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusRegained { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::Revoke { lease_id } => crate::game_mode::WmReply::Revoked { lease_id: *lease_id },
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-space-zoom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_app: "org.atrium.game".into(), owner_uid: 50001, ..surf(1, WmRole::Document) },
                surf(2, WmRole::Document),
                surf(9, WmRole::Chrome),
            ],
            outputs: vec![mon(0, 10, 0, 1920, 1080)],
            ..Default::default()
        };
        let mut wm = Wm::new_with_moderamen(screen(), Box::new(CaptureSink(Arc::clone(&sent))));
        wm.seat_path = Some(seat_s);
        let outs = conn.outputs.clone();
        wm.set_outputs(&mut conn, outs).unwrap();
        wm.assignment.insert(1, 0);
        wm.assignment.insert(2, 1);
        wm.apply_game_mode_config(
            true,
            false,
            HashMap::from([("org.atrium.game".into(), crate::game_mode::AppGameModePolicy::Always)]),
            HashSet::new(),
        );

        // Zoom doc 1 on space 0 and acquire Game Mode.
        wm.focus_intent = Some(1);
        assert!(wm.toggle_zoom(&mut conn).unwrap());
        assert_eq!(wm.zoomed, Some(1));
        assert_eq!(conn.declared.as_ref().unwrap().slots.len(), 1);
        let t0 = Instant::now();
        assert!(wm.sync_game_mode(&mut conn, t0).unwrap().active);

        // Switch to space 1 -> regular desktop with chrome + doc 2, and Game Mode revoked.
        wm.switch_space(&mut conn, 1).unwrap();
        assert_eq!(wm.active, 1);
        assert_eq!(wm.zoomed, None);
        assert!(!wm.game_mode.status().active, "space switch revokes Game Mode");
        assert!(matches!(sent.lock().unwrap().last(), Some(crate::game_mode::WmFrame::Revoke { .. })));
        let l1 = conn.declared.as_ref().unwrap();
        assert_eq!(l1.focus, 2);
        assert!(slot(l1, 9).is_some(), "chrome renders on space 1");

        // Switch back to space 0 -> doc 1 zoom and fullscreen layout restore automatically.
        wm.switch_space(&mut conn, 0).unwrap();
        assert_eq!(wm.active, 0);
        assert_eq!(wm.zoomed, Some(1));
        let l0 = conn.declared.as_ref().unwrap();
        assert_eq!(l0.focus, 1);
        assert_eq!(l0.slots.len(), 1, "doc 1 fullscreen restored on return to space 0");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn super_tab_away_from_spanned_zoom_ends_span_and_restores_on_return() {
        let mut conn = MockConn {
            surfaces: vec![surf(1, WmRole::Document), surf(2, WmRole::Document)],
            ..Default::default()
        };
        let mut wm = Wm::new(Screen {
            rect: WmRect { x: 0, y: 0, w: 3840, h: 1080 },
            bar_h: 24,
            dock_h: 48,
            scale_milli: 1000,
        });
        let mons = vec![mon(0, 10, 0, 1920, 1080), mon(1, 11, 1920, 1920, 1080)];
        conn.outputs = mons.clone();
        wm.set_outputs(&mut conn, mons).unwrap();
        wm.set_span_group(&mut conn, &[0, 1], 40, 0).unwrap();
        wm.focus_new(&mut conn, 1).unwrap();
        assert!(wm.toggle_zoom(&mut conn).unwrap());
        assert_eq!(wm.span_groups().1, 1);
        assert_eq!(conn.spans.last().unwrap().members, vec![10, 11]);

        // Super+Tab away ends the span and reveals doc 2 normally.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(2));
        assert_eq!(wm.span_groups().1, 0, "span ends while Super+Tab focused doc 2");
        assert_eq!(conn.spans.last().unwrap().members, Vec::<u64>::new());
        let l_away = conn.declared.as_ref().unwrap();
        assert_eq!(l_away.focus, 2);

        // Super+Tab back restores the spanned zoom.
        assert_eq!(wm.cycle_focus(&mut conn).unwrap(), Some(1));
        assert_eq!(wm.span_groups().1, 1, "span re-requested when returning to doc 1");
        assert_eq!(conn.spans.last().unwrap().members, vec![10, 11]);
        assert_eq!(
            slot(conn.declared.as_ref().unwrap(), 1),
            Some(WmRect { x: 0, y: 0, w: 3880, h: 1080 })
        );
    }

    #[test]
    fn space_switch_declares_layout_before_revoking_game_mode() {
        use std::collections::{HashMap, HashSet};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Clone)]
        struct OrderedSink(Arc<Mutex<Vec<&'static str>>>);
        impl crate::game_mode::ModeramenSink for OrderedSink {
            fn send(&mut self, frame: &crate::game_mode::WmFrame) -> io::Result<Option<crate::game_mode::WmReply>> {
                let tag = match frame {
                    crate::game_mode::WmFrame::Acquire(_) => "acquire",
                    crate::game_mode::WmFrame::Heartbeat { .. } => "heartbeat",
                    crate::game_mode::WmFrame::FocusLost { .. } => "focus_lost",
                    crate::game_mode::WmFrame::FocusRegained { .. } => "focus_regained",
                    crate::game_mode::WmFrame::Revoke { .. } => "revoke",
                };
                self.0.lock().unwrap().push(tag);
                Ok(Some(match frame {
                    crate::game_mode::WmFrame::Acquire(r) => crate::game_mode::WmReply::Granted {
                        lease_id: r.lease_id,
                        owner: "alice".into(),
                        jail_name: "app-game".into(),
                        jail_gen: 1,
                    },
                    crate::game_mode::WmFrame::Heartbeat { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusLost { lease_id } => crate::game_mode::WmReply::FocusDebounce { lease_id: *lease_id },
                    crate::game_mode::WmFrame::FocusRegained { lease_id } => crate::game_mode::WmReply::HeartbeatOk { lease_id: *lease_id },
                    crate::game_mode::WmFrame::Revoke { lease_id } => crate::game_mode::WmReply::Revoked { lease_id: *lease_id },
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!("forum-wm-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat_file = dir.join("active-session");
        let seat_s = seat_file.to_string_lossy().to_string();
        portcullis_peer::seat::set_active_at(&seat_s, "alice").unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let mut conn = MockConn {
            surfaces: vec![
                WmSurfaceInfo { owner_app: "org.atrium.game".into(), owner_uid: 50001, ..surf(1, WmRole::Document) },
                surf(2, WmRole::Document),
                surf(9, WmRole::Chrome),
            ],
            outputs: vec![mon(0, 10, 0, 1920, 1080)],
            declare_log: Some(Arc::clone(&events)),
            ..Default::default()
        };
        let mut wm = Wm::new_with_moderamen(screen(), Box::new(OrderedSink(Arc::clone(&events))));
        wm.seat_path = Some(seat_s);
        let outs = conn.outputs.clone();
        wm.set_outputs(&mut conn, outs).unwrap();
        wm.assignment.insert(1, 0);
        wm.assignment.insert(2, 1);
        wm.apply_game_mode_config(
            true,
            false,
            HashMap::from([("org.atrium.game".into(), crate::game_mode::AppGameModePolicy::Always)]),
            HashSet::new(),
        );

        wm.focus_intent = Some(1);
        assert!(wm.toggle_zoom(&mut conn).unwrap());
        let t0 = Instant::now();
        assert!(wm.sync_game_mode(&mut conn, t0).unwrap().active);

        // 1. switch_space must declare the new layout before sending WmFrame::Revoke.
        events.lock().unwrap().clear();
        wm.switch_space(&mut conn, 1).unwrap();
        assert!(!wm.game_mode.status().active);
        let log = events.lock().unwrap().clone();
        let dec_pos = log.iter().position(|&e| e == "declare_layout").expect("declare_layout logged");
        let rev_pos = log.iter().position(|&e| e == "revoke").expect("revoke logged");
        assert!(dec_pos < rev_pos, "expected declare_layout before revoke, got {log:?}");

        // 2. activate() across spaces also declares layout before revoking Game Mode.
        wm.switch_space(&mut conn, 0).unwrap();
        assert!(wm.sync_game_mode(&mut conn, t0 + Duration::from_secs(1)).unwrap().active);
        events.lock().unwrap().clear();
        assert_eq!(wm.activate(&mut conn, 2).unwrap(), Some(2));
        assert!(!wm.game_mode.status().active);
        let log2 = events.lock().unwrap().clone();
        let dec2 = log2.iter().position(|&e| e == "declare_layout").expect("declare_layout logged");
        let rev2 = log2.iter().position(|&e| e == "revoke").expect("revoke logged");
        assert!(dec2 < rev2, "expected declare_layout before revoke on activate, got {log2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

}

/// How far (logical px) a three- or four-finger swipe must travel, mostly
/// sideways, to switch space.
pub const SWIPE_SWITCH_PX: f32 = 120.0;

/// The space a finished horizontal swipe switches to (atrium-input.md
/// §5.3): fingers moving left bring in the space to the right, as
/// content follows the fingers. `None` for a short or mostly vertical
/// swipe, or past either end.
pub fn swipe_space(active: usize, count: usize, dx: f32, dy: f32) -> Option<usize> {
    if !(dx.abs() >= SWIPE_SWITCH_PX && dx.abs() > 2.0 * dy.abs()) {
        return None;
    }
    let ws = if dx < 0.0 { active.checked_add(1)? } else { active.checked_sub(1)? };
    (ws < count).then_some(ws)
}

#[cfg(test)]
mod swipe_tests {
    use super::swipe_space;

    #[test]
    fn swipes_switch_one_space() {
        assert_eq!(swipe_space(1, 4, -200.0, 10.0), Some(2));
        assert_eq!(swipe_space(1, 4, 200.0, 10.0), Some(0));
        assert_eq!(swipe_space(0, 4, 200.0, 0.0), None);
        assert_eq!(swipe_space(3, 4, -200.0, 0.0), None);
        assert_eq!(swipe_space(1, 4, -60.0, 0.0), None);
        assert_eq!(swipe_space(1, 4, -200.0, 150.0), None);
    }
}

/// Super+A for the dock's Applications view (forum.md §6.1): forum-ctl
/// connections that asked `WaitAppsKey`, answered `Ack` at the next press.
pub mod apps_key {
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    /// At most this many waiting connections; the oldest go first (a dock
    /// asks again after each answer, so more than a couple is a leak).
    pub const MAX_WAITERS: usize = 4;

    static WAITERS: Mutex<Vec<UnixStream>> = Mutex::new(Vec::new());

    /// Keep `s` until the next press.
    pub fn park(s: UnixStream) {
        let mut w = WAITERS.lock().unwrap();
        if w.len() >= MAX_WAITERS {
            w.remove(0);
        }
        w.push(s);
    }

    /// The person pressed Super+A: answer every waiting connection.
    /// Returns how many were told.
    pub fn fire() -> usize {
        let waiting = std::mem::take(&mut *WAITERS.lock().unwrap());
        let Ok(bytes) = forum_ctl::encode(&forum_ctl::Reply::Ack) else { return 0 };
        waiting.into_iter().filter_map(|mut s| forum_ctl::write_frame(&mut s, &bytes).ok()).count()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_press_answers_each_waiter_once() {
            let (a, mut a_peer) = UnixStream::pair().unwrap();
            let (b, mut b_peer) = UnixStream::pair().unwrap();
            park(a);
            park(b);
            assert_eq!(fire(), 2);
            for p in [&mut a_peer, &mut b_peer] {
                let r: forum_ctl::Reply = forum_ctl::decode(&forum_ctl::read_frame(p).unwrap()).unwrap();
                assert_eq!(r, forum_ctl::Reply::Ack);
            }
            // Answered and dropped: the next press tells nobody.
            assert_eq!(fire(), 0);
        }
    }
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn screen_work_area_tiling_and_grow_to_min_bounds() {
        let s = Screen {
            rect: WmRect { x: 0, y: 0, w: 1920, h: 100 },
            bar_h: 200,
            dock_h: 200,
            scale_milli: 2000,
        };
        let wa = safe_work_area(s);
        assert!(wa.h == 0 && wa.w == 1920);

        let big_wa = WmRect { x: 0, y: 32, w: 1920, h: 1000 };
        let c0 = safe_tile_column(big_wa, 0, 3);
        let c1 = safe_tile_column(big_wa, 1, 3);
        let c2 = safe_tile_column(big_wa, 2, 3);
        assert_eq!(c0.w + c1.w + c2.w, 1920);
        assert_eq!(c2.x + c2.w, 1920);

        let grown = safe_grow_to_min(
            WmRect { x: 5000, y: -200, w: -10, h: 50 },
            (400, 300),
            WmRect { x: 0, y: 32, w: 1000, h: 800 },
            false,
        );
        assert!(grown.w >= 400 && grown.h >= 300);
        assert!(grown.x >= 0 && grown.x + grown.w <= 1000);
        assert!(grown.y >= 32 && grown.y + grown.h <= 832);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_safe_work_area_nonnegative_dims() {
        let s = Screen {
            rect: WmRect {
                x: kani::any(),
                y: kani::any(),
                w: kani::any(),
                h: kani::any(),
            },
            bar_h: kani::any(),
            dock_h: kani::any(),
            scale_milli: kani::any(),
        };
        let wa = safe_work_area(s);
        assert!(wa.w >= 0);
        assert!(wa.h >= 0);
        assert!(wa.x == s.rect.x);
    }

    #[kani::proof]
    fn prove_safe_tile_column_no_overflow_and_bounded_width() {
        let wa = WmRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };
        let n: usize = kani::any();
        let i: usize = kani::any();
        kani::assume(n >= 2 && n <= 8 && i < n);
        kani::assume(wa.w > 0 && wa.h > 0);
        kani::assume(wa.x.checked_add(wa.w).is_some());
        let col = safe_tile_column(wa, i, n);
        assert!(col.w >= 0);
        assert!(col.x >= wa.x);
        assert!(col.x.saturating_add(col.w) <= wa.x + wa.w);
    }

    #[kani::proof]
    fn prove_safe_grow_to_min_contained_no_panic() {
        let r = WmRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };
        let wa = WmRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };
        let min = (kani::any(), kani::any());
        let keep_right: bool = kani::any();
        kani::assume(wa.w >= 0 && wa.h >= 0);
        kani::assume(wa.x.checked_add(wa.w).is_some());
        kani::assume(wa.y.checked_add(wa.h).is_some());
        let g = safe_grow_to_min(r, min, wa, keep_right);
        assert!(g.w >= 0 && g.w <= wa.w);
        assert!(g.h >= 0 && g.h <= wa.h);
        assert!(g.x >= wa.x && g.x + g.w <= wa.x + wa.w);
        assert!(g.y >= wa.y && g.y + g.h <= wa.y + wa.h);
    }
}
