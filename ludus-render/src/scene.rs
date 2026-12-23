//! The first pass: every placement drawn once, indexed and depth-tested,
//! writing its unlit colour and which placement each pixel sees.

use std::collections::HashMap;
use std::sync::Arc;

use fresco_3d::{Geometry, PhysicalCameraParams, Snapshot};

use crate::device::{BufferId, BufferUse, Device, Draw, Error, Pass, PipelineDesc, PipelineId, Result};

/// The renderer's SPIR-V, from `shaders/build.sh`.
pub struct Shaders<'a> {
    pub visibility_vertex: &'a [u32],
    pub visibility_fragment: &'a [u32],
}

/// Clip-space depth of everything: with `w` the distance in image-plane
/// units, depth is `NEAR / w`, one at the near plane and zero at infinity.
const NEAR: f64 = 1e-3;
/// mat4, three rows, a colour and an id: see `shaders/visibility.vert`.
const DRAW_CONSTANTS: u32 = 128;

pub struct Frame {
    /// Rows top to bottom. Where nothing is drawn, the environment.
    pub colour: Vec<[f32; 4]>,
    /// For each pixel, the placement seen (small-mesh surfaces in snapshot
    /// order, then geometry placements) and the distance to it from the eye.
    pub visibility: Vec<Option<(u32, f32)>>,
    /// Vertex and index bytes sent to the device for this frame. A frame
    /// that only moves things sends none for geometry it already holds.
    pub uploaded_bytes: u64,
}

struct Held {
    /// Keeps the address that keys this entry from being reused.
    _geometry: Arc<Geometry>,
    vertices: BufferId,
    indices: BufferId,
    index_count: u32,
    frame: u64,
}

pub struct Renderer<D: Device> {
    device: D,
    pipeline: PipelineId,
    held: HashMap<usize, Held>,
    frame: u64,
}

type Rows = [[f64; 4]; 3];
const IDENTITY: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

/// The four rows that take a world position `[x, y, z, 1]` to clip space for
/// this image-plane camera: x right, y down, depth `NEAR / w`.
fn clip_from_world(c: &PhysicalCameraParams) -> Result<[[f64; 4]; 4]> {
    let v = |a: [f32; 3]| a.map(f64::from);
    let (o, ll, h, up) = (v(c.origin), v(c.lower_left), v(c.horizontal), v(c.vertical));
    // A point is `o + a (ll - o) + b h + c up`; pixel u is b / a, v is c / a.
    let m = [ll[0] - o[0], ll[1] - o[1], ll[2] - o[2]];
    let cross = |p: [f64; 3], q: [f64; 3]| {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    };
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let det = dot(m, cross(h, up));
    if !det.is_finite() || det.abs() < 1e-30 {
        return Err(Error::Invalid("camera"));
    }
    // Rows of the inverse of the matrix whose columns are m, h, up.
    let scale = |p: [f64; 3]| p.map(|x| x / det);
    let (ra, rb, rc) = (scale(cross(h, up)), scale(cross(up, m)), scale(cross(m, h)));
    let row = |r: [f64; 3]| [r[0], r[1], r[2], -dot(r, o)];
    let (a, b, c) = (row(ra), row(rb), row(rc));
    let mix = |p: [f64; 4], s: f64, q: [f64; 4], t: f64| {
        [p[0] * s + q[0] * t, p[1] * s + q[1] * t, p[2] * s + q[2] * t, p[3] * s + q[3] * t]
    };
    Ok([mix(b, 2., a, -1.), mix(a, 1., c, -2.), [0., 0., 0., NEAR], a])
}

