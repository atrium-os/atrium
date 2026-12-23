//! The first pass against the reference renderer's primary rays, on whatever
//! Vulkan adapter this host has. Needs `sh shaders/build.sh` first.

use std::sync::Arc;
use std::time::Instant;

use fresco_3d::{
    primary_at, Geometry, GeometryParams, GeometrySurface, PhysicalCameraParams,
    PhysicalEnvironmentParams, PhysicalSurfaceParams, Snapshot,
};
use fresco_protocol::mesh::MeshParams;
use ludus_render::device::Device;
use ludus_render::vulkan::Vulkan;
use ludus_render::{Frame, Renderer, Shaders};

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
/// Pixels that may differ from the reference: those whose centre lies on a
/// silhouette or an intersection, where the two break the tie differently.
const TOLERATED: f64 = 0.0002;

fn spirv(name: &str) -> Vec<u32> {
    let path = format!("{}/shaders/{name}.spv", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}; run `sh ludus-render/shaders/build.sh`"));
    assert_eq!(bytes.len() % 4, 0);
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

fn renderer() -> Renderer<Vulkan> {
    let (vertex, fragment) = (spirv("visibility.vert"), spirv("visibility.frag"));
    let device = Vulkan::new(WIDTH as u32, HEIGHT as u32).expect("a Vulkan adapter");
    Renderer::new(device, &Shaders { visibility_vertex: &vertex, visibility_fragment: &fragment })
        .unwrap()
}

fn geometry(positions: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>) -> Arc<Geometry> {
    Arc::new(Geometry {
        declared: GeometryParams {
            vertices: positions.len() as u32,
            triangles: triangles.len() as u32,
            streams: 0,
        },
        asset: None,
        positions,
        triangles,
        normals: Vec::new(),
        uvs: Vec::new(),
    })
}

/// An `n` by `n` grid of quads over [-1, 1] squared, with height `z(x, y)`.
fn grid(n: u32, z: impl Fn(f32, f32) -> f32) -> Arc<Geometry> {
    let mut positions = Vec::new();
    for j in 0..=n {
        for i in 0..=n {
            let (x, y) = (i as f32 * 2.0 / n as f32 - 1.0, j as f32 * 2.0 / n as f32 - 1.0);
            positions.push([x, y, z(x, y)]);
        }
    }
    let mut triangles = Vec::new();
    for j in 0..n {
        for i in 0..n {
            let a = j * (n + 1) + i;
            triangles.push([a, a + 1, a + n + 2]);
            triangles.push([a, a + n + 2, a + n + 1]);
        }
    }
    geometry(positions, triangles)
}

fn sphere(rings: u32, segments: u32) -> Arc<Geometry> {
    let mut positions = Vec::new();
    for r in 0..=rings {
        let phi = std::f32::consts::PI * r as f32 / rings as f32;
        for s in 0..=segments {
            let theta = std::f32::consts::TAU * s as f32 / segments as f32;
            positions.push([phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin()]);
        }
    }
    let mut triangles = Vec::new();
    for r in 0..rings {
        for s in 0..segments {
            let a = r * (segments + 1) + s;
            let b = a + segments + 1;
            // The pole rows would repeat a vertex; skip those slivers.
            if r != 0 {
                triangles.push([a, b, a + 1]);
            }
            if r != rings - 1 {
                triangles.push([a + 1, b, b + 1]);
            }
        }
    }
    geometry(positions, triangles)
}

fn camera() -> PhysicalCameraParams {
    // Sixteen by nine, looking down -z from a little off the axis.
    PhysicalCameraParams {
        origin: [0.3, 0.2, 4.0],
        lower_left: [-1.6 + 0.3, -0.9 + 0.2, 2.0],
        horizontal: [3.2, 0.0, 0.0],
        vertical: [0.0, 1.8, 0.0],
    }
}

fn placed(geometry: &Arc<Geometry>, grey: f32, rows: Option<[[f32; 4]; 3]>) -> GeometrySurface {
    GeometrySurface {
        geometry: geometry.clone(),
        surface: PhysicalSurfaceParams { mesh: 0, reflectance: [grey, grey * 0.5, 1.0 - grey] },
        world_from_mesh: rows,
    }
}

fn scenes() -> Vec<(&'static str, Snapshot)> {
    let environment = || PhysicalEnvironmentParams { radiance: [0.9, 0.8, 0.7] };
    let small = MeshParams {
        positions: vec![[-0.5, -0.5, 1.0], [0.9, -0.4, 1.2], [0.7, 0.8, 0.8], [-0.6, 0.5, 1.5]],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
    };
    let wall = grid(8, |_, _| 0.0);
    let ball = sphere(96, 128);
    let waves = grid(256, |x, y| 0.3 * (7.0 * x).sin() * (5.0 * y).cos());
    vec![
        (
            "a small quad over a wall",
            Snapshot {
                surfaces: vec![(small, PhysicalSurfaceParams { mesh: 0, reflectance: [0.2, 0.6, 0.4] })],
                geometry: vec![placed(&wall, 0.7, Some([[2., 0., 0., 0.], [0., 1.2, 0., 0.], [0., 0., 1., -1.]]))],
                camera: camera(),
                environment: environment(),
            },
        ),
        (
            "one sphere placed five times",
            Snapshot {
                surfaces: Vec::new(),
                geometry: vec![
                    placed(&ball, 0.1, None),
                    placed(&ball, 0.3, Some([[0.5, 0., 0., 0.9], [0., 0.5, 0., 0.2], [0., 0., 0.5, 0.6]])),
                    placed(&ball, 0.5, Some([[1.5, 0., 0., -1.8], [0., 0.4, 0., -0.3], [0., 0., 0.8, -0.5]])),
                    placed(&ball, 0.7, Some([[0.6, 0.3, 0., 1.9], [-0.3, 0.6, 0., 0.9], [0., 0., 0.7, -2.]])),
                    placed(&ball, 0.9, Some([[0.3, 0., 0.2, -0.4], [0., 0.3, 0., 0.7], [-0.2, 0., 0.3, 1.4]])),
                ],
                camera: camera(),
                environment: environment(),
            },
        ),
        (
            "131,072 triangles of waves",
            Snapshot {
                surfaces: Vec::new(),
                geometry: vec![placed(&waves, 0.4, Some([[2.2, 0., 0., 0.], [0., 0.9, -0.9, 0.], [0., 0.9, 0.9, 0.]]))],
                camera: camera(),
                environment: environment(),
            },
        ),
    ]
}

/// Pixels where the frame and the reference disagree on what is seen, or
/// agree and differ in distance by more than a part in a thousand.
fn disagreements(frame: &Frame, reference: &[Option<(u32, f32)>]) -> usize {
    assert_eq!(frame.visibility.len(), reference.len());
    frame
        .visibility
        .iter()
        .zip(reference)
        .filter(|pair| match pair {
            (None, None) => false,
            (Some((a, da)), Some((b, db))) => a != b || (da - db).abs() > 1e-3 * db.max(1.0),
            _ => true,
        })
        .count()
}

#[test]
fn every_fixture_scene_sees_what_the_reference_sees() {
    let mut renderer = renderer();
    println!("adapter: {}", renderer.device().name());
    for (name, snapshot) in scenes() {
        let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
        let covered = reference.iter().flatten().count();
        assert!(covered > WIDTH * HEIGHT / 20, "{name}: the scene is barely in view");
        let placements = snapshot.surfaces.len() + snapshot.geometry.len();
        for p in 0..placements as u32 {
            assert!(reference.iter().flatten().any(|(id, _)| *id == p), "{name}: placement {p} unseen");
        }

        let mut times = Vec::new();
        let mut frame = renderer.render(&snapshot).unwrap();
        assert!(frame.uploaded_bytes > 0);
        for _ in 0..3 {
            let start = Instant::now();
            frame = renderer.render(&snapshot).unwrap();
            times.push(start.elapsed().as_secs_f64() * 1e3);
        }
        let wrong = disagreements(&frame, &reference);
        let share = wrong as f64 / reference.len() as f64;
        println!(
            "{name}: {covered} px covered, {wrong} disagree ({:.4}%), frame ms {:.1} {:.1} {:.1} (render and readback, not a product number)",
            share * 100.0, times[0], times[1], times[2]
        );
        assert!(share <= TOLERATED, "{name}: {wrong} pixels disagree");

        // Colour is the surface's reflectance under the environment, or the
        // environment itself, wherever the two agree on what is seen.
        let env = snapshot.environment.radiance;
        for (px, seen) in frame.colour.iter().zip(&frame.visibility) {
            let want = match seen {
                None => env,
                Some((id, _)) => {
                    let id = *id as usize;
                    let r = match id.checked_sub(snapshot.surfaces.len()) {
                        None => snapshot.surfaces[id].1.reflectance,
                        Some(g) => snapshot.geometry[g].surface.reflectance,
                    };
                    [r[0] * env[0], r[1] * env[1], r[2] * env[2]]
                }
            };
            assert_eq!(px[..3], want, "{name}");
        }
    }
}

#[test]
fn the_comparison_fails_when_the_camera_is_nudged() {
    let mut renderer = renderer();
    let (_, mut snapshot) = scenes().remove(1);
    let frame = renderer.render(&snapshot).unwrap();
    snapshot.camera.origin[0] += 0.02;
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let share = disagreements(&frame, &reference) as f64 / reference.len() as f64;
    assert!(share > 10.0 * TOLERATED, "a moved camera went unnoticed: {share}");
}

#[test]
fn held_geometry_is_not_sent_again_when_only_placements_change() {
    let mut renderer = renderer();
    let (_, mut snapshot) = scenes().remove(1);
    let first = renderer.render(&snapshot).unwrap();
    // One sphere's worth of bytes for five placements.
    let ball = &snapshot.geometry[0].geometry;
    let once = (ball.positions.len() * 12 + ball.triangles.len() * 12) as u64;
    assert_eq!(first.uploaded_bytes, once);

    snapshot.geometry[1].world_from_mesh = Some([[0.5, 0., 0., -0.9], [0., 0.5, 0., 0.5], [0., 0., 0.5, 0.6]]);
    snapshot.camera.origin[1] += 0.1;
    let moved = renderer.render(&snapshot).unwrap();
    assert_eq!(moved.uploaded_bytes, 0);
    assert_ne!(moved.visibility, first.visibility);
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    assert!(disagreements(&moved, &reference) as f64 <= TOLERATED * reference.len() as f64);

    // A scene that drops the sphere and places it again sends it again.
    let kept = snapshot.geometry.split_off(0);
    snapshot.geometry = vec![placed(&grid(4, |_, _| 0.0), 0.5, None)];
    renderer.render(&snapshot).unwrap();
    snapshot.geometry = kept;
    assert_eq!(renderer.render(&snapshot).unwrap().uploaded_bytes, once);
}
