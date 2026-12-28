//! FEN1 v2 retained scenegraph translation (`NODE_SET_RECT_ROUNDED`, `NODE_SET_GROUP`,
//! `NODE_PLACE`, `NODE_SET_FILL`, `NODE_SET_FILL_TRANSFORM`, `NODE_SET_TEXTURE_XF`,
//! `NODE_SET_TEXT_RUN`, `NODE_SET_GLYPH_RUN`, `NODE_SET_TEXTURE_PERSP`), IEC 61966-2-1
//! sRGB-to-linear conversion, and per-window retained node/group cap and tree-invariant tracking.

use std::collections::HashMap;

use fresco_protocol::{FillPaint as FrescoFillPaint, GradientStop as FrescoGradientStop};
use peregrinus_wire::FillPaint as WireFillPaint;

use crate::error::BridgeError;

/// Maximum retained FEN1 v2 scene nodes per guest window.
pub const MAX_V2_NODES_PER_WINDOW: usize = 16_384;
/// Maximum retained FEN1 v2 group nodes per guest window (`fresco_protocol::GROUP_MAX_COUNT`).
pub const MAX_V2_GROUPS_PER_WINDOW: usize = 4_096;
/// Maximum FEN1 v2 group nesting depth (`fresco_protocol::GROUP_MAX_DEPTH`).
pub const MAX_V2_GROUP_DEPTH: usize = 32;
/// Maximum open fonts per FEN1 connection.
pub const MAX_V2_FONTS_PER_CONN: usize = 64;
/// Maximum live popups per FEN1 connection.
pub const MAX_V2_POPUPS_PER_CONN: usize = 16;

