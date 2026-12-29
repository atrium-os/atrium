//! What particles need of a device, on whatever Vulkan adapter this host
//! has: a pipeline whose colour joins the colour already drawn, tested
//! against depth without writing it, leaving visibility alone; and a show
//! pass that writes the shown bytes again from the finished colour. Each
//! pixel is judged against a value worked by hand. Needs
//! `sh shaders/build.sh` first.

mod common;

use ludus_render::device::{
    Blend, BufferId, BufferUse, Device, Draw, Pass, PipelineDesc, PipelineId, Readback, Rows, TargetId, ROW_BYTES,
};
use ludus_render::vulkan::Vulkan;

const SIDE: u32 = 128;

fn spirv(name: &str) -> Vec<u32> {
    let path = common::shaders().join(format!("{name}.spv"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; run `sh ludus-render/shaders/build.sh`", path.display()));
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

/// A particle draw's constants: a `mat4`, column by column, that keeps x
/// and y and maps height z in [-1, 1] to depth, nearer the viewer (higher)
/// being larger; then its shape.
fn view() -> Vec<u8> {
    let mut out = floats([1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0.5, 0., 0., 0., 0.5, 1.]);
    // Squares, not discs.
    out.extend(floats([0.0; 4]));
    out
}

/// The environment's light on every surface, and no sun.
const LIGHT: f32 = 0.5;
/// What nothing is drawn over.
const CLEAR: [f32; 4] = [0.02, 0.03, 0.04, 1.0];
/// The opaque wall's reflectance, and its colour once lit.
const WALL: [f32; 3] = [0.4, 0.2, 0.1];

/// A square of side `size` centred at (x, y) at height z, with a tint.
fn row(at: [f32; 3], size: f32, tint: [u8; 4]) -> Vec<u8> {
    let mut row = floats([size, 0., 0., at[0], 0., size, 0., at[1], 0., 0., size, at[2]]);
    row.extend_from_slice(&tint);
    assert_eq!(row.len(), ROW_BYTES as usize);
    row
}

struct Rig {
    device: Vulkan,
    scene: PipelineId,
    shadow: PipelineId,
    add: PipelineId,
    over: PipelineId,
    show: PipelineId,
    target: TargetId,
    square: (BufferId, BufferId),
    screen: (BufferId, BufferId),
}

impl Rig {
    fn new() -> Self {
        let mut device = Vulkan::new(SIDE, SIDE).expect("a Vulkan adapter");
        common::adapter(&device.name());
        eprintln!("adapter: {}", device.name());
        let mut pipeline = |vertex: &str, fragment: Option<&str>, constants, rows, blend, show| {
            let vertex_name = vertex;
            let (vertex, fragment) = (spirv(vertex), fragment.map(spirv));
            device.create_pipeline(&PipelineDesc {
                vertex: &vertex,
                fragment: fragment.as_deref(),
                vertex_stride: 32,
                uv_offset: fragment.is_some().then_some(12),
                normal_offset: (fragment.is_some() && vertex_name.starts_with("scene")).then_some(20),
                draw_constants: constants,
                rows,
                skin: None,
                blend,
                show,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            })
        };
        let scene = pipeline("scene.vert", Some("scene.frag"), 128, false, None, false).unwrap();
        let shadow = pipeline("shadow.vert", None, 64, false, None, false).unwrap();
        let add = pipeline("particle.vert", Some("particle.frag"), 80, true, Some(Blend::Add), false).unwrap();
        let over = pipeline("particle.vert", Some("particle.frag"), 80, true, Some(Blend::Over), false).unwrap();
        let show = pipeline("show.vert", Some("show.frag"), 0, false, None, true).unwrap();
        // What a pipeline cannot be at once.
        assert!(pipeline("shadow.vert", None, 64, false, Some(Blend::Add), false).is_err());
        assert!(pipeline("shadow.vert", None, 64, false, None, true).is_err());
        assert!(pipeline("show.vert", Some("show.frag"), 0, false, Some(Blend::Add), true).is_err());
        assert!(pipeline("show.vert", Some("show.frag"), 0, true, None, true).is_err());
        assert!(pipeline("particle.vert", Some("particle.frag"), 0, true, Some(Blend::Add), false).is_err());
        let target = device.create_shadow_target(64).unwrap();
        let mut mesh = |corners: &[[f32; 4]], indices: &[u32]| {
            let vertices = floats(corners.iter().flat_map(|c| [c[0], c[1], 0.0, c[2], c[3], 0.0, 0.0, 0.0]));
            let indices: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
            (
                device.create_buffer(BufferUse::Vertex, &vertices).unwrap(),
                device.create_buffer(BufferUse::Index, &indices).unwrap(),
            )
        };
        let square = mesh(
            &[[-0.5, -0.5, 0., 0.], [0.5, -0.5, 1., 0.], [0.5, 0.5, 1., 1.], [-0.5, 0.5, 0., 1.]],
            &[0, 1, 2, 0, 2, 3],
        );
        // One triangle over the whole screen; its texture coordinates are the screen's.
        let screen = mesh(&[[-1., -1., 0., 0.], [3., -1., 2., 0.], [-1., 3., 0., 2.]], &[0, 1, 2]);
        Self { device, scene, shadow, add, over, show, target, square, screen }
    }

    fn draw(&self, mesh: (BufferId, BufferId), count: u32, constants: Vec<u8>, pipeline: Option<PipelineId>, rows: Option<Rows>) -> Draw {
        Draw { vertices: mesh.0, indices: mesh.1, index_count: count, constants, texture: None, pipeline, rows, joints: None, own: None }
    }

    /// The wall, a square of side 1 at height -0.5 over the middle, then
    /// `rows` drawn by `blending` in their order; shown by the show pass
    /// when `shown`.
    fn frame(&mut self, rows: &[Vec<u8>], blending: PipelineId, shown: bool) {
        let bytes: Vec<u8> = rows.iter().flatten().copied().collect();
        let buffer = self.device.create_buffer(BufferUse::Rows, &bytes).unwrap();
        self.device
            .render(&Pass { pipeline: self.shadow, shadow: self.target, clear: [0.; 4], frame_constants: &[], draws: &[], show: None, lights: None, far_shadows: [None; 2], depth_prepass: &[] })
            .unwrap();
        // The wall's constants: clip matrix, rows to eye-relative space, reflectance, number.
        let mut wall = floats([1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0.5, 0., 0., 0., 0.25, 1.]);
        wall.extend(floats([1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., -0.5]));
        wall.extend(floats(WALL));
        wall.extend_from_slice(&7u32.to_le_bytes());
        let mut frame = vec![0u8; 64];
        frame.extend(floats([LIGHT, LIGHT, LIGHT, 0.0]));
        frame.extend(floats([0.0; 12]));
        let draws = [
            self.draw(self.square, 6, wall, None, None),
            self.draw(
                self.square,
                6,
                view(),
                Some(blending),
                Some(Rows { buffer, first: 0, count: rows.len() as u32 }),
            ),
        ];
        let show = self.draw(self.screen, 3, Vec::new(), Some(self.show), None);
        self.device
            .render(&Pass {
                pipeline: self.scene,
                shadow: self.target,
                clear: CLEAR,
                frame_constants: &frame,
                draws: &draws,
                show: shown.then_some(&show),
                lights: None,
                far_shadows: [None; 2],
                depth_prepass: &[],
            })
            .unwrap();
        self.device.destroy_buffer(buffer);
    }

    /// The colour and the placement seen at the middle of the pixel nearest (x, y).
    fn at(&mut self, x: f32, y: f32) -> ([f32; 3], u32) {
        let i = pixel(x, y);
        let colour = self.device.read_colour().unwrap()[i];
        ([colour[0], colour[1], colour[2]], self.device.read_visibility().unwrap()[i][0])
    }
}

fn pixel(x: f32, y: f32) -> usize {
    let side = SIDE as f32;
    let (column, line) = (((x + 1.0) * 0.5 * side) as usize, ((y + 1.0) * 0.5 * side) as usize);
    line * SIDE as usize + column
}

fn close(got: [f32; 3], want: [f32; 3], what: &str) {
    assert!((0..3).all(|c| (got[c] - want[c]).abs() < 2e-3), "{what}: {got:?}, not {want:?}");
}

fn lit(reflectance: [f32; 3]) -> [f32; 3] {
    reflectance.map(|r| r * LIGHT)
}

fn encoded(linear: f32) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let e = if c <= 0.003_130_8 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (e * 255.0).round() as u8
}

/// Two particles and what they are worth: a tint's colour times its alpha.
const RED: [u8; 4] = [255, 0, 0, 51]; // (0.2, 0, 0), alpha 0.2
const BLUE: [u8; 4] = [0, 0, 255, 102]; // (0, 0, 0.4), alpha 0.4

#[test]
fn a_blending_pipeline_adds_to_what_is_drawn_and_hides_nothing() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let wall = lit(WALL);
    // Red in front of the wall on the left half, reaching past the wall's
    // left edge; blue behind the wall on the right, reaching past its
    // right edge; and over the wall's top edge, blue nearer than red and
    // drawn first.
    let rows = [
        row([-0.4, 0.0, 0.0], 0.5, RED),
        row([0.4, 0.0, -0.9], 0.5, BLUE),
        row([0.0, -0.75, 0.5], 0.3, BLUE),
        row([0.0, -0.75, 0.2], 0.3, RED),
    ];
    rig.frame(&rows, rig.add, false);
    let (colour, seen) = rig.at(0.0, 0.0);
    close(colour, wall, "the wall alone");
    assert_eq!(seen, 7);
    let (colour, seen) = rig.at(-0.3, 0.0);
    close(colour, [wall[0] + 0.2, wall[1], wall[2]], "red added to the wall");
    assert_eq!(seen, 7, "a particle is not a placement: the wall is still what is seen");
    let (colour, seen) = rig.at(-0.58, 0.0);
    close(colour, [CLEAR[0] + 0.2, CLEAR[1], CLEAR[2]], "red added to the environment");
    assert_eq!(seen, 0);
    close(rig.at(0.3, 0.0).0, wall, "blue behind the wall is hidden by it");
    close(rig.at(0.58, 0.0).0, [CLEAR[0], CLEAR[1], CLEAR[2] + 0.4], "blue beside the wall");
    // Had the nearer blue written depth, the red behind it would be missing.
    close(rig.at(0.0, -0.75).0, [CLEAR[0] + 0.2, CLEAR[1], CLEAR[2] + 0.4], "two particles, the nearer drawn first");

    // Over: the particle, then what was there times one minus its alpha.
    rig.frame(&rows, rig.over, false);
    close(rig.at(-0.3, 0.0).0, [wall[0] * 0.8 + 0.2, wall[1] * 0.8, wall[2] * 0.8], "red over the wall");
    close(rig.at(0.3, 0.0).0, wall, "blue behind the wall, over");
    let under = [CLEAR[0] * 0.6, CLEAR[1] * 0.6, CLEAR[2] * 0.6 + 0.4];
    close(rig.at(0.0, -0.75).0, [under[0] * 0.8 + 0.2, under[1] * 0.8, under[2] * 0.8], "red over blue over the environment");
}

#[test]
fn the_show_pass_shows_the_finished_colour() {
    let _alone = common::alone();
    let mut rig = Rig::new();
    let wall = lit(WALL);
    let rows = [row([-0.4, 0.0, 0.0], 0.5, RED)];
    let spots = [(0.0, 0.0), (-0.3, 0.0), (-0.58, 0.0), (0.9, 0.9)];
    let want = [
        wall,
        [wall[0] + 0.2, wall[1], wall[2]],
        [CLEAR[0] + 0.2, CLEAR[1], CLEAR[2]],
        [CLEAR[0], CLEAR[1], CLEAR[2]],
    ];
    rig.device.set_readback(Readback::Shown);
    let mut bytes = Vec::new();
    let mut shown = |rig: &mut Rig, with: bool| -> Vec<[u8; 3]> {
        rig.frame(&rows, rig.add, with);
        rig.device.read_shown(&mut bytes).unwrap();
        assert_eq!(bytes.len(), (SIDE * SIDE * 4) as usize);
        spots.iter().map(|&(x, y)| { let i = pixel(x, y) * 4; [bytes[i], bytes[i + 1], bytes[i + 2]] }).collect()
    };
    let with = shown(&mut rig, true);
    for (got, want) in with.iter().zip(want) {
        let want = want.map(encoded);
        assert!((0..3).all(|c| got[c].abs_diff(want[c]) <= 1), "shown {got:?}, not {want:?}");
    }
    // Without the show pass the particle is missing from what is shown:
    // the blending pipeline does not write there.
    let without = shown(&mut rig, false);
    assert_eq!(without[0], with[0]);
    assert!(without[1][0] + 20 < with[1][0], "the wall under red: {:?} without, {:?} with", without[1], with[1]);

    // A show draw is refused where it does not belong.
    let show = rig.draw(rig.screen, 3, Vec::new(), Some(rig.show), None);
    let scene_as_show = rig.draw(rig.screen, 3, Vec::new(), Some(rig.scene), None);
    let mut pass = |pipeline, draws: &[Draw], show| {
        rig.device.render(&Pass { pipeline, shadow: rig.target, clear: [0.; 4], frame_constants: &[0; 128], draws, show, lights: None, far_shadows: [None; 2], depth_prepass: &[] })
    };
    assert!(pass(rig.scene, &[], Some(&scene_as_show)).is_err(), "a scene pipeline as the show draw");
    assert!(pass(rig.scene, std::slice::from_ref(&show), None).is_err(), "a show pipeline among the draws");
    assert!(pass(rig.scene, &[], Some(&show)).is_ok());
}
