//! `App` — the lifecycle host that ties views, signals, and the
//! commit cycle together.
//!
//! The contract:
//!
//! 1. App owns a root `View` and a "previous" `NodeTree` (initially
//!    empty).
//! 2. Mutables created via `app.mutable(value)` are wired to the
//!    app's dirty flag.
//! 3. `app.tick()` checks dirty; if set, re-renders the View into a
//!    fresh tree, diffs vs the previous tree, swaps in the new tree,
//!    and returns the delta list.
//! 4. The first tick always renders (treats the empty previous tree
//!    as the baseline) and returns "everything as Added."
//!
//! This is the bottom of the loop. A future phase wires `tick()` into
//! a kqueue-driven event loop that wakes on input or timer ticks; for
//! phase 1 we drive it manually from tests and the example.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::event::{hit_test, Event, Key, KeyEventKind};
use crate::interaction::Interactions;
use crate::node::{diff, NodeDelta, NodeId, NodeTree};
use crate::reactive::Mutable;
use crate::theme::Semantic;
use crate::view::{render_continuing, InteractionState, View};

pub struct App<V: View> {
    view: V,
    prev_tree: NodeTree,
    /// The most recent render's interaction table. Used by
    /// `handle_event` to dispatch input. Rebuilt every `tick`.
    interactions: Interactions,
    /// Pointer-down's hit target; armed at PointerDown, fired at
    /// PointerUp if the up event lands on the same node. Drag
    /// detection (when up lands elsewhere) lives in a future phase.
    pending_press: Option<NodeId>,
    /// The activation token frescod minted for that press: a click fires
    /// on the release, which carries none, so the press's token is the
    /// current activation while its handler runs (opening-files.md §6.2).
    press_activation: Option<crate::clipboard::Token>,
    /// The node currently receiving keyboard input, if any. Pointer-
    /// down on a focusable node sets this; Tab / Shift-Tab cycle it
    /// through focusables in id order.
    focused: Option<NodeId>,
    /// Whether focus came from the keyboard, so its ring shows (visual
    /// language rev. 2 §14.1: pointer focus shows no ring).
    focus_visible: bool,
    /// The node following the held press (`Ctx::on_drag`), if any.
    dragging: Option<NodeId>,
    /// The node with `on_pointer` under the pointer.
    pointing: Option<NodeId>,
    /// Where focus was before an autofocus layer took it, to go back to.
    focus_return: Option<NodeId>,
    /// Tab landed on a focusable slot node: its key, and whether going
    /// forward. The owner gives the embedded child the keys
    /// ([`Self::take_slot_entered`]).
    slot_entered: Option<(crate::slot::SlotKey, bool)>,
    /// The autofocus layer that is up (a dialog, an open menu): Tab stays
    /// inside it, and keys no one in it took go to it.
    modal: Option<NodeId>,
    /// The layer under the modal one: it is the modal layer again when
    /// that one goes (an editor under a rename bar keeps hearing keys).
    modal_return: Option<NodeId>,
    /// When the pointer came onto `hovered`.
    hover_since: f64,
    /// The node whose tooltip is up.
    tip: Option<NodeId>,
    /// Until when a tooltip that just closed lets the next open at once.
    tip_warm_until: f64,
    /// Current hover target — nearest interactive ancestor under the
    /// pointer. Drives widgets' hover looks via `InteractionState`.
    hovered: Option<NodeId>,
    /// Interactive node currently held down (visual pressed state;
    /// distinct from `pending_press`, which is click bookkeeping).
    pressed_vis: Option<NodeId>,
    dirty: Arc<AtomicBool>,
    /// The next tick sends every node, not just the changed ones (the
    /// surface's scale changed, so every node's wire form did).
    resend: bool,
    /// App time, ms (the `Window` sets it from its clock; tests set it).
    now_ms: f64,
    /// The pointer's last position, for wheel events (which carry none).
    pointer: Option<crate::geom::Point>,
    /// Modifiers of the last key event (Ctrl + wheel zooms).
    modifiers: crate::event::Modifiers,
    /// Some `on_frame` handler still needs frames.
    animating: bool,
    pub theme: Semantic,
    /// Embed slots as last placed, and what changed since the binder last
    /// asked ([`crate::slot`]).
    slots: std::collections::HashMap<crate::slot::SlotKey, crate::geom::Rect>,
    slot_changes: Vec<(crate::slot::SlotKey, Option<crate::geom::Rect>)>,
    /// Menus open as pop-up windows (set by `Window`).
    popups: bool,
    /// Viewport bounds in logical points (set by `Window` or headless tests).
    viewport: Option<crate::geom::Size>,
    /// Last completed click `(node, point, time_ms)` for double-click detection.
    last_click: Option<(NodeId, crate::geom::Point, f64)>,
    /// What the inspector outlines, and the nodes drawn for it, which are
    /// not the app's (dev builds; [`crate::inspect`]).
    #[cfg(debug_assertions)]
    marks: crate::inspect::Marks,
    #[cfg(debug_assertions)]
    mark_ids: std::collections::HashSet<NodeId>,
}

impl<V: View> App<V> {
    /// Construct an app around a root view. The first `tick()` will
    /// render and emit Added-deltas for the entire tree.
    pub fn new(view: V) -> Self {
        Self::new_with_flag(view, Arc::new(AtomicBool::new(true)))
    }

    /// Construct an app reusing a pre-existing dirty flag — useful
    /// when `Mutable<T>` cells need to be created *before* the View
    /// (so the View can hold them by value).
    ///
    /// ```ignore
    /// let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    /// let count = Mutable::with_dirty(0, Arc::clone(&dirty));
    /// let view  = Counter { count: count.clone() };
    /// let app   = App::new_with_flag(view, dirty);
    /// ```
    pub fn new_with_flag(view: V, dirty: Arc<AtomicBool>) -> Self {
        Self {
            view,
            prev_tree: NodeTree::new(),
            interactions: Interactions::new(),
            pending_press: None,
            press_activation: None,
            focused: None,
            focus_visible: false,
            dragging: None,
            pointing: None,
            focus_return: None,
            slot_entered: None,
            modal: None,
            modal_return: None,
            hover_since: 0.0,
            tip: None,
            tip_warm_until: f64::NEG_INFINITY,
            hovered: None,
            pressed_vis: None,
            dirty,
            resend: false,
            now_ms: 0.0,
            pointer: None,
            modifiers: Default::default(),
            animating: false,
            theme: Semantic::LIGHT,
            slots: Default::default(),
            slot_changes: Vec::new(),
            popups: false,
            viewport: None,
            last_click: None,
            #[cfg(debug_assertions)]
            marks: Default::default(),
            #[cfg(debug_assertions)]
            mark_ids: Default::default(),
        }
    }

    /// Outline what the inspector asks for, from the next frame.
    #[cfg(debug_assertions)]
    pub fn set_marks(&mut self, marks: crate::inspect::Marks) {
        if marks != self.marks {
            self.marks = marks;
            self.invalidate();
        }
    }

    /// The nodes the inspector's outlines are drawn with.
    #[cfg(debug_assertions)]
    pub fn mark_ids(&self) -> &std::collections::HashSet<NodeId> { &self.mark_ids }

    pub fn with_theme(mut self, theme: Semantic) -> Self {
        self.theme = theme;
        self
    }

