//! The renderer against the reference renderer's primary rays and direct
//! lighting, on whatever Vulkan adapter this host has. Needs
//! `sh shaders/build.sh` first.

mod common;

use std::sync::Arc;
use std::time::Instant;

use fresco_3d::{
    primary_at, shaded_at, InBatch, SunParams, Texture, Geometry, GeometryParams, GeometrySurface, PhysicalCameraParams,
    PhysicalEnvironmentParams, PhysicalSurfaceParams, Snapshot,
};
use fresco_protocol::mesh::MeshParams;
use ludus_render::device::Device;
use ludus_render::vulkan::Vulkan;
use ludus_render::{Frame, Renderer};

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
/// Pixels that may differ from the reference: those whose centre lies on a
/// silhouette or an intersection, where the two break the tie differently.
const TOLERATED: f64 = 0.0002;


fn renderer() -> Renderer<Vulkan> {
    let files = ludus_render::ShaderFiles::read(&common::shaders())
        .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
    let device = Vulkan::new(WIDTH as u32, HEIGHT as u32).expect("a Vulkan adapter");
    common::adapter(&device.name());
    let shaders = files.shaders();
    Renderer::new(device, &shaders, 4096).unwrap()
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
        skin: Vec::new(),
        joints: 0,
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
        texture: None,
        batch: None,
        pose: None,
        stage: None,
        finish: None,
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
                sun: None,
                emitters: Vec::new(),
                lights: Vec::new(),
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
                sun: None,
                emitters: Vec::new(),
                lights: Vec::new(),
            },
        ),
        (
            "131,072 triangles of waves",
            Snapshot {
                surfaces: Vec::new(),
                geometry: vec![placed(&waves, 0.4, Some([[2.2, 0., 0., 0.], [0., 0.9, -0.9, 0.], [0., 0.9, 0.9, 0.]]))],
                camera: camera(),
                environment: environment(),
                sun: None,
                emitters: Vec::new(),
                lights: Vec::new(),
            },
        ),
    ]
}

/// Lit pixels that may differ from the reference by more than
/// `LIGHT_ERROR`: those within a texel or two of a shadow's edge, where a
/// shadow map is coarser than the reference's exact shadow rays.
const LIGHT_TOLERATED: f64 = 0.005;
/// The largest error in any colour channel that counts as agreement, as a
/// share of the brightest light in the scene.
const LIGHT_ERROR: f32 = 0.02;

/// A sun towards `d`, which need not be of length one.
fn sun(d: [f32; 3]) -> SunParams {
    let length = d.iter().map(|x| x * x).sum::<f32>().sqrt();
    SunParams { direction: d.map(|x| x / length), irradiance: [3.0, 2.8, 2.5] }
}

/// Of the pixels where both see the same placement, how many differ in
/// colour by more than the stated error, and how many the reference has in
/// the sun's shadow though they face it.
fn lighting(frame: &Frame, snapshot: &Snapshot) -> (usize, usize, usize) {
    let reference = shaded_at(snapshot, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    // The reference with no sun at all: a pixel it leaves unchanged is one
    // the sun does not reach, in shadow or facing away.
    let unshadowed = shaded_at(&Snapshot { sun: None, ..take(snapshot) }, WIDTH, HEIGHT).unwrap();
    let sun = snapshot.sun.as_ref().unwrap();
    let scale = (0..3)
        .map(|c| snapshot.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI)
        .fold(0.0, f32::max);
    let (mut compared, mut wrong, mut unlit) = (0, 0, 0);
    for i in 0..reference.len() {
        if seen[i].map(|s| s.0) != frame.visibility[i].map(|s| s.0) || seen[i].is_none() {
            continue;
        }
        compared += 1;
        if reference[i] == unshadowed[i] {
            unlit += 1;
        }
        let error = (0..3)
            .map(|c| (frame.colour[i][c] - reference[i][c]).abs())
            .fold(0.0, f32::max);
        if error > LIGHT_ERROR * scale {
            wrong += 1;
        }
    }
    (compared, wrong, unlit)
}

#[test]
fn sunlit_scenes_match_the_reference_lighting_and_its_shadows() {
    let _alone = common::alone();
    let mut renderer = renderer();
    // Placed for the first scene so that the quad's shadow falls on the wall
    // beside it, where the eye can see it; lower over the others.
    let suns = [[0.7, 0.1, 1.0], [0.5, 0.7, 0.6], [0.5, 0.7, 0.6]];
    for ((name, mut snapshot), towards) in scenes().into_iter().zip(suns) {
        snapshot.sun = Some(sun(towards));
        let mut times = Vec::new();
        let mut frame = renderer.render(&snapshot).unwrap();
        for _ in 0..3 {
            let start = Instant::now();
            frame = renderer.render(&snapshot).unwrap();
            times.push(start.elapsed().as_secs_f64() * 1e3);
        }
        let (compared, wrong, unlit) = lighting(&frame, &snapshot);
        let share = wrong as f64 / compared as f64;
        println!(
            "{name}, sunlit: {compared} px compared, {unlit} not reached by the sun, {wrong} differ ({:.3}%), frame ms {:.1} {:.1} {:.1} (two passes and readback, not a product number)",
            share * 100.0, times[0], times[1], times[2]
        );
        // Each scene must have both sunlit and unlit surface in view, or it
        // says nothing about shadows.
        assert!(unlit > compared / 50 && unlit < compared * 49 / 50, "{name}: {unlit} of {compared}");
        assert!(share <= LIGHT_TOLERATED, "{name}: {wrong} of {compared} pixels differ");

        // The comparison notices a sun that has moved a few degrees, and one
        // that casts no shadow.
        let nudged = [towards[0] + 0.15, towards[1] - 0.1, towards[2]];
        let mut moved = Snapshot { sun: Some(sun(nudged)), ..take(&snapshot) };
        let (compared, wrong, _) = lighting(&frame, &moved);
        assert!(wrong as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "{name}: a moved sun went unnoticed");
        moved.sun = None;
        let flat = renderer.render(&moved).unwrap();
        let (compared, wrong, _) = lighting(&flat, &snapshot);
        assert!(wrong as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "{name}: a missing sun went unnoticed");
    }
}

/// A unit square in x and y with UVs running across it once, top left first.
fn card() -> Arc<Geometry> {
    Arc::new(Geometry {
        declared: GeometryParams { vertices: 4, triangles: 2, streams: fresco_3d::HAS_UVS },
        asset: None,
        positions: vec![[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        normals: Vec::new(),
        uvs: vec![[0., 1.], [1., 1.], [1., 0.], [0., 0.]],
        skin: Vec::new(),
        joints: 0,
    })
}

/// A texture of `side` texels a side whose colour varies smoothly and whose
/// corner block is a different colour in each quadrant, so that a flipped or
/// swapped axis shows.
fn painted(side: u32, tint: [f32; 3]) -> Arc<Texture> {
    let mut rgba = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let (u, v) = (x as f32 / side as f32, y as f32 / side as f32);
            let stripe = if (x / 8 + y / 8) % 2 == 0 { 1.0 } else { 0.55 };
            let quadrant = [if u < 0.5 { 1.0 } else { 0.4 }, if v < 0.5 { 1.0 } else { 0.4 }, 0.5 + 0.5 * u];
            for c in 0..3 {
                rgba.push((255.0 * stripe * quadrant[c] * tint[c]) as u8);
            }
            rgba.push(255);
        }
    }
    Arc::new(Texture { width: side, height: side, rgba, asset: [0; 32] })
}

fn textured_scene(texture: &Arc<Texture>) -> Snapshot {
    let card = card();
    let place = |rows: [[f32; 4]; 3], reflectance: [f32; 3], texture: Option<&Arc<Texture>>| {
        GeometrySurface {
            geometry: card.clone(),
            surface: PhysicalSurfaceParams { mesh: 0, reflectance },
            world_from_mesh: Some(rows),
            texture: texture.cloned(),
            batch: None,
        pose: None,
        stage: None,
        finish: None,
        }
    };
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            // A wall facing the eye, a floor running away from it so that the
            // texture is seen at a slant, and a plain card casting a shadow
            // across both.
            place([[1.8, 0., 0., 0.], [0., 1.0, 0., 0.3], [0., 0., 1., -1.5]], [1.0, 0.9, 0.8], Some(texture)),
            place([[1.8, 0., 0., 0.], [0., 0., 1., -0.7], [0., -1.6, 0., 0.1]], [0.8, 0.8, 0.8], Some(texture)),
            place([[0.7, 0., 0., 0.6], [0., 0.7, 0., 0.0], [0., 0., 1., 0.2]], [0.7, 0.2, 0.2], None),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.3, 0.3, 0.35] },
        sun: Some(sun([0.9, 0.6, 0.3])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

#[test]
fn textured_surfaces_match_the_reference_in_light_and_shadow() {
    let _alone = common::alone();
    let mut renderer = renderer();
    let texture = painted(256, [1.0, 1.0, 1.0]);
    let snapshot = textured_scene(&texture);
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    for p in 0..3 {
        assert!(reference.iter().flatten().any(|(id, _)| *id == p), "placement {p} unseen");
    }

    let first = renderer.render(&snapshot).unwrap();
    // The card's vertices and indices once, and the texture once.
    assert_eq!(first.uploaded_bytes, 4 * 32 + 2 * 12 + 256 * 256 * 4);
    let mut times = Vec::new();
    let mut frame = first;
    for _ in 0..3 {
        let start = Instant::now();
        frame = renderer.render(&snapshot).unwrap();
        times.push(start.elapsed().as_secs_f64() * 1e3);
        assert_eq!(frame.uploaded_bytes, 0);
    }
    let visible = disagreements(&frame, &reference);
    assert!(visible as f64 <= TOLERATED * reference.len() as f64, "{visible} pixels see differently");
    let (compared, wrong, unlit) = lighting(&frame, &snapshot);
    println!(
        "textured wall and floor: {compared} px compared, {unlit} not reached by the sun, {wrong} differ ({:.3}%), frame ms {:.1} {:.1} {:.1} (two passes and readback, not a product number)",
        wrong as f64 / compared as f64 * 100.0, times[0], times[1], times[2]
    );
    // A few thousand pixels of shadow across the textures, or the scene
    // says nothing about texturing in shadow.
    assert!(unlit > 2000, "{unlit} pixels unlit");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");

    // The comparison notices the wrong texture, and a texture turned over.
    let other = textured_scene(&painted(256, [1.0, 0.8, 1.0]));
    let (compared, wrong, _) = lighting(&frame, &other);
    assert!(wrong as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "a tinted texture went unnoticed");
    let mut turned = (*texture).clone();
    let rows: Vec<&[u8]> = turned.rgba.chunks(256 * 4).rev().collect();
    turned.rgba = rows.concat();
    let (compared, wrong, _) = lighting(&frame, &textured_scene(&Arc::new(turned)));
    assert!(wrong as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "a flipped texture went unnoticed");

    // A scene with another texture, and its own copy of the card, sends
    // both and gives the old ones back.
    let swapped = renderer.render(&other).unwrap();
    assert_eq!(swapped.uploaded_bytes, 4 * 32 + 2 * 12 + 256 * 256 * 4);
    let (compared, wrong, _) = lighting(&swapped, &other);
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64);
}