fn constants(
    clip_from_world: &[[f64; 4]; 4],
    world_from_mesh: &Rows,
    eye: [f32; 3],
    colour: [f32; 3],
    id: u32,
) -> Vec<u8> {
    let w = world_from_mesh;
    let mut out = Vec::with_capacity(DRAW_CONSTANTS as usize);
    // clip_from_mesh, column by column.
    for column in 0..4 {
        for row in clip_from_world {
            let mut x = row[0] * w[0][column] + row[1] * w[1][column] + row[2] * w[2][column];
            if column == 3 {
                x += row[3];
            }
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
    for (row, eye) in w.iter().zip(eye) {
        for (column, x) in row.iter().enumerate() {
            let x = if column == 3 { x - f64::from(eye) } else { *x };
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
    for x in colour {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&id.to_le_bytes());
    out
}

fn bytes_of(values: impl Iterator<Item = [u8; 4]>) -> Vec<u8> {
    values.flatten().collect()
}

impl<D: Device> Renderer<D> {
    pub fn new(mut device: D, shaders: &Shaders<'_>) -> Result<Self> {
        let pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.visibility_vertex,
            fragment: shaders.visibility_fragment,
            vertex_stride: 12,
            draw_constants: DRAW_CONSTANTS,
        })?;
        Ok(Self { device, pipeline, held: HashMap::new(), frame: 0 })
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn render(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        self.frame += 1;
        let clip = clip_from_world(&snapshot.camera)?;
        let eye = snapshot.camera.origin;
        let env = snapshot.environment.radiance;
        let lit = |r: [f32; 3]| [r[0] * env[0], r[1] * env[1], r[2] * env[2]];
        let mut uploaded = 0u64;
        let mut draws = Vec::new();
        // Small meshes are a few hundred bytes and are not retained between
        // frames; they are sent again each time and released after the pass.
        let mut transient = Vec::new();
        let mut id = 0u32;
        let result = (|| {
            for (mesh, surface) in &snapshot.surfaces {
                id = id.checked_add(1).ok_or(Error::Invalid("placement count"))?;
                let vertices = bytes_of(mesh.positions.iter().flatten().map(|x| x.to_le_bytes()));
                let indices = bytes_of(
                    mesh.triangles.iter().flatten().map(|i| u32::from(*i).to_le_bytes()),
                );
                let index_count =
                    u32::try_from(indices.len() / 4).map_err(|_| Error::Invalid("index count"))?;
                uploaded += (vertices.len() + indices.len()) as u64;
                let vertices = self.device.create_buffer(BufferUse::Vertex, &vertices)?;
                transient.push(vertices);
                let indices = self.device.create_buffer(BufferUse::Index, &indices)?;
                transient.push(indices);
                draws.push(Draw {
                    vertices,
                    indices,
                    index_count,
                    constants: constants(&clip, &IDENTITY, eye, lit(surface.reflectance), id),
                });
            }
            for placed in &snapshot.geometry {
                id = id.checked_add(1).ok_or(Error::Invalid("placement count"))?;
                let key = Arc::as_ptr(&placed.geometry) as usize;
                if !self.held.contains_key(&key) {
                    let g = &placed.geometry;
                    let vertices = bytes_of(g.positions.iter().flatten().map(|x| x.to_le_bytes()));
                    let indices = bytes_of(g.triangles.iter().flatten().map(|i| i.to_le_bytes()));
                    let index_count = u32::try_from(indices.len() / 4)
                        .map_err(|_| Error::Invalid("index count"))?;
                    uploaded += (vertices.len() + indices.len()) as u64;
                    let vertices = self.device.create_buffer(BufferUse::Vertex, &vertices)?;
                    let indices = match self.device.create_buffer(BufferUse::Index, &indices) {
                        Ok(indices) => indices,
                        Err(e) => {
                            self.device.destroy_buffer(vertices);
                            return Err(e);
                        }
                    };
                    self.held.insert(
                        key,
                        Held {
                            _geometry: placed.geometry.clone(),
                            vertices,
                            indices,
                            index_count,
                            frame: 0,
                        },
                    );
                }
                let held = self.held.get_mut(&key).ok_or(Error::Invalid("geometry"))?;
                held.frame = self.frame;
                let rows = placed.world_from_mesh.map_or(IDENTITY, |r| r.map(|row| row.map(f64::from)));
                draws.push(Draw {
                    vertices: held.vertices,
                    indices: held.indices,
                    index_count: held.index_count,
                    constants: constants(&clip, &rows, eye, lit(placed.surface.reflectance), id),
                });
            }
            self.device.render(&Pass {
                pipeline: self.pipeline,
                clear: [env[0], env[1], env[2], 1.0],
                draws: &draws,
            })
        })();
        for buffer in transient {
            self.device.destroy_buffer(buffer);
        }
        // Geometry the scene no longer places gives its buffers back.
        let frame = self.frame;
        let device = &mut self.device;
        self.held.retain(|_, held| {
            let keep = held.frame == frame;
            if !keep {
                device.destroy_buffer(held.vertices);
                device.destroy_buffer(held.indices);
            }
            keep
        });
        result?;
        let colour = self.device.read_colour()?;
        let visibility = self
            .device
            .read_visibility()?
            .into_iter()
            .map(|[id, distance]| id.checked_sub(1).map(|i| (i, f32::from_bits(distance))))
            .collect();
        Ok(Frame { colour, visibility, uploaded_bytes: uploaded })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(rows: &[[f64; 4]; 4], p: [f64; 3]) -> [f64; 3] {
        let at = |r: &[f64; 4]| r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3];
        let w = at(&rows[3]);
        [at(&rows[0]) / w, at(&rows[1]) / w, at(&rows[2]) / w]
    }

    #[test]
    fn the_image_plane_maps_to_the_edges_of_clip_space_with_rows_running_down() {
        // An off-centre, non-square plane, to catch a swapped or flipped axis.
        let camera = PhysicalCameraParams {
            origin: [1., 2., 5.],
            lower_left: [0., 1., 3.],
            horizontal: [4., 0., 0.],
            vertical: [0., 1.5, 0.],
        };
        let rows = clip_from_world(&camera).unwrap();
        let close = |got: [f64; 3], want: [f64; 2]| {
            assert!((got[0] - want[0]).abs() < 1e-9 && (got[1] - want[1]).abs() < 1e-9, "{got:?}");
        };
        close(project(&rows, [0., 1., 3.]), [-1., 1.]); // lower left: left, bottom row
        close(project(&rows, [4., 2.5, 3.]), [1., -1.]); // upper right: right, top row
        // Twice as far along the same ray lands on the same pixel, deeper.
        let near = project(&rows, [2., 1.75, 3.]);
        let far = project(&rows, [3., 1.5, 1.]);
        close(far, [near[0], near[1]]);
        assert!(near[2] > far[2] && far[2] > 0.0);
        assert!((near[2] - NEAR).abs() < 1e-12);

        let flat = PhysicalCameraParams { vertical: [8., 0., 0.], ..camera };
        assert!(clip_from_world(&flat).is_err());
    }

    #[test]
    fn draw_constants_fill_the_block_the_shaders_declare() {
        let camera = PhysicalCameraParams {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
        };
        let clip = clip_from_world(&camera).unwrap();
        let block = constants(&clip, &IDENTITY, camera.origin, [0.25, 0.5, 0.75], 7);
        assert_eq!(block.len(), DRAW_CONSTANTS as usize);
        let f = |at: usize| f32::from_le_bytes(block[at..at + 4].try_into().unwrap());
        // The third relative row carries the eye's offset; the id is last.
        assert_eq!([f(96), f(100), f(104), f(108)], [0., 0., 1., -1.]);
        assert_eq!([f(112), f(116), f(120)], [0.25, 0.5, 0.75]);
        assert_eq!(block[124..], 7u32.to_le_bytes());
    }
}
