//! Shared Atrium OS Wizard Widgets (`docs/spec/conditor.md` §7.4,
//! `docs/design/atrium-visual-language.md` §17).
//!
//! Four reusable, token-pure widgets built strictly on `pergola::theme::Semantic`
//! tokens (zero `palette::*`, zero hardcoded hex/RGB, zero `10 pt` Sans, pinned
//! to the `<= 7` chrome font atlas pages: `ICONS` 14/16/20, `SANS` 11/13/15,
//! `MONO` 13; zero `accent_fill` CTA chrome):
//!
//! - [`StepRail`]: Vertical `176–200 px` wizard progress rail supporting
//!   [`StepState::{Pending, Active, Completed, Warning, Locked}`], click-to-jump
//!   for completed/available steps, active-install locking, and keyboard
//!   `Up`/`Down`/`Enter` navigation.
//! - [`HardwareCheckRow`]: Compact `36 px` hardware probe row with `16 pt`
//!   Phosphor category glyph, `13 pt` title, `MONO 13 pt` technical summary,
//!   Semantic status pill with paired icon (`Ready`, `Safe Mode`, `Not Found`,
//!   `Error`), and optional expandable `MONO 13 pt` detail drawer.
//! - [`PartitionBar`]: Lightweight `28 px` proportional disk partition bar
//!   emitted directly as `Node::Rect`s (`< 40` ops) with `16 px` minimum sliver
//!   clamping (so a `512 MiB` ESP on a `2 TiB` disk stays visible and
//!   clickable), single-bar and stacked Before/After comparison modes, semantic
//!   partition kinds, tooltips, active selection highlight, and optional
//!   drag-resize handle synced to a `Mutable<u64>`.
//! - [`RecoveryKeyCard`]: Elevated `LOCK_KEY` card displaying a 6×5 Crockford
//!   base-32 recovery key in `font::MONO` `13 pt` Semibold with reveal/mask
//!   toggle (`EYE`/`EYE_SLASH`), checksum badge (`SEAL_CHECK`/`WARNING`),
//!   Copy / Save-to-USB / Print action callbacks, and a built-in confirmation
//!   gate (`Checkbox` or 5-char group verification input).

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::interaction::DragPhase;
use pergola::node::{Node, NodeId, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Semantic, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, Check, Checkbox, TextField};
use pergola::Color;

use crate::header::truncate_to_width;

// ────────────────────────────────────────────────────────────────────────────
// Shared constants & helpers
// ────────────────────────────────────────────────────────────────────────────

/// Default width of [`StepRail`] at `1280×720` (`200 px`).
pub const STEP_RAIL_WIDTH: f32 = 200.0;
/// Compact width of [`StepRail`] at `1024×768` (`176 px`).
pub const STEP_RAIL_COMPACT_WIDTH: f32 = 176.0;
/// Height of one step row inside [`StepRail`] (`38 px`).
pub const STEP_RAIL_ROW_H: f32 = 38.0;

/// Collapsed height of [`HardwareCheckRow`] (`36 px`).
pub const HARDWARE_ROW_H: f32 = 36.0;
const HARDWARE_DETAIL_LINE_H: f32 = 18.0;

/// Standard height of one bar track inside [`PartitionBar`] (`28 px`).
pub const PARTITION_BAR_H: f32 = 28.0;
/// Minimum rendered width of any non-empty partition segment (`16 px`),
/// ensuring small partitions (e.g. a `512 MiB` ESP on a `2 TiB` disk) remain
/// visible and clickable.
pub const PARTITION_MIN_SLIVER_PX: f32 = 16.0;

const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Composites a translucent semantic tint over an opaque semantic surface.
#[inline]
fn tint_over(fg: Color, alpha: f32, base: Color) -> Color {
    fg.with_alpha(alpha).over(base)
}

#[inline]
fn inflate(r: Rect, d: f32) -> Rect {
    Rect::new(r.x() - d, r.y() - d, r.w() + 2.0 * d, r.h() + 2.0 * d)
}

/// Emits the invariant §14.1 focus halo & ring (transparent until focused).
fn focus_ring_nodes(ctx: &mut Ctx, r: Rect, rad: f32) -> (NodeId, NodeId) {
    let halo = ctx.add(Node::Rect {
        rect: inflate(r, 3.0),
        fill: Color::TRANSPARENT,
        radius: rad + 3.0,
    });
    let ring = ctx.add(Node::Rect {
        rect: inflate(r, 1.0),
        fill: Color::TRANSPARENT,
        radius: rad + 1.0,
    });
    (halo, ring)
}

fn light_focus_ring(ctx: &mut Ctx, (halo, ring): (NodeId, NodeId)) {
    let t = ctx.theme;
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(halo) {
        *fill = t.accent_bg();
    }
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(ring) {
        *fill = t.focus_ring();
    }
}

/// Formats a byte count using compact binary IEC units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_bytes_binary(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * KIB;
    const GIB: f64 = 1024.0 * MIB;
    const TIB: f64 = 1024.0 * GIB;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1} TiB", b / TIB)
    } else if b >= GIB {
        let v = b / GIB;
        if (v - v.round()).abs() < 0.05 {
            format!("{:.0} GiB", v.round())
        } else {
            format!("{v:.1} GiB")
        }
    } else if b >= MIB {
        format!("{:.0} MiB", (b / MIB).round())
    } else if b >= KIB {
        format!("{:.0} KiB", (b / KIB).round())
    } else {
        format!("{bytes} B")
    }
}

// ────────────────────────────────────────────────────────────────────────────
// 1. StepRail
// ────────────────────────────────────────────────────────────────────────────

/// Visual and interaction state of a step in [`StepRail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    /// Upcoming step that has not been reached yet.
    Pending,
    /// Currently displayed step (`2 px accent_mark` bar + `bg_elevated`).
    Active,
    /// Completed step (`CHECK_CIRCLE` in `success_fg`), clickable to revisit.
    Completed,
    /// Step requiring attention (`WARNING` in `warning_fg`), clickable to inspect.
    Warning,
    /// Step locked against navigation (e.g. during active disk writes).
    Locked,
}

impl StepState {
    /// Returns whether a step in this state accepts click/keyboard jumps.
    pub fn is_navigable(self, allow_pending_jump: bool) -> bool {
        match self {
            Self::Active | Self::Completed | Self::Warning => true,
            Self::Pending => allow_pending_jump,
            Self::Locked => false,
        }
    }
}

/// One step entry in [`StepRail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepItem {
    pub label: String,
    pub subtitle: Option<String>,
    pub state: StepState,
}

impl StepItem {
    pub fn new(label: impl Into<String>, state: StepState) -> Self {
        Self {
            label: label.into(),
            subtitle: None,
            state,
        }
    }

    pub fn subtitle(mut self, text: impl Into<String>) -> Self {
        let s = text.into();
        if !s.is_empty() {
            self.subtitle = Some(s);
        }
        self
    }
}

/// Persistent reactive state for [`StepRail`].
#[derive(Clone)]
pub struct StepRailState {
    /// Currently active step index.
    pub active: Mutable<usize>,
    /// Keyboard-highlighted step index prior to `Enter` confirmation.
    pub highlighted: Mutable<Option<usize>>,
    /// Global rail lock (set `true` during non-interruptible install execution).
    pub locked: Mutable<bool>,
}

impl StepRailState {
    pub fn new(initial_active: usize) -> Self {
        Self {
            active: Mutable::new(initial_active),
            highlighted: Mutable::new(None),
            locked: Mutable::new(false),
        }
    }

    pub fn with_dirty(initial_active: usize, dirty: Arc<AtomicBool>) -> Self {
        Self {
            active: Mutable::with_dirty(initial_active, dirty.clone()),
            highlighted: Mutable::with_dirty(None, dirty.clone()),
            locked: Mutable::with_dirty(false, dirty),
        }
    }

    /// Constructs state sharing the app dirty flag of an existing `active` cell.
    pub fn from_mutable(active: Mutable<usize>) -> Self {
        let highlighted = active.sibling(None);
        let locked = active.sibling(false);
        Self {
            active,
            highlighted,
            locked,
        }
    }

    pub fn active(&self) -> usize {
        self.active.get()
    }

    pub fn set_active(&self, idx: usize) {
        self.active.set(idx);
        self.highlighted.set(None);
    }

    pub fn is_locked(&self) -> bool {
        self.locked.get()
    }

    pub fn set_locked(&self, locked: bool) {
        self.locked.set(locked);
        if locked {
            self.highlighted.set(None);
        }
    }

    /// Handles `Up`, `Down`, `Home`, `End`, `Enter`, and `Space` navigation on
    /// `steps`. Returns `Some(idx)` when a step jump is confirmed.
    pub fn handle_key(
        &self,
        ev: &Event,
        steps: &[StepItem],
        allow_pending_jump: bool,
    ) -> Option<usize> {
        if self.is_locked() || steps.is_empty() {
            return None;
        }
        let Event::Key {
            kind,
            key,
            chars,
            modifiers,
        } = ev
        else {
            return None;
        };
        if !kind.pressed() {
            return None;
        }
        let is_space = *key == Key::Char && chars == " " && !modifiers.ctrl && !modifiers.meta;
        match key {
            Key::Down => {
                if let Some(next) = self.next_navigable(steps, 1, allow_pending_jump) {
                    self.highlighted.set(Some(next));
                }
                None
            }
            Key::Up => {
                if let Some(prev) = self.next_navigable(steps, -1, allow_pending_jump) {
                    self.highlighted.set(Some(prev));
                }
                None
            }
            Key::Home => {
                if let Some(first) = steps
                    .iter()
                    .position(|s| s.state.is_navigable(allow_pending_jump))
                {
                    self.highlighted.set(Some(first));
                }
                None
            }
            Key::End => {
                if let Some(last) = steps
                    .iter()
                    .rposition(|s| s.state.is_navigable(allow_pending_jump))
                {
                    self.highlighted.set(Some(last));
                }
                None
            }
            Key::Enter if *kind == KeyEventKind::Down => {
                self.commit_highlight(steps, allow_pending_jump)
            }
            _ if is_space && *kind == KeyEventKind::Down => {
                self.commit_highlight(steps, allow_pending_jump)
            }
            _ => None,
        }
    }

