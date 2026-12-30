//! Portable f32 compute backend used by a worker without an admitted GPU.
//! Intersections use the Möller–Trumbore algorithm.
use super::{PhysicalCameraParams, Snapshot};
type V = [f32; 3];
pub const WIDTH: usize = 80;
pub const HEIGHT: usize = 60;
const SAMPLES: u32 = 64;
fn add(a: V, b: V) -> V {
    std::array::from_fn(|i| a[i] + b[i])
}
fn sub(a: V, b: V) -> V {
    std::array::from_fn(|i| a[i] - b[i])
}
fn mul(a: V, b: V) -> V {
    std::array::from_fn(|i| a[i] * b[i])
}
fn scale(a: V, k: f32) -> V {
    a.map(|x| x * k)
}
fn cross(a: V, b: V) -> V {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn dot(a: V, b: V) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn unit(v: V) -> V {
    scale(v, 1.0 / dot(v, v).sqrt())
}
pub(super) fn valid_camera(c: &PhysicalCameraParams) -> bool {
    dot(cross(c.horizontal, c.vertical), sub(c.lower_left, c.origin)).abs() > 1e-12
}

struct Triangle {
    a: V,
    e1: V,
    e2: V,
    n: V,
    r: V,
    /// Which placement it belongs to: the small-mesh surfaces in order, then
    /// the geometry placements.
    placement: u32,
    /// Texture coordinates at `a`, `a + e1` and `a + e2`; zero without any.
    uv: [[f32; 2]; 3],
    /// The mesh's normals at those corners, in world space; zeros for a
    /// mesh that gives none.
    normals: [V; 3],
}

/// How far along `e1` and `e2` of `tri` the point `p` on it lies, or
/// `None` for a triangle with no area.
fn within(tri: &Triangle, p: V) -> Option<(f32, f32)> {
    let v = sub(p, tri.a);
    let (d00, d01, d11) = (dot(tri.e1, tri.e1), dot(tri.e1, tri.e2), dot(tri.e2, tri.e2));
    let (d20, d21) = (dot(v, tri.e1), dot(v, tri.e2));
    let denom = d00 * d11 - d01 * d01;
    if denom.abs() < 1e-30 {
        return None;
    }
    Some(((d11 * d20 - d01 * d21) / denom, (d00 * d21 - d01 * d20) / denom))
}

/// The normal a surface is lit by at `p` on `tri`, given the triangle's
/// own normal `facing` already turned to the eye: the mesh's normals
/// blended between the corners and brought to length one, turned to the
/// side `facing` is on; `facing` itself where the mesh gives none. This
/// is the rule a renderer's fragment stage follows.
fn lit_normal(tri: &Triangle, p: V, facing: V) -> V {
    let Some((b1, b2)) = within(tri, p) else { return facing };
    let [n0, n1, n2] = tri.normals;
    let n = add(n0, add(scale(sub(n1, n0), b1), scale(sub(n2, n0), b2)));
    // Normals of length one blend to something between a half and one
    // wherever they mean a direction; anything else, and anything not
    // finite, is no normal.
    let long = dot(n, n).sqrt();
    if !(long > 0.5 && long < 2.0) {
        return facing;
    }
    let n = scale(n, 1. / long);
    if dot(n, facing) < 0. { scale(n, -1.) } else { n }
}

/// The lengths between which a moved normal is still a direction; outside
/// them, and where it is not finite, the vertex has no normal.
pub const MOVED_NORMAL: (f32, f32) = (1e-18, 1e18);

/// A mesh normal moved by three rows as a normal is: by the cofactors of
/// the rows' turning and scaling part, so that it stays square to the
/// surface under any scaling. Not brought to length one.
pub fn moved_normal(rows: &[[f32; 4]; 3], n: V) -> V {
    let column = |k: usize| [rows[0][k], rows[1][k], rows[2][k]];
    let (c0, c1, c2) = (column(0), column(1), column(2));
    add(scale(cross(c1, c2), n[0]), add(scale(cross(c2, c0), n[1]), scale(cross(c0, c1), n[2])))
}

/// The reflectance of `tri` at the point `p` on it: its own, times its
/// placement's texture there if it has one.
fn reflectance(snapshot: &Snapshot, tri: &Triangle, p: V) -> V {
    base_at(snapshot, tri, p).0
}

/// The placement `tri` is of, if it is a geometry's.
fn placed<'a>(snapshot: &'a Snapshot, tri: &Triangle) -> Option<&'a crate::GeometrySurface> {
    (tri.placement as usize).checked_sub(snapshot.surfaces.len()).and_then(|i| snapshot.geometry.get(i))
}

/// The texture coordinates of `tri` at the point `p` of its plane (zero
/// for a triangle with no area).
fn coordinates(tri: &Triangle, p: V) -> [f32; 2] {
    let Some((b1, b2)) = within(tri, p) else { return [0.; 2] };
    let [uv0, uv1, uv2] = tri.uv;
    [
        uv0[0] + b1 * (uv1[0] - uv0[0]) + b2 * (uv2[0] - uv0[0]),
        uv0[1] + b1 * (uv1[1] - uv0[1]) + b2 * (uv2[1] - uv0[1]),
    ]
}

/// The reflectance of `tri` at `p`, and the texture coordinates there
/// (zero for a triangle with none).
fn base_at(snapshot: &Snapshot, tri: &Triangle, p: V) -> (V, [f32; 2]) {
    if within(tri, p).is_none() {
        return (tri.r, [0.; 2]);
    }
    let uv = coordinates(tri, p);
    match placed(snapshot, tri).and_then(|placed| placed.texture.as_ref()) {
        Some(texture) => (mul(tri.r, texture.sample(uv)), uv),
        None => (tri.r, uv),
    }
}

/// What a triangle's directions of growing u and growing v must be for a
/// normal texture to be read there: the shorter (in metres for each unit
/// of the coordinate) no less than this part of the longer, and the sine
/// of the angle between them no less than this. A texture stretched a
/// hundred times further one way than the other, or sheared nearly to a
/// line, has no frame: a fragment stage finds the two directions from
/// differences a pixel apart, which carry no more than this.
pub const TEXTURE_FRAME: f32 = 1e-2;

/// The normal a finish's normal texture turns `n` to at `uv` on `tri`:
/// the texture's red along the triangle's own direction of growing u,
/// made square to `n`; its green along the direction square to both that
/// lies towards shrinking v (up the image); its blue along `n`. `n`
/// itself where the triangle's texture coordinates span no area, or are
/// so stretched or sheared that the two directions of growing u and v
/// are no pair ([`TEXTURE_FRAME`]), or the result is no direction. A fragment stage
/// finds the same two directions from how position and coordinates
/// change across the screen, and holds them to the same test.
fn mapped_normal(tri: &Triangle, n: V, finish: &crate::Finish, uv: [f32; 2], read: &Read<'_>) -> V {
    let Some(texture) = &finish.normal else { return n };
    let [uv0, uv1, uv2] = tri.uv;
    let (du1, dv1, du2, dv2) = (uv1[0] - uv0[0], uv1[1] - uv0[1], uv2[0] - uv0[0], uv2[1] - uv0[1]);
    let det = du1 * dv2 - du2 * dv1;
    // Towards growing u and growing v, a metre for each unit of them.
    let along = scale(sub(scale(tri.e1, dv2), scale(tri.e2, dv1)), 1. / det);
    let down = scale(sub(scale(tri.e2, du1), scale(tri.e1, du2)), 1. / det);
    // Each a direction of some length, and the two not along one line:
    // a texture stretched to a line across the triangle has no frame.
    let (la, ld) = (dot(along, along).sqrt(), dot(down, down).sqrt());
    let spanned = cross(along, down);
    let within = |long: f32| long > MOVED_NORMAL.0 && long < MOVED_NORMAL.1;
    if !(within(la)
        && within(ld)
        && la.min(ld) > TEXTURE_FRAME * la.max(ld)
        && dot(spanned, spanned).sqrt() > TEXTURE_FRAME * la * ld)
    {
        return n;
    }
    let t = sub(along, scale(n, dot(n, along)));
    let long = dot(t, t).sqrt();
    if !within(long) {
        return n;
    }
    let t = scale(t, 1. / long);
    let b = cross(n, t);
    let b = if dot(b, down) > 0. { scale(b, -1.) } else { b };
    let [x, y, z, _] = read.at(texture, true, uv);
    let (x, y, z) = ((x * 2. - 1.) * finish.normal_scale, (y * 2. - 1.) * finish.normal_scale, z * 2. - 1.);
    let turned = add(add(scale(t, x), scale(b, y)), scale(n, z));
    let long = dot(turned, turned).sqrt();
    if !(long > 1e-6 && long < 1e6) {
        return n;
    }
    scale(turned, 1. / long)
}

/// How a finish's textures are read at one pixel: at the level its
/// footprint asks for ([`crate::Levels::level`]), from levels made once
/// a frame for each texture and reading.
struct Read<'a> {
    levels: &'a std::cell::RefCell<std::collections::HashMap<(usize, bool), std::rc::Rc<crate::Levels>>>,
    /// How the texture coordinates change to the next pixel across the
    /// screen and to the next down it.
    across: [f32; 2],
    down: [f32; 2],
}

impl Read<'_> {
    fn at(&self, texture: &std::sync::Arc<crate::Texture>, plain: bool, uv: [f32; 2]) -> [f32; 4] {
        let key = (std::sync::Arc::as_ptr(texture) as usize, plain);
        let levels = self
            .levels
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| std::rc::Rc::new(texture.levels(plain)))
            .clone();
        levels.sample(uv, levels.level(self.across, self.down))
    }
}

