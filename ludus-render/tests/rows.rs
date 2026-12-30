//! What batches need of a device, on whatever Vulkan adapter this host
//! has: one draw repeated for each row of a rows buffer, a rows buffer
//! rewritten in place, and two pipelines in one pass. Each is judged
//! against the same picture drawn one placement at a time. Needs
//! `sh shaders/build.sh` first.

mod common;

use ludus_render::device::{
    BufferId, BufferUse, Device, Draw, Pass, PipelineDesc, PipelineId, Rows, TargetId, ROW_BYTES,
};
use ludus_render::vulkan::Vulkan;

const SIDE: u32 = 256;
/// How far the sun leans: a point's shadow lands `LEAN` times its height away.
const LEAN: f32 = 0.5;

fn spirv(name: &str) -> Vec<u32> {
    let path = common::shaders().join(format!("{name}.spv"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; run `sh ludus-render/shaders/build.sh`", path.display()));
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

/// Rows of a matrix that takes (x, y, z, 1).
type M = [[f32; 4]; 4];

fn times(a: &M, b: &M) -> M {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

/// A matrix as a shader's `mat4`: column by column.
fn mat4(m: &M) -> Vec<u8> {
    floats((0..4).flat_map(|j| (0..4).map(move |i| m[i][j])))
}

/// From above, the whole of [-1, 1] squared; nearer the viewer is larger depth.
const VIEW: M = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 0.5, 0.5], [0., 0., 0., 1.]];
/// From the sun: depth zero at height zero, growing downwards.
const SUN: M = [[1., 0., -LEAN, 0.], [0., 1., 0., 0.], [0., 0., -1., 0.], [0., 0., 0., 1.]];

/// A placement: a square of side `size` centred at (x, y, z), and its tint.
#[derive(Clone, Copy)]
struct Placed {
    at: [f32; 3],
    size: f32,
    tint: [u8; 4],
}

impl Placed {
    fn matrix(&self) -> M {
        let s = self.size;
        [[s, 0., 0., self.at[0]], [0., s, 0., self.at[1]], [0., 0., s, self.at[2]], [0., 0., 0., 1.]]
    }
    fn row(&self) -> Vec<u8> {
        let m = self.matrix();
        let mut row = floats(m[..3].iter().flatten().copied());
        row.extend_from_slice(&self.tint);
        assert_eq!(row.len(), ROW_BYTES as usize);
        row
    }
}

/// Scene constants: the clip matrix, three rows to eye-relative space (the
/// eye is the origin here), a reflectance and a placement number.
fn scene_constants(place: &M, reflectance: [f32; 3], id: u32) -> Vec<u8> {
    let mut out = mat4(&times(&VIEW, place));
    out.extend(floats(place[..3].iter().flatten().copied()));
    out.extend(floats(reflectance));
    out.extend_from_slice(&id.to_le_bytes());
    out
}

fn frame_constants() -> Vec<u8> {
    let length = (LEAN * LEAN + 1.0).sqrt();
    let mut out = mat4(&SUN);
    out.extend(floats([0.2, 0.2, 0.2, 0.0])); // environment
    out.extend(floats([LEAN / length, 0.0, 1.0 / length, 1.0])); // towards the sun
    out.extend(floats([0.8, 0.8, 0.8, 0.0])); // its irradiance
    out.extend(floats([0.0, 0.01, 0.0, 0.0])); // bias; no fade
    out
}

const IDENTITY: M = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]];

struct Rig {
    device: Vulkan,
    scene: PipelineId,
    scene_rows: PipelineId,
    shadow: PipelineId,
    shadow_rows: PipelineId,
    target: TargetId,
    vertices: BufferId,
    indices: BufferId,
}