    fn commit_highlight(&self, steps: &[StepItem], allow_pending_jump: bool) -> Option<usize> {
        let target = self
            .highlighted
            .get()
            .unwrap_or_else(|| self.active.get().min(steps.len().saturating_sub(1)));
        let item = steps.get(target)?;
        if !item.state.is_navigable(allow_pending_jump) {
            return None;
        }
        self.active.set(target);
        self.highlighted.set(None);
        Some(target)
    }

    fn next_navigable(
        &self,
        steps: &[StepItem],
        dir: isize,
        allow_pending_jump: bool,
    ) -> Option<usize> {
        let len = steps.len();
        if len == 0 {
            return None;
        }
        let start = self
            .highlighted
            .get()
            .unwrap_or_else(|| self.active.get().min(len - 1));
        for offset in 1..=len {
            let idx = if dir >= 0 {
                (start + offset) % len
            } else {
                (start + len - (offset % len)) % len
            };
            if steps[idx].state.is_navigable(allow_pending_jump) {
                return Some(idx);
            }
        }
        None
    }
}

impl Default for StepRailState {
    fn default() -> Self {
        Self::new(0)
    }
}

/// Vertical `176–200 px` wizard progress rail (`docs/spec/conditor.md` §7.4).
pub struct StepRail {
    pub state: StepRailState,
    pub rect: Rect,
    pub steps: Vec<StepItem>,
    pub header: Option<String>,
    pub allow_pending_jump: bool,
    pub locked: bool,
    on_select: Option<Rc<dyn Fn(usize)>>,
}

impl StepRail {
    pub fn new(state: StepRailState, rect: Rect, steps: Vec<StepItem>) -> Self {
        let r = if rect.w() > 0.0 {
            rect
        } else {
            Rect::new(rect.x(), rect.y(), STEP_RAIL_WIDTH, rect.h())
        };
        Self {
            state,
            rect: r,
            steps,
            header: None,
            allow_pending_jump: false,
            locked: false,
            on_select: None,
        }
    }

    /// Uses the `176 px` compact rail width for `1024×768` viewports.
    pub fn compact(mut self) -> Self {
        self.rect.size.w = STEP_RAIL_COMPACT_WIDTH;
        self
    }

    /// Optional uppercase section header above the step list (`11 pt` XS Semibold).
    pub fn header(mut self, title: impl Into<String>) -> Self {
        let s = title.into();
        if !s.is_empty() {
            self.header = Some(s);
        }
        self
    }

    /// Permits clicking or jumping ahead to [`StepState::Pending`] steps.
    pub fn allow_pending_jump(mut self, allow: bool) -> Self {
        self.allow_pending_jump = allow;
        self
    }

    /// Locks the entire rail (suppresses clicks and keyboard navigation during
    /// active installation).
    pub fn locked(mut self, locked: bool) -> Self {
        self.locked = locked;
        self
    }

    /// Callback invoked when the user clicks or activates a navigable step.
    pub fn on_select(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }
}

impl View for StepRail {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let r = self.rect;
        if r.w() <= 0.0 || r.h() <= 0.0 {
            return;
        }

        let rail_locked = self.locked || self.state.is_locked();

        // Rail surface (`bg_surface`) + 1 px right hairline (`border_default`).
        ctx.add(Node::Rect {
            rect: r,
            fill: t.bg_surface(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(r.x() + r.w() - stroke::DEFAULT, r.y(), stroke::DEFAULT, r.h()),
            fill: t.border_default(),
            radius: 0.0,
        });

        let pad_x = space::XS;
        let mut y = r.y() + space::SM;

        if let Some(hdr) = &self.header {
            let upper = hdr.to_uppercase();
            let hdr_st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Semibold,
                color: t.text_tertiary(),
            };
            let max_w = (r.w() - 2.0 * pad_x - stroke::DEFAULT).max(1.0);
            let disp = truncate_to_width(&upper, &hdr_st, max_w);
            let m = Node::measure_text(&disp, &hdr_st);
            ctx.add(Node::Text {
                rect: Rect::new(r.x() + pad_x + 4.0, y, m.w, m.h),
                content: disp,
                style: hdr_st,
            });
            y += m.h + space::XS;
        }

        let active_idx = self.state.active();
        let highlighted_idx = if rail_locked {
            None
        } else {
            self.state.highlighted.get()
        };
        let row_w = (r.w() - 2.0 * pad_x - stroke::DEFAULT).max(1.0);
        let steps_for_key = self.steps.clone();

        for (idx, item) in self.steps.iter().enumerate() {
            let effective_state = if idx == active_idx && item.state != StepState::Locked {
                StepState::Active
            } else if rail_locked {
                StepState::Locked
            } else {
                item.state
            };

            let is_active = effective_state == StepState::Active;
            let is_highlighted = highlighted_idx == Some(idx) && !is_active;
            let clickable = !rail_locked && effective_state.is_navigable(self.allow_pending_jump);

            let row_r = Rect::new(r.x() + pad_x, y, row_w, STEP_RAIL_ROW_H);

            // Invariant node structure per step row:
            //   focus halo + ring -> row_hit -> accent_bar + badge_bg + badge_text + label
            let ring = focus_ring_nodes(ctx, row_r, radius::XS);
            let row_hit = ctx.add(Node::Rect {
                rect: row_r,
                fill: Color::TRANSPARENT,
                radius: radius::XS,
            });

            let hov = clickable && ctx.is_hovered(row_hit);
            let prs = clickable && ctx.is_pressed(row_hit);
            let row_bg = if is_active {
                t.bg_elevated()
            } else if is_highlighted {
                t.selection_bg()
            } else if prs {
                t.state_pressed().over(t.bg_surface())
            } else if hov {
                t.state_hover().over(t.bg_surface())
            } else {
                Color::TRANSPARENT
            };
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row_hit) {
                *fill = row_bg;
            }
            if clickable && ctx.is_focus_visible(row_hit) {
                light_focus_ring(ctx, ring);
            }

            // 2 px left accent_mark indicator (transparent when inactive for stable NodeIds).
            ctx.tree.insert(
                Some(row_hit),
                Node::Rect {
                    rect: Rect::new(row_r.x() + 2.0, row_r.y() + 6.0, 2.0, row_r.h() - 12.0),
                    fill: if is_active {
                        t.accent_mark()
                    } else {
                        Color::TRANSPARENT
                    },
                    radius: 1.0,
                },
            );

            // Step status badge (20x20 slot).
            let badge_sz = 20.0;
            let badge_x = row_r.x() + 10.0;
            let badge_y = row_r.y() + (row_r.h() - badge_sz) * 0.5;
            let badge_bg_fill = match effective_state {
                StepState::Active => t.accent_bg(),
                StepState::Pending => t.bg_canvas(),
                StepState::Completed | StepState::Warning | StepState::Locked => Color::TRANSPARENT,
            };
            ctx.tree.insert(
                Some(row_hit),
                Node::Rect {
                    rect: Rect::new(badge_x, badge_y, badge_sz, badge_sz),
                    fill: badge_bg_fill,
                    radius: radius::PILL,
                },
            );

