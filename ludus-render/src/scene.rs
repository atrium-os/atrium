//! Two passes a frame. The sun's view of every placement fills a shadow map;
//! then every placement is drawn once from the eye, indexed and
//! depth-tested, lit by the environment and the sun, writing its colour and
//! which placement each pixel sees.

use std::collections::HashMap;
use std::sync::Arc;

use fresco_3d::{Geometry, PhysicalCameraParams, Snapshot, SunParams, Texture};

use crate::device::{
    BufferId, BufferUse, Device, Draw, Error, Pass, PipelineDesc, PipelineId, Readback, Result,
    TargetId, TextureId,
};

/// The renderer's SPIR-V, from `shaders/build.sh`.
pub struct Shaders<'a> {
    pub scene_vertex: &'a [u32],
    pub scene_fragment: &'a [u32],
    pub shadow_vertex: &'a [u32],
}

/// Clip-space depth of everything: with `w` the distance in image-plane
/// units, depth is `NEAR / w`, one at the near plane and zero at infinity.
const NEAR: f64 = 1e-3;
/// A vertex: three floats of position, then two of texture coordinate.
const VERTEX_STRIDE: u32 = 20;
/// mat4, three rows, a reflectance and an id: see `shaders/scene.vert`.
const DRAW_CONSTANTS: u32 = 128;
/// The mat4 alone: see `shaders/shadow.vert`.
const SHADOW_CONSTANTS: u32 = 64;
/// How many shadow texels to step along the normal before the lookup, and
/// how many texels nearer the sun a texel may be without casting a shadow.
const SHADOW_BIAS_TEXELS: f64 = 1.5;

pub struct Frame {
    /// Rows top to bottom. Where nothing is drawn, the environment. Empty
    /// when the renderer reads back only what is shown.
    pub colour: Vec<[f32; 4]>,
    /// For each pixel, the placement seen (small-mesh surfaces in snapshot
    /// order, then geometry placements) and the distance to it from the eye.
    /// Empty when the renderer reads back only what is shown.
    pub visibility: Vec<Option<(u32, f32)>>,
    /// The frame as it is shown (`Device::read_shown`). Empty unless the
    /// renderer reads back only that.
    pub shown: Vec<u8>,
    /// Vertex, index and texel bytes sent to the device for this frame. A
    /// frame that only moves things sends none for what it already holds.
    pub uploaded_bytes: u64,
}

struct Held {
    /// Keeps the address that keys this entry from being reused.
    _geometry: Arc<Geometry>,
    vertices: BufferId,
    indices: BufferId,
    index_count: u32,
    /// The least and greatest corner of its positions, in mesh space.
    bounds: [[f32; 3]; 2],
    frame: u64,
}

pub struct Renderer<D: Device> {
    device: D,
    pipeline: PipelineId,
    shadow_pipeline: PipelineId,
    shadow: TargetId,
    shadow_side: u32,
    /// Whether the shadow target holds a completed pass.
    shadow_drawn: bool,
    /// Everything the pass that filled the shadow target read: each draw's
    /// buffers, index count, constants and texture, in order. A device
    /// never rewrites a buffer or reuses an id (`Device::create_buffer`),
    /// and the renderer keeps its one device and shadow target for life,
    /// so equal draws leave the same map.
    shadow_holds: Vec<(BufferId, BufferId, u32, Vec<u8>, Option<TextureId>)>,
    /// Shadow passes drawn, and frames that kept the map they had.
    shadow_passes: (u64, u64),
    held: HashMap<usize, Held>,
    /// Textures on the device, by the address of the scene's copy, which the
    /// entry keeps alive so that the address cannot be reused.
    textures: HashMap<usize, (Arc<Texture>, TextureId, u64)>,
    frame: u64,
    readback: Readback,
    /// For a measurement: frames in a block, and how long each `render`
    /// took in microseconds, by what it read back (check, then shown).
    compare: Option<(u64, [Vec<u64>; 2])>,
}

