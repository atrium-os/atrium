//! Private per-connection physical scenes. The launch authority binds a
//! worker to one owner and supplies its token, generation and capacity.
use std::collections::BTreeMap;
use std::sync::Arc;

use fresco_protocol::mesh::{MeshParams, MAX_TRIANGLES, MAX_VERTICES};
use fresco_protocol::{scene_ops::ATRIUM_CORE_MESH, SceneNodeSetPayload};
use serde::{Deserialize, Serialize};

mod render;
pub use render::{HEIGHT, WIDTH};

pub const HELLO: u16 = 1;
pub const QUIT: u16 = 2;
pub const NEGOTIATE: u16 = 3;
pub const COLOUR: u32 = 0x6001;
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ColourParams {
    pub binding: [u8; 32],
    pub gain: f32,
}
pub const SURFACE: u32 = 0x100a;
pub const ENVIRONMENT: u32 = 0x100b;
pub const CAMERA: u32 = 0x100c;
pub const INSTANCE: u32 = 0x100d;
pub const MAX_RECORD: usize = 4096;
pub const MAX_SCENE_BYTES: usize = 65536;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalSurfaceParams {
    pub mesh: u32,
    pub reflectance: [f32; 3],
}
/// A retained binding of a local mesh. Rows map [x, y, z, 1] to world metres.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalInstanceParams {
    pub surface: PhysicalSurfaceParams,
    pub world_from_mesh: [[f32; 4]; 3],
}
impl PhysicalInstanceParams {
    fn valid(&self) -> bool {
        let [a, b, c] = self.world_from_mesh.map(|r| r.map(f64::from));
        let det = a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]);
        self.surface.valid()
            && det.abs() >= 1e-12
            && self
                .world_from_mesh
                .iter()
                .flatten()
                .all(|v| v.abs() <= 1e6)
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalEnvironmentParams {
    pub radiance: [f32; 3],
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalCameraParams {
    pub origin: [f32; 3],
    pub lower_left: [f32; 3],
    pub horizontal: [f32; 3],
    pub vertical: [f32; 3],
}

/// Trusted scene resolved from the same candidate as the published frame.
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub surfaces: Vec<(MeshParams, PhysicalSurfaceParams)>,
    pub camera: PhysicalCameraParams,
    pub environment: PhysicalEnvironmentParams,
}

impl Snapshot {
    fn resolve(nodes: &Nodes) -> Result<Self, &'static str> {
        let (mut camera, mut environment) = (None, None);
        let mut surfaces = Vec::new();
        let mut triangle_count = 0;
        for n in nodes.values() {
            let (surface, transform) = match n {
                Node::Mesh(_) | Node::Colour(_) => continue,
                Node::Surface(s) => (s, None),
                Node::Instance(i) => (&i.surface, Some(&i.world_from_mesh)),
                Node::Camera(c) => {
                    if camera.replace(c.clone()).is_some() {
                        return Err("invalid");
                    }
                    continue;
                }
                Node::Environment(e) => {
                    if environment.replace(e.clone()).is_some() {
                        return Err("invalid");
                    }
                    continue;
                }
            };
            let Some(Node::Mesh(mesh)) = nodes.get(&surface.mesh) else {
                return Err("invalid");
            };
            triangle_count += mesh.triangles.len();
            if triangle_count > MAX_TRIANGLES {
                return Err("capacity");
            }
            let mut resolved = mesh.as_ref().clone();
            if let Some(rows) = transform {
                for p in &mut resolved.positions {
                    let [x, y, z] = *p;
                    *p = rows.map(|[a, b, c, d]| a * x + b * y + c * z + d);
                    if !valid_xyz(p) {
                        return Err("invalid");
                    }
                }
            }
            surfaces.push((resolved, surface.clone()));
        }
        Ok(Self {
            surfaces,
            camera: camera.ok_or("invalid")?,
            environment: environment.ok_or("invalid")?,
        })
    }
}

/// Maximum bytes for a resolved snapshot (shared meshes can appear once per binding).
pub const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;