            let (badge_content, badge_style) = match effective_state {
                StepState::Completed => (
                    phosphor::CHECK_CIRCLE.to_string(),
                    TextStyle {
                        family: font::ICONS.into(),
                        size: 16.0,
                        weight: Weight::Regular,
                        color: t.success_fg(),
                    },
                ),
                StepState::Warning => (
                    phosphor::WARNING.to_string(),
                    TextStyle {
                        family: font::ICONS.into(),
                        size: 16.0,
                        weight: Weight::Regular,
                        color: t.warning_fg(),
                    },
                ),
                StepState::Locked => (
                    phosphor::LOCK_SIMPLE.to_string(),
                    TextStyle {
                        family: font::ICONS.into(),
                        size: 14.0,
                        weight: Weight::Regular,
                        color: t.text_disabled(),
                    },
                ),
                StepState::Active => (
                    (idx + 1).to_string(),
                    TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Semibold,
                        color: t.accent_fg(),
                    },
                ),
                StepState::Pending => (
                    (idx + 1).to_string(),
                    TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Medium,
                        color: t.text_tertiary(),
                    },
                ),
            };
            let bm = Node::measure_text(&badge_content, &badge_style);
            ctx.tree.insert(
                Some(row_hit),
                Node::Text {
                    rect: Rect::new(
                        badge_x + (badge_sz - bm.w) * 0.5,
                        badge_y + (badge_sz - bm.h) * 0.5,
                        bm.w,
                        bm.h,
                    ),
                    content: badge_content,
                    style: badge_style,
                },
            );

            // Step label (13 pt SANS) + optional subtitle (11 pt SANS).
            let text_x = badge_x + badge_sz + space::XS;
            let text_max_w = (row_r.x() + row_r.w() - space::XS - text_x).max(1.0);
            let lbl_style = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: match effective_state {
                    StepState::Active => Weight::Semibold,
                    StepState::Completed | StepState::Warning => Weight::Medium,
                    StepState::Pending | StepState::Locked => Weight::Regular,
                },
                color: match effective_state {
                    StepState::Active | StepState::Completed | StepState::Warning => {
                        t.text_primary()
                    }
                    StepState::Pending => t.text_secondary(),
                    StepState::Locked => t.text_disabled(),
                },
            };
            let disp_lbl = truncate_to_width(&item.label, &lbl_style, text_max_w);
            let lm = Node::measure_text(&disp_lbl, &lbl_style);

            if let Some(sub) = &item.subtitle {
                let sub_style = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Regular,
                    color: if effective_state == StepState::Locked {
                        t.text_disabled()
                    } else {
                        t.text_tertiary()
                    },
                };
                let disp_sub = truncate_to_width(sub, &sub_style, text_max_w);
                let sm = Node::measure_text(&disp_sub, &sub_style);
                let total_h = lm.h + 1.0 + sm.h;
                let top_y = row_r.y() + (row_r.h() - total_h) * 0.5;
                ctx.tree.insert(
                    Some(row_hit),
                    Node::Text {
                        rect: Rect::new(text_x, top_y, lm.w, lm.h),
                        content: disp_lbl,
                        style: lbl_style,
                    },
                );
                ctx.tree.insert(
                    Some(row_hit),
                    Node::Text {
                        rect: Rect::new(text_x, top_y + lm.h + 1.0, sm.w, sm.h),
                        content: disp_sub,
                        style: sub_style,
                    },
                );
            } else {
                ctx.tree.insert(
                    Some(row_hit),
                    Node::Text {
                        rect: Rect::new(
                            text_x,
                            row_r.y() + (row_r.h() - lm.h) * 0.5,
                            lm.w,
                            lm.h,
                        ),
                        content: disp_lbl,
                        style: lbl_style,
                    },
                );
            }

            if clickable {
                let st_click = self.state.clone();
                let cb_click = self.on_select.clone();
                ctx.on_click(row_hit, move || {
                    st_click.set_active(idx);
                    if let Some(cb) = &cb_click {
                        cb(idx);
                    }
                });
                ctx.focusable(row_hit);

                let st_key = self.state.clone();
                let cb_key = self.on_select.clone();
                let steps_k = steps_for_key.clone();
                let allow_p = self.allow_pending_jump;
                ctx.on_key(row_hit, move |ev| {
                    if let Some(chosen) = st_key.handle_key(ev, &steps_k, allow_p) {
                        if let Some(cb) = &cb_key {
                            cb(chosen);
                        }
                    }
                });
            }

            y += STEP_RAIL_ROW_H + space::XXS;
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// 2. HardwareCheckRow
// ────────────────────────────────────────────────────────────────────────────

/// Semantic status of a hardware probe row in [`HardwareCheckRow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareStatus {
    /// Hardware verified and fully supported (`CHECK_CIRCLE` in `success_fg`).
    Ready,
    /// Working in conservative/safe mode (`WARNING` in `warning_fg`).
    SafeMode,
    /// Optional device absent (`INFO` in `text_tertiary`).
    NotFound,
    /// Blocking hardware error (`WARNING_OCTAGON` in `danger_fg`).
    Error,
}

impl HardwareStatus {
    pub const fn default_label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::SafeMode => "Safe Mode",
            Self::NotFound => "Not Found",
            Self::Error => "Error",
        }
    }

    pub const fn icon(self) -> char {
        match self {
            Self::Ready => phosphor::CHECK_CIRCLE,
            Self::SafeMode => phosphor::WARNING,
            Self::NotFound => phosphor::INFO,
            Self::Error => phosphor::WARNING_OCTAGON,
        }
    }

    pub fn fg(self, t: Semantic) -> Color {
        match self {
            Self::Ready => t.success_fg(),
            Self::SafeMode => t.warning_fg(),
            Self::NotFound => t.text_tertiary(),
            Self::Error => t.danger_fg(),
        }
    }

    pub fn pill_bg(self, t: Semantic) -> Color {
        match self {
            Self::Ready => tint_over(t.success_fg(), 0.08, t.bg_canvas()),
            Self::SafeMode => tint_over(t.warning_fg(), 0.08, t.bg_canvas()),
            Self::NotFound => t.bg_surface(),
            Self::Error => tint_over(t.danger_fg(), 0.08, t.bg_canvas()),
        }
    }
}

/// Compact `36 px` hardware probe row with optional expandable `MONO 13 pt`
/// detail drawer (`docs/spec/conditor.md` §7.4).
pub struct HardwareCheckRow {
    pub rect: Rect,
    pub icon: char,
    pub title: String,
    pub summary: String,
    pub status: HardwareStatus,
    pub status_label: Option<String>,
    pub details: Vec<String>,
    expanded: Option<Mutable<bool>>,
    on_toggle: Option<Rc<dyn Fn(bool)>>,
}

impl HardwareCheckRow {
    pub fn new(
        icon: char,
        title: impl Into<String>,
        summary: impl Into<String>,
        status: HardwareStatus,
    ) -> Self {
        Self {
            rect: Rect::new(0.0, 0.0, 600.0, HARDWARE_ROW_H),
            icon,
            title: title.into(),
            summary: summary.into(),
            status,
            status_label: None,
            details: Vec::new(),
            expanded: None,
            on_toggle: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.rect.size.w = w.max(120.0);
        self
    }

    /// Overrides the default status pill text (e.g. `"Tier M"`, `"Offline OK"`).
    pub fn status_label(mut self, label: impl Into<String>) -> Self {
        let s = label.into();
        if !s.is_empty() {
            self.status_label = Some(s);
        }
        self
    }

    /// Enables the expandable `MONO 13 pt` detail drawer backed by `expanded`.
    pub fn expandable(mut self, expanded: Mutable<bool>, details: Vec<String>) -> Self {
        self.expanded = Some(expanded);
        self.details = details;
        self
    }

    pub fn on_toggle(mut self, f: impl Fn(bool) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(f));
        self
    }

    /// Current rendered height (`36 px` collapsed; expands cleanly when open).
    pub fn height_px(&self) -> f32 {
        let is_open = self.expanded.as_ref().is_some_and(|e| e.get());
        if is_open && !self.details.is_empty() {
            HARDWARE_ROW_H
                + stroke::DEFAULT
                + space::XS * 2.0
                + self.details.len() as f32 * HARDWARE_DETAIL_LINE_H
        } else {
            HARDWARE_ROW_H
        }
    }
}

impl View for HardwareCheckRow {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let w = self.rect.w();
        if w <= 0.0 {
            return;
        }
        let x0 = self.rect.x();
        let y0 = self.rect.y();
        let is_expandable = self.expanded.is_some();
        let is_open = self.expanded.as_ref().is_some_and(|e| e.get());
        let total_h = self.height_px();

        // Card outer border (`border_default`) + elevated inner fill (`bg_elevated`).
        let card_r = Rect::new(x0, y0, w, total_h);
        let ring = focus_ring_nodes(ctx, Rect::new(x0, y0, w, HARDWARE_ROW_H), radius::SM);
        ctx.add(Node::Rect {
            rect: card_r,
            fill: t.border_default(),
            radius: radius::SM,
        });
        ctx.add(Node::Rect {
            rect: inflate(card_r, -stroke::DEFAULT),
            fill: t.bg_elevated(),
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });

