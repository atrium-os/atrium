//! Handlers attached to nodes during a render pass.
//!
//! Each `View::render` rebuilds the handler table from scratch,
//! parallel to the `NodeTree`. The App keeps the most recent table
//! and uses it to dispatch events.
//!
//! Phase-3 ships the `on_click` handler — fired on `PointerUp` when
//! `PointerDown` happened on the same node. Keyboard handlers
//! (`on_key`, `on_char`) and focus management arrive in phase-3.5.

use std::collections::HashMap;

use crate::event::{Event, Key, Modifiers};
use crate::geom::Point;
use crate::node::{Node, NodeId};

pub type ClickHandler = Box<dyn Fn() + 'static>;
/// Receives the full key event so handlers can match by kind, key,
/// modifiers, and consume `chars`. TextField uses this to append
/// text input.
pub type KeyHandler = Box<dyn Fn(&Event) + 'static>;

/// What a scroll view is asked to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollKind {
    /// A wheel or trackpad delta (px) with the pointer at `at`.
    Wheel { at: Option<Point>, dx: f32, dy: f32, modifiers: Modifiers, phase: crate::event::ScrollPhase },
    /// A touchpad pinch about `at`: `scale` against the gesture's start.
    Magnify { at: Point, scale: f32, phase: crate::event::ScrollPhase },
    /// A navigation key: arrows, Page Up/Down, Home/End, Space, and with
    /// Ctrl the zoom keys (`+`, `-`, `0` arrive as `Key::Char` + `chars`).
    Key { key: Key, chars: char, modifiers: Modifiers },
    /// A press inside the view (catches a fling).
    Press,
}

/// A scroll input, with the clock and the view's node as last laid out
/// (its box and `content_h`).
pub struct ScrollInput<'a> {
    pub kind: ScrollKind,
    /// App time, ms.
    pub t: f64,
    pub node: &'a Node,
}

pub type ScrollHandler = Box<dyn Fn(&ScrollInput) + 'static>;
/// Called once per frame while the app animates, with the app time (ms)
/// and the node as last laid out. Returns whether it still needs frames.
pub type FrameHandler = Box<dyn Fn(f64, &Node) -> bool + 'static>;

/// A press held and moved: where it started, moved, and ended (window px).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragPhase { Start, Move, End }
pub type DragHandler = Box<dyn Fn(DragPhase, Point) + 'static>;
/// Where the pointer is over a node (its own layout units), or `None` when
/// it left.
pub type PointerHandler = Box<dyn Fn(Option<Point>) + 'static>;

#[derive(Default)]
pub struct Handlers {
    pub on_click: Option<ClickHandler>,
    /// Fired on the second click of a double-click (`<= 350 ms`, `<= 4 px`)
    /// on the same node.
    pub on_double_click: Option<ClickHandler>,
    /// A pop-up root ([`crate::view::Ctx::popup`]): frescod dismissed its
    /// window (a press outside, focus elsewhere).
    pub on_dismiss: Option<ClickHandler>,
    pub on_key: Option<KeyHandler>,
    /// When `true`, this node can take keyboard focus. Pointer-down
    /// on a focusable node sets focus; Tab navigates among focusables.
    pub focusable: bool,
    /// A toolbar action can keep an existing editor focused on pointer press.
    pub retain_focus_on_press: bool,
    /// Tab (without Ctrl) goes to this node's key handler when it has
    /// focus, not to focus traversal: a code editor indents with it.
    /// Ctrl+Tab still moves focus.
    pub takes_tab: bool,
    /// Take focus when this node first appears ([`crate::view::Ctx::autofocus`]).
    pub autofocus: bool,
    /// Shows a tooltip on hover ([`crate::view::Ctx::tooltip`]).
    pub tooltip: bool,
    /// Wheel, navigation keys and presses for a scroll view.
    pub on_scroll: Option<ScrollHandler>,
    /// A per-frame step (a fling, an eased jump, a zoom settling).
    pub on_frame: Option<FrameHandler>,
    /// A scroll view's content reflowed (text size, width): the position
    /// that keeps the reader's place, and the node as laid out.
    pub on_reflow: Option<FrameHandler>,
    /// A drop from another window landed on this node (tabula.md §4).
    pub on_drop: Option<ClickHandler>,
    /// A press on this node, then every move until release, goes here (a
    /// slider's thumb follows the pointer even off the track).
    pub on_drag: Option<DragHandler>,
    /// `on_drag` gets points relative to the node's own top-left, in its
    /// layout units ([`crate::view::Ctx::on_drag_local`]), not window px.
    pub drag_local: bool,
    /// Every move of the pointer over this node, relative to its top-left
    /// ([`crate::view::Ctx::on_pointer_local`]), and `None` when it leaves.
    pub on_pointer: Option<PointerHandler>,
    /// This node is where another process's surface is embedded (a Limen
    /// slot, e.g. Arca's credential field): the App reports its window
    /// rect to the binder whenever it changes ([`crate::slot`]).
    pub slot: Option<crate::slot::SlotKey>,
}

impl Handlers {
    pub fn new() -> Self { Self::default() }
}

/// The handler set for a single render pass — keyed by NodeId.
#[derive(Default)]
pub struct Interactions {
    pub by_node: HashMap<NodeId, Handlers>,
}

impl Interactions {
    pub fn new() -> Self { Self::default() }

    /// Get-or-insert the Handlers for `id`. Used by `Ctx::on_click`
    /// and the (future) `on_key` to attach handlers without
    /// requiring nodes to know they're interactive at construction
    /// time.
    pub fn entry(&mut self, id: NodeId) -> &mut Handlers {
        self.by_node.entry(id).or_default()
    }

    pub fn get(&self, id: NodeId) -> Option<&Handlers> {
        self.by_node.get(&id)
    }
}