    /// Switch theme at runtime; marks dirty so the next tick
    /// re-renders everything in the other mode.
    pub fn set_theme(&mut self, theme: Semantic) {
        if self.theme != theme {
            self.theme = theme;
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Re-render and send every node on the next tick, as if it were
    /// the first (`Window` calls this when the DPI scale changes).
    pub fn resend_all(&mut self) {
        self.resend = true;
        self.dirty.store(true, Ordering::Release);
    }

    /// Whether keyboard focus shows its ring: the window arrived by
    /// keyboard (true) or by a click (false).
    pub fn set_focus_visible(&mut self, on: bool) {
        if self.focus_visible != on {
            self.focus_visible = on;
            self.touch();
        }
    }

    /// Set the app clock (ms). Input and frames are stamped with it.
    pub fn set_time(&mut self, ms: f64) { self.now_ms = ms; }
    pub fn time(&self) -> f64 { self.now_ms }

    /// Set the window viewport size (logical points), used to clamp overlays
    /// such as tooltips inside the visible screen area.
    pub fn set_viewport(&mut self, size: crate::geom::Size) {
        let next = (size.w > 0.0 && size.h > 0.0).then_some(size);
        if self.viewport != next {
            self.viewport = next;
            self.touch();
        }
    }

    /// The current viewport size, if known.
    pub fn viewport(&self) -> Option<crate::geom::Size> { self.viewport }

    /// Whether something is moving (a fling, an eased jump, a zoom
    /// settling): the loop should call [`App::frame`] every vsync.
    pub fn wants_frame(&self) -> bool { self.animating }

    /// When the loop should wake with no input (ms on the app clock): a
    /// tooltip waiting out its delay.
    pub fn wake_at(&self) -> Option<f64> {
        // State changed outside any event (a render asked for another, a
        // background result): paint now.
        if self.is_dirty() {
            return Some(self.now_ms);
        }
        self.tip_due()
    }

    /// When the hovered node's tooltip opens, if it is waiting to.
    fn tip_due(&self) -> Option<f64> {
        let h = self.hovered?;
        if self.tip == Some(h) || !self.interactions.get(h).is_some_and(|h| h.tooltip) {
            return None;
        }
        let at = if self.now_ms <= self.tip_warm_until { self.now_ms } else { self.hover_since + TOOLTIP_DELAY_MS };
        at.is_finite().then_some(at)
    }

    /// Open the tooltip whose delay has run out.
    fn run_timers(&mut self) {
        if self.tip_due().is_some_and(|at| at <= self.now_ms) {
            self.tip = self.hovered;
            self.touch();
        }
    }

    /// Close the tooltip (the pointer left, a press, a key). After a press
    /// or a key it stays shut until the pointer moves to another node.
    fn close_tip(&mut self, warm: bool) {
        if !warm {
            self.hover_since = f64::INFINITY;
        }
        if self.tip.take().is_some() {
            self.tip_warm_until = if warm { self.now_ms + TOOLTIP_WARM_MS } else { f64::NEG_INFINITY };
            self.touch();
        }
    }

    /// Step every `on_frame` handler at the current time. Their state
    /// changes mark the app dirty; the next tick renders them.
    pub fn frame(&mut self) {
        if !self.animating {
            return;
        }
        let t = self.now_ms;
        let mut still = false;
        for (id, h) in &self.interactions.by_node {
            if let (Some(cb), Some(node)) = (&h.on_frame, self.prev_tree.get(*id)) {
                still |= cb(t, node);
            }
        }
        self.animating = still;
    }

    /// Deliver `kind` to the scroll view at or above `id`. Returns whether
    /// one took it.
    fn scroll_to(&mut self, id: Option<NodeId>, kind: crate::interaction::ScrollKind) -> bool {
        let Some(target) = id.and_then(|id| self.bubble_to(id, |h| h.on_scroll.is_some())) else {
            return false;
        };
        if let (Some(h), Some(node)) = (self.interactions.get(target), self.prev_tree.get(target)) {
            if let Some(cb) = &h.on_scroll {
                cb(&crate::interaction::ScrollInput { kind, t: self.now_ms, node });
                // Input may have started motion: step frames until the
                // view says it has stopped.
                self.animating = true;
                return true;
            }
        }
        false
    }

    /// Mark the UI for a re-render (the window was resized).
    pub fn invalidate(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    /// A handle to the dirty flag. Pass to `Mutable::with_dirty` if
    /// you need to construct cells before the app exists. Most code
    /// uses [`App::mutable`] instead.
    pub fn dirty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.dirty)
    }

    /// Construct a `Mutable<T>` wired to this app's dirty flag. Calls
    /// to `.set()` on the returned cell will cause the next `tick()`
    /// to re-render.
    pub fn mutable<T: 'static>(&self, value: T) -> Mutable<T> {
        Mutable::with_dirty(value, Arc::clone(&self.dirty))
    }

    /// Whether the app would re-render on the next tick.
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Run one frame of the loop. If clean, returns an empty delta
    /// list and skips the render pass entirely. If dirty, renders,
    /// diffs, swaps trees, clears the flag, and returns the deltas.
    pub fn tick(&mut self) -> Vec<NodeDelta> {
        self.run_timers();
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let state = InteractionState {
            hovered: self.hovered,
            pressed: self.pressed_vis,
            focused: self.focused,
            focus_visible: self.focus_visible,
            tip: self.tip,
            popups: self.popups,
            viewport: self.viewport,
        };
        // Where each scroll view's reader is, to keep it across a reflow.
        let anchors = crate::widgets::scroll_view::anchors(
            &self.prev_tree,
            self.interactions.by_node.iter().filter(|(_, h)| h.on_reflow.is_some()).map(|(id, _)| *id),
        );
        let (mut next, interactions) = render_continuing(&self.view, self.theme, state, &mut self.prev_tree);
        for (id, y) in crate::widgets::scroll_view::reanchor(&mut next, &anchors) {
            if let (Some(cb), Some(node)) = (interactions.get(id).and_then(|h| h.on_reflow.as_ref()), next.get(id)) {
                cb(y, node);
            }
        }
        #[cfg(debug_assertions)]
        {
            self.mark_ids = if self.marks.any() { crate::inspect::draw_marks(&mut next, &self.marks) } else { Default::default() };
        }
        // The render pass laid it out (`Ctx::flush_overlays`).
        let deltas = if std::mem::take(&mut self.resend) {
            // Every node again, but what the last frame sent and this one
            // lacks still goes: a resize and a change in one tick (Curia's
            // saved networks arriving as the WM sized the window) left the
            // old "Show details" drawn under the new one.
            let mut d: Vec<_> = diff(&self.prev_tree, &next).into_iter()
                .filter(|d| matches!(d, NodeDelta::Removed { .. }))
                .collect();
            d.extend(diff(&NodeTree::new(), &next));
            d
        } else {
            diff(&self.prev_tree, &next)
        };
        self.follow_autofocus(&next, &interactions);
        self.prev_tree = next;
        self.interactions = interactions;
        self.place_slots();
        deltas
    }

    /// A layer that just appeared takes focus; when the focused node
    /// goes, focus goes back to where it was before the layer.
    fn follow_autofocus(&mut self, next: &NodeTree, interactions: &Interactions) {
        let fresh = interactions.by_node.iter()
            .filter(|(id, h)| h.autofocus && self.prev_tree.get(**id).is_none())
            .map(|(id, _)| *id)
            .max_by_key(|id| id.0);
        if let Some(id) = fresh {
            if self.focus_return.is_none() {
                self.focus_return = self.focused;
            }
            if self.modal_return.is_none() {
                self.modal_return = self.modal.filter(|m| *m != id);
            }
            self.focused = Some(id);
            self.modal = Some(id);
            self.dirty.store(true, Ordering::Release);
        } else {
            if self.modal.is_some_and(|m| next.get(m).is_none()) {
                self.modal = self.modal_return.take().filter(|r| next.get(*r).is_some());
            }
            if let Some(f) = self.focused {
                if next.get(f).is_none() {
                    self.focused = self.focus_return.take().filter(|r| next.get(*r).is_some());
                    self.dirty.store(true, Ordering::Release);
                }
            }
        }
    }

    /// The root `id` sits under.
    fn root_of(&self, id: NodeId) -> NodeId {
        self.prev_tree.root_of(id)
    }

    /// Let menus open as pop-up windows (`Window` does; tests and the log
    /// surface keep overlays).
    pub fn set_popups(&mut self, on: bool) {
        if self.popups != on {
            self.popups = on;
            self.touch();
        }
    }