/// Decode a trusted-side capture with all vector lengths bounded before allocation.
pub fn decode_snapshot(bytes: &[u8]) -> Result<Snapshot, &'static str> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err("invalid");
    }
    let (count, mut rest) = postcard::take_from_bytes::<usize>(bytes).map_err(|_| "invalid")?;
    if count > MAX_TRIANGLES {
        return Err("invalid");
    }
    let mut surfaces = Vec::with_capacity(count);
    let mut triangles = 0;
    for _ in 0..count {
        let start = rest;
        let (verts, xyz) = postcard::take_from_bytes::<usize>(start).map_err(|_| "invalid")?;
        if !(3..=MAX_VERTICES).contains(&verts) {
            return Err("invalid");
        }
        let list = xyz.get(verts * 12..).ok_or("invalid")?;
        let (faces, indices) = postcard::take_from_bytes::<usize>(list).map_err(|_| "invalid")?;
        if !(1..=MAX_TRIANGLES - triangles).contains(&faces) {
            return Err("invalid");
        }
        triangles += faces;
        let next = indices.get(faces * 3..).ok_or("invalid")?;
        let raw = start.get(..start.len() - next.len()).ok_or("invalid")?;
        let mesh = MeshParams::from_wire(raw).ok_or("invalid")?;
        let (surface, tail) =
            postcard::take_from_bytes::<PhysicalSurfaceParams>(next).map_err(|_| "invalid")?;
        if !mesh.positions.iter().all(valid_xyz) || !surface.valid() {
            return Err("invalid");
        }
        surfaces.push((mesh, surface));
        rest = tail;
    }
    let (camera, tail) =
        postcard::take_from_bytes::<PhysicalCameraParams>(rest).map_err(|_| "invalid")?;
    let environment: PhysicalEnvironmentParams = decode_exact(tail)?;
    if !camera.valid() || !environment.valid() {
        return Err("invalid");
    }
    Ok(Snapshot {
        surfaces,
        camera,
        environment,
    })
}

fn valid_xyz(v: &[f32; 3]) -> bool {
    v.iter().all(|c| c.abs() <= 1e6)
}
impl PhysicalSurfaceParams {
    fn valid(&self) -> bool {
        self.reflectance.iter().all(|v| (0.0..=1.0).contains(v))
    }
}
impl PhysicalCameraParams {
    fn valid(&self) -> bool {
        [
            &self.origin,
            &self.lower_left,
            &self.vertical,
            &self.horizontal,
        ]
        .into_iter()
        .all(valid_xyz)
            && render::valid_camera(self)
    }
}
impl PhysicalEnvironmentParams {
    fn valid(&self) -> bool {
        self.radiance.iter().all(|v| (0.0..=1e6).contains(v))
    }
}

/// Decode the existing NODE_SET wire shape without trusting its vector length.
pub fn decode_set(bytes: &[u8]) -> Result<SceneNodeSetPayload, &'static str> {
    let (node_id, rest) = postcard::take_from_bytes::<u32>(bytes).map_err(|_| "invalid")?;
    let (op_id, rest) = postcard::take_from_bytes::<u32>(rest).map_err(|_| "invalid")?;
    let (n, params) = postcard::take_from_bytes::<usize>(rest).map_err(|_| "invalid")?;
    if params.len() != n || n > MAX_RECORD {
        return Err("invalid");
    }
    Ok(SceneNodeSetPayload {
        node_id,
        op_id,
        params: params.to_vec(),
    })
}

/// Require exact framing even for small, fixed-size postcard records.
pub fn decode_exact<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, &'static str> {
    let (v, rest) = postcard::take_from_bytes(bytes).map_err(|_| "invalid")?;
    if !rest.is_empty() {
        return Err("invalid");
    }
    Ok(v)
}