/// A copy of a snapshot, which holds no `Clone` of its own.
fn take(s: &Snapshot) -> Snapshot {
    Snapshot {
        surfaces: s.surfaces.clone(),
        geometry: s
            .geometry
            .iter()
            .map(|g| GeometrySurface {
                geometry: g.geometry.clone(),
                surface: g.surface.clone(),
                world_from_mesh: g.world_from_mesh,
                texture: g.texture.clone(),
                batch: g.batch,
                pose: g.pose.clone(),
                stage: g.stage.clone(),
                finish: g.finish.clone(),
            })
            .collect(),
        camera: s.camera.clone(),
        environment: s.environment.clone(),
        sun: s.sun.clone(),
        emitters: s.emitters.clone(),
        lights: s.lights.clone(),
    }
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

/// The disagreements that are not a matter of which side of an outline a
/// pixel's centre fell: a pixel that sees an object the reference sees in
/// none of the eight pixels around it either, or the same object at a
/// depth the reference sees it at in none of them, give or take that
/// face's change of depth over a pixel there. A correct rasteriser has
/// none, whatever its edge rule.
/// A fault that moves an object by one pixel is not counted here: the
/// count of all disagreements and the tolerance asserted on it see that.
fn off_outlines(frame: &Frame, reference: &[Option<(u32, f32)>]) -> usize {
    let (wide, high) = (WIDTH as i64, HEIGHT as i64);
    let mut count = 0;
    for (at, pair) in frame.visibility.iter().zip(reference).enumerate() {
        let seen = match pair {
            (None, None) => continue,
            (Some((a, da)), Some((b, db))) if a == b && (da - db).abs() <= 1e-3 * db.max(1.0) => continue,
            (seen, reference) => (*seen, seen.map(|s| s.0) == reference.map(|r| r.0)),
        };
        // Beside an outline the pixel sees what the reference sees in a
        // pixel around it. An outline is also where one object is seen
        // at two depths, as through a hole cut in its own front: there
        // the depth must be a neighbour's too.
        let (seen, same_object) = seen;
        let id_at = |x: i64, y: i64| -> Option<Option<(u32, f32)>> {
            ((0..wide).contains(&x) && (0..high).contains(&y)).then(|| reference[(y * wide + x) as usize])
        };
        let around = |x: i64, y: i64| (-1..=1).flat_map(move |dy| (-1..=1).map(move |dx| (x + dx, y + dy)));
        // How much the reference's depth of one face changes from a
        // pixel to the next, about the pixel (nx, ny): a face seen
        // aslant is not at its neighbour's depth, but within that.
        let slope = |nx: i64, ny: i64, id: u32, depth: f32| {
            around(nx, ny)
                .filter_map(|(mx, my)| id_at(mx, my).flatten())
                .filter(|(other, further)| *other == id && (further - depth).abs() < 0.05 * depth)
                .fold(0.0f32, |most, (_, further)| most.max((further - depth).abs()))
        };
        let (x, y) = (at as i64 % wide, at as i64 / wide);
        let near = around(x, y).any(|(nx, ny)| match (seen, id_at(nx, ny)) {
            (None, Some(None)) => true,
            (Some((a, da)), Some(Some((b, db)))) => {
                a == b && (!same_object || (da - db).abs() <= 1e-3 * db.max(1.0) + 1.5 * slope(nx, ny, b, db))
            }
            _ => false,
        });
        if !near {
            count += 1;
        }
    }
    count
}

/// Where a frame and the reference disagree, for whoever reads a failure:
/// how many pixels see another object and how many the same one at
/// another depth, the box around them, and the pairs seen most.
fn disagreeing(frame: &Frame, reference: &[Option<(u32, f32)>]) -> String {
    let (mut other, mut deep, mut worst) = (0usize, 0usize, 0.0f32);
    let (mut low, mut high) = ([usize::MAX; 2], [0usize; 2]);
    let mut pairs = std::collections::BTreeMap::<(i64, i64), usize>::new();
    for (at, pair) in frame.visibility.iter().zip(reference).enumerate() {
        let (seen, wanted) = match pair {
            (None, None) => continue,
            (Some((a, da)), Some((b, db))) if a == b => {
                let off = (da - db).abs() / db.max(1.0);
                if off <= 1e-3 {
                    continue;
                }
                deep += 1;
                worst = worst.max(off);
                (i64::from(*a), i64::from(*b))
            }
            // -1: nothing is seen there.
            (a, b) => (a.map_or(-1, |v| i64::from(v.0)), b.map_or(-1, |v| i64::from(v.0))),
        };
        if seen != wanted {
            other += 1;
        }
        *pairs.entry((seen, wanted)).or_default() += 1;
        let xy = [at % WIDTH, at / WIDTH];
        for c in 0..2 {
            low[c] = low[c].min(xy[c]);
            high[c] = high[c].max(xy[c]);
        }
    }
    let mut most: Vec<_> = pairs.iter().map(|(pair, n)| (*n, *pair)).collect();
    most.sort_unstable_by(|a, b| b.cmp(a));
    most.truncate(6);
    format!(
        "{other} px see another object, {deep} the same one at another depth (worst {worst:.4} of it); in x {}..={} y {}..={}; {} pairs of (seen, wanted), the most: {most:?}",
        low[0], high[0], low[1], high[1], pairs.len()
    )
}

#[test]
fn every_fixture_scene_sees_what_the_reference_sees() {
    let _alone = common::alone();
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
    let _alone = common::alone();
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
    let _alone = common::alone();
    let mut renderer = renderer();
    let (_, mut snapshot) = scenes().remove(1);
    let first = renderer.render(&snapshot).unwrap();
    // One sphere's worth of bytes for five placements.
    let ball = &snapshot.geometry[0].geometry;
    let once = (ball.positions.len() * 32 + ball.triangles.len() * 12) as u64;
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

#[test]
fn a_frame_read_back_as_shown_is_the_drawn_colour_encoded_and_nothing_else() {
    let _alone = common::alone();
    use ludus_render::device::Readback;
    let mut renderer = renderer();
    let (_, snapshot) = scenes().remove(1);
    let drawn = renderer.render(&snapshot).unwrap();
    assert!(drawn.shown.is_empty());
    let mut expected = Vec::new();
    ludus_render::display::encode(&drawn.colour, &mut expected).unwrap();
    // Not one flat colour: a conversion that did nothing would pass otherwise.
    assert!(expected.chunks_exact(4).any(|px| px != &expected[..4]));

    renderer.set_readback(Readback::Shown);
    let shown = renderer.render(&snapshot).unwrap();
    assert!(shown.colour.is_empty() && shown.visibility.is_empty());
    assert_eq!(shown.shown.len(), expected.len());
    // The device's rounding of the sRGB curve may differ from the host's
    // by one step, never more; alpha is opaque.
    let worst = shown.shown.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
    // What a failure looks like, for the log: how many bytes are off and a few of them.
    let off: Vec<(usize, u8, u8)> = shown.shown.iter().zip(&expected).enumerate()
        .filter(|(_, (a, b))| a.abs_diff(**b) > 1).map(|(i, (a, b))| (i, *a, *b)).collect();
    println!("shown-diff: worst {worst}, {} of {} bytes off by more than one; first (index, shown, expected): {:?}",
             off.len(), expected.len(), &off[..off.len().min(8)]);
    assert!(worst <= 1, "shown bytes differ from the encoded colour by {worst}");
    assert!(shown.shown.chunks_exact(4).all(|px| px[3] == 255));

    // And back: a check after shown frames reads everything again.
    renderer.set_readback(Readback::Check);
    let again = renderer.render(&snapshot).unwrap();
    assert_eq!(again.visibility, drawn.visibility);
    assert!(again.shown.is_empty());
}

/// A frame only shown keeps one of a scene pass's targets, the shown
/// colour or, for the show pass, the colour: whatever kinds of surface
/// are in it and whichever was drawn before it, it is the frame a check
/// draws, encoded.
#[test]
fn every_kind_of_surface_is_shown_as_a_check_draws_it() {
    let _alone = common::alone();
    use ludus_render::device::Readback;
    let (arm, wall) = (arm(), grid(8, |_, _| 0.0));
    let fore = turn(0.9, 0., false);
    let steel = |mut scene: Snapshot| {
        for placed in scene.geometry.iter_mut().skip(1) {
            placed.finish = Some(finish(1.0, 0.4));
        }
        scene
    };
    let arms = || arms(&arm, &wall, [REST, fore, after(&fore, &turn(-0.6, 0.8, true))]);
    let cases = [
        ("finishes", finished_scene()),
        ("finishes, cut out and blended", sheer_scene().0),
        ("a batch", crowd(6)),
        ("a batch with a finish", steel(crowd(6))),
        ("bent arms", arms()),
        ("bent arms with a finish", steel(arms())),
        ("a stage of a game's own", toon_ball(TOON)),
        ("a stage of a game's own behind glass", glazed(toon_ball(TOON))),
        // The same without the stage: were the stage passed over, the
        // two pictures would be one.
        ("the ball behind glass without its stage", glazed(plain_ball())),
    ];
    let mut renderer = renderer();
    let mut before: Vec<u8> = Vec::new();
    // Twice over: the second time each follows a frame of the other sort.
    for (name, scene) in cases.iter().chain(&cases) {
        renderer.set_readback(Readback::Shown);
        let shown = renderer.render(scene).unwrap().shown;
        renderer.set_readback(Readback::Check);
        let mut expected = Vec::new();
        ludus_render::display::encode(&renderer.render(scene).unwrap().colour, &mut expected).unwrap();
        assert_eq!(shown.len(), expected.len());
        let worst = shown.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(worst <= Some(1), "{name}: shown bytes differ from the encoded colour by {worst:?}");
        assert_ne!(shown, before, "{name}: the frame before it");
        before = shown;
    }
}

/// A measurement names its longest frames and says which made pipelines.
#[test]
fn a_measurement_names_the_frame_its_pipelines_were_made_in() {
    let _alone = common::alone();
    let mut renderer = renderer();
    renderer.set_readback(ludus_render::device::Readback::Shown);
    assert!(renderer.longest().is_none());
    renderer.time_parts();
    let (_, snapshot) = scenes().remove(1);
    for _ in 0..5 {
        renderer.render(&snapshot).unwrap();
    }
    let (frames, longest) = renderer.longest().unwrap();
    assert_eq!((frames, longest.len()), (5, 3));
    assert!(longest.windows(2).all(|two| two[0].micros >= two[1].micros), "{longest:?}");
    // A device that masks targets apart makes more for a shown frame, and
    // one that does not makes none; either way only in the first.
    assert!(longest.iter().all(|one| one.made == 0 || one.frame == 1), "{longest:?}");
    common::say(&format!("longest: {longest:?}"));
}

/// The first frame of a scene makes every pipeline its later frames draw
/// with, and nothing makes one that no frame draws with: not opening the
/// renderer, not a way of keeping a pass's targets that is never asked for.
#[test]
fn a_first_frame_makes_what_later_frames_draw_with_and_nothing_else() {
    let _alone = common::alone();
    use ludus_render::device::{Device, Readback};
    let mut renderer = renderer();
    assert_eq!(renderer.device().pipelines_made(), 0, "a renderer that drew nothing made pipelines");
    renderer.set_readback(Readback::Shown);
    // Two grey meshes under a sun: the scene's, the depth pre-pass's, and the shadow's.
    let texture = painted(64, [1.0; 3]);
    let mut snapshot = Snapshot { emitters: Vec::new(), ..fountain(0.0, &texture) };
    let plain = renderer.render(&snapshot).unwrap().shown;
    assert_eq!(renderer.device().pipelines_made(), 3);
    // Two sources before their first particle: the pass keeps the colour
    // and not the shown bytes, and each blending and the show are made.
    snapshot = fountain(0.0, &texture);
    for emitter in &mut snapshot.emitters {
        emitter.params.age = 0.0;
        emitter.params.rate = 0.0;
    }
    let live = |s: &Snapshot| fresco_3d::sprayed(s.emitters.iter().map(|e| &e.params), &s.camera).iter().map(Vec::len).sum::<usize>();
    assert_eq!(live(&snapshot), 0);
    let before = renderer.render(&snapshot).unwrap().shown;
    let made = renderer.device().pipelines_made();
    assert!((6..=7).contains(&made), "{made} pipelines");
    let worst = plain.iter().zip(&before).map(|(a, b)| a.abs_diff(*b)).max();
    assert!(plain.len() == before.len() && worst <= Some(1), "sources with no particle changed the frame by {worst:?}");
    // The first particles make none.
    let spraying = fountain(1.0, &texture);
    assert!(live(&spraying) > 100);
    assert_ne!(renderer.render(&spraying).unwrap().shown, before);
    assert_eq!(renderer.device().pipelines_made(), made, "the first particles made pipelines in their frame");
}

/// A measurement submits the copies apart from their pass; the frame read
/// is the same frame, and every part of every frame is counted.
#[test]
fn a_timed_frame_is_the_same_frame_and_each_part_is_counted() {
    let _alone = common::alone();
    use ludus_render::device::Readback;
    let mut renderer = renderer();
    let (_, snapshot) = scenes().remove(1);
    assert!(renderer.parts().is_none());
    renderer.set_readback(Readback::Shown);
    let plain = renderer.render(&snapshot).unwrap();
    renderer.time_parts();
    let timed = [renderer.render(&snapshot).unwrap(), renderer.render(&snapshot).unwrap()];
    assert!(timed.iter().all(|frame| frame.shown == plain.shown));
    // The first frame shown made its pipelines; these two made none.
    let (frames, longest) = renderer.longest().unwrap();
    assert_eq!((frames, longest.len()), (2, 2));
    assert!(longest[0].micros >= longest[1].micros && longest.iter().all(|frame| frame.made == 0));
    let [shadow, scene, copy, read] = renderer.parts().unwrap();
    // The sun did not move, so the shadow map is not drawn again.
    assert!(shadow.0 <= 2, "{shadow:?}");
    assert_eq!([scene.0, copy.0, read.0], [2, 2, 2]);
    // A check read with the timers on still has its colour and visibility.
    renderer.set_readback(Readback::Check);
    let check = renderer.render(&snapshot).unwrap();
    assert!(!check.colour.is_empty() && check.shown.is_empty());
    assert_eq!(renderer.longest().unwrap().0, 3);
    assert_eq!(check.visibility.len(), check.colour.len());
}

/// The shadow map is kept while its pass would read the same and drawn
/// again when anything the pass reads has changed. A frame over a kept map
/// is the frame over a drawn one, and a frame over a map drawn again has
/// the reference's shadows, which one over a stale map would not. (One
/// renderer throughout: the check is of this renderer's own map.)
#[test]
fn the_shadow_map_is_kept_only_while_its_pass_would_read_the_same() {
    let _alone = common::alone();
    // How many pixels are lit unlike the reference, within the tolerance or not.
    let unlike = |frame: &Frame, snapshot: &Snapshot| {
        let (compared, wrong, _) = lighting(frame, snapshot);
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
        wrong
    };
    let mut renderer = renderer();
    let (_, mut snapshot) = scenes().remove(1);
    snapshot.sun = Some(sun([0.5, 0.7, 0.6]));

    // A new renderer (a new device, a map of another side) holds no map.
    let first = renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.shadow_passes(), (1, 0));
    let again = renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.shadow_passes(), (1, 1));
    assert!(again.colour == first.colour);
    assert!(again.visibility == first.visibility);

    // The eye alone moving reads the same map.
    snapshot.camera.origin[1] += 0.1;
    let looked = renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.shadow_passes(), (1, 2));
    unlike(&looked, &snapshot);

    let mut drawn = 1;
    let mut redrawn = |renderer: &mut Renderer<Vulkan>, snapshot: &Snapshot, what: &str| {
        let frame = renderer.render(snapshot).unwrap();
        drawn += 1;
        assert_eq!(renderer.shadow_passes().0, drawn, "{what}: the map was kept");
        unlike(&frame, snapshot);
        // And kept again once it has been drawn for this, to the same frame.
        let kept = renderer.render(snapshot).unwrap();
        assert_eq!(renderer.shadow_passes().0, drawn, "{what}: drawn twice");
        assert!(kept.colour == frame.colour, "{what}: a kept frame differs");
        frame
    };

    // A caster moved, inside the bounds of the rest. The frame before it
    // moved is not within the tolerance of the reference now: a map left
    // as it was would show.
    snapshot.geometry[1].world_from_mesh = Some([[0.5, 0., 0., 0.8], [0., 0.5, 0., 0.3], [0., 0., 0.5, 0.6]]);
    let moved = redrawn(&mut renderer, &snapshot, "a caster moved");
    assert!(moved.colour != looked.colour, "the frame did not change");
    // The sun moved.
    snapshot.sun = Some(sun([0.6, 0.6, 0.6]));
    redrawn(&mut renderer, &snapshot, "the sun moved");
    // A caster's mesh has other contents within the same bounds.
    let mut dented: Geometry = (*snapshot.geometry[1].geometry).clone();
    let before = bounds(&dented.positions);
    // A hole: every position stays, so the bounds do.
    dented.triangles.truncate(dented.triangles.len() / 2);
    assert_eq!(bounds(&dented.positions), before);
    snapshot.geometry[1].geometry = Arc::new(dented);
    redrawn(&mut renderer, &snapshot, "a mesh changed");
    // A caster removed, and one added.
    let taken = snapshot.geometry.remove(2);
    redrawn(&mut renderer, &snapshot, "a caster removed");
    snapshot.geometry.push(taken);
    redrawn(&mut renderer, &snapshot, "a caster added");
}

fn bounds(positions: &[[f32; 3]]) -> [[f32; 3]; 2] {
    let mut b = [[f32::INFINITY; 3], [f32::NEG_INFINITY; 3]];
    for p in positions {
        for a in 0..3 {
            b[0][a] = b[0][a].min(p[a]);
            b[1][a] = b[1][a].max(p[a]);
        }
    }
    b
}

/// A level far wider than the eye can see: the map holds what is near the
/// eye, so its texels stay small, and a thing outside the view and nearer
/// the sun than the map's window still casts into it.
#[test]
fn a_wide_level_is_shadowed_as_finely_as_a_small_one_near_the_eye() {
    let _alone = common::alone();
    let mut renderer = renderer();
    let (_, mut snapshot) = scenes().remove(1);
    let towards = [0.5, 0.7, 0.6];
    snapshot.sun = Some(sun(towards));
    // A wall a hundred metres across behind the spheres.
    snapshot.geometry.push(placed(&grid(8, |_, _| 0.0), 0.5, Some([[50., 0., 0., 0.], [0., 50., 0., 0.], [0., 0., 1., -3.]])));
    let without = shaded_at(&snapshot, WIDTH, HEIGHT).unwrap();
    // A sheet thirty metres towards the sun: out of the eye's sight, and
    // nearer the sun than the map's window reaches.
    let d = snapshot.sun.as_ref().unwrap().direction;
    snapshot.geometry.push(placed(
        &grid(2, |_, _| 0.0),
        0.5,
        Some([[1.5, 0., 0., 30. * d[0]], [0., 1.5, 0., 30. * d[1]], [0., 0., 1., 30. * d[2] - 1.]]),
    ));
    // And a long strip slanting down from sixty metres towards the sun to
    // just before the wall: its triangles run from far outside the window
    // into the middle of it, and its shadow lies across what the eye sees.
    let with_sheet = shaded_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let across = {
        let n = (d[0] * d[0] + d[1] * d[1]).sqrt();
        [d[1] / n, -d[0] / n, 0.0]
    };
    let long: [f32; 3] = std::array::from_fn(|i| 30.0 * d[i] + 2.0 * across[i]);
    let wide: [f32; 3] = [-0.4 * d[1], 0.4 * d[0], 0.3];
    let foot = [0.2, 0.0, -2.6];
    snapshot.geometry.push(placed(
        &grid(2, |_, _| 0.0),
        0.5,
        Some(std::array::from_fn(|i| [long[i], wide[i], 0.0, foot[i] + long[i]])),
    ));
    let frame = renderer.render(&snapshot).unwrap();
    // The same with everything in one map, as a level this wide was drawn
    // before: too coarse, which is what the fitted map is for.
    renderer.set_shadow_distance(None);
    let coarse = renderer.render(&snapshot).unwrap();
    let reference = shaded_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let sheet_shadows = with_sheet.iter().zip(&without).filter(|(a, b)| a != b).count();
    assert!(sheet_shadows > 2000, "the sheet shadows only {sheet_shadows} pixels the eye sees");
    let strip_shadows = reference.iter().zip(&with_sheet).filter(|(a, b)| a != b).count();
    assert!(strip_shadows > 2000, "the strip shadows only {strip_shadows} pixels the eye sees");

    let sun = snapshot.sun.as_ref().unwrap();
    let scale = (0..3)
        .map(|c| snapshot.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI)
        .fold(0.0, f32::max);
    let reach = ludus_render::SHADOW_DISTANCE as f32;
    let (mut compared, mut wrong, mut coarsely_wrong, mut strip_wrong) = (0usize, 0usize, 0usize, 0usize);
    for i in 0..reference.len() {
        let (Some(here), Some(there)) = (frame.visibility[i], seen[i]) else { continue };
        // Shadows fade out over the last tenth of their reach; the
        // reference's do not, so only what is nearer is compared.
        if here.0 != there.0 || here.1 >= 0.9 * reach {
            continue;
        }
        compared += 1;
        let error = (0..3).map(|c| (frame.colour[i][c] - reference[i][c]).abs()).fold(0.0, f32::max);
        wrong += usize::from(error > LIGHT_ERROR * scale);
        // Lit where only the strip shadows it: light let through the strip.
        strip_wrong += usize::from(error > LIGHT_ERROR * scale && reference[i] != with_sheet[i] && frame.colour[i][0] > reference[i][0]);
        let error = (0..3).map(|c| (coarse.colour[i][c] - reference[i][c]).abs()).fold(0.0, f32::max);
        coarsely_wrong += usize::from(error > LIGHT_ERROR * scale);
    }
    println!(
        "a wall of 100 m and a sheet out of sight: {compared} px compared, {wrong} differ ({:.3}%), {coarsely_wrong} with everything in one map ({:.3}%), the sheet shadows {sheet_shadows} and the strip {strip_shadows}, with {strip_wrong} lit through it",
        100.0 * wrong as f64 / compared as f64,
        100.0 * coarsely_wrong as f64 / compared as f64
    );
    assert!(coarsely_wrong as f64 > LIGHT_TOLERATED * compared as f64);
    assert!(compared > WIDTH * HEIGHT / 2);
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    // About 550 pixels at the strip's shadow's edge are lit by the map's
    // coarseness. A strip whose far corners were flattened onto the map's
    // near end, instead of the map reaching out to them, let light through
    // nearly three times as many.
    assert!(strip_wrong <= 800, "{strip_wrong} pixels in the strip's shadow are lit");

    // The map stays as it is while the eye moves a hair: of two such
    // moves at most one can cross a texel's edge.
    renderer.set_shadow_distance(Some(reach));
    renderer.render(&snapshot).unwrap();
    let (_, kept) = renderer.shadow_passes();
    for _ in 0..2 {
        snapshot.camera.origin[0] += 1e-5;
        snapshot.camera.lower_left[0] += 1e-5;
        renderer.render(&snapshot).unwrap();
    }
    assert!(renderer.shadow_passes().1 > kept, "the map was drawn again for each hair's breadth");

    // Past the first map's reach the sun's further maps take over. With
    // six metres the wall seven metres off is in the second, which
    // reaches to eighteen: coarser, and still the reference's shadows.
    renderer.set_shadow_distance(Some(6.0));
    let passes = renderer.shadow_passes().0;
    let second = renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.shadow_passes().0 - passes, 3, "three maps of the sun were drawn");
    let wall = 5;
    let past = |reach: f32, frame: &Frame| -> Vec<usize> {
        (0..frame.colour.len()).filter(|&i| frame.visibility[i].is_some_and(|(id, far)| id == wall && far >= reach) && seen[i].is_some_and(|(id, _)| id == wall)).collect()
    };
    let far = past(6.0, &second);
    assert!(far.len() > WIDTH * HEIGHT / 4);
    let off = |frame: &Frame, i: usize| (0..3).map(|c| (frame.colour[i][c] - reference[i][c]).abs()).fold(0.0, f32::max) > LIGHT_ERROR * scale;
    let (wrong_far, shadowed) = (far.iter().filter(|&&i| off(&second, i)).count(), far.iter().filter(|&&i| reference[i] != without[i]).count());
    println!("the wall past six metres, by the second map: {wrong_far} of {} px differ, {shadowed} of them in a shadow", far.len());
    assert!(shadowed > 2000, "nothing on the wall past the first map is in shadow: {shadowed}");
    assert!(wrong_far as f64 <= LIGHT_TOLERATED * far.len() as f64, "{wrong_far} of {} pixels differ past the first map", far.len());

    // Shadows reach only so far: ten times the shadow distance. With
    // half a metre the wall is past the last map: lit evenly, as its
    // brightest part was before.
    renderer.set_shadow_distance(Some(0.5));
    let short = renderer.render(&snapshot).unwrap();
    let on_the_wall = |frame: &Frame| -> Vec<[f32; 4]> { past(6.0, &short).into_iter().map(|i| frame.colour[i]).collect() };
    let (far, before) = (on_the_wall(&short), on_the_wall(&frame));
    assert!(far.len() > WIDTH * HEIGHT / 4);
    let brightest = before.iter().map(|c| c[0]).fold(0.0, f32::max);
    assert!(before.iter().any(|c| c[0] < 0.9 * brightest), "nothing on the wall was in shadow to begin with");
    assert!(far.iter().all(|c| (c[0] - brightest).abs() <= 1e-3 * brightest), "a shadow past its reach");
}

/// A level wide only by what lies behind the eye: the first map holds what
/// is near and fades out, the further ones are made empty and nothing is
/// drawn into them, and nothing the eye sees is lit as if it lay past the
/// first.
#[test]
fn what_lies_far_behind_the_eye_draws_no_further_map_and_changes_nothing_seen() {
    let _alone = common::alone();
    let (_, mut snapshot) = scenes().remove(1);
    snapshot.sun = Some(sun([0.5, 0.7, 0.6]));
    let behind = snapshot.camera.origin[2] + 100.0;
    snapshot.geometry.push(placed(&grid(2, |_, _| 0.0), 0.5, Some([[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., behind]])));
    let mut renderer = renderer();
    let frame = renderer.render(&snapshot).unwrap();
    // The first map drawn, and the two further ones made, each empty.
    assert_eq!(renderer.shadow_passes(), (3, 0));
    // Something moves out there: a map drawn for it would be drawn again.
    snapshot.geometry.last_mut().unwrap().world_from_mesh.as_mut().unwrap()[1][3] += 1.0;
    let again = renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.shadow_passes(), (3, 1));
    assert!(again.colour == frame.colour);
    let (compared, wrong, unlit) = lighting(&frame, &snapshot);
    println!("a thing 100 m behind the eye: {compared} px compared, {unlit} not reached by the sun, {wrong} differ");
    assert!(compared > WIDTH * HEIGHT / 10 && unlit > 1000);
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
}