    /// frescod placed pop-up `root` `h` tall, less than it asked (`None`:
    /// all of it): its list scrolls within that ([`Ctx::popup_room`]).
    pub fn popup_placed(&mut self, root: NodeId, h: Option<f32>) {
        if crate::popup::set_room(root, h) {
            self.touch();
        }
    }

    /// frescod took pop-up `root` down: run its `on_dismiss`.
    pub fn popup_dismissed(&mut self, root: NodeId) {
        if let Some(cb) = self.interactions.get(root).and_then(|h| h.on_dismiss.as_ref()) {
            cb();
        }
    }

    /// Whether `id` belongs to the modal layer: everything emitted from
    /// the layer's root on (a layer is drawn after the content under it).
    fn in_modal(&self, id: NodeId) -> bool {
        let Some(m) = self.modal else { return true };
        let roots: Vec<NodeId> = self.prev_tree.roots().collect();
        let at = |r: NodeId| roots.iter().position(|&x| x == r);
        match (at(self.root_of(m)), at(self.root_of(id))) {
            (Some(layer), Some(node)) => node >= layer,
            _ => true,
        }
    }

    /// Diff the slots' window rects against the last placement.
    fn place_slots(&mut self) {
        let mut now = std::collections::HashMap::new();
        for (id, h) in &self.interactions.by_node {
            if let Some(key) = h.slot {
                if let Some(r) = crate::slot::window_rect(&self.prev_tree, *id) {
                    now.insert(key, r);
                }
            }
        }
        for (k, r) in &now {
            if self.slots.get(k) != Some(r) {
                self.slot_changes.push((*k, Some(*r)));
            }
        }
        for k in self.slots.keys() {
            if !now.contains_key(k) {
                self.slot_changes.push((*k, None));
            }
        }
        self.slots = now;
    }

    /// Slot placements since the last call: `Some(rect)` in window
    /// coordinates (logical px) to place or move, `None` to release. The
    /// `Window` hands these to its slot binder.
    pub fn take_slot_changes(&mut self) -> Vec<(crate::slot::SlotKey, Option<crate::geom::Rect>)> {
        std::mem::take(&mut self.slot_changes)
    }

    /// The node currently receiving keyboard input, if any.
    pub fn focused(&self) -> Option<NodeId> { self.focused }

    /// The tree as last rendered and laid out.
    pub fn tree(&self) -> &NodeTree { &self.prev_tree }

    /// Dispatch an input event. Pointer events are hit-tested against
    /// the current tree; matching handlers fire on `PointerUp` when
    /// the up matches the same node as the prior `PointerDown`. Key
    /// events go to the currently-focused node's `on_key` handler.
    /// Walk from `id` up the parent chain (including `id` itself) to the nearest
    /// node whose `Handlers` satisfy `pred`. This is event bubbling: a pointer hit
    /// on a non-interactive child resolves to the interactive ancestor that owns
    /// the handler (a button's label → the button; a field's text → the field).
    /// The node under `at` that takes what `pred` asks for: from the
    /// topmost hit up its ancestors, and if none does and the topmost is
    /// words, from what is drawn beneath them (a row's label must not
    /// swallow the row's press; an opaque panel still does).
    fn target<P: Fn(&crate::interaction::Handlers) -> bool + Copy>(&self, at: crate::geom::Point, pred: P) -> Option<NodeId> {
        let top = hit_test(&self.prev_tree, at)?;
        self.bubble_to(top, pred).or_else(|| {
            if !matches!(self.prev_tree.get(top), Some(crate::node::Node::Text { .. })) {
                return None;
            }
            // Only what the words were drawn over as part of the same
            // group: a sibling added before them under their parent (a
            // row's rect), or inside one. Words floating in an overlay
            // never pass a press to whatever lies under the overlay.
            let under = crate::event::hit_test_under_words(&self.prev_tree, at)?;
            let parent = self.prev_tree.parent_of(top);
            let siblings: Vec<NodeId> = match parent {
                Some(p) => self.prev_tree.children_of(p).to_vec(),
                None => self.prev_tree.roots().collect(),
            };
            let mine = siblings.iter().position(|&c| c == top)?;
            let mut n = under;
            loop {
                if self.prev_tree.parent_of(n) == parent {
                    break;
                }
                n = self.prev_tree.parent_of(n)?;
            }
            if !siblings[..mine].contains(&n) {
                return None;
            }
            self.bubble_to(under, pred)
        })
    }

    fn bubble_to<P: Fn(&crate::interaction::Handlers) -> bool>(
        &self, mut id: NodeId, pred: P,
    ) -> Option<NodeId> {
        loop {
            if let Some(h) = self.interactions.get(id) {
                if pred(h) { return Some(id); }
            }
            id = self.prev_tree.parent_of(id)?;
        }
    }

    /// Mark the UI dirty (state-dependent looks need a re-render).
    fn touch(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    /// Focusable node ids in tree order (what draws first comes first):
    /// the Tab traversal sequence.
    fn focusables(&self) -> Vec<NodeId> {
        fn walk(t: &NodeTree, id: NodeId, out: &mut Vec<NodeId>) {
            out.push(id);
            for &c in t.children_of(id) {
                walk(t, c, out);
            }
        }
        let mut order = Vec::new();
        for r in self.prev_tree.roots() {
            walk(&self.prev_tree, r, &mut order);
        }
        order
            .into_iter()
            .filter(|id| self.interactions.get(*id).is_some_and(|h| h.focusable) && self.in_modal(*id))
            .collect()
    }

    /// Advance focus to the next/previous focusable (Tab / Shift-Tab),
    /// wrapping. No-op when nothing is focusable.
    fn cycle_focus(&mut self, backwards: bool) {
        let ids = self.focusables();
        if ids.is_empty() {
            return;
        }
        let next = match self.focused.and_then(|f| ids.iter().position(|&i| i == f)) {
            Some(pos) => {
                let n = ids.len() as isize;
                let step = if backwards { -1 } else { 1 };
                ids[((pos as isize + step).rem_euclid(n)) as usize]
            }
            None => {
                if backwards { *ids.last().unwrap() } else { ids[0] }
            }
        };
        self.land(next, !backwards);
    }

    /// Keyboard focus to `next`. A focusable slot node (`Ctx::slot` +
    /// `Ctx::focusable`) is a focus stop: the owner learns it from
    /// [`Self::take_slot_entered`] and hands its child the keys.
    fn land(&mut self, next: NodeId, forward: bool) {
        if let Some(key) = self.interactions.get(next).and_then(|h| h.slot) {
            self.slot_entered = Some((key, forward));
        }
        if self.focused != Some(next) || !self.focus_visible {
            self.focused = Some(next);
            self.focus_visible = true;
            self.touch();
        }
    }

    /// The slot Tab just reached, and whether going forward: give its
    /// child the keys (frescod `OP_WINDOW_FOCUS_EMBED_AT`, via
    /// `Window::focus_embed_at`) and tell it where to land (limend
    /// `FocusIn`). Grants nothing: no press.
    pub fn take_slot_entered(&mut self) -> Option<(crate::slot::SlotKey, bool)> {
        self.slot_entered.take()
    }

    /// Where slot `key` was last placed (window logical px).
    pub fn slot_rect(&self, key: crate::slot::SlotKey) -> Option<crate::geom::Rect> {
        self.slots.get(&key).copied()
    }

    /// Focus the nearest focusable after `from` in reading order (lower,
    /// or on its line and to its right; smallest y, then x), or with
    /// `backwards` the nearest before it, wrapping as Tab does: where Tab
    /// goes on from something that isn't Pergola's, an embedded slot that
    /// said focus left it. Moves focus only; it grants nothing (no press).
    /// False when nothing is focusable.
    pub fn focus_from(&mut self, from: crate::geom::Rect, backwards: bool) -> bool {
        let mid = from.y() + from.h() / 2.0;
        let line = |r: crate::geom::Rect| (r.y() + r.h() / 2.0 - mid).abs() < from.h() / 2.0;
        let after = |r: crate::geom::Rect| r.y() > mid || (line(r) && r.x() >= from.x() + from.w());
        let before = |r: crate::geom::Rect| r.y() + r.h() < mid || (line(r) && r.x() + r.w() <= from.x());
        // Reading order: a node on `from`'s line counts at `from`'s y.
        let key = |r: crate::geom::Rect| (if line(r) { mid } else { r.y() + r.h() / 2.0 }, r.x());
        let ids: Vec<(NodeId, (f32, f32), bool, bool)> = self
            .focusables()
            .into_iter()
            .filter_map(|id| self.prev_tree.get(id).map(|n| n.rect()).map(|r| (id, key(r), after(r), before(r))))
            .filter(|(_, (y, x), ..)| y.is_finite() && x.is_finite())
            .collect();
        let cmp = |a: &(f32, f32), b: &(f32, f32)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal);
        let pick = if backwards {
            ids.iter().filter(|e| e.3).max_by(|a, b| cmp(&a.1, &b.1)).or_else(|| ids.iter().max_by(|a, b| cmp(&a.1, &b.1)))
        } else {
            ids.iter().filter(|e| e.2).min_by(|a, b| cmp(&a.1, &b.1)).or_else(|| ids.iter().min_by(|a, b| cmp(&a.1, &b.1)))
        };
        let Some(&(next, ..)) = pick else { return false };
        self.land(next, !backwards);
        true
    }