#[derive(Clone)]
enum Node {
    Mesh(Arc<MeshParams>),
    Surface(PhysicalSurfaceParams),
    Instance(PhysicalInstanceParams),
    Colour(ColourParams),
    Environment(PhysicalEnvironmentParams),
    Camera(PhysicalCameraParams),
}
impl Node {
    fn charge(&self) -> usize {
        // Include map/value overhead in the logical capacity allowance.
        128 + match self {
            Self::Mesh(m) => m.positions.len() * 12 + m.triangles.len() * 3,
            _ => 0,
        }
    }
    fn parse(p: &SceneNodeSetPayload, binding: Option<&[u8; 32]>) -> Result<Self, &'static str> {
        Ok(match p.op_id {
            ATRIUM_CORE_MESH => {
                let m = MeshParams::from_wire(&p.params).ok_or("invalid")?;
                if !m.positions.iter().all(valid_xyz) {
                    return Err("invalid");
                }
                Self::Mesh(Arc::new(m))
            }
            COLOUR => {
                let key = binding.ok_or("unsupported")?;
                let c: ColourParams = decode_exact(&p.params)?;
                if &c.binding != key {
                    return Err("unavailable");
                }
                if !(0.0..=4.0).contains(&c.gain) {
                    return Err("invalid");
                }
                Self::Colour(c)
            }
            INSTANCE => {
                let i: PhysicalInstanceParams = decode_exact(&p.params)?;
                if !i.valid() {
                    return Err("invalid");
                }
                Self::Instance(i)
            }
            SURFACE => {
                let s: PhysicalSurfaceParams = decode_exact(&p.params)?;
                if !s.valid() {
                    return Err("invalid");
                }
                Self::Surface(s)
            }
            ENVIRONMENT => {
                let e: PhysicalEnvironmentParams = decode_exact(&p.params)?;
                if !e.valid() {
                    return Err("invalid");
                }
                Self::Environment(e)
            }
            CAMERA => {
                let c: PhysicalCameraParams = decode_exact(&p.params)?;
                if !c.valid() {
                    return Err("invalid");
                }
                Self::Camera(c)
            }
            _ => return Err("unsupported"),
        })
    }
}

/// Encode all retained nodes, including unbound resources, in node-ID order.
fn graph_bytes(nodes: &Nodes) -> Result<Vec<u8>, &'static str> {
    let mut raw = Vec::new();
    for (&id, node) in nodes {
        let (op_id, params) = match node {
            Node::Mesh(m) => (ATRIUM_CORE_MESH, fresco_protocol::encode(m.as_ref())),
            Node::Colour(c) => (COLOUR, fresco_protocol::encode(c)),
            Node::Instance(i) => (INSTANCE, fresco_protocol::encode(i)),
            Node::Surface(s) => (SURFACE, fresco_protocol::encode(s)),
            Node::Camera(c) => (CAMERA, fresco_protocol::encode(c)),
            Node::Environment(e) => (ENVIRONMENT, fresco_protocol::encode(e)),
        };
        let payload = fresco_protocol::encode(&SceneNodeSetPayload {
            node_id: id,
            op_id,
            params: params.map_err(|_| "output")?,
        })
        .map_err(|_| "output")?;
        let header = aqueduct::Header::new(
            fresco_protocol::CLASS_DISPLAY,
            fresco_protocol::control::OP_SCENE_NODE_SET,
            0,
            u32::try_from(payload.len()).map_err(|_| "output")?,
        );
        aqueduct::envelope::write_message(&mut raw, header, &payload).map_err(|_| "output")?;
    }
    Ok(raw)
}

type Nodes = BTreeMap<u32, Node>;

pub struct Session {
    grant: usize,
    active: Nodes,
    edits: BTreeMap<u32, Option<Node>>,
    failed: Option<&'static str>,
    pub version: u64,
    binding: Option<[u8; 32]>,
}