/// A floor four hundred metres long with boards standing on it near, at
/// forty metres and at a hundred and twenty: each is shadowed by the map
/// of the sun that holds it, and where one map hands over to the next.
#[test]
fn boards_far_down_a_long_floor_cast_the_references_shadows_by_the_suns_further_maps() {
    let _alone = common::alone();
    let (_, mut snapshot) = scenes().remove(1);
    // The sun low on the right: shadows lie across the floor to the left.
    snapshot.sun = Some(sun([0.8, 0.6, 0.05]));
    snapshot.geometry.truncate(0);
    // The floor, four metres under the eye's height, from the eye away.
    snapshot.geometry.push(placed(&grid(8, |_, _| 0.0), 0.5, Some([[60., 0., 0., 0.], [0., 0., 1., -4.], [0., -200., 0., -196.]])));
    for (number, away) in [6.0f32, 14.0, 19.0, 30.0, 40.0, 57.0, 80.0, 120.0, 170.0].into_iter().enumerate() {
        // Taller the further off, right of the middle, edge on to the eye
        // and broadside to the sun.
        let size = 0.8 + away / 8.0;
        let aside = 0.4 + away / 10.0 + (number % 2) as f32 * away / 30.0;
        snapshot.geometry.push(placed(&grid(2, |_, _| 0.0), 0.5, Some([[0., 0., 1., aside], [0., size, 0., size - 4.], [0.5 * size, 0., 0., 4. - away]])));
    }
    let mut renderer = renderer();
    let frame = renderer.render(&snapshot).unwrap();
    let passes = renderer.shadow_passes();
    // With the first map alone, as before the further ones: past its
    // reach nothing is shadowed.
    renderer.set_shadow_distance(Some(2.0));
    let short = renderer.render(&snapshot).unwrap();
    drop(renderer);
    let reference = shaded_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    // The reference of the floor with no board on it: what a shadow changes.
    let mut flat = take(&snapshot);
    flat.geometry.truncate(1);
    let unshadowed = shaded_at(&flat, WIDTH, HEIGHT).unwrap();
    // And the reference with the sun a few degrees round: where shadows
    // would lie if a map were drawn or read by a matrix a little wrong.
    let mut skewed = take(&snapshot);
    skewed.sun = Some(sun([0.8, 0.6, 0.12]));
    let skewed = shaded_at(&skewed, WIDTH, HEIGHT).unwrap();
    let mut askew = [0usize; 4];
    let sun = snapshot.sun.as_ref().unwrap();
    let scale = (0..3).map(|c| snapshot.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI).fold(0.0, f32::max);
    let reach = ludus_render::SHADOW_DISTANCE as f32;
    // By distance from the eye: within the first map, the second, the
    // third, and past them all.
    let ends = [0.0, reach, 3.0 * reach, 10.0 * reach, f32::MAX];
    let mut bands = [[0usize; 4]; 4];
    for i in 0..reference.len() {
        let (Some(here), Some(there)) = (frame.visibility[i], seen[i]) else { continue };
        if here.0 != there.0 || there.0 != 0 {
            continue;
        }
        let band = (0..4).find(|&b| here.1 < ends[b + 1]).unwrap();
        let off = |frame: &Frame| (0..3).map(|c| (frame.colour[i][c] - reference[i][c]).abs()).fold(0.0, f32::max) > LIGHT_ERROR * scale;
        bands[band][0] += 1;
        bands[band][1] += usize::from(reference[i] != unshadowed[i]);
        bands[band][2] += usize::from(off(&frame));
        bands[band][3] += usize::from(off(&short));
        askew[band] += usize::from((0..3).map(|c| (frame.colour[i][c] - skewed[i][c]).abs()).fold(0.0, f32::max) > LIGHT_ERROR * scale);
    }
    common::say(&format!(
        "a long floor, by map (px, in a board's shadow, differ, differ with two metres of shadow): {bands:?}; differ from a sun a few degrees round: {askew:?}; map passes {passes:?}"
    ));
    assert_eq!(passes.0, 3, "three maps of the sun");
    for (band, [seen, shadowed, wrong, short]) in bands.iter().enumerate().take(3) {
        assert!(*shadowed > 250, "map {band}: only {shadowed} pixels of the floor are in a board's shadow");
        // The same allowance for every map: a wider one would pass
        // shadows a few degrees out of place in the furthest.
        let allowed = LIGHT_TOLERATED * *seen as f64 + 50.0;
        assert!(*wrong as f64 <= allowed, "map {band}: {wrong} of {seen} pixels differ");
        // The wider allowance still tells shadows a little out of place.
        assert!(askew[band] as f64 > 3.0 * allowed, "map {band}: shadows a few degrees round would pass: {} against {allowed}", askew[band]);
        assert!(band == 0 || *short > 4 * *wrong + 100, "map {band}: its shadows are there with two metres of shadow too: {short}");
    }
}

/// The same scene with every mesh given normals: at each vertex, the way
/// from the mesh's own origin to it. A ball's are then its true ones, and
/// a block or an arm is lit as if it were rounded. A mesh placed many
/// times stays one mesh.
fn rounded(snapshot: &Snapshot) -> Snapshot {
    let mut made = std::collections::HashMap::new();
    let mut out = take(snapshot);
    for placed in &mut out.geometry {
        let key = Arc::as_ptr(&placed.geometry) as usize;
        let source = placed.geometry.clone();
        placed.geometry = made
            .entry(key)
            .or_insert_with(|| {
                let normals = source
                    .positions
                    .iter()
                    .map(|p| {
                        let long = p.iter().map(|x| x * x).sum::<f32>().sqrt();
                        if long > 0.0 { p.map(|x| x / long) } else { [0.0, 0.0, 1.0] }
                    })
                    .collect();
                let mut declared = source.declared.clone();
                declared.streams |= fresco_3d::HAS_NORMALS;
                Arc::new(Geometry { declared, normals, ..(*source).clone() })
            })
            .clone();
    }
    out
}

#[test]
fn meshes_with_normals_are_lit_by_them_blended_as_the_reference_lights_them() {
    let _alone = common::alone();
    let (arm, wall) = (arm(), grid(8, |_, _| 0.0));
    let fore = turn(0.9, 0., false);
    let mut balls = scenes().swap_remove(1).1;
    balls.sun = Some(sun([0.5, 0.7, 0.6]));
    // Coarse, so that a ball's facets show where it is lit flat.
    let coarse = sphere(8, 12);
    for placed in &mut balls.geometry {
        placed.geometry = coarse.clone();
    }
    // Placed plainly and under rows that stretch and shear, as rows of a
    // batch, and under a pose.
    let cases = [
        ("five balls", balls),
        ("a batch of blocks", crowd(6)),
        ("two bent arms", arms(&arm, &wall, [REST, fore, after(&fore, &turn(-0.6, 0.8, true))])),
    ];
    for (name, flat) in cases {
        let smooth = rounded(&flat);
        let mut renderer = renderer();
        let frame = renderer.render(&smooth).unwrap();
        let (compared, wrong, unlit) = lighting(&frame, &smooth);
        // The same meshes without normals, to see that the normals are
        // what lit the first: a renderer that ignored them would draw this.
        let plain = renderer.render(&flat).unwrap();
        drop(renderer);
        let changed = frame
            .colour
            .iter()
            .zip(&plain.colour)
            .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.05))
            .count();
        common::say(&format!(
            "{name}, by their normals: {compared} px compared, {unlit} not reached by the sun, {wrong} differ, {changed} px unlike the flat mesh's"
        ));
        assert!(compared > WIDTH * HEIGHT / 4, "{name}: {compared} compared");
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} of {compared} pixels differ");
        assert!(changed > 2000, "{name}: only {changed} pixels are lit unlike the flat mesh");
    }
}

#[test]
fn a_normal_of_nothing_and_a_placement_squashed_flat_put_nothing_unreal_in_a_frame() {
    let _alone = common::alone();
    let mut balls = scenes().swap_remove(1).1;
    balls.sun = Some(sun([0.5, 0.7, 0.6]));
    let coarse = sphere(8, 12);
    // Every normal zero: the mesh says it has normals and gives none.
    let mut declared = coarse.declared.clone();
    declared.streams |= fresco_3d::HAS_NORMALS;
    let none = Arc::new(Geometry { declared, normals: vec![[0.0; 3]; coarse.positions.len()], ..(*coarse).clone() });
    let flat = Snapshot { geometry: balls.geometry.iter().map(|p| GeometrySurface { geometry: coarse.clone(), ..p.clone() }).collect(), ..take(&balls) };
    let zeroed = Snapshot { geometry: balls.geometry.iter().map(|p| GeometrySurface { geometry: none.clone(), ..p.clone() }).collect(), ..take(&balls) };
    // Real normals under rows that squash one axis, then all three, to
    // almost nothing: the second moves every normal out of range.
    let mut squashed = rounded(&flat);
    squashed.geometry[1].world_from_mesh = Some([[0.5, 0., 0., 0.9], [0., 0.5, 0., 0.2], [0., 0., 1e-30, 0.6]]);
    squashed.geometry[2].world_from_mesh = Some([[1e-12, 0., 0., -1.8], [0., 1e-12, 0., -0.3], [0., 0., 1e-12, -0.5]]);
    let mut renderer = renderer();
    let plain = renderer.render(&flat).unwrap();
    let frame = renderer.render(&zeroed).unwrap();
    let unlike = frame.colour.iter().zip(&plain.colour).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 1e-4)).count();
    assert_eq!(unlike, 0, "a mesh whose normals are all zero is not drawn flat");
    let frame = renderer.render(&squashed).unwrap();
    drop(renderer);
    let unreal = frame.colour.iter().flatten().filter(|x| !x.is_finite()).count();
    assert_eq!(unreal, 0, "a squashed placement put numbers that are not finite in the frame");
    let reference = shaded_at(&squashed, WIDTH, HEIGHT).unwrap();
    assert!(reference.iter().flatten().all(|x| x.is_finite()), "the reference's frame has numbers that are not finite");
    let (compared, wrong, _) = lighting(&frame, &squashed);
    common::say(&format!("squashed placements: {compared} px compared, {wrong} differ, none unreal"));
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
}

/// A wall and, over it, `side` by `side` small blocks as one batch (node 9),
/// each with its own turn, height and tint.
fn crowd(side: u32) -> Snapshot {
    let block = geometry(
        (0..8).map(|c| [0, 1, 2].map(|a| if c >> a & 1 == 1 { 0.5 } else { -0.5 })).collect(),
        vec![
            [0, 2, 1], [1, 2, 3], [4, 5, 6], [5, 7, 6], [0, 1, 4], [1, 5, 4],
            [2, 6, 3], [3, 6, 7], [0, 4, 2], [2, 4, 6], [1, 3, 5], [3, 7, 5],
        ],
    );
    let base = [0.9, 0.8, 0.7];
    let mut placements = vec![placed(&grid(8, |_, _| 0.0), 0.6, Some([[4., 0., 0., 0.], [0., 4., 0., 0.], [0., 0., 1., 0.]]))];
    for row in 0..side * side {
        let (x, y) = ((row % side) as f32, (row / side) as f32);
        let step = 2.4 / side as f32;
        let (sin, cos) = (row as f32 * 0.37).sin_cos();
        let size = step * 0.45;
        let tint = [(row * 37 % 256) as u8, (255 - row * 11 % 200) as u8, (row * 91 % 256) as u8, 255];
        placements.push(GeometrySurface {
            geometry: block.clone(),
            surface: PhysicalSurfaceParams {
                mesh: 0,
                reflectance: std::array::from_fn(|c| base[c] * f32::from(tint[c]) / 255.0),
            },
            world_from_mesh: Some([
                [size * cos, -size * sin, 0., -1.2 + step * (x + 0.5)],
                [size * sin, size * cos, 0., -1.2 + step * (y + 0.5)],
                [0., 0., size, 1.0 + 0.3 * (row as f32 * 0.61).sin()],
            ]),
            pose: None,
            stage: None,
            finish: None,
            texture: None,
            batch: Some(InBatch { node: 9, row, base, tint }),
        });
    }
    Snapshot {
        surfaces: vec![],
        geometry: placements,
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.9, 0.8, 0.7] },
        sun: Some(sun([0.5, 0.3, 1.0])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

/// The same scene with every row a model of its own.
fn apart(s: &Snapshot) -> Snapshot {
    let mut s = take(s);
    for placement in &mut s.geometry {
        placement.batch = None;
    }
    s
}

#[test]
fn a_batch_is_seen_lit_and_shadowed_as_its_rows_placed_one_by_one() {
    let _alone = common::alone();
    let mut renderer = renderer();
    // As many blocks as leave the shadows' edges within what the lighting
    // comparison tolerates: drawn one by one they differ by the same count.
    let mut snapshot = crowd(24);
    let rows = 24 * 24;
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let in_view = (1..=rows).filter(|id| reference.iter().flatten().any(|(seen, _)| seen == id)).count();
    assert!(in_view > rows as usize * 9 / 10, "only {in_view} rows are in view");

    let first = renderer.render(&snapshot).unwrap();
    // The wall, one block and the rows: nothing a row more.
    let wall = &snapshot.geometry[0].geometry;
    let block = &snapshot.geometry[1].geometry;
    let meshes = ((wall.positions.len() + block.positions.len()) * 32
        + (wall.triangles.len() + block.triangles.len()) * 12) as u64;
    assert_eq!(first.uploaded_bytes, meshes + u64::from(rows) * 52);
    let wrong = disagreements(&first, &reference);
    let (compared, differ, unlit) = lighting(&first, &snapshot);
    println!(
        "a batch of {rows}: {in_view} rows in view, {wrong} px disagree ({:.4}%), {compared} compared, {unlit} unlit, {differ} differ ({:.3}%)",
        wrong as f64 * 100.0 / reference.len() as f64,
        differ as f64 * 100.0 / compared as f64
    );
    common::say(&format!("a batch of {rows} disagrees: {}", disagreeing(&first, &reference)));
    assert!(wrong as f64 <= TOLERATED * reference.len() as f64, "{wrong} pixels disagree");
    assert!(unlit > compared / 50 && unlit < compared * 49 / 50, "{unlit} of {compared}");
    assert!(differ as f64 <= LIGHT_TOLERATED * compared as f64, "{differ} of {compared} pixels differ");

    // Drawn one model at a time, the picture is the same one.
    let one_by_one = renderer.render(&apart(&snapshot)).unwrap();
    let other = first.visibility.iter().zip(&one_by_one.visibility).filter(|(a, b)| a.map(|v| v.0) != b.map(|v| v.0)).count();
    assert!(other as f64 <= TOLERATED * reference.len() as f64, "{other} pixels see another placement");
    let back = renderer.render(&snapshot).unwrap();
    assert_eq!(back.uploaded_bytes, u64::from(rows) * 52, "the rows left with their batch");

    // Nothing changed: nothing sent. One row moved and tinted: that row
    // alone is sent, and what is seen, its colour and its shadow follow.
    assert_eq!(renderer.render(&snapshot).unwrap().uploaded_bytes, 0);
    let moved = &mut snapshot.geometry[1 + 500];
    let rows_of = moved.world_from_mesh.as_mut().unwrap();
    rows_of[0][3] += 0.5;
    rows_of[2][3] = 2.2;
    let tint = [255, 20, 20, 255];
    moved.batch.as_mut().unwrap().tint = tint;
    moved.surface.reflectance = [0.9, 0.8 * 20.0 / 255.0, 0.7 * 20.0 / 255.0];
    let after = renderer.render(&snapshot).unwrap();
    assert_eq!(after.uploaded_bytes, 52);
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    assert!(reference.iter().flatten().filter(|(id, _)| *id == 501).count() > 50, "the moved row is out of view");
    let wrong = disagreements(&after, &reference);
    assert!(wrong as f64 <= TOLERATED * reference.len() as f64, "after a row moved, {wrong} pixels disagree");
    let (compared, differ, _) = lighting(&after, &snapshot);
    assert!(differ as f64 <= LIGHT_TOLERATED * compared as f64, "after a row moved, {differ} of {compared} differ");
    // A row moved inside the batch's box leaves every draw's constants as
    // they were: only the rows differ, and the kept shadow map must not
    // survive that. A renderer that never saw the earlier rows says what
    // the frame should be.
    let inside = &mut snapshot.geometry[1 + 300].world_from_mesh.as_mut().unwrap();
    inside[0][3] += 0.04;
    inside[2][3] = if inside[2][3] > 1.0 { 0.85 } else { 1.15 };
    let kept = renderer.render(&snapshot).unwrap();
    assert_eq!(kept.uploaded_bytes, 52);
    // The first is closed before the second is opened: a GPU may give one
    // client at a time its graphics queue.
    drop(renderer);
    let mut renderer = self::renderer();
    let fresh = renderer.render(&snapshot).unwrap();
    let apart = |a: &Frame, b: &Frame| {
        a.colour.iter().zip(&b.colour).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > LIGHT_ERROR)).count()
    };
    let differ = apart(&kept, &fresh);
    assert!(differ <= 8, "{differ} pixels are lit by rows that have gone");
    assert!(apart(&after, &fresh) > 200, "the row's move is too small to show");
    // The comparison does notice a row left where it was.
    let stale = disagreements(&back, &reference);
    assert!(stale as f64 > 5.0 * TOLERATED * reference.len() as f64, "a row that stayed went unnoticed ({stale})");
    let (compared, differ, _) = lighting(&back, &snapshot);
    println!("the frame before the move against the scene after it: {differ} of {compared} differ in light");
}

/// A batch with parts of the draw left out, for narrowing a fault of a
/// driver: each arm is compared with the reference of the same scene.
/// The environment says what to leave out; with nothing set it is the
/// crowd of 576 with its sun, drawn as it always is.
///   LUDUS_PROBE_SIDE=N        N by N blocks (24; 100 is ten thousand)
///   LUDUS_PROBE_ROWS=A,B,...  only the first A rows, then the first B, ...
///   LUDUS_PROBE_NO_SUN=1      no sun: no shadow pass, no shadow lookup
///   LUDUS_PROBE_NO_WALL=1     no wall: the batch alone in the pass
///   LUDUS_PROBE_ONE_A_DRAW=1  one draw an instance, by its first instance
///   LUDUS_PROBE_APART=1       each row a model of its own (no rows at all)
#[test]
fn a_batch_with_parts_left_out_is_seen_as_the_reference_sees_it() {
    let _alone = common::alone();
    let set = |name: &str| std::env::var(name).is_ok_and(|v| v == "1");
    let side: u32 = std::env::var("LUDUS_PROBE_SIDE").ok().map_or(24, |v| v.parse().expect("LUDUS_PROBE_SIDE"));
    assert!((1..=100).contains(&side), "LUDUS_PROBE_SIDE takes 1 to 100");
    let all = side * side;
    let counts: Vec<u32> = match std::env::var("LUDUS_PROBE_ROWS") {
        Ok(list) => list.split(',').map(|n| n.parse().expect("LUDUS_PROBE_ROWS")).collect(),
        Err(_) => vec![all],
    };
    let (no_sun, no_wall) = (set("LUDUS_PROBE_NO_SUN"), set("LUDUS_PROBE_NO_WALL"));
    let (one_a_draw, apart_rows) = (set("LUDUS_PROBE_ONE_A_DRAW"), set("LUDUS_PROBE_APART"));
    let mut worst = 0;
    for rows in counts {
        assert!((1..=all).contains(&rows), "LUDUS_PROBE_ROWS takes 1 to {all}");
        let mut snapshot = crowd(side);
        snapshot.geometry.truncate(1 + rows as usize);
        if no_wall {
            snapshot.geometry.remove(0);
        }
        if no_sun {
            snapshot.sun = None;
        }
        if apart_rows {
            snapshot = apart(&snapshot);
        }
        let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
        let mut renderer = renderer();
        renderer.device_mut().one_instance_a_draw = one_a_draw;
        // Twice: the second frame uploads nothing and draws the same.
        let first = renderer.render(&snapshot).unwrap();
        let again = renderer.render(&snapshot).unwrap();
        assert_eq!(again.uploaded_bytes, 0);
        let switches = format!(
            "probe side {side} rows {rows} no-sun {} no-wall {} one-a-draw {} apart {}",
            u8::from(no_sun), u8::from(no_wall), u8::from(one_a_draw), u8::from(apart_rows)
        );
        for (which, frame) in [("first", &first), ("again", &again)] {
            let wrong = disagreements(frame, &reference);
            let real = off_outlines(frame, &reference);
            common::say(&format!(
                "{switches}: {which} frame {real} px wrong off outlines, {wrong} px disagree in all: {}",
                disagreeing(frame, &reference)
            ));
            worst = worst.max(wrong);
        }
        // One device at a time.
        drop(renderer);
    }
    assert!(worst as f64 <= TOLERATED * (WIDTH * HEIGHT) as f64, "{worst} pixels disagree");
}

