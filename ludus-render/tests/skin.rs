//! What skinned models need of a device, on whatever Vulkan adapter this
//! host has: a vertex stage that moves each vertex by up to four joints of
//! a table the draw names, and that table rewritten in place. Judged
//! against the same mesh skinned on the CPU by the same rule and drawn
//! unskinned. Needs `sh shaders/build.sh` first.

mod common;

use ludus_render::device::{
    BufferId, BufferUse, Device, Draw, Pass, PipelineDesc, PipelineId, TargetId, JOINT_BYTES, MAX_JOINTS,
};
use ludus_render::vulkan::Vulkan;

const SIDE: u32 = 256;
/// How far the sun leans: a point's shadow lands `LEAN` times its height away.
const LEAN: f32 = 0.5;
/// Pixels two pictures of one scene may differ in, where an edge passes
/// through a pixel's centre: the two sum a vertex's place in another order.
const EDGE: usize = 24;

fn spirv(name: &str) -> Vec<u32> {
    let path = common::shaders().join(format!("{name}.spv"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; run `sh ludus-render/shaders/build.sh`", path.display()));
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

/// Rows of a matrix that takes (x, y, z, 1).
type M = [[f32; 4]; 4];
/// Three rows that take (x, y, z, 1) to where a joint puts it.
type Joint = [[f32; 4]; 3];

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
const IDENTITY: M = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [0., 0., 0., 1.]];
const STILL: Joint = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
/// The ground: a square of side 1.8 at height -0.8.
const GROUND: M = [[1.8, 0., 0., 0.], [0., 1.8, 0., 0.], [0., 0., 1.8, -0.8], [0., 0., 0., 1.]];

/// A joint that turns about the vertical through the origin and lifts.
fn turned(angle: f32, lift: f32) -> Joint {
    let (sin, cos) = angle.sin_cos();
    [[cos, -sin, 0., 0.], [sin, cos, 0., 0.], [0., 0., 1., lift]]
}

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

/// A strip along x at height -0.3, in `SEGMENTS` pieces: each vertex's
/// place, and how much of it the second joint holds, 0..=255, growing from
/// the strip's left end to its right.
const SEGMENTS: u32 = 24;
fn strip() -> Vec<([f32; 3], u8)> {
    (0..=SEGMENTS)
        .flat_map(|i| {
            let t = i as f32 / SEGMENTS as f32;
            let held = (t * 255.0).round() as u8;
            [([-0.7 + 1.4 * t, -0.08, -0.3], held), ([-0.7 + 1.4 * t, 0.08, -0.3], held)]
        })
        .collect()
}

fn strip_indices() -> Vec<u8> {
    (0..SEGMENTS)
        .flat_map(|i| [2 * i, 2 * i + 2, 2 * i + 3, 2 * i, 2 * i + 3, 2 * i + 1])
        .flat_map(u32::to_le_bytes)
        .collect()
}

/// Linear blend skinning, as the vertex stage does it: the weighted sum of
/// where each joint puts the vertex.
fn skinned(at: [f32; 3], held: u8, joints: &[Joint; 2]) -> [f32; 3] {
    let weights = [f32::from(255 - held) / 255.0, f32::from(held) / 255.0];
    std::array::from_fn(|row| {
        (0..2)
            .map(|j| {
                let r = joints[j][row];
                weights[j] * (r[0] * at[0] + r[1] * at[1] + r[2] * at[2] + r[3])
            })
            .sum()
    })
}

fn joint_bytes(joints: &[Joint]) -> Vec<u8> {
    floats(joints.iter().flatten().flatten().copied())
}

type Picture = (Vec<[f32; 4]>, Vec<u32>);

struct Rig {
    device: Vulkan,
    scene: PipelineId,
    scene_skin: PipelineId,
    shadow: PipelineId,
    shadow_skin: PipelineId,
    target: TargetId,
    ground: (BufferId, BufferId),
    /// The strip with its skin, 40 bytes a vertex.
    strip: BufferId,
    strip_indices: BufferId,
}

impl Rig {
    fn new() -> Self {
        let mut device = Vulkan::new(SIDE, SIDE).expect("a Vulkan adapter");
        common::adapter(&device.name());
        eprintln!("adapter: {}", device.name());
        let mut pipeline = |vertex: &str, fragment: Option<&str>, skin: bool| {
            let vertex_name = vertex;
            let (vertex, fragment) = (spirv(vertex), fragment.map(spirv));
            device
                .create_pipeline(&PipelineDesc {
                    vertex: &vertex,
                    fragment: fragment.as_deref(),
                    vertex_stride: if skin { 40 } else { 32 },
                    uv_offset: fragment.is_some().then_some(12),
                    normal_offset: (fragment.is_some() && vertex_name.starts_with("scene")).then_some(20),
                    draw_constants: if fragment.is_some() { 128 } else { 64 },
                    rows: false,
                    skin: skin.then_some(32),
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
        let scene_skin = pipeline("scene.skin.vert", Some("scene.frag"), true);
        let shadow = pipeline("shadow.vert", None, false);
        let shadow_skin = pipeline("shadow.skin.vert", None, true);
        let target = device.create_shadow_target(1024).unwrap();
        let corners = [[-0.5f32, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]];
        let vertices = floats(corners.iter().flat_map(|c| [c[0], c[1], 0.0, c[0] + 0.5, c[1] + 0.5, 0.0, 0.0, 0.0]));
        let vertices = device.create_buffer(BufferUse::Vertex, &vertices).unwrap();
        let indices: Vec<u8> = [0u32, 1, 2, 0, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
        let indices = device.create_buffer(BufferUse::Index, &indices).unwrap();
        let mut bytes = Vec::new();
        for (at, held) in strip() {
            bytes.extend(floats([at[0], at[1], at[2], 0.0, 0.0, 0.0, 0.0, 0.0]));
            // The first two joints, by weights that sum to 255.
            bytes.extend_from_slice(&[0, 1, 0, 0, 255 - held, held, 0, 0]);
        }
        let strip = device.create_buffer(BufferUse::Vertex, &bytes).unwrap();
        let strip_indices = device.create_buffer(BufferUse::Index, &strip_indices()).unwrap();
        Self { device, scene, scene_skin, shadow, shadow_skin, target, ground: (vertices, indices), strip, strip_indices }
    }

    fn ground(&self, constants: Vec<u8>) -> Draw {
        let (vertices, indices) = self.ground;
        Draw { vertices, indices, index_count: 6, constants, texture: None, pipeline: None, rows: None, joints: None, own: None }
    }

    fn frame(&mut self, shadow: &[Draw], scene: &[Draw]) -> Picture {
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

    /// The ground (placement 1) and the strip (placement 2) moved by the
    /// joints in `pose` on the device.
    fn posed(&mut self, pose: BufferId) -> Picture {
        let strip = |constants, pipeline| Draw {
            vertices: self.strip,
            indices: self.strip_indices,
            index_count: SEGMENTS * 6,
            constants,
            texture: None,
            pipeline: Some(pipeline),
            rows: None,
            joints: Some(pose),
            own: None,
        };
        let shadow = [self.ground(mat4(&times(&SUN, &GROUND))), strip(mat4(&SUN), self.shadow_skin)];
        let scene = [
            self.ground(scene_constants(&GROUND, [1.0; 3], 1)),
            strip(scene_constants(&IDENTITY, [1.0, 0.3, 0.3], 2), self.scene_skin),
        ];
        self.frame(&shadow, &scene)
    }

    /// The same, the strip moved here by the same rule and drawn unskinned.
    fn by_hand(&mut self, joints: &[Joint; 2]) -> Picture {
        let bytes: Vec<u8> = strip()
            .into_iter()
            .flat_map(|(at, held)| {
                let p = skinned(at, held, joints);
                floats([p[0], p[1], p[2], 0.0, 0.0, 0.0, 0.0, 0.0])
            })
            .collect();
        let vertices = self.device.create_buffer(BufferUse::Vertex, &bytes).unwrap();
        let strip = |constants| Draw {
            vertices,
            indices: self.strip_indices,
            index_count: SEGMENTS * 6,
            constants,
            texture: None,
            pipeline: None,
            rows: None,
            joints: None,
            own: None,
        };
        let shadow = [self.ground(mat4(&times(&SUN, &GROUND))), strip(mat4(&SUN))];
        let scene = [
            self.ground(scene_constants(&GROUND, [1.0; 3], 1)),
            strip(scene_constants(&IDENTITY, [1.0, 0.3, 0.3], 2)),
        ];
        let picture = self.frame(&shadow, &scene);
        self.device.destroy_buffer(vertices);
        picture
    }
}

/// How many pixels differ: in which placement is seen, or by more than a
/// part in a thousand in colour.
fn differ(a: &Picture, b: &Picture) -> usize {
    assert_eq!(a.1.len(), b.1.len());
    (0..a.1.len())
        .filter(|&i| a.1[i] != b.1[i] || (0..3).any(|c| (a.0[i][c] - b.0[i][c]).abs() > 1e-3))
        .count()
}

#[test]
fn a_skinned_strip_is_the_strip_moved_by_hand_and_follows_its_joints() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let rest = [STILL, STILL];
    let pose = rig.device.create_buffer(BufferUse::Joints, &joint_bytes(&rest)).unwrap();

    // At rest the skinned strip is the strip: seen, and shadowing the ground.
    let hand = rig.by_hand(&rest);
    let strip = hand.1.iter().filter(|&&id| id == 2).count();
    let ground: Vec<f32> = (0..hand.1.len()).filter(|&i| hand.1[i] == 1).map(|i| hand.0[i][0]).collect();
    let dark = ground.iter().filter(|&&v| v < 0.25).count();
    assert!(strip > 2000 && dark > 300, "the strip covers {strip} pixels and shadows {dark}");
    let at_rest = rig.posed(pose);
    let off = differ(&at_rest, &hand);
    assert!(off <= EDGE, "at rest, {off} pixels differ from the strip itself");

    // Three poses of the second joint, each rewritten in place, the last
    // turned 170 degrees: the far end swings round, the near end stays, and
    // between them each vertex is the weighted sum of both.
    let mut before = at_rest;
    for (angle, lift) in [(0.6f32, 0.1f32), (-1.2, 0.25), (170f32.to_radians(), 0.2)] {
        let bent = [STILL, turned(angle, lift)];
        rig.device.write_buffer(pose, u64::from(JOINT_BYTES), &joint_bytes(&bent[1..])).unwrap();
        let drawn = rig.posed(pose);
        let hand = rig.by_hand(&bent);
        let off = differ(&drawn, &hand);
        eprintln!("joint turned {angle:.2} rad: {off} pixels differ from the strip moved by hand");
        assert!(off <= EDGE, "turned {angle}: {off} pixels differ from the strip moved by hand");
        let moved = differ(&drawn, &before);
        assert!(moved > 1500, "turned {angle}: only {moved} pixels changed from the pose before");
        before = drawn;
    }

    // A second table beside the first: each draw is moved by its own.
    let other = rig.device.create_buffer(BufferUse::Joints, &joint_bytes(&rest)).unwrap();
    let off = differ(&rig.posed(other), &rig.by_hand(&rest));
    assert!(off <= EDGE, "a second table: {off} pixels differ");
    let off = differ(&rig.posed(pose), &before);
    assert_eq!(off, 0, "the first table changed when a second was made");
}

#[test]
fn joints_are_refused_where_they_do_not_fit() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let two = joint_bytes(&[STILL, STILL]);
    // A table is whole joints, at least one and at most the limit.
    assert!(rig.device.create_buffer(BufferUse::Joints, &two[..JOINT_BYTES as usize + 4]).is_err());
    assert!(rig.device.create_buffer(BufferUse::Joints, &[]).is_err());
    let many = vec![0u8; ((MAX_JOINTS + 1) * JOINT_BYTES) as usize];
    assert!(rig.device.create_buffer(BufferUse::Joints, &many).is_err());
    assert!(rig.device.create_buffer(BufferUse::Joints, &many[..(MAX_JOINTS * JOINT_BYTES) as usize]).is_ok());
    let pose = rig.device.create_buffer(BufferUse::Joints, &two).unwrap();

    // A write stays inside what the table was made with.
    assert!(rig.device.write_buffer(pose, 0, &two).is_ok());
    assert!(rig.device.write_buffer(pose, u64::from(JOINT_BYTES), &two).is_err());
    assert!(rig.device.write_buffer(pose, u64::MAX, &two[..4]).is_err());
    assert!(rig.device.write_buffer(rig.strip, 0, &two[..4]).is_err(), "a vertex buffer was rewritten");

    let pass = |rig: &mut Rig, pipeline: Option<PipelineId>, joints: Option<BufferId>| {
        let draw = Draw {
            vertices: rig.strip,
            indices: rig.strip_indices,
            index_count: SEGMENTS * 6,
            constants: mat4(&SUN),
            texture: None,
            pipeline,
            rows: None,
            joints,
            own: None,
        };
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
    let (skins, strip) = (Some(rig.shadow_skin), rig.strip);
    assert!(pass(&mut rig, skins, Some(pose)).is_ok());
    // A pipeline that skins without a table, one that does not with one, a
    // table that is something else, and one that is gone.
    assert!(pass(&mut rig, skins, None).is_err());
    assert!(pass(&mut rig, None, Some(pose)).is_err());
    assert!(pass(&mut rig, skins, Some(strip)).is_err());
    rig.device.destroy_buffer(pose);
    assert!(pass(&mut rig, skins, Some(pose)).is_err());

    // A pipeline cannot skin and take rows, nor read a skin past its vertex.
    let vertex = spirv("shadow.skin.vert");
    let desc = |rows, skin| PipelineDesc {
        vertex: &vertex,
        fragment: None,
        vertex_stride: 40,
        uv_offset: None,
        normal_offset: None,
        draw_constants: 64,
        rows,
        skin,
        blend: None,
        own: false,
        finish: false,
        cut: false,
        show: false,
        depth_only: false,
        depth_equal: false,
    };
    assert!(rig.device.create_pipeline(&desc(true, Some(32))).is_err());
    assert!(rig.device.create_pipeline(&desc(false, Some(33))).is_err());
    assert!(rig.device.create_pipeline(&desc(false, Some(u32::MAX))).is_err());
    assert!(rig.device.create_pipeline(&desc(false, Some(32))).is_ok());
}
