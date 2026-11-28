//! Independent scalar reference. Intersect the plane, then test the three
//! oriented half-spaces. The GPU implementation is not used here.
use fresco_render_core::physical::PhysicalScene;

pub type Vec3 = [f64; 3];
pub const SAMPLES: u32 = 64;

pub fn add(a: Vec3, b: Vec3) -> Vec3 {
    std::array::from_fn(|i| a[i] + b[i])
}
pub fn sub(a: Vec3, b: Vec3) -> Vec3 {
    std::array::from_fn(|i| a[i] - b[i])
}
pub fn scale(a: Vec3, k: f64) -> Vec3 {
    a.map(|v| v * k)
}
pub fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
pub fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub fn unit(a: Vec3) -> Vec3 {
    scale(a, 1.0 / dot(a, a).sqrt())
}

struct Triangle {
    p: [Vec3; 3],
    normal: Vec3,
    surface: usize,
    reflectance: Vec3,
}

struct Hit {
    point: Vec3,
    normal: Vec3,
    surface: usize,
    reflectance: Vec3,
}

fn intersect(triangles: &[Triangle], origin: Vec3, direction: Vec3) -> Option<Hit> {
    let mut nearest = f64::INFINITY;
    let mut hit = None;
    for tri in triangles {
        let cosine = dot(tri.normal, direction);
        if cosine.abs() < 1e-12 {
            continue;
        }
        let t = dot(tri.normal, sub(tri.p[0], origin)) / cosine;
        if t <= 1e-4 || t >= nearest {
            continue;
        }
        let point = add(origin, scale(direction, t));
        if (0..3).any(|i| {
            let edge = sub(tri.p[(i + 1) % 3], tri.p[i]);
            dot(cross(edge, sub(point, tri.p[i])), tri.normal) < -1e-12
        }) {
            continue;
        }
        nearest = t;
        hit = Some(Hit {
            point,
            normal: if cosine < 0.0 {
                tri.normal
            } else {
                scale(tri.normal, -1.0)
            },
            surface: tri.surface,
            reflectance: tri.reflectance,
        });
    }
    hit
}

// The two references share the sampling sequence so each path can be
// compared at the same sample count without a statistical noise allowance.
fn uniform(mut value: u32) -> f64 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7feb352d);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846ca68b);
    value ^= value >> 16;
    f64::from(value >> 8) / 16_777_216.0
}

fn direction(normal: Vec3, key: u32) -> Vec3 {
    let u = uniform(key);
    let phi = std::f64::consts::TAU * uniform(key + 1);
    let axis = if normal[2].abs() < 0.9 {
        [0., 0., 1.]
    } else {
        [0., 1., 0.]
    };
    let tangent = unit(cross(axis, normal));
    let bitangent = cross(normal, tangent);
    add(
        add(
            scale(tangent, u.sqrt() * phi.cos()),
            scale(bitangent, u.sqrt() * phi.sin()),
        ),
        scale(normal, (1.0 - u).sqrt()),
    )
}

pub struct Frame {
    pub rgb: Vec<Vec3>,
    pub primary_surface: Vec<Option<usize>>,
    /// Count of samples per pixel that actually scattered from the floor to
    /// the panel and then escaped to the environment.
    pub lit_floor_panel_paths: Vec<u32>,
}

pub fn render(scene: &PhysicalScene, width: u32, height: u32, max_bounces: u32) -> Frame {
    let mut triangles = Vec::new();
    for (surface, item) in scene.surfaces.iter().enumerate() {
        for indices in &item.mesh.triangles {
            let p = indices.map(|i| item.mesh.positions[usize::from(i)].map(f64::from));
            triangles.push(Triangle {
                p,
                normal: unit(cross(sub(p[1], p[0]), sub(p[2], p[0]))),
                surface,
                reflectance: item.material.reflectance.map(f64::from),
            });
        }
    }
    let capacity = (width * height) as usize;
    let mut frame = Frame {
        rgb: Vec::with_capacity(capacity),
        primary_surface: Vec::with_capacity(capacity),
        lit_floor_panel_paths: Vec::with_capacity(capacity),
    };
    let c = &scene.camera;
    let origin = c.origin.map(f64::from);
    let light = scene.light.radiance.map(f64::from);
    for y in 0..height {
        for x in 0..width {
            let u = (f64::from(x) + 0.5) / f64::from(width);
            let v = 1.0 - (f64::from(y) + 0.5) / f64::from(height);
            let target = add(
                add(
                    c.lower_left.map(f64::from),
                    scale(c.horizontal.map(f64::from), u),
                ),
                scale(c.vertical.map(f64::from), v),
            );
            let primary_dir = unit(sub(target, origin));
            let primary = intersect(&triangles, origin, primary_dir);
            let on_floor = primary.as_ref().is_some_and(|h| h.surface == 0);
            frame
                .primary_surface
                .push(primary.as_ref().map(|h| h.surface));
            let mut sum = [0.0; 3];
            let mut panel_paths = 0;
            for s in 0..SAMPLES {
                let mut throughput = [1.0; 3];
                let mut secondary;
                let mut hit = primary.as_ref();
                let mut floor_to_panel = false;
                for depth in 0..=max_bounces {
                    let Some(h) = hit else {
                        sum = add(sum, std::array::from_fn(|i| throughput[i] * light[i]));
                        if floor_to_panel {
                            panel_paths += 1;
                        }
                        break;
                    };
                    if depth == max_bounces {
                        break;
                    }
                    if depth == 1 {
                        floor_to_panel = on_floor && h.surface == 1;
                    }
                    throughput = std::array::from_fn(|i| throughput[i] * h.reflectance[i]);
                    let key = (((y * width + x) * SAMPLES + s) * 4 + depth) * 2;
                    secondary = intersect(
                        &triangles,
                        add(h.point, scale(h.normal, 0.0002)),
                        direction(h.normal, key),
                    );
                    hit = secondary.as_ref();
                }
            }
            frame.rgb.push(scale(sum, 1.0 / f64::from(SAMPLES)));
            frame.lit_floor_panel_paths.push(panel_paths);
        }
    }
    frame
}
