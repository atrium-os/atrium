//! Scene to kernel input: each window's nodes, as frescod's scene server
//! holds them, packed into a `fresco_compute::Frame`. Needs no GPU, so a
//! jailed window renderer (F4b) builds its frames with the same code the
//! single-process frescod uses.

use std::collections::HashMap;

use fresco_protocol::{PathParams, RectParams, TextureParams, TexturePerspParams, TextureXfParams};
use fresco_scene_server::command::envelope_frontend::EnvelopeFrontend;
use fresco_vulkan::{
    GlyphInstance, GlyphRunBatch, GlyphRunNode, PathNode, SceneNode, TextureBatch, TextureNode, UploadRequest,
};

/// One window's scene for a frame, in the window's own coordinates.
#[derive(Clone, Default)]
pub struct WindowFrame {
    pub id: u32,
    /// Screen position of the window's (0, 0).
    pub pos: (f32, f32),
    /// Its surface size in pixels.
    pub size: (u32, u32),
    /// Already packed (by a window renderer, F4b): the nodes are empty and
    /// this frame, for a surface of its own size, is used as is.
    pub frame: Option<std::sync::Arc<fresco_compute::Frame>>,
    /// Already drawn (by a window renderer in pixel mode): `size` pixels,
    /// composed as they are.
    pub pixels: Option<std::sync::Arc<Pixels>>,
    pub rects: Vec<SceneNode>,
    pub paths: Vec<PathNode>,
    pub batches: Vec<TextureBatch>,
    /// Transformed textured quads (`ATRIUM_CORE_TEXTURE_XF`).
    pub texture_xfs: Vec<TextureXfParams>,
    /// Projective textured quads (`ATRIUM_CORE_TEXTURE_PERSP`).
    pub texture_persps: Vec<TexturePerspParams>,
    pub glyph_batches: Vec<GlyphRunBatch>,
    /// Filled paths, in node id order (drawn after `paths`).
    pub fills: Vec<fresco_compute::fill::Fill>,
    /// The node id of each of `fills`, for reporting drops.
    pub fill_ids: Vec<u32>,
    /// The node ids of `rects`, `paths`, each batch's nodes, `texture_xfs`,
    /// `texture_persps`, and each glyph batch's runs, for reporting drops
    /// (empty when there are none to report, as for the chrome).
    pub rect_ids: Vec<u32>,
    pub path_ids: Vec<u32>,
    pub quad_ids: Vec<Vec<u32>>,
    pub texture_xf_ids: Vec<u32>,
    pub texture_persp_ids: Vec<u32>,
    pub run_ids: Vec<Vec<u32>>,
    /// The window uses groups (fresco-scene-groups.md): draw these, in this
    /// order, instead of by kind. Indices are into the vectors above, and
    /// each texture or glyph node has a batch of its own.
    pub order: Option<Vec<OrderItem>>,
    /// The window's scroll viewports (`SCROLL` groups in the shape §4
    /// shifts), in paint order.
    pub scrolls: Vec<Scroll>,
    /// Groups an animation moves, fades or clips, drawn as sprites (see
    /// [`Sprite`]); only from [`window_frame_promoted`]. The window is
    /// `order` without them, then each sprite over it (nothing else in
    /// `order` is drawn over a sprite).
    pub sprites: Vec<Sprite>,
}

/// A group an animation is moving, fading or clipping (not scaling),
/// drawn apart from the window while it runs: its content is rastered once
/// in its own space and composited each frame at its offset, opacity and
/// clip, so a slide transition costs a copy of what moved rather than a
/// raster of the window. The group's opacity applies to the sprite as a
/// whole (as if `ISOLATE`); the frame after the animation ends is rastered
/// whole, exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct Sprite {
    pub group: u32,
    /// Its content: `order[range]`, drawn as if the group sat at (0, 0)
    /// of the window, within the window's size.
    pub range: std::ops::Range<usize>,
    /// Where the content's (0, 0) is in the window, whole pixels.
    pub offset: [i32; 2],
    pub opacity: f32,
    /// Window pixels `[x0, y0, x1, y1)` it shows in (the group's and its
    /// ancestors' clips).
    pub clip: [i32; 4],
    /// Its content hides the window wherever it shows (see
    /// [`crate::sprites`]: its pixels may then be taken from the window).
    pub opaque: bool,
    /// Drawn as the group stood before its animation: at its own place
    /// and clip, wholly opaque, though its own opacity is now 0 (a slide
    /// held while the next comes in; pergola.md §4.2 sets end states).
    pub outgoing: bool,
    /// An animation runs on it.
    pub animated: bool,
    /// Its content is shown at this scale (about `offset`): 1 but while
    /// an animation scales the group.
    pub scale: f32,
}

/// A scroll viewport, for the pixel renderer's shift
/// (fresco-scene-groups.md §4): a `SCROLL` group with a clip whose first
/// child is an opaque background rect and whose second is the content
/// group, the content group's translation being the scroll offset.
#[derive(Clone, Debug, PartialEq)]
pub struct Scroll {
    /// The `SCROLL` group's node id.
    pub group: u32,
    /// Window pixels `[x0, y0, x1, y1)` the shift may move: inside the
    /// clip and the background, whole pixels only.
    pub area: [u32; 4],
    /// The content group's translation in window pixels.
    pub offset: [f64; 2],
    /// Everything else that decides what the area shows: the group, where
    /// it sits, its background, the content in its own space.
    pub hash: u64,
    /// Texture slots the content samples (an upload changes what it draws;
    /// see [`SceneState::slot_gens`]).
    pub slots: Vec<u32>,
    /// Boxes (window pixels, rounded out, within `area`) of what is drawn
    /// after the content.
    pub over: Vec<[u32; 4]>,
}

/// One element of a grouped window, in paint order.
#[derive(Clone, Copy, Debug)]
pub struct OrderItem {
    pub item: fresco_compute::Node,
    /// Window pixels `[x0, y0, x1, y1)`, all the groups' clips intersected.
    pub clip: Option<[f32; 4]>,
    /// The node it came from, for drop reports.
    pub node: u32,
}


/// A window's finished pixels, BGRA8, `width * height` words.
pub struct Pixels {
    /// Unique per drawing, so a consumer can tell a new one from one it has.
    pub gen: u64,
    pub width: u32,
    pub height: u32,
    pub px: Vec<u32>,
    /// The renderer's sequence number for this drawing.
    pub seq: u32,
    /// What changed since earlier drawings: `(gen, rect)` says this one
    /// differs from drawing `gen` only inside `rect` (window pixels,
    /// `[x0, y0, x1, y1)`). Newest first, a few deep; a consumer holding
    /// a drawing not listed takes the whole window.
    pub since: Vec<(u64, [u32; 4])>,
}

/// Make `latest` the next drawing (`gen`, renderer `seq`), which differs
/// from it only inside `damage`; `paint` draws that part. Patched in place
/// when nothing else holds `latest`; otherwise `spare` (an earlier drawing
/// of the window nothing holds any more) is brought up to date from
/// `latest` and patched, so a frame costs what changed rather than a copy
/// of the window. Returns the drawing to keep as the next spare.
pub fn advance(
    latest: &mut std::sync::Arc<Pixels>,
    spare: Option<std::sync::Arc<Pixels>>,
    gen: u64,
    seq: u32,
    damage: [u32; 4],
    paint: impl FnOnce(&mut [u32]) -> Result<(), String>,
) -> Result<Option<std::sync::Arc<Pixels>>, String> {
    use std::sync::Arc;
    let mut since = vec![(latest.gen, damage)];
    let u = |r: [u32; 4]| [r[0].min(damage[0]), r[1].min(damage[1]), r[2].max(damage[2]), r[3].max(damage[3])];
    since.extend(latest.since.iter().map(|&(g, r)| (g, u(r))));
    since.truncate(SINCE_DEPTH);
    if let Some(p) = Arc::get_mut(latest) {
        paint(&mut p.px)?;
        (p.since, p.gen, p.seq) = (since, gen, seq);
        return Ok(spare);
    }
    let (w, h) = (latest.width, latest.height);
    let mut next = match spare {
        Some(mut sp) if Arc::strong_count(&sp) == 1 && Arc::weak_count(&sp) == 0 && sp.width == w && sp.height == h => {
            let b = Arc::get_mut(&mut sp).expect("checked");
            match latest.changed_since(b.gen) {
                Some(None) => {}
                Some(Some(r)) => copy_rect(&latest.px, &mut b.px, w, r),
                None => b.px.copy_from_slice(&latest.px),
            }
            sp
        }
        _ => Arc::new(Pixels { gen: 0, width: w, height: h, px: latest.px.clone(), seq: 0, since: Vec::new() }),
    };
    let b = Arc::get_mut(&mut next).expect("unshared");
    paint(&mut b.px)?;
    (b.since, b.gen, b.seq) = (since, gen, seq);
    Ok(Some(std::mem::replace(latest, next)))
}

/// Copy rect `r` (`[x0, y0, x1, y1)`, clamped) of a `width`-wide image.
fn copy_rect(src: &[u32], dst: &mut [u32], width: u32, r: [u32; 4]) {
    let w = width as usize;
    let rows = src.len().min(dst.len()) / w.max(1);
    let (x0, x1) = ((r[0] as usize).min(w), (r[2] as usize).min(w));
    for y in (r[1] as usize).min(rows)..(r[3] as usize).min(rows) {
        dst[y * w + x0..y * w + x1].copy_from_slice(&src[y * w + x0..y * w + x1]);
    }
}

/// How many earlier drawings [`Pixels::since`] reaches back.
pub const SINCE_DEPTH: usize = 6;

impl Pixels {
    /// Where this drawing differs from drawing `gen`: `Some(None)` nowhere
    /// (it is that drawing), `Some(Some(rect))` inside `rect`, `None`
    /// unknown (anywhere).
    pub fn changed_since(&self, gen: u64) -> Option<Option<[u32; 4]>> {
        if gen == self.gen {
            return Some(None);
        }
        self.since.iter().find(|(g, _)| *g == gen).map(|&(_, r)| Some(r))
    }
    /// The alpha of pixel (x, y), 0 outside.
    pub fn alpha_at(&self, x: u32, y: u32) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        (self.px[(y * self.width + x) as usize] >> 24) as u8
    }
}

/// One frame's input, as frescod's `render_one_frame` assembles it: the
/// visible windows bottom to top, and the texture slot changes.
pub struct ScreenInput {
    pub windows: Vec<WindowFrame>,
    pub uploads: Vec<UploadRequest>,
    pub clears: Vec<u32>,
}

// vk::Format raw values for the two formats Fresco uploads.
const VK_FORMAT_R8_UNORM: i32 = 9;
const VK_FORMAT_R8G8B8A8_SRGB: i32 = 43;

/// The kernels' scene input across frames: the texture slot table, and
/// the fills already flattened and tiled.
#[derive(Default)]
pub struct SceneState {
    slots: HashMap<u32, fresco_compute::Texture>,
    fills: std::sync::Mutex<fresco_compute::fill::FillCache>,
    /// Per slot, a number that changes with every upload to it.
    gens: HashMap<u32, u64>,
    next_gen: u64,
    /// Per slot, what its recent uploads changed, for the scene stream
    /// (`crate::stream`): the generation of its last whole upload, and the
    /// region uploads since, oldest first, at most [`EDIT_HISTORY`].
    edits: HashMap<u32, SlotEdits>,
}

/// Region uploads a slot remembers ([`SceneState::changes_since`]).
pub const EDIT_HISTORY: usize = 64;

#[derive(Default)]
struct SlotEdits {
    whole: u64,
    regions: std::collections::VecDeque<(u64, [u32; 4])>,
}

/// A window's scroll viewports, each with its key: the content hash and
/// the uploads of the slots it samples (see [`shifts`]).
pub fn keyed_scrolls(scene: &SceneState, scrolls: &[Scroll]) -> Vec<(Scroll, u64)> {
    use std::hash::{Hash, Hasher};
    scrolls
        .iter()
        .map(|s| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (s.hash, scene.slot_gens(&s.slots)).hash(&mut h);
            (s.clone(), h.finish())
        })
        .collect()
}

/// The shifts that bring the scroll viewports of a drawing (`prev`, with
/// their keys) to those of the next frame (`now`): a viewport in the same
/// place showing the same content moved by whole pixels, less than its
/// size (fresco-scene-groups.md §4).
pub fn shifts(prev: &[(Scroll, u64)], now: &[(Scroll, u64)]) -> Vec<fresco_compute::damage::Shift> {
    let mut out = Vec::new();
    for (s, key) in now {
        let Some((p, _)) = prev.iter().find(|(p, k)| p.group == s.group && p.area == s.area && k == key) else {
            continue;
        };
        let d = [s.offset[0] - p.offset[0], s.offset[1] - p.offset[1]];
        let r = d.map(f64::round);
        let (aw, ah) = ((s.area[2] - s.area[0]) as f64, (s.area[3] - s.area[1]) as f64);
        if (d[0] - r[0]).abs() > 1e-4 || (d[1] - r[1]).abs() > 1e-4 || r == [0.0, 0.0] || r[0].abs() >= aw || r[1].abs() >= ah {
            continue;
        }
        out.push(fresco_compute::damage::Shift {
            area: s.area,
            d: [r[0] as i32, r[1] as i32],
            over: s.over.clone(),
            over_before: p.over.clone(),
        });
    }
    out
}

impl SceneState {
    /// A hash of the upload generations of `slots`: equal across two
    /// frames when none of them was written in between.
    pub fn slot_gens(&self, slots: &[u32]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for s in slots {
            (s, self.gens.get(s)).hash(&mut h);
        }
        h.finish()
    }

    pub fn upload(&mut self, req: UploadRequest) {
        let slot = match &req {
            UploadRequest::Texture { slot_id, .. } | UploadRequest::TextureRegion { slot_id, .. } => *slot_id,
        };
        self.next_gen += 1;
        let gen = self.next_gen;
        match req {
            UploadRequest::Texture { slot_id, bytes, width, height, format } => {
                let format = match format.as_raw() {
                    VK_FORMAT_R8_UNORM => fresco_compute::TexFormat::R8,
                    VK_FORMAT_R8G8B8A8_SRGB => fresco_compute::TexFormat::Rgba8Srgb,
                    other => {
                        log::warn!("compute: slot {slot_id}: unsupported format {other}; dropped");
                        return;
                    }
                };
                if bytes.len() != (width * height) as usize * format.bytes_per_texel() {
                    log::warn!("compute: slot {slot_id}: {} bytes for {width}x{height}; dropped", bytes.len());
                    return;
                }
                self.slots.insert(slot_id, fresco_compute::Texture { width, height, format, data: bytes });
                self.gens.insert(slot, gen);
                self.edits.insert(slot, SlotEdits { whole: gen, regions: Default::default() });
            }
            UploadRequest::TextureRegion { slot_id, bytes, dst_x, dst_y, width, height } => {
                let Some(t) = self.slots.get_mut(&slot_id) else {
                    eprintln!("fresco: an update to slot {slot_id:#x}, which holds nothing, dropped");
                    return;
                };
                let bpp = t.format.bytes_per_texel();
                if dst_x + width > t.width || dst_y + height > t.height
                    || bytes.len() != (width * height) as usize * bpp
                {
                    eprintln!("fresco: slot {slot_id:#x}: an update outside it ({dst_x},{dst_y} {width}x{height} into {}x{}) dropped", t.width, t.height);
                    return;
                }
                let row = width as usize * bpp;
                for y in 0..height as usize {
                    let d = ((dst_y as usize + y) * t.width as usize + dst_x as usize) * bpp;
                    t.data[d..d + row].copy_from_slice(&bytes[y * row..(y + 1) * row]);
                }
                self.gens.insert(slot, gen);
                let e = self.edits.entry(slot).or_default();
                if e.regions.len() == EDIT_HISTORY {
                    // Forgetting the oldest region makes it part of the
                    // whole: a consumer that held it takes the slot whole.
                    if let Some((g, _)) = e.regions.pop_front() {
                        e.whole = g;
                    }
                }
                e.regions.push_back((gen, [dst_x, dst_y, dst_x + width, dst_y + height]));
            }
        }
    }