        // Header interactive hit row (`36 px`).
        let hdr_r = Rect::new(
            x0 + stroke::DEFAULT,
            y0 + stroke::DEFAULT,
            (w - 2.0 * stroke::DEFAULT).max(1.0),
            (HARDWARE_ROW_H - 2.0 * stroke::DEFAULT).max(1.0),
        );
        let row_hit = ctx.add(Node::Rect {
            rect: hdr_r,
            fill: Color::TRANSPARENT,
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });
        let hov = is_expandable && ctx.is_hovered(row_hit);
        let prs = is_expandable && ctx.is_pressed(row_hit);
        if prs {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row_hit) {
                *fill = t.state_pressed().over(t.bg_elevated());
            }
        } else if hov {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row_hit) {
                *fill = t.state_hover().over(t.bg_elevated());
            }
        }
        if is_expandable && ctx.is_focus_visible(row_hit) {
            light_focus_ring(ctx, ring);
        }

        // Right-aligned semantic status pill (icon 14 pt + label 11 pt XS Semibold).
        let pill_fg = self.status.fg(t);
        let pill_bg = self.status.pill_bg(t);
        let pill_txt = self
            .status_label
            .as_deref()
            .unwrap_or_else(|| self.status.default_label());
        let pill_ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: pill_fg,
        };
        let pill_lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: pill_fg,
        };
        let pill_ic_s = self.status.icon().to_string();
        let pim = Node::measure_text(&pill_ic_s, &pill_ic_st);
        let plm = Node::measure_text(pill_txt, &pill_lbl_st);
        let pill_h = 22.0;
        let pill_w = (space::XS + pim.w + space::XXS + plm.w + space::XS).ceil();
        let pill_x = hdr_r.x() + hdr_r.w() - space::XS - pill_w;
        let pill_y = hdr_r.y() + (hdr_r.h() - pill_h) * 0.5;
        ctx.tree.insert(
            Some(row_hit),
            Node::Rect {
                rect: Rect::new(pill_x, pill_y, pill_w, pill_h),
                fill: pill_bg,
                radius: radius::PILL,
            },
        );
        ctx.tree.insert(
            Some(row_hit),
            Node::Text {
                rect: Rect::new(
                    pill_x + space::XS,
                    pill_y + (pill_h - pim.h) * 0.5,
                    pim.w,
                    pim.h,
                ),
                content: pill_ic_s,
                style: pill_ic_st,
            },
        );
        ctx.tree.insert(
            Some(row_hit),
            Node::Text {
                rect: Rect::new(
                    pill_x + space::XS + pim.w + space::XXS,
                    pill_y + (pill_h - plm.h) * 0.5,
                    plm.w,
                    plm.h,
                ),
                content: pill_txt.to_string(),
                style: pill_lbl_st,
            },
        );

        // Left side: optional caret (14 pt), category icon (16 pt), title (13 pt), MONO summary (13 pt).
        let mut lx = hdr_r.x() + space::XS;
        if is_expandable {
            let caret = if is_open {
                phosphor::CARET_DOWN
            } else {
                phosphor::CARET_RIGHT
            };
            let caret_st = TextStyle {
                family: font::ICONS.into(),
                size: 14.0,
                weight: Weight::Regular,
                color: t.text_tertiary(),
            };
            let caret_s = caret.to_string();
            let cm = Node::measure_text(&caret_s, &caret_st);
            ctx.tree.insert(
                Some(row_hit),
                Node::Text {
                    rect: Rect::new(lx, hdr_r.y() + (hdr_r.h() - cm.h) * 0.5, cm.w, cm.h),
                    content: caret_s,
                    style: caret_st,
                },
            );
            lx += cm.w + space::XXS;
        }

        let cat_st = TextStyle {
            family: font::ICONS.into(),
            size: 16.0,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let cat_s = self.icon.to_string();
        let cat_m = Node::measure_text(&cat_s, &cat_st);
        ctx.tree.insert(
            Some(row_hit),
            Node::Text {
                rect: Rect::new(lx, hdr_r.y() + (hdr_r.h() - cat_m.h) * 0.5, cat_m.w, cat_m.h),
                content: cat_s,
                style: cat_st,
            },
        );
        lx += cat_m.w + space::XS;

        let avail_mid = (pill_x - space::XS - lx).max(1.0);
        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: t.text_primary(),
        };
        let title_cap = (avail_mid * 0.42).clamp(64.0, 180.0).min(avail_mid);
        let disp_title = truncate_to_width(&self.title, &title_st, title_cap);
        let tm = Node::measure_text(&disp_title, &title_st);
        ctx.tree.insert(
            Some(row_hit),
            Node::Text {
                rect: Rect::new(lx, hdr_r.y() + (hdr_r.h() - tm.h) * 0.5, tm.w, tm.h),
                content: disp_title,
                style: title_st,
            },
        );
        lx += tm.w.max(title_cap.min(116.0)) + space::SM;

        let summary_avail = (pill_x - space::SM - lx).max(0.0);
        if summary_avail >= 24.0 && !self.summary.is_empty() {
            let sum_st = TextStyle {
                family: font::MONO.into(),
                size: type_size::SM,
                weight: Weight::Regular,
                color: t.text_secondary(),
            };
            let disp_sum = truncate_to_width(&self.summary, &sum_st, summary_avail);
            let sm = Node::measure_text(&disp_sum, &sum_st);
            ctx.tree.insert(
                Some(row_hit),
                Node::Text {
                    rect: Rect::new(lx, hdr_r.y() + (hdr_r.h() - sm.h) * 0.5, sm.w, sm.h),
                    content: disp_sum,
                    style: sum_st,
                },
            );
        }

        if let Some(exp) = &self.expanded {
            let exp_click = exp.clone();
            let cb_click = self.on_toggle.clone();
            ctx.on_click(row_hit, move || {
                let next = !exp_click.get();
                exp_click.set(next);
                if let Some(cb) = &cb_click {
                    cb(next);
                }
            });
            ctx.focusable(row_hit);

            let exp_key = exp.clone();
            let cb_key = self.on_toggle.clone();
            ctx.on_key(row_hit, move |ev| {
                let Event::Key {
                    kind: KeyEventKind::Down,
                    key,
                    chars,
                    modifiers,
                } = ev
                else {
                    return;
                };
                let is_space =
                    *key == Key::Char && chars == " " && !modifiers.ctrl && !modifiers.meta;
                let next = match key {
                    Key::Enter => Some(!exp_key.get()),
                    Key::Right => Some(true),
                    Key::Left => Some(false),
                    _ if is_space => Some(!exp_key.get()),
                    _ => None,
                };
                if let Some(v) = next {
                    if v != exp_key.get() {
                        exp_key.set(v);
                        if let Some(cb) = &cb_key {
                            cb(v);
                        }
                    }
                }
            });
        }

        // Expanded MONO 13 pt detail drawer.
        if is_open && !self.details.is_empty() {
            let div_y = y0 + HARDWARE_ROW_H;
            ctx.add(Node::Rect {
                rect: Rect::new(
                    x0 + stroke::DEFAULT,
                    div_y,
                    (w - 2.0 * stroke::DEFAULT).max(1.0),
                    stroke::DEFAULT,
                ),
                fill: t.border_default(),
                radius: 0.0,
            });
            let drawer_y = div_y + stroke::DEFAULT;
            let drawer_h = (total_h - HARDWARE_ROW_H - stroke::DEFAULT - stroke::DEFAULT).max(1.0);
            ctx.add(Node::Rect {
                rect: Rect::new(
                    x0 + stroke::DEFAULT,
                    drawer_y,
                    (w - 2.0 * stroke::DEFAULT).max(1.0),
                    drawer_h,
                ),
                fill: t.bg_canvas(),
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            });

            let detail_x = x0 + space::MD;
            let detail_max_w = (w - 2.0 * space::MD).max(1.0);
            let mut ly = drawer_y + space::XS;
            for line in &self.details {
                let st = TextStyle {
                    family: font::MONO.into(),
                    size: type_size::SM,
                    weight: Weight::Regular,
                    color: t.text_secondary(),
                };
                let disp = truncate_to_width(line, &st, detail_max_w);
                let lm = Node::measure_text(&disp, &st);
                ctx.add(Node::Text {
                    rect: Rect::new(
                        detail_x,
                        ly + (HARDWARE_DETAIL_LINE_H - lm.h) * 0.5,
                        lm.w,
                        lm.h,
                    ),
                    content: disp,
                    style: st,
                });
                ly += HARDWARE_DETAIL_LINE_H;
            }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// 3. PartitionBar
// ────────────────────────────────────────────────────────────────────────────

/// Semantic classification of a partition segment inside [`PartitionBar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionKind {
    /// Atrium Tessera root (`brand_bg` + `brand_border`).
    Tessera,
    /// UEFI System Partition (`info_fg` tint + `info_fg` border).
    EfiSystem,
    /// Preserved existing OS partition (`bg_surface` + `border_strong`).
    ExistingOs,
    /// Unallocated free space (`bg_canvas` + `border_default`).
    FreeSpace,
    /// Partition scheduled for erasure (`danger_fg` subtle tint + `danger_fg` border).
    WillErase,
    /// Legacy BIOS boot / UFS `/boot` (`bg_surface` + `border_default`).
    BiosBoot,
}

impl PartitionKind {
    pub fn fill(self, t: Semantic) -> Color {
        match self {
            Self::Tessera => t.brand_bg(),
            Self::EfiSystem => tint_over(t.info_fg(), 0.16, t.bg_elevated()),
            Self::ExistingOs => t.bg_surface(),
            Self::FreeSpace => t.bg_canvas(),
            Self::WillErase => tint_over(t.danger_fg(), 0.14, t.bg_elevated()),
            Self::BiosBoot => t.bg_surface(),
        }
    }

    pub fn border(self, t: Semantic) -> Color {
        match self {
            Self::Tessera => t.brand_border(),
            Self::EfiSystem => t.info_fg(),
            Self::ExistingOs => t.border_strong(),
            Self::FreeSpace => t.border_default(),
            Self::WillErase => t.danger_fg(),
            Self::BiosBoot => t.border_default(),
        }
    }

    pub fn fg(self, t: Semantic) -> Color {
        match self {
            Self::Tessera => t.brand_fg(),
            Self::EfiSystem => t.info_fg(),
            Self::ExistingOs => t.text_primary(),
            Self::FreeSpace => t.text_secondary(),
            Self::WillErase => t.danger_fg(),
            Self::BiosBoot => t.text_secondary(),
        }
    }
}

/// One proportional disk segment displayed in [`PartitionBar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionSegment {
    pub label: String,
    pub size_bytes: u64,
    pub kind: PartitionKind,
    pub detail: Option<String>,
}