#[test]
fn ten_thousand_crates_in_one_batch_are_seen_as_the_reference_sees_them() {
    let _alone = common::alone();
    let mut renderer = renderer();
    let mut snapshot = crowd(100);
    snapshot.sun = None;
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let in_view = (1..=10_000).filter(|id| reference.iter().flatten().any(|(seen, _)| seen == id)).count();
    assert!(in_view > 9_000, "only {in_view} crates are in view");

    let first = renderer.render(&snapshot).unwrap();
    let wall = &snapshot.geometry[0].geometry;
    let meshes = ((wall.positions.len() + 8) * 32 + (wall.triangles.len() + 12) * 12) as u64;
    assert_eq!(first.uploaded_bytes, meshes + 10_000 * 52, "one crate's mesh and 52 bytes a crate");
    let mut times = Vec::new();
    let mut frame = first;
    for _ in 0..3 {
        let start = Instant::now();
        frame = renderer.render(&snapshot).unwrap();
        times.push(start.elapsed().as_secs_f64() * 1e3);
        assert_eq!(frame.uploaded_bytes, 0);
    }
    let wrong = disagreements(&frame, &reference);
    println!(
        "10,000 crates: {in_view} in view, {wrong} px disagree ({:.4}%), frame ms {:.1} {:.1} {:.1} (render and readback, not a product number)",
        wrong as f64 * 100.0 / reference.len() as f64, times[0], times[1], times[2]
    );
    common::say(&format!("10,000 crates disagree: {}", disagreeing(&frame, &reference)));
    assert!(wrong as f64 <= TOLERATED * reference.len() as f64, "{wrong} pixels disagree");
    // Each crate is its own tint over the material's colour.
    let env = snapshot.environment.radiance;
    for (px, seen) in frame.colour.iter().zip(&frame.visibility) {
        if let Some((id, _)) = seen {
            let r = snapshot.geometry[*id as usize].surface.reflectance;
            let want = [r[0] * env[0], r[1] * env[1], r[2] * env[2]];
            assert!((0..3).all(|c| (px[c] - want[c]).abs() <= 1e-6), "placement {id}: {px:?} for {want:?}");
        }
    }

    // One crate in ten thousand moves: its row is all that is sent.
    snapshot.geometry[1 + 5_050].world_from_mesh.as_mut().unwrap()[2][3] = 2.0;
    let moved = renderer.render(&snapshot).unwrap();
    assert_eq!(moved.uploaded_bytes, 52);
    let reference = primary_at(&snapshot, WIDTH, HEIGHT).unwrap();
    let wrong = disagreements(&moved, &reference);
    assert!(wrong as f64 <= TOLERATED * reference.len() as f64, "after a crate moved, {wrong} pixels disagree");
    assert!(disagreements(&frame, &reference) > 20, "a crate that stayed went unnoticed");
}

type Rows = [[f32; 4]; 3];

const REST: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

/// `a` after `b`.
fn after(a: &Rows, b: &Rows) -> Rows {
    std::array::from_fn(|i| {
        std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum::<f32>() + if j == 3 { a[i][3] } else { 0. })
    })
}

/// A turn of `degrees` about the axis through `[at, 0, 0]` along y, or
/// along z: positive towards the eye for y.
fn turn(degrees: f32, at: f32, about_z: bool) -> Rows {
    let (s, c) = degrees.to_radians().sin_cos();
    if about_z {
        [[c, -s, 0., at - c * at], [s, c, 0., -s * at], [0., 0., 1., 0.]]
    } else {
        [[c, 0., -s, at - c * at], [0., 1., 0., 0.], [s, 0., c, -s * at]]
    }
}

/// An arm along x from -1.2 to 1.2, 0.3 thick, in rings a tenth apart: its
/// shoulder end held by joint 0, the rest by joint 1 with the two blended
/// across the elbow at x = 0, and the last of it, past x = 0.7, by joint 2.
fn arm() -> Arc<Geometry> {
    const RINGS: u32 = 24;
    let (mut positions, mut skin, mut triangles) = (Vec::new(), Vec::new(), Vec::new());
    for ring in 0..=RINGS {
        let x = -1.2 + 2.4 * ring as f32 / RINGS as f32;
        let hand = (255.0 * ((x - 0.7) / 0.2).clamp(0., 1.)).round() as u8;
        let fore = (f32::from(255 - hand) * ((x + 0.3) / 0.6).clamp(0., 1.)).round() as u8;
        for (y, z) in [(-0.15, -0.15), (0.15, -0.15), (0.15, 0.15), (-0.15, 0.15)] {
            positions.push([x, y, z]);
            skin.push([0, 1, 2, 0, 255 - hand - fore, fore, hand, 0]);
        }
        if ring > 0 {
            let (a, b) = ((ring - 1) * 4, ring * 4);
            for side in 0..4 {
                let next = (side + 1) % 4;
                triangles.push([a + side, a + next, b + next]);
                triangles.push([a + side, b + next, b + side]);
            }
        }
    }
    let end = RINGS * 4;
    triangles.extend([[0, 2, 1], [0, 3, 2], [end, end + 1, end + 2], [end, end + 2, end + 3]]);
    Arc::new(Geometry {
        declared: GeometryParams {
            vertices: positions.len() as u32,
            triangles: triangles.len() as u32,
            streams: fresco_3d::HAS_SKIN,
        },
        asset: None,
        positions,
        triangles,
        normals: Vec::new(),
        uvs: Vec::new(),
        skin,
        joints: 3,
    })
}

/// Two arms over a wall under one pose, the second smaller and lower, with
/// the elbow and the wrist turned as given.
fn arms(arm: &Arc<Geometry>, wall: &Arc<Geometry>, joints: [Rows; 3]) -> Snapshot {
    let pose = Arc::new(fresco_3d::Pose { declared: fresco_3d::PoseParams { joints: 3 }, joints: joints.to_vec() });
    let posed = |grey: f32, rows: Rows| GeometrySurface { pose: Some((7, pose.clone())), ..placed(arm, grey, Some(rows)) };
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            placed(wall, 0.7, Some([[3., 0., 0., 0.], [0., 2., 0., 0.], [0., 0., 1., -0.4]])),
            posed(0.8, [[1., 0., 0., -0.3], [0., 1., 0., 0.7], [0., 0., 1., 0.3]]),
            posed(0.3, [[0.6, 0., 0., 0.4], [0., 0.6, 0., -0.7], [0., 0., 0.6, 0.2]]),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.9, 0.8, 0.7] },
        sun: Some(sun([0.5, 0.7, 0.6])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

#[test]
fn a_jointed_arm_is_seen_lit_and_shadowed_as_the_reference_poses_it() {
    let _alone = common::alone();
    let mut renderer = renderer();
    let (arm, wall) = (arm(), grid(8, |_, _| 0.0));
    let bent = |elbow: f32, wrist: f32| {
        let fore = turn(elbow, 0., false);
        [REST, fore, after(&fore, &turn(wrist, 0.8, true))]
    };
    let compare = |name: &str, frame: &Frame, snapshot: &Snapshot| {
        let reference = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
        for id in [1, 2] {
            let seen = reference.iter().flatten().filter(|(seen, _)| *seen == id).count();
            assert!(seen > 2000, "{name}: only {seen} pixels of arm {id} are in view");
        }
        let wrong = disagreements(frame, &reference);
        let (compared, differ, unlit) = lighting(frame, snapshot);
        println!(
            "{name}: {wrong} px disagree ({:.4}%), {compared} compared, {unlit} unlit, {differ} differ ({:.3}%)",
            wrong as f64 * 100.0 / reference.len() as f64,
            differ as f64 * 100.0 / compared as f64
        );
        assert!(wrong as f64 <= TOLERATED * reference.len() as f64, "{name}: {wrong} pixels disagree");
        assert!(unlit > compared / 50 && unlit < compared * 49 / 50, "{name}: {unlit} of {compared}");
        assert!(differ as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {differ} of {compared} pixels differ");
        reference
    };

    // At rest: the two meshes once, the arm's with its skin, and one pose
    // for both arms.
    let rest = arms(&arm, &wall, bent(0., 0.));
    let first = renderer.render(&rest).unwrap();
    let meshes = (wall.positions.len() * 32 + arm.positions.len() * 40 + (wall.triangles.len() + arm.triangles.len()) * 12) as u64;
    assert_eq!(first.uploaded_bytes, meshes + 3 * 48);
    compare("an arm at rest", &first, &rest);
    assert_eq!(renderer.render(&rest).unwrap().uploaded_bytes, 0);

    // Bent at the elbow, the wrist turned: the two joints that moved are
    // sent, and nothing of the mesh.
    let half = arms(&arm, &wall, bent(60., 40.));
    let second = renderer.render(&half).unwrap();
    assert_eq!(second.uploaded_bytes, 2 * 48);
    let reference = compare("an arm bent 60 degrees", &second, &half);
    // The comparison does notice an arm left as it was.
    let stale = disagreements(&first, &reference);
    assert!(stale as f64 > 5.0 * TOLERATED * reference.len() as f64, "an arm that stayed went unnoticed ({stale})");

    // Folded back on itself, where the blend across the elbow pinches the
    // mesh: the same pinch as the reference's.
    let folded = arms(&arm, &wall, bent(170., -30.));
    let third = renderer.render(&folded).unwrap();
    assert_eq!(third.uploaded_bytes, 2 * 48);
    compare("an arm folded 170 degrees", &third, &folded);

    // The hand alone put back where it rests: every joint still lies in
    // the box the others give, so each draw's constants stay as they were
    // and only the joints differ. The kept shadow map must not survive
    // that: a renderer that never saw the earlier pose says what the frame
    // should be.
    let fore = turn(60., 0., false);
    let before = arms(&arm, &wall, [REST, fore, fore]);
    let was = renderer.render(&before).unwrap();
    let now = arms(&arm, &wall, [REST, fore, REST]);
    let kept = renderer.render(&now).unwrap();
    assert_eq!(kept.uploaded_bytes, 48);
    // The first is closed before the second is opened: a GPU may give one
    // client at a time its graphics queue.
    drop(renderer);
    let mut renderer = self::renderer();
    let fresh = renderer.render(&now).unwrap();
    let apart = |a: &Frame, b: &Frame| {
        a.colour.iter().zip(&b.colour).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > LIGHT_ERROR)).count()
    };
    let differ = apart(&kept, &fresh);
    assert!(differ <= 8, "{differ} pixels are lit by a pose that has gone");
    assert!(apart(&was, &fresh) > 200, "the hand's move is too small to show");
    compare("an arm with its hand at rest", &kept, &now);

    // A pose that carries the arms far from where they rest, towards the
    // sun: their shadows are still where the reference has them, so the
    // sun's view is fitted to the posed mesh and not to the mesh.
    let away: Rows = [[1., 0., 0., 0.8], [0., 1., 0., -0.5], [0., 0., 1., 1.6]];
    let lifted = arms(&arm, &wall, [away, after(&away, &fore), after(&away, &fore)]);
    let frame = renderer.render(&lifted).unwrap();
    compare("an arm carried off by its pose", &frame, &lifted);
}

/// A fountain in front of a wall, partly behind a card, and a column of
/// smoke beside it: the first adds, soft; the second covers, textured.
fn fountain(age: f32, texture: &Arc<Texture>) -> Snapshot {
    use fresco_3d::{Emitter, EmitterParams, BLEND_ADD, BLEND_OVER};
    let (wall, card) = (grid(8, |_, _| 0.0), card());
    let water = EmitterParams {
        origin: [0.0, -0.9, 0.5],
        age,
        rate: 150.0,
        lifetime: 1.2,
        direction: [0.0, 1.0, 0.0],
        spread: 0.3,
        speed: [2.0, 3.0],
        gravity: [0.0, -4.0, 0.0],
        size: [0.05, 0.14],
        colour: [[0.4, 0.6, 1.0, 0.9], [0.1, 0.2, 0.6, 0.0]],
        texture: 0,
        blend: BLEND_ADD,
        soft: true,
        seed: 11,
        // 150 a second for 1.2 s is 180, and a little more as floats.
        ceiling: 181,
    };
    let smoke = EmitterParams {
        origin: [-1.2, -0.8, 0.2],
        rate: 12.0,
        lifetime: 2.5,
        spread: 0.15,
        speed: [0.5, 0.7],
        gravity: [0.05, 0.0, 0.0],
        size: [0.2, 0.5],
        colour: [[0.8, 0.8, 0.8, 0.6], [0.5, 0.5, 0.5, 0.1]],
        blend: BLEND_OVER,
        soft: false,
        seed: 5,
        ceiling: 30,
        ..water.clone()
    };
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            placed(&wall, 0.7, Some([[2.4, 0., 0., 0.], [0., 1.4, 0., 0.], [0., 0., 1., -1.]])),
            // Nearer the eye than the fountain, over part of its spray.
            placed(&card, 0.3, Some([[0.15, 0., 0., 0.3], [0., 0.3, 0., -0.2], [0., 0., 1., 1.8]])),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.3, 0.3, 0.35] },
        sun: Some(sun([0.5, 0.7, 0.6])),
        lights: Vec::new(),
        emitters: vec![
            Emitter { node: 40, params: water, texture: None },
            Emitter { node: 41, params: smoke, texture: Some(texture.clone()) },
        ],
    }
}

