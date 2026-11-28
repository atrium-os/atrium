//! Shared retained input for the headless and cross-jail physical-scene gates.
use fresco_protocol::mesh::MeshParams;
#[derive(Clone)]
pub struct Camera {
    pub origin: [f32; 3],
    pub lower_left: [f32; 3],
    pub horizontal: [f32; 3],
    pub vertical: [f32; 3],
}
#[derive(Clone)]
pub struct Surface {
    pub mesh: MeshParams,
    pub reflectance: [f32; 3],
}
#[derive(Clone)]
pub struct Fixture {
    pub surfaces: Vec<Surface>,
    pub camera: Camera,
    pub radiance: [f32; 3],
}
pub const WIDTH: u32 = 80;
pub const HEIGHT: u32 = 60;
pub const GREEN_PANEL: [f32; 3] = [0.05, 0.74, 0.16];
pub type Vec3 = [f64; 3];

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

fn camera(origin: Vec3, target: Vec3) -> Camera {
    let forward = unit(sub(target, origin));
    let right = unit(cross(forward, [0., 1., 0.]));
    let up = cross(right, forward);
    let height = 2. * (42_f64.to_radians() / 2.).tan();
    let vertical = scale(up, height);
    let horizontal = scale(right, height * f64::from(WIDTH) / f64::from(HEIGHT));
    let lower_left = sub(add(origin, forward), scale(add(horizontal, vertical), 0.5));
    Camera {
        origin: origin.map(|x| x as f32),
        lower_left: lower_left.map(|x| x as f32),
        horizontal: horizontal.map(|x| x as f32),
        vertical: vertical.map(|x| x as f32),
    }
}

fn quad(positions: [[f32; 3]; 4], reflectance: [f32; 3]) -> Surface {
    Surface {
        mesh: MeshParams {
            positions: positions.to_vec(),
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        },
        reflectance,
    }
}

pub fn fixture() -> Fixture {
    Fixture {
        surfaces: vec![
            quad(
                [
                    [-2.1, 0., -1.93],
                    [-2.1, 0., 2.07],
                    [2.1, 0., 2.07],
                    [2.1, 0., -1.93],
                ],
                [0.64, 0.67, 0.71],
            ),
            quad(
                [
                    [-0.84, 0., -0.76],
                    [0.84, 0., -0.76],
                    [0.84, 1.41, -0.76],
                    [-0.84, 1.41, -0.76],
                ],
                [0.84, 0.12, 0.045],
            ),
        ],
        camera: camera([2.3, 1.8, 3.6], [0., 0.55, -0.15]),
        radiance: [0.9, 0.95, 1.],
    }
}

pub fn moved_camera() -> Camera {
    camera([-1.78, 1.54, 3.49], [0.15, 0.55, -0.18])
}