impl Rig {
    fn new() -> Self {
        let mut device = Vulkan::new(SIDE, SIDE).expect("a Vulkan adapter");
        common::adapter(&device.name());
        eprintln!("adapter: {}", device.name());
        let mut pipeline = |vertex: &str, fragment: Option<&str>, rows| {
            let vertex_name = vertex;
            let (vertex, fragment) = (spirv(vertex), fragment.map(spirv));
            device
                .create_pipeline(&PipelineDesc {
                    vertex: &vertex,
                    fragment: fragment.as_deref(),
                    vertex_stride: 32,
                    uv_offset: fragment.is_some().then_some(12),
                    normal_offset: (fragment.is_some() && vertex_name.starts_with("scene")).then_some(20),
                    draw_constants: if fragment.is_some() { 128 } else { 64 },
                    rows,
                    skin: None,
                    blend: None,
                    own: false,
                    finish: false,
                    cut: false,
                    show: false,
                    depth_only: false,
                    depth_equal: false,
                })
                .unwrap()
        };
        let scene = pipeline("scene.vert", Some("scene.frag"), false);
        let scene_rows = pipeline("scene.rows.vert", Some("scene.rows.frag"), true);
        let shadow = pipeline("shadow.vert", None, false);
        let shadow_rows = pipeline("shadow.rows.vert", None, true);
        let target = device.create_shadow_target(1024).unwrap();
        // A unit square in the plane of constant height, with its corners' texture coordinates.
        let corners = [[-0.5f32, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]];
        let vertices = floats(corners.iter().flat_map(|c| [c[0], c[1], 0.0, c[0] + 0.5, c[1] + 0.5, 0.0, 0.0, 0.0]));
        let vertices = device.create_buffer(BufferUse::Vertex, &vertices).unwrap();
        let indices: Vec<u8> = [0u32, 1, 2, 0, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
        let indices = device.create_buffer(BufferUse::Index, &indices).unwrap();
        Self { device, scene, scene_rows, shadow, shadow_rows, target, vertices, indices }
    }

    fn draw(&self, constants: Vec<u8>, pipeline: Option<PipelineId>, rows: Option<Rows>) -> Draw {
        Draw { vertices: self.vertices, indices: self.indices, index_count: 6, constants, texture: None, pipeline, rows, joints: None, own: None }
    }

    /// Shadow pass then scene pass of `draws` (shadow, scene), and what the scene pass left.
    fn frame(&mut self, shadow: &[Draw], scene: &[Draw]) -> (Vec<[f32; 4]>, Vec<u32>) {
        self.device
            .render(&Pass { pipeline: self.shadow, shadow: self.target, clear: [0.; 4], frame_constants: &[], draws: shadow, show: None, lights: None, far_shadows: [None; 2], depth_prepass: &[] })
            .unwrap();
        self.device
            .render(&Pass {
                pipeline: self.scene,
                shadow: self.target,
                clear: [0., 0., 0., 1.],
                frame_constants: &frame_constants(),
                draws: scene,
                show: None,
                lights: None,
                far_shadows: [None; 2],
                depth_prepass: &[],
            })
            .unwrap();
        let ids = self.device.read_visibility().unwrap().iter().map(|v| v[0]).collect();
        (self.device.read_colour().unwrap(), ids)
    }

    /// The placements drawn one at a time, numbered from one.
    fn singly(&mut self, placed: &[Placed]) -> (Vec<[f32; 4]>, Vec<u32>) {
        let shadow: Vec<Draw> =
            placed.iter().map(|p| self.draw(mat4(&times(&SUN, &p.matrix())), None, None)).collect();
        let scene: Vec<Draw> = (1u32..)
            .zip(placed)
            .map(|(id, p)| {
                let tint = [0, 1, 2].map(|c| f32::from(p.tint[c]) / 255.0);
                self.draw(scene_constants(&p.matrix(), tint, id), None, None)
            })
            .collect();
        self.frame(&shadow, &scene)
    }

    /// Rows `first..first + count` of `buffer` as one draw a pass; the
    /// row numbered `n` is placement `n + 1`.
    fn batched(&mut self, buffer: BufferId, first: u32, count: u32) -> (Vec<[f32; 4]>, Vec<u32>) {
        let rows = Some(Rows { buffer, first, count });
        let shadow = [self.draw(mat4(&SUN), Some(self.shadow_rows), rows)];
        let scene = [self.draw(scene_constants(&IDENTITY, [1.0; 3], 1), Some(self.scene_rows), rows)];
        self.frame(&shadow, &scene)
    }
}

/// How many pixels differ: in which placement is seen, or by more than a
/// part in a thousand in colour.
fn differ(a: &(Vec<[f32; 4]>, Vec<u32>), b: &(Vec<[f32; 4]>, Vec<u32>)) -> usize {
    assert_eq!(a.1.len(), b.1.len());
    (0..a.1.len())
        .filter(|&i| a.1[i] != b.1[i] || (0..3).any(|c| (a.0[i][c] - b.0[i][c]).abs() > 1e-3))
        .count()
}

fn seen(frame: &(Vec<[f32; 4]>, Vec<u32>), id: u32) -> usize {
    frame.1.iter().filter(|&&v| v == id).count()
}

/// A ground, a square above it whose shadow falls on the ground, and four small ones.
fn placements() -> Vec<Placed> {
    let mut placed = vec![
        Placed { at: [0.0, 0.0, -0.8], size: 1.8, tint: [255, 255, 255, 255] },
        Placed { at: [-0.2, 0.3, -0.3], size: 0.4, tint: [255, 64, 64, 255] },
    ];
    for i in 0..4u8 {
        let x = -0.6 + 0.4 * f32::from(i);
        placed.push(Placed { at: [x, -0.5, -0.6], size: 0.2, tint: [40 * i + 30, 200, 255 - 50 * i, 255] });
    }
    placed
}

#[test]
fn a_batch_is_drawn_as_its_placements_one_at_a_time_and_follows_its_rows() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let mut placed = placements();
    let bytes: Vec<u8> = placed.iter().flat_map(Placed::row).collect();
    let rows = rig.device.create_buffer(BufferUse::Rows, &bytes).unwrap();
    let count = placed.len() as u32;