    /// Move the textures `from` holds into this state. A renderer rebuilt
    /// for a new screen size (a mode switch) or of another kind (a second
    /// monitor, a GPU reset) must keep every slot it was given: clients and
    /// the text atlases upload a slot once and later send only changed
    /// regions, so a fresh renderer would draw no text or images again.
    pub fn take_textures_from(&mut self, from: &mut SceneState) {
        self.slots = std::mem::take(&mut from.slots);
        self.gens = std::mem::take(&mut from.gens);
        self.edits = std::mem::take(&mut from.edits);
        self.next_gen = self.next_gen.max(from.next_gen);
    }

    /// Whether a texture is bound to `slot`.
    pub fn has_texture(&self, slot: u32) -> bool {
        self.slots.contains_key(&slot)
    }

    /// The texture bound to `slot`.
    pub fn texture(&self, slot: u32) -> Option<&fresco_compute::Texture> {
        self.slots.get(&slot)
    }

    /// The generation of `slot`'s last upload (it changes with each).
    pub fn slot_gen(&self, slot: u32) -> Option<u64> {
        self.slots.contains_key(&slot).then(|| self.gens.get(&slot).copied()).flatten()
    }

    /// What changed in `slot` since its upload generation `gen`: `None`
    /// when it must be taken whole (it was uploaded whole since, or the
    /// regions since are forgotten, or it holds nothing), `Some(None)`
    /// when nothing changed, else the bounding box `[x0, y0, x1, y1)` of
    /// the regions uploaded since.
    pub fn changes_since(&self, slot: u32, gen: u64) -> Option<Option<[u32; 4]>> {
        let now = self.slot_gen(slot)?;
        if now == gen {
            return Some(None);
        }
        let e = self.edits.get(&slot)?;
        if gen < e.whole || gen > now {
            return None;
        }
        let mut out: Option<[u32; 4]> = None;
        for &(g, r) in &e.regions {
            if g > gen {
                out = Some(match out {
                    None => r,
                    Some(o) => [o[0].min(r[0]), o[1].min(r[1]), o[2].max(r[2]), o[3].max(r[3])],
                });
            }
        }
        Some(out)
    }

    /// Apply a frame's texture slot changes.
    pub fn apply(&mut self, uploads: Vec<UploadRequest>, clears: Vec<u32>) {
        for s in clears {
            self.slots.remove(&s);
            self.edits.remove(&s);
        }
        for u in uploads {
            self.upload(u);
        }
    }

    /// Pack one window's scene for the kernels, for a `width` x `height`
    /// surface.
    pub fn pack(&self, f: &WindowFrame, width: u32, height: u32) -> fresco_compute::Frame {
        self.pack_report(f, width, height).0
    }

    /// `pack`, also naming the nodes that were dropped (by node id, with
    /// a `fresco_protocol::fill_drop` reason).
    pub fn pack_report(&self, f: &WindowFrame, width: u32, height: u32) -> (fresco_compute::Frame, Vec<(u32, u8)>) {
        use fresco_compute as fc;
        let mut scene = fc::Scene {
            rects: f.rects.iter().map(|n| fc::Rect {
                position: n.position, size: n.size, color: n.color, radius: n.radius,
            }).collect(),
            paths: f.paths.iter().map(|n| fc::Path {
                model: n.model, angle: n.extra[0], color: n.color,
            }).collect(),
            fills: f.fills.clone(),
            ..Default::default()
        };
        if let Some(order) = &f.order {
            return self.pack_grouped(f, order, scene, width, height);
        }
        let mut index: HashMap<u32, usize> = HashMap::new();
        let mut tex_index = |slot: u32, scene: &mut fc::Scene| -> Option<usize> {
            if let Some(&i) = index.get(&slot) {
                return Some(i);
            }
            let t = self.slots.get(&slot)?.clone();
            scene.textures.push(t);
            index.insert(slot, scene.textures.len() - 1);
            Some(scene.textures.len() - 1)
        };
        // The frame's batch of each of the scene's (a batch whose slot is
        // gone is left out).
        let (mut quad_of, mut xf_of, mut persp_of, mut run_of) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (i, b) in f.batches.iter().enumerate() {
            let Some(texture) = tex_index(b.slot_id, &mut scene) else { continue };
            quad_of.push(i);
            scene.texture_batches.push(fc::TextureBatch {
                texture,
                quads: b.nodes.iter().map(|n| n.model).collect(),
            });
        }
        let mut texture_xfs = Vec::with_capacity(f.texture_xfs.len());
        for (i, p) in f.texture_xfs.iter().enumerate() {
            let Some(texture) = tex_index(p.slot_id, &mut scene) else { continue };
            xf_of.push(i);
            texture_xfs.push(fc::TextureXf {
                texture,
                transform: p.transform,
                w: p.w,
                h: p.h,
                uv_rect: p.uv_rect,
                opacity: p.opacity,
                clip: p.clip,
            });
        }
        let mut texture_persps = Vec::with_capacity(f.texture_persps.len());
        for (i, p) in f.texture_persps.iter().enumerate() {
            let Some(texture) = tex_index(p.slot_id, &mut scene) else { continue };
            persp_of.push(i);
            texture_persps.push(fc::TexturePersp {
                texture,
                homography: p.homography,
                uv_rect: p.uv_rect,
                opacity: p.opacity,
                clip: p.clip,
            });
        }
        for (i, b) in f.glyph_batches.iter().enumerate() {
            let Some(atlas) = tex_index(b.atlas_slot_id, &mut scene) else { continue };
            run_of.push(i);
            let runs = b.nodes.iter().map(|n| {
                let (count, off) = (n.meta[0].max(0) as usize, n.meta[1].max(0) as usize);
                let glyphs = b.glyphs.get(off..off + count).unwrap_or(&[]);
                fc::GlyphRun {
                    origin: [n.origin[0], n.origin[1]],
                    color: n.color,
                    glyphs: glyphs.iter().map(|g| fc::Glyph {
                        d_offset: g.d_offset, atlas_uv: g.atlas_uv, bearing: g.bearing,
                    }).collect(),
                    turn: turn_of(n),
                }
            }).collect();
            scene.glyph_batches.push(fc::GlyphBatch { atlas, runs });
        }
        let (mut frame, drops) = {
            let mut cache = self.fills.lock().unwrap_or_else(|e| e.into_inner());
            fc::Frame::pack_cached_with_textures(&scene, &texture_xfs, &texture_persps, width, height, width, Some(&mut cache))
        };
        // Window 0 is the screen's background; every other window's
        // surface is transparent where the window draws nothing.
        if f.id != 0 {
            frame.header.clear = fc::TRANSPARENT;
        }
        let id = |n: fc::Node| -> Option<u32> {
            match n {
                fc::Node::Rect(i) => f.rect_ids.get(i).copied(),
                fc::Node::Path(i) => f.path_ids.get(i).copied(),
                fc::Node::Fill(i) => f.fill_ids.get(i).copied(),
                fc::Node::Quad(b, q) => f.quad_ids.get(*quad_of.get(b)?)?.get(q).copied(),
                fc::Node::TextureXf(i) => f.texture_xf_ids.get(*xf_of.get(i)?).copied(),
                fc::Node::TexturePersp(i) => f.texture_persp_ids.get(*persp_of.get(i)?).copied(),
                fc::Node::Run(b, r) => f.run_ids.get(*run_of.get(b)?)?.get(r).copied(),
                fc::Node::PushMask(i) => f.fill_ids.get(i).copied(),
                fc::Node::Push(_) | fc::Node::Pop => None,
            }
        };
        let drops = drops.into_iter().filter_map(|(n, why)| Some((id(n)?, why))).collect();
        (frame, drops)
    }
}


/// Window `id`'s scene as the frontend holds it, for a surface of `size`
/// whose (0, 0) is at `pos` on the screen. None if it has drawn nothing.
pub fn window_frame(fe: &EnvelopeFrontend, id: u32, pos: (f32, f32), size: (f32, f32)) -> Option<WindowFrame> {
    window_frame_as(fe, id, pos, size, None)
}

/// [`window_frame`], with the groups an animation moves, fades or clips
/// as [`Sprite`]s, for a pixel renderer that composites them
/// ([`crate::sprites`]).
///
/// `keep`: groups that were sprites lately; they stay sprites while they
/// can (and while any is kept, the window's hidden clipped groups, such as
/// the next slide, are sprites too, so their content is rastered before
/// it shows): a transition then neither starts nor ends with a raster.
pub fn window_frame_promoted(fe: &EnvelopeFrontend, id: u32, pos: (f32, f32), size: (f32, f32), keep: &std::collections::HashSet<u32>) -> Option<WindowFrame> {
    window_frame_as(fe, id, pos, size, Some(keep))
}

fn window_frame_as(fe: &EnvelopeFrontend, id: u32, pos: (f32, f32), size: (f32, f32), promote: Option<&std::collections::HashSet<u32>>) -> Option<WindowFrame> {
    let state = fe.window_state(id)?;
    let fresh = || WindowFrame {
        id,
        pos,
        size: (size.0.ceil() as u32, size.1.ceil() as u32),
        ..Default::default()
    };
    let mut w = fresh();
    if state.has_groups() {
        if promote.is_some_and(|k| !state.anim_now.is_empty() || !k.is_empty()) {
            // A group that cannot be a sprite is drawn with the window;
            // the others still are.
            let mut deny = std::collections::HashSet::new();
            for _ in 0..4 {
                let mut failed = None;
                if grouped_frame_but(state, &mut w, promote, &deny, &mut failed) {
                    return Some(w);
                }
                w = fresh();
                match failed {
                    Some(g) => deny.insert(g),
                    None => break,
                };
            }
        }
        w = fresh();
        grouped_frame(state, &mut w, None);
        return Some(w);
    }
    /* Paint in node_id order (lower id → drawn first → bottom).
     * The per-window node maps are HashMaps, whose iteration
     * order is seeded per-process; iterating `.values()` directly
     * would make the painter's-algorithm z-order nondeterministic
     * across runs (e.g. a full-screen background Rect sometimes
     * painting over the widgets on top of it). Sort by node_id to
     * match the within-type z-order the `extract_*` helpers use. */
    let mut rect_ids: Vec<&u32> = state.rect_nodes.keys().collect();
    rect_ids.sort_unstable();
    for id in rect_ids {
        w.rect_ids.push(*id);
        w.rects.push(translate_rect(&state.rect_nodes[id], 0.0, 0.0));
    }
    let mut path_ids: Vec<&u32> = state.path_nodes.keys().collect();
    path_ids.sort_unstable();
    for id in path_ids {
        w.path_ids.push(*id);
        w.paths.push(translate_path(&state.path_nodes[id], 0.0, 0.0));
    }
    let mut fill_ids: Vec<&u32> = state.fill_nodes.keys().chain(state.mesh_views.keys()).collect();
    fill_ids.sort_unstable();
    for &id in fill_ids {
        if let Some(fill) = window_fill(state, id) {
            w.fill_ids.push(id);
            w.fills.push(fill);
        }
    }
    let mut tex_by_slot: std::collections::BTreeMap<u32, (Vec<TextureNode>, Vec<u32>)> =
        std::collections::BTreeMap::new();
    let mut tex_ids: Vec<&u32> = state.texture_nodes.keys().collect();
    tex_ids.sort_unstable();
    for id in tex_ids {
        let p = &state.texture_nodes[id];
        let e = tex_by_slot.entry(p.slot_id).or_default();
        e.0.push(translate_texture(p, 0.0, 0.0));
        e.1.push(*id);
    }
    for (slot_id, (nodes, ids)) in tex_by_slot {
        w.batches.push(TextureBatch { slot_id, nodes });
        w.quad_ids.push(ids);
    }
    let mut tex_xf_ids: Vec<&u32> = state.texture_xf_nodes.keys().collect();
    tex_xf_ids.sort_unstable();
    for id in tex_xf_ids {
        w.texture_xf_ids.push(*id);
        w.texture_xfs.push(state.texture_xf_nodes[id]);
    }
    let mut tex_persp_ids: Vec<&u32> = state.texture_persp_nodes.keys().collect();
    tex_persp_ids.sort_unstable();
    for id in tex_persp_ids {
        w.texture_persp_ids.push(*id);
        w.texture_persps.push(state.texture_persp_nodes[id]);
    }
    /* glyph_run nodes grouped by atlas slot. Each batch's `glyphs`
     * vector concatenates all runs in slot, with each node's
     * meta[1] (glyph_offset) pointing at this batch's slice. */
    let mut glyph_by_slot: std::collections::BTreeMap<u32, (GlyphRunBatch, Vec<u32>)> =
        std::collections::BTreeMap::new();
    let mut glyph_ids: Vec<&u32> = state.glyph_run_nodes.keys().collect();
    glyph_ids.sort_unstable();
    for id in glyph_ids {
        let p = &state.glyph_run_nodes[id];
        for (slot, dim, glyphs) in run_parts(p) {
            let (entry, ids) = glyph_by_slot
                .entry(slot)
                .or_insert_with(|| (GlyphRunBatch {
                    atlas_slot_id: slot,
                    nodes:  Vec::new(),
                    glyphs: Vec::new(),
                }, Vec::new()));
            ids.push(*id);
            let glyph_offset = entry.glyphs.len() as i32;
            entry.nodes.push(turned(GlyphRunNode {
                origin: [p.x, p.y, 0.0, 0.0],
                atlas_dim: [dim[0], dim[1], 0.0, 0.0],
                color: [p.r, p.g, p.b, p.a],
                meta: [glyphs.len() as i32, glyph_offset, 0, 0],
            }, state.glyph_turns.get(id)));
            entry.glyphs.extend(glyphs);
        }
    }
    for (b, ids) in glyph_by_slot.into_values() {
        w.glyph_batches.push(b);
        w.run_ids.push(ids);
    }
    Some(w)
}

/// `v` as bytes: plain `repr(C)` data of `f32`/`i32`/`u32` fields only
/// (no padding), for hashing.
fn raw<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: callers pass slices of padding-free plain data; any byte
    // pattern is a valid u8 and the length is the slice's size.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

fn hash_fill<H: std::hash::Hasher>(h: &mut H, f: &fresco_compute::fill::Fill) {
    use std::hash::Hash;
    f.verbs.hash(h);
    h.write(raw(&f.points));
    h.write(raw(&[f.transform]));
    h.write(raw(&[f.color]));
    (f.rule == fresco_compute::fill::FillRule::EvenOdd).hash(h);
    f.clip.map(|c| c.map(f32::to_bits)).hash(h);
    match &f.gradient {
        None => h.write_u8(0),
        Some(g) => {
            match g.shape {
                fresco_compute::fill::GradientShape::Linear { p0, p1 } => h.write(raw(&[p0, p1])),
                fresco_compute::fill::GradientShape::Radial { center, radius } => {
                    h.write(raw(&[center]));
                    h.write_u32(radius.to_bits());
                }
            }
            for (o, c) in &g.stops {
                h.write_u32(o.to_bits());
                h.write(raw(&[*c]));
            }
        }
    }
}