    /// `handle_event` for a press frescod minted `activation` for: the
    /// handlers it reaches can spend it on a copy or paste
    /// ([`crate::clipboard`]).
    pub fn handle_event_activated(&mut self, event: Event, activation: Option<crate::clipboard::Token>) {
        crate::clipboard::with_activation(activation, || self.handle_event(event));
    }

    /// A drag's point as its handler wants it: window px, or relative to
    /// the node's laid-out top-left for `on_drag_local`.
    fn drag_point(&self, d: NodeId, at: crate::geom::Point) -> crate::geom::Point {
        if !self.interactions.get(d).is_some_and(|h| h.drag_local) {
            return at;
        }
        match crate::slot::window_origin(&self.prev_tree, d) {
            Some((o, z)) if z > 0.0 => crate::geom::Point::new((at.x - o.x) / z, (at.y - o.y) / z),
            _ => at,
        }
    }

    pub fn handle_event(&mut self, event: Event) {
        match &event {
            Event::PointerDown { at } => {
                self.pointer = Some(*at);
                self.close_tip(false);
                let hit = hit_test(&self.prev_tree, *at);
                // A press inside a scroll view catches its fling.
                self.scroll_to(hit, crate::interaction::ScrollKind::Press);
                // Bubble from the hit node up to the nearest interactive ancestor:
                // a click landing on a child (e.g. a button's centered label, or a
                // field's text) must still target the interactive parent that holds
                // the handler. Press-tracking uses the nearest on_click ancestor;
                // focus uses the nearest focusable ancestor.
                self.pending_press = self.target(*at, |h| h.on_click.is_some() || h.on_double_click.is_some());
                self.press_activation = crate::clipboard::current_activation();
                self.dragging = self.target(*at, |h| h.on_drag.is_some());
                if let Some(d) = self.dragging {
                    if let Some(cb) = self.interactions.get(d).and_then(|h| h.on_drag.as_ref()) {
                        cb(crate::interaction::DragPhase::Start, self.drag_point(d, *at));
                    }
                }
                let mut new_focus = hit.and_then(|id| self.bubble_to(id, |h| h.focusable));
                if self.focused.is_some() && new_focus.and_then(|id| self.interactions.get(id))
                    .is_some_and(|h| h.retain_focus_on_press)
                {
                    new_focus = self.focused;
                }
                if self.focused != new_focus || self.focus_visible {
                    self.focused = new_focus;
                    self.focus_visible = false;
                    self.touch();
                }
                if self.pressed_vis != self.pending_press {
                    self.pressed_vis = self.pending_press;
                    self.touch();
                }
            }
            Event::PointerUp { at } => {
                self.pointer = Some(*at);
                if let Some(d) = self.dragging.take() {
                    if let Some(cb) = self.interactions.get(d).and_then(|h| h.on_drag.as_ref()) {
                        cb(crate::interaction::DragPhase::End, self.drag_point(d, *at));
                    }
                }
                let target = self.target(*at, |h| h.on_click.is_some() || h.on_double_click.is_some());
                if let (Some(pressed), Some(up)) = (self.pending_press, target) {
                    if pressed == up {
                        let activation = crate::clipboard::current_activation().or(self.press_activation);
                        if let Some(h) = self.interactions.get(pressed) {
                            if let Some(cb) = &h.on_click {
                                match activation {
                                    Some(t) => crate::clipboard::with_activation(Some(t), cb),
                                    None => cb(),
                                }
                            }
                        }
                        let is_double = self.last_click.is_some_and(|(prev_id, prev_at, prev_ms)| {
                            prev_id == pressed
                                && self.now_ms >= prev_ms
                                && (self.now_ms - prev_ms) <= DOUBLE_CLICK_MS
                                && (at.x - prev_at.x).hypot(at.y - prev_at.y) <= DOUBLE_CLICK_DIST
                        });
                        if is_double {
                            self.last_click = None;
                            if let Some(dbl_id) = self.bubble_to(pressed, |h| h.on_double_click.is_some()) {
                                if let Some(cb) = self.interactions.get(dbl_id).and_then(|h| h.on_double_click.as_ref()) {
                                    match activation {
                                        Some(t) => crate::clipboard::with_activation(Some(t), cb),
                                        None => cb(),
                                    }
                                }
                            }
                        } else {
                            self.last_click = Some((pressed, *at, self.now_ms));
                        }
                    } else {
                        self.last_click = None;
                    }
                } else {
                    self.last_click = None;
                }
                self.pending_press = None;
                self.press_activation = None;
                if self.pressed_vis.take().is_some() {
                    self.touch();
                }
            }
            Event::PointerMove { at } => {
                self.pointer = Some(*at);
                if let Some(d) = self.dragging {
                    if let Some(cb) = self.interactions.get(d).and_then(|h| h.on_drag.as_ref()) {
                        cb(crate::interaction::DragPhase::Move, self.drag_point(d, *at));
                    }
                    // A drag may need frames (a grid scrolling while a
                    // selection is held past its edge); handlers that
                    // don't say so, and frames stop.
                    self.animating = true;
                }
                let pointing = hit_test(&self.prev_tree, *at).and_then(|id| self.bubble_to(id, |h| h.on_pointer.is_some()));
                if self.pointing != pointing {
                    if let Some(cb) = self.pointing.and_then(|p| self.interactions.get(p)).and_then(|h| h.on_pointer.as_ref()) {
                        cb(None);
                    }
                    self.pointing = pointing;
                }
                if let Some(p) = pointing {
                    let local = self.drag_point(p, *at);
                    if let Some(cb) = self.interactions.get(p).and_then(|h| h.on_pointer.as_ref()) {
                        cb(Some(local));
                    }
                }
                // Hover target = nearest interactive ancestor (clickable
                // or focusable) under the pointer.
                let hover = self.target(*at, |h| h.on_click.is_some() || h.on_double_click.is_some() || h.focusable || h.tooltip);
                if self.hovered != hover {
                    self.hovered = hover;
                    self.hover_since = self.now_ms;
                    self.close_tip(true);
                    self.touch();
                }
            }
            Event::Scroll { at, dx, dy, modifiers, phase } => {
                let at = at.or(self.pointer);
                let mods = if *modifiers == Default::default() { self.modifiers } else { *modifiers };
                let hit = at.and_then(|p| hit_test(&self.prev_tree, p));
                let kind = crate::interaction::ScrollKind::Wheel { at, dx: *dx, dy: *dy, modifiers: mods, phase: *phase };
                self.scroll_to(hit, kind);
            }
            Event::Magnify { at, scale, phase } => {
                let hit = hit_test(&self.prev_tree, *at);
                let kind = crate::interaction::ScrollKind::Magnify { at: *at, scale: *scale, phase: *phase };
                self.scroll_to(hit, kind);
            }
            Event::Drop { at } => {
                self.pointer = Some(*at);
                let hit = hit_test(&self.prev_tree, *at);
                if let Some(id) = hit.and_then(|id| self.bubble_to(id, |h| h.on_drop.is_some())) {
                    if let Some(cb) = self.interactions.get(id).and_then(|h| h.on_drop.as_ref()) {
                        cb();
                    }
                }
            }
            Event::Key { kind, key, modifiers, chars } => {
                self.modifiers = *modifiers;
                if kind.pressed() {
                    self.close_tip(false);
                }
                // Tab is focus traversal, owned by the App; focused
                // widgets never see it.
                let tab_taken = !modifiers.ctrl
                    && self.focused.and_then(|f| self.interactions.get(f)).is_some_and(|h| h.takes_tab);
                if kind.pressed() && *key == Key::Tab && !tab_taken {
                    self.cycle_focus(modifiers.shift);
                    return;
                }
                let mut taken = false;
                if let Some(id) = self.focused {
                    let h = self.interactions.get(id);
                    let press = *kind == KeyEventKind::Down
                        && (*key == Key::Enter || (*key == Key::Char && chars == " "))
                        && !modifiers.ctrl && !modifiers.meta;
                    // Space or Enter press a focused control that has no key
                    // handler of its own (a button; §14.3).
                    if let Some(cb) = h.filter(|h| press && h.on_key.is_none()).and_then(|h| h.on_click.as_ref()) {
                        cb();
                        taken = true;
                    } else if let Some(t) = self.bubble_to(id, |h| h.on_key.is_some()) {
                        // Otherwise the key goes to the nearest handler up the
                        // tree: a dialog hears Escape from its focused button.
                        if let Some(cb) = self.interactions.get(t).and_then(|h| h.on_key.as_ref()) {
                            cb(&event);
                            taken = true;
                        }
                    }
                }
                // A key no one in the layer took goes to the layer itself: a
                // dialog hears Escape from the button that has focus. Escape
                // always reaches it (a slider in a panel does nothing with it).
                if !taken || (*key == Key::Escape && *kind == KeyEventKind::Down) {
                    if let Some(cb) = self.modal.filter(|m| Some(*m) != self.focused).and_then(|m| self.interactions.get(m)).and_then(|h| h.on_key.as_ref()) {
                        cb(&event);
                        taken = true;
                    }
                }
                // Navigation keys no focused widget took scroll the view
                // that has focus inside it, else the one under the pointer.
                if !taken && kind.pressed() && is_scroll_key(*key, chars, modifiers) {
                    let k = crate::interaction::ScrollKind::Key {
                        key: *key,
                        chars: chars.chars().next().unwrap_or('\0'),
                        modifiers: *modifiers,
                    };
                    let under = self.pointer.and_then(|p| hit_test(&self.prev_tree, p));
                    if !self.scroll_to(self.focused, k) && !self.scroll_to(under, k) {
                        // Neither: a window with one scroll view (a
                        // document viewer, the pointer in its margin or
                        // outside) scrolls that one.
                        let views: Vec<_> = self.prev_tree.iter().map(|(id, _)| id).filter(|&id| self.interactions.get(id).is_some_and(|h| h.on_scroll.is_some())).take(2).collect();
                        if let [only] = views[..] {
                            self.scroll_to(Some(only), k);
                        }
                    }
                }
            }
        }
    }
}

