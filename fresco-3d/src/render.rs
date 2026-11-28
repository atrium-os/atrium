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
}
fn nearest(tris: &[Triangle], o: V, d: V) -> Option<(&Triangle, f32)> {
    let mut best = f32::INFINITY;
    let mut hit = None;
    for t in tris {
        let h = cross(d, t.e2);
        let det = dot(t.e1, h);
        if det.abs() < 1e-8 {
            continue;
        }
        let s = sub(o, t.a);
        let u = dot(s, h) / det;
        if !(0.0..=1.0).contains(&u) {
            continue;
        }
        let q = cross(s, t.e1);
        let v = dot(d, q) / det;
        if v < 0.0 || u + v > 1.0 {
            continue;
        }
        let distance = dot(t.e2, q) / det;
        if distance > 1e-4 && distance < best {
            best = distance;
            hit = Some((t, distance));
        }
    }
    hit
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
    let (sin, cos) = (std::f32::consts::TAU * sample(key + 1)).sin_cos();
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
    let mut tris = Vec::new();
    for (m, s) in &snapshot.surfaces {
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
            });
        }
    }
    let c = &snapshot.camera;
    let env = snapshot.environment.radiance;
    let mut image = Vec::with_capacity(WIDTH * HEIGHT);
    for pixel in 0..WIDTH * HEIGHT {
        let u = ((pixel % WIDTH) as f32 + 0.5) / WIDTH as f32;
        let v = 1. - ((pixel / WIDTH) as f32 + 0.5) / HEIGHT as f32;
        let primary = unit(add(
            add(sub(c.lower_left, c.origin), scale(c.horizontal, u)),
            scale(c.vertical, v),
        ));
        let Some(first) = nearest(&tris, c.origin, primary) else {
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
                let key = ((pixel as u32 * SAMPLES + s) * 4 + bounce) * 2;
                dir = diffuse(n, key);
                hit = nearest(&tris, o, dir);
            }
        }
        let [r, g, b] = scale(total, 1. / SAMPLES as f32);
        image.push([r, g, b, 1.]);
    }
    Ok(image)
}