/// Pixels compared (those where frame and reference see the same thing),
/// how many of them differ in colour, and how many a particle touches.
fn sprayed(frame: &Frame, snapshot: &Snapshot) -> (usize, usize, usize) {
    let reference = shaded_at(snapshot, WIDTH, HEIGHT).unwrap();
    let bare = shaded_at(&Snapshot { emitters: Vec::new(), ..take(snapshot) }, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    let (mut compared, mut wrong, mut touched) = (0, 0, 0);
    for i in 0..reference.len() {
        if seen[i].map(|s| s.0) != frame.visibility[i].map(|s| s.0) {
            continue;
        }
        compared += 1;
        touched += usize::from(reference[i] != bare[i]);
        let error = (0..3).map(|c| (frame.colour[i][c] - reference[i][c]).abs()).fold(0.0, f32::max);
        wrong += usize::from(error > 0.02);
    }
    (compared, wrong, touched)
}

/// Not a device test: it is here to be timed where the device tests run.
#[test]
fn choosing_what_a_full_scene_of_particles_draws_is_timed() {
    let _alone = common::alone();
    let texture = painted(4, [1.0; 3]);
    let snapshot = fountain(1.0, &texture);
    // The most a scene may hold: sixteen emitters at their ceiling, every
    // particle far too large, so that the budget sorts them all.
    let mut full = snapshot.emitters[0].params.clone();
    full.origin = [0.0, 0.0, 0.5];
    full.rate = 1000.0;
    full.lifetime = 4.0;
    full.age = 10.0;
    full.spread = 3.1;
    full.speed = [0.0, 0.3];
    full.gravity = [0.0; 3];
    full.size = [1e3, 1e3];
    full.ceiling = fresco_3d::MAX_EMITTER_PARTICLES;
    let scene: Vec<_> = (0..16).map(|seed| fresco_3d::EmitterParams { seed, ..full.clone() }).collect();
    let alive: usize = scene.iter().map(|e| e.live().len()).sum();
    assert!(alive >= 63_900, "{alive} alive");
    let mut micros = Vec::new();
    let mut drawn = 0;
    for _ in 0..3 {
        let began = Instant::now();
        let lists = fresco_3d::sprayed(&scene, &snapshot.camera);
        micros.push(began.elapsed().as_micros());
        drawn = lists.iter().map(Vec::len).sum();
    }
    common::say(&format!("sprayed-us {alive} alive {drawn} drawn: {} {} {}", micros[0], micros[1], micros[2]));
    assert!((1..1000).contains(&drawn), "{drawn} drawn");
}

#[test]
fn particles_far_too_large_are_drawn_within_the_bound_as_the_reference_draws_them() {
    let _alone = common::alone();
    let texture = painted(64, [1.0, 0.9, 0.8]);
    let mut snapshot = fountain(1.0, &texture);
    // A thousand particles a kilometre across, in a ball in front of the wall.
    let mut cloud = snapshot.emitters[0].params.clone();
    cloud.origin = [0.0, 0.0, 0.5];
    cloud.rate = 500.0;
    cloud.lifetime = 2.0;
    cloud.age = 10.0;
    cloud.spread = 3.1;
    cloud.speed = [0.0, 0.3];
    cloud.gravity = [0.0; 3];
    cloud.size = [1e3, 1e3];
    cloud.colour = [[0.3, 0.5, 0.2, 0.05], [0.3, 0.5, 0.2, 0.05]];
    cloud.ceiling = 1001;
    snapshot.emitters.push(fresco_3d::Emitter { node: 99, params: cloud.clone(), texture: None });
    let live: usize = snapshot.emitters.iter().map(|e| e.params.live().len()).sum();
    let drawn = fresco_3d::sprayed(snapshot.emitters.iter().map(|e| &e.params), &snapshot.camera);
    let (count, widest) = (drawn.iter().map(Vec::len).sum::<usize>(), drawn.iter().flatten().map(|p| p.size).fold(0.0, f32::max));
    let frame = renderer().render(&snapshot).unwrap();
    let (compared, wrong, touched) = sprayed(&frame, &snapshot);
    common::say(&format!(
        "cloud: {live} particles alive, {count} drawn, the widest {widest} m, {compared} px compared, {touched} touched, {wrong} differ"
    ));
    // The bound left most of them out and shrank the rest, a fifth of the
    // picture is still under them, and the renderer drew the ones the
    // reference did.
    assert!(live > 1100 && count < 300, "{count} of {live} drawn");
    assert!(widest < 2.0, "a particle {widest} m across was drawn");
    assert!(compared > WIDTH * HEIGHT * 99 / 100 && touched > WIDTH * HEIGHT / 8, "{touched} of {compared} touched");
    assert!(wrong as f64 <= 0.002 * compared as f64, "{wrong} of {compared} pixels differ");
}

#[test]
fn a_fountain_and_its_smoke_are_seen_as_the_reference_sees_them_at_three_ages() {
    let _alone = common::alone();
    use ludus_render::device::Readback;
    let mut renderer = renderer();
    let texture = painted(64, [1.0, 0.9, 0.8]);
    let mut frames = Vec::new();
    for age in [0.3f32, 1.0, 5.0] {
        let snapshot = fountain(age, &texture);
        let live: Vec<usize> = snapshot.emitters.iter().map(|e| e.params.live().len()).collect();
        let frame = renderer.render(&snapshot).unwrap();
        let (compared, wrong, touched) = sprayed(&frame, &snapshot);
        common::say(&format!(
            "fountain aged {age} s: {} and {} particles, {compared} px compared, {touched} touched by a particle, {wrong} differ ({:.3}%)",
            live[0], live[1], 100.0 * wrong as f64 / compared as f64
        ));
        // Nearly every pixel is compared, particles cover a real part of
        // the picture, and the two agree but at a few edges.
        assert!(compared > WIDTH * HEIGHT * 99 / 100, "aged {age}: only {compared} pixels compared");
        assert!(touched > 3000, "aged {age}: particles touch {touched} pixels");
        assert!(wrong as f64 <= 0.002 * compared as f64, "aged {age}: {wrong} of {compared} pixels differ");
        // What is seen is the scene without particles: they are no placement.
        let bare = renderer.render(&Snapshot { emitters: Vec::new(), ..take(&snapshot) }).unwrap();
        assert_eq!(bare.visibility, frame.visibility, "aged {age}: particles changed what is seen");
        // The comparison notices particles that are missing, and ones a
        // twentieth of a second late.
        let (compared, wrong, _) = sprayed(&bare, &snapshot);
        assert!(compared > 0 && wrong > touched / 2, "aged {age}: missing particles went unnoticed ({wrong} of {touched})");
        let late = renderer.render(&fountain(age + 0.05, &texture)).unwrap();
        let (compared, wrong, _) = sprayed(&late, &snapshot);
        assert!(compared > 0 && wrong > touched / 10, "aged {age}: late particles went unnoticed ({wrong} of {touched})");
        frames.push((snapshot, frame));
    }
    // The spray grows until it is full: 45 particles, then 150, then 180.
    let counts: Vec<usize> = frames.iter().map(|(s, _)| s.emitters[0].params.live().len()).collect();
    assert_eq!(counts, [46, 151, 180]);

    // Some of the spray is behind the card, where the reference hides it:
    // the card's pixels are its own colour there and nowhere brighter.
    let (snapshot, frame) = &frames[2];
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    let card: Vec<usize> = (0..seen.len()).filter(|&i| seen[i].map(|s| s.0) == Some(1)).collect();
    let without_card = Snapshot { geometry: take(snapshot).geometry.into_iter().take(1).collect(), ..take(snapshot) };
    let open = shaded_at(&without_card, WIDTH, HEIGHT).unwrap();
    let bare = shaded_at(&Snapshot { emitters: Vec::new(), ..take(&without_card) }, WIDTH, HEIGHT).unwrap();
    let hidden = card.iter().filter(|&&i| open[i] != bare[i]).count();
    assert!(hidden > 500, "only {hidden} of the card's pixels have spray behind them");
    let first = frame.colour[card[0]];
    assert!(card.iter().all(|&i| (0..3).all(|c| (frame.colour[i][c] - first[c]).abs() < 1e-3)), "spray shows through the card");

    // The same frame sent again uploads nothing; a later one sends rows only.
    let (snapshot, _) = &frames[1];
    renderer.render(snapshot).unwrap();
    assert_eq!(renderer.render(snapshot).unwrap().uploaded_bytes, 0);
    let mut aged = take(snapshot);
    for emitter in &mut aged.emitters {
        emitter.params.age = 1.01;
    }
    let later = renderer.render(&aged).unwrap().uploaded_bytes;
    assert!(later > 0 && later <= (181 + 30) * 52, "a later age uploaded {later} bytes");

    // Shown: the bytes are the frame with its particles, encoded.
    let drawn = renderer.render(snapshot).unwrap();
    let mut expected = Vec::new();
    ludus_render::display::encode(&drawn.colour, &mut expected).unwrap();
    renderer.set_readback(Readback::Shown);
    let shown = renderer.render(snapshot).unwrap();
    let worst = shown.shown.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
    assert!(worst <= 1, "shown bytes differ from the encoded colour by {worst}");
}

/// The cooker's toon ramp (`ludus-cook/fixtures/toon.surface.glsl`),
/// written again: what the stage is checked against.
fn toon(given: &fresco_3d::SurfaceInputs, own: &[f32; 16]) -> [f32; 3] {
    let brightness = given.light[0] * 0.2126 + given.light[1] * 0.7152 + given.light[2] * 0.0722;
    let steps = own[0].max(1.0);
    let level = (brightness / own[1] * steps).floor().min(steps) / steps;
    std::array::from_fn(|k| given.base[k] * (own[4 + k] * (1.0 - level) + own[1] * level))
}

/// Numbers for the toon ramp: three steps up to a light of 1.2, from a
/// dark violet.
const TOON: [f32; 16] = [3.0, 1.2, 0., 0., 0.15, 0.1, 0.3, 0., 0., 0., 0., 0., 0., 0., 0., 0.];

/// The toon ball with the engine's own stage.
fn plain_ball() -> Snapshot {
    let mut scene = toon_ball(TOON);
    scene.geometry[1].stage = None;
    scene
}

/// A thin pane over the middle of the scene, which a show pass follows.
fn glazed(mut scene: Snapshot) -> Snapshot {
    let mut pane = placed(&card(), 0.9, Some([[0.6, 0., 0., 0.], [0., 0.6, 0., 0.], [0., 0., 0.6, 1.4]]));
    pane.finish = Some(fresco_3d::Finish { opacity: 0.3, alpha: fresco_3d::Alpha::Blended, ..finish(0.0, 0.3) });
    scene.geometry.push(pane);
    scene
}

fn toon_ball(own: [f32; 16]) -> Snapshot {
    let bytes = std::fs::read(common::shaders().join("toon.surface.spv"))
        .unwrap_or_else(|e| panic!("toon.surface.spv: {e}; run `sh ludus-render/shaders/build.sh`"));
    let stage = Arc::new(fresco_3d::Stage::from_bytes(&bytes, [7; 32]).expect("the toon ramp is admitted"));
    let (wall, ball) = (grid(8, |_, _| 0.0), sphere(24, 48));
    let mut drawn = placed(&ball, 0.8, Some([[0.7, 0., 0., 0.2], [0., 0.7, 0., 0.], [0., 0., 0.7, 0.4]]));
    drawn.stage = Some(fresco_3d::Staged { stage, own });
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![placed(&wall, 0.7, Some([[2.4, 0., 0., 0.], [0., 1.4, 0., 0.], [0., 0., 1., -1.]])), drawn],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.3, 0.3, 0.35] },
        sun: Some(sun([0.5, 0.7, 0.6])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

#[test]
fn a_ball_drawn_by_a_games_toon_stage_is_seen_as_the_stage_written_again() {
    let _alone = common::alone();
    // Three steps up to a light of 1.2, from a dark violet.
    let mut own = [0.0f32; 16];
    own[..2].copy_from_slice(&[3.0, 1.2]);
    own[4..7].copy_from_slice(&[0.15, 0.1, 0.3]);
    let snapshot = toon_ball(own);
    let mut renderer = renderer();
    let frame = renderer.render(&snapshot).unwrap();
    let differing = |frame: &Frame, snapshot: &Snapshot| {
        let reference = fresco_3d::shaded_as(snapshot, WIDTH, HEIGHT, &|staged, given| toon(given, &staged.own)).unwrap();
        let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
        let (mut ball, mut wrong, mut levels) = (0, 0, std::collections::BTreeSet::new());
        for i in 0..reference.len() {
            if seen[i].map(|s| s.0) != Some(1) || frame.visibility[i].map(|s| s.0) != Some(1) {
                continue;
            }
            ball += 1;
            levels.insert((reference[i][0] * 1000.0) as u32);
            wrong += usize::from((0..3).any(|c| (frame.colour[i][c] - reference[i][c]).abs() > 0.02));
        }
        (ball, wrong, levels.len())
    };
    let (ball, wrong, levels) = differing(&frame, &snapshot);
    common::say(&format!("toon ball: {ball} px of the ball compared, {levels} levels, {wrong} differ"));
    // The ball is a real part of the picture in several flat steps, and
    // the device ran the stage as it is written.
    assert!(ball > 40_000 && (3..=4).contains(&levels), "{ball} px, {levels} levels");
    assert!(wrong as f64 <= 0.002 * ball as f64, "{wrong} of {ball} pixels differ");
    // It is not the ball the system's own stage draws: that one differs.
    let plain = Snapshot {
        geometry: take(&snapshot).geometry.into_iter().map(|g| GeometrySurface { stage: None, ..g }).collect(),
        ..take(&snapshot)
    };
    let unstaged = renderer.render(&plain).unwrap();
    assert!(differing(&unstaged, &snapshot).1 > ball / 2, "the stage made no difference");
    // The wall behind is the system's still: with the ball's shadow on
    // it, and the same to the last bit whichever stage draws the ball.
    let (compared, wrong, shadowed) = lighting(&unstaged, &plain);
    assert!(shadowed > 1000 && wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared}, {shadowed} shadowed");
    let wall: Vec<usize> = (0..frame.colour.len()).filter(|&i| frame.visibility[i].map(|s| s.0) == Some(0)).collect();
    assert!(wall.len() > 200_000, "{} px of wall", wall.len());
    assert!(wall.iter().all(|&i| frame.colour[i] == unstaged.colour[i]), "the stage changed the wall");

    // The same frame again sends nothing; other numbers send sixteen
    // floats and no stage, and are the picture of those numbers.
    renderer.render(&snapshot).unwrap();
    assert_eq!(renderer.render(&snapshot).unwrap().uploaded_bytes, 0);
    own[0] = 5.0;
    own[4..7].copy_from_slice(&[0.4, 0.0, 0.0]);
    let mut other = take(&snapshot);
    other.geometry[1].stage.as_mut().unwrap().own = own;
    let frame = renderer.render(&other).unwrap();
    assert_eq!(frame.uploaded_bytes, 64);
    let (ball, wrong, levels) = differing(&frame, &other);
    assert!((5..=6).contains(&levels) && wrong as f64 <= 0.002 * ball as f64, "{levels} levels, {wrong} of {ball} differ");
    assert!(differing(&frame, &snapshot).1 > ball / 4, "other numbers made no difference");

    // A lamp before the ball: a stage is given the environment's light
    // and the sun's, so the ball is as it was, in the frame and in the
    // reference; the wall behind, the system's own surface, is lit.
    let mut lamped = take(&other);
    lamped.lights = vec![lamp([0.2, 0.0, 1.8], [400.; 3], 4.0)];
    let lit = renderer.render(&lamped).unwrap();
    let (ball, wrong, _) = differing(&lit, &lamped);
    let same = (0..lit.colour.len())
        .filter(|&i| lit.visibility[i].map(|s| s.0) == Some(1))
        .all(|i| lit.colour[i] == frame.colour[i]);
    let brighter = wall.iter().filter(|&&i| lit.colour[i][1] > frame.colour[i][1] + 0.05).count();
    common::say(&format!("toon ball under a lamp: {wrong} of {ball} px differ; the wall brighter in {brighter} px"));
    assert!(wrong as f64 <= 0.002 * ball as f64 && same, "{wrong} of {ball} differ; the ball unchanged: {same}");
    assert!(brighter > 20_000, "the lamp lit {brighter} px of the wall");
}

/// A ball with texture coordinates (u round it, v from its top down) and
/// its own normals.
fn globe(rings: u32, segments: u32) -> Arc<Geometry> {
    let bare = sphere(rings, segments);
    let uvs = (0..=rings)
        .flat_map(|r| (0..=segments).map(move |s| [s as f32 / segments as f32, r as f32 / rings as f32]))
        .collect();
    let mut declared = bare.declared.clone();
    declared.streams |= fresco_3d::HAS_UVS | fresco_3d::HAS_NORMALS;
    Arc::new(Geometry { declared, uvs, normals: bare.positions.clone(), ..(*bare).clone() })
}

/// A texture of `side` texels a side, each texel what `texel` gives for
/// its place in 0..1 squared.
fn drawn(side: u32, texel: impl Fn(f32, f32) -> [f32; 3]) -> Arc<Texture> {
    let mut rgba = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let colour = texel((x as f32 + 0.5) / side as f32, (y as f32 + 0.5) / side as f32);
            rgba.extend(colour.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8));
            rgba.push(255);
        }
    }
    Arc::new(Texture { width: side, height: side, rgba, asset: [0; 32] })
}

/// The numbers of a finish with no textures.
fn finish(metallic: f32, roughness: f32) -> fresco_3d::Finish {
    fresco_3d::Finish::of(metallic, roughness)
}

