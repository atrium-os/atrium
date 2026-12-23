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

    fn nearest(&self, o: V, d: V) -> Option<(&Triangle, f32)> {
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
                    if closer((distance, t), best) {
                        best = Some((distance, t));
                    }
                }
            }
        }
        best.map(|(distance, t)| (&self.tris[t], distance))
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

/// Every triangle of the scene in world space.
fn triangles(snapshot: &Snapshot) -> Result<Vec<Triangle>, &'static str> {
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
            });
        }
    }
    let first = u32::try_from(snapshot.surfaces.len()).map_err(|_| "capacity")?;
    for (placement, placed) in (first..).zip(&snapshot.geometry) {
        let g = &placed.geometry;
        let at = |i: u32| -> Option<V> {
            let [x, y, z] = *g.positions.get(i as usize)?;
            Some(match &placed.world_from_mesh {
                Some(rows) => rows.map(|[a, b, c, d]| a * x + b * y + c * z + d),
                None => [x, y, z],
            })
        };
        for idx in &g.triangles {
            let (Some(a), Some(b), Some(c)) = (at(idx[0]), at(idx[1]), at(idx[2])) else {
                return Err("invalid");
            };
            let (e1, e2) = (sub(b, a), sub(c, a));
            tris.push(Triangle { a, e1, e2, n: unit(cross(e1, e2)), r: placed.surface.reflectance, placement });
        }
    }
    Ok(tris)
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
    let accel = Accel::new(triangles(snapshot)?);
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
/// plane, so every extent shows the same field of view.
pub fn frame_at(
    snapshot: &Snapshot,
    width: usize,
    height: usize,
) -> Result<Vec<[f32; 4]>, &'static str> {
    if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
        return Err("invalid");
    }
    let accel = Accel::new(triangles(snapshot)?);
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
                o = add(add(o, scale(dir, t)), scale(n, 0.0002));
                throughput = mul(throughput, tri.r);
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
        Triangle { a, e1, e2, n: unit(cross(e1, e2)), r: [0.5; 3], placement: 0 }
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
            camera: PhysicalCameraParams {
                origin: [0., 0., 2.],
                lower_left: [-1., -1., 1.],
                horizontal: [2., 0., 0.],
                vertical: [0., 2., 0.],
            },
            environment: PhysicalEnvironmentParams { radiance: [1.; 3] },
        }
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
}