/// What a placement with a finish sends to the eye along `-dir` from a
/// point with texture coordinates `uv`, lit by the normal `n`: the sun's
/// part by [`crate::shade::Matter::lit`] where `sun` says it arrives,
/// the environment's by [`crate::shade::Matter::under_sky`] dimmed by
/// the occlusion texture, and what the surface sends of itself. `base`
/// is the material's colour without its texture's: every texture of a
/// finish, that one too, is read through `read`.
#[allow(clippy::too_many_arguments)]
fn finished(
    tri: &Triangle,
    placed: &crate::GeometrySurface,
    finish: &crate::Finish,
    base: V,
    n: V,
    uv: [f32; 2],
    dir: V,
    env: V,
    sun: Option<&crate::SunParams>,
    lamps: &[(V, V)],
    read: &Read<'_>,
) -> V {
    let base = match &placed.texture {
        Some(texture) => {
            let [r, g, b, _] = read.at(texture, false, uv);
            mul(base, [r, g, b])
        }
        None => base,
    };
    let measures = finish.metallic_roughness.as_ref().map_or([1.; 4], |t| read.at(t, true, uv));
    let matter = crate::shade::Matter {
        base,
        metallic: finish.metallic * measures[2],
        roughness: finish.roughness * measures[1],
    };
    let n = mapped_normal(tri, n, finish, uv, read);
    let to_eye = scale(dir, -1.);
    let open = finish
        .occlusion
        .as_ref()
        .map_or(1., |t| 1. + finish.occlusion_strength * (read.at(t, true, uv)[0] - 1.));
    let mut colour = scale(mul(matter.under_sky(n, to_eye), env), open);
    if let Some(sun) = sun {
        colour = add(colour, mul(matter.lit(n, to_eye, sun.direction), sun.irradiance));
    }
    // Each light of the surface's cell: what arrives, and the way to it.
    for (arriving, to_light) in lamps {
        colour = add(colour, mul(matter.lit(n, to_eye, *to_light), *arriving));
    }
    let glow = finish.emissive_texture.as_ref().map_or(finish.emissive, |t| {
        let [r, g, b, _] = read.at(t, false, uv);
        mul(finish.emissive, [r, g, b])
    });
    add(colour, glow)
}

/// What a surface stage is given where a ray meets a placement it draws
/// (the `Surface` of `ludus-render/shaders/scene.frag`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceInputs {
    /// The material's colour times its texture's there.
    pub base: [f32; 3],
    /// The normal the surface is lit by, length one: the mesh's own,
    /// blended, on the eye's side of the triangle; the triangle's where
    /// the mesh gives none.
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    /// The light arriving: the environment's, and the sun's where it
    /// reaches, over pi.
    pub light: [f32; 3],
}
/// Möller–Trumbore distance along `d`, or `None` for a miss.
fn hit_distance(t: &Triangle, o: V, d: V) -> Option<f32> {
    let h = cross(d, t.e2);
    let det = dot(t.e1, h);
    if det.abs() < 1e-8 {
        return None;
    }
    let s = sub(o, t.a);
    let u = dot(s, h) / det;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross(s, t.e1);
    let v = dot(d, q) / det;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let distance = dot(t.e2, q) / det;
    (distance > 1e-4).then_some(distance)
}

/// The nearest hit is the smallest distance; equal distances resolve to the
/// lowest triangle index, so the answer does not depend on traversal order.
fn closer(candidate: (f32, usize), best: Option<(f32, usize)>) -> bool {
    best.is_none_or(|b| candidate.0 < b.0 || (candidate.0 == b.0 && candidate.1 < b.1))
}

#[cfg(test)]
fn nearest_linear(tris: &[Triangle], o: V, d: V) -> Option<(usize, f32)> {
    let mut best = None;
    for (i, t) in tris.iter().enumerate() {
        if let Some(distance) = hit_distance(t, o, d) {
            if closer((distance, i), best) {
                best = Some((distance, i));
            }
        }
    }
    best.map(|(distance, i)| (i, distance))
}

const LEAF: usize = 4;

struct BvhNode {
    lo: V,
    hi: V,
    /// Leaf: first index into `order` and a non-zero count. Interior: the
    /// right child's node index and a zero count; the left child follows.
    first: u32,
    count: u32,
}

/// Triangles with a bounding-volume hierarchy. A ray visits a number of
/// triangles that grows with the logarithm of the scene, and finds the same
/// hit as testing every triangle.
struct Accel {
    tris: Vec<Triangle>,
    order: Vec<u32>,
    nodes: Vec<BvhNode>,
}

impl Accel {
    fn new(tris: Vec<Triangle>) -> Self {
        let mut boxes = Vec::with_capacity(tris.len());
        for t in &tris {
            let (b, c) = (add(t.a, t.e1), add(t.a, t.e2));
            let lo: V = std::array::from_fn(|i| t.a[i].min(b[i]).min(c[i]));
            let hi: V = std::array::from_fn(|i| t.a[i].max(b[i]).max(c[i]));
            // Widen each box so rounding in the slab test can't reject a
            // ray whose triangle test accepts.
            let pad: V = std::array::from_fn(|i| 1e-4 + 1e-5 * lo[i].abs().max(hi[i].abs()));
            boxes.push((sub(lo, pad), add(hi, pad)));
        }
        let mut accel = Self {
            order: (0..tris.len() as u32).collect(),
            nodes: Vec::with_capacity(tris.len().max(1) * 2),
            tris,
        };
        if !accel.tris.is_empty() {
            accel.build(&boxes, 0, accel.order.len());
        }
        accel
    }

    fn build(&mut self, boxes: &[(V, V)], start: usize, end: usize) -> usize {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for &t in &self.order[start..end] {
            let (l, h) = boxes[t as usize];
            lo = std::array::from_fn(|i| lo[i].min(l[i]));
            hi = std::array::from_fn(|i| hi[i].max(h[i]));
        }
        let index = self.nodes.len();
        self.nodes.push(BvhNode { lo, hi, first: start as u32, count: (end - start) as u32 });
        if end - start <= LEAF {
            return index;
        }
        let extent = sub(hi, lo);
        let axis = if extent[0] >= extent[1] && extent[0] >= extent[2] {
            0
        } else if extent[1] >= extent[2] {
            1
        } else {
            2
        };
        let centre = |t: u32| boxes[t as usize].0[axis] + boxes[t as usize].1[axis];
        let mid = (start + end) / 2;
        self.order[start..end]
            .select_nth_unstable_by(mid - start, |&a, &b| centre(a).total_cmp(&centre(b)).then(a.cmp(&b)));
        self.build(boxes, start, mid);
        let right = self.build(boxes, mid, end);
        self.nodes[index].first = right as u32;
        self.nodes[index].count = 0;
        index
    }

    #[cfg(test)]
    fn nearest(&self, o: V, d: V) -> Option<(&Triangle, f32)> {
        self.nearest_where(o, d, &|_, _| true)
    }

    /// Every hit of the ray nearer than `within`, in no order: the
    /// triangle's place among the triangles, the triangle, the distance.
    fn each(&self, o: V, d: V, within: f32, visit: &mut dyn FnMut(usize, &Triangle, f32)) {
        if self.nodes.is_empty() {
            return;
        }
        let inv: V = d.map(|x| 1.0 / x);
        let mut stack = [0u32; 64];
        let mut top = 1;
        while top > 0 {
            top -= 1;
            let node = &self.nodes[stack[top] as usize];
            let (mut near, mut far) = (0.0f32, within);
            for i in 0..3 {
                let (a, b) = ((node.lo[i] - o[i]) * inv[i], (node.hi[i] - o[i]) * inv[i]);
                near = near.max(a.min(b));
                far = far.min(a.max(b));
            }
            if near > far {
                continue;
            }
            if node.count == 0 {
                let here = stack[top];
                if top + 2 > stack.len() {
                    return;
                }
                stack[top] = node.first;
                stack[top + 1] = here + 1;
                top += 2;
                continue;
            }
            let (first, count) = (node.first as usize, node.count as usize);
            for &t in &self.order[first..first + count] {
                let t = t as usize;
                if let Some(distance) = hit_distance(&self.tris[t], o, d) {
                    if distance < within {
                        visit(t, &self.tris[t], distance);
                    }
                }
            }
        }
    }

    /// The nearest hit among those `accept` lets stand.
    fn nearest_where(&self, o: V, d: V, accept: &dyn Fn(&Triangle, f32) -> bool) -> Option<(&Triangle, f32)> {
        if self.nodes.is_empty() {
            return None;
        }
        let inv: V = d.map(|x| 1.0 / x);
        let mut best: Option<(f32, usize)> = None;
        // Depth is at most log2(triangles) + 1; 64 covers any u32 count.
        let mut stack = [0u32; 64];
        let mut top = 1;
        while top > 0 {
            top -= 1;
            let node = &self.nodes[stack[top] as usize];
            let (mut near, mut far) = (0.0f32, best.map_or(f32::INFINITY, |b| b.0));
            for i in 0..3 {
                let (a, b) = ((node.lo[i] - o[i]) * inv[i], (node.hi[i] - o[i]) * inv[i]);
                // A ray parallel to a slab gives 0 * inf = NaN when its
                // origin lies on the slab's face; min/max then keep the
                // other operand, which leaves the interval unchanged.
                near = near.max(a.min(b));
                far = far.min(a.max(b));
            }
            if near > far {
                continue;
            }
            if node.count == 0 {
                let here = stack[top];
                if top + 2 > stack.len() {
                    return None;
                }
                stack[top] = node.first;
                stack[top + 1] = here + 1;
                top += 2;
                continue;
            }
            let (first, count) = (node.first as usize, node.count as usize);
            for &t in &self.order[first..first + count] {
                let t = t as usize;
                if let Some(distance) = hit_distance(&self.tris[t], o, d) {
                    if closer((distance, t), best) && accept(&self.tris[t], distance) {
                        best = Some((distance, t));
                    }
                }
            }
        }
        best.map(|(distance, t)| (&self.tris[t], distance))
    }
}

/// How a triangle's placement reads its alpha.
fn alpha_of(snapshot: &Snapshot, tri: &Triangle) -> crate::Alpha {
    placed(snapshot, tri).and_then(|placed| placed.finish.as_ref()).map_or(crate::Alpha::Opaque, |finish| finish.alpha)
}

/// How much of a finish's surface is there at `p` on `tri`, by the image
/// alone: the finish's alpha times its base colour texture's.
fn opacity(snapshot: &Snapshot, tri: &Triangle, p: V) -> f32 {
    let Some(placed) = placed(snapshot, tri) else { return 1. };
    let Some(finish) = &placed.finish else { return 1. };
    match &placed.texture {
        Some(texture) => finish.opacity * texture.sample_plain(coordinates(tri, p))[3],
        None => finish.opacity,
    }
}