impl SceneState {
    /// Hash what `items` of `f` draw: their nodes, clips and the uploads
    /// of the slots they sample. Equal keys draw equal pixels.
    fn items_hash<H: std::hash::Hasher>(&self, h: &mut H, f: &WindowFrame, items: &[OrderItem]) {
        use fresco_compute::Node;
        use std::hash::Hash;
        for o in items {
            o.clip.map(|c| c.map(f32::to_bits)).hash(h);
            match o.item {
                Node::Rect(i) => h.write(raw(f.rects.get(i..i + 1).unwrap_or(&[]))),
                Node::Path(i) => h.write(raw(f.paths.get(i..i + 1).unwrap_or(&[]))),
                Node::Fill(i) | Node::PushMask(i) => {
                    matches!(o.item, Node::PushMask(_)).hash(h);
                    if let Some(fl) = f.fills.get(i) {
                        hash_fill(h, fl);
                    }
                }
                Node::Quad(b, q) => {
                    if let Some(batch) = f.batches.get(b) {
                        (batch.slot_id, self.gens.get(&batch.slot_id)).hash(h);
                        h.write(raw(batch.nodes.get(q..q + 1).unwrap_or(&[])));
                    }
                }
                Node::TextureXf(i) => {
                    if let Some(p) = f.texture_xfs.get(i) {
                        (p.slot_id, self.gens.get(&p.slot_id)).hash(h);
                        hash_ser(h, p);
                    }
                }
                Node::TexturePersp(i) => {
                    if let Some(p) = f.texture_persps.get(i) {
                        (3u8, p.slot_id, self.gens.get(&p.slot_id)).hash(h);
                        hash_ser(h, p);
                    }
                }
                Node::Run(b, r) => {
                    if let Some(batch) = f.glyph_batches.get(b) {
                        (batch.atlas_slot_id, self.gens.get(&batch.atlas_slot_id)).hash(h);
                        if let Some(n) = batch.nodes.get(r) {
                            h.write(raw(&[*n]));
                            let (count, off) = (n.meta[0].max(0) as usize, n.meta[1].max(0) as usize);
                            h.write(raw(batch.glyphs.get(off..off + count).unwrap_or(&[])));
                        }
                    }
                }
                Node::Push(bits) => (1u8, bits).hash(h),
                Node::Pop => 2u8.hash(h),
            }
        }
    }

    /// A key for what `f` draws on a surface of its size: equal keys,
    /// equal pixels, so a window whose key did not change need not be
    /// packed again.
    pub fn window_key(&self, f: &WindowFrame) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (f.id != 0, f.size).hash(&mut h);
        match &f.order {
            Some(order) => self.items_hash(&mut h, f, order),
            None => {
                h.write(raw(&f.rects));
                h.write(raw(&f.paths));
                for fl in &f.fills {
                    hash_fill(&mut h, fl);
                }
                for b in &f.batches {
                    (b.slot_id, self.gens.get(&b.slot_id)).hash(&mut h);
                    h.write(raw(&b.nodes));
                }
                for p in &f.texture_xfs {
                    (p.slot_id, self.gens.get(&p.slot_id)).hash(&mut h);
                    hash_ser(&mut h, p);
                }
                for p in &f.texture_persps {
                    (p.slot_id, self.gens.get(&p.slot_id)).hash(&mut h);
                    hash_ser(&mut h, p);
                }
                for b in &f.glyph_batches {
                    (b.atlas_slot_id, self.gens.get(&b.atlas_slot_id)).hash(&mut h);
                    h.write(raw(&b.nodes));
                    h.write(raw(&b.glyphs));
                }
            }
        }
        for s in &f.sprites {
            (s.group, s.range.clone(), s.offset, s.opacity.to_bits(), s.clip, s.scale.to_bits()).hash(&mut h);
        }
        h.finish()
    }

    /// The key of sprite `i` of `f`'s content (see [`Self::window_key`]).
    pub fn sprite_key(&self, f: &WindowFrame, i: usize) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let (Some(order), Some(s)) = (&f.order, f.sprites.get(i)) else { return 0 };
        (f.size, s.range.len()).hash(&mut h);
        self.items_hash(&mut h, f, &order[s.range.clone()]);
        h.finish()
    }

    /// What `f` draws apart from its sprites.
    fn base_items(&self, f: &WindowFrame, order: &[OrderItem]) -> Vec<OrderItem> {
        order.iter().enumerate().filter(|(i, _)| !f.sprites.iter().any(|s| s.range.contains(i))).map(|(_, o)| *o).collect()
    }

    /// The key of what `f` draws under its sprites.
    pub fn base_key(&self, f: &WindowFrame) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let Some(order) = &f.order else { return self.window_key(f) };
        (f.id != 0, f.size).hash(&mut h);
        self.items_hash(&mut h, f, &self.base_items(f, order));
        h.finish()
    }

    /// Pack the part of `f` under its sprites (`sprite` None), or sprite
    /// `i`'s content (on a transparent clear), for a `width` x `height`
    /// surface, with the fills dropped.
    pub fn pack_part(&self, f: &WindowFrame, sprite: Option<usize>, width: u32, height: u32) -> (fresco_compute::Frame, Vec<(u32, u8)>) {
        use fresco_compute as fc;
        let Some(order) = &f.order else { return self.pack_report(f, width, height) };
        let items = match sprite {
            None => self.base_items(f, order),
            Some(i) => f.sprites.get(i).map_or(Vec::new(), |s| order[s.range.clone()].to_vec()),
        };
        let scene = fc::Scene {
            rects: f.rects.iter().map(|n| fc::Rect { position: n.position, size: n.size, color: n.color, radius: n.radius }).collect(),
            paths: f.paths.iter().map(|n| fc::Path { model: n.model, angle: n.extra[0], color: n.color }).collect(),
            fills: f.fills.clone(),
            ..Default::default()
        };
        let (mut frame, drops) = self.pack_grouped(f, &items, scene, width, height);
        if sprite.is_some() {
            frame.header.clear = fc::TRANSPARENT;
        }
        (frame, drops)
    }

    /// `pack_report` for a window that uses groups: its elements in tree
    /// order, kinds interleaved, each under its clip.
    fn pack_grouped(
        &self,
        f: &WindowFrame,
        order: &[OrderItem],
        mut scene: fresco_compute::Scene,
        width: u32,
        height: u32,
    ) -> (fresco_compute::Frame, Vec<(u32, u8)>) {
        use fresco_compute as fc;
        // Batches whose slot is not uploaded are left out, as in the flat
        // path; `remap` says where each batch landed.
        let mut index: HashMap<u32, usize> = HashMap::new();
        let mut tex_index = |slot: u32, scene: &mut fc::Scene| -> Option<usize> {
            if let Some(&i) = index.get(&slot) {
                return Some(i);
            }
            let t = self.slots.get(&slot)?.clone();
            scene.textures.push(t);
            index.insert(slot, scene.textures.len() - 1);
            Some(scene.textures.len() - 1)
        };
        // Only the batches these items draw: a texture packed is copied and
        // hashed whole, so a sprite or the window under one would otherwise
        // pay for every image and glyph atlas of the window.
        let (mut quads, mut xfs, mut persps, mut runs) = (
            vec![false; f.batches.len()],
            vec![false; f.texture_xfs.len()],
            vec![false; f.texture_persps.len()],
            vec![false; f.glyph_batches.len()],
        );
        for o in order {
            match o.item {
                fc::Node::Quad(b, _) if b < quads.len() => quads[b] = true,
                fc::Node::TextureXf(i) if i < xfs.len() => xfs[i] = true,
                fc::Node::TexturePersp(i) if i < persps.len() => persps[i] = true,
                fc::Node::Run(b, _) if b < runs.len() => runs[b] = true,
                _ => {}
            }
        }
        let mut tex_remap = Vec::with_capacity(f.batches.len());
        for (b, used) in f.batches.iter().zip(&quads) {
            if !used {
                tex_remap.push(None);
                continue;
            }
            tex_remap.push(tex_index(b.slot_id, &mut scene).map(|texture| {
                scene.texture_batches.push(fc::TextureBatch { texture, quads: b.nodes.iter().map(|n| n.model).collect() });
                scene.texture_batches.len() - 1
            }));
        }
        let mut packed_xfs = Vec::new();
        let mut xf_remap = Vec::with_capacity(f.texture_xfs.len());
        for (p, used) in f.texture_xfs.iter().zip(&xfs) {
            if !used {
                xf_remap.push(None);
                continue;
            }
            xf_remap.push(tex_index(p.slot_id, &mut scene).map(|texture| {
                packed_xfs.push(fc::TextureXf {
                    texture,
                    transform: p.transform,
                    w: p.w,
                    h: p.h,
                    uv_rect: p.uv_rect,
                    opacity: p.opacity,
                    clip: p.clip,
                });
                packed_xfs.len() - 1
            }));
        }
        let mut packed_persps = Vec::new();
        let mut persp_remap = Vec::with_capacity(f.texture_persps.len());
        for (p, used) in f.texture_persps.iter().zip(&persps) {
            if !used {
                persp_remap.push(None);
                continue;
            }
            persp_remap.push(tex_index(p.slot_id, &mut scene).map(|texture| {
                packed_persps.push(fc::TexturePersp {
                    texture,
                    homography: p.homography,
                    uv_rect: p.uv_rect,
                    opacity: p.opacity,
                    clip: p.clip,
                });
                packed_persps.len() - 1
            }));
        }
        let mut glyph_remap = Vec::with_capacity(f.glyph_batches.len());
        for (b, used) in f.glyph_batches.iter().zip(&runs) {
            if !used {
                glyph_remap.push(None);
                continue;
            }
            let atlas = tex_index(b.atlas_slot_id, &mut scene);
            if atlas.is_none() {
                note_once(f.id, b.atlas_slot_id, 2, || format!("glyph atlas slot {:#x} was never uploaded: its text is left out", b.atlas_slot_id));
            }
            glyph_remap.push(atlas.map(|atlas| {
                let runs = b.nodes.iter().map(|n| {
                    let (count, off) = (n.meta[0].max(0) as usize, n.meta[1].max(0) as usize);
                    let glyphs = b.glyphs.get(off..off + count).unwrap_or(&[]);
                    fc::GlyphRun {
                        origin: [n.origin[0], n.origin[1]],
                        color: n.color,
                        glyphs: glyphs.iter().map(|g| fc::Glyph { d_offset: g.d_offset, atlas_uv: g.atlas_uv, bearing: g.bearing }).collect(),
                        turn: turn_of(n),
                    }
                }).collect();
                scene.glyph_batches.push(fc::GlyphBatch { atlas, runs });
                scene.glyph_batches.len() - 1
            }));
        }
        let mut placed = Vec::with_capacity(order.len());
        let mut node_of: HashMap<fc::Node, u32> = HashMap::with_capacity(order.len());
        for o in order {
            let item = match o.item {
                fc::Node::Quad(b, q) => match tex_remap.get(b).copied().flatten() {
                    Some(b) => fc::Node::Quad(b, q),
                    None => continue,
                },
                fc::Node::TextureXf(i) => match xf_remap.get(i).copied().flatten() {
                    Some(i) => fc::Node::TextureXf(i),
                    None => continue,
                },
                fc::Node::TexturePersp(i) => match persp_remap.get(i).copied().flatten() {
                    Some(i) => fc::Node::TexturePersp(i),
                    None => continue,
                },
                fc::Node::Run(b, r) => match glyph_remap.get(b).copied().flatten() {
                    Some(b) => fc::Node::Run(b, r),
                    None => continue,
                },
                other => other,
            };
            placed.push(fc::Placed { item, clip: o.clip });
            node_of.insert(item, o.node);
        }
        let (mut frame, drops) = {
            let mut cache = self.fills.lock().unwrap_or_else(|e| e.into_inner());
            fc::Frame::pack_ordered_with_textures(&scene, &packed_xfs, &packed_persps, &placed, width, height, width, Some(&mut cache))
        };
        if f.id != 0 {
            frame.header.clear = fc::TRANSPARENT;
        }
        let drops = drops.into_iter().filter_map(|(n, why)| Some((*node_of.get(&n)?, why))).collect();
        (frame, drops)
    }
}

/// A group's composed transform: uniform scale, then translation (window
/// pixels), in f64 (fresco-scene-groups.md §2.3).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Xf {
    s: f64,
    tx: f64,
    ty: f64,
}

impl Xf {
    const ID: Xf = Xf { s: 1.0, tx: 0.0, ty: 0.0 };
    fn then(self, t: &[f32; 6]) -> Xf {
        // self ∘ t, t = [s, 0, 0, s, e, f].
        Xf { s: self.s * t[0] as f64, tx: self.s * t[4] as f64 + self.tx, ty: self.s * t[5] as f64 + self.ty }
    }
    fn x(self, x: f32) -> f32 { (self.s * x as f64 + self.tx) as f32 }
    fn y(self, y: f32) -> f32 { (self.s * y as f64 + self.ty) as f32 }
    fn len(self, v: f32) -> f32 { (self.s * v as f64) as f32 }
    fn rect(self, r: [f32; 4]) -> [f32; 4] { [self.x(r[0]), self.y(r[1]), self.x(r[2]), self.y(r[3])] }
}

fn meet(a: Option<[f32; 4]>, b: Option<[f32; 4]>) -> Option<[f32; 4]> {
    match (a, b) {
        (Some(a), Some(b)) => Some([a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]),
        (a, None) => a,
        (None, b) => b,
    }
}

fn empty(c: Option<[f32; 4]>) -> bool {
    c.is_some_and(|c| c[0] >= c[2] || c[1] >= c[3])
}

/// Fill `w` from a window that uses groups: unplaced leaves first, in the
/// flat path's kind-then-id order (so a client that never places a node
/// draws as before), then the tree, depth first, siblings by (order, id).
/// With `promote`, animated groups become [`Sprite`]s; `false` if that
/// was asked and the window is not in a shape that allows it (`w` is then
/// to be built again without).
pub fn grouped_frame(
    state: &fresco_scene_server::command::envelope_frontend::WindowSceneState,
    w: &mut WindowFrame,
    promote: Option<&std::collections::HashSet<u32>>,
) -> bool {
    grouped_frame_but(state, w, promote, &Default::default(), &mut None)
}