    let singly = rig.singly(&placed);
    // The fixture is what it claims: every placement is seen, and the
    // raised square's shadow darkens part of the ground.
    for id in 1..=count {
        assert!(seen(&singly, id) > 100, "placement {id} covers {} pixels", seen(&singly, id));
    }
    let ground: Vec<f32> = (0..singly.1.len()).filter(|&i| singly.1[i] == 1).map(|i| singly.0[i][0]).collect();
    let (dark, lit) = (ground.iter().filter(|&&v| v < 0.25).count(), ground.iter().filter(|&&v| v > 0.5).count());
    assert!(dark > 1000 && lit > 10_000, "ground: {dark} pixels in shadow, {lit} lit");

    let batched = rig.batched(rows, 0, count);
    assert_eq!(differ(&singly, &batched), 0, "one draw of all rows is not the placements one at a time");

    // Part of the rows: the others are absent, and each keeps its number.
    let part = rig.batched(rows, 2, 3);
    let expect = rig.singly(&placed[2..5]);
    let renumbered: Vec<u32> = expect.1.iter().map(|&id| if id == 0 { 0 } else { id + 2 }).collect();
    assert_eq!(differ(&part, &(expect.0, renumbered)), 0, "rows 2 to 4 alone are not those placements");

    // A row rewritten in place moves its placement, in both passes.
    placed[1].at = [0.3, 0.2, -0.3];
    rig.device.write_buffer(rows, u64::from(ROW_BYTES), &placed[1].row()).unwrap();
    let moved = rig.batched(rows, 0, count);
    assert!(differ(&batched, &moved) > 1000, "a rewritten row changed nothing");
    assert_eq!(differ(&rig.singly(&placed), &moved), 0, "after a row was rewritten");

    // Both kinds of pipeline in one pass: the ground alone, then the rest as rows.
    let rest = Some(Rows { buffer: rows, first: 1, count: count - 1 });
    let ground = placed[0];
    let shadow = [
        rig.draw(mat4(&times(&SUN, &ground.matrix())), None, None),
        rig.draw(mat4(&SUN), Some(rig.shadow_rows), rest),
    ];
    let scene = [
        rig.draw(scene_constants(&IDENTITY, [1.0; 3], 1), Some(rig.scene_rows), rest),
        rig.draw(scene_constants(&ground.matrix(), [1.0; 3], 1), None, None),
    ];
    assert_eq!(differ(&rig.frame(&shadow, &scene), &moved), 0, "a pass with both kinds of pipeline");
}

#[test]
fn rows_are_refused_where_they_do_not_fit() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let bytes: Vec<u8> = placements().iter().flat_map(Placed::row).collect();
    assert!(rig.device.create_buffer(BufferUse::Rows, &bytes[..ROW_BYTES as usize + 1]).is_err());
    let rows = rig.device.create_buffer(BufferUse::Rows, &bytes).unwrap();
    let count = (bytes.len() / ROW_BYTES as usize) as u32;
    let mut pass = |draw: Draw| {
        rig.device.render(&Pass {
            pipeline: rig.shadow,
            shadow: rig.target,
            clear: [0.; 4],
            frame_constants: &[],
            draws: &[draw],
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: &[],
        })
    };
    let draw = |pipeline, rows| Draw {
        vertices: rig.vertices,
        indices: rig.indices,
        index_count: 6,
        constants: mat4(&SUN),
        texture: None,
        pipeline,
        rows,
        joints: None,
        own: None,
    };
    let range = |first, count| Some(Rows { buffer: rows, first, count });
    assert!(pass(draw(Some(rig.shadow_rows), range(0, count))).is_ok());
    assert!(pass(draw(Some(rig.shadow_rows), range(1, count))).is_err(), "rows past the buffer's end");
    assert!(pass(draw(Some(rig.shadow_rows), range(u32::MAX, 2))).is_err(), "a range that wraps");
    assert!(pass(draw(Some(rig.shadow_rows), range(0, 0))).is_err(), "no rows");
    assert!(pass(draw(Some(rig.shadow_rows), None)).is_err(), "a rows pipeline without rows");
    assert!(pass(draw(None, range(0, 1))).is_err(), "rows for a pipeline that takes none");
    assert!(pass(draw(Some(rig.scene_rows), range(0, 1))).is_err(), "a scene pipeline in a shadow pass");
    assert!(pass(draw(Some(rig.shadow_rows), Some(Rows { buffer: rig.vertices, first: 0, count: 1 }))).is_err());
    // Writes: only to rows, only inside them.
    let row = &bytes[..ROW_BYTES as usize];
    assert!(rig.device.write_buffer(rows, 0, row).is_ok());
    assert!(rig.device.write_buffer(rows, bytes.len() as u64 - 4, row).is_err(), "a write past the end");
    assert!(rig.device.write_buffer(rows, u64::MAX, row).is_err(), "a write that wraps");
    assert!(rig.device.write_buffer(rig.vertices, 0, row).is_err(), "a write to a vertex buffer");
}