/// The scene's triangles that can be someone's nearest surface and cast
/// a shadow (`solid`: all but the blended ones, a cut-out one where it
/// is there), and the blended ones.
struct Seen<'a> {
    snapshot: &'a Snapshot,
    solid: Accel,
    sheer: Accel,
}

impl<'a> Seen<'a> {
    fn new(snapshot: &'a Snapshot) -> Result<Self, &'static str> {
        let (sheer, solid): (Vec<_>, Vec<_>) =
            triangles(snapshot)?.into_iter().partition(|tri| alpha_of(snapshot, tri) == crate::Alpha::Blended);
        Ok(Self { snapshot, solid: Accel::new(solid), sheer: Accel::new(sheer) })
    }

    fn nearest(&self, o: V, d: V) -> Option<(&Triangle, f32)> {
        self.solid.nearest_where(o, d, &|tri, t| match alpha_of(self.snapshot, tri) {
            crate::Alpha::Cut(cutoff) => opacity(self.snapshot, tri, add(o, scale(d, t))) >= cutoff,
            _ => true,
        })
    }
}
fn sample(mut x: u32) -> f32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846ca68b);
    x ^= x >> 16;
    (x >> 8) as f32 / 16777216.0
}
fn diffuse(n: V, key: u32) -> V {
    let u = sample(key);
    let (sin, cos) = (std::f32::consts::TAU * sample(key.wrapping_add(1))).sin_cos();
    let t = unit(cross(
        if n[2].abs() < 0.9 {
            [0., 0., 1.]
        } else {
            [0., 1., 0.]
        },
        n,
    ));
    add(
        scale(add(scale(t, cos), scale(cross(n, t), sin)), u.sqrt()),
        scale(n, (1. - u).sqrt()),
    )
}

pub(super) fn frame(snapshot: &Snapshot) -> Result<Vec<[f32; 4]>, &'static str> {
    frame_at(snapshot, WIDTH, HEIGHT)
}

/// Largest view edge the reference renderer accepts.
pub const MAX_EXTENT: usize = 4096;

/// What the sun adds at `o` on a diffuse surface lit by the normal `n`
/// on a triangle facing `facing`, before the surface's reflectance:
/// irradiance by the cosine over pi, or nothing in shadow, or where the
/// sun is behind the triangle or behind `n`.
fn sunlight(accel: &Seen<'_>, sun: &crate::SunParams, o: V, n: V, facing: V) -> V {
    let cos = dot(n, sun.direction);
    if cos <= 0. || !sun_reaches(accel, sun, o, facing) {
        return [0.; 3];
    }
    scale(sun.irradiance, cos / std::f32::consts::PI)
}

/// Whether the sun's light arrives at `o` on a triangle facing `facing`:
/// the sun is in front of the triangle and nothing stands in the way.
fn sun_reaches(accel: &Seen<'_>, sun: &crate::SunParams, o: V, facing: V) -> bool {
    dot(facing, sun.direction) > 0. && accel.nearest(o, sun.direction).is_none()
}

/// The lighting a real-time renderer is checked against, through the centre
/// of each pixel: the surface's reflectance times the environment with
/// nothing in the way, plus the sun with its exact shadow. A surface is
/// lit by its mesh's normals, blended across each triangle, and by the
/// triangle's own where the mesh gives none; both on the eye's side. No
/// light bounces. A placement with a finish is lit by the same normal,
/// turned by its normal texture, through [`crate::shade::Matter`].
/// Then the scene's particles, each emitter's in the order they are drawn,
/// where nothing opaque is nearer along the pixel's ray.
///
/// A placement drawn by a game's own stage is `unsupported` here: the
/// reference cannot run the stage. [`shaded_as`] takes a stand-in for it.
pub fn shaded_at(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
) -> Result<Vec<[f32; 4]>, &'static str> {
    if snapshot.geometry.iter().any(|placed| placed.stage.is_some()) {
        return Err("unsupported");
    }
    shaded_as(snapshot, width, height, &|_, given| mul(given.base, given.light))
}

/// [`shaded_at`] for a scene with placements drawn by stages: `surface`
/// stands in for each stage, and is asked for the colour a placement
/// sends to the eye from what its stage would be given there. A check
/// writes its stage a second time for this, in Rust.
pub fn shaded_as(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
    surface: &dyn Fn(&crate::Staged, &SurfaceInputs) -> [f32; 3],
) -> Result<Vec<[f32; 4]>, &'static str> {
    shaded(snapshot, width, height, surface, true)
}

/// What [`shaded_at`] would give were every texture of a finish read as
/// the image alone, whatever its footprint: not what a scene looks like,
/// but what a check holds a frame against to show that its picture
/// depends on the smaller levels.
#[doc(hidden)]
pub fn shaded_without_levels(snapshot: &Snapshot, width: usize, height: usize) -> Result<Vec<[f32; 4]>, &'static str> {
    if snapshot.geometry.iter().any(|placed| placed.stage.is_some()) {
        return Err("unsupported");
    }
    shaded(snapshot, width, height, &|_, given| mul(given.base, given.light), false)
}

fn shaded(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
    surface: &dyn Fn(&crate::Staged, &SurfaceInputs) -> [f32; 3],
    levelled: bool,
) -> Result<Vec<[f32; 4]>, &'static str> {
    if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
        return Err("invalid");
    }
    let accel = Seen::new(snapshot)?;
    let ranks = ranks(snapshot);
    let c = &snapshot.camera;
    let env = snapshot.environment.radiance;
    let (right, up, forward) = crate::facing(c);
    let levels = std::cell::RefCell::new(std::collections::HashMap::new());
    let cells = crate::clusters(snapshot);
    let sprays: Vec<_> =
        snapshot.emitters.iter().zip(crate::sprayed(snapshot.emitters.iter().map(|e| &e.params), c)).collect();
    Ok((0..width * height)
        .map(|pixel| {
            let u = ((pixel % width) as f32 + 0.5) / width as f32;
            let v = 1. - ((pixel / width) as f32 + 0.5) / height as f32;
            let dir = unit(add(
                add(sub(c.lower_left, c.origin), scale(c.horizontal, u)),
                scale(c.vertical, v),
            ));
            let hit = accel.nearest(c.origin, dir);
            // What a triangle sends to the eye from where the ray meets
            // it, and for a finish how much of it is there.
            let sent = |tri: &Triangle, t: f32| -> (V, f32) {
                {
                    let facing = if dot(tri.n, dir) > 0. { scale(tri.n, -1.) } else { tri.n };
                    let at = add(c.origin, scale(dir, t));
                    let o = add(at, scale(facing, 0.0002));
                    let n = lit_normal(tri, at, facing);
                    let mut light = env;
                    if let Some(sun) = &snapshot.sun {
                        light = add(light, sunlight(&accel, sun, o, n, facing));
                    }
                    // The lights of the cell the point is seen in, where
                    // they are before the side of the triangle the eye
                    // sees: what arrives, and the way to each. A spot that
                    // casts shadows reaches the point only with nothing
                    // solid between them.
                    let lamps: Vec<(V, V)> = crate::cell_of(c, at)
                        .and_then(|cell| cells.cells.get(cell))
                        .into_iter()
                        .flatten()
                        .filter_map(|&number| snapshot.lights.get(usize::from(number)))
                        .map(|lamp| (lamp, lamp.reaching(at)))
                        .filter(|(_, (arriving, to_light))| dot(facing, *to_light) > 0. && arriving.iter().any(|x| *x > 0.))
                        .filter(|(lamp, (_, to_light))| {
                            lamp.shadow == 0 || {
                                let away = sub(lamp.position, o);
                                let far = dot(away, away).sqrt();
                                accel.nearest(o, *to_light).is_none_or(|(_, t)| t >= far)
                            }
                        })
                        .map(|(_, reached)| reached)
                        .collect();
                    // A game's own surface stage is given the environment's
                    // light and the sun's, and not these.
                    let staged = placed(snapshot, tri).is_some_and(|placed| placed.stage.is_some());
                    for (arriving, to_light) in lamps.iter().filter(|_| !staged) {
                        light = add(light, scale(*arriving, dot(n, *to_light).max(0.) / std::f32::consts::PI));
                    }
                    let (base, uv) = base_at(snapshot, tri, at);
                    let placement = placed(snapshot, tri);
                    let colour = match placement.and_then(|placed| placed.stage.as_ref()) {
                        Some(staged) => surface(staged, &SurfaceInputs { base, normal: n, uv, light }),
                        None => match placement.and_then(|placed| placed.finish.as_ref().map(|finish| (placed, finish))) {
                            Some((placed, finish)) => {
                                let sun = snapshot.sun.as_ref().filter(|sun| sun_reaches(&accel, sun, o, facing));
                                // The pixel's partners in its two by two
                                // block, as a device differences them.
                                let (x, y) = (pixel % width, pixel / width);
                                let to = |x: usize, y: usize| {
                                    let u = (x as f32 + 0.5) / width as f32;
                                    let v = 1. - (y as f32 + 0.5) / height as f32;
                                    let dir = add(add(sub(c.lower_left, c.origin), scale(c.horizontal, u)), scale(c.vertical, v));
                                    // Where that pixel's ray meets the
                                    // triangle's plane, on it or beyond.
                                    let t = dot(sub(tri.a, c.origin), tri.n) / dot(dir, tri.n);
                                    let there = coordinates(tri, add(c.origin, scale(dir, t)));
                                    [there[0] - uv[0], there[1] - uv[1]]
                                };
                                let read = if levelled {
                                    Read { levels: &levels, across: to(x ^ 1, y), down: to(x, y ^ 1) }
                                } else {
                                    Read { levels: &levels, across: [0.; 2], down: [0.; 2] }
                                };
                                let there = match &placed.texture {
                                    Some(texture) => finish.opacity * read.at(texture, true, uv)[3],
                                    None => finish.opacity,
                                };
                                return (finished(tri, placed, finish, tri.r, n, uv, dir, env, sun, &lamps, &read), there);
                            }
                            None => mul(base, light),
                        },
                    };
                    (colour, 1.)
                }
            };
            let mut colour = hit.map_or(env, |(tri, t)| sent(tri, t).0);
            // The blended surfaces in front of that, each object's in the
            // order a frame draws them and each triangle's as it lies in
            // its mesh: the colour times how much is there, over the rest.
            let mut sheer = Vec::new();
            accel.sheer.each(c.origin, dir, hit.map_or(f32::INFINITY, |(_, t)| t), &mut |place, tri, t| {
                if let Some(rank) = ranks.get(tri.placement as usize).copied().flatten() {
                    sheer.push((rank, place, t));
                }
            });
            sheer.sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            for (_, place, t) in sheer {
                let (lit, there) = sent(&accel.sheer.tris[place], t);
                colour = add(scale(lit, there), scale(colour, 1. - there));
            }
            // A particle's square lies across the eye's line of sight;
            // the ray meets its plane where it has gone as far forward as
            // the particle's centre is.
            let along = dot(dir, forward);
            for (emitter, particles) in &sprays {
                for p in particles {
                    let from_eye = sub(p.centre, c.origin);
                    let t = dot(from_eye, forward) / along;
                    if !(along > 0. && t > 0. && hit.map_or(true, |(_, opaque)| t < opaque) && p.size > 0.) {
                        continue;
                    }
                    let on = sub(scale(dir, t), from_eye);
                    let (x, y) = (dot(on, right) / p.size, dot(on, up) / p.size);
                    if !(x.abs() < 0.5 && y.abs() < 0.5) {
                        continue;
                    }
                    let uv = [x + 0.5, 0.5 - y];
                    let amount = p.amount(emitter.params.soft, uv);
                    let mut rgb = [0, 1, 2].map(|k| f32::from(p.tint[k]) / 255.0 * amount);
                    if let Some(texture) = &emitter.texture {
                        rgb = mul(rgb, texture.sample(uv));
                    }
                    colour = match emitter.params.blend {
                        crate::BLEND_OVER => add(rgb, scale(colour, 1. - amount)),
                        _ => add(rgb, colour),
                    };
                }
            }
            [colour[0], colour[1], colour[2], 1.]
        })
        .collect())
}