fn bounds_of<'a>(positions: impl Iterator<Item = &'a [f32; 3]>) -> [[f32; 3]; 2] {
    let mut bounds = [[f32::INFINITY; 3], [f32::NEG_INFINITY; 3]];
    for p in positions {
        for axis in 0..3 {
            bounds[0][axis] = bounds[0][axis].min(p[axis]);
            bounds[1][axis] = bounds[1][axis].max(p[axis]);
        }
    }
    bounds
}

/// The sun's view: rows that take a world position to the shadow map's clip
/// space (x and y across the map, depth zero nearest the sun), fitted to the
/// boxes of everything placed. Also the size of one texel in metres and the
/// depth range in metres.
struct SunView {
    rows: [[f64; 4]; 4],
    texel: f64,
    depth: f64,
}

fn sun_view(sun: &SunParams, boxes: &[([[f32; 3]; 2], Rows)], side: u32) -> Option<SunView> {
    let l = sun.direction.map(f64::from);
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let cross = |p: [f64; 3], q: [f64; 3]| {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    };
    let axis = if l[0].abs() < 0.9 { [1., 0., 0.] } else { [0., 1., 0.] };
    let s = cross(axis, l);
    let length = dot(s, s).sqrt();
    let s = s.map(|x| x / length);
    let t = cross(l, s);
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    for (bounds, world_from_mesh) in boxes {
        for corner in 0..8 {
            let p: [f64; 3] =
                std::array::from_fn(|a| f64::from(bounds[(corner >> a) & 1][a]));
            let world = world_from_mesh.map(|r| r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3]);
            for (i, basis) in [s, t, l].into_iter().enumerate() {
                let along = dot(basis, world);
                low[i] = low[i].min(along);
                high[i] = high[i].max(along);
            }
        }
    }
    if !low.iter().chain(&high).all(|x| x.is_finite()) {
        return None;
    }
    // A margin of a few texels, so that a lookup stepped along a normal at
    // the edge of the scene still lands inside the map.
    let side = f64::from(side);
    let mut span = [0.; 3];
    for i in 0..3 {
        let margin = (high[i] - low[i]).max(1e-6) * (8.0 / side).max(0.01);
        low[i] -= margin;
        high[i] += margin;
        span[i] = high[i] - low[i];
    }
    let across = |basis: [f64; 3], i: usize| {
        [
            2. * basis[0] / span[i],
            2. * basis[1] / span[i],
            2. * basis[2] / span[i],
            -(high[i] + low[i]) / span[i],
        ]
    };
    let depth = [-l[0] / span[2], -l[1] / span[2], -l[2] / span[2], high[2] / span[2]];
    Some(SunView {
        rows: [across(s, 0), across(t, 1), depth, [0., 0., 0., 1.]],
        texel: span[0].max(span[1]) / side,
        depth: span[2],
    })
}