/// [`grouped_frame`], promoting none of `deny`; when promotion fails
/// because of one group, `failed` names it (build again without it).
fn grouped_frame_but(
    state: &fresco_scene_server::command::envelope_frontend::WindowSceneState,
    w: &mut WindowFrame,
    promote: Option<&std::collections::HashSet<u32>>,
    deny: &std::collections::HashSet<u32>,
    failed: &mut Option<u32>,
) -> bool {
    use fresco_compute::Node as Item;
    let mut order: Vec<OrderItem> = Vec::new();
    let sorted = |keys: Vec<&u32>| { let mut k: Vec<u32> = keys.into_iter().copied().collect(); k.sort_unstable(); k };
    let unplaced = |id: &u32| !state.placements.contains_key(id);

    // One element, under transform `x`, opacity `op` and clip `clip`.
    let emit = |w: &mut WindowFrame, order: &mut Vec<OrderItem>, id: u32, x: Xf, op: f32, clip: Option<[f32; 4]>| {
        let item = if let Some(p) = state.rect_nodes.get(&id) {
            w.rects.push(SceneNode {
                position: [x.x(p.x), x.y(p.y)],
                size: [x.len(p.w), x.len(p.h)],
                color: [p.r, p.g, p.b, p.a * op],
                radius: x.len(p.radius),
                _pad: [0.0; 3],
            });
            Item::Rect(w.rects.len() - 1)
        } else if let Some(p) = state.path_nodes.get(&id) {
            let mut n = translate_path(p, 0.0, 0.0);
            n.model = [x.x(p.cx), x.y(p.cy), x.len(p.length), x.len(p.width)];
            n.color[3] *= op;
            w.paths.push(n);
            Item::Path(w.paths.len() - 1)
        } else if let Some(mut fl) = window_fill(state, id) {
            let t = fl.transform;
            let s = x.s as f32;
            fl.transform = [s * t[0], s * t[1], s * t[2], s * t[3], x.x(t[4]), x.y(t[5])];
            fl.clip = meet(fl.clip.map(|c| x.rect(c)), clip);
            fl.color[3] *= op;
            w.fills.push(fl);
            w.fill_ids.push(id);
            Item::Fill(w.fills.len() - 1)
        } else if let Some(p) = state.texture_nodes.get(&id) {
            let mut n = translate_texture(p, 0.0, 0.0);
            let [qx, qy, qw, qh] = n.model;
            n.model = [x.x(qx), x.y(qy), x.len(qw), x.len(qh)];
            w.batches.push(TextureBatch { slot_id: p.slot_id, nodes: vec![n] });
            Item::Quad(w.batches.len() - 1, 0)
        } else if let Some(p) = state.texture_xf_nodes.get(&id) {
            let t = p.transform;
            w.texture_xfs.push(TextureXfParams {
                slot_id: p.slot_id,
                transform: [t[0], t[1], t[2], t[3], x.x(t[4]), x.y(t[5])],
                w: x.len(p.w),
                h: x.len(p.h),
                uv_rect: p.uv_rect,
                opacity: (p.opacity * op).clamp(0.0, 1.0),
                clip: meet(p.clip.map(|c| x.rect(c)), clip),
            });
            w.texture_xf_ids.push(id);
            Item::TextureXf(w.texture_xfs.len() - 1)
        } else if let Some(p) = state.texture_persp_nodes.get(&id) {
            let h = p.homography.map(f64::from);
            let (s, tx, ty) = (x.s, x.tx, x.ty);
            w.texture_persps.push(TexturePerspParams {
                slot_id: p.slot_id,
                homography: [
                    (s * h[0] + tx * h[6]) as f32,
                    (s * h[1] + tx * h[7]) as f32,
                    (s * h[2] + tx * h[8]) as f32,
                    (s * h[3] + ty * h[6]) as f32,
                    (s * h[4] + ty * h[7]) as f32,
                    (s * h[5] + ty * h[8]) as f32,
                    p.homography[6],
                    p.homography[7],
                    p.homography[8],
                ],
                uv_rect: p.uv_rect,
                opacity: (p.opacity * op).clamp(0.0, 1.0),
                clip: meet(p.clip.map(|c| x.rect(c)), clip),
            });
            w.texture_persp_ids.push(id);
            Item::TexturePersp(w.texture_persps.len() - 1)
        } else if let Some(p) = state.glyph_run_nodes.get(&id) {
            // Glyphs are atlas bitmaps at the size they were shaped: a run
            // moves with its group but does not scale (§3 step 1); its own
            // turn (GLYPH_TURN) is kept as sent.
            // A run with colour glyphs is two batches, its own atlas's
            // and the colour atlas's, drawn in that order.
            let mut last = None;
            for (slot, dim, glyphs) in run_parts(p) {
                if let Some(prev) = last.take() {
                    order.push(OrderItem { item: prev, clip, node: id });
                }
                w.glyph_batches.push(GlyphRunBatch {
                    atlas_slot_id: slot,
                    nodes: vec![turned(GlyphRunNode {
                        origin: [x.x(p.x), x.y(p.y), 0.0, 0.0],
                        atlas_dim: [dim[0], dim[1], 0.0, 0.0],
                        color: [p.r, p.g, p.b, p.a * op],
                        meta: [glyphs.len() as i32, 0, 0, 0],
                    }, state.glyph_turns.get(&id))],
                    glyphs,
                });
                last = Some(Item::Run(w.glyph_batches.len() - 1, 0));
            }
            match last {
                Some(i) => i,
                None => return,
            }
        } else {
            return;
        };
        order.push(OrderItem { item, clip, node: id });
    };

    // The flat layer: kind, then id, as `window_frame` draws a flat window.
    for id in sorted(state.rect_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.path_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.fill_nodes.keys().chain(state.mesh_views.keys()).filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.texture_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.texture_xf_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.texture_persp_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }
    for id in sorted(state.glyph_run_nodes.keys().filter(|i| unplaced(i)).collect()) { emit(w, &mut order, id, Xf::ID, 1.0, None); }

    // The tree. Children of each parent (None = root), by (order, id).
    let mut kids: HashMap<Option<u32>, Vec<(u32, u32)>> = HashMap::new();
    for (&id, g) in &state.group_nodes {
        kids.entry(g.parent).or_default().push((g.order, id));
    }
    for (&id, p) in &state.placements {
        kids.entry(p.parent).or_default().push((p.order, id));
    }
    for v in kids.values_mut() {
        v.sort_unstable();
    }
    // Iterative depth-first walk (§2.3): a stack of nodes with their
    // transform, opacity and clip, children pushed in reverse so they pop in
    // order; an isolated group's end is a stack entry too.
    let mut stack: Vec<Walk> = Vec::new();
    let push_kids = |stack: &mut Vec<Walk>, of: Option<u32>, at: At| {
        if let Some(v) = kids.get(&of) {
            for &(_, id) in v.iter().rev() {
                stack.push(Walk::Node(id, at));
            }
        }
    };
    push_kids(&mut stack, None, At { x: Xf::ID, op: 1.0, seen: 1.0, clip: None, layers: 0, sprite: false });
    let mut viewports = Vec::new();
    let mut sprites: Vec<Sprite> = Vec::new();
    while let Some(entry) = stack.pop() {
        let (id, at) = match entry {
            Walk::Node(id, at) => (id, at),
            Walk::End(id) => {
                order.push(OrderItem { item: Item::Pop, clip: None, node: id });
                continue;
            }
            Walk::SpriteEnd(mut s) => {
                s.range.end = order.len();
                if !s.range.is_empty() {
                    sprites.push(s);
                }
                continue;
            }
        };
        let At { x, op, clip, .. } = at;
        // A group as this frame draws it: moved by a declarative animation
        // (pergola.md §4.2) while one runs, else its own params.
        if let Some(g) = state.group_now(id) {
            // The group's clip is in its parent's space: map it with `x`.
            let c = meet(clip, g.clip.map(|c| x.rect(c)));
            let hidden = at.seen * g.opacity <= 0.0;
            // A sprite: an animation moves, fades or clips the group, but
            // does not scale it (its content would change every frame); a
            // group that was one lately; or, beside those, a hidden one
            // with a clip (a slide kept resident for the next transition).
            let scroll = g.flags & fresco_protocol::group_flags::SCROLL != 0;
            let anim = state.anim_now.get(&id);
            // A scale an animation runs is composited (a zoom): the content
            // stays rastered at the group's own scale.
            let still = |a: &fresco_protocol::GroupParams| {
                state.group_nodes.get(&id).is_some_and(|b| {
                    let uniform = |t: &[f32; 6]| t[1] == 0.0 && t[2] == 0.0 && t[0] == t[3] && t[0] > 0.0;
                    a.transform[..4] == b.transform[..4] || (uniform(&a.transform) && uniform(&b.transform))
                })
            };
            let sprite = promote.is_some_and(|keep| {
                g.flags & fresco_protocol::group_flags::ALPHA_MASK == 0 && !at.sprite && at.layers == 0 && !scroll && !empty(c) && anim.is_none_or(still) && !deny.contains(&id)
                    && (anim.is_some() || keep.contains(&id) || (hidden && g.clip.is_some()))
            });
            if !sprite && (empty(c) || hidden) {
                // Nothing of it can show (clipped away, or wholly
                // transparent): skip the subtree.
                continue;
            }
            if sprite {
                let t = &g.transform;
                let own_t = state.group_nodes.get(&id).map_or(*t, |o| o.transform);
                let inner_x = x.then(&[own_t[0], own_t[1], own_t[2], own_t[3], 0.0, 0.0]);
                let clip = c.map_or([i32::MIN, i32::MIN, i32::MAX, i32::MAX], |c| c.map(|v| v.round() as i32));
                let own = state.group_nodes.get(&id);
                let outgoing = op * g.opacity >= 1.0
                    && own.is_some_and(|o| o.opacity <= 0.0 && o.transform == g.transform && o.clip == g.clip);
                stack.push(Walk::SpriteEnd(Sprite {
                    group: id,
                    range: order.len()..order.len(),
                    offset: [(x.s * t[4] as f64).round() as i32, (x.s * t[5] as f64).round() as i32],
                    opacity: op * g.opacity,
                    clip,
                    opaque: false,
                    outgoing,
                    animated: anim.is_some(),
                    scale: t[0] / own_t[0],
                }));
                push_kids(&mut stack, Some(id), At { x: inner_x, op: 1.0, seen: at.seen * g.opacity, clip: None, layers: 0, sprite: true });
                continue;
            }
            if scroll && !at.sprite {
                if let Some(v) = viewport(state, &kids, id, g, x, at.seen, c, w.size) {
                    viewports.push(v);
                }
            }
            let mut inner = At { x: x.then(&g.transform), op: op * g.opacity, seen: at.seen * g.opacity, clip: c, layers: at.layers, sprite: at.sprite };
            // ISOLATE (§2.4): the group is drawn into a layer, then blended
            // at its opacity (and what it inherited), exactly. Past the
            // kernel's depth, or at opacity 1, opacity multiplies down.
            let isolate = g.flags & fresco_protocol::group_flags::ISOLATE != 0;
            if g.flags & fresco_protocol::group_flags::ALPHA_MASK != 0 {
                // The first direct fill is coverage only. Keep the whole group
                // invisible if the mask is absent or cannot be isolated.
                let Some(((_, mask), children)) = kids.get(&Some(id)).and_then(|v| v.split_first()) else { continue };
                if at.layers >= fresco_compute::ISOLATE_DEPTH || !state.fill_nodes.contains_key(mask) { continue; }
                emit(w, &mut order, *mask, inner.x, inner.op, c);
                let Some(last) = order.last_mut().filter(|o| o.node == *mask) else { continue };
                let Item::Fill(i) = last.item else { continue };
                last.item = Item::PushMask(i);
                inner.op = 1.0;
                inner.layers += 1;
                stack.push(Walk::End(id));
                for &(_, child) in children.iter().rev() { stack.push(Walk::Node(child, inner)); }
                continue;
            }
            if isolate && inner.op < 1.0 && at.layers < fresco_compute::ISOLATE_DEPTH {
                order.push(OrderItem { item: Item::Push(inner.op.to_bits()), clip: None, node: id });
                stack.push(Walk::End(id));
                inner.op = 1.0;
                inner.layers += 1;
            }
            push_kids(&mut stack, Some(id), inner);
        } else {
            emit(w, &mut order, id, x, op, clip);
        }
    }
    note_lost(state, w.id, &kids);
    if promote.is_some() {
        // Each sprite within the window's size in its own space, and
        // nothing that is not a sprite drawn over one.
        let why = |r: &str| {
            if std::env::var_os("FRESCOD_RENDER_TIMES").is_some() {
                eprintln!("frescod: window {}: no sprites: {r}", w.id);
            }
            false
        };
        if sprites.is_empty() {
            let seen: Vec<String> = state.anim_now.iter().map(|(id, a)| format!("{id}: now {:?} op {} / own {:?}", a.transform, a.opacity, state.group_nodes.get(id).map(|g| (g.transform, g.opacity, g.parent)))).collect();
            return why(&format!("no animated group promoted: {seen:?}"));
        }
        // Window pixels each sprite may cover this frame.
        let mut covers: Vec<[f32; 4]> = Vec::with_capacity(sprites.len());
        for s in sprites.iter_mut() {
            // Boxes are conservative (a fill's reaches a pixel past its
            // path, for its antialiasing): a little past the edge is not
            // content lost.
            let (sw, sh) = (w.size.0 as f32 + 2.5, w.size.1 as f32 + 2.5);
            let mut bbox = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for o in &order[s.range.clone()] {
                if let Some(b) = item_box(w, o.item) {
                    let b = meet(Some(b), o.clip).unwrap();
                    if b[0] < b[2] && b[1] < b[3] {
                        if b[0] < -2.5 || b[1] < -2.5 || b[2] > sw || b[3] > sh {
                            *failed = Some(s.group);
                            return why(&format!("group {} draws {b:?} outside the window in its own space", s.group));
                        }
                        bbox = [bbox[0].min(b[0]), bbox[1].min(b[1]), bbox[2].max(b[2]), bbox[3].max(b[3])];
                    }
                }
            }
            let (ox, oy) = (s.offset[0] as f32, s.offset[1] as f32);
            let c = s.clip.map(|v| v as f32);
            if s.opacity <= 0.0 {
                bbox = [0.0; 4];
            }
            let k = s.scale;
            covers.push([(bbox[0] * k + ox).max(c[0]), (bbox[1] * k + oy).max(c[1]), (bbox[2] * k + ox).min(c[2]), (bbox[3] * k + oy).min(c[3])]);
            // Its own pixels hide the window under it wherever it shows:
            // an opaque, square rect drawn before anything isolated,
            // covering its clip (in its own space, within the window).
            let k = s.scale;
            let local = [(c[0] - ox) / k, (c[1] - oy) / k, (c[2] - ox) / k, (c[3] - oy) / k];
            let local = [local[0].max(0.0), local[1].max(0.0), local[2].min(w.size.0 as f32), local[3].min(w.size.1 as f32)];
            s.opaque = order[s.range.clone()]
                .iter()
                .take_while(|o| !matches!(o.item, Item::Push(_) | Item::PushMask(_)))
                .any(|o| {
                    let covers = |b: [f32; 4]| {
                        let b = meet(Some(b), o.clip).unwrap();
                        b[0] <= local[0] && b[1] <= local[1] && b[2] >= local[2] && b[3] >= local[3]
                    };
                    match o.item {
                        Item::Rect(i) => w.rects.get(i).is_some_and(|r| {
                            r.color[3] >= 1.0 && r.radius <= 0.0 && covers([r.position[0], r.position[1], r.position[0] + r.size[0], r.position[1] + r.size[1]])
                        }),
                        // A slide's background: an opaque axis-aligned
                        // rectangle path.
                        // A projected triangle may occupy only half its corner-aligned bounds.
                        Item::Fill(i) if !state.mesh_views.contains_key(&o.node) => w.fills.get(i).is_some_and(|f| {
                            let t = f.transform;
                            let solid = match &f.gradient {
                                None => f.color[3] >= 1.0,
                                Some(g) => f.color[3] >= 1.0 && g.stops.iter().all(|(_, c)| c[3] >= 1.0),
                            };
                            let (lo, hi) = f.points.iter().fold(([f32::MAX; 2], [f32::MIN; 2]), |(lo, hi), p| {
                                ([lo[0].min(p[0]), lo[1].min(p[1])], [hi[0].max(p[0]), hi[1].max(p[1])])
                            });
                            let corners = !f.points.is_empty() && f.points.len() <= 5
                                && f.points.iter().all(|p| (p[0] == lo[0] || p[0] == hi[0]) && (p[1] == lo[1] || p[1] == hi[1]));
                            let (x0, x1) = (t[0] * lo[0] + t[4], t[0] * hi[0] + t[4]);
                            let (y0, y1) = (t[3] * lo[1] + t[5], t[3] * hi[1] + t[5]);
                            let b = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
                            let b = f.clip.map_or(b, |c| [b[0].max(c[0]), b[1].max(c[1]), b[2].min(c[2]), b[3].min(c[3])]);
                            solid && corners && t[1] == 0.0 && t[2] == 0.0 && covers(b)
                        }),
                        _ => false,
                    }
                });
        }
        // Whatever is drawn after a sprite and is not a sprite must miss
        // it: the window under the sprites is drawn first, then they.
        let in_sprite = |i: usize| sprites.iter().any(|s| s.range.contains(&i));
        for (k, s) in sprites.iter().enumerate() {
            let c = covers[k];
            if c[0] >= c[2] || c[1] >= c[3] {
                continue;
            }
            for (i, o) in order.iter().enumerate().skip(s.range.end) {
                if in_sprite(i) {
                    continue;
                }
                let Some(b) = item_box(w, o.item) else {
                    continue;
                };
                let b = meet(Some(b), o.clip).unwrap();
                if b[0] < c[2] && c[0] < b[2] && b[1] < c[3] && c[1] < b[3] {
                    *failed = Some(s.group);
                    return why(&format!("node {} is drawn over group {} at {b:?}", o.node, s.group));
                }
            }
        }
        // The window under the sprites is rastered by tiles only.
        w.sprites = sprites;
        w.order = Some(order);
        return true;
    }
    // What is drawn after each viewport's content, over its area.
    for (mut s, content) in viewports {
        let Some(last) = order.iter().rposition(|o| content.contains(&o.node)) else {
            // No content drawn: nothing to move.
            continue;
        };
        let a = s.area.map(|v| v as f32);
        for o in &order[last + 1..] {
            let Some(b) = item_box(w, o.item) else { continue };
            let b = meet(Some(b), meet(o.clip, Some(a))).unwrap();
            if b[0] < b[2] && b[1] < b[3] {
                s.over.push([b[0].floor() as u32, b[1].floor() as u32, b[2].ceil() as u32, b[3].ceil() as u32]);
            }
        }
        if s.over.len() > 64 {
            let u = s.over.iter().fold([u32::MAX, u32::MAX, 0, 0], |u, b| [u[0].min(b[0]), u[1].min(b[1]), u[2].max(b[2]), u[3].max(b[3])]);
            s.over = vec![u];
        }
        w.scrolls.push(s);
    }
    w.order = Some(order);
    true
}