/// A wall and a floor with every texture a finish has, and balls of
/// chalk, plastic, gold and brushed steel in front, one of them textured.
fn finished_scene() -> Snapshot {
    let (card, globe) = (card(), globe(24, 36));
    let waves = |u: f32, v: f32| ((u * 6.0 * std::f32::consts::TAU).sin(), (v * 4.0 * std::f32::consts::TAU).cos());
    // Ripples: a normal leaning a little along u and v, encoded.
    let ripples = drawn(64, |u, v| {
        let (a, b) = waves(u, v);
        let lean = [0.35 * a, 0.25 * b, 1.0f32];
        let long = lean.iter().map(|x| x * x).sum::<f32>().sqrt();
        lean.map(|x| x / long * 0.5 + 0.5)
    });
    // Rougher to the right, metal in the lower half.
    let measures = drawn(64, |u, v| [0.0, 0.25 + 0.7 * u, if v > 0.5 { 1.0 } else { 0.0 }]);
    let opening = drawn(64, |u, v| [0.4 + 0.6 * (0.5 + 0.5 * waves(u, v).0), 0.0, 0.0]);
    let lamps = drawn(64, |u, v| if (u * 8.0).fract() < 0.2 && (v * 8.0).fract() < 0.2 { [1.0, 0.6, 0.2] } else { [0.0; 3] });
    let paint = painted(64, [1.0, 0.9, 0.8]);
    let all = fresco_3d::Finish {
        metallic_roughness: Some(measures.clone()),
        normal: Some(ripples.clone()),
        normal_scale: 0.8,
        occlusion: Some(opening.clone()),
        occlusion_strength: 0.7,
        emissive: [2.0, 1.5, 1.0],
        emissive_texture: Some(lamps.clone()),
        ..finish(1.0, 1.0)
    };
    let place = |geometry: &Arc<Geometry>, rows: [[f32; 4]; 3], reflectance: [f32; 3], texture: Option<&Arc<Texture>>, finish: fresco_3d::Finish| {
        GeometrySurface {
            geometry: geometry.clone(),
            surface: PhysicalSurfaceParams { mesh: 0, reflectance },
            world_from_mesh: Some(rows),
            texture: texture.cloned(),
            batch: None,
            pose: None,
            stage: None,
            finish: Some(finish),
        }
    };
    let ball = |x: f32, y: f32, z: f32, size: f32| [[size, 0., 0., x], [0., size, 0., y], [0., 0., size, z]];
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            place(&card, [[1.8, 0., 0., 0.], [0., 1.0, 0., 0.3], [0., 0., 1., -1.5]], [0.9, 0.9, 0.9], Some(&paint), all.clone()),
            place(&card, [[1.8, 0., 0., 0.], [0., 0., 1., -0.7], [0., -1.6, 0., 0.1]], [0.8, 0.8, 0.8], None, all.clone()),
            // Chalk, plastic, gold, brushed steel.
            place(&globe, ball(-1.1, -0.25, 0.3, 0.33), [0.8, 0.3, 0.2], None, finish(0.0, 1.0)),
            place(&globe, ball(-0.4, -0.3, 0.6, 0.3), [0.2, 0.5, 0.8], None, finish(0.0, 0.3)),
            place(&globe, ball(0.35, -0.3, 0.5, 0.3), [1.0, 0.77, 0.34], None, finish(1.0, 0.35)),
            place(&globe, ball(1.05, -0.25, 0.2, 0.33), [0.6, 0.6, 0.65], None, finish(1.0, 0.6)),
            // Every texture on a ball, whose coordinates turn with it.
            place(&globe, ball(0.0, 0.75, -0.3, 0.45), [0.9, 0.9, 0.9], Some(&paint), all),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.3, 0.3, 0.35] },
        sun: Some(sun([0.6, 0.7, 0.5])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

/// Of the pixels where the frame and the reference see the same
/// placement, how many differ in colour by more than the stated error of
/// the scene's light plus a fiftieth of the reference's own colour (a
/// highlight is many times the light that makes it).
fn finish_lighting(frame: &Frame, snapshot: &Snapshot, reference: &Snapshot) -> (usize, usize) {
    let lit = shaded_at(reference, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    let sun = snapshot.sun.as_ref().unwrap();
    let scale = (0..3)
        .map(|c| snapshot.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI)
        .fold(0.0, f32::max);
    let (mut compared, mut wrong) = (0, 0);
    for i in 0..lit.len() {
        if seen[i].map(|s| s.0) != frame.visibility[i].map(|s| s.0) || seen[i].is_none() {
            continue;
        }
        compared += 1;
        if (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > LIGHT_ERROR * (scale + lit[i][c].abs())) {
            wrong += 1;
        }
    }
    (compared, wrong)
}

#[test]
fn surfaces_with_a_finish_are_lit_as_the_reference_lights_them() {
    let _alone = common::alone();
    let scene = finished_scene();
    let mut renderer = renderer();
    let frame = renderer.render(&scene).unwrap();
    // The same again: every pipeline, group and number is now kept.
    let again = renderer.render(&scene).unwrap();
    drop(renderer);
    assert_eq!(again.uploaded_bytes, 0, "a finish was sent again");
    assert!(frame.colour.iter().flatten().all(|x| x.is_finite()), "numbers that are not finite in the frame");
    let (compared, wrong) = finish_lighting(&frame, &scene, &scene);
    common::say(&format!("finishes: {compared} px compared, {wrong} differ"));
    assert!(compared > WIDTH * HEIGHT / 4, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");

    // The comparison sees each part of a finish: a reference without it
    // is a different picture.
    let without = |change: &dyn Fn(&mut fresco_3d::Finish)| {
        let mut other = take(&scene);
        for placed in &mut other.geometry {
            if let Some(finish) = &mut placed.finish {
                change(finish);
            }
        }
        finish_lighting(&frame, &scene, &other).1
    };
    let least = 5.0 * LIGHT_TOLERATED * compared as f64;
    for (what, differ) in [
        ("the finish itself", {
            let mut plain = take(&scene);
            plain.geometry.iter_mut().for_each(|placed| placed.finish = None);
            finish_lighting(&frame, &scene, &plain).1
        }),
        ("green up the image", without(&|f| f.normal_scale = -f.normal_scale)),
        ("the normal texture", without(&|f| f.normal = None)),
        ("roughness in green", without(&|f| f.metallic_roughness = None)),
        ("occlusion", without(&|f| f.occlusion = None)),
        ("the glow", without(&|f| f.emissive_texture = None)),
        ("roughness", without(&|f| f.roughness *= 0.5)),
        ("metal", without(&|f| f.metallic = 1.0 - f.metallic)),
    ] {
        common::say(&format!("finishes, a reference without {what}: {differ} differ"));
        assert!(differ as f64 > least, "{what} went unnoticed: {differ} of {compared} pixels");
    }
}

#[test]
fn a_normal_texture_stretched_to_a_line_is_left_out_and_nothing_unreal_is_drawn() {
    let _alone = common::alone();
    let mut scene = finished_scene();
    // The wall's and the floor's texture coordinates: every v the same on
    // one card, and almost the same on another, far inside the bound.
    let flattened = |v: [f32; 4]| {
        let card = card();
        let uvs = card.uvs.iter().zip(v).map(|(uv, v)| [uv[0], v]).collect();
        Arc::new(Geometry { uvs, ..(*card).clone() })
    };
    scene.geometry[0].geometry = flattened([0.5; 4]);
    scene.geometry[1].geometry = flattened([0.5, 0.5, 0.5 + 1e-7, 0.5 + 1e-7]);
    let mut renderer = renderer();
    let frame = renderer.render(&scene).unwrap();
    drop(renderer);
    assert!(frame.colour.iter().flatten().all(|x| x.is_finite()), "numbers that are not finite in the frame");
    assert!(shaded_at(&scene, WIDTH, HEIGHT).unwrap().iter().flatten().all(|x| x.is_finite()));
    let (compared, wrong) = finish_lighting(&frame, &scene, &scene);
    // The two cards drawn with no normal texture at all are the same
    // picture: the texture was left out, not read in some frame.
    let mut bare = take(&scene);
    for placed in bare.geometry.iter_mut().take(2) {
        if let Some(finish) = &mut placed.finish {
            finish.normal = None;
        }
    }
    let unlike = finish_lighting(&frame, &scene, &bare).1;
    common::say(&format!("a normal texture stretched to a line: {compared} px compared, {wrong} differ, {unlike} unlike no normal texture"));
    assert!(compared > WIDTH * HEIGHT / 4, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    assert!(unlike as f64 <= LIGHT_TOLERATED * compared as f64, "{unlike} of {compared} pixels read the normal texture");
}

#[test]
fn one_image_is_read_as_colour_where_it_is_colour_and_as_numbers_where_it_is_measures() {
    let _alone = common::alone();
    // The wall and the floor: one image as the base colour and as the
    // measures, as a glTF file may name one image both ways.
    let paint = painted(64, [1.0, 0.9, 0.8]);
    let mut scene = finished_scene();
    scene.geometry.truncate(2);
    for placed in &mut scene.geometry {
        placed.texture = Some(paint.clone());
        placed.finish = Some(fresco_3d::Finish { metallic_roughness: Some(paint.clone()), ..finish(1.0, 1.0) });
    }
    let mut renderer = renderer();
    let frame = renderer.render(&scene).unwrap();
    drop(renderer);
    let (compared, wrong) = finish_lighting(&frame, &scene, &scene);
    // The measures read through the colour's decoding would be these
    // bytes read plainly: a different surface.
    let decoded = Arc::new(Texture {
        rgba: paint.rgba.iter().map(|byte| (fresco_3d::srgb_to_linear(*byte) * 255.0).round() as u8).collect(),
        ..(*paint).clone()
    });
    let mut as_colour = take(&scene);
    for placed in &mut as_colour.geometry {
        if let Some(finish) = &mut placed.finish {
            finish.metallic_roughness = Some(decoded.clone());
        }
    }
    let unlike = finish_lighting(&frame, &scene, &as_colour).1;
    // And the colour read plainly would be brighter than it is.
    let mut as_numbers = take(&scene);
    let encoded = Arc::new(Texture {
        rgba: paint
            .rgba
            .iter()
            .map(|byte| {
                let c = f32::from(*byte) / 255.0;
                let s = if c <= 0.0031308 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
                (s * 255.0).round() as u8
            })
            .collect(),
        ..(*paint).clone()
    });
    as_numbers.geometry.iter_mut().for_each(|placed| placed.texture = Some(encoded.clone()));
    let brighter = finish_lighting(&frame, &scene, &as_numbers).1;
    common::say(&format!(
        "one image both ways: {compared} px compared, {wrong} differ; measures read as colour {unlike} differ, colour read as numbers {brighter} differ"
    ));
    assert!(compared > WIDTH * HEIGHT / 4, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    let least = 5.0 * LIGHT_TOLERATED * compared as f64;
    assert!(unlike as f64 > least && brighter as f64 > least, "a wrong reading went unnoticed: {unlike}, {brighter}");
}

#[test]
fn a_finishs_textures_far_off_are_read_at_their_smaller_levels_as_the_reference_reads_them() {
    let _alone = common::alone();
    // The wall and the floor under textures much finer than the screen:
    // a texel a square of colour, of roughness and metal, of lean and of
    // glow, repeated four times each way.
    let fine = |texel: &dyn Fn(u32, u32) -> [f32; 3]| {
        let mut rgba = Vec::new();
        for y in 0..256u32 {
            for x in 0..256u32 {
                rgba.extend(texel(x, y).map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8));
                rgba.push(255);
            }
        }
        Arc::new(Texture { width: 256, height: 256, rgba, asset: [0; 32] })
    };
    let odd = |x: u32, y: u32| (x + y) % 2 == 1;
    let paint = fine(&|x, y| if odd(x, y) { [1.0, 0.85, 0.2] } else { [0.05, 0.1, 0.6] });
    let measures = fine(&|x, y| [0.0, if odd(x / 2, y) { 0.9 } else { 0.3 }, if odd(x, y / 2) { 1.0 } else { 0.0 }]);
    let ripples = fine(&|x, y| {
        let lean = [if odd(x, y) { 0.4 } else { -0.4 }, if x % 4 < 2 { 0.3 } else { -0.3 }, 1.0f32];
        let long = lean.iter().map(|c| c * c).sum::<f32>().sqrt();
        lean.map(|c| c / long * 0.5 + 0.5)
    });
    let lamps = fine(&|x, y| if x % 4 == 0 && y % 4 == 0 { [1.0, 0.5, 0.1] } else { [0.0; 3] });
    let mut scene = finished_scene();
    scene.geometry.truncate(2);
    for placed in &mut scene.geometry {
        placed.texture = Some(paint.clone());
        placed.finish = Some(fresco_3d::Finish {
            metallic_roughness: Some(measures.clone()),
            normal: Some(ripples.clone()),
            occlusion: Some(measures.clone()),
            occlusion_strength: 0.6,
            emissive: [1.5, 1.5, 1.5],
            emissive_texture: Some(lamps.clone()),
            ..finish(1.0, 1.0)
        });
        // Four of the image each way across the card.
        let mut geometry = (*placed.geometry).clone();
        geometry.uvs.iter_mut().for_each(|uv| *uv = [uv[0] * 4.0, uv[1] * 4.0]);
        placed.geometry = Arc::new(geometry);
    }
    let mut renderer = renderer();
    let frame = renderer.render(&scene).unwrap();
    let again = renderer.render(&scene).unwrap();
    drop(renderer);
    // Each of the four images once in each reading it has, with its
    // levels: a third as much again as the image, less the rounding.
    let levels = |texture: &Arc<Texture>, plain| texture.levels(plain).levels.iter().map(|(_, _, t)| t.len() as u64).sum::<u64>();
    assert_eq!(levels(&paint, false), 4 * (65536 + 16384 + 4096 + 1024 + 256 + 64 + 16 + 4 + 1));
    let textures = levels(&paint, false) + levels(&measures, true) + levels(&ripples, true) + levels(&lamps, false);
    assert!(frame.uploaded_bytes >= textures, "{} bytes sent, the levels are {textures}", frame.uploaded_bytes);
    // And no image a second time without them.
    assert!(frame.uploaded_bytes < textures + 4 * 65536, "{} bytes sent, the levels are {textures}", frame.uploaded_bytes);
    assert_eq!(again.uploaded_bytes, 0, "a texture's levels were sent again");
    assert!(frame.colour.iter().flatten().all(|x| x.is_finite()), "numbers that are not finite in the frame");

    let (compared, wrong) = finish_lighting(&frame, &scene, &scene);
    // A device that read the images alone would have drawn this instead.
    let alone = fresco_3d::shaded_without_levels(&scene, WIDTH, HEIGHT).unwrap();
    let lit = shaded_at(&scene, WIDTH, HEIGHT).unwrap();
    let sun = scene.sun.as_ref().unwrap();
    let scale = (0..3).map(|c| scene.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI).fold(0.0, f32::max);
    let unlike = |a: &[f32; 4], b: &[f32; 4]| (0..3).any(|c| (a[c] - b[c]).abs() > LIGHT_ERROR * (scale + b[c].abs()));
    let seen = primary_at(&scene, WIDTH, HEIGHT).unwrap();
    let (mut without, mut apart) = (0, 0);
    for i in 0..lit.len() {
        if seen[i].is_none() || seen[i].map(|s| s.0) != frame.visibility[i].map(|s| s.0) {
            continue;
        }
        without += usize::from(unlike(&frame.colour[i], &alone[i]));
        apart += usize::from(unlike(&lit[i], &alone[i]));
    }
    common::say(&format!(
        "levels: {compared} px compared, {wrong} differ; {without} differ from the images read alone, where the reference itself differs in {apart}"
    ));
    assert!(compared > WIDTH * HEIGHT / 4, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    assert!(apart > compared / 2, "the fixture hardly reads a smaller level: {apart} of {compared}");
    assert!(without > compared / 2, "the levels went unnoticed: {without} of {compared}");
}

#[test]
fn a_finish_that_names_no_texture_is_drawn_as_one_whose_textures_are_all_white() {
    let _alone = common::alone();
    // The fixture's surfaces with their numbers and no texture at all,
    // and the same with a white texel in every place: one picture.
    let mut bare = finished_scene();
    for placed in &mut bare.geometry {
        placed.texture = None;
        if let Some(finish) = &mut placed.finish {
            finish.metallic_roughness = None;
            finish.normal = None;
            finish.occlusion = None;
            finish.emissive_texture = None;
            finish.metallic = 0.7;
            finish.roughness = 0.35;
            finish.emissive = [0.1, 0.05, 0.0];
        }
    }
    let white = Arc::new(Texture { width: 1, height: 1, rgba: vec![255; 4], asset: [0; 32] });
    let mut whites = take(&bare);
    for placed in &mut whites.geometry {
        placed.texture = Some(white.clone());
        if let Some(finish) = &mut placed.finish {
            finish.metallic_roughness = Some(white.clone());
            finish.occlusion = Some(white.clone());
            finish.emissive_texture = Some(white.clone());
        }
    }
    let mut renderer = renderer();
    let frame = renderer.render(&bare).unwrap();
    drop(renderer);
    let mut renderer = self::renderer();
    let textured = renderer.render(&whites).unwrap();
    drop(renderer);
    // The bare one sent no texel; the other its white ones, in each
    // reading they have.
    assert!(textured.uploaded_bytes >= frame.uploaded_bytes + 8, "{} and {}", textured.uploaded_bytes, frame.uploaded_bytes);
    let (compared, wrong) = finish_lighting(&frame, &bare, &bare);
    let (_, wrong_textured) = finish_lighting(&textured, &whites, &whites);
    let sun = bare.sun.as_ref().unwrap();
    let scale = (0..3).map(|c| bare.environment.radiance[c] + sun.irradiance[c] / std::f32::consts::PI).fold(0.0, f32::max);
    let apart = (0..frame.colour.len())
        .filter(|&i| frame.visibility[i].is_some() && frame.visibility[i].map(|s| s.0) == textured.visibility[i].map(|s| s.0))
        .filter(|&i| (0..3).any(|c| (frame.colour[i][c] - textured.colour[i][c]).abs() > LIGHT_ERROR * (scale + textured.colour[i][c].abs())))
        .count();
    // And the plain material's picture is another.
    let mut plain = take(&bare);
    plain.geometry.iter_mut().for_each(|placed| placed.finish = None);
    let unlike = finish_lighting(&frame, &bare, &plain).1;
    common::say(&format!(
        "a finish with no texture: {compared} px compared, {wrong} differ; with white textures {wrong_textured} differ; the two frames {apart} apart; {unlike} unlike the plain material's"
    ));
    assert!(compared > WIDTH * HEIGHT / 4, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    assert!(wrong_textured as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong_textured} of {compared} pixels differ with white textures");
    assert!(apart as f64 <= LIGHT_TOLERATED * compared as f64, "{apart} of {compared} pixels apart");
    assert!(unlike as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "the finish went unnoticed");
}

#[test]
fn a_texture_whose_levels_are_not_its_halves_is_refused() {
    let _alone = common::alone();
    let mut renderer = renderer();
    let device = renderer.device_mut();
    let texels = |w: u32, h: u32| vec![128u8; (w * h * 4) as usize];
    let (a, b, c, d) = (texels(5, 3), texels(2, 1), texels(1, 1), texels(2, 2));
    let refused = |device: &mut dyn Device, levels: &[(u32, u32, &[u8])]| match device.create_texture_levels(true, levels) {
        Err(ludus_render::device::Error::Invalid(why)) => why,
        other => panic!("{:?}", other.map(|_| ())),
    };
    assert_eq!(refused(device, &[]), "texture levels");
    assert_eq!(refused(device, &[(0, 3, &[])]), "texture extent");
    assert_eq!(refused(device, &[(5, 3, &a), (2, 2, &d)]), "texture level extent");
    assert_eq!(refused(device, &[(5, 3, &a), (2, 1, &c)]), "texture bytes");
    assert_eq!(refused(device, &[(5, 3, &a), (2, 1, &b), (1, 1, &c), (1, 1, &c)]), "texture levels");
    // The image alone, some of its levels, and all of them.
    for levels in [&[(5, 3, &a[..])][..], &[(5, 3, &a[..]), (2, 1, &b[..])], &[(5, 3, &a[..]), (2, 1, &b[..]), (1, 1, &c[..])]] {
        let made = device.create_texture_levels(false, levels).unwrap();
        device.destroy_texture(made);
    }
    // Bytes are counted, every level: with the white texture's four,
    // the image and both its levels are seventy-six, too many for
    // seventy-five; the image and one level fit, and then nothing more
    // does until they are gone.
    device.limit_texture_bytes(75);
    assert_eq!(refused(device, &[(5, 3, &a), (2, 1, &b), (1, 1, &c)]), "too many bytes of textures");
    let fits = device.create_texture_levels(true, &[(5, 3, &a), (2, 1, &b)]).unwrap();
    assert_eq!(refused(device, &[(1, 1, &c)]), "too many bytes of textures");
    device.destroy_texture(fits);
    let after = device.create_texture_levels(true, &[(1, 1, &c)]).unwrap();
    device.destroy_texture(after);
}

#[test]
fn a_batch_and_a_skinned_mesh_with_a_finish_are_lit_as_the_reference_lights_them() {
    let _alone = common::alone();
    let (arm, wall) = (arm(), grid(8, |_, _| 0.0));
    let fore = turn(0.9, 0., false);
    let cases = [
        ("a batch of blocks", crowd(6)),
        ("two bent arms", arms(&arm, &wall, [REST, fore, after(&fore, &turn(-0.6, 0.8, true))])),
    ];
    for (name, plain) in cases {
        let mut scene = rounded(&plain);
        // Everything but the wall behind: steel, a little rough.
        for placed in scene.geometry.iter_mut().skip(1) {
            placed.finish = Some(finish(1.0, 0.4));
        }
        let mut renderer = renderer();
        let frame = renderer.render(&scene).unwrap();
        drop(renderer);
        let (compared, wrong) = finish_lighting(&frame, &scene, &scene);
        let unlike = finish_lighting(&frame, &scene, &rounded(&plain)).1;
        common::say(&format!("{name}, with a finish: {compared} px compared, {wrong} differ, {unlike} unlike the plain material's"));
        assert!(compared > WIDTH * HEIGHT / 4, "{name}: {compared} compared");
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} of {compared} pixels differ");
        assert!(unlike as f64 > 5.0 * LIGHT_TOLERATED * compared as f64, "{name}: the finish went unnoticed");
    }
}

/// The finish fixture with surfaces whose alpha is read in front of it:
/// a fence with holes cut by its texture's alpha, a pane of glass whose
/// texture says how much of it is there, a bubble with no texture
/// behind the pane, and two small cut-out balls with no texture, the
/// first with less there than its cutoff and the second with more.
/// Returns the scene and where those five are among its placements.
fn sheer_scene() -> (Snapshot, usize) {
    let mut scene = finished_scene();
    let first = scene.geometry.len();
    let (card, globe) = (card(), globe(16, 24));
    let texels = |alpha: &dyn Fn(u32, u32) -> u8| {
        let mut rgba = Vec::new();
        for y in 0..64u32 {
            for x in 0..64u32 {
                rgba.extend([200 - 2 * x as u8, 120 + y as u8, 90, alpha(x, y)]);
            }
        }
        Arc::new(Texture { width: 64, height: 64, rgba, asset: [0; 32] })
    };
    let holes = texels(&|x, y| if (x / 16 + y / 16) % 2 == 0 { 0 } else { 255 });
    let fading = texels(&|x, _| 40 + 3 * x as u8);
    let place = |geometry: &Arc<Geometry>, rows: [[f32; 4]; 3], reflectance: [f32; 3], texture: Option<&Arc<Texture>>, opacity: f32, alpha: fresco_3d::Alpha, metallic: f32, roughness: f32| GeometrySurface {
        geometry: geometry.clone(),
        surface: PhysicalSurfaceParams { mesh: 0, reflectance },
        world_from_mesh: Some(rows),
        texture: texture.cloned(),
        batch: None,
        pose: None,
        stage: None,
        finish: Some(fresco_3d::Finish { opacity, alpha, ..finish(metallic, roughness) }),
    };
    let at = |x: f32, y: f32, z: f32, w: f32, h: f32| [[w, 0., 0., x], [0., h, 0., y], [0., 0., w, z]];
    use fresco_3d::Alpha;
    scene.geometry.extend([
        place(&card, at(-0.9, 0.05, 1.2, 0.5, 0.5), [0.9, 0.9, 0.9], Some(&holes), 1.0, Alpha::Cut(0.5), 0.0, 0.8),
        place(&card, at(0.7, 0.1, 1.4, 0.6, 0.45), [0.6, 0.9, 1.0], Some(&fading), 0.8, Alpha::Blended, 0.0, 0.2),
        place(&globe, at(0.45, 0.0, 1.0, 0.3, 0.3), [1.0, 0.8, 0.9], None, 0.4, Alpha::Blended, 1.0, 0.3),
        place(&globe, at(-0.2, 0.6, 1.3, 0.2, 0.2), [0.9, 0.2, 0.2], None, 0.3, Alpha::Cut(0.5), 0.0, 0.5),
        place(&globe, at(0.0, -0.55, 1.3, 0.15, 0.15), [0.2, 0.9, 0.2], None, 0.8, Alpha::Cut(0.5), 0.0, 0.5),
    ]);
    (scene, first)
}

/// Of all a frame's pixels where it and the reference see the same
/// placement or both see none, how many differ in colour from the
/// reference's picture of `reference` (`finish_lighting`'s measure, with
/// the pixels of the environment, which a blended surface may be before).
fn sheer_lighting(frame: &Frame, snapshot: &Snapshot, reference: &Snapshot) -> (usize, usize) {
    let lit = shaded_at(reference, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    let sun = snapshot.sun.as_ref().map_or([0.0; 3], |sun| sun.irradiance);
    let scale = (0..3).map(|c| snapshot.environment.radiance[c] + sun[c] / std::f32::consts::PI).fold(0.0, f32::max);
    let (mut compared, mut wrong) = (0, 0);
    for i in 0..lit.len() {
        if seen[i].map(|s| s.0) != frame.visibility[i].map(|s| s.0) {
            continue;
        }
        compared += 1;
        if (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > LIGHT_ERROR * (scale + lit[i][c].abs())) {
            wrong += 1;
        }
    }
    (compared, wrong)
}

/// Where and which way a frame's light is off the reference's, for a
/// failure's message: how many pixels are brighter (a shadow missing)
/// and darker (a shadow too many), the box they lie in, and the objects
/// they are seen on most.
fn how_wrong(frame: &Frame, snapshot: &Snapshot, reference: &Snapshot) -> String {
    let lit = shaded_at(reference, WIDTH, HEIGHT).unwrap();
    let seen = primary_at(snapshot, WIDTH, HEIGHT).unwrap();
    let sun = snapshot.sun.as_ref().map_or([0.0; 3], |sun| sun.irradiance);
    let scale = (0..3).map(|c| snapshot.environment.radiance[c] + sun[c] / std::f32::consts::PI).fold(0.0, f32::max);
    let (mut brighter, mut darker) = (0, 0);
    let (mut low, mut high) = ([usize::MAX; 2], [0usize; 2]);
    let mut on: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for i in 0..lit.len() {
        let object = seen[i].map(|s| s.0);
        if object != frame.visibility[i].map(|s| s.0) {
            continue;
        }
        let off = (0..3).map(|c| (frame.colour[i][c] - lit[i][c], LIGHT_ERROR * (scale + lit[i][c].abs())));
        let Some((most, _)) = off.filter(|(d, limit)| d.abs() > *limit).max_by(|a, b| a.0.abs().total_cmp(&b.0.abs())) else {
            continue;
        };
        if most > 0.0 {
            brighter += 1;
        } else {
            darker += 1;
        }
        let at = [i % WIDTH, i / WIDTH];
        for k in 0..2 {
            low[k] = low[k].min(at[k]);
            high[k] = high[k].max(at[k]);
        }
        *on.entry(object.unwrap_or(u32::MAX)).or_default() += 1;
    }
    let mut most: Vec<(usize, u32)> = on.into_iter().map(|(object, count)| (count, object)).collect();
    most.sort_unstable_by(|a, b| b.cmp(a));
    most.truncate(4);
    format!("{brighter} px brighter than the reference and {darker} darker, in x {}..={} y {}..={}, most on (pixels, object) {most:?}", low[0], high[0], low[1], high[1])
}

/// A sun from the side of the cut-out fixture's fence, towards the light.
const SIDE_SUN: [f32; 3] = [-0.8, 0.5, -0.33];

#[test]
fn cut_out_and_blended_surfaces_are_seen_lit_and_shadowed_as_the_reference_draws_them() {
    let _alone = common::alone();
    use fresco_3d::Alpha;
    let (scene, first) = sheer_scene();
    let number = |k: usize| u32::try_from(first + k).unwrap();
    let mut renderer = renderer();
    let frame = renderer.render(&scene).unwrap();
    // The two blended objects the other way round in the scene: the
    // frame orders them by distance, so the picture is the same.
    let mut swapped = take(&scene);
    swapped.geometry.swap(first + 1, first + 2);
    let other = renderer.render(&swapped).unwrap();
    // As shown: the blended surfaces are in the bytes shown.
    let mut expected = Vec::new();
    ludus_render::display::encode(&frame.colour, &mut expected).unwrap();
    renderer.set_readback(ludus_render::device::Readback::Shown);
    let shown = renderer.render(&scene).unwrap();
    drop(renderer);

    // What is seen: the fence only where it is there, the pane and the
    // bubble nowhere, the ball with too little of it nowhere and the
    // other as any surface.
    let seen = primary_at(&scene, WIDTH, HEIGHT).unwrap();
    let wrong_seen = disagreements(&frame, &seen);
    let stray = off_outlines(&frame, &seen);
    let count = |k: usize| frame.visibility.iter().filter(|s| s.map(|s| s.0) == Some(number(k))).count();
    let (fence, pane, bubble, absent, present) = (count(0), count(1), count(2), count(3), count(4));
    let fence_whole = {
        let mut whole = take(&scene);
        whole.geometry[first].finish.as_mut().unwrap().alpha = Alpha::Opaque;
        primary_at(&whole, WIDTH, HEIGHT).unwrap().iter().filter(|s| s.map(|s| s.0) == Some(number(0))).count()
    };
    // How it is lit, against the reference and against three scenes
    // that are not this one: every alpha unread, the fence whole (its
    // shadow too), and the blended two gone.
    let (compared, wrong) = sheer_lighting(&frame, &scene, &scene);
    let changed = |change: &dyn Fn(&mut Snapshot)| {
        let mut other = take(&scene);
        change(&mut other);
        other
    };
    let opaque = changed(&|s| s.geometry.iter_mut().skip(first).for_each(|p| p.finish.as_mut().unwrap().alpha = Alpha::Opaque));
    let whole = changed(&|s| s.geometry[first].finish.as_mut().unwrap().alpha = Alpha::Opaque);
    let gone = changed(&|s| {
        s.geometry.remove(first + 2);
        s.geometry.remove(first + 1);
    });
    let unlike_opaque = sheer_lighting(&frame, &scene, &opaque).1;
    // The ball with too little of it there casts no shadow: the pixels
    // of other placements that its shadow would darken if it were there.
    let lit_there = shaded_at(&changed(&|s| s.geometry[first + 3].finish.as_mut().unwrap().opacity = 0.8), WIDTH, HEIGHT).unwrap();
    // The fence's shadow: pixels of other placements that its holes light.
    let lit_whole = shaded_at(&whole, WIDTH, HEIGHT).unwrap();
    let lit = shaded_at(&scene, WIDTH, HEIGHT).unwrap();
    let scale = 1.0f32;
    let through = (0..lit.len())
        .filter(|&i| seen[i].is_some_and(|s| s.0 < number(0)) && frame.visibility[i].map(|s| s.0) == seen[i].map(|s| s.0))
        .filter(|&i| (0..3).any(|c| (lit[i][c] - lit_whole[i][c]).abs() > 0.1 * scale))
        .collect::<Vec<_>>();
    let through_wrong =
        through.iter().filter(|&&i| (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > 0.05 * scale)).count();
    // The same with the sun from a side, so that the fence's shadow
    // falls beside it and in view: the pixels that see the same surface
    // whether the fence is whole or not, and are lit only because of
    // its holes. A shadow cast by the whole fence darkens every one.
    let (holes_shade, holes_shade_wrong) = {
        let turn = |s: &mut Snapshot| {
            let length = SIDE_SUN.iter().map(|x| x * x).sum::<f32>().sqrt();
            s.sun.as_mut().unwrap().direction = SIDE_SUN.map(|x| x / length);
        };
        let (aside, aside_whole) = (changed(&turn), {
            let mut whole = take(&whole);
            turn(&mut whole);
            whole
        });
        let mut renderer = self::renderer();
        let frame = renderer.render(&aside).unwrap();
        drop(renderer);
        let (seen, seen_whole) = (primary_at(&aside, WIDTH, HEIGHT).unwrap(), primary_at(&aside_whole, WIDTH, HEIGHT).unwrap());
        let (lit, lit_whole) = (shaded_at(&aside, WIDTH, HEIGHT).unwrap(), shaded_at(&aside_whole, WIDTH, HEIGHT).unwrap());
        let only: Vec<usize> = (0..lit.len())
            .filter(|&i| seen[i].is_some() && seen_whole[i].map(|s| s.0) == seen[i].map(|s| s.0) && frame.visibility[i].map(|s| s.0) == seen[i].map(|s| s.0))
            .filter(|&i| (0..3).any(|c| lit[i][c] - lit_whole[i][c] > 0.1 * scale))
            .collect();
        let wrong = only.iter().filter(|&&i| (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > 0.05 * scale)).count();
        (only.len(), wrong)
    };
    let shade: Vec<usize> = (0..lit.len())
        .filter(|&i| seen[i].is_some() && frame.visibility[i].map(|s| s.0) == seen[i].map(|s| s.0))
        .filter(|&i| (0..3).any(|c| (lit[i][c] - lit_there[i][c]).abs() > 0.1))
        .collect();
    let shade_wrong = shade.iter().filter(|&&i| (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > 0.05)).count();
    // The blended two: pixels they change, and those where both do.
    let lit_gone = shaded_at(&gone, WIDTH, HEIGHT).unwrap();
    let blended: Vec<usize> =
        (0..lit.len()).filter(|&i| (0..3).any(|c| (lit[i][c] - lit_gone[i][c]).abs() > 0.02)).collect();
    let blended_wrong = blended
        .iter()
        .filter(|&&i| frame.visibility[i].map(|s| s.0) == seen[i].map(|s| s.0))
        .filter(|&&i| (0..3).any(|c| (frame.colour[i][c] - lit[i][c]).abs() > LIGHT_ERROR * (1.0 + lit[i][c].abs())))
        .count();
    let only_pane = shaded_at(&changed(&|s| drop(s.geometry.remove(first + 2))), WIDTH, HEIGHT).unwrap();
    let only_bubble = shaded_at(&changed(&|s| drop(s.geometry.remove(first + 1))), WIDTH, HEIGHT).unwrap();
    let differs = |a: &[[f32; 4]], b: &[[f32; 4]], i: usize| (0..3).any(|c| (a[i][c] - b[i][c]).abs() > 0.02);
    let both = blended.iter().filter(|&&i| differs(&lit, &only_pane, i) && differs(&lit, &only_bubble, i)).count();
    // The swapped scene's frame against this one's.
    let apart = (0..frame.colour.len())
        .filter(|&i| (0..3).any(|c| (frame.colour[i][c] - other.colour[i][c]).abs() > 1e-4 * (1.0 + frame.colour[i][c].abs())))
        .count();
    let worst = shown.shown.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
    common::say(&format!(
        "alpha: seen {wrong_seen} of {} px disagree, {stray} off outlines; fence {fence} px of {fence_whole} whole, pane {pane}, bubble {bubble}, absent ball {absent}, present ball {present}; lit {wrong} of {compared} differ, {unlike_opaque} unlike every alpha unread; through the fence's holes {} px lit, {through_wrong} wrong; with the sun from a side the holes light {} px of its shadow, {holes_shade_wrong} wrong; blended {} px, {blended_wrong} wrong, {both} under both; the absent ball would shade {} px, {shade_wrong} of them wrong; swapped {apart} apart; shown worst {worst}",
        seen.len(),
        through.len(),
        holes_shade,
        blended.len(),
        shade.len()
    ));
    assert!(shade.len() > 1_000, "the absent ball's shadow would fall on {} px", shade.len());
    assert!(shade_wrong * 50 <= shade.len(), "{shade_wrong} of {} px are shaded by a ball that is not there", shade.len());
    assert!(wrong_seen as f64 <= TOLERATED * seen.len() as f64, "{wrong_seen} pixels see another surface");
    assert_eq!(stray, 0, "pixels off any outline see another surface");
    assert!(fence > fence_whole / 3 && fence < 2 * fence_whole / 3, "the fence: {fence} of {fence_whole}");
    assert_eq!((pane, bubble, absent), (0, 0, 0), "a blended or absent surface was seen");
    assert!(present > 500, "the cut-out ball that is there: {present} px");
    assert!(compared > WIDTH * HEIGHT * 9 / 10, "{compared} compared");
    assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{wrong} of {compared} pixels differ");
    assert!(unlike_opaque > 20_000, "alpha went unnoticed: {unlike_opaque}");
    assert!(through.len() > 2_000, "the fence's holes light {} px", through.len());
    assert!(through_wrong * 50 <= through.len(), "{through_wrong} of {} px through the holes", through.len());
    assert!(holes_shade > 2_000, "the fence's holes light {holes_shade} px of its shadow with the sun from a side");
    assert!(holes_shade_wrong * 50 <= holes_shade, "{holes_shade_wrong} of {holes_shade} px lit through the holes are not, with the sun from a side");
    assert!(blended.len() > 30_000 && both > 2_000, "blended {} px, {both} under both", blended.len());
    assert!(blended_wrong * 100 <= blended.len(), "{blended_wrong} of {} blended px", blended.len());
    assert!(apart * 1000 <= frame.colour.len(), "{apart} px apart with the blended two swapped in the scene");
    assert!(worst <= 1, "shown bytes differ from the encoded colour by {worst}");
}

/// The same scene with texture coordinates on every mesh, from where
/// each vertex is in its mesh.
fn mapped(snapshot: &Snapshot) -> Snapshot {
    let mut made = std::collections::HashMap::new();
    let mut out = take(snapshot);
    for placed in &mut out.geometry {
        let key = Arc::as_ptr(&placed.geometry) as usize;
        let source = placed.geometry.clone();
        placed.geometry = made
            .entry(key)
            .or_insert_with(|| {
                let uvs = source.positions.iter().map(|p| [p[0] * 0.9 + 0.5, (p[1] + 0.5 * p[2]) * 0.9 + 0.5]).collect();
                let mut declared = source.declared.clone();
                declared.streams |= fresco_3d::HAS_UVS;
                Arc::new(Geometry { declared, uvs, ..(*source).clone() })
            })
            .clone();
    }
    out
}

#[test]
fn a_batch_and_a_skinned_mesh_cut_out_or_blended_are_drawn_as_the_reference_draws_them() {
    let _alone = common::alone();
    use fresco_3d::Alpha;
    let (arm, wall) = (arm(), grid(8, |_, _| 0.0));
    let fore = turn(0.9, 0., false);
    let mut rgba = Vec::new();
    for y in 0..32u32 {
        for x in 0..32u32 {
            rgba.extend([255, 230, 200, if (x / 8 + y / 8) % 2 == 0 { 40 } else { 230 }]);
        }
    }
    let holes = Arc::new(Texture { width: 32, height: 32, rgba, asset: [0; 32] });
    let cases = [
        ("a batch of blocks", crowd(6)),
        ("two bent arms", arms(&arm, &wall, [REST, fore, after(&fore, &turn(-0.6, 0.8, true))])),
    ];
    for (name, plain) in cases {
        let plain = mapped(&rounded(&plain));
        let modes = [
            ("cut out", Some(&holes), 1.0, Alpha::Cut(0.5)),
            ("blended, with a texture", Some(&holes), 0.9, Alpha::Blended),
            ("blended, with none", None, 0.5, Alpha::Blended),
        ];
        for (mode, texture, opacity, alpha) in modes {
            let dressed = |alpha: Alpha| {
                let mut scene = take(&plain);
                // Everything but the wall behind.
                for placed in scene.geometry.iter_mut().skip(1) {
                    placed.texture = texture.cloned();
                    placed.finish = Some(fresco_3d::Finish { opacity, alpha, ..finish(0.2, 0.5) });
                }
                scene
            };
            let scene = dressed(alpha);
            let mut renderer = renderer();
            let frame = renderer.render(&scene).unwrap();
            drop(renderer);
            let seen = primary_at(&scene, WIDTH, HEIGHT).unwrap();
            let (wrong_seen, stray) = (disagreements(&frame, &seen), off_outlines(&frame, &seen));
            let (compared, wrong) = sheer_lighting(&frame, &scene, &scene);
            let unlike = sheer_lighting(&frame, &scene, &dressed(Alpha::Opaque)).1;
            let behind = frame.visibility.iter().filter(|s| s.map(|s| s.0) == Some(0)).count();
            // Without the sun there is no shadow map to read: what
            // differs then is the cut itself and the lighting, and the
            // rest of what differs above is the shadows' edges.
            let mut unlit = take(&scene);
            unlit.sun = None;
            let mut renderer = self::renderer();
            let dim = renderer.render(&unlit).unwrap();
            drop(renderer);
            let (_, wrong_unlit) = sheer_lighting(&dim, &unlit, &unlit);
            common::say(&format!(
                "{name}, {mode}: seen {wrong_seen} px disagree, {stray} off outlines; lit {wrong} of {compared} differ, {wrong_unlit} without the sun, {unlike} unlike it opaque; the wall behind in {behind} px"
            ));
            assert!(wrong_unlit as f64 <= 0.1 * LIGHT_TOLERATED * compared as f64, "{name}, {mode}: {wrong_unlit} pixels differ without the sun");
            assert!(wrong_seen as f64 <= 2.0 * TOLERATED * seen.len() as f64, "{name}, {mode}: {wrong_seen} pixels see another surface");
            assert_eq!(stray, 0, "{name}, {mode}: pixels off any outline see another surface");
            if mode == "cut out" {
                // The outline rule still tells a fault: the same frame
                // against the scene with nothing cut away, and with one
                // object, the one seen in the most pixels after the
                // first, a twentieth nearer than it is.
                let mut counts: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
                for (id, _) in frame.visibility.iter().flatten() {
                    *counts.entry(*id).or_default() += 1;
                }
                let mut ranked: Vec<(usize, u32)> = counts.into_iter().map(|(id, count)| (count, id)).collect();
                ranked.sort_unstable_by(|a, b| b.cmp(a));
                let victim = ranked.get(1).map_or(u32::MAX, |(_, id)| *id);
                let uncut = off_outlines(&frame, &primary_at(&dressed(Alpha::Opaque), WIDTH, HEIGHT).unwrap());
                let nearer = Frame {
                    visibility: frame.visibility.iter().map(|s| s.map(|(id, depth)| (id, if id == victim { depth * 0.95 } else { depth }))).collect(),
                    colour: Vec::new(),
                    shown: Vec::new(),
                    uploaded_bytes: 0,
                    lights_left_out: 0,
                    blended_left_out: 0,
                };
                let pushed = off_outlines(&nearer, &seen);
                common::say(&format!("{name}, {mode}: the rule counts {uncut} px with the cut left out and {pushed} with an object nearer"));
                assert!(uncut > 1_000 && pushed > 100, "{name}: the outline rule misses faults: {uncut} and {pushed}");
            }
            assert!(compared > WIDTH * HEIGHT * 9 / 10, "{name}, {mode}: {compared} compared");
            assert!(
                wrong as f64 <= LIGHT_TOLERATED * compared as f64,
                "{name}, {mode}: {wrong} of {compared} pixels differ: {}",
                how_wrong(&frame, &scene, &scene)
            );
            assert!(unlike > 5_000, "{name}, {mode}: alpha went unnoticed: {unlike}");
        }
    }
}

#[test]
fn a_cut_outs_shadow_pipeline_is_a_shadow_pipeline_with_a_fragment_stage_and_coordinates_or_refused() {
    let _alone = common::alone();
    use ludus_render::device::{Blend, PipelineDesc};
    let files = ludus_render::ShaderFiles::read(&common::shaders()).unwrap();
    let shaders = files.shaders();
    let (vertex, fragment) = (shaders.alpha[6], shaders.alpha[9]);
    let mut renderer = renderer();
    let device = renderer.device_mut();
    let good = PipelineDesc {
        vertex,
        fragment: Some(fragment),
        vertex_stride: 32,
        normal_offset: None,
        uv_offset: Some(12),
        draw_constants: 80,
        rows: false,
        skin: None,
        blend: None,
        own: false,
        finish: false,
        cut: true,
        show: false,
        depth_only: false,
        depth_equal: false,
    };
    let refused = |device: &mut dyn Device, desc: &PipelineDesc<'_>| match device.create_pipeline(desc) {
        Err(ludus_render::device::Error::Invalid(why)) => why,
        other => panic!("{:?}", other.map(|_| ())),
    };
    let shape = "a cut-out's shadow pipeline has a fragment stage and texture coordinates";
    assert_eq!(refused(device, &PipelineDesc { fragment: None, ..good }), shape);
    assert_eq!(refused(device, &PipelineDesc { uv_offset: None, ..good }), shape);
    let kind = "a shadow pipeline neither blends nor shows";
    assert_eq!(refused(device, &PipelineDesc { blend: Some(Blend::Over), ..good }), kind);
    assert_eq!(refused(device, &PipelineDesc { show: true, ..good }), kind);
    assert_eq!(refused(device, &PipelineDesc { own: true, ..good }), kind);
    assert_eq!(refused(device, &PipelineDesc { finish: true, ..good }), kind);
    device.create_pipeline(&good).unwrap();
}

fn lamp(position: [f32; 3], power: [f32; 3], range: f32) -> fresco_3d::LightParams {
    fresco_3d::LightParams { position, power, range, spot: 0, direction: [0.; 3], cone: [0.; 2], shadow: 0 }
}

fn spot(position: [f32; 3], towards: [f32; 3], power: [f32; 3], range: f32, cone: [f32; 2]) -> fresco_3d::LightParams {
    let long = towards.iter().map(|x| x * x).sum::<f32>().sqrt();
    fresco_3d::LightParams { spot: 1, direction: towards.map(|x| x / long), cone, ..lamp(position, power, range) }
}

/// The probe of a measurement: a renderer told to probe draws as usual
/// until it begins, then one still view whatever it is given, in runs of
/// frames each with the next part left out, and keeps every time. With
/// nothing left out its frame is that of a renderer never told, and each
/// part left out changes the picture of a scene that has that part.
#[test]
fn a_probing_renderer_leaves_each_part_out_in_turn_and_no_other_renderer_does() {
    let _alone = common::alone();
    use ludus_render::{probe_arm, PROBES};
    const LENGTH: usize = 3;
    // Two rounds hold every arm twice, once on the way there and once back.
    let order: Vec<usize> = (0..2 * PROBES.len()).map(probe_arm).collect();
    assert_eq!(order, [0, 1, 2, 3, 4, 5, 6, 7, 7, 6, 5, 4, 3, 2, 1, 0]);
    // No blended surface: a frame with one is shown by the show pass,
    // which encodes it itself.
    let mut scene = finished_scene();
    scene.lights = vec![
        fresco_3d::LightParams { shadow: 1, ..spot([-1.6, 1.4, 1.8], [1.1, -1.1, -1.4], [260., 220., 160.], 9.0, [0.5, 0.8]) },
        lamp([0.0, -0.2, 1.2], [20., 15., 10.], 3.0),
    ];
    let mut elsewhere = scene.clone();
    elsewhere.camera.origin[0] += 0.3;
    let differ = |a: &[u8], b: &[u8]| {
        assert_eq!(a.len(), b.len());
        a.chunks_exact(4).zip(b.chunks_exact(4)).filter(|(a, b)| a != b).count()
    };
    let mut plain = renderer();
    plain.set_readback(ludus_render::device::Readback::Shown);
    let usual = plain.render(&scene).unwrap().shown;
    let moved = plain.render(&elsewhere).unwrap().shown;
    assert!(plain.probed().is_none());
    assert!(differ(&usual, &moved) > 500, "the moved view is no control");
    drop(plain);
    let mut renderer = renderer();
    renderer.set_readback(ludus_render::device::Readback::Shown);
    let shaders = common::shaders();
    // Stages with a part left out come from a measurement's build alone.
    assert!(renderer.probe(&shaders, &shaders.join("no-such"), 1, LENGTH).is_err());
    assert!(renderer.probed().is_none());
    renderer.probe(&shaders, &shaders.join("probe"), 1, LENGTH).expect("the stages of `PROBE=1 shaders/build.sh`");
    assert_eq!(differ(&renderer.render(&elsewhere).unwrap().shown, &moved), 0, "it began too soon");
    let mut changed = Vec::new();
    for run in 0..order.len() {
        for frame in 0..LENGTH {
            let given = if run == 0 && frame == 0 { &scene } else { &elsewhere };
            let shown = renderer.render(given).unwrap().shown;
            if frame == 0 {
                changed.push(differ(&shown, &usual));
            } else if frame == LENGTH - 1 {
                assert_eq!(changed.last(), Some(&differ(&shown, &usual)), "a run's frames are not alike");
            }
        }
    }
    let probed = renderer.probed().unwrap().to_vec();
    drop(renderer);
    common::say(&format!("probe: pixels changed {changed:?}"));
    for (run, changed) in changed.iter().enumerate() {
        match order[run] {
            0 => assert_eq!(*changed, 0, "a probing renderer's whole frame is not the usual one"),
            arm => assert!(*changed > 500, "leaving out {} changed {changed} pixels", PROBES[arm]),
        }
    }
    assert_eq!(probed.len(), order.len());
    for (run, (arm, times)) in probed.iter().enumerate() {
        assert_eq!((*arm, times.len()), (order[run], LENGTH));
    }
}

#[test]
fn spots_that_cast_shadows_are_kept_from_what_is_hidden_as_the_reference_keeps_them() {
    let _alone = common::alone();
    // Two spots over the fixture from either side, wide enough to hold
    // its balls, and a lamp that casts nothing.
    let lights = |shadow: u32| {
        vec![
            fresco_3d::LightParams { shadow, ..spot([-1.6, 1.4, 1.8], [1.1, -1.1, -1.4], [260., 220., 160.], 9.0, [0.5, 0.8]) },
            lamp([0.0, -0.2, 1.2], [20., 15., 10.], 3.0),
            fresco_3d::LightParams { shadow, ..spot([1.5, 0.6, 1.6], [-1.0, -0.6, -1.2], [90., 140., 220.], 8.0, [0.3, 0.6]) },
        ]
    };
    let (sheer, _) = sheer_scene();
    let mut dim = finished_scene();
    dim.sun = None;
    let cases = [("finishes under the sun", finished_scene()), ("finishes, cut out and blended", sheer), ("finishes without the sun", dim)];
    for (name, dark) in cases {
        let mut scene = take(&dark);
        scene.lights = lights(1);
        let mut through = take(&dark);
        through.lights = lights(0);
        let mut renderer = renderer();
        let frame = renderer.render(&scene).unwrap();
        let passes = renderer.shadow_passes();
        // The same frame again draws no map; a spot moved draws its own
        // and leaves the other's.
        let again = renderer.render(&scene).unwrap();
        let kept = renderer.shadow_passes();
        let mut moved = take(&scene);
        moved.lights[2].position[0] -= 0.4;
        let after = renderer.render(&moved).unwrap();
        let redrawn = renderer.shadow_passes();
        // A spot that only turns, or only widens, or only reaches
        // further, has its map drawn again: each of its draws carries
        // the map's own matrix.
        let mut changes = Vec::new();
        let mut last = take(&moved);
        for change in ["turned", "widened", "reaching further"] {
            let mut next = take(&last);
            let spot = &mut next.lights[0];
            match change {
                "turned" => {
                    let towards = [spot.direction[0] + 0.25, spot.direction[1], spot.direction[2]];
                    let long = towards.iter().map(|x| x * x).sum::<f32>().sqrt();
                    spot.direction = towards.map(|x| x / long);
                }
                "widened" => spot.cone = [0.5, 0.95],
                _ => spot.range = 12.0,
            }
            let before = renderer.shadow_passes().0;
            let frame = renderer.render(&next).unwrap();
            let drawn = renderer.shadow_passes().0 - before;
            let (_, wrong) = sheer_lighting(&frame, &next, &next);
            // Against the scene as it was: the shadow is where it now falls.
            let stale = sheer_lighting(&frame, &next, &last).1;
            changes.push(format!("{change}: {wrong} differ, {stale} from before"));
            assert_eq!(drawn, 1, "{name}: a spot {change} draws its map again");
            assert!(
                wrong as f64 <= LIGHT_TOLERATED * (WIDTH * HEIGHT) as f64,
                "{name}, {change}: {wrong} pixels differ: {}",
                how_wrong(&frame, &next, &next)
            );
            assert!(change == "reaching further" || stale > 10 * wrong.max(500), "{name}: a spot {change} kept its old shadow: {stale}");
            last = next;
        }
        common::say(&format!("spot shadows, {name}: {}", changes.join("; ")));
        // Spots that cast none any more light what they were kept from.
        let open = renderer.render(&through).unwrap();
        let (compared, wrong) = sheer_lighting(&open, &through, &through);
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} pixels still in a shadow no spot casts");
        drop(renderer);
        let (compared, wrong) = sheer_lighting(&frame, &scene, &scene);
        // The shadows are there: the frame is not the scene lit through
        // everything, and what differs from the reference is far less.
        let hidden = sheer_lighting(&frame, &scene, &through).1;
        let (_, wrong_after) = sheer_lighting(&after, &moved, &moved);
        common::say(&format!(
            "spot shadows, {name}: {wrong} of {compared} px differ, {hidden} unlike the scene lit through everything; with a spot moved {wrong_after}; map passes {passes:?} then {kept:?} then {redrawn:?}"
        ));
        assert!(compared > WIDTH * HEIGHT * 9 / 10, "{name}: {compared} compared");
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} of {compared} pixels differ");
        assert!(wrong_after as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong_after} pixels differ with a spot moved");
        assert!(hidden > 10 * wrong.max(1_000), "{name}: the shadows went unnoticed: {hidden}");
        assert_eq!(again.uploaded_bytes, 0, "{name}");
        let suns = u64::from(scene.sun.is_some());
        assert_eq!((kept.0, kept.1 - passes.1), (passes.0, 2 + suns), "{name}: a frame like the last drew a map");
        assert_eq!(redrawn.0 - kept.0, 1, "{name}: one spot moved, one map drawn");
    }
}

#[test]
fn a_small_lamp_is_lit_where_it_is_after_the_view_steps_aside_and_draws_back() {
    let _alone = common::alone();
    // A lamp that reaches few cells of the view: cells kept from the
    // view before would light it in the wrong part of the picture.
    let (_, plain) = scenes().remove(1);
    let mut scene = rounded(&plain);
    scene.lights = vec![lamp([-1.3, -0.4, 0.9], [20., 40., 160.], 0.9)];
    let mut renderer = renderer();
    let mut views = vec![take(&scene)];
    for (aside, back) in [(0.45, 0.0), (0.45, 1.5), (-0.3, 3.0)] {
        let mut next = take(&scene);
        let c = &scene.camera;
        // Away from the picture's middle, along the view.
        let middle: [f32; 3] = std::array::from_fn(|k| c.lower_left[k] + (c.horizontal[k] + c.vertical[k]) / 2.0 - c.origin[k]);
        let long = middle.iter().map(|x| x * x).sum::<f32>().sqrt();
        for k in 0..3 {
            let step = c.horizontal[k] * aside - middle[k] / long * back;
            next.camera.origin[k] += step;
            next.camera.lower_left[k] += step;
        }
        views.push(next);
    }
    let cells: Vec<_> = views.iter().map(|view| fresco_3d::clusters(view).cells).collect();
    assert!(cells.windows(2).all(|pair| pair[0] != pair[1]), "each view sorts the lamp into other cells");
    for (number, view) in views.iter().enumerate() {
        let frame = renderer.render(view).unwrap();
        let (compared, wrong) = sheer_lighting(&frame, view, view);
        let unlit = sheer_lighting(&frame, view, &Snapshot { lights: Vec::new(), ..take(view) }).1;
        common::say(&format!("a small lamp, view {number}: {wrong} of {compared} px differ, {unlit} lit by it"));
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "view {number}: {wrong} of {compared} pixels differ");
        assert!(unlit > 1_000, "view {number}: the lamp lights {unlit} pixels");
    }
    drop(renderer);
}

#[test]
fn point_lights_and_spots_light_plain_and_finished_surfaces_as_the_reference_lights_them() {
    let _alone = common::alone();
    // A warm lamp among the balls, a blue one low on the left, a spot
    // on the wall with a soft edge and one on the floor with a sharp one.
    let lights = vec![
        lamp([0.0, -0.2, 1.2], [60., 45., 30.], 3.0),
        lamp([-1.3, -0.4, 0.9], [5., 10., 40.], 1.5),
        spot([0.9, 0.9, 0.8], [-0.2, -0.3, -1.0], [80., 80., 70.], 6.0, [0.15, 0.3]),
        spot([-0.5, 0.9, 0.6], [0.1, -1.0, -0.2], [30., 60., 30.], 4.0, [0.35, 0.35]),
    ];
    let (_, plain) = scenes().remove(1);
    let (sheer, _) = sheer_scene();
    let mut dim = sheer_scene().0;
    dim.sun = None;
    let cases = [
        ("plain surfaces", rounded(&plain)),
        ("finishes under the sun", finished_scene()),
        ("finishes, cut out and blended", sheer),
        ("the same without the sun", dim),
    ];
    for (name, dark) in cases {
        let mut scene = take(&dark);
        scene.lights = lights.clone();
        let mut renderer = renderer();
        let frame = renderer.render(&scene).unwrap();
        // The same frame again holds its cells' texture: nothing is sent.
        let again = renderer.render(&scene).unwrap();
        // The cells are kept only for the view and the lights they were
        // sorted from: the same renderer draws the scene from a step to
        // the side, and then with its first light across the room.
        let mut stepped = take(&scene);
        for k in 0..3 {
            let side = stepped.camera.horizontal[k] * 0.35;
            stepped.camera.origin[k] += side;
            stepped.camera.lower_left[k] += side;
        }
        let from_the_side = renderer.render(&stepped).unwrap();
        let mut carried = take(&stepped);
        carried.lights[0].position[1] += 1.0;
        let with_it_carried = renderer.render(&carried).unwrap();
        drop(renderer);
        for (what, frame, drawn, before) in [("from a step to the side", &from_the_side, &stepped, &scene), ("with a light carried", &with_it_carried, &carried, &stepped)] {
            let (compared, wrong) = sheer_lighting(frame, drawn, drawn);
            // Against the lights of the frame before: the carried light
            // is seen where it now is.
            let stale = sheer_lighting(frame, drawn, &Snapshot { lights: before.lights.clone(), ..take(drawn) }).1;
            common::say(&format!("lights, {name}, {what}: {wrong} of {compared} px differ, {stale} from the lights before"));
            assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}, {what}: {wrong} of {compared} pixels differ");
            assert!(stale == wrong || stale > 2_000, "{name}, {what}: {stale} pixels tell the lights moved");
            assert_eq!(frame.lights_left_out, 0, "{name}, {what}");
        }
        let (compared, wrong) = sheer_lighting(&frame, &scene, &scene);
        let unlike = sheer_lighting(&frame, &scene, &dark).1;
        // Each light alone is noticed: the frame against the reference
        // of the scene without it.
        let missed: Vec<usize> = (0..lights.len())
            .map(|gone| {
                let mut other = take(&scene);
                other.lights.remove(gone);
                sheer_lighting(&frame, &scene, &other).1
            })
            .collect();
        common::say(&format!(
            "lights, {name}: {wrong} of {compared} px differ; {unlike} unlike the scene unlit; without each light {missed:?}; a second frame sent {} bytes",
            again.uploaded_bytes
        ));
        assert!(compared > WIDTH * HEIGHT / 4, "{name}: {compared} compared");
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} of {compared} pixels differ");
        assert!(unlike > 100_000, "{name}: the lights went unnoticed: {unlike}");
        // The spots are aimed at the finish fixture's wall and floor,
        // which the plain scene lacks.
        let aimed = if name == "plain surfaces" { 2 } else { lights.len() };
        assert!(missed.iter().take(aimed).all(|&px| px > 2_000), "{name}: a light went unnoticed: {missed:?}");
        assert_eq!(again.uploaded_bytes, 0, "{name}: a frame like the last sent bytes");
    }
}