impl PartitionSegment {
    pub fn new(label: impl Into<String>, size_bytes: u64, kind: PartitionKind) -> Self {
        Self {
            label: label.into(),
            size_bytes,
            kind,
            detail: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        let s = detail.into();
        if !s.is_empty() {
            self.detail = Some(s);
        }
        self
    }

    fn tooltip_text(&self) -> String {
        let sz = format_bytes_binary(self.size_bytes);
        match &self.detail {
            Some(d) => format!("{} · {} ({d})", self.label, sz),
            None => format!("{} · {}", self.label, sz),
        }
    }
}

/// Computes exact rendered pixel widths for `segments` inside `total_w`,
/// clamping every segment to at least `min_sliver_px` (bounded by
/// `total_w / segments.len()` when very many segments share a narrow bar) while
/// preserving exact `sum(widths) == total_w`.
pub(crate) fn checked_floor_px(total_w: f32, n: usize, min_sliver_px: f32) -> Option<f32> {
    if n == 0 || !total_w.is_finite() || total_w <= 0.0 {
        return None;
    }
    let clean_min = if min_sliver_px.is_finite() { min_sliver_px.max(0.0) } else { 0.0 };
    Some(clean_min.min(total_w / n as f32))
}

pub fn compute_segment_widths(
    segments: &[PartitionSegment],
    total_w: f32,
    min_sliver_px: f32,
) -> Vec<f32> {
    let n = segments.len();
    let Some(floor) = checked_floor_px(total_w, n, min_sliver_px) else {
        return vec![0.0; n];
    };
    let total_bytes: u128 = segments.iter().map(|s| s.size_bytes as u128).sum();
    if total_bytes == 0 {
        return vec![total_w / n as f32; n];
    }

    let mut pinned = vec![false; n];
    let mut widths = vec![0.0_f32; n];
    let mut rem_w = total_w;
    let mut rem_bytes = total_bytes;

    // Iteratively clamp any segment whose proportional width falls below `floor`.
    loop {
        let mut newly_pinned = false;
        if rem_bytes == 0 {
            let unpinned = pinned.iter().filter(|&&p| !p).count();
            if unpinned > 0 {
                let share = (rem_w / unpinned as f32).max(0.0);
                for i in 0..n {
                    if !pinned[i] {
                        widths[i] = share;
                        pinned[i] = true;
                    }
                }
            }
            break;
        }
        for i in 0..n {
            if pinned[i] {
                continue;
            }
            let prop = rem_w * (segments[i].size_bytes as f64 / rem_bytes as f64) as f32;
            if prop < floor {
                widths[i] = floor;
                pinned[i] = true;
                rem_w = (rem_w - floor).max(0.0);
                rem_bytes = rem_bytes.saturating_sub(segments[i].size_bytes as u128);
                newly_pinned = true;
            }
        }
        if !newly_pinned {
            break;
        }
    }

    // Distribute remaining width proportionally to unpinned segments.
    if rem_bytes > 0 {
        for i in 0..n {
            if !pinned[i] {
                widths[i] = rem_w * (segments[i].size_bytes as f64 / rem_bytes as f64) as f32;
            }
        }
    }

    // Absorb any floating-point rounding drift into the widest segment.
    let sum: f32 = widths.iter().sum();
    let drift = total_w - sum;
    if sum.is_finite() && drift.is_finite() && drift.abs() > 1e-4 {
        if let Some((max_idx, _)) = widths
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
        {
            widths[max_idx] = (widths[max_idx] + drift).max(floor);
        }
    }
    widths
}

/// Optional drag-resize handle configuration synced to a `Mutable<u64>` (for
/// Dual-Boot partition shrink synchronized with a `Stepper`).
#[derive(Clone)]
pub struct PartitionResizeConfig {
    /// Segment index to the left of the drag handle (`split_after` and
    /// `split_after + 1` share the split boundary).
    pub split_after: usize,
    /// Shared reactive byte size of segment `split_after`.
    pub value_bytes: Mutable<u64>,
    pub min_bytes: u64,
    pub max_bytes: u64,
    pub step_bytes: u64,
}

impl PartitionResizeConfig {
    pub fn new(
        split_after: usize,
        value_bytes: Mutable<u64>,
        min_bytes: u64,
        max_bytes: u64,
        step_bytes: u64,
    ) -> Self {
        let (lo, hi) = if min_bytes <= max_bytes {
            (min_bytes, max_bytes)
        } else {
            (max_bytes, min_bytes)
        };
        Self {
            split_after,
            value_bytes,
            min_bytes: lo,
            max_bytes: hi,
            step_bytes: step_bytes.max(1),
        }
    }

    fn snap(&self, raw: u64) -> u64 {
        let clamped = raw.clamp(self.min_bytes, self.max_bytes);
        let step = self.step_bytes;
        let offset = clamped.saturating_sub(self.min_bytes);
        let snapped = self
            .min_bytes
            .saturating_add(((offset + step / 2) / step).saturating_mul(step));
        snapped.clamp(self.min_bytes, self.max_bytes)
    }
}

/// Lightweight `28 px` proportional disk partition bar (`docs/spec/conditor.md` §7.4).
///
/// Emits direct `Node::Rect`s (never `Button`s) so each single bar stays well
/// under `40` scene ops while keeping `16 px` minimum sliver clickability,
/// tooltips, active selection highlight, Before/After stacked comparison mode,
/// legend pills, and an optional Dual-Boot drag-resize handle.
pub struct PartitionBar {
    pub rect: Rect,
    pub label: Option<String>,
    pub segments: Vec<PartitionSegment>,
    pub after_label: Option<String>,
    pub after_segments: Option<Vec<PartitionSegment>>,
    pub show_legend: bool,
    pub min_sliver_px: f32,
    selected: Option<Mutable<Option<usize>>>,
    resize: Option<PartitionResizeConfig>,
    on_select: Option<Rc<dyn Fn(usize)>>,
    on_resize: Option<Rc<dyn Fn(u64)>>,
}

impl PartitionBar {
    /// Single-bar partition diagram.
    pub fn new(rect: Rect, segments: Vec<PartitionSegment>) -> Self {
        let r = if rect.h() > 0.0 {
            rect
        } else {
            Rect::new(rect.x(), rect.y(), rect.w(), PARTITION_BAR_H)
        };
        Self {
            rect: r,
            label: None,
            segments,
            after_label: None,
            after_segments: None,
            show_legend: false,
            min_sliver_px: PARTITION_MIN_SLIVER_PX,
            selected: None,
            resize: None,
            on_select: None,
            on_resize: None,
        }
    }