/// Where the walk in [`grouped_frame`] is.
#[derive(Clone, Copy)]
struct At {
    x: Xf,
    /// Multiplied into leaves' alpha.
    op: f32,
    /// Every ancestor's opacity, isolated ones too (what a viewport is
    /// seen through).
    seen: f32,
    clip: Option<[f32; 4]>,
    /// Isolated layers open around this node.
    layers: u32,
    /// Inside a sprite's content.
    sprite: bool,
}

enum Walk {
    Node(u32, At),
    /// The end of isolated group `id`.
    End(u32),
    /// The end of a sprite's content.
    SpriteEnd(Sprite),
}

/// A `SCROLL` group `id` (composed transform `x` of its parent, opacity
/// `op`, clip `c` in window pixels) as a [`Scroll`], with the node ids of
/// its content's leaves; `None` if it is not in the shape the shift needs
/// (§4: a clip, an opaque background rect first, the content group second,
/// fully opaque).
#[allow(clippy::too_many_arguments)]
fn viewport(
    state: &fresco_scene_server::command::envelope_frontend::WindowSceneState,
    kids: &HashMap<Option<u32>, Vec<(u32, u32)>>,
    id: u32,
    g: &fresco_protocol::GroupParams,
    x: Xf,
    op: f32,
    c: Option<[f32; 4]>,
    size: (u32, u32),
) -> Option<(Scroll, std::collections::HashSet<u32>)> {
    use std::hash::{Hash, Hasher};
    let c = c?;
    let ch = kids.get(&Some(id))?;
    let (&(_, bg_id), &(_, content_id)) = (ch.first()?, ch.get(1)?);
    let bg = state.rect_nodes.get(&bg_id)?;
    let content = state.group_nodes.get(&content_id)?;
    if op * g.opacity != 1.0 || bg.a != 1.0 || bg.radius != 0.0 {
        return None;
    }
    let xg = x.then(&g.transform);
    let b = xg.rect([bg.x, bg.y, bg.x + bg.w, bg.y + bg.h]);
    // Whole pixels the background covers, inside the clip and the window.
    let area = [
        c[0].max(b[0]).max(0.0).ceil(),
        c[1].max(b[1]).max(0.0).ceil(),
        c[2].min(b[2]).min(size.0 as f32).floor(),
        c[3].min(b[3]).min(size.1 as f32).floor(),
    ];
    if !(area[0] < area[2] && area[1] < area[3]) {
        return None;
    }
    let xc = xg.then(&content.transform);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Where the viewport sits and what it is.
    (id, x.s.to_bits(), x.tx.to_bits(), x.ty.to_bits(), op.to_bits()).hash(&mut h);
    c.map(f32::to_bits).hash(&mut h);
    hash_ser(&mut h, g);
    (bg_id, bg.r.to_bits(), bg.g.to_bits(), bg.b.to_bits()).hash(&mut h);
    // The content in its own space: its translation left out.
    let mut local = *content;
    local.transform[4] = 0.0;
    local.transform[5] = 0.0;
    content_id.hash(&mut h);
    hash_ser(&mut h, &local);
    let mut slots = Vec::new();
    let mut leaves = std::collections::HashSet::new();
    let mut walk = vec![content_id];
    while let Some(n) = walk.pop() {
        for &(order, k) in kids.get(&Some(n)).map(Vec::as_slice).unwrap_or(&[]) {
            (order, k).hash(&mut h);
            if let Some(gp) = state.group_nodes.get(&k) {
                hash_ser(&mut h, gp);
                walk.push(k);
            } else {
                leaves.insert(k);
                if let Some(p) = state.rect_nodes.get(&k) {
                    hash_ser(&mut h, p);
                } else if let Some(p) = state.path_nodes.get(&k) {
                    hash_ser(&mut h, p);
                } else if let Some(p) = state.fill_nodes.get(&k) {
                    hash_ser(&mut h, p);
                } else if let Some(view) = state.mesh_views.get(&k) {
                    hash_ser(&mut h, view);
                    hash_ser(&mut h, &state.mesh_nodes.get(&view.mesh));
                } else if let Some(p) = state.texture_nodes.get(&k) {
                    hash_ser(&mut h, p);
                    slots.push(p.slot_id);
                } else if let Some(p) = state.texture_xf_nodes.get(&k) {
                    hash_ser(&mut h, p);
                    slots.push(p.slot_id);
                } else if let Some(p) = state.texture_persp_nodes.get(&k) {
                    hash_ser(&mut h, p);
                    slots.push(p.slot_id);
                } else if let Some(p) = state.glyph_run_nodes.get(&k) {
                    hash_ser(&mut h, p);
                    hash_ser(&mut h, &state.glyph_turns.get(&k));
                    slots.push(p.atlas_slot_id);
                }
            }
        }
    }
    slots.sort_unstable();
    slots.dedup();
    let scroll = Scroll {
        group: id,
        area: area.map(|v| v as u32),
        offset: [xc.tx, xc.ty],
        hash: h.finish(),
        slots,
        over: Vec::new(),
    };
    Some((scroll, leaves))
}

fn hash_ser<T: serde::Serialize, H: std::hash::Hasher>(h: &mut H, v: &T) {
    match fresco_protocol::encode(v) {
        Ok(b) => h.write(&b),
        Err(_) => h.write_u8(0xff),
    }
}