#[test]
fn a_scene_full_of_lights_is_lit_cell_by_cell_as_the_reference_lights_it() {
    let _alone = common::alone();
    // Two hundred and fifty-six small lamps over a batch of blocks and
    // its wall, in three colours; then forty in one place, more than a
    // cell holds.
    let mut scene = rounded(&crowd(6));
    // The batch's blocks have a finish; the wall behind is plain.
    for placed in scene.geometry.iter_mut().skip(1) {
        placed.finish = Some(finish(0.3, 0.5));
    }
    let mut many = take(&scene);
    many.lights = (0..256u32)
        .map(|i| {
            let (x, y) = ((i % 16) as f32, (i / 16) as f32);
            let power = [[3., 1., 1.], [1., 3., 1.], [1., 1., 3.]][(i % 3) as usize];
            lamp([-1.5 + 0.2 * x, -1.5 + 0.2 * y, 0.45 + 0.9 * ((i * 7 % 5) as f32 / 4.0)], power, 0.6)
        })
        .collect();
    let mut crowded = take(&scene);
    crowded.lights = (0..40u32).map(|i| lamp([0.2, 0.1, 1.9], [0.5 + i as f32; 3], 2.5)).collect();
    for (name, lit, least) in [("256 lamps", many, 0usize), ("40 lamps in one place", crowded, 1)] {
        let cells = fresco_3d::clusters(&lit);
        let fullest = cells.cells.iter().map(Vec::len).max().unwrap();
        let mut renderer = renderer();
        let began = Instant::now();
        let frame = renderer.render(&lit).unwrap();
        // What the picture lacks is on the frame, for the game to ask.
        assert_eq!(frame.lights_left_out, fresco_3d::clusters(&lit).left_out as u64, "{name}");
        let took = began.elapsed();
        drop(renderer);
        let (compared, wrong) = sheer_lighting(&frame, &lit, &lit);
        let unlike = sheer_lighting(&frame, &lit, &scene).1;
        // The crowded cells' cut is the reference's: the frame is not
        // the picture of every lamp lighting every pixel in its range.
        let mut strongest = take(&lit);
        strongest.lights.truncate(8);
        let fewer = sheer_lighting(&frame, &lit, &strongest).1;
        common::say(&format!(
            "lights, {name}: {wrong} of {compared} px differ; {unlike} unlike the scene unlit, {fewer} unlike its first eight lamps alone; fullest cell {fullest}, {} left out; first frame {} ms",
            cells.left_out,
            took.as_millis()
        ));
        assert!(compared > WIDTH * HEIGHT * 9 / 10, "{name}: {compared} compared");
        assert!(wrong as f64 <= LIGHT_TOLERATED * compared as f64, "{name}: {wrong} of {compared} pixels differ");
        assert!(unlike > 100_000 && fewer > 50_000, "{name}: {unlike} unlike unlit, {fewer} unlike eight lamps");
        assert!(cells.left_out >= least && (least == 0 || fullest == fresco_3d::MAX_CELL_LIGHTS), "{name}: fullest {fullest}, {} left out", cells.left_out);
    }
}