/// Keys a scroll view acts on: arrows, Page Up/Down, Home/End, Space,
/// and Ctrl with `+`, `=`, `-`, `0`.
/// Hover this long before a tooltip opens (visual language §14.2).
pub const TOOLTIP_DELAY_MS: f64 = 500.0;
/// After one closes, the next opens at once for this long.
pub const TOOLTIP_WARM_MS: f64 = 300.0;
/// Maximum interval between two clicks on the same node to fire `on_double_click`.
pub const DOUBLE_CLICK_MS: f64 = 350.0;
/// Maximum pointer movement (logical px) between two clicks of a double-click.
pub const DOUBLE_CLICK_DIST: f32 = 4.0;

fn is_scroll_key(key: Key, chars: &str, m: &crate::event::Modifiers) -> bool {
    match key {
        Key::Up | Key::Down | Key::Left | Key::Right | Key::PageUp | Key::PageDown | Key::Home | Key::End => true,
        Key::Char if chars == " " => true,
        Key::Char if m.ctrl => matches!(chars, "+" | "=" | "-" | "0"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;
    use crate::geom::Rect;
    use crate::node::Node;
    use crate::view::Ctx;

    struct Square { fill: Mutable<Color> }

    impl View for Square {
        fn render(&self, ctx: &mut Ctx) {
            ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, 16.0, 16.0),
                fill: self.fill.get_cloned(),
                radius: 0.0,
            });
        }
    }

    /// A clickable parent whose interactive handler sits on the outer node, with
    /// a non-interactive child covering the center — the button/label shape.
    struct ClickParent { fired: std::sync::Arc<AtomicBool> }
    impl View for ClickParent {
        fn render(&self, ctx: &mut Ctx) {
            let bg = ctx.tree.insert(None, Node::Rect {
                rect: Rect::new(0.0, 0.0, 100.0, 40.0),
                fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0,
            });
            // Child label covering the center — a naive hit-test returns THIS.
            ctx.tree.insert(Some(bg), Node::Rect {
                rect: Rect::new(30.0, 12.0, 40.0, 16.0),
                fill: Color::rgba(1.0, 1.0, 1.0, 1.0), radius: 0.0,
            });
            let fired = self.fired.clone();
            ctx.on_click(bg, move || fired.store(true, Ordering::SeqCst));
        }
    }

    #[test]
    fn focus_goes_on_from_a_slot_in_reading_order() {
        struct Rows;
        impl View for Rows {
            fn render(&self, ctx: &mut Ctx) {
                for y in [0.0, 40.0, 80.0] {
                    let id = ctx.add(Node::Rect { rect: Rect::new(0.0, y, 100.0, 30.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                    ctx.focusable(id);
                }
            }
        }
        let mut app = App::new(Rows);
        app.tick();
        let ys = |app: &App<Rows>| app.focused().and_then(|f| app.tree().get(f)).map(|n| n.rect().y());
        // A slot on the middle row's line, to the right of its field.
        let slot = Rect::new(120.0, 40.0, 200.0, 30.0);
        assert!(app.focus_from(slot, false));
        assert_eq!(ys(&app), Some(80.0));
        assert!(app.focus_from(slot, true));
        assert_eq!(ys(&app), Some(40.0), "back: the field on its left");
        assert!(app.focus_from(Rect::new(0.0, 40.0, 100.0, 30.0), true));
        assert_eq!(ys(&app), Some(0.0));
        assert!(app.focus_from(Rect::new(0.0, 200.0, 10.0, 10.0), false), "nothing after: wraps");
        assert_eq!(ys(&app), Some(0.0));
    }

    #[test]
    fn focus_from_takes_the_nearest_not_the_first_in_the_tree() {
        // A footer emitted first must not beat the row right after the slot.
        struct Rows;
        impl View for Rows {
            fn render(&self, ctx: &mut Ctx) {
                for y in [300.0, 0.0, 80.0] {
                    let id = ctx.add(Node::Rect { rect: Rect::new(0.0, y, 100.0, 30.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                    ctx.focusable(id);
                }
            }
        }
        let mut app = App::new(Rows);
        app.tick();
        let ys = |app: &App<Rows>| app.focused().and_then(|f| app.tree().get(f)).map(|n| n.rect().y());
        let slot = Rect::new(0.0, 40.0, 100.0, 30.0);
        assert!(app.focus_from(slot, false));
        assert_eq!(ys(&app), Some(80.0));
        assert!(app.focus_from(slot, true));
        assert_eq!(ys(&app), Some(0.0));
    }

    #[test]
    fn tab_stops_at_a_focusable_slot_and_says_so() {
        struct Form;
        impl View for Form {
            fn render(&self, ctx: &mut Ctx) {
                for (y, slot) in [(0.0, None), (40.0, Some(7u64)), (80.0, None)] {
                    let id = ctx.add(Node::Rect { rect: Rect::new(0.0, y, 100.0, 30.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                    ctx.focusable(id);
                    if let Some(k) = slot { ctx.slot(id, k) }
                }
            }
        }
        let mut app = App::new(Form);
        app.tick();
        let tab = |app: &mut App<Form>, shift: bool| app.handle_event(Event::Key { kind: crate::event::KeyEventKind::Down, key: crate::event::Key::Tab, modifiers: crate::event::Modifiers { shift, ..Default::default() }, chars: String::new() });
        tab(&mut app, false);
        assert_eq!(app.take_slot_entered(), None, "the first row is Pergola's");
        tab(&mut app, false);
        assert_eq!(app.take_slot_entered(), Some((7, true)), "Tab reached the slot");
        assert_eq!(app.take_slot_entered(), None, "said once");
        assert_eq!(app.slot_rect(7).map(|r| r.y()), Some(40.0));
        // The child gives focus back past its end: on to the next row.
        assert!(app.focus_from(app.slot_rect(7).unwrap(), false));
        assert_eq!(app.take_slot_entered(), None);
        tab(&mut app, true);
        assert_eq!(app.take_slot_entered(), Some((7, false)), "Shift+Tab back into it");
    }

    #[test]
    fn a_click_runs_with_its_press_token() {
        type Seen = std::sync::Arc<std::sync::Mutex<Option<crate::clipboard::Token>>>;
        struct Tokened(Seen);
        impl View for Tokened {
            fn render(&self, ctx: &mut Ctx) {
                let bg = ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, 0.0, 100.0, 40.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                let s = self.0.clone();
                ctx.on_click(bg, move || *s.lock().unwrap() = crate::clipboard::current_activation());
            }
        }
        let seen: Seen = Default::default();
        let mut app = App::new(Tokened(seen.clone()));
        app.tick();
        let at = crate::geom::Point::new(50.0, 20.0);
        app.handle_event_activated(Event::PointerDown { at }, Some([9; 16]));
        app.handle_event_activated(Event::PointerUp { at }, None);
        assert_eq!(*seen.lock().unwrap(), Some([9; 16]), "the release carries no token; the press's is used");
        app.handle_event_activated(Event::PointerDown { at }, None);
        app.handle_event_activated(Event::PointerUp { at }, None);
        assert_eq!(*seen.lock().unwrap(), None, "and only that press's");
    }

    #[test]
    fn click_on_child_bubbles_to_parent_on_click() {
        let fired = std::sync::Arc::new(AtomicBool::new(false));
        let mut app = App::new(ClickParent { fired: fired.clone() });
        app.tick(); // render → prev_tree + interactions
        // (50,20) is inside the child rect (30..70, 12..28) — which has no handler;
        // the press must bubble to the parent's on_click. Regression: previously
        // hit_test returned the child and the click was silently dropped.
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(50.0, 20.0) });
        app.handle_event(Event::PointerUp { at: crate::geom::Point::new(50.0, 20.0) });
        assert!(fired.load(Ordering::SeqCst), "on_click must fire via bubbling from a child hit");
    }

    /// A list row drawn as its hit rect, then its words as a sibling on
    /// top; and beside it a row covered by an opaque panel with no handler.
    struct WordsOverRow(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);
    impl View for WordsOverRow {
        fn render(&self, ctx: &mut Ctx) {
            for (y, name) in [(0.0, "row"), (50.0, "covered")] {
                let row = ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, y, 200.0, 40.0), fill: Color::rgba(0.0, 0.0, 0.0, 0.0), radius: 0.0 });
                let seen = self.0.clone();
                ctx.on_click(row, move || seen.lock().unwrap().push(name));
            }
            ctx.tree.insert(None, Node::Text { rect: Rect::new(10.0, 10.0, 120.0, 20.0), content: "notes.txt".into(), style: crate::TextStyle { family: "sans".into(), size: 13.0, weight: crate::theme::Weight::Regular, color: Color::rgba(0.0, 0.0, 0.0, 1.0) } });
            ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, 50.0, 200.0, 40.0), fill: Color::rgba(1.0, 1.0, 1.0, 1.0), radius: 0.0 });
            // A hint floating in a see-through overlay over the first row.
            let overlay = ctx.tree.insert(None, Node::vstack(Rect::new(150.0, 10.0, 40.0, 20.0), 0.0));
            ctx.tree.insert(Some(overlay), Node::Text { rect: Rect::new(150.0, 10.0, 40.0, 20.0), content: "hint".into(), style: crate::TextStyle { family: "sans".into(), size: 13.0, weight: crate::theme::Weight::Regular, color: Color::rgba(0.0, 0.0, 0.0, 1.0) } });
            let seen = self.0.clone();
            let dragged = ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, 100.0, 200.0, 40.0), fill: Color::rgba(0.0, 0.0, 0.0, 0.0), radius: 0.0 });
            ctx.on_drag(dragged, move |phase, _| if phase == crate::interaction::DragPhase::Start { seen.lock().unwrap().push("drag") });
            ctx.tree.insert(None, Node::Text { rect: Rect::new(10.0, 110.0, 120.0, 20.0), content: "drag me".into(), style: crate::TextStyle { family: "sans".into(), size: 13.0, weight: crate::theme::Weight::Regular, color: Color::rgba(0.0, 0.0, 0.0, 1.0) } });
        }
    }

    #[test]
    fn a_press_on_words_reaches_their_row_but_not_through_a_panel_or_overlay() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>> = Default::default();
        let mut app = App::new(WordsOverRow(seen.clone()));
        app.tick();
        for at in [crate::geom::Point::new(20.0, 20.0), crate::geom::Point::new(20.0, 70.0), crate::geom::Point::new(160.0, 20.0), crate::geom::Point::new(20.0, 120.0)] {
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
        }
        assert_eq!(*seen.lock().unwrap(), ["row", "drag"], "the label passes the press (and a drag) on; the panel and the overlay's hint keep it");
    }

    /// Two focusable rects side by side — the Tab-cycling shape.
    struct TwoFields;
    impl View for TwoFields {
        fn render(&self, ctx: &mut Ctx) {
            for i in 0..2 {
                let id = ctx.tree.insert(None, Node::Rect {
                    rect: Rect::new(i as f32 * 60.0, 0.0, 50.0, 20.0),
                    fill: Color::rgba(0.5, 0.5, 0.5, 1.0), radius: 0.0,
                });
                ctx.focusable(id);
            }
        }
    }

    /// A rect at (100, 50) hearing the pointer over it.
    struct Pointed(std::sync::Arc<std::sync::Mutex<Vec<Option<(f32, f32)>>>>);
    impl View for Pointed {
        fn render(&self, ctx: &mut Ctx) {
            let id = ctx.tree.insert(None, Node::Rect { rect: Rect::new(100.0, 50.0, 80.0, 40.0), fill: Color::rgba(0.5, 0.5, 0.5, 1.0), radius: 0.0 });
            let heard = self.0.clone();
            ctx.on_pointer_local(id, move |p| heard.lock().unwrap().push(p.map(|p| (p.x, p.y))));
        }
    }

    #[test]
    fn the_pointer_is_heard_over_a_node_in_its_own_units_and_when_it_leaves() {
        let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut app = App::new(Pointed(heard.clone()));
        app.tick();
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(10.0, 10.0) });
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(110.0, 60.0) });
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(130.0, 70.0) });
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(300.0, 70.0) });
        assert_eq!(*heard.lock().unwrap(), vec![Some((10.0, 10.0)), Some((30.0, 20.0)), None]);
    }

    #[test]
    fn hover_change_marks_dirty_and_reaches_render_state() {
        let fired = std::sync::Arc::new(AtomicBool::new(false));
        let mut app = App::new(ClickParent { fired });
        app.tick();
        assert!(!app.is_dirty());
        // Move onto the interactive parent: dirty, hovered set.
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(50.0, 20.0) });
        assert!(app.is_dirty());
        app.tick();
        // Move within the same target: no spurious dirty.
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(60.0, 20.0) });
        assert!(!app.is_dirty());
        // Move off: dirty again, hover cleared.
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(500.0, 500.0) });
        assert!(app.is_dirty());
    }

    #[test]
    fn tab_cycles_focus_and_shift_tab_reverses() {
        let mut app = App::new(TwoFields);
        app.tick();
        let tab = |shift| Event::Key {
            kind: crate::event::KeyEventKind::Down,
            key: crate::event::Key::Tab,
            modifiers: crate::event::Modifiers { shift, ..Default::default() },
            chars: String::new(),
        };
        assert_eq!(app.focused(), None);
        app.handle_event(tab(false));
        let first = app.focused().expect("tab focuses first focusable");
        app.handle_event(tab(false));
        let second = app.focused().unwrap();
        assert_ne!(first, second);
        app.handle_event(tab(false));
        assert_eq!(app.focused(), Some(first), "wraps around");
        app.handle_event(tab(true));
        assert_eq!(app.focused(), Some(second), "shift-tab reverses");
    }

    #[test]
    fn only_keyboard_focus_shows_the_ring() {
        let mut app = App::new(TwoFields);
        app.tick();
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(10.0, 10.0) });
        assert!(app.focused().is_some());
        assert!(!app.focus_visible, "a click focuses without a ring");
        app.handle_event(Event::Key {
            kind: crate::event::KeyEventKind::Down,
            key: crate::event::Key::Tab,
            modifiers: Default::default(),
            chars: String::new(),
        });
        assert!(app.focus_visible, "Tab shows it");
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(10.0, 10.0) });
        assert!(!app.focus_visible, "and the pointer hides it again");
    }

    /// An editor (autofocused, so the layer keys go to) under a bar that
    /// takes focus for a while: once the bar goes, a key with nothing
    /// focused reaches the editor again.
    #[test]
    fn the_layer_under_a_bar_hears_keys_again_when_it_goes() {
        struct Editor(Mutable<bool>, std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl View for Editor {
            fn render(&self, ctx: &mut crate::view::Ctx) {
                ctx.key(1);
                let ed = ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, 0.0, 100.0, 100.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                ctx.autofocus(ed);
                let heard = self.1.clone();
                ctx.on_key(ed, move |_| { heard.fetch_add(1, Ordering::SeqCst); });
                if self.0.get() {
                    ctx.key(2);
                    let bar = ctx.tree.insert(None, Node::Rect { rect: Rect::new(0.0, 0.0, 50.0, 10.0), fill: Color::rgba(1.0, 1.0, 1.0, 1.0), radius: 0.0 });
                    ctx.autofocus(bar);
                }
            }
        }
        let bar = Mutable::new(false);
        let heard = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut app = App::new(Editor(bar.clone(), heard.clone()));
        let key = || Event::Key { kind: crate::event::KeyEventKind::Down, key: crate::event::Key::Char, modifiers: Default::default(), chars: "a".into() };
        app.tick();
        // A press on nothing focusable: the key still reaches the editor.
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(500.0, 500.0) });
        app.handle_event(key());
        assert_eq!(heard.load(Ordering::SeqCst), 1);
        bar.set(true);
        app.invalidate();
        app.tick();
        bar.set(false);
        app.invalidate();
        app.tick();
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(500.0, 500.0) });
        app.handle_event(key());
        assert_eq!(heard.load(Ordering::SeqCst), 2, "the editor is the layer again");
    }

    /// A node gone in a tick that also resends everything (a resize) is
    /// still removed: frescod would otherwise keep drawing it.
    #[test]
    fn a_resend_still_removes_what_went() {
        struct Two(Mutable<bool>);
        impl View for Two {
            fn render(&self, ctx: &mut crate::view::Ctx) {
                let y = if self.0.get() { 40.0 } else { 0.0 };
                if !self.0.get() {
                    ctx.add(crate::Node::Rect { rect: crate::Rect::new(0.0, 0.0, 5.0, 5.0), fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                }
                ctx.add(crate::Node::Rect { rect: crate::Rect::new(0.0, y, 10.0, 10.0), fill: Color::rgba(1.0, 0.0, 0.0, 1.0), radius: 0.0 });
            }
        }
        let dirty = Arc::new(AtomicBool::new(true));
        let moved = Mutable::with_dirty(false, Arc::clone(&dirty));
        let mut app = App::new_with_flag(Two(moved.clone()), dirty);
        let first = app.tick();
        assert_eq!(first.len(), 2);
        moved.set(true);
        app.resend_all();
        let d = app.tick();
        let added: Vec<NodeId> = d.iter().filter_map(|d| match d { NodeDelta::Added { id, .. } => Some(*id), _ => None }).collect();
        let removed: Vec<NodeId> = d.iter().filter_map(|d| match d { NodeDelta::Removed { id } => Some(*id), _ => None }).collect();
        assert_eq!(added.len(), 1, "{d:?}");
        let before: Vec<NodeId> = first.iter().filter_map(|d| match d { NodeDelta::Added { id, .. } => Some(*id), _ => None }).collect();
        let gone: Vec<NodeId> = before.into_iter().filter(|id| !added.contains(id)).collect();
        assert!(!gone.is_empty(), "something went: {first:?} -> {d:?}");
        assert_eq!(removed, gone, "what went is removed");
        assert!(matches!(d[0], NodeDelta::Removed { .. }), "removals first");
    }

    #[test]
    fn first_tick_renders_everything() {
        let mut app = App::new(Square { fill: Mutable::new(Color::rgba(1.0, 0.0, 0.0, 1.0)) });
        let d = app.tick();
        assert_eq!(d.len(), 1);
        assert!(matches!(d[0], NodeDelta::Added { .. }));
    }

    #[test]
    fn second_tick_with_no_changes_emits_nothing() {
        let red = Color::rgba(1.0, 0.0, 0.0, 1.0);
        let mut app = App::new(Square { fill: Mutable::new(red) });
        let _ = app.tick();
        let d = app.tick();
        // No signal was set; dirty flag is clear; no work done.
        assert!(d.is_empty());
    }

    #[test]
    fn signal_change_marks_dirty_and_emits_changed() {
        let red = Color::rgba(1.0, 0.0, 0.0, 1.0);
        let blue = Color::rgba(0.0, 0.0, 1.0, 1.0);

        // Pre-build the cell with the app's dirty flag.
        let dirty = Arc::new(AtomicBool::new(true));
        let fill = Mutable::with_dirty(red, Arc::clone(&dirty));
        let mut app = App::new_with_flag(Square { fill: fill.clone() }, dirty);

        // First tick: Added.
        let d = app.tick();
        assert_eq!(d.len(), 1);
        assert!(matches!(d[0], NodeDelta::Added { .. }));

        // No change: clean.
        assert!(!app.is_dirty());

        // Mutate signal: should trip dirty.
        fill.set(blue);
        assert!(app.is_dirty());

        // Tick: Changed.
        let d = app.tick();
        assert_eq!(d.len(), 1);
        assert!(matches!(d[0], NodeDelta::Changed { .. }));

        // Now clean again.
        assert!(!app.is_dirty());
    }

    struct Tipped;
    impl View for Tipped {
        fn render(&self, ctx: &mut Ctx) {
            crate::widgets::Button::ghost("A").at(0.0, 0.0).width(40.0).tooltip("First").on_click(|| {}).render(ctx);
            crate::widgets::Button::ghost("B").at(100.0, 0.0).width(40.0).tooltip("Second").on_click(|| {}).render(ctx);
        }
    }

    fn tip_text(app: &App<Tipped>) -> Option<String> {
        app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, .. } if content == "First" || content == "Second" => Some(content.clone()),
            _ => None,
        })
    }

    #[test]
    fn a_tooltip_waits_for_the_hover_delay_and_moves_on_at_once() {
        let mut app = App::new(Tipped);
        app.tick();
        app.set_time(1000.0);
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(20.0, 10.0) });
        app.tick();
        assert_eq!(tip_text(&app), None, "not yet");
        assert_eq!(app.wake_at(), Some(1500.0), "the loop wakes for it");
        app.set_time(1499.0);
        app.tick();
        assert_eq!(tip_text(&app), None);
        app.set_time(1500.0);
        app.tick();
        assert_eq!(tip_text(&app).as_deref(), Some("First"));
        // Straight to the next one: no second wait.
        app.set_time(1600.0);
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(120.0, 10.0) });
        app.tick();
        assert_eq!(tip_text(&app).as_deref(), Some("Second"));
        // A press closes it, and it stays shut while the pointer stays.
        app.handle_event(Event::PointerDown { at: crate::geom::Point::new(120.0, 10.0) });
        app.handle_event(Event::PointerUp { at: crate::geom::Point::new(120.0, 10.0) });
        app.set_time(5000.0);
        app.tick();
        assert_eq!(tip_text(&app), None);
        assert_eq!(app.wake_at(), None);
    }

    #[test]
    fn tooltip_clamps_horizontally_and_flips_above_bottom_edge() {
        struct EdgeButtons;
        impl View for EdgeButtons {
            fn render(&self, ctx: &mut Ctx) {
                // Full-screen root container (tests headless root-bounds fallback too).
                ctx.add(Node::Rect {
                    rect: Rect::new(0.0, 0.0, 400.0, 300.0),
                    fill: Color::TRANSPARENT,
                    radius: 0.0,
                });
                // Left edge button
                crate::widgets::Button::ghost("L").at(2.0, 10.0).width(24.0).tooltip("Left edge tooltip text").on_click(|| {}).render(ctx);
                // Right edge button
                crate::widgets::Button::ghost("R").at(374.0, 10.0).width(24.0).tooltip("Right edge tooltip text").on_click(|| {}).render(ctx);
                // Bottom edge button
                crate::widgets::Button::ghost("B").at(180.0, 272.0).width(40.0).tooltip("Bottom edge tooltip").on_click(|| {}).render(ctx);
            }
        }
        let find_tip_rect = |app: &App<EdgeButtons>, label: &str| -> Rect {
            let text_id = app.tree().iter().find_map(|(id, n)| match n {
                Node::Text { content, .. } if content == label => Some(id),
                _ => None,
            }).expect("tooltip text should be present");
            let bg_id = app.tree().parent_of(text_id).expect("tooltip text has bg parent");
            app.tree().get(bg_id).unwrap().rect()
        };

        let mut app = App::new(EdgeButtons);
        app.set_viewport(crate::geom::Size::new(400.0, 300.0));
        app.tick();

        // Left edge: clamped >= 4.0
        app.set_time(0.0);
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(14.0, 20.0) });
        app.set_time(600.0);
        app.tick();
        let left_r = find_tip_rect(&app, "Left edge tooltip text");
        assert!(left_r.x() >= 4.0, "left tooltip must stay >= 4px: {left_r:?}");

        // Right edge: right bound <= 396.0
        app.set_time(650.0);
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(386.0, 20.0) });
        app.tick();
        let right_r = find_tip_rect(&app, "Right edge tooltip text");
        assert!(right_r.x() + right_r.w() <= 396.01, "right tooltip must stay inside viewport: {right_r:?}");

        // Bottom edge: flips above anchor (y + h <= 272.0)
        app.set_time(700.0);
        app.handle_event(Event::PointerMove { at: crate::geom::Point::new(200.0, 285.0) });
        app.tick();
        let bot_r = find_tip_rect(&app, "Bottom edge tooltip");
        assert!(bot_r.y() + bot_r.h() <= 272.0, "bottom tooltip must flip above anchor: {bot_r:?}");
        assert!(bot_r.y() >= 4.0, "flipped tooltip must stay >= 4px: {bot_r:?}");

        // Without explicit set_viewport, headless root bounds (400x300) still clamp & flip.
        let mut headless = App::new(EdgeButtons);
        headless.tick();
        headless.set_time(0.0);
        headless.handle_event(Event::PointerMove { at: crate::geom::Point::new(200.0, 285.0) });
        headless.set_time(600.0);
        headless.tick();
        let bot_headless = find_tip_rect(&headless, "Bottom edge tooltip");
        assert!(bot_headless.y() + bot_headless.h() <= 272.0, "headless fallback must flip above anchor: {bot_headless:?}");
    }

    #[test]
    fn double_click_enforces_time_distance_and_pair_reset() {
        use std::sync::atomic::AtomicUsize;
        struct DblTarget {
            clicks: Arc<AtomicUsize>,
            dbls: Arc<AtomicUsize>,
        }
        impl View for DblTarget {
            fn render(&self, ctx: &mut Ctx) {
                let id = ctx.add(Node::Rect {
                    rect: Rect::new(0.0, 0.0, 100.0, 40.0),
                    fill: Color::rgba(0.5, 0.5, 0.5, 1.0),
                    radius: 0.0,
                });
                let c = self.clicks.clone();
                let d = self.dbls.clone();
                ctx.on_click(id, move || { c.fetch_add(1, Ordering::SeqCst); });
                ctx.on_double_click(id, move || { d.fetch_add(1, Ordering::SeqCst); });
            }
        }
        let clicks = Arc::new(AtomicUsize::new(0));
        let dbls = Arc::new(AtomicUsize::new(0));
        let mut app = App::new(DblTarget { clicks: clicks.clone(), dbls: dbls.clone() });
        app.tick();

        let do_click = |app: &mut App<DblTarget>, t: f64, x: f32, y: f32| {
            app.set_time(t);
            app.handle_event(Event::PointerDown { at: crate::geom::Point::new(x, y) });
            app.handle_event(Event::PointerUp { at: crate::geom::Point::new(x, y) });
        };

        // Two clicks within 350ms and <= 4px -> 1 double click.
        do_click(&mut app, 100.0, 20.0, 20.0);
        do_click(&mut app, 300.0, 22.0, 22.0);
        assert_eq!(clicks.load(Ordering::SeqCst), 2);
        assert_eq!(dbls.load(Ordering::SeqCst), 1);

        // Immediate 3rd click starts a fresh pair (does NOT fire a 2nd double click).
        do_click(&mut app, 400.0, 22.0, 22.0);
        assert_eq!(dbls.load(Ordering::SeqCst), 1);

        // Next click > 350ms later -> not a double click.
        do_click(&mut app, 800.0, 22.0, 22.0);
        assert_eq!(dbls.load(Ordering::SeqCst), 1);

        // Next click within 350ms but > 4px away -> not a double click.
        do_click(&mut app, 900.0, 30.0, 22.0);
        assert_eq!(dbls.load(Ordering::SeqCst), 1);

        // Next click within 350ms and <= 4px from (30, 22) -> fires 2nd double click.
        do_click(&mut app, 1250.0, 30.0, 25.0);
        assert_eq!(dbls.load(Ordering::SeqCst), 2);
    }
}