/// A conservative window-pixel box of what `item` of `w` draws (before
/// its clip); `None` if it draws nothing.
fn item_box(w: &WindowFrame, item: fresco_compute::Node) -> Option<[f32; 4]> {
    use fresco_compute::Node;
    Some(match item {
        Node::Push(_) | Node::PushMask(_) | Node::Pop => return None,
        Node::Rect(i) => {
            let r = w.rects.get(i)?;
            [r.position[0], r.position[1], r.position[0] + r.size[0], r.position[1] + r.size[1]]
        }
        Node::Path(i) => {
            let [cx, cy, len, wid] = w.paths.get(i)?.model;
            let e = 0.5 * len.hypot(wid) + 1.0;
            [cx - e, cy - e, cx + e, cy + e]
        }
        Node::Fill(i) => {
            let f = w.fills.get(i)?;
            let t = f.transform;
            let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for p in &f.points {
                let (px, py) = (t[0] * p[0] + t[2] * p[1] + t[4], t[1] * p[0] + t[3] * p[1] + t[5]);
                b = [b[0].min(px), b[1].min(py), b[2].max(px), b[3].max(py)];
            }
            let b = [b[0] - 1.0, b[1] - 1.0, b[2] + 1.0, b[3] + 1.0];
            meet(Some(b), f.clip).unwrap()
        }
        Node::Quad(b, q) => {
            let [x, y, qw, qh] = w.batches.get(b)?.nodes.get(q)?.model;
            [x, y, x + qw, y + qh]
        }
        Node::TextureXf(i) => {
            let p = w.texture_xfs.get(i)?;
            let [a, b, c, d, e, f] = p.transform;
            let aligned = (b == 0.0 && c == 0.0) || (a == 0.0 && d == 0.0);
            let det = f64::from(a) * f64::from(d) - f64::from(b) * f64::from(c);
            let (pad_x, pad_y) = if aligned || !det.is_finite() || det.abs() < f64::from(fresco_compute::TURN_MIN_DET) {
                (0.0, 0.0)
            } else {
                let inv = [
                    (f64::from(d) / det) as f32,
                    (-f64::from(c) / det) as f32,
                    (-f64::from(b) / det) as f32,
                    (f64::from(a) / det) as f32,
                ];
                (
                    0.5 * (inv[0] * inv[0] + inv[1] * inv[1]).sqrt(),
                    0.5 * (inv[2] * inv[2] + inv[3] * inv[3]).sqrt(),
                )
            };
            let mut bx = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
            for (cx, cy) in [(-pad_x, -pad_y), (p.w + pad_x, -pad_y), (-pad_x, p.h + pad_y), (p.w + pad_x, p.h + pad_y)] {
                let (px, py) = (a * cx + c * cy + e, b * cx + d * cy + f);
                bx = [bx[0].min(px), bx[1].min(py), bx[2].max(px), bx[3].max(py)];
            }
            match p.clip {
                Some(cl) => [bx[0].max(cl[0]), bx[1].max(cl[1]), bx[2].min(cl[2]), bx[3].min(cl[3])],
                None => bx,
            }
        }
        Node::TexturePersp(i) => {
            let p = w.texture_persps.get(i)?;
            let h = p.homography;
            let mut bx = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
            for (qx, qy) in [(0.0f64, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let x = f64::from(h[0]) * qx + f64::from(h[1]) * qy + f64::from(h[2]);
                let y = f64::from(h[3]) * qx + f64::from(h[4]) * qy + f64::from(h[5]);
                let pw = f64::from(h[6]) * qx + f64::from(h[7]) * qy + f64::from(h[8]);
                if !pw.is_finite() || pw <= 1e-6 {
                    return None;
                }
                let (px, py) = ((x / pw) as f32, (y / pw) as f32);
                if !px.is_finite() || !py.is_finite() {
                    return None;
                }
                bx = [bx[0].min(px), bx[1].min(py), bx[2].max(px), bx[3].max(py)];
            }
            let bx = [bx[0] - 1.0, bx[1] - 1.0, bx[2] + 1.0, bx[3] + 1.0];
            match p.clip {
                Some(cl) => [bx[0].max(cl[0]), bx[1].max(cl[1]), bx[2].min(cl[2]), bx[3].min(cl[3])],
                None => bx,
            }
        }
        Node::Run(b, r) => {
            let batch = w.glyph_batches.get(b)?;
            let n = batch.nodes.get(r)?;
            let (count, off) = (n.meta[0].max(0) as usize, n.meta[1].max(0) as usize);
            let mut bx = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            let [a, b, c, d] = turn_of(n).unwrap_or([1.0, 0.0, 0.0, 1.0]);
            for g in batch.glyphs.get(off..off + count)? {
                let x = g.d_offset[0] + g.bearing[0];
                let y = g.d_offset[1] - g.bearing[1];
                let (w, h) = (g.atlas_uv[2], g.atlas_uv[3]);
                // The glyph box's corners, turned (a turned box is grown by
                // the half texel its edges fade over).
                let e = if a == 1.0 && b == 0.0 && c == 0.0 && d == 1.0 { 0.0 } else { 0.5 };
                for (u, v) in [(x - e, y - e), (x + w + e, y - e), (x - e, y + h + e), (x + w + e, y + h + e)] {
                    let (px, py) = (n.origin[0] + a * u + c * v, n.origin[1] + b * u + d * v);
                    bx = [bx[0].min(px), bx[1].min(py), bx[2].max(px), bx[3].max(py)];
                }
            }
            bx
        }
    })
}

/// A run's turn (`ATRIUM_TEXT_GLYPH_TURN`) rides in lanes of its
/// [`GlyphRunNode`] the Vulkan kernel does not read: `meta[2] = 1`, then
/// `[a, b]` in `origin[2..4]` and `[c, d]` in `atlas_dim[2..4]`.
/// A run's glyphs by atlas: its own (slot, size) and, for frescod's text
/// with colour glyphs (`GLYPH_COLOR`), the paired colour atlas
/// (docs/spec/fonts.md §6). Empty parts left out.
/// Say once (per window, node and reason) when a node frescod holds is
/// drawn nowhere because its parent group is gone, or drawn under
/// everything because it was never placed in a window that uses groups:
/// a label that does not show can then be traced to its node.
fn note_lost(
    state: &fresco_scene_server::command::envelope_frontend::WindowSceneState,
    window: u32,
    kids: &HashMap<Option<u32>, Vec<(u32, u32)>>,
) {
    let mut reached: std::collections::HashSet<u32> = std::collections::HashSet::with_capacity(state.placements.len() + state.group_nodes.len());
    let mut stack: Vec<Option<u32>> = vec![None];
    while let Some(of) = stack.pop() {
        for &(_, id) in kids.get(&of).map(Vec::as_slice).unwrap_or(&[]) {
            if reached.insert(id) && state.group_nodes.contains_key(&id) {
                stack.push(Some(id));
            }
        }
    }
    for (&id, p) in &state.placements {
        if !reached.contains(&id) {
            note_once(window, id, 0, || format!("node {id} is placed under group {:?}, which is not in the window's tree: drawn nowhere", p.parent));
        }
    }
    for &id in state.glyph_run_nodes.keys() {
        if !state.placements.contains_key(&id) {
            note_once(window, id, 1, || format!("text run {id} has no place: drawn under everything"));
        }
    }
}

fn note_once(window: u32, id: u32, why: u8, say: impl FnOnce() -> String) {
    static SAID: std::sync::Mutex<Option<std::collections::HashSet<(u32, u32, u8)>>> = std::sync::Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let said = said.get_or_insert_with(Default::default);
    if said.len() < 4096 && said.insert((window, id, why)) {
        eprintln!("fresco: window {window}: {}", say());
    }
}

fn run_parts(p: &fresco_protocol::GlyphRunParams) -> Vec<(u32, [f32; 2], Vec<GlyphInstance>)> {
    let inst = |g: &fresco_protocol::GlyphInstance| GlyphInstance {
        d_offset: [g.dx, g.dy],
        atlas_uv: [(g.atlas_u & !fresco_protocol::GLYPH_COLOR) as f32, g.atlas_v as f32, g.atlas_w as f32, g.atlas_h as f32],
        bearing: [g.bearing_x, g.bearing_y],
        ..Default::default()
    };
    let colored = |g: &&fresco_protocol::GlyphInstance| g.atlas_u & fresco_protocol::GLYPH_COLOR != 0;
    let mono: Vec<GlyphInstance> = p.glyphs.iter().filter(|g| !colored(g)).map(inst).collect();
    let color: Vec<GlyphInstance> = p.glyphs.iter().filter(colored).map(inst).collect();
    let mut out = Vec::with_capacity(2);
    if !mono.is_empty() || color.is_empty() {
        out.push((p.atlas_slot_id, [p.atlas_width as f32, p.atlas_height as f32], mono));
    }
    if !color.is_empty() {
        let (cw, ch) = fresco_protocol::color_atlas_dims(p.atlas_width, p.atlas_height);
        out.push((fresco_protocol::color_atlas_slot(p.atlas_slot_id), [cw as f32, ch as f32], color));
    }
    out
}

fn turned(mut n: GlyphRunNode, turn: Option<&[f32; 4]>) -> GlyphRunNode {
    if let Some(&[a, b, c, d]) = turn {
        n.meta[2] = 1;
        n.origin[2..4].copy_from_slice(&[a, b]);
        n.atlas_dim[2..4].copy_from_slice(&[c, d]);
    }
    n
}

/// What [`turned`] put in `n`.
fn turn_of(n: &GlyphRunNode) -> Option<[f32; 4]> {
    (n.meta[2] == 1).then(|| [n.origin[2], n.origin[3], n.atlas_dim[2], n.atlas_dim[3]])
}

fn translate_rect(p: &RectParams, ox: f32, oy: f32) -> SceneNode {
    SceneNode {
        position: [p.x + ox, p.y + oy],
        size:     [p.w, p.h],
        color:    [p.r, p.g, p.b, p.a],
        radius:   p.radius,
        _pad:     [0.0; 3],
    }
}

fn window_fill(state: &fresco_scene_server::command::envelope_frontend::WindowSceneState, id: u32) -> Option<fresco_compute::fill::Fill> {
    if let Some(p) = state.fill_nodes.get(&id) { return Some(translate_fill(p)); }
    let view = state.mesh_views.get(&id)?;
    Some(crate::mesh::project(state.mesh_nodes.get(&view.mesh)?, view))
}

fn translate_fill(p: &fresco_protocol::FillParams) -> fresco_compute::fill::Fill {
    use fresco_compute::fill::{Fill, FillRule, Gradient, GradientShape};
    use fresco_protocol::FillPaint;
    let stops = |s: &[fresco_protocol::GradientStop]| s.iter().map(|s| (s.offset, [s.r, s.g, s.b, s.a])).collect();
    let (color, gradient) = match &p.paint {
        FillPaint::Solid { r, g, b, a } => ([*r, *g, *b, *a * p.opacity], None),
        FillPaint::Linear { x0, y0, x1, y1, stops: s } => (
            [0.0, 0.0, 0.0, p.opacity],
            Some(Gradient { shape: GradientShape::Linear { p0: [*x0, *y0], p1: [*x1, *y1] }, stops: stops(s) }),
        ),
        FillPaint::Radial { cx, cy, radius, stops: s } => (
            [0.0, 0.0, 0.0, p.opacity],
            Some(Gradient { shape: GradientShape::Radial { center: [*cx, *cy], radius: *radius }, stops: stops(s) }),
        ),
    };
    Fill {
        verbs: p.verbs.clone(),
        points: p.points.clone(),
        transform: p.transform,
        rule: if p.rule == 1 { FillRule::EvenOdd } else { FillRule::NonZero },
        color,
        clip: p.clip,
        gradient,
    }
}

fn translate_texture(p: &TextureParams, ox: f32, oy: f32) -> TextureNode {
    TextureNode { model: [p.x + ox, p.y + oy, p.w, p.h] }
}

fn translate_path(p: &PathParams, ox: f32, oy: f32) -> PathNode {
    PathNode {
        model: [p.cx + ox, p.cy + oy, p.length, p.width],
        extra: [p.angle, 0.0, 0.0, 0.0],
        color: [p.r, p.g, p.b, p.a],
    }
}

#[cfg(test)]
mod advance_tests {
    use super::*;
    use std::sync::Arc;

    /// Drawings patched in place, through the spare, or by a copy, while
    /// readers hold them at random: each one is exactly what was drawn.
    #[test]
    fn advance_keeps_every_drawing_exact() {
        let (w, h) = (37u32, 23u32);
        let mut truth = vec![0u32; (w * h) as usize];
        let mut latest = Arc::new(Pixels { gen: 1, width: w, height: h, px: truth.clone(), seq: 1, since: Vec::new() });
        let mut spare = None;
        let mut held: Vec<Arc<Pixels>> = Vec::new();
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for step in 2..400u64 {
            let x0 = (next() % w as u64) as u32;
            let y0 = (next() % h as u64) as u32;
            let x1 = x0 + 1 + (next() % (w - x0) as u64) as u32;
            let y1 = y0 + 1 + (next() % (h - y0) as u64) as u32;
            let paint = |px: &mut [u32]| {
                for y in y0..y1 {
                    for x in x0..x1 {
                        px[(y * w + x) as usize] = (step as u32) << 8 | x ^ y;
                    }
                }
                Ok(())
            };
            paint(&mut truth).unwrap();
            // A reader holds the latest now and then, for a step or two.
            if next() % 3 == 0 {
                held.push(latest.clone());
            }
            if held.len() > 1 || next() % 2 == 0 {
                held.clear();
            }
            spare = advance(&mut latest, spare, step, step as u32, [x0, y0, x1, y1], paint).unwrap();
            assert_eq!(latest.px, truth, "step {step}");
            assert_eq!((latest.gen, latest.seq), (step, step as u32));
            assert_eq!(latest.since[0], (step - 1, [x0, y0, x1, y1]));
        }
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    /// Past the op budget, drops come back as the dropped nodes' ids,
    /// across a glyph batch whose atlas is gone (left out of the scene).
    #[test]
    fn budget_drops_are_reported_by_node_id() {
        let mut s = SceneState::default();
        s.slots.insert(9, fresco_compute::Texture {
            width: 8, height: 8, format: fresco_compute::TexFormat::R8, data: vec![255; 64],
        });
        let n = fresco_compute::MAX_OPS as usize - 2;
        let rect = |i: usize| SceneNode {
            position: [(i % 60) as f32, (i / 60 % 60) as f32], size: [2.0, 2.0],
            color: [1.0, 0.0, 0.0, 1.0], ..Default::default()
        };
        let g = GlyphInstance { atlas_uv: [0.0, 0.0, 4.0, 4.0], bearing: [0.0, 4.0], ..Default::default() };
        let run = |off: i32, count: i32| GlyphRunNode {
            origin: [5.0, 20.0, 0.0, 0.0], color: [0.0, 0.0, 0.0, 1.0], meta: [count, off, 0, 0], ..Default::default()
        };
        let f = WindowFrame {
            id: 1,
            size: (64, 64),
            rects: (0..n).map(rect).collect(),
            rect_ids: (0..n as u32).map(|i| 1000 + i).collect(),
            glyph_batches: vec![
                GlyphRunBatch { atlas_slot_id: 5, nodes: vec![run(0, 3)], glyphs: vec![g; 3] },
                GlyphRunBatch { atlas_slot_id: 9, nodes: vec![run(0, 5), run(5, 1)], glyphs: vec![g; 6] },
            ],
            run_ids: vec![vec![7], vec![20, 21]],
            ..Default::default()
        };
        let (frame, drops) = s.pack_report(&f, 64, 64);
        assert_eq!(frame.header.op_count as usize, n);
        let why = fresco_protocol::fill_drop::OP_BUDGET;
        assert_eq!(drops, vec![(20, why), (21, why)]);
    }
}

#[cfg(test)]
mod group_tests {
    //! Windows that use groups (fresco-scene-groups.md §2–3).
    use super::*;
    use fresco_compute::reference;
    use fresco_protocol::{GroupParams, PlaceParams};
    use fresco_scene_server::command::envelope_frontend::WindowSceneState;

    const W: u32 = 64;

    fn rect(s: &mut WindowSceneState, id: u32, x: f32, y: f32, w: f32, h: f32, c: [f32; 4]) {
        s.leaf_replaces(id);
        s.rect_nodes.insert(id, RectParams { x, y, w, h, r: c[0], g: c[1], b: c[2], a: c[3], radius: 0.0 });
        s.node_writers.insert(id, 1);
    }
    fn group(s: &mut WindowSceneState, id: u32, parent: Option<u32>, order: u32, t: [f32; 6], clip: Option<[f32; 4]>) {
        s.set_group(id, GroupParams { parent, order, transform: t, clip, opacity: 1.0, flags: 0 }, 1).unwrap();
    }
    fn place(s: &mut WindowSceneState, id: u32, parent: Option<u32>, order: u32) {
        s.place(id, PlaceParams { parent, order }, 1).unwrap();
    }
    fn flat(s: &WindowSceneState) -> WindowFrame {
        // What `window_frame` builds for a window without groups.
        let mut w = WindowFrame { id: 1, size: (W, W), ..Default::default() };
        let mut ids: Vec<&u32> = s.rect_nodes.keys().collect();
        ids.sort_unstable();
        for id in ids {
            w.rect_ids.push(*id);
            w.rects.push(translate_rect(&s.rect_nodes[id], 0.0, 0.0));
        }
        w
    }
    fn grouped(s: &WindowSceneState) -> WindowFrame {
        let mut w = WindowFrame { id: 1, size: (W, W), ..Default::default() };
        grouped_frame(s, &mut w, None);
        w
    }
    fn draw(w: &WindowFrame) -> Vec<u32> {
        reference::render(&SceneState::default().pack(w, W, W))
    }
    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    const ID: [f32; 6] = GroupParams::IDENTITY;

    #[test]
    fn a_projected_triangle_does_not_hide_its_whole_sprite_clip() {
        use fresco_protocol::mesh::{MeshParams, MeshViewParams};
        let mut state = WindowSceneState::new();
        group(&mut state, 10, None, 0, ID, Some([0., 0., 64., 64.]));
        state.mesh_nodes.insert(1, MeshParams {
            positions: vec![[-1., -1., 0.5], [-1., 1., 0.5], [1., 1., 0.5]], triangles: vec![[0, 1, 2]],
        });
        state.mesh_views.insert(2, MeshViewParams {
            mesh: 1, clip_from_mesh: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]],
            viewport: [0., 0., 64., 64.], color: RED,
        });
        state.node_writers.insert(2, 1);
        place(&mut state, 2, Some(10), 0);
        let mut w = WindowFrame { id: 1, size: (W, W), ..Default::default() };
        assert!(grouped_frame(&state, &mut w, Some(&[10].into_iter().collect())));
        assert_eq!(w.sprites.len(), 1);
        assert!(!w.sprites[0].opaque);
    }

    /// A turned glyph run (GLYPH_TURN) draws as fresco-compute draws the
    /// same run turned, flat or in a group (moved by it, the turn kept).
    #[test]
    fn turned_glyph_runs_draw_turned() {
        let atlas: Vec<u8> = (0..64u32).map(|i| (i * 37 % 251 + 4) as u8).collect();
        let glyph = fresco_protocol::GlyphInstance { dx: 0.0, dy: 0.0, atlas_u: 2, atlas_v: 1, atlas_w: 4, atlas_h: 6, bearing_x: 1.0, bearing_y: 5.0 };
        let run = fresco_protocol::GlyphRunParams {
            x: 20.0, y: 30.0, atlas_slot_id: 9, atlas_width: 8, atlas_height: 8,
            r: 0.1, g: 0.2, b: 0.9, a: 1.0,
            glyphs: vec![glyph, fresco_protocol::GlyphInstance { dx: 6.0, ..glyph }],
        };
        let turn = [0.8, 0.6, -0.6, 0.8];
        let want = |dx: f32, dy: f32| {
            let scene = fresco_compute::Scene {
                textures: vec![fresco_compute::Texture { width: 8, height: 8, format: fresco_compute::TexFormat::R8, data: atlas.clone() }],
                glyph_batches: vec![fresco_compute::GlyphBatch { atlas: 0, runs: vec![fresco_compute::GlyphRun {
                    origin: [20.0 + dx, 30.0 + dy],
                    color: [0.1, 0.2, 0.9, 1.0],
                    glyphs: run.glyphs.iter().map(|g| fresco_compute::Glyph {
                        d_offset: [g.dx, g.dy],
                        atlas_uv: [g.atlas_u as f32, g.atlas_v as f32, g.atlas_w as f32, g.atlas_h as f32],
                        bearing: [g.bearing_x, g.bearing_y],
                    }).collect(),
                    turn: Some(turn),
                }] }],
                ..Default::default()
            };
            let mut f = fresco_compute::Frame::pack(&scene, W, W, W);
            f.header.clear = fresco_compute::TRANSPARENT; // as a window's surface
            reference::render(&f)
        };
        let mut st = SceneState::default();
        st.slots.insert(9, fresco_compute::Texture { width: 8, height: 8, format: fresco_compute::TexFormat::R8, data: atlas.clone() });
        let draw = |w: &WindowFrame| reference::render(&st.pack(w, W, W));
        let mut s = WindowSceneState::new();
        s.leaf_replaces(1);
        s.glyph_run_nodes.insert(1, run.clone());
        s.glyph_turns.insert(1, turn);
        s.node_writers.insert(1, 1);
        // Unplaced (an upright run would differ).
        assert_eq!(draw(&grouped(&s)), want(0.0, 0.0));
        // In a group moved by (7, -4): moved, still turned.
        group(&mut s, 100, None, 0, [1.0, 0.0, 0.0, 1.0, 7.0, -4.0], None);
        place(&mut s, 1, Some(100), 0);
        assert_eq!(draw(&grouped(&s)), want(7.0, -4.0));
        // The run's box (for damage and drops) holds every drawn pixel.
        let w = grouped(&s);
        let b = item_box(&w, fresco_compute::Node::Run(0, 0)).unwrap();
        let clear = draw(&WindowFrame { id: 1, size: (W, W), ..Default::default() })[0];
        let img = draw(&w);
        for y in 0..W {
            for x in 0..W {
                if img[(y * W + x) as usize] != clear {
                    let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                    assert!(cx >= b[0] && cx < b[2] && cy >= b[1] && cy < b[3], "({x}, {y}) outside {b:?}");
                }
            }
        }
    }

    #[test]
    fn unplaced_leaves_draw_as_a_flat_window() {
        let mut s = WindowSceneState::new();
        rect(&mut s, 2, 0.0, 0.0, 40.0, 40.0, RED);
        rect(&mut s, 1, 20.0, 20.0, 40.0, 40.0, BLUE);
        let want = draw(&flat(&s));
        group(&mut s, 100, None, 0, ID, None); // an empty group: the window now uses groups
        assert!(s.has_groups());
        assert_eq!(draw(&grouped(&s)), want);
    }

    #[test]
    fn a_translated_group_equals_the_same_rects_moved_by_hand() {
        let mut s = WindowSceneState::new();
        group(&mut s, 100, None, 0, [1.0, 0.0, 0.0, 1.0, 10.0, 5.0], None);
        rect(&mut s, 1, 0.0, 0.0, 8.0, 8.0, RED);
        place(&mut s, 1, Some(100), 0);
        let mut by_hand = WindowSceneState::new();
        rect(&mut by_hand, 1, 10.0, 5.0, 8.0, 8.0, RED);
        assert_eq!(draw(&grouped(&s)), draw(&flat(&by_hand)));
        // Scale 2 about the group's origin, then the translation.
        group(&mut s, 100, None, 0, [2.0, 0.0, 0.0, 2.0, 10.0, 5.0], None);
        let mut by_hand = WindowSceneState::new();
        rect(&mut by_hand, 1, 10.0, 5.0, 16.0, 16.0, RED);
        assert_eq!(draw(&grouped(&s)), draw(&flat(&by_hand)));
    }

    #[test]
    fn siblings_draw_by_order_then_id_not_by_kind_or_id() {
        let mut s = WindowSceneState::new();
        group(&mut s, 100, None, 0, ID, None);
        rect(&mut s, 1, 0.0, 0.0, 64.0, 64.0, RED);
        rect(&mut s, 2, 0.0, 0.0, 64.0, 64.0, BLUE);
        // Higher id, lower order: drawn first, so red (id 1) ends on top.
        place(&mut s, 2, Some(100), 1);
        place(&mut s, 1, Some(100), 2);
        let px = draw(&grouped(&s));
        let mut red = WindowSceneState::new();
        rect(&mut red, 1, 0.0, 0.0, 64.0, 64.0, RED);
        assert_eq!(px, draw(&flat(&red)));
    }

    #[test]
    fn clips_nest_and_a_hidden_subtree_is_skipped() {
        let mut s = WindowSceneState::new();
        // Outer clip [0,0,32,64), inner group translated by 16 with its own
        // clip [0,0,40,64) in the outer's space: the meet is [0,0,32,64).
        group(&mut s, 100, None, 0, ID, Some([0.0, 0.0, 32.0, 64.0]));
        group(&mut s, 101, Some(100), 0, [1.0, 0.0, 0.0, 1.0, 16.0, 0.0], Some([0.0, 0.0, 40.0, 64.0]));
        rect(&mut s, 1, 0.0, 0.0, 64.0, 64.0, RED);
        place(&mut s, 1, Some(101), 0);
        let mut by_hand = WindowSceneState::new();
        rect(&mut by_hand, 1, 16.0, 0.0, 16.0, 64.0, RED);
        assert_eq!(draw(&grouped(&s)), draw(&flat(&by_hand)));
        // A group whose clip misses the window: nothing under it is packed.
        group(&mut s, 101, Some(100), 0, ID, Some([100.0, 0.0, 120.0, 64.0]));
        let w = grouped(&s);
        assert!(w.order.as_ref().unwrap().is_empty() && w.rects.is_empty());
    }

    #[test]
    fn a_scrolled_list_is_one_transform_change() {
        // A viewport at y 16..48 holding a 200 px tall column of 8 px rows.
        let mut s = WindowSceneState::new();
        group(&mut s, 100, None, 0, ID, Some([0.0, 16.0, 64.0, 48.0]));
        group(&mut s, 101, Some(100), 0, [1.0, 0.0, 0.0, 1.0, 0.0, 16.0], None);
        for i in 0..25u32 {
            rect(&mut s, i + 1, 0.0, i as f32 * 8.0, 64.0, 8.0, if i % 2 == 0 { RED } else { BLUE });
            place(&mut s, i + 1, Some(101), i);
        }
        let at_0 = draw(&grouped(&s));
        // Scroll by 8: the content group moves up; the viewport stays.
        group(&mut s, 101, Some(100), 0, [1.0, 0.0, 0.0, 1.0, 0.0, 8.0], None);
        let at_8 = draw(&grouped(&s));
        let row = |px: &[u32], y: usize| px[y * W as usize];
        assert_eq!(row(&at_0, 20), row(&at_8, 28)); // shifted by 8 inside the viewport
        assert_eq!(row(&at_0, 8), row(&at_8, 8)); // outside it, unchanged (clear)
        assert_eq!(row(&at_8, 50), row(&at_0, 50));
    }

    #[test]
    fn opacity_multiplies_down_the_tree() {
        let mut s = WindowSceneState::new();
        s.set_group(100, GroupParams { parent: None, order: 0, transform: ID, clip: None, opacity: 0.5, flags: 0 }, 1).unwrap();
        s.set_group(101, GroupParams { parent: Some(100), order: 0, transform: ID, clip: None, opacity: 0.5, flags: 0 }, 1).unwrap();
        rect(&mut s, 1, 0.0, 0.0, 8.0, 8.0, RED);
        place(&mut s, 1, Some(101), 0);
        let w = grouped(&s);
        assert_eq!(w.rects[0].color[3], 0.25);
    }

    /// ISOLATE (§2.4): a faded card's overlapping leaves are drawn into a
    /// layer and blended at the group's opacity (and what it inherited);
    /// inside, alpha is no longer multiplied. Past the kernel's depth,
    /// opacity multiplies again.
    #[test]
    fn isolated_groups_blend_their_layer() {
        use fresco_protocol::group_flags::ISOLATE;
        let iso = |s: &mut WindowSceneState, id, parent, opacity| {
            s.set_group(id, GroupParams { parent, order: 0, transform: ID, clip: None, opacity, flags: ISOLATE }, 1).unwrap();
        };
        let mut s = WindowSceneState::new();
        s.set_group(99, GroupParams { parent: None, order: 0, transform: ID, clip: None, opacity: 0.5, flags: 0 }, 1).unwrap();
        iso(&mut s, 100, Some(99), 0.5);
        rect(&mut s, 1, 0.0, 0.0, 20.0, 20.0, RED);
        rect(&mut s, 2, 10.0, 10.0, 20.0, 20.0, BLUE);
        place(&mut s, 1, Some(100), 0);
        place(&mut s, 2, Some(100), 1);
        let w = grouped(&s);
        assert_eq!((w.rects[0].color[3], w.rects[1].color[3]), (1.0, 1.0));
        let items: Vec<_> = w.order.as_ref().unwrap().iter().map(|o| o.item).collect();
        assert_eq!(items[0], fresco_compute::Node::Push(0.25f32.to_bits()));
        assert_eq!(items[3], fresco_compute::Node::Pop);
        // In the overlap only blue shows, at a quarter: as blue alone at 0.25.
        let px = draw(&w);
        let mut b = WindowSceneState::new();
        rect(&mut b, 2, 10.0, 10.0, 20.0, 20.0, [0.0, 0.0, 1.0, 0.25]);
        let want = draw(&grouped(&b));
        assert_eq!(px[(15 * W + 15) as usize], want[(15 * W + 15) as usize]);
        // ISOLATE_DEPTH isolated groups nest; the next multiplies.
        let mut s = WindowSceneState::new();
        let n = fresco_compute::ISOLATE_DEPTH + 1;
        for k in 0..n {
            iso(&mut s, 100 + k, k.checked_sub(1).map(|p| 100 + p), 0.5);
        }
        rect(&mut s, 1, 0.0, 0.0, 8.0, 8.0, RED);
        place(&mut s, 1, Some(100 + n - 1), 0);
        let w = grouped(&s);
        let pushes = w.order.as_ref().unwrap().iter().filter(|o| matches!(o.item, fresco_compute::Node::Push(_))).count();
        assert_eq!(pushes as u32, fresco_compute::ISOLATE_DEPTH);
        assert_eq!(w.rects[0].color[3], 0.5);
    }

    /// A ScrollView (§5): viewport group 200 (SCROLL, clip y 8..56) holding
    /// its background 300 and content group 201 with striped rows, plus a
    /// floating button 400 drawn after it.
    fn scroll_view(s: &mut WindowSceneState, offset: f32) {
        s.set_group(200, GroupParams { parent: None, order: 0, transform: ID, clip: Some([4.0, 8.0, 60.0, 56.0]), opacity: 1.0, flags: fresco_protocol::group_flags::SCROLL }, 1).unwrap();
        rect(s, 300, 4.0, 8.0, 56.0, 48.0, [0.9, 0.9, 0.9, 1.0]);
        place(s, 300, Some(200), 0);
        group(s, 201, Some(200), 1, [1.0, 0.0, 0.0, 1.0, 0.0, offset], None);
        for i in 0..40u32 {
            let c = [(i % 5) as f32 / 5.0, 0.3, 1.0 - (i % 3) as f32 / 3.0, 1.0];
            rect(s, i + 1, 6.0 + (i % 4) as f32 * 3.5, i as f32 * 5.5, 30.0 + (i % 7) as f32, 4.0, c);
            place(s, i + 1, Some(201), i);
        }
        rect(s, 400, 44.0, 40.0, 10.0, 6.0, [0.1, 0.7, 0.2, 0.8]);
        place(s, 400, None, 1);
    }

    #[test]
    fn a_scroll_view_reports_its_viewport() {
        let mut s = WindowSceneState::new();
        scroll_view(&mut s, 8.25);
        let w = grouped(&s);
        assert_eq!(w.scrolls.len(), 1);
        let v = &w.scrolls[0];
        assert_eq!((v.group, v.area, v.offset), (200, [4, 8, 60, 56], [0.0, 8.25]));
        assert_eq!(v.over, vec![[44, 40, 54, 46]], "the floating button");
        // Scrolled: same hash, new offset. A row changed: new hash.
        scroll_view(&mut s, -20.25);
        let w2 = grouped(&s);
        assert_eq!((w2.scrolls[0].hash, w2.scrolls[0].offset), (v.hash, [0.0, -20.25]));
        rect(&mut s, 7, 6.0, 1.0, 9.0, 4.0, RED);
        assert_ne!(grouped(&s).scrolls[0].hash, v.hash);
        // Not opaque: no viewport.
        rect(&mut s, 300, 4.0, 8.0, 56.0, 48.0, [0.9, 0.9, 0.9, 0.5]);
        assert!(grouped(&s).scrolls.is_empty());
    }

    /// The renderer's path (fresco_renderer::raster) with the reference
    /// rasteriser: shift, then draw the dirty tiles. Equal to full draws.
    #[test]
    fn scrolling_by_shifting_equals_full_draws() {
        use fresco_compute::damage;
        let mut s = WindowSceneState::new();
        let mut off = 3.5f32;
        scroll_view(&mut s, off);
        let w0 = grouped(&s);
        let st = SceneState::default();
        let f0 = st.pack(&w0, W, W);
        let mut px = reference::render(&f0);
        let mut held = damage::tile_signatures(&f0);
        let mut prev = w0.scrolls.clone();
        let mut shifted = 0;
        for d in [-5.0f32, -11.0, 7.0, -30.0, -0.5, -4.0, 60.0] {
            off += d;
            scroll_view(&mut s, off);
            let w = grouped(&s);
            let f = st.pack(&w, W, W);
            let sig = damage::tile_signatures(&f);
            let sh: Vec<damage::Shift> = w.scrolls.iter().filter_map(|n| {
                let p = prev.iter().find(|p| p.group == n.group && p.area == n.area && p.hash == n.hash)?;
                let dy = n.offset[1] - p.offset[1];
                (dy.fract() == 0.0 && dy != 0.0 && dy.abs() < 48.0).then(|| damage::Shift {
                    area: n.area, d: [0, dy as i32], over: n.over.clone(), over_before: p.over.clone(),
                })
            }).collect();
            shifted += sh.len();
            let out = damage::shift(&mut px, W, W, &sig, &mut held, &sh);
            let full = reference::render(&f);
            for r in &out.pixels {
                for y in r[1]..r[3] {
                    for x in r[0]..r[2] {
                        px[(y * W + x) as usize] = full[(y * W + x) as usize];
                    }
                }
            }
            let tx = W.div_ceil(fresco_compute::TILE);
            for (i, dirty) in damage::dirty(&sig, Some(&held)).into_iter().enumerate() {
                if dirty {
                    let (x0, y0) = ((i as u32 % tx) * 16, (i as u32 / tx) * 16);
                    for y in y0..(y0 + 16).min(W) {
                        for x in x0..(x0 + 16).min(W) {
                            px[(y * W + x) as usize] = full[(y * W + x) as usize];
                        }
                    }
                }
            }
            assert!(px == full, "scrolled by {d}: differs from a full draw");
            held = sig;
            prev = w.scrolls.clone();
        }
        assert_eq!(shifted, 5, "every whole-pixel scroll smaller than the viewport shifted");
    }

    /// A grid scrolls both ways at once (officina.md §10.2): the content
    /// group's translation changes in x and y, [`shifts`] gives one
    /// diagonal shift, and shifting then drawing what is left equals a
    /// full draw, including across the floating button.
    #[test]
    fn diagonal_scrolls_shift_and_equal_full_draws() {
        use fresco_compute::damage;
        let build = |s: &mut WindowSceneState, o: [f32; 2]| {
            s.set_group(200, GroupParams { parent: None, order: 0, transform: ID, clip: Some([4.0, 8.0, 60.0, 56.0]), opacity: 1.0, flags: fresco_protocol::group_flags::SCROLL }, 1).unwrap();
            rect(s, 300, 4.0, 8.0, 56.0, 48.0, [0.9, 0.9, 0.9, 1.0]);
            place(s, 300, Some(200), 0);
            group(s, 201, Some(200), 1, [1.0, 0.0, 0.0, 1.0, o[0], o[1]], None);
            // A grid of cells, wider and taller than the viewport.
            for i in 0..120u32 {
                let (r, c) = (i / 12, i % 12);
                let col = [(c % 5) as f32 / 5.0, (r % 3) as f32 / 3.0, 1.0 - (i % 7) as f32 / 7.0, 1.0];
                rect(s, i + 1, c as f32 * 11.0, r as f32 * 9.0, 10.0, 8.0, col);
                place(s, i + 1, Some(201), i);
            }
            rect(s, 400, 44.0, 40.0, 10.0, 6.0, [0.1, 0.7, 0.2, 0.8]);
            place(s, 400, None, 1);
        };
        let mut s = WindowSceneState::new();
        let mut off = [2.0f32, 3.0];
        build(&mut s, off);
        let st = SceneState::default();
        let w0 = grouped(&s);
        let f0 = st.pack(&w0, W, W);
        let mut px = reference::render(&f0);
        let mut held = damage::tile_signatures(&f0);
        let mut prev = keyed_scrolls(&st, &w0.scrolls);
        let mut diagonal = 0;
        for d in [[-5.0f32, -7.0], [9.0, 0.0], [0.0, -13.0], [-3.0, 11.0], [-0.5, -2.0], [-60.0, 4.0], [17.0, 17.0]] {
            off = [off[0] + d[0], off[1] + d[1]];
            build(&mut s, off);
            let w = grouped(&s);
            let f = st.pack(&w, W, W);
            let sig = damage::tile_signatures(&f);
            let now = keyed_scrolls(&st, &w.scrolls);
            let sh = shifts(&prev, &now);
            let whole = d.iter().all(|v| v.fract() == 0.0) && d[0].abs() < 56.0 && d[1].abs() < 48.0;
            assert_eq!(sh.len(), whole as usize, "{d:?}");
            if let Some(x) = sh.first() {
                assert_eq!(x.d, [d[0] as i32, d[1] as i32]);
                diagonal += (x.d[0] != 0 && x.d[1] != 0) as usize;
            }
            let out = damage::shift(&mut px, W, W, &sig, &mut held, &sh);
            let full = reference::render(&f);
            for r in &out.pixels {
                for y in r[1]..r[3] {
                    for x in r[0]..r[2] {
                        px[(y * W + x) as usize] = full[(y * W + x) as usize];
                    }
                }
            }
            let tx = W.div_ceil(fresco_compute::TILE);
            for (i, dirty) in damage::dirty(&sig, Some(&held)).into_iter().enumerate() {
                if dirty {
                    let (x0, y0) = ((i as u32 % tx) * 16, (i as u32 / tx) * 16);
                    for y in y0..(y0 + 16).min(W) {
                        for x in x0..(x0 + 16).min(W) {
                            px[(y * W + x) as usize] = full[(y * W + x) as usize];
                        }
                    }
                }
            }
            assert!(px == full, "scrolled by {d:?}: differs from a full draw");
            held = sig;
            prev = now;
        }
        assert_eq!(diagonal, 3);
    }

    /// Pergola's ScrollView (c062808): the SCROLL group translated to the
    /// view's origin, clip in parent space; backdrop `id | 1 << 31` at
    /// local (0, 0, w, h), order 0; content `id | 1 << 30`, order 1, its
    /// translation the offset, a uniform scale while a pinch runs.
    #[test]
    fn pergolas_scroll_view_is_a_viewport() {
        let (id, ox, oy, vw, vh) = (7u32, 6.0f32, 10.0f32, 50.0f32, 40.0f32);
        let (bg, content) = (id | 1 << 31, id | 1 << 30);
        let build = |s: &mut WindowSceneState, off: f32, scale: f32| {
            s.set_group(id, GroupParams {
                parent: None, order: 0, transform: [1.0, 0.0, 0.0, 1.0, ox, oy],
                clip: Some([ox, oy, ox + vw, oy + vh]), opacity: 1.0, flags: fresco_protocol::group_flags::SCROLL,
            }, 1).unwrap();
            rect(s, bg, 0.0, 0.0, vw, vh, [1.0, 1.0, 1.0, 1.0]);
            place(s, bg, Some(id), 0);
            group(s, content, Some(id), 1, [scale, 0.0, 0.0, scale, 0.0, off], None);
            for i in 0..20u32 {
                rect(s, 100 + i, 2.0, i as f32 * 6.0, 30.0, 4.0, if i % 2 == 0 { RED } else { BLUE });
                place(s, 100 + i, Some(content), i);
            }
        };
        let mut s = WindowSceneState::new();
        build(&mut s, -12.0, 1.0);
        let a = grouped(&s);
        assert_eq!(a.scrolls.len(), 1, "recognised");
        assert_eq!((a.scrolls[0].group, a.scrolls[0].area, a.scrolls[0].offset), (id, [6, 10, 56, 50], [6.0, -2.0]));
        build(&mut s, -19.0, 1.0);
        let b = grouped(&s);
        assert_eq!((b.scrolls[0].hash, b.scrolls[0].offset[1] - a.scrolls[0].offset[1]), (a.scrolls[0].hash, -7.0));
        // Pinched: another hash (draw in full), steady while it scrolls.
        build(&mut s, -19.0, 1.25);
        let c = grouped(&s);
        build(&mut s, -26.0, 1.25);
        let d = grouped(&s);
        assert_ne!(c.scrolls[0].hash, a.scrolls[0].hash);
        assert_eq!(c.scrolls[0].hash, d.scrolls[0].hash);
    }

    #[test]
    fn texture_xf_packs_with_group_transform_clip_and_opacity() {
        let mut st = SceneState::default();
        // 2×2 RGBA8 white texture on slot 9.
        st.slots.insert(9, fresco_compute::Texture {
            width: 2,
            height: 2,
            format: fresco_compute::TexFormat::Rgba8Srgb,
            data: vec![255u8; 2 * 2 * 4],
        });
        st.gens.insert(9, 1);

        // Non-isolated group with scale 2, translation (10, 8), clip [12, 10, 28, 24), opacity 0.5.
        let mut s = WindowSceneState::new();
        s.set_group(1, GroupParams {
            parent: None,
            order: 0,
            transform: [2.0, 0.0, 0.0, 2.0, 10.0, 8.0],
            clip: Some([12.0, 10.0, 28.0, 24.0]),
            opacity: 0.5,
            flags: 0,
        }, 1).unwrap();
        let xf = TextureXfParams {
            slot_id: 9,
            transform: [1.0, 0.0, 0.0, 1.0, 2.0, 3.0],
            w: 10.0,
            h: 8.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.5,
            clip: Some([1.0, 2.0, 12.0, 10.0]),
        };
        s.texture_xf_nodes.insert(2, xf);
        s.node_writers.insert(2, 1);
        place(&mut s, 2, Some(1), 0);

        let w = grouped(&s);
        assert_eq!(w.texture_xfs.len(), 1);
        let packed_xf = w.texture_xfs[0];
        // Transformed quad: e = 10 + 2*2 = 14, f = 8 + 2*3 = 14, w = 20, h = 16.
        assert_eq!(packed_xf.transform, [1.0, 0.0, 0.0, 1.0, 14.0, 14.0]);
        assert_eq!((packed_xf.w, packed_xf.h), (20.0, 16.0));
        // Non-isolated group opacity multiplies node opacity: 0.5 * 0.5 = 0.25.
        assert!((packed_xf.opacity - 0.25).abs() < 1e-6);
        // Node clip [1, 2, 12, 10] mapped by group -> [12, 12, 34, 28], met with group clip [12, 10, 28, 24] -> [12, 12, 28, 24].
        assert_eq!(packed_xf.clip, Some([12.0, 12.0, 28.0, 24.0]));
        assert_eq!(item_box(&w, fresco_compute::Node::TextureXf(0)), Some([14.0, 14.0, 28.0, 24.0]));

        // Rendered pixels match a rect at [14, 14, 28, 24) with white alpha 0.25.
        let frame = st.pack(&w, W, W);
        let got = fresco_compute::reference::render(&frame);
        let mut s_ref = WindowSceneState::new();
        rect(&mut s_ref, 10, 14.0, 14.0, 14.0, 10.0, [1.0, 1.0, 1.0, 0.25]);
        let want = fresco_compute::reference::render(&st.pack(&flat(&s_ref), W, W));
        assert_eq!(got, want);

        // Re-uploading the slot changes window_key.
        let k0 = st.window_key(&w);
        st.gens.insert(9, 2);
        assert_ne!(st.window_key(&w), k0);
    }

    #[test]
    fn texture_persp_packs_with_group_transform_clip_and_opacity() {
        let mut st = SceneState::default();
        st.slots.insert(9, fresco_compute::Texture {
            width: 2,
            height: 2,
            format: fresco_compute::TexFormat::Rgba8Srgb,
            data: vec![255u8; 2 * 2 * 4],
        });
        st.gens.insert(9, 1);

        // 1. Pure-affine homography inside scale-2 + translate (10, 8) group with clip & opacity 0.5.
        let mut s = WindowSceneState::new();
        s.set_group(1, GroupParams {
            parent: None,
            order: 0,
            transform: [2.0, 0.0, 0.0, 2.0, 10.0, 8.0],
            clip: Some([12.0, 10.0, 28.0, 24.0]),
            opacity: 0.5,
            flags: 0,
        }, 1).unwrap();
        let persp = TexturePerspParams {
            slot_id: 9,
            homography: [
                10.0, 0.0, 2.0,
                0.0, 8.0, 3.0,
                0.0, 0.0, 1.0,
            ],
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 0.5,
            clip: Some([1.0, 2.0, 12.0, 10.0]),
        };
        s.texture_persp_nodes.insert(2, persp);
        s.node_writers.insert(2, 1);
        place(&mut s, 2, Some(1), 0);

        let w = grouped(&s);
        assert_eq!(w.texture_persps.len(), 1);
        let packed = w.texture_persps[0];
        assert_eq!(packed.homography, [20.0, 0.0, 14.0, 0.0, 16.0, 14.0, 0.0, 0.0, 1.0]);
        assert!((packed.opacity - 0.25).abs() < 1e-6);
        assert_eq!(packed.clip, Some([12.0, 12.0, 28.0, 24.0]));
        assert_eq!(item_box(&w, fresco_compute::Node::TexturePersp(0)), Some([13.0, 13.0, 28.0, 24.0]));

        // Rendered pixels match a rect at [14, 14, 28, 24) with white alpha 0.25.
        let frame = st.pack(&w, W, W);
        let got = fresco_compute::reference::render(&frame);
        let mut s_ref = WindowSceneState::new();
        rect(&mut s_ref, 10, 14.0, 14.0, 14.0, 10.0, [1.0, 1.0, 1.0, 0.25]);
        let want = fresco_compute::reference::render(&st.pack(&flat(&s_ref), W, W));
        assert_eq!(got, want);

        // Re-uploading the slot changes window_key.
        let k0 = st.window_key(&w);
        st.gens.insert(9, 2);
        assert_ne!(st.window_key(&w), k0);

        // 2. Non-trivial projective homography (h6=0.2, h7=0.1, h8=1.0) under G=(s=2, tx=10, ty=8):
        // row 2 is invariant and every projected corner maps exactly to (2*x + 10, 2*y + 8).
        let h_in = [10.0f32, 1.0, 2.0, 0.5, 8.0, 3.0, 0.2, 0.1, 1.0];
        let mut s2 = WindowSceneState::new();
        s2.set_group(1, GroupParams {
            parent: None,
            order: 0,
            transform: [2.0, 0.0, 0.0, 2.0, 10.0, 8.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        }, 1).unwrap();
        s2.texture_persp_nodes.insert(2, TexturePerspParams {
            slot_id: 9,
            homography: h_in,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        });
        s2.node_writers.insert(2, 1);
        place(&mut s2, 2, Some(1), 0);
        let w2 = grouped(&s2);
        let hw = w2.texture_persps[0].homography;
        assert_eq!(&hw[6..9], &h_in[6..9]);
        for (qx, qy) in [(0.0f64, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let w0 = f64::from(h_in[6]) * qx + f64::from(h_in[7]) * qy + f64::from(h_in[8]);
            let x0 = (f64::from(h_in[0]) * qx + f64::from(h_in[1]) * qy + f64::from(h_in[2])) / w0;
            let y0 = (f64::from(h_in[3]) * qx + f64::from(h_in[4]) * qy + f64::from(h_in[5])) / w0;
            let w1 = f64::from(hw[6]) * qx + f64::from(hw[7]) * qy + f64::from(hw[8]);
            let x1 = (f64::from(hw[0]) * qx + f64::from(hw[1]) * qy + f64::from(hw[2])) / w1;
            let y1 = (f64::from(hw[3]) * qx + f64::from(hw[4]) * qy + f64::from(hw[5])) / w1;
            assert!((x1 - (2.0 * x0 + 10.0)).abs() < 1e-5, "corner x mismatch: {x1} vs {}", 2.0 * x0 + 10.0);
            assert!((y1 - (2.0 * y0 + 8.0)).abs() < 1e-5, "corner y mismatch: {y1} vs {}", 2.0 * y0 + 8.0);
        }
    }

    #[test]
    fn coalesced_slot_lifecycle_scene_state_apply() {
        use std::sync::{Arc, Mutex};
        use aqueduct::{Message, MessageKind};
        use fresco_protocol::{
            control, encode, SlotClearPayload, SlotKind, SlotSetPayload, SlotUpdateRegionPayload,
            TextureDesc, TextureFormat, WindowCreatePayload, WindowDestroyPayload, WindowHints,
            CLASS_DISPLAY,
        };
        use fresco_scene_server::{
            cas::store::CasStore,
            command::envelope_frontend::EnvelopeFrontend,
            scene::{graph::SceneGraph, slots::SlotTable},
            window::Compositor,
        };

        let cas = Arc::new(Mutex::new(CasStore::new()));
        let comp = Arc::new(Mutex::new(Compositor::new_with_window0(
            Arc::new(Mutex::new(SceneGraph::new())),
            Arc::new(Mutex::new(SlotTable::new())),
        )));
        let mut fe = EnvelopeFrontend::new(cas.clone(), comp);
        let mut st = SceneState::default();
        let req = |op: u16, flags: u16, payload: Vec<u8>| Message {
            opcode_class: CLASS_DISPLAY, op, flags, kind: MessageKind::Request, payload,
        };
        let desc = TextureDesc { width: 4, height: 4, format: TextureFormat::Rgba8UnormSrgb };

        // 1. SET + UPDATE_REGION + CLEAR before take_pending_uploads -> !has_texture(s).
        let px_a = vec![0xA0u8; 4 * 4 * 4];
        let h_a = cas.lock().unwrap().store(&px_a);
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 10, hash: h_a, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        fe.dispatch(&req(control::OP_SLOT_UPDATE_REGION, 0, encode(&SlotUpdateRegionPayload {
            slot_id: 10, dst_x: 0, dst_y: 0, width: 2, height: 2, bytes: vec![0xFFu8; 2 * 2 * 4],
        }).unwrap()), 1).unwrap();
        fe.dispatch(&req(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id: 10 }).unwrap()), 1).unwrap();
        let (u, c) = fe.take_pending_uploads();
        assert!(u.is_empty());
        st.apply(u, c);
        assert!(!st.has_texture(10), "coalesced SET+UPDATE_REGION+CLEAR must leave slot absent");

        // Repeat 28 x 4 MiB (= 112 MiB > 96 MiB budget) SET+CLEAR -> zero leaked slots in SceneState.
        let big_desc = TextureDesc { width: 1024, height: 1024, format: TextureFormat::Rgba8UnormSrgb };
        let mut big = vec![0u8; 1024 * 1024 * 4];
        for i in 0..28u32 {
            big[0] = i as u8;
            let h = cas.lock().unwrap().store(&big);
            let slot_id = 300 + i;
            fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
                slot_id, hash: h, kind: SlotKind::Texture(big_desc),
            }).unwrap()), 1).unwrap();
            fe.dispatch(&req(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id }).unwrap()), 1).unwrap();
            let (u, c) = fe.take_pending_uploads();
            st.apply(u, c);
            assert!(!st.has_texture(slot_id), "iteration {i}: 4 MiB slot leaked into SceneState");
        }
        assert!(st.slots.is_empty(), "SceneState must hold zero leaked slots");

        // 2. CLEAR + SET before take_pending_uploads -> has_texture(s) with replacement bytes.
        let px_old = vec![0x11u8; 4 * 4 * 4];
        let px_new = vec![0xEEu8; 4 * 4 * 4];
        let h_old = cas.lock().unwrap().store(&px_old);
        let h_new = cas.lock().unwrap().store(&px_new);
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 20, hash: h_old, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        let (u, c) = fe.take_pending_uploads();
        st.apply(u, c);
        assert_eq!(st.texture(20).unwrap().data, px_old);

        fe.dispatch(&req(control::OP_SLOT_CLEAR, 0, encode(&SlotClearPayload { slot_id: 20 }).unwrap()), 1).unwrap();
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 20, hash: h_new, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        let (u, c) = fe.take_pending_uploads();
        st.apply(u, c);
        assert!(st.has_texture(20));
        assert_eq!(st.texture(20).unwrap().data, px_new);

        // 3. SET(blob1) + UPDATE_REGION + SET(blob2) -> only blob2 applied.
        let px1 = vec![0x22u8; 4 * 4 * 4];
        let px2 = vec![0x77u8; 4 * 4 * 4];
        let h1 = cas.lock().unwrap().store(&px1);
        let h2 = cas.lock().unwrap().store(&px2);
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 30, hash: h1, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        fe.dispatch(&req(control::OP_SLOT_UPDATE_REGION, 0, encode(&SlotUpdateRegionPayload {
            slot_id: 30, dst_x: 0, dst_y: 0, width: 2, height: 2, bytes: vec![0x99u8; 2 * 2 * 4],
        }).unwrap()), 1).unwrap();
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 30, hash: h2, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        let (u, c) = fe.take_pending_uploads();
        assert_eq!(u.len(), 1);
        st.apply(u, c);
        assert!(st.has_texture(30));
        assert_eq!(st.texture(30).unwrap().data, px2);

        // 4. SET + disconnect (`forget_client_writes`) and SET + WINDOW_DESTROY before drain -> zero leak.
        fe.dispatch(&req(control::OP_SLOT_SET, 0, encode(&SlotSetPayload {
            slot_id: 40, hash: h1, kind: SlotKind::Texture(desc),
        }).unwrap()), 1).unwrap();
        fe.forget_client_writes(1);
        let (u, c) = fe.take_pending_uploads();
        st.apply(u, c);
        assert!(!st.has_texture(20));
        assert!(!st.has_texture(30));
        assert!(!st.has_texture(40), "disconnected client's pending SET must not leak into SceneState");

        let out = fe.dispatch(&req(control::OP_WINDOW_CREATE, 0, encode(&WindowCreatePayload {
            width: 64, height: 64, title: String::new(),
            hints: WindowHints::default(), parent_window_id: 0,
        }).unwrap()), 2).unwrap();
        let win_id: u32 = fresco_protocol::decode(&out[0].payload).unwrap();
        fe.dispatch(&req(control::OP_SLOT_SET, win_id as u16, encode(&SlotSetPayload {
            slot_id: 41, hash: h2, kind: SlotKind::Texture(desc),
        }).unwrap()), 2).unwrap();
        fe.dispatch(&req(control::OP_WINDOW_DESTROY, 0, encode(&WindowDestroyPayload { window_id: win_id }).unwrap()), 2).unwrap();
        let (u, c) = fe.take_pending_uploads();
        st.apply(u, c);
        assert!(!st.has_texture(41), "destroyed window's pending SET must not leak into SceneState");
        assert!(st.slots.is_empty());
    }
}