/// One renderer shows a mesh at one set of weights after another, on a
/// floor in the sun: each picture, its shadow with it, is the one a
/// renderer that never saw another shape makes.
#[test]
fn a_morphed_mesh_and_its_shadow_are_drawn_anew_as_its_weights_change() {
    use fresco_3d::{cook_geometry, cook_targets, Target, Targets, HAS_NORMALS};
    let flat = grid(64, |_, _| 0.0);
    let bump = |p: &[f32; 3]| 0.6 * (1.0 - p[0] * p[0]) * (1.0 - p[1] * p[1]);
    let leans = |p: &[f32; 3]| [1.2 * p[0] * (1.0 - p[1] * p[1]), 1.2 * p[1] * (1.0 - p[0] * p[0]), 0.0];
    let count = u32::try_from(flat.positions.len()).unwrap();
    let every: Vec<u32> = (0..count).collect();
    let targets = [
        Target {
            vertices: every.clone(),
            positions: flat.positions.iter().map(|p| [0.0, 0.0, bump(p)]).collect(),
            normals: flat.positions.iter().map(leans).collect(),
        },
        Target {
            vertices: every,
            positions: flat.positions.iter().map(|p| [p[0] * 0.5, 0.0, 0.0]).collect(),
            normals: vec![[0.0; 3]; flat.positions.len()],
        },
    ];
    let normals = vec![[0.0, 0.0, 1.0]; flat.positions.len()];
    let mesh = cook_geometry(&flat.positions, &flat.triangles, Some(&normals), None).unwrap();
    let mesh = Arc::new(Geometry::from_cooked(&mesh, [1; 32]).unwrap());
    assert_ne!(mesh.declared.streams & HAS_NORMALS, 0);
    let targets = Targets::from_cooked(&cook_targets(count, &targets, true).unwrap(), [2; 32]).unwrap();

    let floor = grid(4, |_, _| 0.0);
    let scene = |weights: [f32; 2]| Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            placed(&floor, 0.7, Some([[3.0, 0.0, 0.0, 0.0], [0.0, 3.0, 0.0, 0.0], [0.0, 0.0, 1.0, -1.0]])),
            placed(&Arc::new(targets.applied(&mesh, &weights).unwrap()), 0.4, Some([[0.5, 0.0, 0.0, -0.4], [0.0, 0.5, 0.0, 0.3], [0.0, 0.0, 1.0, 0.0]])),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.3; 3] },
        sun: Some(sun([-0.5, 0.6, 1.0])),
        emitters: Vec::new(),
        lights: Vec::new(),
    };
    let mut kept = renderer();
    let mut before: Option<Vec<[f32; 4]>> = None;
    for weights in [[1.0, 0.0], [-0.5, 1.0], [0.0, 0.0]] {
        let snapshot = scene(weights);
        let frame = kept.render(&snapshot).unwrap();
        let alone = renderer().render(&snapshot).unwrap();
        let differ = |a: &[[f32; 4]], b: &[[f32; 4]]| {
            a.iter().zip(b).filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| (a - b).abs() > 1e-3)).count()
        };
        assert_eq!(differ(&frame.colour, &alone.colour), 0, "{weights:?}");
        let (compared, wrong, dark) = lighting(&frame, &snapshot);
        println!("a mesh morphed by {weights:?}: {compared} px lit, {wrong} wrong, {dark} in shadow");
        assert!(wrong * 200 <= compared, "{weights:?}: {wrong} of {compared} pixels lit otherwise than the reference");
        assert!(dark > 500, "{weights:?}: {dark} pixels in shadow");
        if let Some(before) = &before {
            assert!(differ(&frame.colour, before) > 2_000, "{weights:?} looks like the weights before");
        }
        before = Some(frame.colour);
    }
}