/// For each placement, where its object comes among the blended ones a
/// frame draws ([`crate::blended_objects`]); `None` for a placement that
/// is not blended or is left out.
fn ranks(snapshot: &Snapshot) -> Vec<Option<usize>> {
    let mut ranks = vec![None; snapshot.surfaces.len() + snapshot.geometry.len()];
    for (rank, (first, count)) in crate::blended_objects(snapshot).order.into_iter().enumerate() {
        for slot in ranks.iter_mut().skip(snapshot.surfaces.len() + first).take(count) {
            *slot = Some(rank);
        }
    }
    ranks
}

/// The triangles of the scene's small meshes, in world space.
fn small_triangles(snapshot: &Snapshot) -> Result<Vec<Triangle>, &'static str> {
    let mut tris = Vec::new();
    for (placement, (m, s)) in (0u32..).zip(&snapshot.surfaces) {
        for idx in &m.triangles {
            let [a, b, c] = idx.map(|i| m.positions.get(usize::from(i)).copied());
            let (Some(a), Some(b), Some(c)) = (a, b, c) else {
                return Err("invalid");
            };
            let e1 = sub(b, a);
            let e2 = sub(c, a);
            let n = cross(e1, e2);
            tris.push(Triangle {
                a,
                e1,
                e2,
                n: unit(n),
                r: s.reflectance,
                placement,
                uv: [[0.; 2]; 3],
                normals: [[0.; 3]; 3],
            });
        }
    }
    Ok(tris)
}

/// Every triangle of the scene in world space.
fn triangles(snapshot: &Snapshot) -> Result<Vec<Triangle>, &'static str> {
    let mut tris = small_triangles(snapshot)?;
    let first = u32::try_from(snapshot.surfaces.len()).map_err(|_| "capacity")?;
    for (placement, placed) in (first..).zip(&snapshot.geometry) {
        placed_triangles(placed, placement, &mut tris)?;
    }
    Ok(tris)
}

/// The triangles of one geometry placement in world space, added to `tris`.
fn placed_triangles(placed: &crate::GeometrySurface, placement: u32, tris: &mut Vec<Triangle>) -> Result<(), &'static str> {
    let g = &placed.geometry;
    let at = |i: u32| -> Option<V> {
        // A pose moves the vertex first, by the published rule.
        let [x, y, z] = match &placed.pose {
            Some((_, pose)) => g.posed(i as usize, &pose.joints)?,
            None => *g.positions.get(i as usize)?,
        };
        Some(match &placed.world_from_mesh {
            Some(rows) => rows.map(|[a, b, c, d]| a * x + b * y + c * z + d),
            None => [x, y, z],
        })
    };
    // The mesh's normal at a vertex, where the placement puts it: a
    // pose first, then the placement's rows, each as a normal moves.
    let normal = |i: u32| -> Option<V> {
        let n = match &placed.pose {
            Some((_, pose)) => g.posed_normal(i as usize, &pose.joints)?,
            None => *g.normals.get(i as usize)?,
        };
        let n = match &placed.world_from_mesh {
            Some(rows) => moved_normal(rows, n),
            None => n,
        };
        // No normal where the rows flatten it to nothing or carry
        // it out of range.
        let long = dot(n, n).sqrt();
        (long > MOVED_NORMAL.0 && long < MOVED_NORMAL.1).then(|| scale(n, 1. / long))
    };
    for idx in &g.triangles {
        let (Some(a), Some(b), Some(c)) = (at(idx[0]), at(idx[1]), at(idx[2])) else {
            return Err("invalid");
        };
        let (e1, e2) = (sub(b, a), sub(c, a));
        let uv = idx.map(|i| g.uvs.get(i as usize).copied().unwrap_or([0.; 2]));
        let normals = idx.map(|i| normal(i).unwrap_or([0.; 3]));
        tris.push(Triangle {
            a,
            e1,
            e2,
            n: unit(cross(e1, e2)),
            r: placed.surface.reflectance,
            placement,
            uv,
            normals,
        });
    }
    Ok(())
}

/// Whether the ray may meet the box, nearer than `within`.
fn meets(lo: V, hi: V, o: V, d: V, within: f32) -> bool {
    let (mut near, mut far) = (0.0f32, within);
    for i in 0..3 {
        let inv = 1.0 / d[i];
        // 0 * inf, on a face the ray runs along, leaves the interval as
        // it is: min and max keep the operand that is a number.
        let (a, b) = ((lo[i] - o[i]) * inv, (hi[i] - o[i]) * inv);
        near = near.max(a.min(b));
        far = far.min(a.max(b));
    }
    near <= far
}

/// The placement (numbered as by [`primary_at`]) nearest the eye at a point
/// of a picture of `extent` pixels, and its distance. One ray, so no
/// hierarchy is built: a placement whose box the ray misses is passed over.
pub(super) fn pick(snapshot: &Snapshot, extent: [u32; 2], point: [f32; 2]) -> Result<Option<(u32, f32)>, &'static str> {
    // Extents are at most MAX_EXTENT, exact in an f32.
    if extent.iter().any(|&side| side == 0 || side as usize > MAX_EXTENT) {
        return Err("invalid");
    }
    let [w, h] = extent.map(|side| side as f32);
    let [x, y] = point;
    if !(0.0..=w).contains(&x) || !(0.0..=h).contains(&y) {
        return Err("invalid");
    }
    let c = &snapshot.camera;
    let (o, d) = (
        c.origin,
        unit(add(add(sub(c.lower_left, c.origin), scale(c.horizontal, x / w)), scale(c.vertical, 1. - y / h))),
    );
    let there = |tri: &Triangle, t: f32| match alpha_of(snapshot, tri) {
        crate::Alpha::Opaque => true,
        crate::Alpha::Cut(cutoff) => opacity(snapshot, tri, add(o, scale(d, t))) >= cutoff,
        crate::Alpha::Blended => opacity(snapshot, tri, add(o, scale(d, t))) > 0.,
    };
    let mut best: Option<(u32, f32)> = None;
    let look = |tris: &[Triangle], best: &mut Option<(u32, f32)>| {
        for tri in tris {
            // At equal distances the earlier triangle stands, as it does
            // for `closer`.
            if let Some(t) = hit_distance(tri, o, d).filter(|t| best.is_none_or(|b| *t < b.1)) {
                if there(tri, t) {
                    *best = Some((tri.placement, t));
                }
            }
        }
    };
    look(&small_triangles(snapshot)?, &mut best);
    // Each mesh's box as it is stored, by the mesh's address: `snapshot`
    // keeps every one of them alive.
    let mut boxes = std::collections::HashMap::new();
    let mut tris = Vec::new();
    let first = u32::try_from(snapshot.surfaces.len()).map_err(|_| "capacity")?;
    for (placement, placed) in (first..).zip(&snapshot.geometry) {
        // A posed mesh is where its joints put it, not in its box.
        if placed.pose.is_none() {
            let (lo, hi) = *boxes.entry(std::sync::Arc::as_ptr(&placed.geometry)).or_insert_with(|| {
                placed.geometry.positions.iter().fold(([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]), |(lo, hi), p| {
                    (std::array::from_fn(|i| lo[i].min(p[i])), std::array::from_fn(|i| hi[i].max(p[i])))
                })
            });
            let (middle, half) = (scale(add(lo, hi), 0.5), scale(sub(hi, lo), 0.5));
            let (middle, half) = match &placed.world_from_mesh {
                Some(rows) => (
                    rows.map(|[a, b, c, d]| dot([a, b, c], middle) + d),
                    rows.map(|[a, b, c, _]| dot([a, b, c].map(f32::abs), half)),
                ),
                None => (middle, half),
            };
            // Widened, so that rounding here cannot pass over a triangle
            // the ray meets.
            let half: V = std::array::from_fn(|i| half[i] + 1e-4 + 1e-5 * (middle[i].abs() + half[i]));
            if !meets(sub(middle, half), add(middle, half), o, d, best.map_or(f32::INFINITY, |b| b.1)) {
                continue;
            }
        }
        tris.clear();
        placed_triangles(placed, placement, &mut tris)?;
        look(&tris, &mut best);
    }
    Ok(best)
}