/// `rows` times `world_from_mesh`, as a column-major mat4.
fn matrix(rows: &[[f64; 4]; 4], world_from_mesh: &Rows, out: &mut Vec<u8>) {
    let w = world_from_mesh;
    for column in 0..4 {
        for row in rows {
            let mut x = row[0] * w[0][column] + row[1] * w[1][column] + row[2] * w[2][column];
            if column == 3 {
                x += row[3];
            }
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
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
    reflectance: [f32; 3],
    id: u32,
) -> Vec<u8> {
    let w = world_from_mesh;
    let mut out = Vec::with_capacity(DRAW_CONSTANTS as usize);
    matrix(clip_from_world, w, &mut out);
    for (row, eye) in w.iter().zip(eye) {
        for (column, x) in row.iter().enumerate() {
            let x = if column == 3 { x - f64::from(eye) } else { *x };
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
    for x in reflectance {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&id.to_le_bytes());
    out
}

fn bytes_of(values: impl Iterator<Item = [u8; 4]>) -> Vec<u8> {
    values.flatten().collect()
}

/// Positions with their texture coordinates, or zeros where there are none.
fn vertices(positions: &[[f32; 3]], uvs: &[[f32; 2]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(positions.len() * VERTEX_STRIDE as usize);
    for (i, p) in positions.iter().enumerate() {
        let uv = uvs.get(i).copied().unwrap_or([0.; 2]);
        for x in p.iter().chain(&uv) {
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
    out
}

/// The scene pass's uniform block: see `Frame` in `shaders/scene.frag`.
fn frame_constants(snapshot: &Snapshot, view: Option<&SunView>) -> Vec<u8> {
    let eye = snapshot.camera.origin.map(f64::from);
    let mut out = Vec::with_capacity(128);
    let vec4 = |out: &mut Vec<u8>, v: [f32; 4]| {
        for x in v {
            out.extend_from_slice(&x.to_le_bytes());
        }
    };
    match (view, &snapshot.sun) {
        (Some(view), Some(sun)) => {
            // The same rows, taking positions relative to the eye.
            let from_eye: Rows = [[1., 0., 0., eye[0]], [0., 1., 0., eye[1]], [0., 0., 1., eye[2]]];
            matrix(&view.rows, &from_eye, &mut out);
            let [r, g, b] = snapshot.environment.radiance;
            vec4(&mut out, [r, g, b, 0.]);
            let [x, y, z] = sun.direction;
            vec4(&mut out, [x, y, z, 1.]);
            let [r, g, b] = sun.irradiance.map(|e| e / std::f32::consts::PI);
            vec4(&mut out, [r, g, b, 0.]);
            let step = SHADOW_BIAS_TEXELS * view.texel;
            vec4(&mut out, [step as f32, (step / view.depth) as f32, 0., 0.]);
        }
        _ => {
            out.resize(64, 0);
            let [r, g, b] = snapshot.environment.radiance;
            vec4(&mut out, [r, g, b, 0.]);
            out.resize(128, 0);
        }
    }
    out
}

impl<D: Device> Renderer<D> {
    /// `shadow_side` is the shadow map's width and height in texels.
    pub fn new(mut device: D, shaders: &Shaders<'_>, shadow_side: u32) -> Result<Self> {
        let pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.scene_vertex,
            fragment: Some(shaders.scene_fragment),
            vertex_stride: VERTEX_STRIDE,
            uv_offset: Some(12),
            draw_constants: DRAW_CONSTANTS,
        })?;
        let shadow_pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.shadow_vertex,
            fragment: None,
            vertex_stride: VERTEX_STRIDE,
            uv_offset: None,
            draw_constants: SHADOW_CONSTANTS,
        })?;
        let shadow = device.create_shadow_target(shadow_side)?;
        Ok(Self {
            device,
            pipeline,
            shadow_pipeline,
            shadow,
            shadow_side,
            shadow_drawn: false,
            shadow_holds: Vec::new(),
            shadow_passes: (0, 0),
            held: HashMap::new(),
            textures: HashMap::new(),
            frame: 0,
            readback: Readback::Check,
            compare: None,
        })
    }

    /// For a measurement of the two readbacks under the same load: read
    /// back `block` frames one way, then `block` the other, and so on,
    /// timing each `render`. A frame says which it was by what it holds.
    pub fn compare_readbacks(&mut self, block: u64) {
        self.compare = Some((block.max(1), [Vec::new(), Vec::new()]));
    }

    /// The count of the compared frames and the 10th percentile, median
    /// and 90th percentile of their `render` times in microseconds, read
    /// back for a check and as shown. The first three frames of each
    /// block are left out: a change of mode changes what is mapped.
    pub fn compared(&self) -> Option<[(usize, [u64; 3]); 2]> {
        let (_, times) = self.compare.as_ref()?;
        Some([0, 1].map(|i| {
            let mut t = times[i].clone();
            t.sort_unstable();
            let at = |tenths: usize| t.get(t.len() * tenths / 10).copied().unwrap_or(0);
            (t.len(), [at(1), at(5), at(9)])
        }))
    }

    /// What `render` reads back from now on. A renderer starts with
    /// `Readback::Check`: colour as drawn and visibility.
    pub fn set_readback(&mut self, readback: Readback) {
        self.readback = readback;
        self.device.set_readback(readback);
    }

    /// See [`Device::time_parts`].
    pub fn time_parts(&mut self) {
        self.device.time_parts();
    }

    /// How many shadow passes were drawn, and how many frames with a sun
    /// kept the map they had because the pass would have read the same.
    pub fn shadow_passes(&self) -> (u64, u64) {
        self.shadow_passes
    }

    /// See [`Device::parts`].
    pub fn parts(&self) -> Option<[(usize, [u64; 3]); 4]> {
        self.device.parts()
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn render(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        let Some(block) = self.compare.as_ref().map(|(block, _)| *block) else {
            return self.draw(snapshot);
        };
        let shown = (self.frame / block) % 2 == 1;
        let first = self.frame % block < 3;
        self.set_readback(if shown { Readback::Shown } else { Readback::Check });
        let began = std::time::Instant::now();
        let frame = self.draw(snapshot)?;
        let took = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
        if let (false, Some((_, times))) = (first, self.compare.as_mut()) {
            // A measurement of a few thousand frames, not a history.
            if times[usize::from(shown)].len() < 1 << 16 {
                times[usize::from(shown)].push(took);
            }
        }
        Ok(frame)
    }

    fn draw(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        self.frame += 1;
        let clip = clip_from_world(&snapshot.camera)?;
        let eye = snapshot.camera.origin;
        let env = snapshot.environment.radiance;
        let mut uploaded = 0u64;
        // One entry per placement, in id order: its buffers, where it is,
        // its box in mesh space and its reflectance.
        let mut placed: Vec<(BufferId, BufferId, u32, Rows, [[f32; 3]; 2], [f32; 3])> = Vec::new();
        // The texture of each placement, in the same order.
        let mut textured: Vec<Option<TextureId>> = Vec::new();
        // Small meshes are a few hundred bytes and are not retained between
        // frames; they are sent again each time and released after the pass.
        let mut transient = Vec::new();
        let result = (|| {
            for (mesh, surface) in &snapshot.surfaces {
                let vertices = vertices(&mesh.positions, &[]);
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
                let bounds = bounds_of(mesh.positions.iter());
                placed.push((vertices, indices, index_count, IDENTITY, bounds, surface.reflectance));
                textured.push(None);
            }
            for placement in &snapshot.geometry {
                let key = Arc::as_ptr(&placement.geometry) as usize;
                if !self.held.contains_key(&key) {
                    let g = &placement.geometry;
                    let vertices = vertices(&g.positions, &g.uvs);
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
                            _geometry: placement.geometry.clone(),
                            vertices,
                            indices,
                            index_count,
                            bounds: bounds_of(g.positions.iter()),
                            frame: 0,
                        },
                    );
                }
                let held = self.held.get_mut(&key).ok_or(Error::Invalid("geometry"))?;
                held.frame = self.frame;
                let rows =
                    placement.world_from_mesh.map_or(IDENTITY, |r| r.map(|row| row.map(f64::from)));
                placed.push((
                    held.vertices,
                    held.indices,
                    held.index_count,
                    rows,
                    held.bounds,
                    placement.surface.reflectance,
                ));
                textured.push(match &placement.texture {
                    None => None,
                    Some(texture) => {
                        let key = Arc::as_ptr(texture) as usize;
                        if !self.textures.contains_key(&key) {
                            uploaded += texture.rgba.len() as u64;
                            let id = self.device.create_texture(
                                texture.width,
                                texture.height,
                                &texture.rgba,
                            )?;
                            self.textures.insert(key, (texture.clone(), id, 0));
                        }
                        let entry = self.textures.get_mut(&key).ok_or(Error::Invalid("texture"))?;
                        entry.2 = self.frame;
                        Some(entry.1)
                    }
                });
            }

            let boxes: Vec<_> = placed.iter().map(|p| (p.4, p.3)).collect();
            let view = snapshot
                .sun
                .as_ref()
                .and_then(|sun| sun_view(sun, &boxes, self.shadow_side));
            // Without a sun the map is never read, but a scene pass may only
            // name a target that has been drawn once.
            if view.is_some() || !self.shadow_drawn {
                let draws: Vec<Draw> = match &view {
                    Some(view) => placed
                        .iter()
                        .map(|(vertices, indices, index_count, rows, _, _)| {
                            let mut constants = Vec::with_capacity(SHADOW_CONSTANTS as usize);
                            matrix(&view.rows, rows, &mut constants);
                            Draw {
                                vertices: *vertices,
                                indices: *indices,
                                index_count: *index_count,
                                constants,
                                texture: None,
                            }
                        })
                        .collect(),
                    None => Vec::new(),
                };
                let reads: Vec<_> =
                    draws.iter().map(|d| (d.vertices, d.indices, d.index_count, d.constants.clone(), d.texture)).collect();
                if self.shadow_drawn && reads == self.shadow_holds {
                    self.shadow_passes.1 += 1;
                } else {
                    self.shadow_drawn = false;
                    self.device.render(&Pass {
                        pipeline: self.shadow_pipeline,
                        shadow: self.shadow,
                        clear: [0.; 4],
                        frame_constants: &[],
                        draws: &draws,
                    })?;
                    self.shadow_holds = reads;
                    self.shadow_drawn = true;
                    self.shadow_passes.0 += 1;
                }
            }

            let mut draws = Vec::with_capacity(placed.len());
            for ((id, (vertices, indices, index_count, rows, _, reflectance)), texture) in
                (1u32..).zip(&placed).zip(&textured)
            {
                draws.push(Draw {
                    vertices: *vertices,
                    indices: *indices,
                    index_count: *index_count,
                    constants: constants(&clip, rows, eye, *reflectance, id),
                    texture: *texture,
                });
            }
            self.device.render(&Pass {
                pipeline: self.pipeline,
                shadow: self.shadow,
                clear: [env[0], env[1], env[2], 1.0],
                frame_constants: &frame_constants(snapshot, view.as_ref()),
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
        self.textures.retain(|_, (_, id, seen)| {
            let keep = *seen == frame;
            if !keep {
                device.destroy_texture(*id);
            }
            keep
        });
        result?;
        if self.readback == Readback::Shown {
            let mut shown = Vec::new();
            self.device.read_shown(&mut shown)?;
            return Ok(Frame { colour: Vec::new(), visibility: Vec::new(), shown, uploaded_bytes: uploaded });
        }
        let colour = self.device.read_colour()?;
        let visibility = self
            .device
            .read_visibility()?
            .into_iter()
            .map(|[id, distance]| id.checked_sub(1).map(|i| (i, f32::from_bits(distance))))
            .collect();
        Ok(Frame { colour, visibility, shown: Vec::new(), uploaded_bytes: uploaded })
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

    /// A device that lacks one named thing and can do nothing else.
    struct Lacking(&'static str);
    impl Device for Lacking {
        fn name(&self) -> String {
            "lacking".into()
        }
        fn extent(&self) -> (u32, u32) {
            (1, 1)
        }
        fn create_buffer(&mut self, _: BufferUse, _: &[u8]) -> Result<BufferId> {
            Err(Error::Unsupported(self.0))
        }
        fn destroy_buffer(&mut self, _: BufferId) {}
        fn create_pipeline(&mut self, _: &PipelineDesc<'_>) -> Result<PipelineId> {
            Ok(PipelineId(1))
        }
        fn create_texture(&mut self, _: u32, _: u32, _: &[u8]) -> Result<TextureId> {
            Err(Error::Unsupported(self.0))
        }
        fn destroy_texture(&mut self, _: TextureId) {}
        fn create_shadow_target(&mut self, _: u32) -> Result<TargetId> {
            Err(Error::Unsupported(self.0))
        }
        fn render(&mut self, _: &Pass<'_>) -> Result<()> {
            Err(Error::Unsupported(self.0))
        }
        fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
            Err(Error::Unsupported(self.0))
        }
        fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
            Err(Error::Unsupported(self.0))
        }
    }

    #[test]
    fn a_device_without_a_needed_feature_is_refused_by_that_features_name() {
        let shaders = Shaders { scene_vertex: &[], scene_fragment: &[], shadow_vertex: &[] };
        let refused = Renderer::new(Lacking("sampled 32-bit float depth"), &shaders, 1024);
        match refused {
            Err(Error::Unsupported(what)) => assert_eq!(what, "sampled 32-bit float depth"),
            Err(other) => panic!("refused for another reason: {other}"),
            Ok(_) => panic!("a device without shadow targets was accepted"),
        }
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