/// Convert one sRGB 8-bit colour channel to linear light using the exact
/// IEC 61966-2-1 transfer function (matching `pergola/src/color.rs`).
#[inline]
pub fn srgb_byte_to_linear(byte: u8) -> f32 {
    let v = f32::from(byte) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert sRGB RGBA8 (`[r, g, b, a]`, straight alpha) into Fresco's linear RGB
/// with straight linear alpha `[r_lin, g_lin, b_lin, a]`.
///
/// Used for `RectParams`, `FillPaint::Solid`, `TextRunInstallPayload`, and `GlyphRunParams`.
#[inline]
pub fn srgb_to_linear_rgba(rgba: [u8; 4]) -> [f32; 4] {
    [
        srgb_byte_to_linear(rgba[0]),
        srgb_byte_to_linear(rgba[1]),
        srgb_byte_to_linear(rgba[2]),
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Convert sRGB RGBA8 (`[r, g, b, a]`, straight alpha) into normalised sRGB `f32`
/// channels **without** linearization.
///
/// Used exclusively for `fresco_protocol::GradientStop`, which Fresco expects
/// in sRGB with straight alpha (CSS gradient interpolation semantics).
#[inline]
pub fn srgb_rgba_to_f32(rgba: [u8; 4]) -> [f32; 4] {
    [
        f32::from(rgba[0]) / 255.0,
        f32::from(rgba[1]) / 255.0,
        f32::from(rgba[2]) / 255.0,
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Translate a FEN1 v2 [`peregrinus_wire::FillPaint`] into a
/// [`fresco_protocol::FillPaint`], applying IEC 61966-2-1 linearization to
/// `Solid` while keeping `GradientStop` colours in sRGB.
pub fn translate_fill_paint(paint: &WireFillPaint) -> FrescoFillPaint {
    match paint {
        WireFillPaint::Solid { rgba } => {
            let [r, g, b, a] = srgb_to_linear_rgba(*rgba);
            FrescoFillPaint::Solid { r, g, b, a }
        }
        WireFillPaint::Linear {
            x0,
            y0,
            x1,
            y1,
            stops,
        } => FrescoFillPaint::Linear {
            x0: *x0,
            y0: *y0,
            x1: *x1,
            y1: *y1,
            stops: stops
                .iter()
                .map(|s| {
                    let [r, g, b, a] = srgb_rgba_to_f32(s.rgba);
                    FrescoGradientStop {
                        offset: s.offset,
                        r,
                        g,
                        b,
                        a,
                    }
                })
                .collect(),
        },
        WireFillPaint::Radial {
            cx,
            cy,
            radius,
            stops,
        } => FrescoFillPaint::Radial {
            cx: *cx,
            cy: *cy,
            radius: *radius,
            stops: stops
                .iter()
                .map(|s| {
                    let [r, g, b, a] = srgb_rgba_to_f32(s.rgba);
                    FrescoGradientStop {
                        offset: s.offset,
                        r,
                        g,
                        b,
                        a,
                    }
                })
                .collect(),
        },
    }
}

/// Retained node kind tracked per guest window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Rect,
    Fill,
    TextureXf,
    TexturePersp,
    TextRun,
    GlyphRun,
    Group,
}

/// Bridge-side bookkeeping for one retained scene node in a guest window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedNode {
    pub fresco_id: u32,
    pub kind: NodeKind,
    /// Guest `node_id` of the parent group, if placed (`None` = window root).
    pub parent: Option<u32>,
    /// Sibling paint order (`GroupParams::order` / `PlaceParams::order`).
    pub order: u32,
}

/// Per-window retained scenegraph state mirroring `fresco-scene-server` group
/// and node invariants.
///
/// Invariants maintained after every committed mutation:
/// - `self.nodes.len() <= MAX_V2_NODES_PER_WINDOW`
/// - `self.group_count <= MAX_V2_GROUPS_PER_WINDOW`
/// - `self.group_count` equals the count of entries with `kind == NodeKind::Group`
/// - Every `node.parent == Some(p)` refers to an existing `NodeKind::Group`
/// - The parent graph is acyclic and every group has `depth_of(g) <= MAX_V2_GROUP_DEPTH`
#[derive(Debug, Default)]
pub struct WindowSceneV2State {
    nodes: HashMap<u32, TrackedNode>,
    group_count: usize,
}

impl WindowSceneV2State {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn group_count(&self) -> usize {
        self.group_count
    }

    pub fn get(&self, guest_id: u32) -> Option<TrackedNode> {
        self.nodes.get(&guest_id).copied()
    }

    pub fn lookup_fresco_id(&self, guest_id: u32) -> Option<u32> {
        self.nodes.get(&guest_id).map(|n| n.fresco_id)
    }

    /// Depth of `guest_id` in the parent chain (`parent == None` has depth `1`).
    /// Strictly bounded to `MAX_V2_GROUP_DEPTH + 1` steps.
    pub fn depth_of(&self, mut guest_id: u32) -> usize {
        let mut depth = 0usize;
        for _ in 0..=MAX_V2_GROUP_DEPTH {
            let Some(node) = self.nodes.get(&guest_id) else {
                break;
            };
            depth += 1;
            match node.parent {
                Some(p) => guest_id = p,
                None => break,
            }
        }
        depth
    }

    fn children_index(&self) -> HashMap<u32, Vec<u32>> {
        let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&id, node) in &self.nodes {
            if let Some(p) = node.parent {
                kids.entry(p).or_default().push(id);
            }
        }
        kids
    }

    /// Group-only subtree height rooted at `root_group` (`root_group` alone = `1`,
    /// `root_group -> child_group` = `2`; leaves do not add height).
    fn group_height(&self, root_group: u32, kids: &HashMap<u32, Vec<u32>>) -> usize {
        let max_visits = self.nodes.len().saturating_add(1);
        let mut stack = vec![(root_group, 1usize)];
        let mut max_h = 1usize;
        let mut visited = 0usize;
        while let Some((cur, h)) = stack.pop() {
            visited += 1;
            if visited > max_visits {
                return MAX_V2_GROUP_DEPTH.saturating_add(1);
            }
            if h > max_h {
                max_h = h;
            }
            if h > MAX_V2_GROUP_DEPTH {
                return MAX_V2_GROUP_DEPTH.saturating_add(1);
            }
            if let Some(children) = kids.get(&cur) {
                for &c in children {
                    if self
                        .nodes
                        .get(&c)
                        .is_some_and(|n| n.kind == NodeKind::Group)
                    {
                        stack.push((c, h.saturating_add(1)));
                    }
                }
            }
        }
        max_h
    }

    /// Validate `parent` existence, group kind, acyclicity, and group nesting depth.
    /// Returns the translated Fresco `parent` ID on success.
    fn validate_parent(
        &self,
        guest_id: u32,
        is_group_target: bool,
        is_existing_group: bool,
        parent: Option<u32>,
    ) -> Result<Option<u32>, BridgeError> {
        let Some(p) = parent else {
            return Ok(None);
        };
        let Some(p_node) = self.nodes.get(&p) else {
            return Err(BridgeError::Invalid("scene parent group does not exist"));
        };
        if p_node.kind != NodeKind::Group {
            return Err(BridgeError::Invalid("scene parent is not a group"));
        }

        // Bounded ancestor walk detects both self-parenting and descendant cycles.
        let mut cur = Some(p);
        for _ in 0..=MAX_V2_GROUP_DEPTH {
            let Some(id) = cur else {
                break;
            };
            if id == guest_id {
                return Err(BridgeError::Invalid("scene group cycle detected"));
            }
            cur = self.nodes.get(&id).and_then(|n| n.parent);
        }

        let parent_depth = self.depth_of(p);
        if is_group_target {
            let subtree_h = if is_existing_group {
                let kids = self.children_index();
                self.group_height(guest_id, &kids)
            } else {
                1
            };
            if parent_depth.saturating_add(subtree_h) > MAX_V2_GROUP_DEPTH {
                return Err(BridgeError::Invalid(
                    "scene group nesting exceeds MAX_V2_GROUP_DEPTH",
                ));
            }
        } else if parent_depth > MAX_V2_GROUP_DEPTH {
            return Err(BridgeError::Invalid(
                "scene group nesting exceeds MAX_V2_GROUP_DEPTH",
            ));
        }

        Ok(Some(p_node.fresco_id))
    }

    /// Phase 1 for leaf ops (`Rect`, `RectRounded`, `Fill`, `TextureXf`, `TextRun`).
    ///
    /// Returns `Ok(Some(existing_fresco_id))` if `guest_id` already exists (updating
    /// an existing node at cap is allowed), or `Ok(None)` when the caller should
    /// allocate a fresh Fresco node ID.
    pub fn plan_leaf(&self, guest_id: u32) -> Result<Option<u32>, BridgeError> {
        if let Some(existing) = self.nodes.get(&guest_id) {
            return Ok(Some(existing.fresco_id));
        }
        if self.nodes.len() >= MAX_V2_NODES_PER_WINDOW {
            return Err(BridgeError::Invalid("per-window scene node cap exceeded"));
        }
        Ok(None)
    }

    /// Phase 2 for leaf ops: commit after the Fresco IPC succeeds.
    ///
    /// Replacing an existing `Group` with a leaf removes all descendants of that
    /// group (matching `fresco-scene-server::leaf_replaces`) while preserving the
    /// replaced node's `(parent, order)`.
    pub fn commit_leaf(&mut self, guest_id: u32, fresco_id: u32, kind: NodeKind) {
        debug_assert!(kind != NodeKind::Group);
        if let Some(old) = self.nodes.get(&guest_id).copied() {
            if old.kind == NodeKind::Group {
                self.remove_subtree_below(guest_id);
                self.group_count = self.group_count.saturating_sub(1);
            }
            self.nodes.insert(
                guest_id,
                TrackedNode {
                    fresco_id,
                    kind,
                    parent: old.parent,
                    order: old.order,
                },
            );
        } else {
            self.nodes.insert(
                guest_id,
                TrackedNode {
                    fresco_id,
                    kind,
                    parent: None,
                    order: 0,
                },
            );
        }
    }

    /// Phase 1 for `NodeSetGroup`: enforce node/group caps, parent validity,
    /// acyclicity, and group subtree depth.
    ///
    /// Returns `(existing_fresco_id, translated_fresco_parent)`.
    pub fn plan_group(
        &self,
        guest_id: u32,
        parent: Option<u32>,
    ) -> Result<(Option<u32>, Option<u32>), BridgeError> {
        let (existing_fresco, is_existing_group) = match self.nodes.get(&guest_id) {
            Some(existing) if existing.kind == NodeKind::Group => {
                (Some(existing.fresco_id), true)
            }
            Some(existing) => {
                if self.group_count >= MAX_V2_GROUPS_PER_WINDOW {
                    return Err(BridgeError::Invalid("per-window scene group cap exceeded"));
                }
                (Some(existing.fresco_id), false)
            }
            None => {
                if self.nodes.len() >= MAX_V2_NODES_PER_WINDOW {
                    return Err(BridgeError::Invalid("per-window scene node cap exceeded"));
                }
                if self.group_count >= MAX_V2_GROUPS_PER_WINDOW {
                    return Err(BridgeError::Invalid("per-window scene group cap exceeded"));
                }
                (None, false)
            }
        };
        let fparent = self.validate_parent(guest_id, true, is_existing_group, parent)?;
        Ok((existing_fresco, fparent))
    }

    /// Phase 2 for `NodeSetGroup`: commit after `fresco.scene_group` succeeds.
    pub fn commit_group(
        &mut self,
        guest_id: u32,
        fresco_id: u32,
        parent: Option<u32>,
        order: u32,
    ) {
        let was_group = self
            .nodes
            .get(&guest_id)
            .is_some_and(|n| n.kind == NodeKind::Group);
        if !was_group {
            self.group_count = self.group_count.saturating_add(1);
        }
        self.nodes.insert(
            guest_id,
            TrackedNode {
                fresco_id,
                kind: NodeKind::Group,
                parent,
                order,
            },
        );
    }

    /// Phase 1 for `NodePlace`: verify `guest_id` exists and validate target
    /// `parent` (group kind, acyclicity, and subtree depth).
    ///
    /// Returns `(fresco_node_id, translated_fresco_parent)`.
    pub fn plan_place(
        &self,
        guest_id: u32,
        parent: Option<u32>,
    ) -> Result<(u32, Option<u32>), BridgeError> {
        let Some(node) = self.nodes.get(&guest_id) else {
            return Err(BridgeError::Invalid("NodePlace references unknown node"));
        };
        let is_group = node.kind == NodeKind::Group;
        let fparent = self.validate_parent(guest_id, is_group, is_group, parent)?;
        Ok((node.fresco_id, fparent))
    }

    /// Phase 2 for `NodePlace`: commit after `fresco.scene_place` succeeds.
    pub fn commit_place(&mut self, guest_id: u32, parent: Option<u32>, order: u32) {
        if let Some(node) = self.nodes.get_mut(&guest_id) {
            node.parent = parent;
            node.order = order;
        }
    }

    /// Validate that `guest_id` exists and is a `NodeKind::Fill`, returning its
    /// Fresco node ID for `NodeSetFillTransform`.
    pub fn lookup_fill(&self, guest_id: u32) -> Result<u32, BridgeError> {
        let Some(node) = self.nodes.get(&guest_id) else {
            return Err(BridgeError::Invalid(
                "NodeSetFillTransform references unknown node",
            ));
        };
        if node.kind != NodeKind::Fill {
            return Err(BridgeError::Invalid(
                "NodeSetFillTransform requires an existing Fill node",
            ));
        }
        Ok(node.fresco_id)
    }

    /// Remove `guest_id` and (if it is a `Group`) its entire descendant subtree,
    /// returning the total number of removed nodes.
    pub fn commit_clear(&mut self, guest_id: u32) -> usize {
        let Some(old) = self.nodes.get(&guest_id).copied() else {
            return 0;
        };
        let mut removed = 0usize;
        if old.kind == NodeKind::Group {
            removed = removed.saturating_add(self.remove_subtree_below(guest_id));
            self.group_count = self.group_count.saturating_sub(1);
        }
        if self.nodes.remove(&guest_id).is_some() {
            removed = removed.saturating_add(1);
        }
        removed
    }

    fn remove_subtree_below(&mut self, root_group: u32) -> usize {
        let kids = self.children_index();
        let Some(direct) = kids.get(&root_group) else {
            return 0;
        };
        let limit = self.nodes.len();
        let mut stack: Vec<u32> = direct.clone();
        let mut removed = 0usize;
        while let Some(id) = stack.pop() {
            if removed >= limit {
                break;
            }
            if let Some(old) = self.nodes.remove(&id) {
                removed = removed.saturating_add(1);
                if old.kind == NodeKind::Group {
                    self.group_count = self.group_count.saturating_sub(1);
                    if let Some(children) = kids.get(&id) {
                        stack.extend_from_slice(children);
                    }
                }
            }
        }
        removed
    }
}