/// What the ray through the centre of each pixel sees first: the placement
/// (small-mesh surfaces in snapshot order, then geometry placements) and the
/// distance to it, or `None` for the environment. Rows run top to bottom.
/// This is the visibility a real-time renderer is checked against.
pub fn primary_at(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
) -> Result<Vec<Option<(u32, f32)>>, &'static str> {
    if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
        return Err("invalid");
    }
    let accel = Seen::new(snapshot)?;
    let c = &snapshot.camera;
    Ok((0..width * height)
        .map(|pixel| {
            let u = ((pixel % width) as f32 + 0.5) / width as f32;
            let v = 1. - ((pixel / width) as f32 + 0.5) / height as f32;
            let primary = unit(add(
                add(sub(c.lower_left, c.origin), scale(c.horizontal, u)),
                scale(c.vertical, v),
            ));
            accel.nearest(c.origin, primary).map(|(tri, t)| (tri.placement, t))
        })
        .collect())
}

/// Render `width` by `height` pixels. Pixel centres sample the camera's image
/// plane, so every extent shows the same field of view. A placement with
/// a finish or a stage is traced as the plain scattering surface of its
/// base colour: this is the picture of a worker without a device, and
/// [`shaded_at`] is what a renderer is held to.
pub fn frame_at(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
) -> Result<Vec<[f32; 4]>, &'static str> {
    if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
        return Err("invalid");
    }
    // A cut-out surface is traced where it is there; a blended one is
    // not traced at all.
    let accel = Seen::new(snapshot)?;
    let c = &snapshot.camera;
    let env = snapshot.environment.radiance;
    let mut image = Vec::with_capacity(width * height);
    for pixel in 0..width * height {
        let u = ((pixel % width) as f32 + 0.5) / width as f32;
        let v = 1. - ((pixel / width) as f32 + 0.5) / height as f32;
        let primary = unit(add(
            add(sub(c.lower_left, c.origin), scale(c.horizontal, u)),
            scale(c.vertical, v),
        ));
        let Some(first) = accel.nearest(c.origin, primary) else {
            image.push([env[0], env[1], env[2], 1.]);
            continue;
        };
        let mut total = [0.; 3];
        for s in 0..SAMPLES {
            let (mut o, mut dir, mut throughput) = (c.origin, primary, [1.; 3]);
            let mut hit = Some(first);
            for bounce in 0..=2 {
                let Some((tri, t)) = hit else {
                    total = add(total, mul(throughput, env));
                    break;
                };
                if bounce == 2 {
                    break;
                }
                let n = if dot(tri.n, dir) > 0. {
                    scale(tri.n, -1.)
                } else {
                    tri.n
                };
                let at = add(o, scale(dir, t));
                o = add(at, scale(n, 0.0002));
                throughput = mul(throughput, reflectance(snapshot, tri, at));
                if let Some(sun) = &snapshot.sun {
                    total = add(total, mul(throughput, sunlight(&accel, sun, o, n, n)));
                }
                // Wrapping keeps the sequence defined for views past 8 million pixels.
                let key = (pixel as u32)
                    .wrapping_mul(SAMPLES)
                    .wrapping_add(s)
                    .wrapping_mul(4)
                    .wrapping_add(bounce)
                    .wrapping_mul(2);
                dir = diffuse(n, key);
                hit = accel.nearest(o, dir);
            }
        }
        let [r, g, b] = scale(total, 1. / SAMPLES as f32);
        image.push([r, g, b, 1.]);
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MeshParams, PhysicalEnvironmentParams, PhysicalSurfaceParams};

    fn triangle(a: V, b: V, c: V) -> Triangle {
        let (e1, e2) = (sub(b, a), sub(c, a));
        Triangle { a, e1, e2, n: unit(cross(e1, e2)), r: [0.5; 3], placement: 0, uv: [[0.; 2]; 3], normals: [[0.; 3]; 3] }
    }

    /// `count` small triangles scattered through a 10 m cube, some of them
    /// duplicated exactly so equal-distance hits occur.
    fn soup(count: usize, seed: u32) -> Vec<Triangle> {
        let r = |k: usize| sample(seed.wrapping_add(k as u32).wrapping_mul(2654435761));
        let mut tris = Vec::with_capacity(count);
        for i in 0..count {
            if i % 7 == 6 {
                let t: &Triangle = &tris[i - 3];
                let (a, e1, e2) = (t.a, t.e1, t.e2);
                tris.push(triangle(a, add(a, e1), add(a, e2)));
                continue;
            }
            let p: V = std::array::from_fn(|j| r(i * 9 + j) * 10.0 - 5.0);
            let q: V = std::array::from_fn(|j| p[j] + r(i * 9 + 3 + j) - 0.5);
            let s: V = std::array::from_fn(|j| p[j] + r(i * 9 + 6 + j) - 0.5);
            tris.push(triangle(p, q, s));
        }
        tris
    }

    #[test]
    fn hierarchy_finds_the_same_hit_as_testing_every_triangle() {
        for (count, seed) in [(1usize, 1u32), (5, 2), (97, 3), (3000, 4)] {
            let accel = Accel::new(soup(count, seed));
            let mut hits = 0;
            for ray in 0..4000u32 {
                let r = |k: u32| sample(ray.wrapping_mul(31).wrapping_add(k).wrapping_mul(40503));
                let o: V = std::array::from_fn(|j| r(j as u32) * 14.0 - 7.0);
                // Every fourth ray runs along an axis, so a slab is parallel.
                let d = if ray % 4 == 0 {
                    let mut axis = [0.0; 3];
                    axis[(ray / 4 % 3) as usize] = if ray % 8 == 0 { 1.0 } else { -1.0 };
                    axis
                } else {
                    unit(std::array::from_fn(|j| r(3 + j as u32) - 0.5))
                };
                let expected = nearest_linear(&accel.tris, o, d);
                let got = accel
                    .nearest(o, d)
                    .map(|(t, distance)| (std::ptr::from_ref(t), distance));
                let expected = expected.map(|(i, distance)| (std::ptr::from_ref(&accel.tris[i]), distance));
                assert_eq!(got, expected, "count {count} ray {ray}");
                hits += usize::from(got.is_some());
            }
            assert!(count < 3000 || hits > 100, "count {count}: only {hits} rays hit");
        }
    }

    #[test]
    fn a_hundred_thousand_triangles_build_and_trace() {
        let accel = Accel::new(soup(100_000, 9));
        assert!(accel.nodes.len() < 200_000);
        let mut hits = 0;
        for ray in 0..20_000u32 {
            let y = sample(ray) * 10.0 - 5.0;
            let z = sample(ray ^ 0x5bd1e995) * 10.0 - 5.0;
            hits += usize::from(accel.nearest([-8.0, y, z], [1.0, 0.0, 0.0]).is_some());
        }
        assert!(hits > 15_000, "{hits}");
    }

    fn quad_scene() -> Snapshot {
        Snapshot {
            surfaces: vec![(
                MeshParams {
                    positions: vec![[-2., -2., 0.], [0., -2., 0.], [0., 2., 0.], [-2., 2., 0.]],
                    triangles: vec![[0, 1, 2], [0, 2, 3]],
                },
                PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] },
            )],
            geometry: Vec::new(),
            emitters: Vec::new(),
            lights: Vec::new(),
            camera: PhysicalCameraParams {
                origin: [0., 0., 2.],
                lower_left: [-1., -1., 1.],
                horizontal: [2., 0., 0.],
                vertical: [0., 2., 0.],
            },
            environment: PhysicalEnvironmentParams { radiance: [1.; 3] },
            sun: None,
        }
    }

    /// One particle of side one that stays where it is born, its colour
    /// (0.2, 0, 0) and its alpha 0.4.
    fn still(origin: [f32; 3], blend: u8, soft: bool) -> crate::Emitter {
        crate::Emitter {
            node: 9,
            params: crate::EmitterParams {
                origin,
                age: 0.5,
                rate: 1.0,
                lifetime: 1.0,
                direction: [0., 1., 0.],
                spread: 0.0,
                speed: [0.0; 2],
                gravity: [0.0; 3],
                size: [0.6; 2],
                colour: [[0.2, 0.0, 0.0, 0.4]; 2],
                texture: 0,
                blend,
                soft,
                seed: 1,
                ceiling: 1,
            },
            texture: None,
        }
    }

    /// A pane a metre in front of the quad's plane, two wide and two
    /// high about the middle of the picture, with this finish and this
    /// texture, its colour `tint` under the environment alone.
    fn pane(z: f32, tint: [f32; 3], texture: Option<std::sync::Arc<crate::Texture>>, finish: crate::Finish) -> crate::GeometrySurface {
        crate::GeometrySurface {
            geometry: std::sync::Arc::new(crate::Geometry {
                declared: crate::GeometryParams { vertices: 4, triangles: 2, streams: crate::HAS_UVS },
                asset: None,
                positions: vec![[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
                normals: Vec::new(),
                uvs: vec![[0., 1.], [1., 1.], [1., 0.], [0., 0.]],
                skin: Vec::new(),
                joints: 0,
            }),
            surface: PhysicalSurfaceParams { mesh: 0, reflectance: tint },
            world_from_mesh: Some([[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., z]]),
            texture,
            batch: None,
            pose: None,
            stage: None,
            finish: Some(finish),
        }
    }

    fn lamp(position: [f32; 3], watts: f32, range: f32) -> crate::LightParams {
        crate::LightParams { position, power: [watts; 3], range, spot: 0, direction: [0.; 3], cone: [0.; 2], shadow: 0 }
    }

    #[test]
    fn a_lights_strength_falls_by_distance_its_window_and_its_cone() {
        use std::f32::consts::PI;
        // 4 pi watts: one watt a steradian. Two metres off with a range
        // of four: a quarter by distance, times (1 - (1/2)^4)^2.
        let point = lamp([0., 0., 0.], 4. * PI, 4.);
        let (arriving, to_light) = point.reaching([0., 0., -2.]);
        assert!((arriving[0] - 0.87890625 / 4.).abs() < 1e-6, "{arriving:?}");
        assert_eq!(to_light, [0., 0., 1.]);
        assert_eq!((point.window(0.), point.window(4.), point.window(5.)), (1., 0., 0.));
        // Nothing at the range, beyond it, or at the light itself.
        for at in [[0., 0., -4.], [0., 3., -4.], [0., 0., 0.]] {
            assert_eq!(point.reaching(at).0, [0.; 3], "{at:?}");
        }
        // A spot down -z: whole inside 0.2 radians of its axis, nothing
        // beyond 0.4, and at 0.3 the square of the cosine's place.
        let spot = crate::LightParams { spot: 1, direction: [0., 0., -1.], cone: [0.2, 0.4], ..point.clone() };
        let toward = |angle: f32| [2. * angle.sin(), 0., -2. * angle.cos()];
        let whole = point.reaching([0., 0., -2.]).0[0];
        assert!((spot.reaching(toward(0.1)).0[0] - whole).abs() < 1e-6);
        assert_eq!(spot.reaching(toward(0.45)).0, [0.; 3]);
        assert_eq!(spot.reaching([0., 0., 2.]).0, [0.; 3]);
        let place = (0.3f32.cos() - 0.4f32.cos()) / (0.2f32.cos() - 0.4f32.cos());
        assert!((spot.reaching(toward(0.3)).0[0] - whole * place * place).abs() < 1e-5);
        // A cone of one angle is a sharp edge.
        let sharp = crate::LightParams { cone: [0.3, 0.3], ..spot };
        assert!((sharp.reaching(toward(0.29)).0[0] - whole).abs() < 1e-6);
        assert_eq!(sharp.reaching(toward(0.31)).0, [0.; 3]);
    }

    #[test]
    fn the_most_lights_each_reaching_every_cell_are_sorted_to_full_cells() {
        // The most work a scene can ask of the sorting: every light in
        // every cell, and each cell choosing its thirty-two.
        let mut scene = quad_scene();
        scene.lights = (0..crate::MAX_LIGHTS).map(|i| lamp([0., 0., 3. + i as f32 * 0.01], 1. + (i % 7) as f32, crate::MAX_LIGHT_RANGE)).collect();
        let began = std::time::Instant::now();
        let cells = crate::clusters(&scene);
        println!("256 lights over every cell: sorted in {} us", began.elapsed().as_micros());
        assert_eq!(cells.cells.len(), 16 * 9 * 24);
        assert!(cells.cells.iter().all(|cell| cell.len() == crate::MAX_CELL_LIGHTS));
        assert_eq!(cells.left_out, (crate::MAX_LIGHTS - crate::MAX_CELL_LIGHTS) * cells.cells.len());
    }

    #[test]
    fn every_light_is_in_each_cell_it_lights_and_a_crowded_cell_keeps_its_strongest() {
        // Sixty-four lights about the view, small and large, some behind
        // the eye and some about it.
        let mut scene = quad_scene();
        let spread = |key: u32, low: f32, high: f32| low + (high - low) * sample(key);
        scene.lights = (0..64u32)
            .map(|i| lamp([spread(i * 3, -12., 12.), spread(i * 3 + 1, -8., 8.), spread(i * 3 + 2, -40., 6.)], 100., spread(i + 900, 0.3, 9.)))
            .collect();
        let cells = crate::clusters(&scene);
        assert_eq!((cells.cells.len(), cells.left_out), (16 * 9 * 24, 0));
        // Points all over what the camera sees and a little beyond its
        // edges, from very near to far: wherever a light reaches one, the
        // point's cell has that light.
        let c = &scene.camera;
        let (mut lit, mut points) = (0, 0);
        for i in 0..60_000u32 {
            let (u, v) = (spread(i * 5, -0.05, 1.05), spread(i * 5 + 1, -0.05, 1.05));
            let depth = 0.05 * (1000f32).powf(sample(i * 5 + 2));
            let through: [f32; 3] = std::array::from_fn(|k| c.lower_left[k] + c.horizontal[k] * u + c.vertical[k] * v - c.origin[k]);
            let at: [f32; 3] = std::array::from_fn(|k| c.origin[k] + through[k] * depth);
            let cell = crate::cell_of(c, at).unwrap();
            points += 1;
            for (number, light) in scene.lights.iter().enumerate() {
                if light.reaching(at).0[0] > 0. {
                    lit += 1;
                    assert!(cells.cells[cell].contains(&(number as u8)), "light {number} reaches {at:?} and is not in cell {cell}");
                }
            }
        }
        assert!(lit > 5_000, "{lit} of {points} points lit");
        // And a light is not simply everywhere.
        let entries: usize = cells.cells.iter().map(Vec::len).sum();
        assert!(entries * 4 < 64 * cells.cells.len(), "{entries} entries");
        // Behind the eye there is no cell.
        assert_eq!(crate::cell_of(c, [0., 0., 3.]), None);
        // The slices: equal steps of the depth's logarithm from a tenth
        // of a metre to a thousand, six to each tenfold.
        assert_eq!([0.01, 0.1, 0.14, 0.15, 1.0, 99.0, 101.0, 999.0, 5000.0].map(crate::cell_slice), [0, 0, 0, 1, 6, 17, 18, 23, 23]);
        assert_eq!(crate::cell_slice(f32::NAN), 0);

        // Forty lights in one place, each stronger than the one before:
        // a cell they share keeps the thirty-two strongest; of equals,
        // the first thirty-two.
        let at = [-1., 0., 0.];
        let cell = crate::cell_of(c, at).unwrap();
        scene.lights = (0..40).map(|i| lamp([-1., 0., 0.5], 1. + i as f32, 1.)).collect();
        let crowded = crate::clusters(&scene);
        assert_eq!(crowded.cells[cell], (8..40).collect::<Vec<u8>>());
        assert!(crowded.left_out >= 8 && crowded.left_out % 8 == 0, "{}", crowded.left_out);
        scene.lights = (0..40).map(|_| lamp([-1., 0., 0.5], 5., 1.)).collect();
        assert_eq!(crate::clusters(&scene).cells[cell], (0..32).collect::<Vec<u8>>());
    }

    #[test]
    fn a_quad_is_lit_by_the_lights_before_it_as_worked_by_hand() {
        use std::f32::consts::PI;
        const SIDE: usize = 300;
        // The quad is the plane z = 0 left of x = 0, seen from z = 2
        // through a picture two metres wide one metre off: the point
        // (x, y, 0) is at (x / 2, y / 2) of the picture.
        let at = |image: &[[f32; 4]], x: f32, y: f32| {
            let (column, line) = (((x / 2. + 1.) * 0.5 * SIDE as f32) as usize, ((1. - y / 2.) * 0.5 * SIDE as f32) as usize);
            image[line * SIDE + column][0]
        };
        let shade = |lights: Vec<crate::LightParams>| shaded_at(&Snapshot { lights, ..quad_scene() }, SIDE, SIDE).unwrap();
        let close = |got: f32, want: f32, what: &str| assert!((got - want).abs() < 4e-3 * want, "{what}: {got}, not {want}");
        // One watt a steradian a metre before the quad: under it the
        // quad receives the window's (1 - 1/256)^2 watts a square metre
        // and sends on half of that over pi, beside half the sky's one.
        let window = (1.0f32 - 1. / 256.).powi(2);
        let image = shade(vec![lamp([-1., 0., 1.], 4. * PI, 4.)]);
        close(at(&image, -1., 0.), 0.5 * (1. + window / PI), "under the lamp");
        // A metre to the side: twice the distance squared, the light
        // arriving at 45 degrees.
        let aside = (1.0f32 - 4. / 256.).powi(2) / 2. * 0.5f32.sqrt();
        close(at(&image, -1., 1.), 0.5 * (1. + aside / PI), "a metre aside");
        // Behind the quad it lights nothing the eye sees; out of range
        // nothing at all.
        close(at(&shade(vec![lamp([-1., 0., -1.], 4. * PI, 4.)]), -1., 0.), 0.5, "from behind");
        close(at(&shade(vec![lamp([-1., 0., 1.], 4. * PI, 0.9)]), -1., 0.), 0.5, "out of range");
        // Two lights add.
        let two = shade(vec![lamp([-1., 0., 1.], 4. * PI, 4.), lamp([-1., 0., 1.], 8. * PI, 4.)]);
        close(at(&two, -1., 0.), 0.5 * (1. + 3. * window / PI), "two lamps");
        // A spot straight at the quad lights its cone and nothing beside.
        let spot = crate::LightParams { spot: 1, direction: [0., 0., -1.], cone: [0.2, 0.4], ..lamp([-1., 0., 1.], 4. * PI, 4.) };
        let image = shade(vec![spot]);
        close(at(&image, -1., 0.), 0.5 * (1. + window / PI), "in the spot");
        close(at(&image, -1., 0.6), 0.5, "beside the spot");
        // A finish under the lamp: what its formula sends on of what
        // arrives, beside the sky's part.
        let matter = crate::shade::Matter { base: [0.5; 3], metallic: 0.0, roughness: 0.5 };
        let mut scene = quad_scene();
        scene.surfaces.clear();
        scene.geometry = vec![pane(0., [0.5; 3], None, crate::Finish::of(0.0, 0.5))];
        scene.lights = vec![lamp([-0.5, 0., 1.], 4. * PI, 4.)];
        let image = shaded_at(&scene, SIDE, SIDE).unwrap();
        let (n, to_eye) = ([0., 0., 1.], unit([0.5, 0., 2.]));
        let want = matter.under_sky(n, to_eye)[0] + matter.lit(n, to_eye, [0., 0., 1.])[0] * window;
        close(at(&image, -0.5, 0.), want, "a finish under the lamp");
    }

    #[test]
    fn blended_objects_are_ordered_from_the_farthest_a_batch_as_one_and_no_more_than_the_most() {
        let sheer = crate::Finish { opacity: 0.5, alpha: crate::Alpha::Blended, ..crate::Finish::of(0.0, 1.0) };
        let at = |z: f32, finish: &crate::Finish| pane(z, [1.; 3], None, finish.clone());
        let row = |z: f32, row: u32| crate::GeometrySurface {
            batch: Some(crate::InBatch { node: 5, row, base: [1.; 3], tint: [255; 4] }),
            ..at(z, &sheer)
        };
        // The eye is at z = 2 looking down -z. An opaque pane and a
        // cut-out are no blended objects; two panes at one distance go
        // by their place in the scene; a batch is one object, as far as
        // the middle of its rows.
        let mut scene = quad_scene();
        scene.surfaces.clear();
        scene.geometry = vec![
            at(0.5, &sheer),
            at(-3.0, &crate::Finish::of(0.0, 1.0)),
            at(-1.0, &sheer),
            at(-2.0, &crate::Finish { alpha: crate::Alpha::Cut(0.5), ..sheer.clone() }),
            row(-4.0, 0),
            row(0.0, 1),
            row(-0.5, 2),
            at(-1.0, &sheer),
            at(-5.0, &sheer),
        ];
        let objects = crate::blended_objects(&scene);
        // Distances: pane 8 is 7 away; the batch's middle is at z = -2,
        // 4 away; panes 2 and 7 are 3 away; pane 0 is a metre and a half.
        assert_eq!((objects.order, objects.left_out), (vec![(8, 1), (4, 3), (2, 1), (7, 1), (0, 1)], 0));
        // More than a frame draws: the farthest are left out and counted.
        scene.geometry = (0..crate::MAX_BLENDED + 3).map(|i| at(-(i as f32) * 0.01, &sheer)).collect();
        let objects = crate::blended_objects(&scene);
        assert_eq!((objects.order.len(), objects.left_out), (crate::MAX_BLENDED, 3));
        assert_eq!((objects.order[0], objects.order[crate::MAX_BLENDED - 1]), ((crate::MAX_BLENDED - 1, 1), (0, 1)));
    }

    #[test]
    fn a_cut_out_surface_is_absent_where_its_alpha_is_low_and_a_blended_one_joins_what_is_behind() {
        // Chalk that sends back its colour under a white sky: no metal,
        // rough, so a pane's colour under the environment alone is its
        // tint times what `under_sky` gives, the same for every pane.
        let chalk = |alpha: crate::Alpha, opacity: f32| crate::Finish { opacity, alpha, ..crate::Finish::of(0.0, 1.0) };
        // Left half there, right half not: four texels, white, so that
        // a quarter and three quarters of the way across lie between two
        // texels that agree.
        let halves = std::sync::Arc::new(crate::Texture {
            width: 4,
            height: 1,
            rgba: vec![255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0],
            asset: [0; 32],
        });
        let (w, h) = (64, 64);
        // Pixels: a pane at z = 1, two wide, fills the picture seen from
        // z = 2; column 16 reads its left texels and column 47 its right.
        // The quad lies behind the left half only.
        let (left, right) = (32 * w + 16, 32 * w + 47);

        let mut scene = quad_scene();
        scene.sun = Some(crate::SunParams { direction: [0., 0., 1.], irradiance: [1.; 3] });
        let alone = shaded_at(&scene, w, h).unwrap();
        scene.geometry.push(pane(1.0, [0.9, 0.1, 0.1], Some(halves.clone()), chalk(crate::Alpha::Cut(0.5), 1.0)));
        let seen = primary_at(&scene, w, h).unwrap();
        let lit = shaded_at(&scene, w, h).unwrap();
        // Where the pane is there it is the nearest surface, and the quad
        // behind it is in its shadow; where it is cut away the quad is
        // seen and the sun reaches it as if no pane were there.
        assert!(matches!(seen[left], Some((1, t)) if (t - 1.0).abs() < 0.2), "{:?}", seen[left]);
        assert!(matches!(seen[right], None), "{:?}", seen[right]);
        assert_eq!(lit[right], alone[right]);
        assert!(lit[left][0] > 2.0 * lit[left][1], "the pane's red: {:?}", lit[left]);
        // A cutoff the alpha never reaches cuts the whole pane away: the
        // quad is seen and sunlit as if no pane were there.
        scene.geometry[0].finish = Some(chalk(crate::Alpha::Cut(1.0), 0.9));
        assert_eq!(shaded_at(&scene, w, h).unwrap(), alone);
        assert!(primary_at(&scene, w, h).unwrap().iter().all(|s| !matches!(s, Some((1, _)))));
        // The path tracer cuts it alike.
        let traced = frame_at(&scene, w, h).unwrap();
        let bare = frame_at(&quad_scene_with_sun(), w, h).unwrap();
        assert_eq!(traced, bare);

        // Blended: half there. No one's nearest surface; its colour
        // times a half over the colour behind times a half. The right
        // half, with the texture's alpha of nothing, changes nothing.
        let mut scene = quad_scene();
        let alone = shaded_at(&scene, w, h).unwrap();
        scene.geometry.push(pane(1.0, [0.9, 0.1, 0.1], Some(halves.clone()), chalk(crate::Alpha::Opaque, 1.0)));
        let solid = shaded_at(&scene, w, h).unwrap();
        scene.geometry[0].finish = Some(chalk(crate::Alpha::Blended, 0.5));
        let seen = primary_at(&scene, w, h).unwrap();
        let lit = shaded_at(&scene, w, h).unwrap();
        assert_eq!(seen[left], primary_at(&quad_scene(), w, h).unwrap()[left]);
        for k in 0..3 {
            assert!((lit[left][k] - (0.5 * solid[left][k] + 0.5 * alone[left][k])).abs() < 1e-6, "{:?}", lit[left]);
        }
        assert_eq!(lit[right], alone[right]);

        // Two blended panes: the farther object first whatever their
        // order in the scene, so the nearer one's colour is on top.
        let near = pane(1.5, [0.1, 0.1, 0.9], None, chalk(crate::Alpha::Blended, 0.5));
        let far = pane(1.0, [0.9, 0.1, 0.1], None, chalk(crate::Alpha::Blended, 0.5));
        let colour = |tint: [f32; 3]| {
            let mut one = quad_scene();
            one.geometry.push(pane(1.0, tint, None, chalk(crate::Alpha::Opaque, 1.0)));
            shaded_at(&one, w, h).unwrap()[left]
        };
        let (red, blue) = (colour([0.9, 0.1, 0.1]), colour([0.1, 0.1, 0.9]));
        for panes in [[near.clone(), far.clone()], [far.clone(), near.clone()]] {
            let mut both = quad_scene();
            both.geometry.extend(panes);
            let lit = shaded_at(&both, w, h).unwrap()[left];
            for k in 0..3 {
                let want = 0.5 * blue[k] + 0.5 * (0.5 * red[k] + 0.5 * alone[left][k]);
                assert!((lit[k] - want).abs() < 1e-6, "{lit:?}");
            }
        }
        // A blended pane behind an opaque surface is not seen, and one
        // casts no shadow.
        let mut hidden = quad_scene();
        hidden.geometry.push(pane(-1.0, [0.9, 0.1, 0.1], None, chalk(crate::Alpha::Blended, 0.5)));
        assert_eq!(shaded_at(&hidden, w, h).unwrap()[left], alone[left]);
        let mut sunny = quad_scene_with_sun();
        let unshadowed = shaded_at(&sunny, w, h).unwrap();
        sunny.geometry.push(pane(1.0, [0.9, 0.1, 0.1], None, chalk(crate::Alpha::Blended, 0.0)));
        assert_eq!(shaded_at(&sunny, w, h).unwrap(), unshadowed);

        // The order a frame draws them in: farthest first, equal
        // distances by place, and of too many the farthest left out.
        let mut many = quad_scene();
        many.geometry.push(pane(1.5, [0.5; 3], None, chalk(crate::Alpha::Blended, 0.5)));
        many.geometry.push(pane(0.5, [0.5; 3], None, chalk(crate::Alpha::Opaque, 1.0)));
        many.geometry.push(pane(-3.0, [0.5; 3], None, chalk(crate::Alpha::Blended, 0.5)));
        many.geometry.push(pane(1.5, [0.5; 3], None, chalk(crate::Alpha::Blended, 0.5)));
        let objects = crate::blended_objects(&many);
        assert_eq!((objects.order.as_slice(), objects.left_out), (&[(2, 1), (0, 1), (3, 1)][..], 0));
        let one = many.geometry[0].clone();
        many.geometry.extend(std::iter::repeat(one).take(crate::MAX_BLENDED));
        let objects = crate::blended_objects(&many);
        assert_eq!((objects.order.len(), objects.left_out), (crate::MAX_BLENDED, 3));
        assert!(!objects.order.contains(&(2, 1)), "the farthest was kept");
    }

    #[test]
    fn a_pick_passes_through_what_is_cut_away_or_wholly_clear_and_stops_at_a_pane() {
        let chalk = |alpha: crate::Alpha, opacity: f32| crate::Finish { opacity, alpha, ..crate::Finish::of(0.0, 1.0) };
        // The left half there, the right half not; the quad of the scene
        // lies behind the left half only.
        let halves = std::sync::Arc::new(crate::Texture {
            width: 4,
            height: 1,
            rgba: vec![255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0],
            asset: [0; 32],
        });
        let (left, right) = ([16.5, 32.5], [47.5, 32.5]);
        let at = |alpha: crate::Alpha, opacity: f32, point: [f32; 2]| {
            let mut scene = quad_scene();
            scene.geometry.push(pane(1.0, [0.5; 3], Some(halves.clone()), chalk(alpha, opacity)));
            pick(&scene, [64, 64], point).unwrap().map(|(placement, _)| placement)
        };
        use crate::Alpha::{Blended, Cut, Opaque};
        assert_eq!((at(Opaque, 1.0, left), at(Opaque, 1.0, right)), (Some(1), Some(1)));
        assert_eq!((at(Cut(0.5), 1.0, left), at(Cut(0.5), 1.0, right)), (Some(1), None));
        assert_eq!(at(Cut(1.0), 0.9, left), Some(0));
        assert_eq!((at(Blended, 0.1, left), at(Blended, 0.1, right)), (Some(1), None));
        assert_eq!(at(Blended, 0.0, left), Some(0));
    }

    fn quad_scene_with_sun() -> Snapshot {
        let mut scene = quad_scene();
        scene.sun = Some(crate::SunParams { direction: [0., 0., 1.], irradiance: [1.; 3] });
        scene
    }

    #[test]
    fn particles_join_the_colour_behind_them_where_nothing_is_nearer() {
        // The quad fills the left half of the picture with 0.5 under an
        // environment of one. A particle half a metre in front of it at
        // x = -1 is 1.5 m from the eye and 0.6 m across, so on the picture
        // it is the square a fifth either side of -2/3 across and of the
        // middle line.
        const SIDE: usize = 300;
        let at = |image: &[[f32; 4]], x: f32, y: f32| {
            let (column, line) = (((x + 1.) * 0.5 * SIDE as f32) as usize, ((1. - y) * 0.5 * SIDE as f32) as usize);
            image[line * SIDE + column]
        };
        let close = |got: [f32; 4], want: [f32; 3], what: &str| {
            assert!((0..3).all(|k| (got[k] - want[k]).abs() < 2e-3), "{what}: {got:?}, not {want:?}");
        };
        let shade = |emitters: Vec<crate::Emitter>| {
            shaded_at(&Snapshot { emitters, ..quad_scene() }, SIDE, SIDE).unwrap()
        };
        let image = shade(vec![
            still([-1., 0., 0.5], crate::BLEND_ADD, false),
            // Behind the quad, and the same square of the picture's other half.
            still([-1.5, 1.5, -0.5], crate::BLEND_ADD, false),
            still([1., 0., 0.5], crate::BLEND_ADD, false),
        ]);
        close(at(&image, -0.6, 0.0), [0.5 + 0.2 * 0.4, 0.5, 0.5], "added to the quad");
        close(at(&image, -0.6, 0.5), [0.5; 3], "the quad beside the particle");
        close(at(&image, -0.2, 0.0), [0.5; 3], "the quad past the particle's edge");
        close(at(&image, -0.6, 0.6), [0.5; 3], "a particle behind the quad is hidden");
        close(at(&image, 0.6, 0.0), [1.0 + 0.2 * 0.4, 1.0, 1.0], "added to the environment");
        let image = shade(vec![still([-1., 0., 0.5], crate::BLEND_OVER, false)]);
        close(at(&image, -0.6, 0.0), [0.2 * 0.4 + 0.5 * 0.6, 0.3, 0.3], "over the quad");
        // Two that cover, the nearer listed first: the farther is drawn
        // first within an emitter, but these are two emitters, drawn in
        // the order they are listed.
        let image = shade(vec![
            still([-1., 0., 0.5], crate::BLEND_OVER, false),
            still([-1., 0., 0.25], crate::BLEND_OVER, false),
        ]);
        let once = 0.08 + 0.5 * 0.6;
        close(at(&image, -0.6, 0.0), [0.08 + once * 0.6, 0.3 * 0.6, 0.3 * 0.6], "over, twice");
        // A soft one is all there at its centre and nearly gone at its edge.
        let image = shade(vec![still([-1., 0., 0.5], crate::BLEND_ADD, true)]);
        let (middle, edge) = (at(&image, -0.667, 0.0)[0] - 0.5, at(&image, -0.49, 0.0)[0] - 0.5);
        assert!((middle - 0.08).abs() < 1e-3, "a soft particle's middle adds {middle}");
        // The pixel at -0.49 has its middle at column 76.5 of 300, which
        // is 0.8833 of the way out: 1 - 0.8833^2 of it is left.
        let out = ((76.5f32 / 150. - 1.) + 2. / 3.) / 0.2;
        assert!((out - 0.8833).abs() < 1e-3);
        assert!((edge - 0.08 * (1.0 - out * out)).abs() < 1e-3, "a soft particle's edge adds {edge}");
    }

    #[test]
    fn extent_changes_the_pixel_count_and_keeps_the_view() {
        let scene = quad_scene();
        assert_eq!(frame(&scene).unwrap(), frame_at(&scene, WIDTH, HEIGHT).unwrap());
        for (w, h) in [(8usize, 8usize), (40, 20), (160, 120)] {
            let image = frame_at(&scene, w, h).unwrap();
            assert_eq!(image.len(), w * h);
            // The quad covers the left half of the view at every extent.
            for (i, px) in image.iter().enumerate() {
                let sky = px[0] == 1.0;
                assert_eq!(sky, i % w >= w / 2, "{w}x{h} pixel {i}: {px:?}");
            }
        }
        assert_eq!(frame_at(&scene, 0, 8), Err("invalid"));
        assert_eq!(frame_at(&scene, 8, MAX_EXTENT + 1), Err("invalid"));
    }

    #[test]
    fn a_spot_that_casts_shadows_is_kept_from_what_a_panel_hides_and_one_that_casts_none_is_not() {
        const SIDE: usize = 200;
        // A spot a metre and a half over the quad at (-1, 0), shining
        // down, and a panel 0.6 m square a metre under it: from the
        // light the panel hides the quad out to 0.45 m either way.
        let spot = |shadow: u32| crate::LightParams {
            spot: 1,
            direction: [0., 0., -1.],
            cone: [0.5, 0.6],
            shadow,
            ..lamp([-1., 0., 1.5], 60., 4.)
        };
        let panelled = |lights: Vec<crate::LightParams>| {
            let mut scene = quad_scene();
            scene.surfaces.push((
                MeshParams {
                    positions: vec![[-1.3, -0.3, 0.5], [-0.7, -0.3, 0.5], [-0.7, 0.3, 0.5], [-1.3, 0.3, 0.5]],
                    triangles: vec![[0, 1, 2], [0, 2, 3]],
                },
                PhysicalSurfaceParams { mesh: 2, reflectance: [0.5; 3] },
            ));
            scene.lights = lights;
            scene
        };
        let scene = panelled(Vec::new());
        let shade = |shadow: u32| shaded_at(&panelled(vec![spot(shadow)]), SIDE, SIDE).unwrap();
        let (through, kept) = (shade(0), shade(1));
        let seen = primary_at(&scene, SIDE, SIDE).unwrap();
        let (mut hidden, mut open, mut lit) = (0, 0, 0);
        for (pixel, _) in seen.iter().enumerate().filter(|(_, s)| matches!(s, Some((0, _)))) {
            // The quad's point (x, y, 0) is at (x / 2, y / 2) of the picture.
            let x = 4. * ((pixel % SIDE) as f32 + 0.5) / SIDE as f32 - 2.;
            let y = 2. - 4. * ((pixel / SIDE) as f32 + 0.5) / SIDE as f32;
            let reach = (x + 1.).abs().max(y.abs());
            if reach < 0.44 {
                hidden += 1;
                // The environment alone, and the light where it casts none.
                assert_eq!(kept[pixel][0], 0.5, "({x}, {y})");
                assert!(through[pixel][0] > 0.6, "({x}, {y}): {:?}", through[pixel]);
            } else if reach > 0.46 {
                open += 1;
                assert_eq!(kept[pixel], through[pixel], "({x}, {y})");
                lit += usize::from(kept[pixel][0] > 0.6);
            }
        }
        assert!(hidden > 100 && open > 5_000 && lit > 500, "{hidden} hidden, {open} open, {lit} lit");
        // The panel's own top faces the light with nothing between.
        let top: Vec<_> = seen.iter().enumerate().filter(|(_, s)| matches!(s, Some((1, _)))).map(|(pixel, _)| pixel).collect();
        assert!(top.len() > 100 && top.iter().all(|&pixel| kept[pixel] == through[pixel] && kept[pixel][0] > 0.6));
    }

    #[test]
    fn the_sun_lights_by_the_cosine_and_a_blocker_casts_an_exact_shadow() {
        let mut scene = quad_scene();
        // Sixty degrees off the quad's normal: half the irradiance arrives.
        let sun = crate::SunParams {
            direction: [0., 0.75f32.sqrt(), 0.5],
            irradiance: [2., 1., 0.],
        };
        scene.sun = Some(sun.clone());
        let (w, h) = (32, 32);
        let lit = shaded_at(&scene, w, h).unwrap();
        let pi = std::f32::consts::PI;
        let on_quad = lit[5 * w + 4];
        for (got, want) in on_quad.iter().zip([0.5 * (1. + 1. / pi), 0.5 * (1. + 0.5 / pi), 0.5]) {
            assert!((got - want).abs() < 1e-6, "{on_quad:?}");
        }
        assert_eq!(lit[5 * w + 28], [1., 1., 1., 1.]); // the environment, right of the quad

        // The path tracer agrees: one quad alone receives no bounced light.
        let traced = frame_at(&scene, w, h).unwrap();
        for (a, b) in traced.iter().zip(&lit) {
            assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4), "{a:?} {b:?}");
        }

        // A small panel between the sun and the quad shades part of it.
        scene.surfaces.push((
            MeshParams {
                positions: vec![[-1.6, 0.6, 0.5], [-0.4, 0.6, 0.5], [-0.4, 1.4, 0.5], [-1.6, 1.4, 0.5]],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            },
            PhysicalSurfaceParams { mesh: 2, reflectance: [0.5; 3] },
        ));
        let shadowed = shaded_at(&scene, w, h).unwrap();
        let seen = primary_at(&scene, w, h).unwrap();
        let on_floor = |px: &[f32; 4], lit: bool| {
            (px[0] - if lit { 0.5 * (1. + 1. / pi) } else { 0.5 }).abs() < 1e-6
        };
        let floor: Vec<_> =
            (0..w * h).filter(|i| matches!(seen[*i], Some((0, _)))).collect();
        let dark = floor.iter().filter(|i| on_floor(&shadowed[**i], false)).count();
        let bright = floor.iter().filter(|i| on_floor(&shadowed[**i], true)).count();
        assert_eq!(dark + bright, floor.len());
        assert!(dark > 20 && bright > 100, "{dark} dark, {bright} bright");
        // A sun below the quad's far side lights nothing the eye sees of it.
        scene.sun = Some(crate::SunParams { direction: [0., 0., -1.], ..sun });
        assert!(shaded_at(&scene, w, h).unwrap().iter().zip(&seen).all(|(px, s)| {
            s.is_none() || px[0] == 0.5
        }));
    }
}