    /// Stacked Before/After comparison diagram (with legend pills enabled by default).
    pub fn before_after(
        rect: Rect,
        before_label: impl Into<String>,
        before_segments: Vec<PartitionSegment>,
        after_label: impl Into<String>,
        after_segments: Vec<PartitionSegment>,
    ) -> Self {
        Self {
            rect,
            label: Some(before_label.into()),
            segments: before_segments,
            after_label: Some(after_label.into()),
            after_segments: Some(after_segments),
            show_legend: true,
            min_sliver_px: PARTITION_MIN_SLIVER_PX,
            selected: None,
            resize: None,
            on_select: None,
            on_resize: None,
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        let s = label.into();
        if !s.is_empty() {
            self.label = Some(s);
        }
        self
    }

    pub fn show_legend(mut self, on: bool) -> Self {
        self.show_legend = on;
        self
    }

    pub fn selected(mut self, selected: Mutable<Option<usize>>) -> Self {
        self.selected = Some(selected);
        self
    }

    pub fn on_select(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }

    /// Attaches an interactive drag-resize split handle synced to `cfg.value_bytes`.
    pub fn resize_handle(mut self, cfg: PartitionResizeConfig) -> Self {
        self.resize = Some(cfg);
        self
    }

    pub fn on_resize(mut self, f: impl Fn(u64) + 'static) -> Self {
        self.on_resize = Some(Rc::new(f));
        self
    }

    /// Total rendered height of this [`PartitionBar`] (including optional
    /// Before/After labels and legend pills).
    pub fn height_px(&self) -> f32 {
        let mut h = 0.0;
        if self.label.is_some() {
            h += 18.0;
        }
        h += PARTITION_BAR_H;
        if self.after_segments.is_some() {
            h += space::XS;
            if self.after_label.is_some() {
                h += 18.0;
            }
            h += PARTITION_BAR_H;
        }
        if self.show_legend {
            h += space::XS + 18.0;
        }
        h
    }

    fn render_track(
        &self,
        ctx: &mut Ctx,
        x0: f32,
        y0: f32,
        w: f32,
        segments: &[PartitionSegment],
        interactive_selection: bool,
        with_resize: bool,
    ) {
        let t = ctx.theme;
        let bar_r = Rect::new(x0, y0, w, PARTITION_BAR_H);

        // Outer track frame (1 rect).
        ctx.add(Node::Rect {
            rect: bar_r,
            fill: t.border_default(),
            radius: radius::XS,
        });

        let inner_x = x0 + stroke::DEFAULT;
        let inner_y = y0 + stroke::DEFAULT;
        let inner_w = (w - 2.0 * stroke::DEFAULT).max(1.0);
        let inner_h = (PARTITION_BAR_H - 2.0 * stroke::DEFAULT).max(1.0);
        let widths = compute_segment_widths(segments, inner_w, self.min_sliver_px);

        let sel_idx = if interactive_selection {
            self.selected.as_ref().and_then(|s| s.get())
        } else {
            None
        };

        let mut sx = inner_x;
        let mut handle_x: Option<f32> = None;

        for (idx, (seg, &sw)) in segments.iter().zip(widths.iter()).enumerate() {
            if sw <= 0.0 {
                continue;
            }
            let seg_r = Rect::new(sx, inner_y, sw, inner_h);
            let is_sel = sel_idx == Some(idx);

            // Direct Node::Rect segment (border rect + inner fill rect, no Button!).
            let seg_hit = ctx.add(Node::Rect {
                rect: seg_r,
                fill: if is_sel {
                    t.accent_mark()
                } else {
                    seg.kind.border(t)
                },
                radius: 2.0,
            });
            let hov = ctx.is_hovered(seg_hit);
            let prs = ctx.is_pressed(seg_hit);
            let base_fill = seg.kind.fill(t);
            let fill = if prs {
                t.state_pressed().over(base_fill)
            } else if hov {
                t.state_hover().over(base_fill)
            } else {
                base_fill
            };

            let inset = if is_sel { 2.0 } else { stroke::DEFAULT };
            let fill_w = (sw - 2.0 * inset).max(1.0);
            let fill_h = (inner_h - 2.0 * inset).max(1.0);
            ctx.tree.insert(
                Some(seg_hit),
                Node::Rect {
                    rect: Rect::new(sx + inset, inner_y + inset, fill_w, fill_h),
                    fill,
                    radius: 1.0,
                },
            );

            // Inline label only when the segment is wide enough to read cleanly.
            if sw >= 48.0 {
                let lbl_st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: if is_sel {
                        Weight::Semibold
                    } else {
                        Weight::Medium
                    },
                    color: seg.kind.fg(t),
                };
                let disp = truncate_to_width(&seg.label, &lbl_st, (sw - 10.0).max(1.0));
                if !disp.is_empty() {
                    let lm = Node::measure_text(&disp, &lbl_st);
                    ctx.tree.insert(
                        Some(seg_hit),
                        Node::Text {
                            rect: Rect::new(
                                sx + (sw - lm.w) * 0.5,
                                inner_y + (inner_h - lm.h) * 0.5,
                                lm.w,
                                lm.h,
                            ),
                            content: disp,
                            style: lbl_st,
                        },
                    );
                }
            }

            if interactive_selection && (self.selected.is_some() || self.on_select.is_some()) {
                let sel_m = self.selected.clone();
                let cb = self.on_select.clone();
                ctx.on_click(seg_hit, move || {
                    if let Some(m) = &sel_m {
                        m.set(Some(idx));
                    }
                    if let Some(f) = &cb {
                        f(idx);
                    }
                });
                ctx.focusable(seg_hit);
            }
            ctx.tooltip(seg_hit, seg.tooltip_text());

            sx += sw;
            if with_resize {
                if let Some(cfg) = &self.resize {
                    if idx == cfg.split_after {
                        handle_x = Some(sx);
                    }
                }
            }
        }

        // Optional Dual-Boot drag-resize split handle synced to Mutable<u64>.
        if let (Some(hx), Some(cfg)) = (handle_x, &self.resize) {
            let (span_px, span_bytes) = if cfg.split_after + 1 < segments.len() {
                let px = (widths[cfg.split_after] + widths[cfg.split_after + 1]).max(1.0);
                let bytes = segments[cfg.split_after]
                    .size_bytes
                    .saturating_add(segments[cfg.split_after + 1].size_bytes);
                (px, bytes)
            } else {
                let bytes = segments
                    .iter()
                    .fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
                (inner_w.max(1.0), bytes)
            };
            let hit_w = 12.0;
            let hit_r = Rect::new(hx - hit_w * 0.5, y0 - 2.0, hit_w, PARTITION_BAR_H + 4.0);
            let handle_hit = ctx.add(Node::Rect {
                rect: hit_r,
                fill: Color::TRANSPARENT,
                radius: radius::XS,
            });
            let hov = ctx.is_hovered(handle_hit);
            let prs = ctx.is_pressed(handle_hit);
            let grip_color = if prs || hov {
                t.accent_fg()
            } else {
                t.accent_mark()
            };
            ctx.tree.insert(
                Some(handle_hit),
                Node::Rect {
                    rect: Rect::new(hx - 2.0, y0 - 1.0, 4.0, PARTITION_BAR_H + 2.0),
                    fill: grip_color,
                    radius: 2.0,
                },
            );

            let cfg_drag = cfg.clone();
            let cb_drag = self.on_resize.clone();
            // Offset of the start of segment `split_after` from `inner_x`.
            let left_prefix_w: f32 = widths.iter().take(cfg.split_after).sum();
            let seg_origin_x = inner_x + left_prefix_w;
            ctx.on_drag(handle_hit, move |phase, pt| {
                if matches!(phase, DragPhase::Start | DragPhase::Move | DragPhase::End)
                    && span_bytes > 0
                {
                    let rel_px = (pt.x - seg_origin_x).clamp(0.0, span_px);
                    let frac = (rel_px as f64 / span_px as f64).clamp(0.0, 1.0);
                    let raw = (frac * span_bytes as f64).round() as u64;
                    let snapped = cfg_drag.snap(raw);
                    if snapped != cfg_drag.value_bytes.get() {
                        cfg_drag.value_bytes.set(snapped);
                        if let Some(f) = &cb_drag {
                            f(snapped);
                        }
                    }
                }
            });

            let cfg_key = cfg.clone();
            let cb_key = self.on_resize.clone();
            ctx.on_key(handle_hit, move |ev| {
                let Event::Key { kind, key, .. } = ev else {
                    return;
                };
                if !kind.pressed() {
                    return;
                }
                let cur = cfg_key.value_bytes.get();
                let next = match key {
                    Key::Left => Some(cfg_key.snap(cur.saturating_sub(cfg_key.step_bytes))),
                    Key::Right => Some(cfg_key.snap(cur.saturating_add(cfg_key.step_bytes))),
                    _ => None,
                };
                if let Some(v) = next {
                    if v != cur {
                        cfg_key.value_bytes.set(v);
                        if let Some(f) = &cb_key {
                            f(v);
                        }
                    }
                }
            });
            ctx.focusable(handle_hit);
            ctx.tooltip(handle_hit, "Drag or use Left/Right arrows to resize");
        }
    }

    fn render_legend(&self, ctx: &mut Ctx, x0: f32, y0: f32, w: f32, segments: &[PartitionSegment]) {
        let t = ctx.theme;
        let mut lx = x0;
        let max_x = x0 + w;
        for seg in segments {
            let txt = format!("{} ({})", seg.label, format_bytes_binary(seg.size_bytes));
            let st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Regular,
                color: t.text_secondary(),
            };
            let m = Node::measure_text(&txt, &st);
            let item_w = 8.0 + space::XXS + m.w + space::SM;
            if lx + item_w > max_x + space::SM && lx > x0 {
                break;
            }
            ctx.add(Node::Rect {
                rect: Rect::new(lx, y0 + 5.0, 8.0, 8.0),
                fill: seg.kind.border(t),
                radius: 2.0,
            });
            ctx.add(Node::Text {
                rect: Rect::new(
                    lx + 8.0 + space::XXS,
                    y0 + (18.0 - m.h) * 0.5,
                    m.w.min((max_x - lx - 12.0).max(1.0)),
                    m.h,
                ),
                content: txt,
                style: st,
            });
            lx += item_w;
        }
    }
}

impl View for PartitionBar {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let x0 = self.rect.x();
        let mut y = self.rect.y();
        let w = self.rect.w();
        if w <= 0.0 {
            return;
        }

        let has_after = self.after_segments.is_some();

        if let Some(lbl) = &self.label {
            let st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Semibold,
                color: t.text_secondary(),
            };
            let disp = truncate_to_width(lbl, &st, w);
            let m = Node::measure_text(&disp, &st);
            ctx.add(Node::Text {
                rect: Rect::new(x0, y + (16.0 - m.h) * 0.5, m.w, m.h),
                content: disp,
                style: st,
            });
            y += 18.0;
        }

        self.render_track(ctx, x0, y, w, &self.segments, !has_after, !has_after);
        y += PARTITION_BAR_H;

        if let Some(after_segs) = &self.after_segments {
            y += space::XS;
            if let Some(albl) = &self.after_label {
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Semibold,
                    color: t.text_primary(),
                };
                let disp = truncate_to_width(albl, &st, w);
                let m = Node::measure_text(&disp, &st);
                ctx.add(Node::Text {
                    rect: Rect::new(x0, y + (16.0 - m.h) * 0.5, m.w, m.h),
                    content: disp,
                    style: st,
                });
                y += 18.0;
            }
            self.render_track(ctx, x0, y, w, after_segs, true, true);
            y += PARTITION_BAR_H;
        }

        if self.show_legend {
            y += space::XS;
            let legend_segs = self.after_segments.as_deref().unwrap_or(&self.segments);
            self.render_legend(ctx, x0, y, w, legend_segs);
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// 4. RecoveryKeyCard
// ────────────────────────────────────────────────────────────────────────────

/// Confirmation gate mode built into [`RecoveryKeyCard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryConfirmMode {
    /// Standard acknowledgement checkbox ("I have saved my recovery key").
    Checkbox,
    /// Requires typing one chosen 5-character Crockford group (`0..6`).
    VerifyGroup { group_index: usize },
}

/// Normalizes a Crockford base-32 fragment (case-insensitive, strips spaces and
/// dashes, maps `O -> 0` and `I`/`L` -> `1`).
pub fn normalize_crockford(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch.to_ascii_uppercase() {
            ' ' | '-' | '\t' | '\n' | '\r' => continue,
            'O' => out.push('0'),
            'I' | 'L' => out.push('1'),
            c => out.push(c),
        }
    }
    out
}