impl Session {
    pub fn new(grant: usize) -> Result<Self, &'static str> {
        if !(1..=MAX_SCENE_BYTES).contains(&grant) {
            return Err("invalid grant");
        }
        Ok(Self {
            grant,
            active: Nodes::new(),
            edits: BTreeMap::new(),
            failed: None,
            version: 0,
            binding: None,
        })
    }

    pub fn used(&self) -> usize {
        self.active.values().map(Node::charge).sum()
    }

    pub fn invalidate(&mut self) {
        self.failed = Some("invalid");
    }
    pub fn rollback(&mut self) {
        self.edits.clear();
        self.failed = None;
    }

    fn stage(&mut self, id: u32, value: Option<Node>) -> Result<(), &'static str> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        // Bound even a transaction consisting entirely of clears of absent IDs.
        // The app has one committed grant and at most one staging grant.
        if self.edits.len() >= 260 && !self.edits.contains_key(&id) {
            return Err("capacity");
        }
        let other: usize = self
            .edits
            .iter()
            .filter(|(k, _)| **k != id)
            .map(|(_, v)| v.as_ref().map_or(64, Node::charge))
            .sum();
        if other + value.as_ref().map_or(64, Node::charge) > self.grant {
            return Err("capacity");
        }
        self.edits.insert(id, value);
        Ok(())
    }

    pub fn set(&mut self, p: &SceneNodeSetPayload) -> Result<(), &'static str> {
        let result = (|| {
            let new = Node::parse(p, self.binding.as_ref())?;
            let old = match self.edits.get(&p.node_id) {
                Some(value) => value.as_ref(),
                None => self.active.get(&p.node_id),
            };
            if old.is_some_and(|v| std::mem::discriminant(v) != std::mem::discriminant(&new)) {
                return Err("invalid");
            }
            self.stage(p.node_id, Some(new))
        })();
        if let Err(e) = result {
            self.failed = Some(e);
        }
        result
    }
    pub fn clear(&mut self, id: u32) -> Result<(), &'static str> {
        let r = self.stage(id, None);
        if let Err(e) = r {
            self.failed = Some(e);
        }
        r
    }

    /// Install one operation binding after trusted worker-side negotiation.
    pub fn bind_colour(&mut self, key: [u8; 32]) {
        self.binding = Some(key);
    }

    /// Render and publish the candidate first. A failure leaves the old
    /// version live. The publication callback receives a completed CPU image.
    pub fn commit(
        &mut self,
        expected: u64,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<u64, &'static str> {
        self.commit_with(expected, |_, _, _| Err("unsupported"), publish)
    }

    pub fn commit_with(
        &mut self,
        expected: u64,
        effect: impl FnOnce(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str>,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<u64, &'static str> {
        let r = (|| {
            if let Some(e) = self.failed {
                return Err(e);
            }
            if self.version != expected {
                return Err("invalid");
            }
            let mut candidate = self.active.clone();
            for (id, edit) in &self.edits {
                match edit {
                    Some(n) => {
                        candidate.insert(*id, n.clone());
                    }
                    None => {
                        candidate.remove(id);
                    }
                }
            }
            if candidate.len() > 260
                || candidate.values().map(Node::charge).sum::<usize>() > self.grant
            {
                return Err("capacity");
            }
            let snapshot = Snapshot::resolve(&candidate)?;
            let version = self.version.checked_add(1).ok_or("invalid")?;
            let mut effects = candidate.values().filter_map(|node| match node {
                Node::Colour(c) => Some(c),
                _ => None,
            });
            let pixels = match (effects.next(), effects.next()) {
                (None, None) => render::frame(&snapshot)?,
                (Some(c), None) => effect(&snapshot, c.gain, version)?,
                _ => return Err("invalid"),
            };
            publish(version, &snapshot, &graph_bytes(&candidate)?, &pixels)
                .map_err(|_| "output")?;
            self.active = candidate;
            self.version = version;
            Ok(version)
        })();
        self.rollback();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn set<T: Serialize>(s: &mut Session, id: u32, kind: u32, v: T) -> Result<(), &'static str> {
        s.set(&SceneNodeSetPayload {
            node_id: id,
            op_id: kind,
            params: fresco_protocol::encode(&v).unwrap(),
        })
    }
    fn configured() -> Session {
        let mut s = Session::new(600).unwrap();
        set(
            &mut s,
            1,
            ATRIUM_CORE_MESH,
            MeshParams {
                positions: vec![[2., 1., 0.], [2., 0., 0.], [3., 1., 0.]],
                triangles: vec![[0, 1, 2]],
            },
        )
        .unwrap();
        set(
            &mut s,
            2,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        )
        .unwrap();
        set(
            &mut s,
            3,
            ENVIRONMENT,
            PhysicalEnvironmentParams { radiance: [0.5; 3] },
        )
        .unwrap();
        set(
            &mut s,
            4,
            CAMERA,
            PhysicalCameraParams {
                origin: [0., 0., 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        )
        .unwrap();
        assert_eq!(
            s.commit(0, |_, snapshot, _, pixels| {
                assert!(pixels.iter().all(|&px| px == [0.5, 0.5, 0.5, 1.]));
                let raw = fresco_protocol::encode(snapshot).unwrap();
                assert!(decode_snapshot(&raw).is_ok());
                assert!(decode_snapshot(&raw[..raw.len() - 1]).is_err());
                assert!(decode_snapshot(&[u8::MAX; 20]).is_err());
                Ok(())
            }),
            Ok(1)
        );
        s
    }
    #[test]
    fn failed_edits_preserve_versions_and_pixels() {
        let mut s = configured();
        s.clear(1).unwrap();
        assert_eq!(
            s.commit(1, |_, _, _, _| panic!("dangling mesh rendered")),
            Err("invalid")
        );
        set(
            &mut s,
            5,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        )
        .unwrap();
        assert_eq!(
            s.commit(1, |_, _, _, _| panic!("over-budget scene rendered")),
            Err("capacity")
        );
        assert_eq!(s.version, 1);
        assert_eq!(
            s.commit(1, |_, _, _, _| Err(std::io::Error::other("injected"))),
            Err("output")
        );
        assert_eq!(s.version, 1);
        assert_eq!(
            s.commit(1, |_, _, _, pixels| {
                assert_eq!(pixels[0], [0.5, 0.5, 0.5, 1.]);
                Ok(())
            }),
            Ok(2)
        );
    }
    #[test]
    fn invalid_instance_never_publishes_and_can_be_retried() {
        let mut session = configured();
        let mut instance = PhysicalInstanceParams {
            surface: PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [0.5; 3],
            },
            world_from_mesh: [[-2., 0., 0., 1.], [0., 3., 0., 0.], [0., 0., 1., 0.]],
        };
        // Remove the existing surface first so the replacement fits this grant.
        session.clear(2).unwrap();
        set(&mut session, 5, INSTANCE, instance.clone()).unwrap();
        session
            .commit(1, |_, s, _, _| {
                assert_eq!(s.surfaces[0].0.positions[0], [-3., 3., 0.]);
                Ok(())
            })
            .unwrap();
        for factor in [0., f32::NAN, f32::INFINITY] {
            instance.world_from_mesh[0][0] = factor;
            assert_eq!(
                set(&mut session, 5, INSTANCE, instance.clone()),
                Err("invalid")
            );
            assert_eq!(session.commit(2, |_, _, _, _| panic!()), Err("invalid"));
        }
        instance.world_from_mesh[0][0] = 1e6;
        set(&mut session, 5, INSTANCE, instance).unwrap();
        assert_eq!(session.commit(2, |_, _, _, _| panic!()), Err("invalid"));
        session
            .commit(2, |_, s, _, _| {
                assert_eq!(s.surfaces[0].0.positions[0], [-3., 3., 0.]);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn validate_staged_types_and_snapshot_lengths() {
        let mut s = configured();
        assert_eq!(
            set(
                &mut s,
                4,
                ENVIRONMENT,
                PhysicalEnvironmentParams { radiance: [0.; 3] }
            ),
            Err("invalid")
        );
        assert_eq!(s.commit(1, |_, _, _, _| panic!()), Err("invalid"));
        let clear = SceneNodeSetPayload {
            node_id: 42,
            op_id: SURFACE,
            params: vec![0; 3],
        };
        let mut wire = fresco_protocol::encode(&clear).unwrap();
        assert!(decode_set(&wire).is_ok());
        wire.pop();
        assert!(decode_set(&wire).is_err());
        assert!(decode_set(&[0xff; 10]).is_err());
    }
}