/// Validates that `code` structurally conforms to a 6×5 Crockford base-32
/// recovery key (30 valid Crockford characters, optionally separated by dashes
/// or spaces). Callers with cryptographic checksum verification (e.g.
/// `ostiarius` / `arcad`) should additionally pass `.checksum_valid(...)`.
pub fn is_valid_crockford_6x5(code: &str) -> bool {
    let norm = normalize_crockford(code);
    norm.len() == 30 && norm.bytes().all(|b| CROCKFORD_ALPHABET.contains(&b))
}

/// Splits a recovery code into 6 display groups of 5 uppercase characters (or
/// fallback chunks if malformed, never panicking).
pub fn split_recovery_groups(code: &str) -> [String; 6] {
    let norm = normalize_crockford(code);
    let chars: Vec<char> = norm.chars().collect();
    std::array::from_fn(|i| {
        let start = i * 5;
        if start < chars.len() {
            let end = (start + 5).min(chars.len());
            chars[start..end].iter().collect()
        } else {
            String::from("-----")
        }
    })
}

/// Persistent reactive state for [`RecoveryKeyCard`].
#[derive(Clone)]
pub struct RecoveryKeyCardState {
    /// Whether the 6×5 recovery code is currently revealed (`false` = masked by default).
    pub revealed: Mutable<bool>,
    /// Confirmation checkbox state (used in [`RecoveryConfirmMode::Checkbox`]).
    pub acknowledged: Mutable<Check>,
    /// Group-verification input state (used in [`RecoveryConfirmMode::VerifyGroup`]).
    pub verify_input: Mutable<TextEdit>,
}

impl RecoveryKeyCardState {
    pub fn new() -> Self {
        Self {
            revealed: Mutable::new(false),
            acknowledged: Mutable::new(Check::Off),
            verify_input: Mutable::new(TextEdit::new("")),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            revealed: Mutable::with_dirty(false, dirty.clone()),
            acknowledged: Mutable::with_dirty(Check::Off, dirty.clone()),
            verify_input: Mutable::with_dirty(TextEdit::new(""), dirty),
        }
    }

    pub fn is_revealed(&self) -> bool {
        self.revealed.get()
    }

    pub fn set_revealed(&self, revealed: bool) {
        self.revealed.set(revealed);
    }

    pub fn toggle_revealed(&self) {
        self.revealed.set(!self.revealed.get());
    }

    /// Evaluates whether the user has satisfied the confirmation gate for `code`.
    pub fn is_confirmed(&self, code: &str, mode: RecoveryConfirmMode) -> bool {
        match mode {
            RecoveryConfirmMode::Checkbox => self.acknowledged.get() == Check::On,
            RecoveryConfirmMode::VerifyGroup { group_index } => {
                if !is_valid_crockford_6x5(code) {
                    return false;
                }
                let groups = split_recovery_groups(code);
                let expected = &groups[group_index % 6];
                let typed = normalize_crockford(self.verify_input.get_cloned().text());
                typed.len() == 5 && typed == *expected
            }
        }
    }
}

impl Default for RecoveryKeyCardState {
    fn default() -> Self {
        Self::new()
    }
}

/// Elevated `LOCK_KEY` card displaying a 6×5 Crockford base-32 recovery code in
/// `font::MONO` `13 pt` Semibold (`docs/spec/conditor.md` §7.4).
pub struct RecoveryKeyCard {
    pub state: RecoveryKeyCardState,
    pub rect: Rect,
    pub title: String,
    pub code: String,
    pub checksum_valid: bool,
    pub confirm_mode: RecoveryConfirmMode,
    pub confirm_label: String,
    on_copy: Option<Arc<dyn Fn() + Send + Sync>>,
    on_save_usb: Option<Arc<dyn Fn() + Send + Sync>>,
    on_print: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RecoveryKeyCard {
    pub fn new(state: RecoveryKeyCardState, rect: Rect, code: impl Into<String>) -> Self {
        let code = code.into();
        let checksum_valid = is_valid_crockford_6x5(&code);
        Self {
            state,
            rect: Rect::new(rect.x(), rect.y(), rect.w().max(320.0), rect.h()),
            title: "Recovery Key".into(),
            code,
            checksum_valid,
            confirm_mode: RecoveryConfirmMode::Checkbox,
            confirm_label: "I have saved my recovery key".into(),
            on_copy: None,
            on_save_usb: None,
            on_print: None,
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Explicitly sets cryptographic checksum verification status (combines
    /// with structural 6×5 Crockford validation).
    pub fn checksum_valid(mut self, valid: bool) -> Self {
        self.checksum_valid = valid && is_valid_crockford_6x5(&self.code);
        self
    }

    pub fn confirm_mode(mut self, mode: RecoveryConfirmMode) -> Self {
        self.confirm_mode = mode;
        self
    }

    pub fn confirm_label(mut self, label: impl Into<String>) -> Self {
        self.confirm_label = label.into();
        self
    }

    pub fn on_copy(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_copy = Some(Arc::new(f));
        self
    }

    pub fn on_save_usb(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_save_usb = Some(Arc::new(f));
        self
    }

    pub fn on_print(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_print = Some(Arc::new(f));
        self
    }

    /// Returns `true` when the recovery key has a valid checksum AND the user
    /// has completed the confirmation gate.
    pub fn is_confirmed(&self) -> bool {
        self.checksum_valid && self.state.is_confirmed(&self.code, self.confirm_mode)
    }

    fn grid_is_single_row(&self) -> bool {
        self.rect.w() >= 480.0
    }

    fn has_actions(&self) -> bool {
        self.on_copy.is_some() || self.on_save_usb.is_some() || self.on_print.is_some()
    }

    /// Natural card height for layout budgeting.
    pub fn height_px(&self) -> f32 {
        let pad = space::MD;
        let header_h = 28.0;
        let grid_h = if self.grid_is_single_row() {
            46.0
        } else {
            46.0 * 2.0 + space::XS
        };
        let actions_h = if self.has_actions() {
            space::SM + 28.0
        } else {
            0.0
        };
        let gate_h = match self.confirm_mode {
            RecoveryConfirmMode::Checkbox => space::SM + stroke::DEFAULT + space::SM + 22.0,
            RecoveryConfirmMode::VerifyGroup { .. } => {
                space::SM + stroke::DEFAULT + space::SM + 32.0
            }
        };
        pad + header_h + space::SM + grid_h + actions_h + gate_h + pad
    }
}

impl View for RecoveryKeyCard {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let x0 = self.rect.x();
        let y0 = self.rect.y();
        let w = self.rect.w();
        let h = if self.rect.h() > 0.0 {
            self.rect.h().max(self.height_px())
        } else {
            self.height_px()
        };
        if w <= 0.0 || h <= 0.0 {
            return;
        }

        // Elevated card (`border_default` + `bg_elevated`, `radius::MD`).
        let card_r = Rect::new(x0, y0, w, h);
        ctx.add(Node::Rect {
            rect: card_r,
            fill: t.border_default(),
            radius: radius::MD,
        });
        ctx.add(Node::Rect {
            rect: inflate(card_r, -stroke::DEFAULT),
            fill: t.bg_elevated(),
            radius: (radius::MD - stroke::DEFAULT).max(0.0),
        });

        let pad = space::MD;
        let inner_x = x0 + pad;
        let inner_w = (w - 2.0 * pad).max(40.0);
        let mut y = y0 + pad;

        // ── Header row: LOCK_KEY badge + title + checksum badge + Reveal/Hide toggle ──
        let hdr_h = 28.0;
        let badge_sz = 24.0;
        let badge_y = y + (hdr_h - badge_sz) * 0.5;
        ctx.add(Node::Rect {
            rect: Rect::new(inner_x, badge_y, badge_sz, badge_sz),
            fill: t.brand_border(),
            radius: radius::XS,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                inner_x + stroke::DEFAULT,
                badge_y + stroke::DEFAULT,
                badge_sz - 2.0 * stroke::DEFAULT,
                badge_sz - 2.0 * stroke::DEFAULT,
            ),
            fill: t.brand_bg(),
            radius: (radius::XS - stroke::DEFAULT).max(0.0),
        });
        let lock_st = TextStyle {
            family: font::ICONS.into(),
            size: 16.0,
            weight: Weight::Regular,
            color: t.brand_fg(),
        };
        let lock_s = phosphor::LOCK_KEY.to_string();
        let lock_m = Node::measure_text(&lock_s, &lock_st);
        ctx.add(Node::Text {
            rect: Rect::new(
                inner_x + (badge_sz - lock_m.w) * 0.5,
                badge_y + (badge_sz - lock_m.h) * 0.5,
                lock_m.w,
                lock_m.h,
            ),
            content: lock_s,
            style: lock_st,
        });

        // Reveal / Mask toggle button (far right).
        let revealed = self.state.is_revealed();
        let rev_w = 78.0;
        let rev_h = 24.0;
        let rev_x = inner_x + inner_w - rev_w;
        let rev_y = y + (hdr_h - rev_h) * 0.5;
        let st_rev = self.state.clone();
        Button::secondary(if revealed { "Hide" } else { "Reveal" })
            .lead(if revealed {
                phosphor::EYE_SLASH
            } else {
                phosphor::EYE
            })
            .icon_size(14.0)
            .at(rev_x, rev_y)
            .width(rev_w)
            .height(rev_h)
            .tooltip(if revealed {
                "Mask recovery key"
            } else {
                "Reveal recovery key"
            })
            .on_click(move || st_rev.toggle_revealed())
            .render(ctx);

        // Checksum badge (just left of Reveal/Hide button).
        let compact_hdr = inner_w < 360.0;
        let (ck_icon, ck_text, ck_fg) = if self.checksum_valid {
            (
                phosphor::SEAL_CHECK,
                if compact_hdr { "Valid" } else { "Checksum valid" },
                t.success_fg(),
            )
        } else {
            (
                phosphor::WARNING,
                if compact_hdr { "Invalid" } else { "Invalid checksum" },
                t.danger_fg(),
            )
        };
        let ck_bg = tint_over(ck_fg, 0.08, t.bg_canvas());
        let ck_ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: ck_fg,
        };
        let ck_lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: ck_fg,
        };
        let ck_ic_s = ck_icon.to_string();
        let ck_im = Node::measure_text(&ck_ic_s, &ck_ic_st);
        let ck_lm = Node::measure_text(ck_text, &ck_lbl_st);
        let ck_h = 22.0;
        let ck_w = (space::XS + ck_im.w + space::XXS + ck_lm.w + space::XS).ceil();
        let ck_x = rev_x - space::XS - ck_w;
        let ck_y = y + (hdr_h - ck_h) * 0.5;
        ctx.add(Node::Rect {
            rect: Rect::new(ck_x, ck_y, ck_w, ck_h),
            fill: ck_bg,
            radius: radius::PILL,
        });
        ctx.add(Node::Text {
            rect: Rect::new(
                ck_x + space::XS,
                ck_y + (ck_h - ck_im.h) * 0.5,
                ck_im.w,
                ck_im.h,
            ),
            content: ck_ic_s,
            style: ck_ic_st,
        });
        ctx.add(Node::Text {
            rect: Rect::new(
                ck_x + space::XS + ck_im.w + space::XXS,
                ck_y + (ck_h - ck_lm.h) * 0.5,
                ck_lm.w,
                ck_lm.h,
            ),
            content: ck_text.into(),
            style: ck_lbl_st,
        });

        // Card title (`15 pt` MD Semibold SANS).
        let title_x = inner_x + badge_sz + space::XS;
        let title_max_w = (ck_x - space::XS - title_x).max(1.0);
        let title_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::MD,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let disp_title = truncate_to_width(&self.title, &title_st, title_max_w);
        let tm = Node::measure_text(&disp_title, &title_st);
        ctx.add(Node::Text {
            rect: Rect::new(title_x, y + (hdr_h - tm.h) * 0.5, tm.w, tm.h),
            content: disp_title,
            style: title_st,
        });

        y += hdr_h + space::SM;

        // ── 6×5 Crockford base-32 grid in font::MONO 13 pt Semibold ──
        let groups = split_recovery_groups(&self.code);
        let single_row = self.grid_is_single_row();
        let cols: usize = if single_row { 6 } else { 3 };
        let rows: usize = if single_row { 1 } else { 2 };
        let cell_gap = space::XS;
        let cell_h = 46.0;
        let cell_w = ((inner_w - cell_gap * (cols - 1) as f32) / cols as f32).max(40.0);

        let verify_target = match self.confirm_mode {
            RecoveryConfirmMode::VerifyGroup { group_index } => Some(group_index % 6),
            RecoveryConfirmMode::Checkbox => None,
        };

        for (i, group) in groups.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = inner_x + col as f32 * (cell_w + cell_gap);
            let cy = y + row as f32 * (cell_h + cell_gap);
            let is_target_group = verify_target == Some(i);

            let cell_r = Rect::new(cx, cy, cell_w, cell_h);
            ctx.add(Node::Rect {
                rect: cell_r,
                fill: if is_target_group {
                    t.accent_mark()
                } else {
                    t.border_default()
                },
                radius: radius::XS,
            });
            ctx.add(Node::Rect {
                rect: inflate(cell_r, -stroke::DEFAULT),
                fill: t.bg_canvas(),
                radius: (radius::XS - stroke::DEFAULT).max(0.0),
            });

            // Group index caption (`1`..`6` in `11 pt` XS SANS).
            let idx_st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: if is_target_group {
                    Weight::Semibold
                } else {
                    Weight::Regular
                },
                color: if is_target_group {
                    t.accent_fg()
                } else {
                    t.text_tertiary()
                },
            };
            let idx_s = (i + 1).to_string();
            let im = Node::measure_text(&idx_s, &idx_st);
            ctx.add(Node::Text {
                rect: Rect::new(cx + 6.0, cy + 4.0, im.w, im.h),
                content: idx_s,
                style: idx_st,
            });

            // 5-char Crockford group in `font::MONO` `13 pt` Semibold.
            let code_txt = if revealed {
                group.clone()
            } else {
                "•••••".to_string()
            };
            let code_st = TextStyle {
                family: font::MONO.into(),
                size: type_size::SM,
                weight: Weight::Semibold,
                color: if revealed {
                    t.text_primary()
                } else {
                    t.text_tertiary()
                },
            };
            let cm = Node::measure_text(&code_txt, &code_st);
            ctx.add(Node::Text {
                rect: Rect::new(
                    cx + (cell_w - cm.w) * 0.5,
                    cy + 18.0 + (cell_h - 22.0 - cm.h) * 0.5,
                    cm.w,
                    cm.h,
                ),
                content: code_txt,
                style: code_st,
            });
        }

        y += rows as f32 * cell_h + (rows - 1) as f32 * cell_gap;

        // ── Optional Action Row (Copy / Save to USB / Print — all secondary, 0 accent_fill) ──
        if self.has_actions() {
            y += space::SM;
            let mut ax = inner_x;
            let btn_h = 28.0;

            if let Some(cb) = &self.on_copy {
                let cb = cb.clone();
                let bw = 82.0;
                Button::secondary("Copy")
                    .lead(phosphor::COPY)
                    .icon_size(14.0)
                    .at(ax, y)
                    .width(bw)
                    .height(btn_h)
                    .tooltip("Copy recovery key")
                    .on_click(move || cb())
                    .render(ctx);
                ax += bw + space::XS;
            }
            if let Some(cb) = &self.on_save_usb {
                let cb = cb.clone();
                let bw = 122.0;
                Button::secondary("Save to USB")
                    .lead(phosphor::DOWNLOAD_SIMPLE)
                    .icon_size(14.0)
                    .at(ax, y)
                    .width(bw)
                    .height(btn_h)
                    .tooltip("Save recovery key to removable USB")
                    .on_click(move || cb())
                    .render(ctx);
                ax += bw + space::XS;
            }
            if let Some(cb) = &self.on_print {
                let cb = cb.clone();
                let bw = 82.0;
                Button::secondary("Print")
                    .lead(phosphor::PRINTER)
                    .icon_size(14.0)
                    .at(ax, y)
                    .width(bw)
                    .height(btn_h)
                    .tooltip("Print recovery key")
                    .on_click(move || cb())
                    .render(ctx);
            }
            y += btn_h;
        }

        // ── Built-in Confirmation Gate ──
        y += space::SM;
        ctx.add(Node::Rect {
            rect: Rect::new(inner_x, y, inner_w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });
        y += stroke::DEFAULT + space::SM;

        match self.confirm_mode {
            RecoveryConfirmMode::Checkbox => {
                Checkbox::new(self.state.acknowledged.clone(), self.confirm_label.clone())
                    .at(inner_x, y)
                    .render(ctx);
            }
            RecoveryConfirmMode::VerifyGroup { group_index } => {
                let grp_num = (group_index % 6) + 1;
                let prompt = format!("Enter group {grp_num} to confirm:");
                let p_st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Medium,
                    color: t.text_secondary(),
                };
                let pm = Node::measure_text(&prompt, &p_st);
                ctx.add(Node::Text {
                    rect: Rect::new(inner_x, y + (32.0 - pm.h) * 0.5, pm.w, pm.h),
                    content: prompt,
                    style: p_st,
                });

                let tf_x = inner_x + pm.w + space::XS;
                let tf_w = 128.0_f32.min((inner_x + inner_w - tf_x - 28.0).max(80.0));
                TextField::new(self.state.verify_input.clone())
                    .placeholder("XXXXX")
                    .at(tf_x, y)
                    .width(tf_w)
                    .render(ctx);

                // Live confirmation status glyph beside input (always emitted for stable NodeIds).
                let matched = self.is_confirmed();
                let st_ic = TextStyle {
                    family: font::ICONS.into(),
                    size: 16.0,
                    weight: Weight::Regular,
                    color: if matched {
                        t.success_fg()
                    } else {
                        t.text_tertiary()
                    },
                };
                let glyph = if matched {
                    phosphor::CHECK_CIRCLE
                } else {
                    phosphor::LOCK_SIMPLE
                };
                let gs = glyph.to_string();
                let gm = Node::measure_text(&gs, &st_ic);
                ctx.add(Node::Text {
                    rect: Rect::new(
                        tf_x + tf_w + space::XS,
                        y + (32.0 - gm.h) * 0.5,
                        gm.w,
                        gm.h,
                    ),
                    content: gs,
                    style: st_ic,
                });
            }
        }
    }
}
